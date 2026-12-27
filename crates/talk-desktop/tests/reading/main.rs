//! Focused B2 read-marker privacy and bounded warm-retention acceptance test.
//!
//! Exercises the production coordinator and network driver on synthetic
//! loopback. Slint and the coordinator share a mock clock for marker timing.
//! The network watchdog and fixture timeouts use real elapsed time.

#[path = "../../../talk-api/tests/support/mod.rs"]
mod support;

use base64::prelude::{BASE64_STANDARD, Engine as _};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[path = "../common/software.rs"]
mod software;
#[path = "../common/turn.rs"]
mod turn;
#[path = "../common/watchdog.rs"]
mod watchdog;
use i_slint_backend_testing::{get_mocked_time, mock_elapsed_time};
use slint::platform::{Key, WindowEvent};
use slint::{ComponentHandle, LogicalSize, Model};
use talk_api::{AccountSession, Credentials};
use talk_desktop::chat::ChatCoordinator;
use talk_desktop::host::{Chat, NativeNotice, NativeUrlOpener};
use talk_desktop::profile::{AppSettings, DesktopProfile, SavedAccount};
use talk_desktop::{Desktop, Post, Preferences};
use tokio::runtime::Runtime;
use tokio::sync::{mpsc, oneshot};
use turn::event_loop_turn;
use watchdog::Watchdog;

use support::{RecordedRequest, Reply, Response, TestServer, query_value};

type ChatSlot = Rc<RefCell<Option<Box<dyn Chat>>>>;

const TEST_NAME: &str = "reading_b2_privacy_and_warm_retention_acceptance";
const LOGIN: &str = "alice";
const SECRET: &str = "reading-synthetic-secret";
const USER: &str = "alice";
const DISPLAY: &str = "Alice";
const ACCOUNT_ID: &str = "reading-account";

const ROOM_A: &str = "room-a";
const ROOM_B: &str = "room-b";
const ROOM_C: &str = "room-c";
const ROOM_D: &str = "room-d";
const ROOM_E: &str = "room-e";
const ROOM_F: &str = "room-f";
const ROOM_G: &str = "room-g";
const ROOM_H: &str = "room-h";
const ROOMS: [&str; 8] = [
    ROOM_A, ROOM_B, ROOM_C, ROOM_D, ROOM_E, ROOM_F, ROOM_G, ROOM_H,
];

const A_LAST_ID: &str = "1020";
const A_OWN_ID: &str = "1009";
const A_LAST_READ: &str = "1008";
const A_COMMON_READ: &str = "1015";
const A_OWN_BODY: &str = "Own Seen checkpoint";
const LONG_BODY_BYTES: usize = 3800;
const MAX_MESSAGE_BYTES: usize = 4096;
const MIN_LOADED_TEXT: usize = 64 * 1024;

const FINISH_STEP: Duration = Duration::from_millis(1);
const FINISH_ACK_DEADLINE: Duration = Duration::from_secs(5);
const MARKER_WAIT_DEADLINE: Duration = Duration::from_secs(3);
const EVENT_WAIT_DEADLINE: Duration = Duration::from_secs(5);

const CAPABILITIES_PATH: &str = "/ocs/v2.php/cloud/capabilities";
const ROOMS_PATH: &str = "/ocs/v2.php/apps/spreed/api/v4/room";
const CHAT_PREFIX: &str = "/ocs/v2.php/apps/spreed/api/v1/chat/";

#[derive(Clone, Copy)]
struct RoomSpec {
    token: &'static str,
    name: &'static str,
    tail: &'static str,
    last_read: &'static str,
}

const ROOM_SPECS: [RoomSpec; 7] = [
    RoomSpec {
        token: ROOM_B,
        name: "Bravo",
        tail: "2102",
        last_read: "2101",
    },
    RoomSpec {
        token: ROOM_C,
        name: "Charlie",
        tail: "3102",
        last_read: "3100",
    },
    RoomSpec {
        token: ROOM_D,
        name: "Delta",
        tail: "4102",
        last_read: "4100",
    },
    RoomSpec {
        token: ROOM_E,
        name: "Echo",
        tail: "5102",
        last_read: "5100",
    },
    RoomSpec {
        token: ROOM_F,
        name: "Foxtrot",
        tail: "6102",
        last_read: "6100",
    },
    RoomSpec {
        token: ROOM_G,
        name: "Golf",
        tail: "7102",
        last_read: "7100",
    },
    RoomSpec {
        token: ROOM_H,
        name: "Hotel",
        tail: "8102",
        last_read: "8100",
    },
];

fn spec(token: &str) -> &'static RoomSpec {
    ROOM_SPECS
        .iter()
        .find(|spec| spec.token == token)
        .expect("synthetic non-A room")
}

fn room_name(token: &str) -> &'static str {
    if token == ROOM_A {
        "Alpha Direct"
    } else {
        spec(token).name
    }
}

fn room_tail(token: &str) -> &'static str {
    if token == ROOM_A {
        A_LAST_ID
    } else {
        spec(token).tail
    }
}

fn room_last_read(token: &str) -> &'static str {
    if token == ROOM_A {
        A_LAST_READ
    } else {
        spec(token).last_read
    }
}

fn expected_keys(token: &str) -> Vec<String> {
    if token == ROOM_A {
        (1001..=1020).map(|number| number.to_string()).collect()
    } else {
        let tail: u64 = room_tail(token).parse().expect("numeric tail");
        vec![(tail - 1).to_string(), tail.to_string()]
    }
}

fn room_body(token: &str, id: &str) -> String {
    if token != ROOM_A {
        let suffix = if id == room_tail(token) {
            "tail"
        } else {
            "cold"
        };
        return format!("{token} {id} {suffix}");
    }
    if id == A_OWN_ID {
        return A_OWN_BODY.to_owned();
    }
    let prefix = format!("Alpha-{id}-");
    let padding = "x".repeat(LONG_BODY_BYTES - prefix.len());
    format!("{prefix}{padding}")
}

fn message_value(token: &str, id: &str, timestamp: i64, text: &str) -> serde_json::Value {
    let (actor_id, actor_name) = if token == ROOM_A && id == A_OWN_ID {
        (USER, DISPLAY)
    } else {
        ("bob", "Bob")
    };
    serde_json::json!({
        "id": id, "timestamp": timestamp, "actorType": "users", "actorId": actor_id,
        "actorDisplayName": actor_name, "message": text, "messageType": "comment",
        "isReplyable": true, "token": token, "conversationToken": token,
    })
}

fn alpha_history_response() -> Response {
    let messages: Vec<serde_json::Value> = (1001..=1020)
        .map(|number| {
            let id = number.to_string();
            message_value(ROOM_A, &id, 1_700_000_000 + number, &room_body(ROOM_A, &id))
        })
        .collect();
    Response::ocs(&serde_json::json!(messages).to_string())
        .header("X-Chat-Last-Given", A_LAST_ID)
        .header("X-Chat-Last-Common-Read", A_COMMON_READ)
}

fn room_history_response(token: &str) -> Response {
    let tail = room_tail(token);
    let first = spec(token).tail.parse::<u64>().expect("numeric tail") - 1;
    let first = first.to_string();
    let messages = vec![
        message_value(token, &first, 1_700_000_100, &room_body(token, &first)),
        message_value(token, tail, 1_700_000_101, &room_body(token, tail)),
    ];
    Response::ocs(&serde_json::json!(messages).to_string())
        .header("X-Chat-Last-Given", tail)
        .header("X-Chat-Last-Common-Read", "0")
}

fn room_value(token: &str) -> serde_json::Value {
    let tail = room_tail(token);
    let tail_text = room_body(token, tail);
    let index = ROOMS.iter().position(|room| *room == token).unwrap_or(0);
    let activity = 1_800_000_000_i64 - (index as i64) * 100;
    let (unread, common, room_type) = if token == ROOM_A {
        (3, A_COMMON_READ, 1)
    } else {
        (1, "0", 2)
    };
    serde_json::json!({
        "id": token, "token": token, "displayName": room_name(token),
        "description": format!("Synthetic room {token}"), "roomType": room_type,
        "unreadMessages": unread, "unreadMention": false, "lastActivity": activity,
        "hasCall": false, "isFavorite": token == ROOM_A, "isArchived": false,
        "isSensitive": false, "notificationLevel": 0, "readOnly": 0, "listableScope": 3,
        "canLeaveConversation": true, "isPublic": false, "participantType": "3",
        "permissions": 128, "lobbyState": "0", "messageExpiration": 0,
        "lastReadMessage": room_last_read(token), "lastCommonReadMessage": common,
        "canStartCall": false,
        "lastMessage": message_value(token, tail, activity, &tail_text),
    })
}

fn capabilities_response() -> Response {
    Response::ocs(
        &serde_json::json!({
            "capabilities": { "spreed": {
                "features": [
                    "chat-v2", "chat-permission", "chat-read-marker", "chat-read-status",
                    "chat-unread", "silent-send", "favorites",
                ],
                "config": { "chat": {
                    "max-length": MAX_MESSAGE_BYTES, "read-privacy": 0, "typing-privacy": true,
                }},
            }},
        })
        .to_string(),
    )
}

fn rooms_response(markers: &[MarkerObs]) -> Response {
    let rooms: Vec<_> = ROOMS
        .iter()
        .rev()
        .map(|token| {
            let mut room = room_value(token);
            if markers.iter().any(|marker| marker.room == *token) {
                room["unreadMessages"] = 0.into();
                room["lastReadMessage"] = room_tail(token).into();
            }
            room
        })
        .collect();
    Response::ocs(&serde_json::json!(rooms).to_string())
}

fn path_of(target: &str) -> &str {
    target.split('?').next().unwrap_or(target)
}

fn expected_auth() -> String {
    let encoded = BASE64_STANDARD.encode(format!("{LOGIN}:{SECRET}"));
    format!("Basic {encoded}")
}

#[derive(Debug, Clone)]
struct MarkerObs {
    room: String,
    tail: String,
    tick: u64,
    early: bool,
    request: RecordedRequest,
}

#[derive(Debug, Clone)]
enum ServerEvent {
    Rooms(u64),
    History(String),
    Poll(String),
}

struct FixtureShared {
    mock_tick: AtomicU64,
    min_marker_tick: AtomicU64,
    early_violation: AtomicBool,
    rooms_count: AtomicU64,
    hold_next_rooms: Mutex<Option<oneshot::Receiver<()>>>,
    history_counts: Mutex<BTreeMap<String, usize>>,
    marker_log: Mutex<Vec<MarkerObs>>,
    events: mpsc::UnboundedSender<ServerEvent>,
    a_started: Mutex<Option<oneshot::Sender<()>>>,
    a_release: Mutex<Option<oneshot::Receiver<()>>>,
}

#[derive(Clone)]
struct Fixture {
    shared: Arc<FixtureShared>,
    server: Arc<TestServer>,
    base: String,
}

struct FixtureLatches {
    events: mpsc::UnboundedReceiver<ServerEvent>,
    a_started: oneshot::Receiver<()>,
    a_release: Option<oneshot::Sender<()>>,
}

impl Fixture {
    fn start(runtime: &Runtime) -> (Self, FixtureLatches) {
        let (events_tx, events) = mpsc::unbounded_channel();
        let (a_started_tx, a_started) = oneshot::channel();
        let (a_release_tx, a_release_rx) = oneshot::channel();
        let shared = Arc::new(FixtureShared {
            mock_tick: AtomicU64::new(0),
            min_marker_tick: AtomicU64::new(u64::MAX),
            early_violation: AtomicBool::new(false),
            rooms_count: AtomicU64::new(0),
            hold_next_rooms: Mutex::default(),
            history_counts: Mutex::new(BTreeMap::new()),
            marker_log: Mutex::new(Vec::new()),
            events: events_tx,
            a_started: Mutex::new(Some(a_started_tx)),
            a_release: Mutex::new(Some(a_release_rx)),
        });
        let route_shared = Arc::clone(&shared);
        let server = runtime.block_on(async move {
            TestServer::start_with(move |request, _| route_shared.route(request)).await
        });
        let base = server.base_url();
        let fixture = Self {
            shared,
            server: Arc::new(server),
            base,
        };
        let latches = FixtureLatches {
            events,
            a_started,
            a_release: Some(a_release_tx),
        };
        (fixture, latches)
    }

    fn base(&self) -> &str {
        &self.base
    }

    fn requests(&self) -> Vec<RecordedRequest> {
        self.server.requests()
    }

    fn marker_log(&self) -> Vec<MarkerObs> {
        self.shared.marker_log.lock().unwrap().clone()
    }

    fn marker_count(&self) -> usize {
        self.shared.marker_log.lock().unwrap().len()
    }

    fn early_violation(&self) -> bool {
        self.shared.early_violation.load(Ordering::SeqCst)
    }

    fn block_markers(&self) {
        self.shared
            .min_marker_tick
            .store(u64::MAX, Ordering::SeqCst);
    }

    fn set_marker_floor(&self, tick: u64) {
        self.shared.min_marker_tick.store(tick, Ordering::SeqCst);
    }

    fn advance(&self, ui: &Desktop, target: u64) {
        advance_to(ui, &self.shared.mock_tick, target);
    }
}

impl FixtureShared {
    fn route(&self, request: &RecordedRequest) -> Reply {
        let path = path_of(&request.target);
        match (request.method.as_str(), path) {
            ("GET", CAPABILITIES_PATH) => Reply::immediate(capabilities_response()),
            ("GET", ROOMS_PATH) => {
                let count = self.rooms_count.fetch_add(1, Ordering::SeqCst) + 1;
                let _ = self.events.send(ServerEvent::Rooms(count));
                let response = rooms_response(&self.marker_log.lock().unwrap());
                if let Some(release) = self.hold_next_rooms.lock().unwrap().take() {
                    return Reply::Hold {
                        response,
                        started: None,
                        release: Some(release),
                        disconnected: Arc::default(),
                    };
                }
                Reply::immediate(response)
            }
            ("GET", path) if path.starts_with(CHAT_PREFIX) => {
                let token = path.trim_start_matches(CHAT_PREFIX);
                if !ROOMS.contains(&token) {
                    return Reply::immediate(Response::new(404));
                }
                if query_value(&request.target, "lookIntoFuture") == Some("1") {
                    let _ = self.events.send(ServerEvent::Poll(token.to_owned()));
                    return Reply::Hold {
                        response: Response::new(304),
                        started: None,
                        release: None,
                        disconnected: Arc::new(AtomicBool::new(false)),
                    };
                }
                // A failed speculative fetch must leave the normal cold path intact.
                if query_value(&request.target, "noStatusUpdate") == Some("1") {
                    return Reply::immediate(Response::new(503));
                }
                let _ = self.events.send(ServerEvent::History(token.to_owned()));
                let count = {
                    let mut counts = self.history_counts.lock().unwrap();
                    let entry = counts.entry(token.to_owned()).or_insert(0);
                    let current = *entry;
                    *entry += 1;
                    current
                };
                if token == ROOM_A && count == 1 {
                    let started = self.a_started.lock().unwrap().take();
                    let release = self.a_release.lock().unwrap().take();
                    if let (Some(started), Some(release)) = (started, release) {
                        return Reply::Hold {
                            response: alpha_history_response(),
                            started: Some(started),
                            release: Some(release),
                            disconnected: Arc::new(AtomicBool::new(false)),
                        };
                    }
                }
                Reply::immediate(if token == ROOM_A {
                    alpha_history_response()
                } else {
                    room_history_response(token)
                })
            }
            ("POST", path) if path.starts_with(CHAT_PREFIX) && path.ends_with("/read") => {
                let Some(token) = path
                    .strip_prefix(CHAT_PREFIX)
                    .and_then(|rest| rest.strip_suffix("/read"))
                else {
                    return Reply::immediate(Response::new(404));
                };
                if !ROOMS.contains(&token) {
                    return Reply::immediate(Response::new(404));
                }
                let tail = serde_json::from_slice::<serde_json::Value>(&request.body)
                    .ok()
                    .and_then(|value| {
                        value
                            .get("lastReadMessage")
                            .and_then(serde_json::Value::as_str)
                            .map(str::to_owned)
                    })
                    .unwrap_or_default();
                let tick = self.mock_tick.load(Ordering::SeqCst);
                let early = tick < self.min_marker_tick.load(Ordering::SeqCst);
                self.early_violation.fetch_or(early, Ordering::SeqCst);
                let observation = MarkerObs {
                    room: token.to_owned(),
                    tail,
                    tick,
                    early,
                    request: request.clone(),
                };
                self.marker_log.lock().unwrap().push(observation);
                Reply::immediate(Response::new(204))
            }
            _ => Reply::immediate(Response::new(404)),
        }
    }
}

#[derive(Clone, Default)]
struct Checkpoints {
    reached: Rc<RefCell<BTreeSet<&'static str>>>,
    failures: Rc<RefCell<Vec<String>>>,
}

impl Checkpoints {
    fn mark(&self, name: &'static str) {
        self.reached.borrow_mut().insert(name);
        eprintln!("reading checkpoint: {name}");
    }

    fn fail(&self, message: impl Into<String>) {
        let message = message.into();
        eprintln!("reading red-before failure: {message}");
        self.failures.borrow_mut().push(message);
    }

    fn require(&self, name: &str) {
        assert!(
            self.reached.borrow().contains(name),
            "missing checkpoint {name}"
        );
    }

    fn assert_clean(&self) {
        let failures = self.failures.borrow();
        let count = failures.len();
        let joined = failures.join("\n");
        assert!(
            failures.is_empty(),
            "reading acceptance failures ({count}):\n{joined}"
        );
    }
}

fn reading_profile(base: &str) -> DesktopProfile {
    DesktopProfile {
        app: AppSettings {
            last_active_account_id: ACCOUNT_ID.to_owned(),
            ..Default::default()
        },
        accounts: vec![SavedAccount {
            id: ACCOUNT_ID.to_owned(),
            server_url: base.to_owned(),
            login_name: LOGIN.to_owned(),
            display_name: DISPLAY.to_owned(),
            user_id: USER.to_owned(),
            ..Default::default()
        }],
        root_active_account_id: ACCOUNT_ID.to_owned(),
    }
}

fn snapshot_layout(ui: &Desktop) {
    let _ = ui
        .window()
        .take_snapshot()
        .expect("software layout snapshot");
}

fn pump_zero(ui: &Desktop) {
    mock_elapsed_time(Duration::ZERO);
    snapshot_layout(ui);
    mock_elapsed_time(Duration::ZERO);
}

fn advance_to(ui: &Desktop, tick: &AtomicU64, target: u64) {
    let now = get_mocked_time();
    assert!(target >= now, "mock tick backwards ({now} -> {target})");
    tick.store(target, Ordering::SeqCst);
    if target > now {
        mock_elapsed_time(Duration::from_millis(target - now));
    }
    pump_zero(ui);
    assert_eq!(get_mocked_time(), target, "mock tick target");
}

fn reading_ready(ui: &Desktop) -> bool {
    ui.get_writable()
        && !ui.get_active().is_empty()
        && ui.window().is_visible()
        && ui.get_reading_focus()
        && ui.get_chat_visible()
        && ui.get_at_end()
        && ui.get_panel().is_empty()
        && !ui.get_attaching()
        && !ui.global::<Preferences>().get_open()
        && !ui.get_context()
}

fn settle_reading_ui(ui: &Desktop, tick: &AtomicU64) -> u64 {
    pump_zero(ui);
    let mut first = reading_ready(ui).then(get_mocked_time);
    for _ in 0..4 {
        advance_to(ui, tick, get_mocked_time() + 16);
        if first.is_none() && reading_ready(ui) {
            first = Some(get_mocked_time());
        }
    }
    assert!(
        reading_ready(ui),
        "reading UI not settled (active={:?} writable={} at_end={} focus={} visible={} panel={:?} open={})",
        ui.get_active(),
        ui.get_writable(),
        ui.get_at_end(),
        ui.get_reading_focus(),
        ui.window().is_visible(),
        ui.get_panel(),
        ui.global::<Preferences>().get_open()
    );
    first.expect("readable tick recorded")
}

fn settle_viewport(ui: &Desktop, tick: &AtomicU64) {
    pump_zero(ui);
    for _ in 0..4 {
        advance_to(ui, tick, get_mocked_time() + 16);
    }
}

fn window_activation_alone(ui: &Desktop) {
    ui.window()
        .dispatch_event(WindowEvent::WindowActiveChanged(true));
    pump_zero(ui);
    assert!(
        !ui.get_backgrounded(),
        "window activation must clear backgrounded"
    );
}

fn window_activation_with_keyboard(ui: &Desktop, focus_routing: bool) {
    if focus_routing {
        ui.invoke_focus_routing();
    }
    ui.window()
        .dispatch_event(WindowEvent::WindowActiveChanged(true));
    ui.window()
        .dispatch_event(WindowEvent::KeyPressed { text: "x".into() });
    pump_zero(ui);
    assert!(
        !ui.get_backgrounded(),
        "window activation with keyboard must be foreground"
    );
    assert!(
        ui.get_reading_focus(),
        "window activation plus keyboard routing must restore reading focus"
    );
}

fn check_warm_at_bottom(
    ui: &Desktop,
    checkpoints: &Checkpoints,
    stage: &str,
    pre_release_scroll: i32,
) {
    if !ui.get_at_end() {
        let anchor = ui.get_viewport_anchor_id();
        let offset = ui.get_viewport_anchor_offset();
        let scroll = ui.get_viewport_scroll_sequence();
        checkpoints.fail(format!(
            "{stage}: warm A identical history release did not keep the reader at bottom (at_end=false, anchor={anchor:?}, offset={offset}, scroll_seq {pre_release_scroll}->{scroll})"
        ));
    }
}

async fn wait_ui(ui: &Desktop, label: &str, mut ready: impl FnMut(&Desktop) -> bool) {
    let deadline = Instant::now() + EVENT_WAIT_DEADLINE;
    while Instant::now() < deadline {
        if ready(ui) {
            return;
        }
        event_loop_turn().await;
    }
    let prefs = ui.global::<Preferences>();
    assert!(
        ready(ui),
        "{label}: UI not reached (rooms={} active={:?} account={:?} rows={} writable={} focus={} visible={} at_end={} seen={:?} receipts={}/{} silent={} open={} tick={})",
        ui.get_rooms().row_count(),
        ui.get_active(),
        ui.get_account(),
        ui.get_messages().row_count(),
        ui.get_writable(),
        ui.get_reading_focus(),
        ui.window().is_visible(),
        ui.get_at_end(),
        ui.get_seen_id(),
        prefs.get_has_receipts(),
        prefs.get_receipts(),
        ui.get_silent_available(),
        prefs.get_open(),
        get_mocked_time()
    );
}

async fn wait_event(
    events: &mut mpsc::UnboundedReceiver<ServerEvent>,
    label: &str,
    predicate: impl Fn(&ServerEvent) -> bool,
) -> ServerEvent {
    let deadline = Instant::now() + EVENT_WAIT_DEADLINE;
    loop {
        while let Ok(event) = events.try_recv() {
            if predicate(&event) {
                return event;
            }
        }
        if Instant::now() >= deadline {
            let tick = get_mocked_time();
            let deadline_ms = EVENT_WAIT_DEADLINE.as_millis();
            panic!("{label}: fixture event not observed within {deadline_ms}ms (mock_tick={tick})");
        }
        event_loop_turn().await;
    }
}

fn message_keys(ui: &Desktop) -> Vec<String> {
    let model = ui.get_messages();
    (0..model.row_count())
        .filter_map(|row| model.row_data(row).map(|post| post.key.to_string()))
        .collect()
}

fn message_posts(ui: &Desktop) -> Vec<Post> {
    let model = ui.get_messages();
    (0..model.row_count())
        .filter_map(|row| model.row_data(row))
        .collect()
}

fn assert_visible_rows(ui: &Desktop, token: &str) {
    let keys = message_keys(ui);
    assert_eq!(keys, expected_keys(token), "{token}: visible row identity");
    let posts = message_posts(ui);
    for (post, key) in posts.iter().zip(&keys) {
        assert_eq!(
            post.body.as_str(),
            room_body(token, key).as_str(),
            "{token} {key}: body"
        );
    }
    if token == ROOM_A {
        let total: usize = posts.iter().map(|post| post.body.len()).sum();
        let maximum = posts.iter().map(|post| post.body.len()).max().unwrap_or(0);
        assert!(total >= MIN_LOADED_TEXT, "room A text {total} <= 64 KiB");
        assert!(
            maximum <= MAX_MESSAGE_BYTES,
            "room A row {maximum} exceeds per-row limit"
        );
        assert!(posts.len() <= 100, "room A exceeds bounded row limit");
        assert!(
            posts
                .iter()
                .any(|post| post.key.as_str() == A_OWN_ID && post.own),
            "own Seen message must project as own"
        );
    }
}

async fn select_cold(
    ui: &Desktop,
    token: &'static str,
    events: &mut mpsc::UnboundedReceiver<ServerEvent>,
) {
    ui.invoke_select_room(token.into());
    assert_eq!(ui.get_active().as_str(), token);
    assert_eq!(ui.get_heading().as_str(), room_name(token));
    assert_eq!(
        ui.get_messages().row_count(),
        0,
        "{token}: cold rows must be empty"
    );
    assert!(
        !ui.get_writable(),
        "{token}: cold selection starts disabled"
    );
    wait_event(
        events,
        "cold history",
        |event| matches!(event, ServerEvent::History(room) if room == token),
    )
    .await;
    wait_ui(ui, "cold history loaded", |ui| {
        ui.get_active().as_str() == token
            && ui.get_messages().row_count() == expected_keys(token).len()
            && ui.get_writable()
    })
    .await;
    assert_visible_rows(ui, token);
}

fn assert_marker_request(observation: &MarkerObs, context: &str) {
    let request = &observation.request;
    let auth = expected_auth();
    let room = observation.room.as_str();
    let tail = observation.tail.as_str();
    assert_eq!(request.method, "POST", "{context}: marker method");
    assert_eq!(
        request.target,
        format!("{CHAT_PREFIX}{room}/read?format=json"),
        "{context}: marker target"
    );
    assert_eq!(
        request.body_text(),
        format!("{{\"lastReadMessage\":\"{tail}\"}}"),
        "{context}: marker body"
    );
    assert!(
        request.header("authorization") == Some(auth.as_str()),
        "{context}: read marker Basic auth mismatch"
    );
    for (name, value) in [
        ("ocs-apirequest", "true"),
        ("content-type", "application/json"),
        ("accept", "application/json"),
        ("user-agent", "talk-api/0.1"),
    ] {
        assert_eq!(
            request.header(name),
            Some(value),
            "{context}: marker header {name}"
        );
    }
}

async fn no_marker(fixture: &Fixture, expected_count: usize, label: &str) {
    for _ in 0..4 {
        event_loop_turn().await;
    }
    let count = fixture.marker_count();
    assert!(
        !fixture.early_violation(),
        "{label}: negative marker guard tripped (count={count}, expected_count={expected_count})"
    );
    assert_eq!(
        count, expected_count,
        "{label}: unexpected read marker count"
    );
}

fn marker_stage(ui: &Desktop, fixture: &Fixture, label: &str, room: &str, due_tick: u64) -> String {
    let now = get_mocked_time();
    let markers = fixture.marker_count();
    let early = fixture.early_violation();
    let active = ui.get_active();
    let writable = ui.get_writable();
    let at_end = ui.get_at_end();
    let focus = ui.get_reading_focus();
    let open = ui.global::<Preferences>().get_open();
    format!(
        "{label}: room={room} due={due_tick} tick={now} markers={markers} early={early} active={active:?} writable={writable} at_end={at_end} focus={focus} open={open}"
    )
}

async fn expect_marker(
    ui: &Desktop,
    fixture: &Fixture,
    expected_count: usize,
    room: &'static str,
    due_tick: u64,
    label: &str,
) {
    fixture.set_marker_floor(due_tick);
    fixture.advance(ui, due_tick - 1);
    no_marker(fixture, expected_count, label).await;
    fixture.advance(ui, due_tick);
    let deadline = Instant::now() + MARKER_WAIT_DEADLINE;
    loop {
        let next = fixture
            .shared
            .marker_log
            .lock()
            .unwrap()
            .get(expected_count)
            .cloned();
        if let Some(observation) = next {
            let stage = marker_stage(ui, fixture, label, room, due_tick);
            assert_eq!(observation.room, room, "{stage}: unexpected marker room");
            assert_eq!(
                observation.tail,
                room_tail(room),
                "{stage}: unexpected marker tail"
            );
            assert_eq!(
                observation.tick, due_tick,
                "{stage}: marker fired at wrong mock tick"
            );
            assert!(
                !observation.early,
                "{stage}: marker arrived before stable interval"
            );
            assert_marker_request(&observation, &stage);
            assert!(
                !fixture.early_violation(),
                "{stage}: negative marker guard tripped"
            );
            return;
        }
        if Instant::now() >= deadline {
            let stage = marker_stage(ui, fixture, label, room, due_tick);
            let deadline_ms = MARKER_WAIT_DEADLINE.as_millis();
            panic!("{stage}: marker not issued within {deadline_ms}ms short deadline");
        }
        event_loop_turn().await;
    }
}

fn finish_ui_cleared(ui: &Desktop) -> bool {
    ui.get_active().is_empty()
        && ui.get_messages().row_count() == 0
        && !ui.get_writable()
        && !ui.get_reading_focus()
}

async fn finish_chat(ui: &Desktop, chat: &ChatSlot, tick: &AtomicU64, checkpoints: &Checkpoints) {
    let (sender, receiver) = oneshot::channel();
    let acked = Rc::new(Cell::new(0u32));
    let callback_acked = Rc::clone(&acked);
    {
        let mut slot = chat.borrow_mut();
        let mut handler = slot.take().expect("production chat handler");
        handler.finish(Box::new(move || {
            callback_acked.set(callback_acked.get() + 1);
            let _ = sender.send(());
        }));
        *slot = Some(handler);
    }
    assert_eq!(
        acked.get(),
        0,
        "chat finish callback must not run synchronously inside finish()"
    );
    let deadline = Instant::now() + FINISH_ACK_DEADLINE;
    let mut mock_steps = 0u32;
    while acked.get() == 0 {
        if Instant::now() >= deadline {
            let now = get_mocked_time();
            let count = acked.get();
            let active = ui.get_active();
            let rows = ui.get_messages().row_count();
            let writable = ui.get_writable();
            let focus = ui.get_reading_focus();
            let deadline_ms = FINISH_ACK_DEADLINE.as_millis();
            panic!(
                "chat finish acknowledgement missing after {deadline_ms}ms ({mock_steps} mock steps): count={count} tick={now} active={active:?} rows={rows} writable={writable} focus={focus}"
            );
        }
        mock_elapsed_time(FINISH_STEP);
        tick.store(get_mocked_time(), Ordering::SeqCst);
        event_loop_turn().await;
        mock_steps += 1;
    }
    receiver
        .await
        .expect("genuine finish acknowledgement channel");
    assert_eq!(
        acked.get(),
        1,
        "chat finish callback must fire exactly once"
    );
    wait_ui(ui, "finish clears UI", finish_ui_cleared).await;
    pump_zero(ui);
    assert!(
        finish_ui_cleared(ui),
        "finish UI evidence must remain cleared after layout"
    );
    mock_elapsed_time(FINISH_STEP);
    tick.store(get_mocked_time(), Ordering::SeqCst);
    event_loop_turn().await;
    assert!(
        finish_ui_cleared(ui),
        "finish UI evidence must remain cleared after extra mock step"
    );
    assert_eq!(
        acked.get(),
        1,
        "chat finish callback must not fire more than once"
    );
    let _ = chat.borrow_mut().take();
    checkpoints.mark("genuine finish acknowledged before quit");
    slint::quit_event_loop().expect("quit after finish acknowledgement");
}

async fn run_scenario(
    ui: Desktop,
    fixture: Fixture,
    latches: FixtureLatches,
    chat: ChatSlot,
    checkpoints: Checkpoints,
) {
    let FixtureLatches {
        mut events,
        a_started,
        a_release,
    } = latches;
    let tick = &fixture.shared.mock_tick;
    fixture.block_markers();

    // 1. Auto-selected unread A, initially focused, positive Seen privacy,
    //    and no implicit read from auto-selection or history GET.
    wait_ui(&ui, "auto-selected A", |ui| {
        let preferences = ui.global::<Preferences>();
        ui.get_rooms().row_count() == ROOMS.len()
            && ui.get_active().as_str() == ROOM_A
            && ui.get_heading().as_str() == room_name(ROOM_A)
            && ui.get_messages().row_count() == expected_keys(ROOM_A).len()
            && ui.get_writable()
            && ui.get_reading_focus()
            && ui.window().is_visible()
            && ui.get_seen_id().as_str() == A_OWN_ID
            && preferences.get_has_receipts()
            && preferences.get_receipts()
            && ui.get_silent_available()
    })
    .await;
    assert_visible_rows(&ui, ROOM_A);
    let first_room = ui.get_rooms().row_data(0).expect("first room row");
    assert_eq!(first_room.token.as_str(), ROOM_A);
    assert_eq!(first_room.unread, 3, "auto-selected A must be unread");
    assert_eq!(ui.get_unread_total(), 10);
    assert_eq!(ui.get_seen_id().as_str(), A_OWN_ID);
    assert!(ui.global::<Preferences>().get_receipts());
    let auto_ready = settle_reading_ui(&ui, tick);
    checkpoints.mark("auto selected A unread focused with positive Seen privacy");

    fixture.advance(&ui, auto_ready + 1500);
    wait_event(
        &mut events,
        "initial A poll",
        |event| matches!(event, ServerEvent::Poll(room) if room == ROOM_A),
    )
    .await;
    no_marker(&fixture, 0, "auto-selected A full delay").await;
    assert_eq!(ui.get_active().as_str(), ROOM_A);
    assert_visible_rows(&ui, ROOM_A);
    assert_eq!(ui.get_seen_id().as_str(), A_OWN_ID);
    checkpoints.mark("no implicit read on auto-selection or history GET");

    // 2. Explicit cold B selection: exact read POST only after full 1 s,
    //    with a positive rooms-refresh barrier.
    fixture.block_markers();
    select_cold(&ui, ROOM_B, &mut events).await;
    let a_inactive_start = get_mocked_time();
    settle_reading_ui(&ui, tick);
    // Refresh cancels any partially elapsed receipt deadline. Revalidation
    // starts a full new second, measured from the refresh, not first paint.
    let b_ready = get_mocked_time();
    let b_due = b_ready + 1000;
    fixture.set_marker_floor(b_due);
    ui.invoke_action("refresh".into());
    wait_event(
        &mut events,
        "rooms refresh barrier",
        |event| matches!(event, ServerEvent::Rooms(count) if *count >= 2),
    )
    .await;
    // Explicit refresh also revalidates capabilities. Do not advance
    // the mock clock until that barrier has been crossed.
    wait_ui(&ui, "B capability refresh", |ui| {
        ui.get_writable() && ui.get_at_end()
    })
    .await;
    assert_eq!(get_mocked_time(), b_ready);
    no_marker(&fixture, 0, "B before full interval").await;
    assert!(ui.get_messages().row_data(1).unwrap().unread);
    // An acknowledged read must update the visible badge even when the
    // authoritative room-list recount is still waiting on the network.
    let (release, held) = oneshot::channel();
    *fixture.shared.hold_next_rooms.lock().unwrap() = Some(held);
    expect_marker(&ui, &fixture, 0, ROOM_B, b_due, "B stable interval").await;
    wait_ui(&ui, "B badge cleared before the recount returns", |ui| {
        ui.get_rooms()
            .iter()
            .any(|room| room.token == ROOM_B && room.unread == 0)
    })
    .await;
    assert_eq!(ui.get_unread_total(), 9);
    assert!(!ui.get_messages().row_data(1).unwrap().unread);
    assert!(ui.get_at_end());
    release.send(()).expect("release room recount");
    assert_eq!(get_mocked_time(), b_due);
    checkpoints.mark("explicit B read POST exact body/auth/tail after full 1s");

    // 3. Background focus loss at ~900 ms cancels; regained focus requires a
    //    full fresh interval.
    fixture.block_markers();
    select_cold(&ui, ROOM_C, &mut events).await;
    let c_ready = settle_reading_ui(&ui, tick);
    fixture.set_marker_floor(c_ready + 1000);
    fixture.advance(&ui, c_ready + 900);
    no_marker(&fixture, 1, "C before focus loss").await;
    ui.window()
        .dispatch_event(WindowEvent::WindowActiveChanged(false));
    pump_zero(&ui);
    assert!(ui.get_backgrounded(), "window must report backgrounded");
    assert!(
        !ui.get_reading_focus(),
        "backgrounded window has no reading focus"
    );
    assert_eq!(ui.get_active().as_str(), ROOM_C);
    assert_visible_rows(&ui, ROOM_C);
    fixture.advance(&ui, c_ready + 1200);
    wait_event(
        &mut events,
        "C poll while backgrounded",
        |event| matches!(event, ServerEvent::Poll(room) if room == ROOM_C),
    )
    .await;
    no_marker(&fixture, 1, "C backgrounded at due").await;
    let c_regain = get_mocked_time();
    window_activation_alone(&ui);
    assert_eq!(ui.get_active().as_str(), ROOM_C);
    assert!(ui.get_at_end());
    if !ui.get_reading_focus() {
        checkpoints.fail(
            "C window activation-alone after background loss left reading_focus=false; keyboard routing was required",
        );
        window_activation_with_keyboard(&ui, false);
    }
    assert!(
        ui.get_reading_focus(),
        "C actual reading focus after activation"
    );
    expect_marker(&ui, &fixture, 1, ROOM_C, c_regain + 1000, "C rearm").await;
    checkpoints.mark("WindowActiveChanged loss cancels and focus regain rearms full interval");

    // 4. Preferences modal opened at ~900 ms suppresses its due read; closing
    //    must restore positive reading focus and a full fresh interval.
    fixture.block_markers();
    select_cold(&ui, ROOM_D, &mut events).await;
    let d_ready = settle_reading_ui(&ui, tick);
    fixture.set_marker_floor(d_ready + 1000);
    fixture.advance(&ui, d_ready + 900);
    no_marker(&fixture, 2, "D before Preferences").await;
    ui.global::<Preferences>().set_open(true);
    pump_zero(&ui);
    assert!(ui.global::<Preferences>().get_open());
    assert_eq!(ui.get_active().as_str(), ROOM_D);
    assert_visible_rows(&ui, ROOM_D);
    fixture.advance(&ui, d_ready + 1200);
    wait_event(
        &mut events,
        "D poll while modal",
        |event| matches!(event, ServerEvent::Poll(room) if room == ROOM_D),
    )
    .await;
    no_marker(&fixture, 2, "D Preferences modal at due").await;
    let d_close = get_mocked_time();
    ui.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::Escape.into(),
    });
    ui.window().dispatch_event(WindowEvent::KeyReleased {
        text: Key::Escape.into(),
    });
    pump_zero(&ui);
    assert!(!ui.global::<Preferences>().get_open());
    assert_eq!(ui.get_active().as_str(), ROOM_D);
    assert_visible_rows(&ui, ROOM_D);
    if !ui.get_reading_focus() {
        checkpoints.fail(
            "Preferences modal close left reading_focus=false; production programmatic focus return did not restore positive reading focus for read-timer rearm",
        );
        window_activation_with_keyboard(&ui, false);
    } else {
        assert!(!ui.get_backgrounded());
    }
    assert!(ui.get_reading_focus());
    expect_marker(&ui, &fixture, 2, ROOM_D, d_close + 1000, "D modal rearm").await;
    checkpoints.mark("Preferences modal at 900ms cancels and close rearms full interval");

    // 5. Hidden window suppresses automatic read past its original due time.
    fixture.block_markers();
    select_cold(&ui, ROOM_E, &mut events).await;
    let e_ready = settle_reading_ui(&ui, tick);
    fixture.advance(&ui, e_ready + 900);
    no_marker(&fixture, 3, "E before hide").await;
    ui.hide().expect("hide testing window");
    pump_zero(&ui);
    assert!(!ui.window().is_visible());
    fixture.advance(&ui, e_ready + 1200);
    wait_event(
        &mut events,
        "E poll while hidden",
        |event| matches!(event, ServerEvent::Poll(room) if room == ROOM_E),
    )
    .await;
    no_marker(&fixture, 3, "E hidden at due").await;
    ui.show().expect("show testing window");
    pump_zero(&ui);
    assert!(ui.window().is_visible());
    assert_eq!(ui.get_active().as_str(), ROOM_E);
    assert_visible_rows(&ui, ROOM_E);
    no_marker(&fixture, 3, "E immediately after unhide").await;
    if !ui.get_reading_focus() || ui.get_backgrounded() {
        window_activation_with_keyboard(&ui, true);
    } else {
        assert!(!ui.get_backgrounded());
    }
    checkpoints.mark("hidden window suppresses auto read");

    // 6. Selection change at ~900 ms invalidates F's timer; G keeps its own
    //    full interval and distinct tail.
    fixture.block_markers();
    select_cold(&ui, ROOM_F, &mut events).await;
    let f_ready = settle_reading_ui(&ui, tick);
    fixture.set_marker_floor(f_ready + 1000);
    fixture.advance(&ui, f_ready + 900);
    no_marker(&fixture, 3, "F before selection change").await;
    fixture.block_markers();
    select_cold(&ui, ROOM_G, &mut events).await;
    let g_ready = settle_reading_ui(&ui, tick);
    assert!(g_ready >= f_ready + 900);
    expect_marker(&ui, &fixture, 3, ROOM_G, g_ready + 1000, "G rearm").await;
    checkpoints.mark("selection change invalidates prior F timer; G fires own full interval");

    // 7. Visit H (eighth distinct eligible room), advance >120 s of Slint mock
    //    time with A inactive, then return warm to A with revalidation held.
    fixture.block_markers();
    select_cold(&ui, ROOM_H, &mut events).await;
    let h_ready = settle_reading_ui(&ui, tick);
    fixture.block_markers();
    ui.window()
        .dispatch_event(WindowEvent::WindowActiveChanged(false));
    pump_zero(&ui);
    assert!(ui.get_backgrounded());
    assert!(!ui.get_reading_focus());
    fixture.advance(&ui, h_ready + 121_000);
    wait_event(
        &mut events,
        "H poll during long jump",
        |event| matches!(event, ServerEvent::Poll(room) if room == ROOM_H),
    )
    .await;
    no_marker(&fixture, 4, "long virtual jump").await;
    assert_eq!(ui.get_active().as_str(), ROOM_H);
    assert_visible_rows(&ui, ROOM_H);
    assert!(ui.get_backgrounded());
    assert!(get_mocked_time() - a_inactive_start > 120_000);
    checkpoints.mark("visited 8 distinct eligible rooms; >120s mock time with A inactive");
    window_activation_with_keyboard(&ui, false);
    assert_eq!(ui.get_active().as_str(), ROOM_H);
    assert!(ui.get_at_end());

    // Warm A return: retained >64 KiB rows/identity render immediately while
    // revalidation is held and disabled; no implicit marker during that hold.
    fixture.block_markers();
    ui.invoke_select_room(ROOM_A.into());
    assert_eq!(ui.get_active().as_str(), ROOM_A);
    assert_eq!(ui.get_heading().as_str(), room_name(ROOM_A));
    assert_eq!(ui.get_messages().row_count(), expected_keys(ROOM_A).len());
    assert!(!ui.get_writable(), "warm A revalidation must be disabled");
    assert!(
        ui.get_room_view().editor_hint.is_empty(),
        "cached history should keep the composer instead of a loading message"
    );
    assert!(!ui.get_warm_draft_preview());
    assert_visible_rows(&ui, ROOM_A);
    assert_eq!(ui.get_seen_id().as_str(), A_OWN_ID);
    let retained_model = ui.get_messages();
    let retained_posts = message_posts(&ui);
    settle_viewport(&ui, tick);
    assert_visible_rows(&ui, ROOM_A);
    assert!(!ui.get_writable());
    a_started.await.expect("held A revalidation request");
    assert_eq!(ui.get_active().as_str(), ROOM_A);
    assert!(!ui.get_writable());
    assert_visible_rows(&ui, ROOM_A);
    no_marker(&fixture, 4, "warm A held revalidation").await;
    fixture.advance(&ui, get_mocked_time() + 1500);
    no_marker(&fixture, 4, "warm A held past 1s").await;
    assert_eq!(ui.get_active().as_str(), ROOM_A);
    assert!(!ui.get_writable());
    assert_visible_rows(&ui, ROOM_A);
    assert_eq!(ui.get_messages(), retained_model);
    let pre_release_scroll = ui.get_viewport_scroll_sequence();
    checkpoints.mark("warm A retained >64KiB rows before held revalidation; no disabled marker");

    a_release
        .expect("A release latch")
        .send(())
        .expect("release identical A history");
    wait_ui(&ui, "identical A revalidation", |ui| {
        ui.get_active().as_str() == ROOM_A && ui.get_writable()
    })
    .await;
    pump_zero(&ui);
    assert_eq!(ui.get_messages(), retained_model);
    assert_visible_rows(&ui, ROOM_A);
    let after_posts: Vec<(String, String)> = message_posts(&ui)
        .into_iter()
        .map(|post| (post.key.to_string(), post.body.to_string()))
        .collect();
    let before_posts: Vec<(String, String)> = retained_posts
        .iter()
        .map(|post| (post.key.to_string(), post.body.to_string()))
        .collect();
    assert_eq!(after_posts, before_posts);
    check_warm_at_bottom(
        &ui,
        &checkpoints,
        "warm A immediate release geometry",
        pre_release_scroll,
    );
    settle_viewport(&ui, tick);
    assert_eq!(ui.get_messages(), retained_model);
    assert_visible_rows(&ui, ROOM_A);
    check_warm_at_bottom(
        &ui,
        &checkpoints,
        "warm A settled geometry after 64ms",
        pre_release_scroll,
    );
    no_marker(&fixture, 4, "warm A identical release").await;
    checkpoints.mark("warm A identical history released retaining same rows/model");
    finish_chat(&ui, &chat, tick, &checkpoints).await;
}

fn assert_final_trace(fixture: &Fixture) {
    assert!(
        !fixture.early_violation(),
        "server negative marker guard tripped"
    );
    let observed = fixture.marker_log();
    assert_eq!(observed.len(), 4, "exact read-marker count");
    let auth = expected_auth();
    let mut capabilities = 0usize;
    let mut room_gets = 0usize;
    let mut histories: BTreeMap<String, usize> = BTreeMap::new();
    let mut polls: BTreeMap<String, usize> = BTreeMap::new();
    let mut marker_requests = Vec::new();
    let requests = fixture.requests();
    for request in &requests {
        let path = path_of(&request.target);
        assert!(
            request.header("authorization") == Some(auth.as_str()),
            "every API request must carry exact Basic auth"
        );
        // User avatars use the installation's raster endpoint, outside OCS.
        if matches!(
            request.target.as_str(),
            "/index.php/avatar/alice/96" | "/index.php/avatar/bob/96"
        ) {
            assert_eq!(request.method, "GET");
            assert!(request.body.is_empty());
            assert_eq!(request.header("accept"), Some("image/jpeg, image/png"));
            assert_eq!(request.header("ocs-apirequest"), None);
            continue;
        }
        assert_eq!(request.header("ocs-apirequest"), Some("true"));
        match (request.method.as_str(), path) {
            ("GET", CAPABILITIES_PATH) => {
                capabilities += 1;
                assert_eq!(query_value(&request.target, "format"), Some("json"));
            }
            ("GET", ROOMS_PATH) => {
                room_gets += 1;
                assert_eq!(query_value(&request.target, "format"), Some("json"));
            }
            ("GET", path) if path.starts_with(CHAT_PREFIX) => {
                let token = path.trim_start_matches(CHAT_PREFIX);
                assert!(ROOMS.contains(&token), "unexpected chat GET token");
                assert_eq!(request.header("content-type"), Some("application/json"));
                assert_eq!(
                    query_value(&request.target, "setReadMarker"),
                    Some("0"),
                    "history/poll must disable implicit read markers"
                );
                assert_eq!(
                    query_value(&request.target, "markNotificationsAsRead"),
                    Some("0"),
                    "history/poll must disable notification read marking"
                );
                if query_value(&request.target, "lookIntoFuture") == Some("1") {
                    assert_eq!(query_value(&request.target, "timeout"), Some("25"));
                    *polls.entry(token.to_owned()).or_default() += 1;
                } else {
                    assert_eq!(query_value(&request.target, "lookIntoFuture"), Some("0"));
                    *histories.entry(token.to_owned()).or_default() += 1;
                }
            }
            ("POST", path) if path.starts_with(CHAT_PREFIX) && path.ends_with("/read") => {
                assert_eq!(query_value(&request.target, "format"), Some("json"));
                marker_requests.push(request);
            }
            _ => {
                let method = request.method.as_str();
                panic!("unexpected request in final trace: {method} {path}")
            }
        }
    }
    assert_eq!(
        capabilities, 2,
        "initial and explicit refresh capabilities GETs"
    );
    assert!(room_gets >= 2, "initial rooms GET plus refresh barrier");
    assert_eq!(
        histories.get(ROOM_A).copied(),
        Some(2),
        "A cold plus held warm history"
    );
    for token in ROOMS {
        let minimum = if token == ROOM_A { 2 } else { 1 };
        assert!(
            histories.get(token).copied().unwrap_or(0) >= minimum,
            "missing history for {token}"
        );
    }
    assert!(polls.get(ROOM_A).copied().unwrap_or(0) >= 1, "A poll held");
    assert!(polls.get(ROOM_H).copied().unwrap_or(0) >= 1, "H poll held");
    assert!(polls.keys().all(|token| ROOMS.contains(&token.as_str())));
    assert_eq!(marker_requests.len(), observed.len());
    for (request, observation) in marker_requests.iter().zip(&observed) {
        assert_eq!(request.target, observation.request.target);
        assert_eq!(request.body, observation.request.body);
    }
}

#[test]
fn reading_b2_privacy_and_warm_retention_acceptance() {
    let watchdog = Watchdog::start(TEST_NAME, Duration::from_secs(90));
    software::init(true);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("synthetic runtime");
    let (fixture, latches) = Fixture::start(&runtime);
    let ui = Desktop::new().expect("testing backend creates Desktop");
    ui.window().set_size(LogicalSize::new(1100.0, 720.0));
    ui.set_native_host(true);
    {
        let preferences = ui.global::<Preferences>();
        preferences.set_temporary(true);
        preferences.set_session_only(true);
        preferences.set_offline(false);
        preferences.set_open(false);
    }
    let notice = NativeNotice::new(&ui);
    let browser = NativeUrlOpener::with_dispatch(&ui, |_ui, _url| false);
    ui.show().expect("testing backend shows Desktop");
    let profile = reading_profile(fixture.base());
    let session = AccountSession::new(
        fixture.base(),
        Credentials::new(LOGIN, SECRET),
        DISPLAY,
        USER,
    );
    let base = Instant::now();
    let chat: Box<dyn Chat> = Box::new(ChatCoordinator::start(
        &ui,
        runtime.handle().clone(),
        notice,
        browser,
        Rc::new(move || base + Duration::from_millis(get_mocked_time())),
    ));
    let chat_slot = Rc::new(RefCell::new(Some(chat)));
    chat_slot
        .borrow_mut()
        .as_mut()
        .expect("chat factory produced handler")
        .replace(profile, Some(session));
    window_activation_with_keyboard(&ui, true);
    let checkpoints = Checkpoints::default();
    let weak = ui.as_weak();
    let scenario_chat = Rc::clone(&chat_slot);
    let scenario_checkpoints = checkpoints.clone();
    let scenario_fixture = fixture.clone();
    slint::spawn_local(async move {
        let ui = weak.upgrade().expect("UI alive");
        run_scenario(
            ui,
            scenario_fixture,
            latches,
            scenario_chat,
            scenario_checkpoints,
        )
        .await;
    })
    .expect("spawn reading B2 scenario");
    let loop_result = slint::run_event_loop_until_quit();
    assert!(loop_result.is_ok(), "event loop result: {loop_result:?}");
    for checkpoint in [
        "auto selected A unread focused with positive Seen privacy",
        "no implicit read on auto-selection or history GET",
        "explicit B read POST exact body/auth/tail after full 1s",
        "WindowActiveChanged loss cancels and focus regain rearms full interval",
        "Preferences modal at 900ms cancels and close rearms full interval",
        "hidden window suppresses auto read",
        "selection change invalidates prior F timer; G fires own full interval",
        "visited 8 distinct eligible rooms; >120s mock time with A inactive",
        "warm A retained >64KiB rows before held revalidation; no disabled marker",
        "warm A identical history released retaining same rows/model",
        "genuine finish acknowledged before quit",
    ] {
        checkpoints.require(checkpoint);
    }
    assert_final_trace(&fixture);
    watchdog.stop();
    checkpoints.assert_clean();
}
