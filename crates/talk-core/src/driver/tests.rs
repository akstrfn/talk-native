//! Numeric loopback integration tests using a local event loop and real worker tasks.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[path = "../../../talk-api/tests/support/mod.rs"]
mod support;

use crate::composer::Authoring;
use crate::session::{
    AccountIdentity, AckOutcome, Completion, Effect, Failure, RequestKind, SelectOutcome,
    SendOutcome, Session, Update,
};
use crate::sync::{ManualKind, MarkerHandle, MarkerKind, ReadMarkers};
use support::{RecordedRequest, Reply, Response, TestServer, query_value};
use talk_api::{AccountSession, ChatWrite, Credentials, ErrorCategory, MessagePage};
use tokio::runtime::{Builder, Handle};
use tokio::sync::{mpsc, oneshot};

use super::{Delivery, DispatchRejected, DriverEvent, NetworkDriver, Refusal};

const TEST_DEADLINE: Duration = Duration::from_secs(10);

// --- browser-free loopback fixture over talk-api's test server -------------

enum Script {
    Immediate(Response),
    Hold {
        response: Response,
        started: Option<oneshot::Sender<()>>,
        release: Option<oneshot::Receiver<()>>,
        disconnected: Arc<AtomicBool>,
    },
    Close,
}

struct Hold {
    started: oneshot::Receiver<()>,
    release: oneshot::Sender<()>,
    disconnected: Arc<AtomicBool>,
}

type Queues = Arc<Mutex<HashMap<String, VecDeque<Script>>>>;

struct Fixture {
    server: TestServer,
    queues: Queues,
}

impl Fixture {
    async fn start() -> Self {
        let queues: Queues = Arc::new(Mutex::new(HashMap::new()));
        let server_queues = Arc::clone(&queues);
        let server = TestServer::start_with(move |request, _| {
            let key = route_key(request);
            let script = server_queues
                .lock()
                .unwrap()
                .get_mut(&key)
                .and_then(VecDeque::pop_front);
            match script {
                Some(Script::Immediate(response)) => Reply::Immediate(response),
                Some(Script::Hold {
                    response,
                    started,
                    release,
                    disconnected,
                }) => Reply::Hold {
                    response,
                    started,
                    release,
                    disconnected,
                },
                Some(Script::Close) => Reply::Drop,
                None => Reply::Immediate(Response::text(599, "unexpected synthetic request")),
            }
        })
        .await;
        Self { server, queues }
    }

    fn base_url(&self) -> String {
        self.server.base_url()
    }

    fn immediate(&self, key: &str, response: Response) {
        self.queues
            .lock()
            .unwrap()
            .entry(key.to_owned())
            .or_default()
            .push_back(Script::Immediate(response));
    }

    fn hold(&self, key: &str, response: Response) -> Hold {
        let (started_tx, started_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        let disconnected = Arc::new(AtomicBool::new(false));
        self.queues
            .lock()
            .unwrap()
            .entry(key.to_owned())
            .or_default()
            .push_back(Script::Hold {
                response,
                started: Some(started_tx),
                release: Some(release_rx),
                disconnected: Arc::clone(&disconnected),
            });
        Hold {
            started: started_rx,
            release: release_tx,
            disconnected,
        }
    }

    fn close(&self, key: &str) {
        self.queues
            .lock()
            .unwrap()
            .entry(key.to_owned())
            .or_default()
            .push_back(Script::Close);
    }

    fn requests(&self) -> Vec<RecordedRequest> {
        self.server.requests()
    }

    fn request_count(&self) -> usize {
        self.server.request_count()
    }
}

fn route_key(request: &RecordedRequest) -> String {
    let path = request.target.split('?').next().unwrap_or_default();
    if path == "/ocs/v2.php/cloud/capabilities" {
        return "caps".to_owned();
    }
    if path == "/ocs/v2.php/apps/spreed/api/v4/room" {
        return if request.method == "POST" {
            "create"
        } else {
            "rooms"
        }
        .into();
    }
    if let Some(rest) = path.strip_prefix("/ocs/v2.php/apps/spreed/api/v1/chat/") {
        if let Some(token) = rest.strip_suffix("/mentions") {
            return format!("mentions:{token}");
        }
        if let Some(token) = rest.strip_suffix("/read") {
            return format!("marker:{token}");
        }
        if request.method == "POST" {
            return format!("send:{rest}");
        }
        if query_value(&request.target, "lookIntoFuture") == Some("1") {
            return format!("poll:{rest}");
        }
        if query_value(&request.target, "limit") == Some("50") {
            return format!("older:{rest}");
        }
        return format!("history:{rest}");
    }
    format!("other:{} {path}", request.method)
}

// --- response builders -----------------------------------------------------

fn caps_response(features: &[&str]) -> Response {
    let features = features
        .iter()
        .map(|feature| format!("\"{feature}\""))
        .collect::<Vec<_>>()
        .join(",");
    Response::ocs(&format!(
        "{{\"capabilities\":{{\"spreed\":{{\"features\":[{features}]}}}}}}"
    ))
}

fn rooms_response(rooms: &[(&str, &str, i64)]) -> Response {
    let items = rooms
        .iter()
        .map(|(token, name, activity)| {
            format!(
                "{{\"id\":\"{token}\",\"token\":\"{token}\",\"displayName\":\"{name}\",\"lastActivity\":{activity},\"isSensitive\":false,\"participantType\":\"3\",\"permissions\":128,\"lobbyState\":\"0\",\"canLeaveConversation\":true}}"
            )
        })
        .collect::<Vec<_>>()
        .join(",");
    Response::ocs(&format!("[{items}]"))
}

fn message_json(room: &str, id: &str, text: &str) -> String {
    let timestamp = id.parse::<i64>().unwrap_or(1);
    format!(
        "{{\"id\":\"{id}\",\"message\":\"{text}\",\"actorType\":\"users\",\"actorId\":\"alice\",\"actorDisplayName\":\"Alice\",\"messageType\":\"comment\",\"isReplyable\":true,\"timestamp\":{timestamp},\"token\":\"{room}\"}}"
    )
}

fn page_response(room: &str, messages: &[(&str, &str)], last_given: &str) -> Response {
    let items = messages
        .iter()
        .map(|(id, text)| message_json(room, id, text))
        .collect::<Vec<_>>()
        .join(",");
    Response::ocs(&format!("[{items}]")).header("X-Chat-Last-Given", last_given)
}

fn message_response(room: &str, id: &str, text: &str) -> Response {
    Response::ocs(&message_json(room, id, text))
}

// --- local-thread harness helpers -----------------------------------------

type Events = mpsc::UnboundedReceiver<DriverEvent>;

fn schedule(future: std::pin::Pin<Box<dyn Future<Output = ()>>>) -> bool {
    tokio::task::spawn_local(future);
    true
}

fn make_deadline() -> oneshot::Receiver<()> {
    let (mut tx, rx) = oneshot::channel();
    tokio::spawn(async move {
        tokio::select! {
            _ = tokio::time::sleep(TEST_DEADLINE) => { let _ = tx.send(()); }
            _ = tx.closed() => {}
        }
    });
    rx
}

async fn wait_oneshot<T>(rx: &mut oneshot::Receiver<T>, deadline: &mut oneshot::Receiver<()>) -> T {
    tokio::select! {
        value = &mut *rx => value.expect("expected latch"),
        _ = &mut *deadline => panic!("test deadline expired while waiting for latch"),
    }
}

async fn next_event(events: &mut Events, deadline: &mut oneshot::Receiver<()>) -> DriverEvent {
    tokio::select! {
        event = events.recv() => event.expect("driver event channel closed"),
        _ = &mut *deadline => panic!("test deadline expired while waiting for driver event"),
    }
}

async fn local_turn(deadline: &mut oneshot::Receiver<()>) {
    let (tx, rx) = oneshot::channel();
    tokio::task::spawn_local(async move {
        let _ = tx.send(());
    });
    tokio::select! {
        result = rx => result.expect("local turn"),
        _ = &mut *deadline => panic!("test deadline expired while turning the event loop"),
    }
}

async fn wait_disconnected(flag: &Arc<AtomicBool>, deadline: &mut oneshot::Receiver<()>) {
    loop {
        if flag.load(Ordering::SeqCst) {
            return;
        }
        local_turn(deadline).await;
    }
}

fn wait_disconnected_blocking(flag: &Arc<AtomicBool>, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while !flag.load(Ordering::SeqCst) {
        assert!(
            Instant::now() < deadline,
            "task did not disconnect before deadline"
        );
        std::thread::yield_now();
    }
}

async fn yield_until(deadline: &mut oneshot::Receiver<()>, mut ready: impl FnMut() -> bool) {
    loop {
        if ready() {
            return;
        }
        local_turn(deadline).await;
    }
}

async fn start_fixture(runtime: &Handle, deadline: &mut oneshot::Receiver<()>) -> Fixture {
    let mut task = Box::pin(runtime.spawn(Fixture::start()));
    tokio::select! {
        result = &mut task => result.expect("fixture task"),
        _ = &mut *deadline => panic!("test deadline expired starting fixture"),
    }
}

fn account(generation: u64) -> AccountIdentity {
    AccountIdentity {
        profile_id: "profile-1".to_owned(),
        generation,
        user_id: "alice".to_owned(),
    }
}

fn session_for(generation: u64) -> Rc<RefCell<Session>> {
    Rc::new(RefCell::new(Session::new(account(generation))))
}

fn account_session(base: &str) -> AccountSession {
    AccountSession::new(base, Credentials::new("alice", "secret"), "Alice", "alice")
}

fn connect_driver(runtime: &Handle, generation: u64, base: &str) -> (NetworkDriver, Events) {
    let (sender, receiver) = mpsc::unbounded_channel();
    let main_thread = std::thread::current().id();
    let callback: Rc<dyn Fn(DriverEvent)> = Rc::new(move |event| {
        assert_eq!(
            std::thread::current().id(),
            main_thread,
            "driver callback must run on the local event thread"
        );
        let _ = sender.send(event);
    });
    let driver = NetworkDriver::new(runtime.clone(), schedule, generation, callback);
    assert_eq!(driver.connect(account_session(base)), Ok(()));
    (driver, receiver)
}

fn connect_driver_with_callback(
    runtime: &Handle,
    generation: u64,
    base: &str,
    callback: Rc<dyn Fn(DriverEvent)>,
) -> NetworkDriver {
    let driver = NetworkDriver::new(runtime.clone(), schedule, generation, callback);
    assert_eq!(driver.connect(account_session(base)), Ok(()));
    driver
}

fn settle_rejected(session: &Rc<RefCell<Session>>, rejected: DispatchRejected) -> Update {
    let mut guard = session.borrow_mut();
    match rejected.settle(&mut guard) {
        Completion::Applied(update) => update,
        Completion::Stale => panic!("refused newly issued effect settled stale"),
    }
}

async fn await_ready(
    driver: &NetworkDriver,
    events: &mut Events,
    deadline: &mut oneshot::Receiver<()>,
) {
    match next_event(events, deadline).await {
        DriverEvent::Ready { generation, result } => {
            assert_eq!(generation, driver.generation());
            assert_eq!(result, Ok(()));
        }
        other => panic!("expected Ready, got {other:?}"),
    }
}

struct Boot {
    fixture: Fixture,
    driver: NetworkDriver,
    events: Events,
    session: Rc<RefCell<Session>>,
    deadline: oneshot::Receiver<()>,
}

impl Boot {
    async fn loaded_a(mut self) -> Self {
        load_room(
            &self.fixture,
            &self.driver,
            &self.session,
            &mut self.events,
            &mut self.deadline,
            "A",
            &[("1", "alpha-1")],
            "1",
        )
        .await;
        self
    }
}

async fn held_poll(
    fixture: &Fixture,
    driver: &NetworkDriver,
    session: &Rc<RefCell<Session>>,
    deadline: &mut oneshot::Receiver<()>,
    id: &str,
) -> Hold {
    let mut poll = fixture.hold(
        "poll:A",
        page_response("A", &[(id, &format!("alpha-{id}"))], id),
    );
    let effect = session.borrow_mut().request_poll().expect("poll effect");
    assert_eq!(driver.dispatch(effect), Ok(()));
    wait_oneshot(&mut poll.started, deadline).await;
    poll
}

async fn next_delivery(
    events: &mut Events,
    deadline: &mut oneshot::Receiver<()>,
    kind: RequestKind,
) -> Delivery {
    let event = next_event(events, deadline).await;
    let DriverEvent::Delivery(delivery) = event else {
        panic!("expected {kind:?}, got {event:?}")
    };
    assert_eq!(delivery.handle().kind, kind);
    delivery
}

async fn boot(
    runtime: &Handle,
    generation: u64,
    features: &[&str],
    rooms: &[(&str, &str, i64)],
) -> Boot {
    boot_on(runtime, runtime, generation, features, rooms).await
}

async fn boot_on(
    server_runtime: &Handle,
    driver_runtime: &Handle,
    generation: u64,
    features: &[&str],
    rooms: &[(&str, &str, i64)],
) -> Boot {
    let mut deadline = make_deadline();
    let fixture = start_fixture(server_runtime, &mut deadline).await;
    fixture.immediate("caps", caps_response(features));
    fixture.immediate("rooms", rooms_response(rooms));
    let (driver, mut events) = connect_driver(driver_runtime, generation, &fixture.base_url());
    await_ready(&driver, &mut events, &mut deadline).await;
    let session = session_for(generation);
    assert_eq!(driver.fetch_capabilities(), Ok(()));
    let rooms_effect = {
        let mut guard = session.borrow_mut();
        guard.begin_rooms_refresh().expect("rooms effect")
    };
    assert_eq!(driver.dispatch(rooms_effect), Ok(()));
    let mut capabilities_done = false;
    let mut rooms_done = false;
    while !(capabilities_done && rooms_done) {
        match next_event(&mut events, &mut deadline).await {
            DriverEvent::Capabilities {
                generation: event_generation,
                result: Ok(capabilities),
            } => {
                assert_eq!(event_generation, generation);
                capabilities_done = true;
                session.borrow_mut().set_capabilities(capabilities);
            }
            DriverEvent::Delivery(delivery) if delivery.handle().kind == RequestKind::Rooms => {
                rooms_done = true;
                match apply_delivery(&session, delivery) {
                    Completion::Applied(_) => {}
                    Completion::Stale => panic!("boot rooms delivery was stale"),
                }
            }
            other => panic!("unexpected boot event {other:?}"),
        }
    }
    Boot {
        fixture,
        driver,
        events,
        session,
        deadline,
    }
}

fn apply_delivery(session: &Rc<RefCell<Session>>, delivery: Delivery) -> Completion {
    let mut guard = session.borrow_mut();
    delivery.apply(&mut guard)
}

fn applied_update(session: &Rc<RefCell<Session>>, delivery: Delivery) -> Update {
    match apply_delivery(session, delivery) {
        Completion::Applied(update) => update,
        Completion::Stale => panic!("unexpected stale delivery"),
    }
}

fn select_effect(session: &Rc<RefCell<Session>>, token: &str) -> Effect {
    let mut guard = session.borrow_mut();
    match guard.select(token) {
        SelectOutcome::Selected(selection) => selection.effect.expect("history effect"),
        other => panic!("select failed: {other:?}"),
    }
}

fn row_ids(session: &Rc<RefCell<Session>>) -> Vec<String> {
    session
        .borrow()
        .timeline()
        .rows()
        .iter()
        .map(|row| row.id.clone())
        .collect()
}

fn manual_read(
    markers: &mut ReadMarkers,
    session: &Rc<RefCell<Session>>,
    room: &str,
) -> MarkerHandle {
    let guard = session.borrow();
    let handle = markers
        .begin_manual(&guard, room, ManualKind::Read, false)
        .expect("manual read marker handle");
    drop(guard);
    assert_eq!(handle.kind(), MarkerKind::ManualRead);
    handle
}

fn finish_manual(
    markers: &mut ReadMarkers,
    session: &Rc<RefCell<Session>>,
    handle: &MarkerHandle,
    success: bool,
) {
    let guard = session.borrow();
    assert!(markers.finish_manual(&guard, handle, success));
}

async fn retire_drained(
    driver: &NetworkDriver,
    events: &mut Events,
    deadline: &mut oneshot::Receiver<()>,
) {
    driver.retire();
    match next_event(events, deadline).await {
        DriverEvent::Drained { generation } => assert_eq!(generation, driver.generation()),
        other => panic!("expected Drained, got {other:?}"),
    }
    assert!(driver.is_drained());
    assert!(driver.is_retired());
}

#[allow(clippy::too_many_arguments)]
async fn load_room(
    fixture: &Fixture,
    driver: &NetworkDriver,
    session: &Rc<RefCell<Session>>,
    events: &mut Events,
    deadline: &mut oneshot::Receiver<()>,
    token: &str,
    messages: &[(&str, &str)],
    last_given: &str,
) {
    let mut hold = fixture.hold(
        &format!("history:{token}"),
        page_response(token, messages, last_given),
    );
    let effect = select_effect(session, token);
    assert_eq!(driver.dispatch(effect), Ok(()));
    wait_oneshot(&mut hold.started, deadline).await;
    let _ = hold.release.send(());
    let event = next_event(events, deadline).await;
    let delivery = match event {
        DriverEvent::Delivery(delivery) if delivery.handle().kind == RequestKind::History => {
            delivery
        }
        other => panic!("expected History delivery, got {other:?}"),
    };
    let _ = applied_update(session, delivery);
}

// --- scenarios -------------------------------------------------------------

async fn scenario_boot_concurrent(runtime: &Handle) {
    let mut deadline = make_deadline();
    let fixture = start_fixture(runtime, &mut deadline).await;
    let mut caps = fixture.hold("caps", caps_response(&["chat-read-marker"]));
    let mut rooms = fixture.hold(
        "rooms",
        rooms_response(&[("A", "Alpha", 20), ("B", "Beta", 10)]),
    );
    let (driver, mut events) = connect_driver(runtime, 1, &fixture.base_url());
    await_ready(&driver, &mut events, &mut deadline).await;
    assert_eq!(
        driver.connect(account_session(&fixture.base_url())),
        Err(Refusal::AlreadyConnected)
    );
    let session = session_for(1);
    let rooms_effect = {
        let mut guard = session.borrow_mut();
        guard.begin_rooms_refresh().expect("rooms effect")
    };
    assert_eq!(driver.fetch_capabilities(), Ok(()));
    assert_eq!(driver.dispatch(rooms_effect), Ok(()));

    // Both requests must already be live before either held response is released.
    wait_oneshot(&mut caps.started, &mut deadline).await;
    wait_oneshot(&mut rooms.started, &mut deadline).await;
    let live = fixture.requests();
    assert_eq!(live.len(), 2);
    assert_eq!(
        live.iter()
            .filter(|request| request.header("authorization").is_some())
            .count(),
        2
    );

    let _ = caps.release.send(());
    match next_event(&mut events, &mut deadline).await {
        DriverEvent::Capabilities {
            generation,
            result: Ok(capabilities),
        } => {
            assert_eq!(generation, 1);
            assert!(capabilities.supports("chat-read-marker"));
            session.borrow_mut().set_capabilities(capabilities);
        }
        other => panic!("expected Capabilities, got {other:?}"),
    }
    let _ = rooms.release.send(());
    let delivery = next_delivery(&mut events, &mut deadline, RequestKind::Rooms).await;
    let _ = applied_update(&session, delivery);
    assert_eq!(
        session.borrow().rooms().visible_tokens(),
        &["A".to_owned(), "B".to_owned()]
    );

    // Driver fetch_capabilities uses the uncached refresh: a second call is a
    // real network GET and delivers changed capabilities.
    let caps_requests = |fixture: &Fixture| {
        fixture
            .requests()
            .iter()
            .filter(|request| {
                request
                    .target
                    .starts_with("/ocs/v2.php/cloud/capabilities?")
            })
            .count()
    };
    assert_eq!(caps_requests(&fixture), 1);
    fixture.immediate("caps", caps_response(&["chat-unread"]));
    assert_eq!(driver.fetch_capabilities(), Ok(()));
    match next_event(&mut events, &mut deadline).await {
        DriverEvent::Capabilities {
            generation,
            result: Ok(changed),
        } => {
            assert_eq!(generation, 1);
            assert!(changed.supports("chat-unread"));
            assert!(!changed.supports("chat-read-marker"));
            session.borrow_mut().set_capabilities(changed);
        }
        other => panic!("expected refreshed Capabilities, got {other:?}"),
    }
    assert_eq!(caps_requests(&fixture), 2);

    let foreign_session = session_for(2);
    let foreign_effect = {
        let mut guard = foreign_session.borrow_mut();
        guard.begin_rooms_refresh().expect("foreign rooms effect")
    };
    let before = fixture.request_count();
    let rejected = driver
        .dispatch(foreign_effect)
        .expect_err("foreign generation must be rejected");
    assert_eq!(rejected.reason, Refusal::ForeignGeneration);
    assert_eq!(rejected.handle.generation, 2);
    assert_eq!(fixture.request_count(), before);

    driver.retire();
    match next_event(&mut events, &mut deadline).await {
        DriverEvent::Drained { generation } => assert_eq!(generation, 1),
        other => panic!("expected Drained, got {other:?}"),
    }
    assert!(driver.is_drained());
    assert!(driver.is_retired());
    assert!(!driver.is_ready());
    assert_eq!(
        driver.connect(account_session(&fixture.base_url())),
        Err(Refusal::Retired)
    );
    local_turn(&mut deadline).await;
    assert!(events.try_recv().is_err(), "no callback after Drained");

    // A replacement login uses a fresh driver and rejects old-generation effects.
    let before_replacement = fixture.request_count();
    let (replacement, mut replacement_events) = connect_driver(runtime, 2, &fixture.base_url());
    await_ready(&replacement, &mut replacement_events, &mut deadline).await;
    let old_session = session_for(1);
    let old_effect = {
        let mut guard = old_session.borrow_mut();
        guard.begin_rooms_refresh().expect("old rooms effect")
    };
    let rejected = replacement
        .dispatch(old_effect)
        .expect_err("old account handle must be rejected by replacement driver");
    assert_eq!(rejected.reason, Refusal::ForeignGeneration);
    assert_eq!(rejected.handle.generation, 1);
    assert_eq!(fixture.request_count(), before_replacement);
    replacement.retire();
    match next_event(&mut replacement_events, &mut deadline).await {
        DriverEvent::Drained { generation } => assert_eq!(generation, 2),
        other => panic!("expected replacement Drained, got {other:?}"),
    }
}

async fn scenario_history_poll_send_marker(runtime: &Handle) {
    let Boot {
        fixture,
        driver,
        mut events,
        session,
        mut deadline,
    } = boot(
        runtime,
        1,
        &["chat-read-marker"],
        &[("A", "Alpha", 20), ("B", "Beta", 10)],
    )
    .await
    .loaded_a()
    .await;
    let boot_requests = fixture.request_count();
    assert_eq!(row_ids(&session), vec!["1".to_owned()]);
    assert!(session.borrow().can_send());

    let mut authoring = Authoring::default();
    let _ = authoring.sign_in("profile-1");
    let _ = authoring.switch_room(Some("A"));
    authoring.set_writable(session.borrow().can_send());
    authoring.set_text("hello from test");

    let poll = held_poll(&fixture, &driver, &session, &mut deadline, "4").await;

    let mut send = fixture.hold("send:A", message_response("A", "3", "hello from test"));
    let reservation = driver
        .try_reserve_send()
        .expect("write slot must remain available under a held poll");
    let request = authoring
        .begin_send()
        .expect("begin_send after reservation");
    let send_id = request.id;
    let started = {
        let mut guard = session.borrow_mut();
        guard.send(request).expect("session send accepted")
    };
    assert!(started.follow_ups.is_empty());
    let send_handle = started.effect.handle().clone();
    assert_eq!(
        driver.dispatch_reserved(started.effect, reservation),
        Ok(())
    );
    wait_oneshot(&mut send.started, &mut deadline).await;

    let mut markers = ReadMarkers::new();
    let marker_handle = manual_read(&mut markers, &session, "A");
    assert_eq!(marker_handle.message_id, "1");
    let mut marker = fixture.hold("marker:A", Response::new(204));
    driver.mark(&marker_handle).expect("marker accepted");
    wait_oneshot(&mut marker.started, &mut deadline).await;
    let _ = marker.release.send(());
    match next_event(&mut events, &mut deadline).await {
        DriverEvent::ReadMarker { handle, result } => {
            assert_eq!(handle, marker_handle);
            assert_eq!(result, Ok(ChatWrite::default()));
        }
        other => panic!("expected ReadMarker, got {other:?}"),
    }
    finish_manual(&mut markers, &session, &marker_handle, true);

    let _ = send.release.send(());
    let delivery = next_delivery(&mut events, &mut deadline, RequestKind::Send).await;
    let update = applied_update(&session, delivery);
    assert_eq!(update.settled_sends.len(), 1);
    assert_eq!(update.settled_sends[0].id, send_id);
    assert_eq!(update.settled_sends[0].outcome, SendOutcome::Succeeded);
    assert!(authoring.send_succeeded(send_id));

    let sends = || {
        fixture
            .requests()
            .iter()
            .filter(|request| route_key(request) == "send:A")
            .count()
    };
    assert_eq!(sends(), 1);
    let duplicate = driver
        .dispatch(Effect::Send {
            send_at: None,
            handle: send_handle,
            request: talk_api::SendMessage::new("hello from test"),
        })
        .expect_err("duplicate send handle must be refused");
    assert_eq!(duplicate.reason, Refusal::Duplicate);
    assert_eq!(duplicate.handle.kind, RequestKind::Send);
    assert_eq!(sends(), 1, "no duplicate wire send");
    let mut hints = crate::sync::PollSchedule::new();
    assert!(hints.invalidate(&session.borrow(), Some("A")));
    assert!(!hints.invalidate(&session.borrow(), None));
    assert!(hints.push_due());
    assert!(
        hints
            .take_reload(&mut session.borrow_mut(), false)
            .is_none(),
        "do not preempt the poll"
    );

    let _ = poll.release.send(());
    let delivery = next_delivery(&mut events, &mut deadline, RequestKind::Poll).await;
    let _ = applied_update(&session, delivery);
    assert_eq!(row_ids(&session), vec!["1", "3", "4"]);

    let requests = fixture.requests();
    let tail = &requests[boot_requests..];
    assert_eq!(tail.len(), 3);
    assert!(
        tail[0]
            .target
            .starts_with("/ocs/v2.php/apps/spreed/api/v1/chat/A?")
    );
    assert_eq!(query_value(&tail[0].target, "lookIntoFuture"), Some("1"));
    assert_eq!(tail[1].method, "POST");
    assert!(
        tail[1]
            .target
            .starts_with("/ocs/v2.php/apps/spreed/api/v1/chat/A?")
    );
    assert!(tail[1].json()["message"] == "hello from test");
    assert_eq!(tail[2].method, "POST");
    assert!(
        tail[2]
            .target
            .starts_with("/ocs/v2.php/apps/spreed/api/v1/chat/A/read?")
    );
    assert_eq!(
        tail[2].json()["lastReadMessage"].as_str(),
        Some(marker_handle.message_id.as_str())
    );

    // The held poll has now finished. Defer until context exit, then send just once.
    assert!(hints.take_reload(&mut session.borrow_mut(), true).is_none());
    fixture.immediate("history:A", page_response("A", &[("4", "alpha-4")], "4"));
    let reload = hints.take_reload(&mut session.borrow_mut(), false).unwrap();
    driver.dispatch(reload).unwrap();
    let DriverEvent::Delivery(page) = next_event(&mut events, &mut deadline).await else {
        panic!("missing coalesced reload")
    };
    assert_eq!(page.handle().kind, RequestKind::History);
    applied_update(&session, page);
    assert!(
        hints
            .take_reload(&mut session.borrow_mut(), false)
            .is_none()
    );
    assert_eq!(fixture.request_count(), boot_requests + 4);
    let failure_handle = manual_read(&mut markers, &session, "A");
    let mut marker_failure = fixture.hold("marker:A", Response::text(500, "failed"));
    driver
        .mark(&failure_handle)
        .expect("failure marker accepted");
    wait_oneshot(&mut marker_failure.started, &mut deadline).await;
    let _ = marker_failure.release.send(());
    match next_event(&mut events, &mut deadline).await {
        DriverEvent::ReadMarker { handle, result } => {
            assert_eq!(handle, failure_handle);
            match result {
                Err(Failure::Api(error)) => assert_eq!(error.http_status, Some(500)),
                other => panic!("expected API failure, got {other:?}"),
            }
        }
        other => panic!("expected failed ReadMarker, got {other:?}"),
    }
    finish_manual(&mut markers, &session, &failure_handle, false);

    retire_drained(&driver, &mut events, &mut deadline).await;
}

async fn scenario_switch_a_b_a_and_preemption(runtime: &Handle) {
    let Boot {
        fixture,
        driver,
        mut events,
        session,
        mut deadline,
    } = boot(
        runtime,
        1,
        &["chat-read-marker"],
        &[("A", "Alpha", 20), ("B", "Beta", 10)],
    )
    .await;

    let mut a1 = fixture.hold("history:A", page_response("A", &[("1", "alpha-1")], "1"));
    let effect = select_effect(&session, "A");
    assert_eq!(driver.dispatch(effect), Ok(()));
    wait_oneshot(&mut a1.started, &mut deadline).await;

    let mut b1 = fixture.hold("history:B", page_response("B", &[("2", "beta-1")], "2"));
    let effect = select_effect(&session, "B");
    assert_eq!(driver.dispatch(effect), Ok(()));
    wait_oneshot(&mut b1.started, &mut deadline).await;
    wait_disconnected(&a1.disconnected, &mut deadline).await;

    let mut a2 = fixture.hold("history:A", page_response("A", &[("10", "alpha-2")], "10"));
    let effect = select_effect(&session, "A");
    assert_eq!(driver.dispatch(effect), Ok(()));
    wait_oneshot(&mut a2.started, &mut deadline).await;
    wait_disconnected(&b1.disconnected, &mut deadline).await;
    let _ = a2.release.send(());
    let delivery = next_delivery(&mut events, &mut deadline, RequestKind::History).await;
    let _ = applied_update(&session, delivery);
    assert_eq!(row_ids(&session), vec!["10".to_owned()]);
    assert!(
        events.try_recv().is_err(),
        "cancelled histories stay silent"
    );

    let mut authoring = Authoring::default();
    let _ = authoring.sign_in("profile-1");
    let _ = authoring.switch_room(Some("A"));
    authoring.set_writable(session.borrow().can_send());
    authoring.set_text("pending across switch");
    let mut send_a = fixture.hold(
        "send:A",
        message_response("A", "30", "pending across switch"),
    );
    let reservation = driver
        .try_reserve_send()
        .expect("write slot for switch send");
    let request = authoring.begin_send().expect("begin pending send");
    let send_id = request.id;
    let started = {
        let mut guard = session.borrow_mut();
        guard.send(request).expect("send in A accepted")
    };
    assert_eq!(
        driver.dispatch_reserved(started.effect, reservation),
        Ok(())
    );
    wait_oneshot(&mut send_a.started, &mut deadline).await;

    let mut b2 = fixture.hold("history:B", page_response("B", &[("20", "beta-2")], "20"));
    let effect = select_effect(&session, "B");
    assert_eq!(driver.dispatch(effect), Ok(()));
    wait_oneshot(&mut b2.started, &mut deadline).await;
    let _ = b2.release.send(());
    let delivery = next_delivery(&mut events, &mut deadline, RequestKind::History).await;
    let _ = applied_update(&session, delivery);
    assert_eq!(row_ids(&session), vec!["20".to_owned()]);

    let _ = send_a.release.send(());
    let delivery = next_delivery(&mut events, &mut deadline, RequestKind::Send).await;
    let update = applied_update(&session, delivery);
    assert_eq!(update.settled_sends.len(), 1);
    assert_eq!(update.settled_sends[0].outcome, SendOutcome::Succeeded);
    assert_eq!(update.ack, Some(AckOutcome::Superseded));
    assert!(authoring.send_succeeded(send_id));

    let _ = authoring.switch_room(Some("B"));
    authoring.set_writable(session.borrow().can_send());
    authoring.set_text("preempt send");
    let mut background = fixture.hold(
        "history:B",
        page_response("B", &[("21", "beta-background")], "21"),
    );
    let background_effect = {
        let mut guard = session.borrow_mut();
        guard.request_history().expect("background history")
    };
    assert!(matches!(background_effect, Effect::History { .. }));
    assert_eq!(driver.dispatch(background_effect), Ok(()));
    wait_oneshot(&mut background.started, &mut deadline).await;

    let mut send_b = fixture.hold("send:B", message_response("B", "40", "preempt send"));
    let mut poll_b = fixture.hold(
        "poll:B",
        Response::new(304).header("X-Chat-Last-Given", "20"),
    );
    let reservation = driver
        .try_reserve_send()
        .expect("write slot for preemption");
    let request = authoring.begin_send().expect("begin preempting send");
    let send_id_b = request.id;
    let started = {
        let mut guard = session.borrow_mut();
        guard.send(request).expect("preempting send accepted")
    };
    assert_eq!(started.follow_ups.len(), 1);
    assert!(matches!(started.follow_ups[0], Effect::Poll { .. }));
    assert_eq!(
        driver.dispatch_reserved(started.effect, reservation),
        Ok(())
    );
    assert_eq!(driver.dispatch(started.follow_ups[0].clone()), Ok(()));
    wait_oneshot(&mut send_b.started, &mut deadline).await;
    wait_oneshot(&mut poll_b.started, &mut deadline).await;
    wait_disconnected(&background.disconnected, &mut deadline).await;

    let _ = send_b.release.send(());
    let _ = poll_b.release.send(());
    let mut got_send = false;
    let mut got_poll = false;
    while !(got_send && got_poll) {
        match next_event(&mut events, &mut deadline).await {
            DriverEvent::Delivery(delivery) if delivery.handle().kind == RequestKind::Send => {
                assert!(!got_send);
                let update = applied_update(&session, delivery);
                assert_eq!(update.settled_sends[0].id, send_id_b);
                assert_eq!(update.settled_sends[0].outcome, SendOutcome::Succeeded);
                got_send = true;
            }
            DriverEvent::Delivery(delivery) if delivery.handle().kind == RequestKind::Poll => {
                assert!(!got_poll);
                let _ = applied_update(&session, delivery);
                got_poll = true;
            }
            other => panic!("unexpected preemption event {other:?}"),
        }
    }
    assert!(authoring.send_succeeded(send_id_b));
    assert!(events.try_recv().is_err());

    retire_drained(&driver, &mut events, &mut deadline).await;
}

async fn scenario_stale_401_survives_cancel(runtime: &Handle) {
    let Boot {
        fixture,
        driver,
        mut events,
        session,
        mut deadline,
    } = boot(runtime, 1, &["chat-read-marker"], &[("A", "Alpha", 20)])
        .await
        .loaded_a()
        .await;

    let mut markers = ReadMarkers::new();
    let marker_handle = manual_read(&mut markers, &session, "A");
    let mut marker = fixture.hold("marker:A", Response::new(204));
    driver.mark(&marker_handle).expect("pending marker");
    wait_oneshot(&mut marker.started, &mut deadline).await;

    fixture.immediate("poll:A", Response::text(401, "denied"));
    let poll_effect = {
        let mut guard = session.borrow_mut();
        guard.request_poll().expect("poll effect")
    };
    assert_eq!(driver.dispatch(poll_effect), Ok(()));

    // Hold the local event loop so the completed 401 cannot be delivered yet.
    let finish = Instant::now() + Duration::from_secs(5);
    while driver.finished_tasks_for_test() < 1 {
        assert!(Instant::now() < finish, "401 task did not complete");
        std::thread::yield_now();
    }
    driver.cancel_room("A");
    assert!(
        driver.finished_tasks_for_test() >= 1,
        "completed 401 must survive room cancellation"
    );
    wait_disconnected(&marker.disconnected, &mut deadline).await;

    let delivery = next_delivery(&mut events, &mut deadline, RequestKind::Poll).await;
    match &delivery {
        Delivery {
            result: Err(Failure::Api(error)),
            ..
        } => {
            assert_eq!(error.http_status, Some(401));
            assert_eq!(error.category, ErrorCategory::AuthenticationFailed);
        }
        other => panic!("expected API 401, got {other:?}"),
    }
    let update = applied_update(&session, delivery);
    assert!(update.account_rejected);
    assert!(session.borrow().is_rejected());
    yield_until(&mut deadline, || driver.live_tasks_for_test() == 0).await;
    assert!(events.try_recv().is_err(), "cancelled marker stays silent");

    retire_drained(&driver, &mut events, &mut deadline).await;
}

async fn scenario_admission_pressure(runtime: &Handle) {
    let Boot {
        fixture,
        driver,
        mut events,
        session,
        mut deadline,
    } = boot(
        runtime,
        1,
        &["chat-read-marker"],
        &[("A", "Alpha", 20), ("B", "Beta", 10)],
    )
    .await;
    load_room(
        &fixture,
        &driver,
        &session,
        &mut events,
        &mut deadline,
        "A",
        &[("5", "alpha-5")],
        "5",
    )
    .await;

    let mut poll = fixture.hold(
        "poll:A",
        Response::new(304).header("X-Chat-Last-Given", "5"),
    );
    let mut older = fixture.hold("older:A", page_response("A", &[("4", "older")], "4"));
    let poll_effect = {
        let mut guard = session.borrow_mut();
        guard.request_poll().expect("poll effect")
    };
    assert_eq!(driver.dispatch(poll_effect), Ok(()));
    let older_effect = {
        let mut guard = session.borrow_mut();
        guard.request_older().expect("older effect")
    };
    assert_eq!(driver.dispatch(older_effect), Ok(()));
    wait_oneshot(&mut poll.started, &mut deadline).await;
    wait_oneshot(&mut older.started, &mut deadline).await;
    assert_eq!(driver.fetch_capabilities(), Err(Refusal::Capacity));

    let mut markers = ReadMarkers::new();
    let refused_handle = manual_read(&mut markers, &session, "A");
    let reservation1 = driver.try_reserve_send().expect("write reservation 1");
    let _reservation2 = driver.try_reserve_send().expect("write reservation 2");
    let _reservation3 = driver.try_reserve_send().expect("write reservation 3");
    assert!(driver.try_reserve_send().is_none());
    let before_marker = fixture.request_count();
    assert_eq!(driver.mark(&refused_handle), Err(Refusal::Capacity));
    assert_eq!(fixture.request_count(), before_marker);
    // A newly issued refused marker handle is settled immediately; its
    // validated identity stays consumed so replay/mutation cannot reach wire,
    // and only a fresh id retries.
    finish_manual(&mut markers, &session, &refused_handle, false);
    assert_eq!(driver.mark(&refused_handle), Err(Refusal::Duplicate));
    let mut mutated_refused = refused_handle.clone();
    mutated_refused.room = "B".to_owned();
    assert_eq!(driver.mark(&mutated_refused), Err(Refusal::Duplicate));
    assert_eq!(fixture.request_count(), before_marker);

    drop(reservation1);
    let marker_handle = manual_read(&mut markers, &session, "A");
    assert!(marker_handle.id > refused_handle.id);
    let mut marker = fixture.hold("marker:A", Response::new(204));
    driver
        .mark(&marker_handle)
        .expect("released write slot admits fresh marker");
    wait_oneshot(&mut marker.started, &mut deadline).await;
    assert!(driver.try_reserve_send().is_none());
    let _ = marker.release.send(());
    match next_event(&mut events, &mut deadline).await {
        DriverEvent::ReadMarker { handle, result } => {
            assert_eq!(handle, marker_handle);
            assert_eq!(result, Ok(ChatWrite::default()));
        }
        other => panic!("expected ReadMarker, got {other:?}"),
    }
    finish_manual(&mut markers, &session, &marker_handle, true);

    // Keep write slots reserved while testing room-change admission.
    let _reservation4 = driver.try_reserve_send().expect("write reservation 4");
    assert!(driver.try_reserve_send().is_none());

    // A screen full of pictures cannot consume the reserved history slot.
    // Leaving A cancels those reads and starts the queued, still visible job.
    let selection = session.borrow().selection();
    let mut avatars = Vec::new();
    for _ in 0..super::MAX_PICTURES {
        avatars.push(driver.picture(
            "A".into(),
            selection,
            |_| Some(std::future::pending()),
            |_| Some(()),
            |result| assert_eq!(result, Ok(None)),
        ));
    }
    // Scrolling within A must also make room for a new visible avatar,
    // even if an offscreen fetch never receives a response.
    let (started, mut visible) = oneshot::channel();
    let _next = driver.picture(
        "A".into(),
        selection,
        move |_| {
            let _ = started.send(());
            Some(std::future::pending())
        },
        |_| Some(()),
        |result| assert_eq!(result, Ok(None)),
    );
    drop(avatars.pop());
    wait_oneshot(&mut visible, &mut deadline).await;
    let (started, mut decoding) = oneshot::channel();
    let (release, hold) = oneshot::channel();
    let _decode = driver.picture(
        "B".into(),
        None,
        |_| Some(async { Ok(vec![1]) }),
        move |_| {
            let _ = started.send(());
            hold.blocking_recv().ok()
        },
        |_| panic!("retired picture delivered"),
    );
    assert_eq!(driver.inner.state.borrow().pictures.len(), 1);

    let mut b_history = fixture.hold("history:B", page_response("B", &[("7", "beta-7")], "7"));
    let effect = select_effect(&session, "B");
    assert_eq!(driver.dispatch(effect), Ok(()));
    wait_oneshot(&mut b_history.started, &mut deadline).await;
    wait_oneshot(&mut decoding, &mut deadline).await;
    wait_disconnected(&poll.disconnected, &mut deadline).await;
    wait_disconnected(&older.disconnected, &mut deadline).await;
    let _ = b_history.release.send(());
    let delivery = next_delivery(&mut events, &mut deadline, RequestKind::History).await;
    let _ = applied_update(&session, delivery);
    assert_eq!(row_ids(&session), vec!["7".to_owned()]);

    driver.retire();
    local_turn(&mut deadline).await;
    assert!(!driver.is_drained(), "the decoder is still running");
    release.send(()).unwrap();
    retire_drained(&driver, &mut events, &mut deadline).await;
}

async fn scenario_rapid_switch_capacity(runtime: &Handle) {
    let Boot {
        fixture,
        driver,
        mut events,
        session,
        mut deadline,
    } = boot(
        runtime,
        1,
        &[],
        &[
            ("A", "Alpha", 50),
            ("B", "Beta", 40),
            ("C", "Gamma", 30),
            ("D", "Delta", 20),
            ("E", "Epsilon", 10),
        ],
    )
    .await;
    let mut holds = Vec::new();
    for token in ["A", "B", "C", "D", "E", "B", "C"] {
        holds.push(fixture.hold(&format!("history:{token}"), page_response(token, &[], "1")));
    }
    let first = select_effect(&session, "A");
    assert_eq!(driver.dispatch(first), Ok(()));
    // Canceled preloads retain their slots until the owner loop runs again.
    // Even then all four foreground requests must still be admitted.
    for token in ["B", "C"] {
        let core = session.borrow();
        driver
            .preload(super::Preload {
                selection: core.selection().unwrap(),
                room: token.into(),
                revision: core.rooms().revision(token).unwrap(),
            })
            .unwrap();
    }
    for token in ["B", "C", "D"] {
        let effect = select_effect(&session, token);
        assert_eq!(driver.dispatch(effect), Ok(()));
    }
    assert_eq!(driver.live_tasks_for_test(), 6);
    let effect = select_effect(&session, "E");
    let rejected = driver
        .dispatch(effect)
        .expect_err("room-change quota must refuse the fifth live selection");
    assert_eq!(rejected.reason, Refusal::Capacity);
    assert_eq!(rejected.handle.room.as_deref(), Some("E"));
    assert_eq!(driver.live_tasks_for_test(), 6);
    // Denied admission still supersedes read IO from the old selection.
    yield_until(&mut deadline, || driver.live_tasks_for_test() == 0).await;
    assert!(events.try_recv().is_err());
    let completion = {
        let mut guard = session.borrow_mut();
        guard.finish_page(
            &rejected.handle,
            Err::<MessagePage, _>(Failure::Category(ErrorCategory::Cancelled)),
        )
    };
    assert!(matches!(completion, Completion::Applied(_)));

    retire_drained(&driver, &mut events, &mut deadline).await;
    assert!(
        fixture
            .requests()
            .iter()
            .all(|request| !request.target.contains("/chat/E"))
    );
    drop(holds);
}

async fn scenario_cancel_selection_preserves_send(runtime: &Handle) {
    let Boot {
        fixture,
        driver,
        mut events,
        session,
        mut deadline,
    } = boot(runtime, 1, &[], &[("A", "Alpha", 20)])
        .await
        .loaded_a()
        .await;
    let selection = session.borrow().selection().expect("active selection");

    let poll = held_poll(&fixture, &driver, &session, &mut deadline, "2").await;

    let mut authoring = Authoring::default();
    let _ = authoring.sign_in("profile-1");
    let _ = authoring.switch_room(Some("A"));
    authoring.set_writable(session.borrow().can_send());
    authoring.set_text("survives cancel selection");
    let mut send = fixture.hold(
        "send:A",
        message_response("A", "3", "survives cancel selection"),
    );
    let reservation = driver.try_reserve_send().expect("write slot");
    let request = authoring.begin_send().expect("begin send");
    let send_id = request.id;
    let started = {
        let mut guard = session.borrow_mut();
        guard.send(request).expect("send while poll held")
    };
    assert_eq!(
        driver.dispatch_reserved(started.effect, reservation),
        Ok(())
    );
    wait_oneshot(&mut send.started, &mut deadline).await;

    driver.cancel_selection(selection);
    wait_disconnected(&poll.disconnected, &mut deadline).await;
    let _ = send.release.send(());
    let delivery = next_delivery(&mut events, &mut deadline, RequestKind::Send).await;
    let update = applied_update(&session, delivery);
    assert_eq!(update.settled_sends.len(), 1);
    assert_eq!(update.settled_sends[0].id, send_id);
    assert_eq!(update.settled_sends[0].outcome, SendOutcome::Succeeded);
    assert!(authoring.send_succeeded(send_id));
    yield_until(&mut deadline, || driver.live_tasks_for_test() == 0).await;
    assert!(events.try_recv().is_err(), "cancelled poll stays silent");

    retire_drained(&driver, &mut events, &mut deadline).await;
}

async fn scenario_refusal_settle_busy(runtime: &Handle) {
    let Boot {
        fixture,
        driver,
        mut events,
        session,
        mut deadline,
    } = boot(runtime, 1, &[], &[("A", "Alpha", 20), ("B", "Beta", 10)]).await;
    load_room(
        &fixture,
        &driver,
        &session,
        &mut events,
        &mut deadline,
        "A",
        &[("5", "alpha-5")],
        "5",
    )
    .await;
    let mut authoring = Authoring::default();
    let _ = authoring.sign_in("profile-1");
    let _ = authoring.switch_room(Some("A"));
    authoring.set_writable(session.borrow().can_send());

    // A scheduler that drops a job cannot start a send. Return its handle
    // for settlement, release the permit and restore the original editor.
    let refused = NetworkDriver::new(runtime.clone(), |_| true, 1, Rc::new(|_| unreachable!()));
    refused.inner.state.borrow_mut().client =
        Some(super::build_client(account_session(&fixture.base_url())).unwrap());
    let before = fixture.request_count();
    let permit = refused.try_reserve_send().unwrap();
    authoring.set_text("unscheduled");
    let selection = authoring.draft().selection;
    let send = authoring.begin_send().unwrap();
    let id = send.id;
    let started = session.borrow_mut().send(send).unwrap();
    let rejection = refused
        .dispatch_reserved(started.effect, permit)
        .unwrap_err();
    assert_eq!(rejection.reason, Refusal::SchedulerUnavailable);
    settle_rejected(&session, rejection);
    authoring.undo_send(id, selection, None);
    assert_eq!(authoring.draft().text, "unscheduled");
    assert_eq!(authoring.draft().selection, selection);
    let permits: Vec<_> = (0..super::MAX_WRITE_TASKS)
        .map(|_| refused.try_reserve_send().unwrap())
        .collect();
    assert!(refused.try_reserve_send().is_none());
    drop(permits);
    assert_eq!(refused.live_tasks_for_test(), 0);
    assert_eq!(fixture.request_count(), before);

    // A send preempting an accepted background history issues a Poll follow-up.
    let mut background = fixture.hold("history:A", page_response("A", &[("6", "bg")], "6"));
    let bg_effect = {
        let mut guard = session.borrow_mut();
        guard.request_history().expect("background history")
    };
    assert!(matches!(bg_effect, Effect::History { .. }));
    assert_eq!(driver.dispatch(bg_effect), Ok(()));
    wait_oneshot(&mut background.started, &mut deadline).await;
    authoring.set_text("preempt");
    let request = authoring.begin_send().expect("begin preempt send");
    let send_id = request.id;
    let started = {
        let mut guard = session.borrow_mut();
        guard.send(request).expect("send preempts history")
    };
    assert_eq!(started.follow_ups.len(), 1);
    assert!(matches!(started.follow_ups[0], Effect::Poll { .. }));
    let follow_up = started.follow_ups[0].clone();
    let send_handle = started.effect.handle().clone();
    let mut send_hold = fixture.hold("send:A", message_response("A", "8", "preempt"));
    assert_eq!(driver.dispatch(started.effect), Ok(()));
    wait_oneshot(&mut send_hold.started, &mut deadline).await;

    driver.shutdown();
    let rejected = driver
        .dispatch(follow_up)
        .expect_err("shutdown refuses preemptive follow-up");
    assert_eq!(rejected.reason, Refusal::Closed);
    let update = settle_rejected(&session, rejected);
    assert!(update.error.is_some());
    assert!(!update.account_rejected);

    // Follow-up settlement cleared Poll busy while the accepted send was still
    // pending; cleaning that send then proves each refusal path clears its core
    // busy state, with probes proving the core can issue again.
    let poll_effect = {
        let mut guard = session.borrow_mut();
        guard.request_poll().expect("follow-up settle cleared tail")
    };
    let rejected = driver
        .dispatch(poll_effect)
        .expect_err("shutdown refuses poll");
    let update = settle_rejected(&session, rejected);
    assert!(update.error.is_some());
    let cleanup_send = {
        let mut guard = session.borrow_mut();
        guard.abandon_send(&send_handle)
    };
    assert!(matches!(cleanup_send, Completion::Applied(_)));
    assert!(authoring.send_failed(send_id).is_ok());

    let history_effect = {
        let mut guard = session.borrow_mut();
        guard
            .request_history()
            .expect("poll settle cleared tail before history")
    };
    let rejected = driver
        .dispatch(history_effect)
        .expect_err("shutdown refuses history");
    let update = settle_rejected(&session, rejected);
    assert!(update.error.is_some());
    let poll_probe = {
        let mut guard = session.borrow_mut();
        guard.request_poll().expect("history settle cleared tail")
    };
    let rejected = driver
        .dispatch(poll_probe)
        .expect_err("shutdown refuses poll probe");
    let update = settle_rejected(&session, rejected);
    assert!(update.error.is_some());

    let older_effect = {
        let mut guard = session.borrow_mut();
        guard.request_older().expect("older effect")
    };
    let rejected = driver
        .dispatch(older_effect)
        .expect_err("shutdown refuses older");
    let update = settle_rejected(&session, rejected);
    assert!(update.error.is_some());
    let older_probe = {
        let mut guard = session.borrow_mut();
        guard
            .request_older()
            .expect("older settle cleared older_request")
    };
    let rejected = driver
        .dispatch(older_probe)
        .expect_err("shutdown refuses older probe");
    let update = settle_rejected(&session, rejected);
    assert!(update.error.is_some());

    let rooms_effect = {
        let mut guard = session.borrow_mut();
        guard.begin_rooms_refresh().expect("rooms effect")
    };
    let rejected = driver
        .dispatch(rooms_effect)
        .expect_err("shutdown refuses rooms");
    let update = settle_rejected(&session, rejected);
    assert!(update.error.is_some());
    let rooms_probe = {
        let mut guard = session.borrow_mut();
        guard
            .begin_rooms_refresh()
            .expect("rooms settle cleared rooms_request")
    };
    let rejected = driver
        .dispatch(rooms_probe)
        .expect_err("shutdown refuses rooms probe");
    let update = settle_rejected(&session, rejected);
    assert!(update.error.is_some());

    authoring.set_text("normal send");
    let request = authoring.begin_send().expect("begin normal send");
    let normal_id = request.id;
    let started = {
        let mut guard = session.borrow_mut();
        guard.send(request).expect("normal send accepted")
    };
    assert!(started.follow_ups.is_empty());
    let rejected = driver
        .dispatch(started.effect)
        .expect_err("shutdown refuses normal send");
    let update = settle_rejected(&session, rejected);
    assert_eq!(update.settled_sends[0].id, normal_id);
    assert_eq!(update.settled_sends[0].outcome, SendOutcome::Failed);
    assert!(authoring.send_failed(normal_id).is_ok());

    let request = authoring
        .begin_send()
        .expect("send failure settled authoring state");
    let retry_id = request.id;
    let retry_handle = {
        let mut guard = session.borrow_mut();
        guard
            .send(request)
            .expect("send settlement cleared session pending")
            .effect
            .handle()
            .clone()
    };
    let cleanup = {
        let mut guard = session.borrow_mut();
        guard.abandon_send(&retry_handle)
    };
    assert!(matches!(cleanup, Completion::Applied(_)));
    assert!(authoring.send_failed(retry_id).is_ok());

    yield_until(&mut deadline, || driver.is_drained()).await;
    local_turn(&mut deadline).await;
    assert!(events.try_recv().is_err(), "shutdown must not call back");
}

async fn scenario_drained_wait_and_fallback(runtime: &Handle) {
    let Boot {
        fixture,
        driver,
        mut events,
        session,
        mut deadline,
    } = boot(runtime, 1, &[], &[("A", "Alpha", 20)])
        .await
        .loaded_a()
        .await;
    let poll = held_poll(&fixture, &driver, &session, &mut deadline, "2").await;

    driver.retire();
    assert!(
        events.try_recv().is_err(),
        "no synchronous Drained while task is live"
    );
    assert!(!driver.is_drained());
    // Keep the local event loop blocked while the runtime aborts and the server
    // observes disconnect. The join listener cannot run until we yield.
    wait_disconnected_blocking(&poll.disconnected, Duration::from_secs(5));
    assert!(
        events.try_recv().is_err(),
        "Drained cannot be acknowledged before the join listener runs"
    );
    assert!(!driver.is_drained());
    yield_until(&mut deadline, || driver.is_drained()).await;
    match next_event(&mut events, &mut deadline).await {
        DriverEvent::Drained { generation } => assert_eq!(generation, 1),
        other => panic!("expected Drained after join, got {other:?}"),
    }
    assert!(driver.is_drained());
    local_turn(&mut deadline).await;
    assert!(events.try_recv().is_err());

    // Scheduling failure while no slots remain invokes the explicit fallback
    // callback outside any state borrow instead of losing Drained.
    let (sender, mut fallback_events) = mpsc::unbounded_channel();
    let callback: Rc<dyn Fn(DriverEvent)> = Rc::new(move |event| {
        let _ = sender.send(event);
    });
    let bare = NetworkDriver::new(runtime.clone(), |_| false, 7, callback);
    assert_eq!(
        bare.connect(account_session(&fixture.base_url())),
        Err(Refusal::SchedulerUnavailable)
    );
    assert_eq!(bare.live_tasks_for_test(), 0);
    bare.retire();
    match fallback_events.try_recv() {
        Ok(DriverEvent::Drained { generation }) => assert_eq!(generation, 7),
        other => panic!("expected fallback Drained, got {other:?}"),
    }
    assert!(fallback_events.try_recv().is_err());
    assert!(bare.is_drained());
}

async fn scenario_reentrant_callbacks(runtime: &Handle) {
    // Reentrant dispatch from a delivery callback has no outstanding state borrow.
    let mut deadline = make_deadline();
    let fixture = start_fixture(runtime, &mut deadline).await;
    fixture.immediate("rooms", rooms_response(&[("A", "Alpha", 20)]));
    fixture.immediate(
        "rooms",
        rooms_response(&[("A", "Alpha", 20), ("B", "Beta", 10)]),
    );
    let session = session_for(1);
    let slot: Rc<RefCell<Option<NetworkDriver>>> = Rc::new(RefCell::new(None));
    let fired = Rc::new(Cell::new(false));
    let (sender, mut events) = mpsc::unbounded_channel();
    let callback = {
        let slot = Rc::downgrade(&slot);
        let session = Rc::clone(&session);
        let fired = Rc::clone(&fired);
        let sender = sender.clone();
        let thread = std::thread::current().id();
        Rc::new(move |event: DriverEvent| {
            assert_eq!(std::thread::current().id(), thread);
            if !fired.get()
                && matches!(
                    &event,
                    DriverEvent::Delivery(Delivery {
                        handle: crate::session::RequestHandle {
                            kind: RequestKind::Rooms,
                            ..
                        },
                        ..
                    })
                )
            {
                fired.set(true);
                let delivery = match &event {
                    DriverEvent::Delivery(delivery) => delivery.clone(),
                    _ => unreachable!(),
                };
                let completion = {
                    let mut guard = session.borrow_mut();
                    delivery.apply(&mut guard)
                };
                assert!(matches!(completion, Completion::Applied(_)));
                let effect = {
                    let mut guard = session.borrow_mut();
                    guard.begin_rooms_refresh().expect("second rooms effect")
                };
                let driver = slot
                    .upgrade()
                    .and_then(|slot| slot.borrow().as_ref().cloned())
                    .expect("driver slot");
                assert_eq!(driver.dispatch(effect), Ok(()));
            }
            let _ = sender.send(event);
        }) as Rc<dyn Fn(DriverEvent)>
    };
    let driver = connect_driver_with_callback(runtime, 1, &fixture.base_url(), callback);
    *slot.borrow_mut() = Some(driver.clone());
    await_ready(&driver, &mut events, &mut deadline).await;
    let effect = {
        let mut guard = session.borrow_mut();
        guard.begin_rooms_refresh().expect("first rooms effect")
    };
    assert_eq!(driver.dispatch(effect), Ok(()));
    match next_event(&mut events, &mut deadline).await {
        DriverEvent::Delivery(Delivery {
            handle:
                crate::session::RequestHandle {
                    kind: RequestKind::Rooms,
                    ..
                },
            ..
        }) => {}
        other => panic!("expected first Rooms, got {other:?}"),
    }
    assert_eq!(session.borrow().rooms().visible_tokens(), ["A".to_owned()]);
    let delivery = next_delivery(&mut events, &mut deadline, RequestKind::Rooms).await;
    let _ = applied_update(&session, delivery);
    assert_eq!(
        session.borrow().rooms().visible_tokens(),
        ["A".to_owned(), "B".to_owned()]
    );
    retire_drained(&driver, &mut events, &mut deadline).await;

    // Reentrant retire from a callback emits Drained after the callback returns.
    let mut deadline = make_deadline();
    let fixture = start_fixture(runtime, &mut deadline).await;
    fixture.immediate("caps", caps_response(&["chat-read-marker"]));
    let slot: Rc<RefCell<Option<NetworkDriver>>> = Rc::new(RefCell::new(None));
    let fired = Rc::new(Cell::new(false));
    let (sender, mut events) = mpsc::unbounded_channel();
    let callback = {
        let slot = Rc::downgrade(&slot);
        let fired = Rc::clone(&fired);
        let sender = sender.clone();
        Rc::new(move |event: DriverEvent| {
            if !fired.get() && matches!(&event, DriverEvent::Capabilities { .. }) {
                fired.set(true);
                let driver = slot
                    .upgrade()
                    .and_then(|slot| slot.borrow().as_ref().cloned())
                    .expect("driver slot");
                driver.retire();
            }
            let _ = sender.send(event);
        }) as Rc<dyn Fn(DriverEvent)>
    };
    let driver = connect_driver_with_callback(runtime, 2, &fixture.base_url(), callback);
    *slot.borrow_mut() = Some(driver.clone());
    await_ready(&driver, &mut events, &mut deadline).await;
    assert_eq!(driver.fetch_capabilities(), Ok(()));
    match next_event(&mut events, &mut deadline).await {
        DriverEvent::Capabilities { .. } => {}
        other => panic!("expected Capabilities, got {other:?}"),
    }
    match next_event(&mut events, &mut deadline).await {
        DriverEvent::Drained { generation } => assert_eq!(generation, 2),
        other => panic!("expected Drained after callback retire, got {other:?}"),
    }
    assert!(driver.is_drained());
    local_turn(&mut deadline).await;
    assert!(events.try_recv().is_err());

    // Reentrant shutdown from a callback suppresses all later events.
    let mut deadline = make_deadline();
    let fixture = start_fixture(runtime, &mut deadline).await;
    fixture.immediate("caps", caps_response(&["chat-read-marker"]));
    let slot: Rc<RefCell<Option<NetworkDriver>>> = Rc::new(RefCell::new(None));
    let fired = Rc::new(Cell::new(false));
    let (sender, mut events) = mpsc::unbounded_channel();
    let callback = {
        let slot = Rc::downgrade(&slot);
        let fired = Rc::clone(&fired);
        let sender = sender.clone();
        Rc::new(move |event: DriverEvent| {
            if !fired.get() && matches!(&event, DriverEvent::Capabilities { .. }) {
                fired.set(true);
                let driver = slot
                    .upgrade()
                    .and_then(|slot| slot.borrow().as_ref().cloned())
                    .expect("driver slot");
                driver.shutdown();
            }
            let _ = sender.send(event);
        }) as Rc<dyn Fn(DriverEvent)>
    };
    let driver = connect_driver_with_callback(runtime, 3, &fixture.base_url(), callback);
    *slot.borrow_mut() = Some(driver.clone());
    await_ready(&driver, &mut events, &mut deadline).await;
    assert_eq!(driver.fetch_capabilities(), Ok(()));
    match next_event(&mut events, &mut deadline).await {
        DriverEvent::Capabilities { .. } => {}
        other => panic!("expected Capabilities, got {other:?}"),
    }
    yield_until(&mut deadline, || driver.is_drained()).await;
    local_turn(&mut deadline).await;
    assert!(
        events.try_recv().is_err(),
        "shutdown callback emits nothing more"
    );
    assert!(!driver.is_ready());
}

async fn scenario_marker_handle_validation(runtime: &Handle) {
    let Boot {
        fixture,
        driver,
        mut events,
        session,
        mut deadline,
    } = boot(
        runtime,
        1,
        &["chat-read-marker", "chat-unread"],
        &[("A", "Alpha", 20)],
    )
    .await
    .loaded_a()
    .await;

    let mut markers = ReadMarkers::new();
    let handle = manual_read(&mut markers, &session, "A");
    assert!(handle.id > 0);
    let before = fixture.request_count();

    let mut foreign = handle.clone();
    foreign.generation += 1;
    assert_eq!(driver.mark(&foreign), Err(Refusal::ForeignGeneration));
    let mut zero = handle.clone();
    zero.id = 0;
    assert_eq!(driver.mark(&zero), Err(Refusal::InvalidHandle));
    let mut blank_room = handle.clone();
    blank_room.room.clear();
    assert_eq!(driver.mark(&blank_room), Err(Refusal::InvalidRequest));
    let mut blank_message = handle.clone();
    blank_message.message_id.clear();
    assert_eq!(driver.mark(&blank_message), Err(Refusal::InvalidRequest));
    let mut leading_zero = handle.clone();
    leading_zero.message_id = "01".to_owned();
    assert_eq!(driver.mark(&leading_zero), Err(Refusal::InvalidRequest));

    let mut unread_markers = ReadMarkers::new();
    let unread = {
        let guard = session.borrow();
        let unread = unread_markers
            .begin_manual(&guard, "A", ManualKind::Unread, false)
            .expect("manual unread handle");
        drop(guard);
        assert_eq!(unread.kind(), MarkerKind::ManualUnread);
        unread
    };
    let mut invalid = unread.clone();
    invalid.message_id = "1".into();
    assert_eq!(driver.mark(&invalid), Err(Refusal::InvalidRequest));
    finish_manual(&mut unread_markers, &session, &unread, false);
    assert_eq!(
        fixture.request_count(),
        before,
        "validation refusals must not start IO"
    );

    let mut marker = fixture.hold("marker:A", Response::new(204));
    driver.mark(&handle).expect("valid marker accepted");
    wait_oneshot(&mut marker.started, &mut deadline).await;
    let after_start = fixture.request_count();
    assert_eq!(driver.mark(&handle), Err(Refusal::Duplicate));
    let mut mutated_active = handle.clone();
    mutated_active.room = "B".to_owned();
    assert_eq!(driver.mark(&mutated_active), Err(Refusal::Duplicate));
    assert_eq!(fixture.request_count(), after_start);
    let _ = marker.release.send(());
    match next_event(&mut events, &mut deadline).await {
        DriverEvent::ReadMarker {
            handle: event_handle,
            result,
        } => {
            assert_eq!(event_handle, handle);
            assert_eq!(result, Ok(ChatWrite::default()));
        }
        other => panic!("expected ReadMarker, got {other:?}"),
    }
    finish_manual(&mut markers, &session, &handle, true);

    // High-water survives delivery; fresh ids advance while replayed or
    // mutated same-id handles never reach the wire.
    let after_delivery = fixture.request_count();
    assert_eq!(driver.mark(&handle), Err(Refusal::Duplicate));
    let mut mutated_delivered = handle.clone();
    mutated_delivered.room = "B".to_owned();
    assert_eq!(driver.mark(&mutated_delivered), Err(Refusal::Duplicate));
    assert_eq!(fixture.request_count(), after_delivery);

    let fresh = manual_read(&mut markers, &session, "A");
    assert!(fresh.id > handle.id);
    let mut second = fixture.hold("marker:A", Response::new(204));
    driver.mark(&fresh).expect("fresh marker accepted");
    wait_oneshot(&mut second.started, &mut deadline).await;
    let during_fresh = fixture.request_count();
    assert_eq!(driver.mark(&handle), Err(Refusal::Duplicate));
    assert_eq!(driver.mark(&fresh), Err(Refusal::Duplicate));
    let mut mutated_fresh = fresh.clone();
    mutated_fresh.room = "B".to_owned();
    assert_eq!(driver.mark(&mutated_fresh), Err(Refusal::Duplicate));
    assert_eq!(fixture.request_count(), during_fresh);
    let _ = second.release.send(());
    match next_event(&mut events, &mut deadline).await {
        DriverEvent::ReadMarker {
            handle: event_handle,
            result,
        } => {
            assert_eq!(event_handle, fresh);
            assert_eq!(result, Ok(ChatWrite::default()));
        }
        other => panic!("expected ReadMarker, got {other:?}"),
    }
    finish_manual(&mut markers, &session, &fresh, true);

    retire_drained(&driver, &mut events, &mut deadline).await;
}

async fn scenario_send_high_water_mark(runtime: &Handle) {
    let Boot {
        fixture,
        driver,
        mut events,
        session,
        mut deadline,
    } = boot(runtime, 1, &[], &[("A", "Alpha", 20), ("B", "Beta", 10)])
        .await
        .loaded_a()
        .await;
    let mut authoring = Authoring::default();
    let _ = authoring.sign_in("profile-1");
    let _ = authoring.switch_room(Some("A"));
    authoring.set_writable(session.borrow().can_send());
    authoring.set_text("first send");
    let mut send_a = fixture.hold("send:A", message_response("A", "5", "first send"));
    let reservation_a = driver.try_reserve_send().expect("write slot A");
    let request_a = authoring.begin_send().expect("begin send A");
    let send_id_a = request_a.id;
    let started_a = {
        let mut guard = session.borrow_mut();
        guard.send(request_a).expect("send A accepted")
    };
    let replay_a = started_a.effect.clone();
    let handle_a = started_a.effect.handle().clone();
    assert_eq!(
        driver.dispatch_reserved(started_a.effect, reservation_a),
        Ok(())
    );
    wait_oneshot(&mut send_a.started, &mut deadline).await;

    load_room(
        &fixture,
        &driver,
        &session,
        &mut events,
        &mut deadline,
        "B",
        &[("10", "beta-1")],
        "10",
    )
    .await;
    let _ = authoring.switch_room(Some("B"));
    authoring.set_writable(session.borrow().can_send());
    authoring.set_text("second send");
    let mut send_b = fixture.hold("send:B", message_response("B", "20", "second send"));
    let reservation_b = driver.try_reserve_send().expect("write slot B");
    let request_b = authoring.begin_send().expect("begin send B");
    let send_id_b = request_b.id;
    let started_b = {
        let mut guard = session.borrow_mut();
        guard.send(request_b).expect("send B accepted")
    };
    let replay_b = started_b.effect.clone();
    let handle_b = started_b.effect.handle().clone();
    assert!(handle_b.request > handle_a.request);
    assert_eq!(
        driver.dispatch_reserved(started_b.effect, reservation_b),
        Ok(())
    );
    wait_oneshot(&mut send_b.started, &mut deadline).await;

    // Concurrent sends complete out of order; both valid settlements succeed.
    let _ = send_b.release.send(());
    let delivery = next_delivery(&mut events, &mut deadline, RequestKind::Send).await;
    let update = applied_update(&session, delivery);
    assert_eq!(update.settled_sends[0].id, send_id_b);
    assert_eq!(update.settled_sends[0].outcome, SendOutcome::Succeeded);
    assert!(authoring.send_succeeded(send_id_b));

    let _ = send_a.release.send(());
    let delivery = next_delivery(&mut events, &mut deadline, RequestKind::Send).await;
    let update = applied_update(&session, delivery);
    assert_eq!(update.settled_sends[0].id, send_id_a);
    assert_eq!(update.settled_sends[0].outcome, SendOutcome::Succeeded);
    assert_eq!(update.ack, Some(AckOutcome::Superseded));
    assert!(authoring.send_succeeded(send_id_a));

    let sends_before = fixture
        .requests()
        .iter()
        .filter(|request| request.method == "POST")
        .count();
    assert_eq!(sends_before, 2);
    let rejected_a = driver
        .dispatch(replay_a)
        .expect_err("earlier send is rejected after any newer send");
    assert_eq!(rejected_a.reason, Refusal::Duplicate);
    assert_eq!(rejected_a.handle.request, handle_a.request);
    let rejected_b = driver
        .dispatch(replay_b)
        .expect_err("equal high-water send is rejected before wire");
    assert_eq!(rejected_b.reason, Refusal::Duplicate);
    assert_eq!(rejected_b.handle.request, handle_b.request);
    let sends_after = fixture
        .requests()
        .iter()
        .filter(|request| request.method == "POST")
        .count();
    assert_eq!(sends_after, sends_before, "stale sends must not reach wire");

    retire_drained(&driver, &mut events, &mut deadline).await;
}

async fn scenario_replay_settle_inert(runtime: &Handle) {
    let Boot {
        fixture,
        driver,
        mut events,
        session,
        mut deadline,
    } = boot(runtime, 1, &[], &[("A", "Alpha", 20)])
        .await
        .loaded_a()
        .await;

    // Hold both a Poll and a Send live.
    let mut poll = fixture.hold(
        "poll:A",
        Response::new(304).header("X-Chat-Last-Given", "1"),
    );
    let poll_effect = {
        let mut guard = session.borrow_mut();
        guard.request_poll().expect("poll effect")
    };
    let replay_poll = poll_effect.clone();
    assert_eq!(driver.dispatch(poll_effect), Ok(()));
    wait_oneshot(&mut poll.started, &mut deadline).await;

    let mut authoring = Authoring::default();
    let _ = authoring.sign_in("profile-1");
    let _ = authoring.switch_room(Some("A"));
    authoring.set_writable(session.borrow().can_send());
    authoring.set_text("held send");
    let mut send = fixture.hold("send:A", message_response("A", "3", "held send"));
    let reservation = driver.try_reserve_send().expect("write slot");
    let request = authoring.begin_send().expect("begin send");
    let send_id = request.id;
    let started = {
        let mut guard = session.borrow_mut();
        guard.send(request).expect("send accepted")
    };
    assert!(started.follow_ups.is_empty());
    let replay_send = started.effect.clone();
    let send_handle = started.effect.handle().clone();
    assert_eq!(
        driver.dispatch_reserved(started.effect, reservation),
        Ok(())
    );
    wait_oneshot(&mut send.started, &mut deadline).await;

    let invalid = driver
        .dispatch(Effect::Rooms {
            handle: send_handle.clone(),
            request: Default::default(),
        })
        .unwrap_err();
    assert_eq!(invalid.reason, Refusal::InvalidHandle);
    assert_eq!(invalid.settle(&mut session.borrow_mut()), Completion::Stale);

    // Replaying held Poll/Send (including with an invalid reservation) and
    // foreign handles is inert on settle and never clears live core state.
    let rejected = driver
        .dispatch(replay_poll)
        .expect_err("held poll replay refused");
    assert_eq!(rejected.reason, Refusal::StaleHandle);
    let completion = {
        let mut guard = session.borrow_mut();
        rejected.settle(&mut guard)
    };
    assert_eq!(completion, Completion::Stale);

    let rejected = driver
        .dispatch(replay_send.clone())
        .expect_err("held send replay refused");
    assert_eq!(rejected.reason, Refusal::Duplicate);
    let completion = {
        let mut guard = session.borrow_mut();
        rejected.settle(&mut guard)
    };
    assert_eq!(completion, Completion::Stale);

    let invalid_reservation = super::SendReservation(std::rc::Weak::new());
    let rejected = driver
        .dispatch_reserved(replay_send, invalid_reservation)
        .expect_err("replay with invalid reservation still refused as duplicate");
    assert_eq!(rejected.reason, Refusal::Duplicate);
    let completion = {
        let mut guard = session.borrow_mut();
        rejected.settle(&mut guard)
    };
    assert_eq!(completion, Completion::Stale);

    let foreign_session = session_for(2);
    let foreign_effect = {
        let mut guard = foreign_session.borrow_mut();
        guard.begin_rooms_refresh().expect("foreign rooms")
    };
    let before_foreign = fixture.request_count();
    let rejected = driver
        .dispatch(foreign_effect)
        .expect_err("foreign handle refused");
    assert_eq!(rejected.reason, Refusal::ForeignGeneration);
    let completion = {
        let mut guard = session.borrow_mut();
        rejected.settle(&mut guard)
    };
    assert_eq!(completion, Completion::Stale);
    assert_eq!(fixture.request_count(), before_foreign);

    // Original operations still complete exactly once.
    let _ = poll.release.send(());
    let delivery = next_delivery(&mut events, &mut deadline, RequestKind::Poll).await;
    let update = applied_update(&session, delivery);
    assert!(update.error.is_none());
    let _ = send.release.send(());
    let delivery = next_delivery(&mut events, &mut deadline, RequestKind::Send).await;
    assert_eq!(delivery.handle(), &send_handle);
    let update = applied_update(&session, delivery);
    assert_eq!(update.settled_sends.len(), 1);
    assert_eq!(update.settled_sends[0].id, send_id);
    assert_eq!(update.settled_sends[0].outcome, SendOutcome::Succeeded);
    assert!(authoring.send_succeeded(send_id));
    assert!(events.try_recv().is_err());

    // A fresh validated send refused only by invalid reservation is settled
    // once, and its abandoned effect cannot be resubmitted afterward.
    authoring.set_text("fresh invalid reservation");
    let request = authoring.begin_send().expect("begin second send");
    let second_id = request.id;
    let started = {
        let mut guard = session.borrow_mut();
        guard.send(request).expect("second send accepted")
    };
    let abandoned = started.effect.clone();
    let invalid_reservation = super::SendReservation(std::rc::Weak::new());
    let sends_before = fixture
        .requests()
        .iter()
        .filter(|request| request.method == "POST")
        .count();
    let rejected = driver
        .dispatch_reserved(started.effect, invalid_reservation)
        .expect_err("fresh invalid reservation refused");
    assert_eq!(rejected.reason, Refusal::InvalidReservation);
    let update = settle_rejected(&session, rejected);
    assert_eq!(update.settled_sends[0].id, second_id);
    assert_eq!(update.settled_sends[0].outcome, SendOutcome::Failed);
    assert!(authoring.send_failed(second_id).is_ok());
    let rejected = driver
        .dispatch(abandoned)
        .expect_err("abandoned send must not resubmit");
    assert_eq!(rejected.reason, Refusal::Duplicate);
    let completion = {
        let mut guard = session.borrow_mut();
        rejected.settle(&mut guard)
    };
    assert_eq!(completion, Completion::Stale);
    assert_eq!(
        fixture
            .requests()
            .iter()
            .filter(|request| request.method == "POST")
            .count(),
        sends_before
    );

    // Equivalent capacity refusal also consumes send identity before capacity.
    let _reservations = [
        driver.try_reserve_send().expect("write reservation 1"),
        driver.try_reserve_send().expect("write reservation 2"),
        driver.try_reserve_send().expect("write reservation 3"),
    ];
    authoring.set_text("capacity refused send");
    let request = authoring.begin_send().expect("begin capacity send");
    let capacity_id = request.id;
    let started = {
        let mut guard = session.borrow_mut();
        guard.send(request).expect("capacity send accepted")
    };
    let capacity_effect = started.effect.clone();
    let rejected = driver
        .dispatch(started.effect)
        .expect_err("write quota refuses send");
    assert_eq!(rejected.reason, Refusal::Capacity);
    let update = settle_rejected(&session, rejected);
    assert_eq!(update.settled_sends[0].id, capacity_id);
    assert_eq!(update.settled_sends[0].outcome, SendOutcome::Failed);
    assert!(authoring.send_failed(capacity_id).is_ok());
    drop(_reservations);
    let rejected = driver
        .dispatch(capacity_effect)
        .expect_err("capacity-refused send remains consumed after freeing quota");
    assert_eq!(rejected.reason, Refusal::Duplicate);
    let completion = {
        let mut guard = session.borrow_mut();
        rejected.settle(&mut guard)
    };
    assert_eq!(completion, Completion::Stale);

    retire_drained(&driver, &mut events, &mut deadline).await;
}

async fn scenario_mark_unread_round_trip(runtime: &Handle) {
    let Boot {
        fixture,
        driver,
        mut events,
        session,
        mut deadline,
    } = boot(
        runtime,
        1,
        &["chat-read-marker", "chat-unread"],
        &[("A", "Alpha", 20)],
    )
    .await
    .loaded_a()
    .await;

    let mut markers = ReadMarkers::new();
    let read_handle = manual_read(&mut markers, &session, "A");
    let mut invalid = read_handle.clone();
    invalid.message_id.clear();
    assert_eq!(driver.mark(&invalid), Err(Refusal::InvalidRequest));
    finish_manual(&mut markers, &session, &read_handle, false);

    let unread = {
        let guard = session.borrow();
        markers
            .begin_manual(&guard, "A", ManualKind::Unread, false)
            .expect("manual unread handle")
    };
    assert_eq!(unread.kind(), MarkerKind::ManualUnread);
    assert!(unread.message_id.is_empty());
    assert!(unread.id > read_handle.id);
    let mut invalid = unread.clone();
    invalid.message_id = "1".to_owned();
    let before = fixture.request_count();
    assert_eq!(driver.mark(&invalid), Err(Refusal::InvalidRequest));
    assert_eq!(fixture.request_count(), before);

    // Successful real DELETE completion preserves the exact manual handle.
    let mut success = fixture.hold("marker:A", Response::new(204));
    driver.mark(&unread).expect("unread accepted");
    wait_oneshot(&mut success.started, &mut deadline).await;
    let request = fixture.requests().pop().expect("unread request");
    assert_eq!(request.method, "DELETE");
    assert_eq!(
        request.target,
        "/ocs/v2.php/apps/spreed/api/v1/chat/A/read?format=json"
    );
    assert!(request.body.is_empty());
    let _ = success.release.send(());
    match next_event(&mut events, &mut deadline).await {
        DriverEvent::ReadMarker { handle, result } => {
            assert_eq!(handle, unread);
            assert_eq!(result, Ok(ChatWrite::default()));
        }
        other => panic!("expected unread ReadMarker, got {other:?}"),
    }
    finish_manual(&mut markers, &session, &unread, true);

    let after_success = fixture.request_count();
    assert_eq!(driver.mark(&unread), Err(Refusal::Duplicate));
    let mut mutated = unread.clone();
    mutated.room = "B".to_owned();
    assert_eq!(driver.mark(&mutated), Err(Refusal::Duplicate));
    assert_eq!(fixture.request_count(), after_success);

    // Auth-denial failure uses the same DELETE route, exact handle and event.
    let failed = {
        let guard = session.borrow();
        markers
            .begin_manual(&guard, "A", ManualKind::Unread, false)
            .expect("second manual unread handle")
    };
    assert!(failed.id > unread.id);
    let mut denied = fixture.hold("marker:A", Response::text(401, "denied"));
    driver.mark(&failed).expect("second unread accepted");
    wait_oneshot(&mut denied.started, &mut deadline).await;
    let request = fixture.requests().pop().expect("denied request");
    assert_eq!(request.method, "DELETE");
    assert_eq!(
        request.target,
        "/ocs/v2.php/apps/spreed/api/v1/chat/A/read?format=json"
    );
    let _ = denied.release.send(());
    match next_event(&mut events, &mut deadline).await {
        DriverEvent::ReadMarker { handle, result } => {
            assert_eq!(handle, failed);
            match result {
                Err(Failure::Api(error)) => {
                    assert_eq!(error.http_status, Some(401));
                    assert_eq!(error.category, ErrorCategory::AuthenticationFailed);
                }
                other => panic!("expected API 401, got {other:?}"),
            }
        }
        other => panic!("expected failed unread ReadMarker, got {other:?}"),
    }
    finish_manual(&mut markers, &session, &failed, false);

    let marker_requests: Vec<_> = fixture
        .requests()
        .into_iter()
        .filter(|request| request.target.contains("/chat/A/read?"))
        .collect();
    assert_eq!(marker_requests.len(), 2);
    assert!(
        marker_requests
            .iter()
            .all(|request| request.method == "DELETE" && request.body.is_empty())
    );

    retire_drained(&driver, &mut events, &mut deadline).await;
}

async fn scenario_owner_retirement(runtime: &Handle) {
    let Boot {
        fixture,
        driver,
        mut events,
        session,
        mut deadline,
    } = boot(runtime, 1, &["chat-read-marker"], &[("A", "Alpha", 20)])
        .await
        .loaded_a()
        .await;
    let poll = held_poll(&fixture, &driver, &session, &mut deadline, "2").await;
    // A held detail read must not claim a write reservation or block a new
    // visit to the same ballot after cancellation.
    driver
        .action(
            Some("A".into()),
            super::Action::Ballot("1".into()),
            std::future::pending::<Result<(), Failure>>(),
            |_| panic!("cancelled detail published"),
        )
        .unwrap();
    for action in [
        super::Action::Ballot("2".into()),
        super::Action::Message("1".into()),
    ] {
        assert_eq!(
            driver.action(
                Some("A".into()),
                action,
                std::future::pending::<Result<(), Failure>>(),
                |_| unreachable!()
            ),
            Err(Refusal::Capacity)
        );
    }
    let writes: Vec<_> = (0..super::MAX_WRITE_TASKS)
        .map(|_| driver.try_reserve_send().unwrap())
        .collect();
    drop(writes);
    assert!(driver.defer_ballot("A", "2", || panic!("stale room action")));
    let (other, mut other_rx) = oneshot::channel();
    assert!(driver.defer_ballot("B", "2", move || other.send(()).unwrap()));
    assert!(driver.defer_ballot("C", "2", || panic!("revoked ballot")));
    driver.cancel_room("C");
    driver.cancel_actions("A");
    let (retry, mut admitted) = oneshot::channel();
    assert!(driver.defer_ballot("A", "1", move || retry.send(()).unwrap()));
    wait_oneshot(&mut other_rx, &mut deadline).await;
    wait_oneshot(&mut admitted, &mut deadline).await;
    assert!(!driver.defer_ballot("A", "1", || panic!("free slot must not queue")));

    // A detail refresh waits for a vote or close on that row, without blocking others.
    driver
        .action(
            Some("A".into()),
            super::Action::Message("1".into()),
            async { Ok(()) },
            |_| {},
        )
        .unwrap();
    let (retry, mut admitted) = oneshot::channel();
    assert!(driver.defer_ballot("A", "1", move || retry.send(()).unwrap()));
    assert!(!driver.defer_ballot("A", "2", || unreachable!()));
    wait_oneshot(&mut admitted, &mut deadline).await;

    let cancel = Arc::new(AtomicBool::new(false));
    let (release, hold) = oneshot::channel();
    driver
        .action(
            Some("A".into()),
            super::Action::FileRead(cancel.clone()),
            async move {
                tokio::task::spawn_blocking(move || hold.blocking_recv().unwrap())
                    .await
                    .unwrap();
                Ok(())
            },
            |_| panic!("retired read published"),
        )
        .unwrap();
    driver.retire();
    assert!(cancel.load(Ordering::Acquire));
    local_turn(&mut deadline).await;
    assert!(!driver.is_drained());
    release.send(()).unwrap();
    assert!(!driver.is_ready());
    assert!(driver.is_retired());
    assert_eq!(driver.fetch_capabilities(), Err(Refusal::Retired));
    assert!(driver.try_reserve_send().is_none());
    assert!(
        events.try_recv().is_err(),
        "no synchronous Drained while task is live"
    );
    assert!(!driver.is_drained());
    wait_disconnected_blocking(&poll.disconnected, Duration::from_secs(5));
    assert!(
        events.try_recv().is_err(),
        "Drained waits for the join listener to run"
    );
    assert!(!driver.is_drained());
    yield_until(&mut deadline, || driver.is_drained()).await;
    let _ = poll.release.send(());
    match next_event(&mut events, &mut deadline).await {
        DriverEvent::Drained { generation } => assert_eq!(generation, 1),
        other => panic!("expected Drained, got {other:?}"),
    }
    assert!(driver.is_drained());
    driver.retire();
    local_turn(&mut deadline).await;
    assert!(
        events.try_recv().is_err(),
        "no late callback after retirement"
    );
}

async fn scenario_shutdown_and_drop(runtime: &Handle) {
    // Shutdown cancels a held poll and suppresses all callbacks.
    let Boot {
        fixture,
        driver,
        mut events,
        session,
        mut deadline,
    } = boot(runtime, 1, &["chat-read-marker"], &[("A", "Alpha", 20)])
        .await
        .loaded_a()
        .await;
    let poll = held_poll(&fixture, &driver, &session, &mut deadline, "2").await;
    driver.shutdown();
    assert!(!driver.is_ready());
    wait_disconnected(&poll.disconnected, &mut deadline).await;
    let _ = poll.release.send(());
    yield_until(&mut deadline, || driver.is_drained()).await;
    local_turn(&mut deadline).await;
    assert!(events.try_recv().is_err(), "no callbacks after shutdown");

    // Shutdown also suppresses a completed result still awaiting UI delivery.
    let Boot {
        fixture,
        driver,
        mut events,
        session,
        mut deadline,
    } = boot(runtime, 2, &["chat-read-marker"], &[("A", "Alpha", 20)])
        .await
        .loaded_a()
        .await;
    let mut markers = ReadMarkers::new();
    let marker_handle = manual_read(&mut markers, &session, "A");
    fixture.immediate("marker:A", Response::new(204));
    driver.mark(&marker_handle).expect("marker accepted");
    let finish = Instant::now() + Duration::from_secs(5);
    while driver.finished_tasks_for_test() < 1 {
        assert!(Instant::now() < finish, "marker task did not complete");
        std::thread::yield_now();
    }
    driver.shutdown();
    yield_until(&mut deadline, || driver.is_drained()).await;
    local_turn(&mut deadline).await;
    assert!(
        events.try_recv().is_err(),
        "completed work is suppressed on shutdown"
    );

    // Dropping the owner aborts held work without late callbacks.
    let Boot {
        fixture,
        driver,
        mut events,
        session,
        mut deadline,
    } = boot(runtime, 3, &[], &[("A", "Alpha", 20)])
        .await
        .loaded_a()
        .await;
    let poll = held_poll(&fixture, &driver, &session, &mut deadline, "2").await;
    drop(driver);
    wait_disconnected(&poll.disconnected, &mut deadline).await;
    let _ = poll.release.send(());
    local_turn(&mut deadline).await;
    local_turn(&mut deadline).await;
    assert!(events.try_recv().is_err(), "dropped owner gets no callback");
}

async fn scenario_runtime_cancellation_clears_busy(server_runtime: &Handle) {
    let owned_runtime = Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .expect("driver runtime");
    let driver_runtime = owned_runtime.handle().clone();
    let Boot {
        fixture,
        driver,
        mut events,
        session,
        mut deadline,
    } = boot_on(
        server_runtime,
        &driver_runtime,
        1,
        &[],
        &[("A", "Alpha", 20)],
    )
    .await
    .loaded_a()
    .await;
    let poll = held_poll(&fixture, &driver, &session, &mut deadline, "2").await;

    assert!(!poll.disconnected.load(Ordering::Acquire));
    owned_runtime.shutdown_background();
    let delivery = next_delivery(&mut events, &mut deadline, RequestKind::Poll).await;
    let update = applied_update(&session, delivery);
    assert!(update.error.is_some());
    assert!(!update.account_rejected);
    assert!(
        session.borrow_mut().request_poll().is_some(),
        "runtime cancellation must not strand session busy state"
    );

    retire_drained(&driver, &mut events, &mut deadline).await;
}

async fn scenario_transport_failure_clears_busy(runtime: &Handle) {
    let Boot {
        fixture,
        driver,
        mut events,
        session,
        mut deadline,
    } = boot(runtime, 1, &[], &[("A", "Alpha", 20)])
        .await
        .loaded_a()
        .await;

    fixture.close("poll:A");
    let poll_effect = {
        let mut guard = session.borrow_mut();
        guard.request_poll().expect("poll effect")
    };
    assert_eq!(driver.dispatch(poll_effect), Ok(()));
    let delivery = next_delivery(&mut events, &mut deadline, RequestKind::Poll).await;
    let update = applied_update(&session, delivery);
    assert!(update.error.is_some());
    assert!(!update.account_rejected);

    let retry = {
        let mut guard = session.borrow_mut();
        guard
            .request_poll()
            .expect("transport failure must not strand session busy")
    };
    fixture.immediate(
        "poll:A",
        Response::new(304).header("X-Chat-Last-Given", "1"),
    );
    assert_eq!(driver.dispatch(retry), Ok(()));
    let delivery = next_delivery(&mut events, &mut deadline, RequestKind::Poll).await;
    let _ = applied_update(&session, delivery);

    retire_drained(&driver, &mut events, &mut deadline).await;
}

async fn sign_in(
    runtime: &Handle,
    fixture: &Fixture,
    deadline: &mut oneshot::Receiver<()>,
) -> AccountSession {
    let base = fixture.base_url();
    let url = format!("{base}/login/approve");
    fixture.immediate(
        "other:POST /index.php/login/v2",
        Response::json(
            200,
            serde_json::json!({
                "login":url,"poll":{"endpoint":format!("{base}/poll"),"token":"synthetic"}
            })
            .to_string(),
        ),
    );
    fixture.immediate(
        "other:POST /poll",
        Response::json(
            200,
            serde_json::json!({
                "server":base,"loginName":"alice","appPassword":"secret"
            })
            .to_string(),
        ),
    );
    let (tx, mut rx) = oneshot::channel();
    let _attempt = crate::application::SignIn::start(
        &base,
        runtime,
        schedule,
        move |request| request == url,
        move |result| tx.send(result).unwrap(),
    )
    .unwrap();
    wait_oneshot(&mut rx, deadline).await.unwrap()
}

fn run_operation<T: Send + 'static>(
    app: &crate::Application,
    op: crate::application::operations::Operation<T>,
) -> oneshot::Receiver<Result<T, Failure>> {
    let (tx, rx) = oneshot::channel();
    app.login
        .as_ref()
        .unwrap()
        .run(
            op,
            || unreachable!(),
            move |r| {
                let _ = tx.send(r);
            },
        )
        .unwrap();
    rx
}

fn poll_response(voters: i32, status: i32) -> Response {
    Response::ocs(&format!(
        r#"{{"id":"3","question":"Question","options":["Yes","No"],"status":{status},"numVoters":{voters},"actorType":"users","actorId":"alice","maxVotes":1,"resultMode":0}}"#
    ))
}

async fn ballot_details(
    app: &crate::Application,
    fixture: &Fixture,
    deadline: &mut oneshot::Receiver<()>,
    response: Response,
) -> crate::application::operations::BallotChange {
    fixture.immediate(
        "other:GET /ocs/v2.php/apps/spreed/api/v1/poll/A/3",
        response,
    );
    let op = app.ballot("1", "3", || unreachable!()).unwrap();
    wait_oneshot(&mut run_operation(app, op), deadline)
        .await
        .unwrap()
}

async fn creation_intent(
    app: &mut crate::Application,
    fixture: &Fixture,
    events: &mut Events,
    deadline: &mut oneshot::Receiver<()>,
    reselect: bool,
) -> Option<crate::application::RoomToOpen> {
    fixture.immediate(
        "create",
        Response::ocs(r#"{"id":"B","token":"B","type":1}"#),
    );
    let mut request = talk_api::CreateConversation::default();
    request.room_type = 1;
    request.invite = "bob".into();
    let create = app.create_room(request).unwrap();
    let mut rx = run_operation(app, create);
    // An explicit choice of the same room still supersedes creation.
    if reselect {
        assert!(!app.select_room("A", true).unwrap().changed);
    }
    let created = wait_oneshot(&mut rx, deadline).await.unwrap();
    fixture.immediate("rooms", Response::text(304, ""));
    assert!(app.room_created(created, Instant::now()).is_none());
    let event = next_event(events, deadline).await;
    let changes = app
        .receive(event, crate::sync::AlertMode::Away, Instant::now())
        .unwrap();
    changes.open
}

/// Exercise the public application path, including real dispatch, without a UI.
async fn application_send(runtime: &Handle) {
    use crate::{Application, composer::SendError, sync::AlertMode};
    let mut deadline = make_deadline();
    let fixture = start_fixture(runtime, &mut deadline).await;
    let mut app = Application::default();
    use crate::application::{
        DraftEdit, PendingLaunch,
        operations::{self, Operation},
    };
    let from_bob = |room: &str, id: &str| {
        let row = message_json(room, id, "received").replace("alice", "bob");
        let row = if id == "1" {
            row.replacen('{', r#"{"poll":{"id":"3","question":"Question"},"#, 1)
        } else {
            row
        };
        Response::ocs(&format!("[{row}]")).header("X-Chat-Last-Given", id)
    };
    let mut stale = String::new();
    let mut old_upload = None;
    let mut old_search = None;
    let mut old_poll = None;
    let mut refresh = None;
    let (tx, mut events) = mpsc::unbounded_channel();
    let callback = Rc::new(move |event| tx.send(event).unwrap());
    let missing = AccountSession::new(
        fixture.base_url(),
        Credentials::new("other", "secret"),
        "Other",
        "",
    );
    assert!(matches!(
        app.connect(
            PendingLaunch {
                profile_id: "first".into(),
                account: missing
            },
            runtime.clone(),
            schedule,
            callback.clone(),
            Instant::now()
        ),
        Err(Refusal::InvalidIdentity)
    ));
    let capabilities = || {
        Response::ocs(
            r#"{"capabilities":{"spreed":{"features":["talk-polls","conversation-v4","chat-read-marker","chat-read-status","reactions"],"config":{"chat":{"read-privacy":false},"call":{"enabled":true}}}}}"#,
        )
    };
    for profile in ["first", "second"] {
        fixture.immediate("caps", capabilities());
        let rooms = if profile == "first" {
            Response::ocs(
                r#"[{"id":"A","token":"A","notificationLevel":1,"participantType":"3","permissions":128}]"#,
            )
        } else {
            Response::ocs(
                r#"[{"id":"A","token":"A","type":1,"displayName":"Alpha","participantType":"3","permissions":128,"hasCall":true}]"#,
            )
        };
        fixture.immediate("rooms", rooms);
        let account = if profile == "first" {
            sign_in(runtime, &fixture, &mut deadline).await
        } else {
            account_session(&fixture.base_url())
        };
        let generation = app
            .connect(
                PendingLaunch {
                    profile_id: profile.into(),
                    account,
                },
                runtime.clone(),
                schedule,
                callback.clone(),
                Instant::now(),
            )
            .unwrap()
            .generation;
        // Connection, capabilities and rooms follow one application path.
        for _ in 0..3 {
            let event = next_event(&mut events, &mut deadline).await;
            let changes = app.receive(event, AlertMode::Away, Instant::now()).unwrap();
            assert!(changes.notices.is_empty());
        }
        let rooms: &[&str] = if profile == "first" {
            // Different applications must never accept each other's deliveries.
            let mut other = Application::default();
            let foreign = other
                .connect(
                    PendingLaunch {
                        profile_id: profile.into(),
                        account: account_session(&fixture.base_url()),
                    },
                    runtime.clone(),
                    schedule,
                    callback.clone(),
                    Instant::now(),
                )
                .unwrap()
                .generation;
            assert_ne!(generation, foreign);
            let ready = next_event(&mut events, &mut deadline).await;
            assert!(
                app.receive(ready, AlertMode::Away, Instant::now())
                    .is_none()
            );
            other.disconnect(false).0.unwrap().retire();
            let drained = next_event(&mut events, &mut deadline).await;
            assert!(
                other
                    .receive(drained, AlertMode::Away, Instant::now())
                    .is_some()
            );

            // A successful POST can arrive during an account-wide permission
            // refresh. Reconcile the room list, but suppress navigation.
            let mut held = fixture.hold(
                "create",
                Response::ocs(r#"{"id":"B","token":"B","type":1}"#),
            );
            let mut request = talk_api::CreateConversation::default();
            request.room_type = 1;
            request.invite = "bob".into();
            let op = app.create_room(request).unwrap();
            let login = app.login().unwrap();
            let (refreshed, mut refresh_done) = oneshot::channel();
            login
                .run(
                    op,
                    move || refreshed.send(()).unwrap(),
                    |_| panic!("stale creation"),
                )
                .unwrap();
            wait_oneshot(&mut held.started, &mut deadline).await;
            let previous = login.session().capabilities().unwrap().clone();
            login.session.borrow_mut().clear_capabilities();
            held.release.send(()).unwrap();
            wait_oneshot(&mut refresh_done, &mut deadline).await;
            login.session.borrow_mut().set_capabilities(previous);

            let first = creation_intent(&mut app, &fixture, &mut events, &mut deadline, false)
                .await
                .unwrap();
            assert!(first.token == "A" && !first.explicit);
            &["A", "B", "A"]
        } else {
            &["A"]
        };
        for &room in rooms {
            fixture.immediate(&format!("history:{room}"), from_bob(room, "1"));
            assert!(app.select_room(room, !stale.is_empty()).unwrap().changed);
            let d = next_delivery(&mut events, &mut deadline, RequestKind::History).await;
            let changes = app
                .receive(DriverEvent::Delivery(d), AlertMode::Away, Instant::now())
                .unwrap();
            assert!(changes.alerts.is_empty());
            let target = app.target().unwrap().to_owned();
            assert!(app.can_send(&target));
            if !stale.is_empty() {
                assert!(matches!(
                    app.send(&stale, "wrong".into()),
                    Err(SendError::NotWritable)
                ));
                assert_eq!(
                    app.sync_editor(&stale, Some("wrong".into()), true, false),
                    Err(crate::composer::EditError::InactiveRoom)
                );
                assert!(app.edit_draft(&stale, DraftEdit::Insert("wrong")).is_err());
                assert!(!app.reply(&stale, None));
                assert!(app.draft().text.is_empty());
            } else {
                use crate::application::{PollTimer, PollWakeKind};
                // A token that appears later must not authorize an old sidebar action.
                let premature =
                    operations::Change::Leave.apply(app.destination("B"), String::new());
                // Change a private room to public while a lookup and DAV PUT wait.
                let (release, held) = oneshot::channel();
                let lookup = run_operation(
                    &app,
                    Operation::local(app.destination("A"), super::Action::Lookup, async move {
                        held.await.unwrap();
                        Ok(())
                    }),
                );
                fixture.immediate(
                    "other:MKCOL /remote.php/dav/files/alice/Talk",
                    Response::text(201, ""),
                );
                let mut put = fixture.hold(
                    "other:PUT /remote.php/dav/files/alice/Talk/test.txt",
                    Response::text(201, ""),
                );
                let mut upload = run_operation(
                    &app,
                    operations::upload(app.destination("A"), "test.txt".into(), vec![1]),
                );
                wait_oneshot(&mut put.started, &mut deadline).await;

                // The initial automatic choice must not consume the pending creation.
                fixture.immediate("rooms", Response::ocs(
                    r#"[{"id":"A","token":"A","notificationLevel":1,"participantType":"3","permissions":128,"isPublic":true},
                        {"id":"B","token":"B","participantType":"3","permissions":128,"lastReadMessage":"1"}]"#,
                ));
                app.sidebar_due(generation, Instant::now() + crate::sync::SIDEBAR_REFRESH)
                    .unwrap();
                let event = next_event(&mut events, &mut deadline).await;
                let created = app
                    .receive(event, AlertMode::Away, Instant::now())
                    .unwrap()
                    .open
                    .unwrap();
                assert!(created.token == "B" && created.explicit);
                assert_eq!(
                    app.login().unwrap().run(premature, || {}, |_| {}),
                    Err(Refusal::StaleSelection)
                );

                release.send(()).unwrap();
                let before = fixture.request_count();
                let _ = put.release.send(());
                let settled = wait_oneshot(&mut upload, &mut deadline).await;
                assert_eq!(
                    fixture.request_count(),
                    before,
                    "shared after room went public"
                );
                assert!(matches!(
                    settled,
                    Err(Failure::Category(ErrorCategory::Cancelled))
                        | Ok(operations::Upload::Uploaded)
                ));
                tokio::select! {
                    result = lookup => assert!(result.is_err(), "lookup reopened with stale results"),
                    _ = &mut deadline => panic!("lookup never settled"),
                }

                // Even a malformed internal follow-up must never submit a write.
                let mut update = Update::default();
                update.effects.push(Effect::Send {
                    send_at: None,
                    handle: crate::session::RequestHandle {
                        generation,
                        request: crate::session::RequestId(u64::MAX),
                        kind: RequestKind::Send,
                        selection: app.login.as_ref().unwrap().session.borrow().selection(),
                        room: Some(room.into()),
                    },
                    request: talk_api::SendMessage::new("unbound"),
                });
                app.reconcile(generation, None, update, Instant::now())
                    .unwrap();
                assert_eq!(app.login.as_ref().unwrap().driver.live_tasks_for_test(), 0);
                let PollTimer::Start(wake, crate::sync::POLL_REGULAR) = changes.poll else {
                    panic!("missing live poll")
                };
                fixture.immediate("poll:A", Response::text(429, "busy"));
                assert!(app.poll_due(wake).is_none());
                let d = next_delivery(&mut events, &mut deadline, RequestKind::Poll).await;
                let changes = app
                    .receive(DriverEvent::Delivery(d), AlertMode::Away, Instant::now())
                    .unwrap();
                let PollTimer::Start(retry, crate::sync::POLL_SLOW) = changes.poll else {
                    panic!("missing retry")
                };
                assert_eq!(retry.kind, PollWakeKind::Retry);
                assert!(app.poll_due(wake).is_none());
                assert_eq!(app.login.as_ref().unwrap().poll_wake, Some(retry));
                fixture.immediate("poll:A", from_bob("A", "2"));
                assert!(app.poll_due(retry).is_none());
                let d = next_delivery(&mut events, &mut deadline, RequestKind::Poll).await;
                let changes = app
                    .receive(
                        DriverEvent::Delivery(d.clone()),
                        AlertMode::Away,
                        Instant::now(),
                    )
                    .unwrap();
                assert_eq!(changes.alerts, [("A".into(), "2".into())]);
                assert!(
                    app.receive(DriverEvent::Delivery(d), AlertMode::Away, Instant::now())
                        .is_none()
                );
                assert!(matches!(
                    changes.poll,
                    PollTimer::Start(_, crate::sync::POLL_REGULAR)
                ));
                assert_eq!(
                    row_ids(&app.login.as_ref().unwrap().session),
                    vec!["1", "2"]
                );
                old_poll =
                    Some(ballot_details(&app, &fixture, &mut deadline, poll_response(0, 0)).await);
                stale = target;
                old_upload = Some(operations::upload(
                    app.destination("A"),
                    "test.txt".into(),
                    vec![1],
                ));
                old_search = Some(operations::search(app.destination("A"), "hello".into()));
                // Finish a transfer but delay delivery until the next selection.
                let login = app.login.as_ref().unwrap();
                let (tx, rx) = oneshot::channel();
                refresh = Some(rx);
                let transfer = Operation::local(
                    app.destination("A"),
                    super::Action::Transfer(Default::default()),
                    async { Ok(()) },
                );
                login
                    .run(
                        transfer,
                        move || tx.send(()).unwrap(),
                        |_| panic!("published stale transfer"),
                    )
                    .unwrap();
                let limit = Instant::now() + Duration::from_secs(5);
                while login.driver.finished_tasks_for_test() == 0 {
                    assert!(Instant::now() < limit);
                    std::thread::yield_now();
                }
            }
            if room == "B" {
                wait_oneshot(refresh.as_mut().unwrap(), &mut deadline).await;
                let login = app.login.as_ref().unwrap();
                let wrong = operations::search(app.destination("A"), "hello".into());
                assert_eq!(
                    login.run(wrong, || {}, |_| {}),
                    Err(Refusal::StaleSelection)
                );
            }
        }
        let login = app.login.as_ref().unwrap();
        if profile == "first" {
            assert_eq!(
                login.run(old_search.take().unwrap(), || {}, |_| {}),
                Err(Refusal::StaleSelection)
            );
            assert!(
                creation_intent(&mut app, &fixture, &mut events, &mut deadline, true)
                    .await
                    .is_none()
            );
            // The refreshed A row has the same message and poll IDs. An old
            // result still cannot touch it, but a current detail response can.
            use operations::BallotUpdate::{Changed, Refresh};
            assert!(app.apply_ballot(old_poll.take().unwrap()).is_none());
            let current = ballot_details(&app, &fixture, &mut deadline, poll_response(0, 0)).await;
            assert!(matches!(app.apply_ballot(current), Some(Changed(0))));

            // A delayed detail response changes the counts while a close is outstanding.
            let counts = ballot_details(&app, &fixture, &mut deadline, poll_response(1, 0)).await;
            let poll = app
                .with_message(app.target().unwrap(), "1", |row| row.poll.cloned())
                .unwrap()
                .unwrap();
            let close = operations::vote(app.destination("A"), "1".into(), Rc::new(poll), None);
            // Hold a snapshot taken before the close until the confirmed
            // result has been reconstructed by the detail read.
            let session = app.login().unwrap().session.clone();
            let history = session.borrow_mut().request_history().unwrap();
            fixture.immediate("history:A", from_bob("A", "1"));
            app.login().unwrap().driver.dispatch(history).unwrap();
            let old = next_delivery(&mut events, &mut deadline, RequestKind::History).await;
            fixture.immediate(
                "other:DELETE /ocs/v2.php/apps/spreed/api/v1/poll/A/3",
                poll_response(1, 1),
            );
            let mut closed = run_operation(&app, close);
            assert!(matches!(app.apply_ballot(counts), Some(Changed(0))));
            let result = wait_oneshot(&mut closed, &mut deadline).await.unwrap();
            assert!(
                matches!(app.apply_ballot(result), Some(Refresh { key, id }) if key == "1" && id == "3")
            );
            let current = ballot_details(&app, &fixture, &mut deadline, poll_response(1, 1)).await;
            assert!(matches!(app.apply_ballot(current), Some(Changed(0))));
            fixture.immediate("history:A", Response::text(304, ""));
            let changes = app
                .receive(DriverEvent::Delivery(old), AlertMode::Away, Instant::now())
                .unwrap();
            assert!(changes.update.rows.is_empty());
            assert_eq!(
                session
                    .borrow()
                    .message("1")
                    .unwrap()
                    .poll
                    .as_ref()
                    .unwrap()
                    .status,
                1
            );
            let fresh = next_delivery(&mut events, &mut deadline, RequestKind::History).await;
            app.receive(
                DriverEvent::Delivery(fresh),
                AlertMode::Away,
                Instant::now(),
            )
            .unwrap();
            fixture.immediate(
                "other:POST /ocs/v2.php/apps/spreed/api/v1/reaction/A/1",
                Response::ocs(r#"{"ok":[{"actorType":"users","actorId":"alice"}]}"#),
            );
            let reaction = operations::react(app.destination("A"), "1".into(), "ok".into());
            let change = wait_oneshot(&mut run_operation(&app, reaction), &mut deadline)
                .await
                .unwrap();
            fixture.immediate("rooms", Response::text(304, ""));
            fixture.immediate("history:A", Response::text(304, ""));
            let (_, changed) = app.confirm(change, Instant::now()).unwrap();
            assert!(!changed.update.rows.is_empty());
            for _ in 0..2 {
                let event = next_event(&mut events, &mut deadline).await;
                let changes = app.receive(event, AlertMode::Away, Instant::now()).unwrap();
                assert!(changes.notices.is_empty());
            }
            assert_eq!(
                app.login
                    .as_ref()
                    .unwrap()
                    .session
                    .borrow()
                    .message("1")
                    .unwrap()
                    .reactions_self,
                ["ok"]
            );

            let target = app.target().unwrap().to_owned();
            fixture.immediate(
                "mentions:A",
                Response::ocs(r#"[{"id":"user","mentionId":"bob","label":"Bob"}]"#),
            );
            app.sync_editor(&target, Some("@bo".into()), true, false)
                .unwrap();
            let op = app.mentions(&target).unwrap();
            let mut rx = run_operation(&app, op);
            let rows = wait_oneshot(&mut rx, &mut deadline).await.unwrap();
            assert_eq!(app.accept_mentions(rows).unwrap()[0].label, "Bob");
            // A scheduling refusal must leave the active mention intact.
            assert!(matches!(
                app.send_at(&target, "@bo".into(), Some(4_000_000_000)),
                Err(SendError::Rejected(
                    crate::session::SendRejectReason::Forbidden
                ))
            ));
            assert_eq!(app.sending(&target), None);
            app.edit_draft(&target, DraftEdit::Complete(0)).unwrap();
            assert_eq!(app.draft().text, "@bob ");

            fixture.close("send:A");
            assert!(matches!(
                app.send(&target, "original".into()).unwrap(),
                crate::application::PollTimer::Keep
            ));
            assert!(!app.can_send(&target));
            assert_eq!(app.sending(&target), Some("original"));
            assert_eq!(app.sending("wrong-target"), None);
            app.sync_editor(&target, Some("newer".into()), true, false)
                .unwrap();
            let d = next_delivery(&mut events, &mut deadline, RequestKind::Send).await;
            app.receive(DriverEvent::Delivery(d), AlertMode::Away, Instant::now())
                .unwrap();
            assert_eq!(app.sending(&target), None);
            assert_eq!(app.draft().text, "original\nnewer");
        } else {
            assert!(login.session.borrow().supports("talk-polls"));
            assert_eq!(login.session.borrow().room("A").unwrap().room_type, 1);
            let poll =
                operations::create_poll(app.destination("A"), talk_api::CreatePoll::default());
            assert_eq!(login.run(poll, || {}, |_| {}), Err(Refusal::StaleHandle));
            assert_eq!(
                login.run(old_upload.take().unwrap(), || {}, |_| {}),
                Err(Refusal::ForeignGeneration)
            );
        }
        let target = app.target().unwrap().to_owned();
        if profile == "second" {
            // A direct chat can get its first confirmed read position on a
            // write, even if the room list has no badge and polls are idle.
            let now = Instant::now();
            let view = crate::sync::ReadingView::ready();
            let TimerAction::Start(timer, delay) = app.schedule_read(view, now) else {
                panic!("expected an automatic read");
            };
            fixture.immediate(
                "marker:A",
                Response::new(204).header("X-Chat-Last-Common-Read", "1"),
            );
            app.read_due(timer, view, now + delay);
            let marker = next_event(&mut events, &mut deadline).await;
            let changes = app.receive(marker, AlertMode::Away, now + delay).unwrap();
            assert_eq!(changes.read_through.as_deref(), Some("1"));
            let core = app.login().unwrap().session.clone();
            assert_eq!(core.borrow().last_common_read_message_id(), "1");
            fixture.immediate(
                "send:A",
                message_response("A", "2", "sent").header("X-Chat-Last-Common-Read", "2"),
            );
            app.send(&target, "sent".into()).unwrap();
            let sent = next_event(&mut events, &mut deadline).await;
            app.receive(sent, AlertMode::Away, Instant::now()).unwrap();
            assert_eq!(crate::sync::seen_id(&core.borrow(), false), Some("2"));

            use crate::application::calls::Phase;
            for joined in [false, true] {
                let status = app.login.as_mut().unwrap().simulate_call(joined);
                fixture.immediate("rooms", Response::text(304, ""));
                fixture.immediate("caps", capabilities());
                app.refresh(Instant::now()).unwrap();
                assert!(!app.can_send(&target));
                // A late join before the next UI tick still needs fresh permissions.
                status.send_modify(|s| {
                    s.joined = true;
                    s.phase = Phase::Connected;
                });
                let phase = app.call_status().unwrap().phase;
                if joined {
                    assert!(matches!(phase, Phase::Connected));
                } else {
                    assert!(matches!(phase, Phase::Ended(_)));
                }
                for _ in 0..2 {
                    let event = next_event(&mut events, &mut deadline).await;
                    app.receive(event, AlertMode::Away, Instant::now()).unwrap();
                    assert_eq!(app.call_status().is_some(), joined);
                }
                assert!(app.can_send(&target));
            }

            fixture.immediate(
                "other:POST /ocs/v2.php/apps/spreed/api/v1/settings/user",
                Response::ocs("[]"),
            );
            fixture.immediate("caps", Response::ocs(
                r#"{"capabilities":{"spreed":{"features":["talk-polls"]},"notify_push":{"websocket":"/push"}}}"#,
            ));
            fixture.immediate("other:GET /push", Response::text(503, "offline"));
            app.save_setting("read_status_privacy", "1".into()).unwrap();
            assert!(app.saving() && !app.can_send(&target));
            assert!(matches!(app.call_status().unwrap().phase, Phase::Connected));
            assert!(app.refresh(Instant::now()).is_none());
            let saved = next_event(&mut events, &mut deadline).await;
            let changes = app.receive(saved, AlertMode::Away, Instant::now()).unwrap();
            assert!(changes.notices.is_empty());
            assert!(!app.saving() && !app.can_send(&target));
            assert!(matches!(app.call_status().unwrap().phase, Phase::Connected));
            let caps = next_event(&mut events, &mut deadline).await;
            app.receive(caps, AlertMode::Away, Instant::now()).unwrap();
            assert!(matches!(app.call_status().unwrap().phase, Phase::Ended(_)));
            assert!(app.call_status().is_none());
            // The final buffered socket status arrives before the join, on the same
            // owner callback as the rest of the login. REST stays available.
            let offline = next_event(&mut events, &mut deadline).await;
            assert!(
                matches!(&offline, DriverEvent::Push { status: Some(s), .. } if s.connection == super::PushConnection::Unavailable)
            );
            assert!(offline.preserves_editor(true));
            app.receive(offline, AlertMode::Away, Instant::now())
                .unwrap();
            // Simulate two coalesced hints. The last is for B but a gap requires
            // refreshing A as well. A repeated serial must not rearm the timer.
            use crate::application::{AccountChange, TimerAction};
            let mut socket = super::PushStatus::default();
            socket.record(talk_api::PushEvent::Connected);
            socket.record(talk_api::PushEvent::RefreshRequested);
            socket.record(talk_api::PushEvent::MessageChanged { token: "B".into() });
            let gap = DriverEvent::Push {
                generation,
                status: Some(socket.clone()),
            };
            let change = app
                .receive(gap.clone(), AlertMode::Away, Instant::now())
                .unwrap();
            assert!(
                matches!(change.account, AccountChange::Timers { push: TimerAction::Start(g, crate::sync::PUSH_DELAY) } if g == generation)
            );
            assert!(matches!(
                change.poll,
                TimerAction::Start(_, crate::sync::POLL_SLOW)
            ));
            // The send acknowledgement is ahead of the history cursor, so
            // the refresh polls for gaps. Hold both replies until push joins.
            let mut rooms = fixture.hold("rooms", Response::text(304, ""));
            let mut poll = fixture.hold("poll:A", Response::text(304, ""));
            assert!(app.push_due(generation, false, Instant::now()).is_none());
            wait_oneshot(&mut rooms.started, &mut deadline).await;
            wait_oneshot(&mut poll.started, &mut deadline).await;
            let repeat = app.receive(gap, AlertMode::Away, Instant::now()).unwrap();
            assert!(matches!(
                repeat.account,
                AccountChange::Timers {
                    push: TimerAction::Keep
                }
            ));
            socket.record(talk_api::PushEvent::Disconnected);
            let stopped = app
                .receive(
                    DriverEvent::Push {
                        generation,
                        status: Some(socket),
                    },
                    AlertMode::Away,
                    Instant::now(),
                )
                .unwrap();
            assert!(matches!(
                stopped.poll,
                TimerAction::Start(_, crate::sync::POLL_REGULAR)
            ));
            let joined = next_event(&mut events, &mut deadline).await;
            assert!(matches!(&joined, DriverEvent::Push { status: None, .. }));
            app.receive(joined, AlertMode::Away, Instant::now())
                .unwrap();
            assert!(!app.login().unwrap().push_connected());
            rooms.release.send(()).unwrap();
            poll.release.send(()).unwrap();
            for _ in 0..2 {
                let event = next_event(&mut events, &mut deadline).await;
                assert!(
                    app.receive(event, AlertMode::Away, Instant::now())
                        .unwrap()
                        .notices
                        .is_empty()
                );
            }
            assert!(app.can_send(&target));

            // A dropped authenticated listener gets one delayed attempt.
            // A failed upgrade must not turn into a login retry loop.
            let mut now = Instant::now();
            for coalesced in [true, false] {
                let before = fixture.request_count();
                now += crate::sync::SIDEBAR_REFRESH;
                fixture.immediate("rooms", Response::text(304, ""));
                fixture.immediate("other:GET /push", Response::text(503, "offline"));
                app.sidebar_due(generation, now).unwrap();
                for _ in 0..3 {
                    let mut event = next_event(&mut events, &mut deadline).await;
                    if coalesced
                        && let DriverEvent::Push {
                            status: Some(s), ..
                        } = &mut event
                    {
                        // Only the final watch value reaches the owner.
                        s.record(talk_api::PushEvent::Connected);
                        s.record(talk_api::PushEvent::Disconnected);
                    }
                    app.receive(event, AlertMode::Away, now).unwrap();
                }
                assert_eq!(fixture.request_count(), before + 2);
                assert!(!app.login().unwrap().push_connected());
            }
            fixture.immediate("rooms", Response::text(304, ""));
            let later = now + crate::sync::SIDEBAR_REFRESH;
            app.sidebar_due(generation, later).unwrap();
            assert_eq!(app.login().unwrap().driver.live_tasks_for_test(), 1);
            let d = next_delivery(&mut events, &mut deadline, RequestKind::Rooms).await;
            app.receive(DriverEvent::Delivery(d), AlertMode::Away, later)
                .unwrap();
        }
        let previous = app.login().unwrap().view();
        let scope = app.login().unwrap().scope.clone();
        let original = previous.borrow().room("A").unwrap().clone();
        let status = if profile == "first" { 403 } else { 401 };
        fixture.immediate("send:A", Response::text(status, "denied"));
        app.send(&target, "denied".into()).unwrap();
        app.sync_editor(&target, Some("newer".into()), true, false)
            .unwrap();
        let d = next_delivery(&mut events, &mut deadline, RequestKind::Send).await;
        let mut pre_denial = None;
        if status == 403 {
            // The denial is account-wide even when the new room has just vanished.
            fixture.immediate("history:B", Response::text(404, "gone"));
            assert!(app.select_room("B", true).unwrap().changed);
            let gone = next_delivery(&mut events, &mut deadline, RequestKind::History).await;
            app.receive(DriverEvent::Delivery(gone), AlertMode::Away, Instant::now())
                .unwrap();
            assert!(app.target().is_none());
            // Only a fresh history can end revocation. A transient failure
            // keeps both the cooldown and the explicit selection intent.
            use crate::{application::TimerAction, sync::ReadingView};
            fixture.immediate("history:B", Response::text(429, "slow down"));
            let reopened = app.select_room("B", true).unwrap();
            assert!(reopened.changed);
            assert_eq!(reopened.read_at_open, "1");
            let busy = next_event(&mut events, &mut deadline).await;
            let lost = app.receive(busy, AlertMode::Away, Instant::now()).unwrap();
            let TimerAction::Start(retry, crate::sync::POLL_SLOW) = lost.poll else {
                panic!("missing cold retry")
            };
            assert!(!app.select_room("B", true).unwrap().changed);
            assert!(!app.login().unwrap().session().accessible("B"));
            let view = ReadingView::ready();
            assert!(matches!(
                app.schedule_read(view, Instant::now()),
                TimerAction::Stop
            ));
            fixture.immediate("history:B", from_bob("B", "2"));
            assert!(app.poll_due(retry).is_none());
            let fresh = next_event(&mut events, &mut deadline).await;
            app.receive(fresh, AlertMode::Away, Instant::now()).unwrap();
            assert!(matches!(
                app.schedule_read(view, Instant::now()),
                TimerAction::Start(_, _)
            ));

            // A refresh racing the denial cannot restore the old permissions.
            let mut hold = fixture.hold("caps", caps_response(&["talk-polls"]));
            fixture.immediate("rooms", Response::text(304, ""));
            app.refresh(Instant::now()).unwrap();
            wait_oneshot(&mut hold.started, &mut deadline).await;
            let rooms = next_event(&mut events, &mut deadline).await;
            app.receive(rooms, AlertMode::Away, Instant::now()).unwrap();
            pre_denial = Some(hold.release);
            fixture.immediate("caps", Response::text(503, "not available"));
        }
        let changes = app
            .receive(DriverEvent::Delivery(d), AlertMode::Away, Instant::now())
            .unwrap();
        assert!(!app.can_send(&target));
        let old = if status == 403 {
            assert!(changes.capabilities_changed);
            pre_denial.unwrap().send(()).unwrap();
            let stale_caps = next_event(&mut events, &mut deadline).await;
            app.receive(stale_caps, AlertMode::Away, Instant::now())
                .unwrap();
            assert!(
                app.login
                    .as_ref()
                    .unwrap()
                    .session
                    .borrow()
                    .capabilities()
                    .is_none()
            );
            let event = next_event(&mut events, &mut deadline).await;
            let refreshed = app.receive(event, AlertMode::Away, Instant::now()).unwrap();
            assert!(refreshed.capabilities_changed && !refreshed.notices.is_empty());
            fixture.immediate("history:A", page_response("A", &[("1", "hello")], "1"));
            assert!(app.select_room("A", true).unwrap().changed);
            let page = next_delivery(&mut events, &mut deadline, RequestKind::History).await;
            app.receive(DriverEvent::Delivery(page), AlertMode::Away, Instant::now())
                .unwrap();
            assert!(!app.can_send(app.target().unwrap()));
            assert_eq!(app.draft().text, "denied\nnewer");
            app.disconnect(false).0.unwrap()
        } else {
            assert!(app.login.is_none());
            let crate::application::AccountChange::Disconnected {
                previous,
                rejected: true,
            } = changes.account
            else {
                panic!("expected rejection")
            };
            let (login, _) = *previous;
            app.authoring.sign_in(scope);
            app.authoring.switch_conversation(&original);
            assert_eq!(app.draft().text, "denied\nnewer");
            login
        };
        assert!(previous.borrow().is_closed());
        assert!(previous.borrow().rooms().room("A").is_none());
        old.retire();
        let drained = next_event(&mut events, &mut deadline).await;
        let changes = app
            .receive(drained, AlertMode::Away, Instant::now())
            .unwrap();
        assert!(matches!(
            changes.account,
            crate::application::AccountChange::Drained
        ));
    }
    let writes: Vec<_> = fixture
        .requests()
        .into_iter()
        .skip(2) // Login Flow v2 start and approval.
        .filter(|r| r.method == "POST")
        .collect();
    assert_eq!(
        writes.iter().map(route_key).collect::<Vec<_>>(),
        [
            "create",
            "create",
            "create",
            "other:POST /ocs/v2.php/apps/spreed/api/v1/reaction/A/1",
            "send:A",
            "send:A",
            "marker:A",
            "send:A",
            "other:POST /ocs/v2.php/apps/spreed/api/v1/settings/user",
            "send:A"
        ]
    );
    assert_eq!(writes[0].json()["invite"], "bob");
    assert_eq!(writes[4].json()["message"], "original");
    assert_eq!(writes[6].json()["lastReadMessage"], "1");
    assert_eq!(writes[7].json()["message"], "sent");
    assert_eq!(writes[8].json()["key"], "read_status_privacy");
}

async fn run_all(runtime: &Handle) {
    application_send(runtime).await;
    scenario_boot_concurrent(runtime).await;
    scenario_history_poll_send_marker(runtime).await;
    scenario_switch_a_b_a_and_preemption(runtime).await;
    scenario_stale_401_survives_cancel(runtime).await;
    scenario_admission_pressure(runtime).await;
    scenario_rapid_switch_capacity(runtime).await;
    scenario_cancel_selection_preserves_send(runtime).await;
    scenario_refusal_settle_busy(runtime).await;
    scenario_drained_wait_and_fallback(runtime).await;
    scenario_reentrant_callbacks(runtime).await;
    scenario_marker_handle_validation(runtime).await;
    scenario_mark_unread_round_trip(runtime).await;
    scenario_send_high_water_mark(runtime).await;
    scenario_replay_settle_inert(runtime).await;
    scenario_owner_retirement(runtime).await;
    scenario_shutdown_and_drop(runtime).await;
    scenario_runtime_cancellation_clears_busy(runtime).await;
    scenario_transport_failure_clears_busy(runtime).await;
}

#[test]
fn driver_event_loop_flows() {
    let runtime = Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("test runtime");
    tokio::task::LocalSet::new().block_on(&runtime, run_all(runtime.handle()));
}
