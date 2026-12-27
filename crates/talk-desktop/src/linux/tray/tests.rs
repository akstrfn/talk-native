use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::path::PathBuf;
use std::pin::Pin;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::runtime::Handle;
use tokio::sync::watch;
use zbus::export::futures_core::Stream;
use zbus::message::Header;
use zbus::object_server::Interface;
use zbus::zvariant::Value;
use zbus::{Connection, Message, MessageStream};

use super::snapshot::{
    self, MAX_MESSAGES_PER_SNAPSHOT, MAX_SIGNAL_BODY_BYTES, MAX_SIGNALS_PER_SNAPSHOT,
    SignalRelevance, SignalTracker, WATCHER_INTERFACE, WATCHER_NAME, WATCHER_PATH,
};
use super::*;
use crate::linux::bus;

static BUS_TEST_LOCK: Mutex<()> = Mutex::new(());
static NAME_COUNTER: AtomicU64 = AtomicU64::new(1);

struct Fixture {
    address: String,
}

fn private_fixture() -> Fixture {
    let root = PathBuf::from(
        std::env::var_os("TALK_TEST_ROOT").expect("private tray bus test requires TALK_TEST_ROOT"),
    );
    let root_text = root.to_str().expect("private test root is UTF-8");
    let prefix = "/tmp/talk-private-bus.";
    let suffix = root_text
        .strip_prefix(prefix)
        .expect("TALK_TEST_ROOT must be a private bus root");
    assert!(
        suffix.len() == 8 && suffix.bytes().all(|byte| byte.is_ascii_alphanumeric()),
        "TALK_TEST_ROOT must match the private bus fixture"
    );
    let uid = rustix::process::getuid().as_raw();
    let run = root.join("run");
    let socket = run.join("bus");
    for directory in [&root, &run] {
        let metadata = fs::symlink_metadata(directory).expect("private fixture directory");
        assert!(
            metadata.file_type().is_dir()
                && metadata.uid() == uid
                && metadata.permissions().mode() & 0o777 == 0o700,
            "private fixture directory ownership and mode"
        );
    }
    let metadata = fs::symlink_metadata(&socket).expect("private fixture socket");
    assert!(
        metadata.file_type().is_socket() && metadata.uid() == uid,
        "private fixture socket"
    );
    let expected = format!("unix:path={}", socket.to_str().expect("socket path"));
    let address = std::env::var("DBUS_SESSION_BUS_ADDRESS").expect("private bus address");
    let valid = address == expected
        || address
            .strip_prefix(&format!("{expected},guid="))
            .is_some_and(|guid| {
                guid.len() == 32 && guid.bytes().all(|byte| byte.is_ascii_hexdigit())
            });
    assert!(
        valid,
        "DBUS_SESSION_BUS_ADDRESS must be the private bus socket"
    );
    assert_eq!(
        std::env::var("XDG_RUNTIME_DIR").ok().as_deref(),
        run.to_str(),
        "XDG_RUNTIME_DIR must be the private run directory"
    );
    Fixture { address }
}

fn test_runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("test runtime")
}

fn on_private_bus(test: impl AsyncFnOnce(Fixture, Handle)) {
    let fixture = private_fixture();
    let _guard = BUS_TEST_LOCK
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let runtime = test_runtime();
    runtime.block_on(test(fixture, runtime.handle().clone()));
}

async fn start_item(fixture: &Fixture, handle: &Handle) -> (String, Connection) {
    let name = service_name();
    let item = build_service(
        fixture,
        handle,
        &name,
        "/StatusNotifierItem",
        SniMock {
            id: "tray-test".into(),
        },
    )
    .await;
    (name, item)
}

fn service_name() -> String {
    format!(
        "org.kde.StatusNotifierItem-{}-{}",
        std::process::id(),
        NAME_COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

const fn observation(
    watcher: TrayEvidence,
    host: TrayEvidence,
    item: TrayEvidence,
) -> TrayObservation {
    TrayObservation {
        watcher,
        host,
        item,
    }
}

const fn usable() -> TrayObservation {
    observation(
        TrayEvidence::Present,
        TrayEvidence::Present,
        TrayEvidence::Present,
    )
}

const fn unavailable_error() -> TrayObservation {
    TrayObservation::unavailable(TrayEvidence::Error)
}

const fn watcher_lost() -> TrayObservation {
    TrayObservation::unavailable(TrayEvidence::Lost)
}

async fn wait_for_update_within(
    updates: &mut watch::Receiver<Option<TrayObservation>>,
    expected: TrayObservation,
    deadline: Duration,
) -> TrayObservation {
    let future = async {
        loop {
            let current = *updates.borrow_and_update();
            if current == Some(expected) {
                return expected;
            }
            updates
                .changed()
                .await
                .expect("monitor update channel closed before expected observation");
        }
    };
    tokio::time::timeout(deadline, future)
        .await
        .expect("timed out waiting for tray observation")
}

async fn wait_for_update(
    updates: &mut watch::Receiver<Option<TrayObservation>>,
    expected: TrayObservation,
) -> TrayObservation {
    wait_for_update_within(updates, expected, Duration::from_secs(3)).await
}

async fn wait_entered(mut entered: watch::Receiver<u64>, count: u64) {
    let value = tokio::time::timeout(Duration::from_secs(3), async {
        entered.wait_for(|value| *value >= count).await
    })
    .await
    .expect("timed out waiting for snapshot gate")
    .expect("snapshot gate channel closed");
    drop(value);
}

fn drive(connection: &Connection, runtime: &Handle) {
    let executor = connection.executor().clone();
    runtime.spawn(async move {
        while !executor.is_empty() {
            executor.tick().await;
        }
    });
}

async fn open_connection(fixture: &Fixture) -> Connection {
    let address = bus::local_session_address(&fixture.address).expect("fixture address");
    zbus::connection::Builder::address(address)
        .expect("zbus address")
        .internal_executor(false)
        .build()
        .await
        .expect("zbus connection")
}

async fn build_service<I>(
    fixture: &Fixture,
    runtime: &Handle,
    name: &str,
    path: &'static str,
    interface: I,
) -> Connection
where
    I: Interface,
{
    let address = bus::local_session_address(&fixture.address).expect("fixture address");
    let connection = zbus::connection::Builder::address(address)
        .expect("zbus address")
        .internal_executor(false)
        .serve_at(path, interface)
        .expect("serve mock interface")
        .build()
        .await
        .expect("mock service connection");
    drive(&connection, runtime);
    connection
        .request_name(name)
        .await
        .expect("request mock name");
    connection
}

#[derive(Clone)]
struct Gate {
    entered: watch::Sender<u64>,
    release: watch::Receiver<bool>,
}

impl Gate {
    fn new() -> (Self, watch::Receiver<u64>, watch::Sender<bool>) {
        let (entered, entered_rx) = watch::channel(0u64);
        let (release_tx, release) = watch::channel(false);
        (Self { entered, release }, entered_rx, release_tx)
    }

    async fn wait(&self) {
        self.entered.send_modify(|count| *count += 1);
        let mut release = self.release.clone();
        if *release.borrow() {
            return;
        }
        let _ = release.wait_for(|released| *released).await;
    }
}

struct WatcherState {
    host_registered: bool,
    items: Vec<String>,
    host_reads: u64,
    items_reads: u64,
    host_gate: Option<Gate>,
    items_gate: Option<Gate>,
    sender_tx: watch::Sender<Option<String>>,
}

struct WatcherMock {
    state: Arc<Mutex<WatcherState>>,
}

#[zbus::interface(name = "org.kde.StatusNotifierWatcher")]
impl WatcherMock {
    #[zbus(property, name = "IsStatusNotifierHostRegistered")]
    async fn is_status_notifier_host_registered(
        &self,
        #[zbus(header)] header: Option<Header<'_>>,
    ) -> bool {
        let gate = {
            let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
            state.host_reads += 1;
            record_sender(&mut state, header);
            state.host_gate.clone()
        };
        if let Some(gate) = gate {
            gate.wait().await;
        }
        let state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        state.host_registered
    }

    #[zbus(property, name = "RegisteredStatusNotifierItems")]
    async fn registered_status_notifier_items(
        &self,
        #[zbus(header)] header: Option<Header<'_>>,
    ) -> Vec<String> {
        let gate = {
            let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
            state.items_reads += 1;
            record_sender(&mut state, header);
            state.items_gate.clone()
        };
        if let Some(gate) = gate {
            gate.wait().await;
        }
        let state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        state.items.clone()
    }
}

fn record_sender(state: &mut WatcherState, header: Option<Header<'_>>) {
    if let Some(sender) = header.and_then(|header| header.sender().map(|name| name.to_string())) {
        let _ = state.sender_tx.send(Some(sender));
    }
}

fn watcher_state(
    host_registered: bool,
    items: Vec<String>,
) -> (Arc<Mutex<WatcherState>>, watch::Receiver<Option<String>>) {
    let (sender_tx, sender_rx) = watch::channel(None);
    let state = Arc::new(Mutex::new(WatcherState {
        host_registered,
        items,
        host_reads: 0,
        items_reads: 0,
        host_gate: None,
        items_gate: None,
        sender_tx,
    }));
    (state, sender_rx)
}

struct SniMock {
    id: String,
}

#[zbus::interface(name = "org.kde.StatusNotifierItem")]
impl SniMock {
    #[zbus(property, name = "Id")]
    fn id(&self) -> String {
        self.id.clone()
    }
}

struct WrongIdSni;

#[zbus::interface(name = "org.kde.StatusNotifierItem")]
impl WrongIdSni {
    #[zbus(property, name = "Id")]
    fn id(&self) -> u32 {
        7
    }
}

async fn start_watcher(
    fixture: &Fixture,
    runtime: &Handle,
    state: Arc<Mutex<WatcherState>>,
) -> Connection {
    build_service(
        fixture,
        runtime,
        WATCHER_NAME,
        WATCHER_PATH,
        WatcherMock { state },
    )
    .await
}

fn signal_message(
    path: &'static str,
    interface: &'static str,
    member: &'static str,
    sender: &'static str,
) -> zbus::message::Builder<'static> {
    Message::signal(path, interface, member)
        .expect("signal builder")
        .sender(sender)
        .expect("signal sender")
}

#[test]
fn evidence_and_window_policy_match_reference() {
    let cases = [
        (
            TrayEvidence::Present,
            TrayEvidence::Present,
            TrayEvidence::Present,
            true,
        ),
        (
            TrayEvidence::Unknown,
            TrayEvidence::Present,
            TrayEvidence::Present,
            false,
        ),
        (
            TrayEvidence::Present,
            TrayEvidence::Unknown,
            TrayEvidence::Present,
            false,
        ),
        (
            TrayEvidence::Present,
            TrayEvidence::Present,
            TrayEvidence::Unknown,
            false,
        ),
        (
            TrayEvidence::Pending,
            TrayEvidence::Present,
            TrayEvidence::Present,
            false,
        ),
        (
            TrayEvidence::Present,
            TrayEvidence::Pending,
            TrayEvidence::Present,
            false,
        ),
        (
            TrayEvidence::Present,
            TrayEvidence::Present,
            TrayEvidence::Pending,
            false,
        ),
        (
            TrayEvidence::Lost,
            TrayEvidence::Present,
            TrayEvidence::Present,
            false,
        ),
        (
            TrayEvidence::Present,
            TrayEvidence::Lost,
            TrayEvidence::Present,
            false,
        ),
        (
            TrayEvidence::Present,
            TrayEvidence::Present,
            TrayEvidence::Lost,
            false,
        ),
        (
            TrayEvidence::Error,
            TrayEvidence::Present,
            TrayEvidence::Present,
            false,
        ),
        (
            TrayEvidence::Present,
            TrayEvidence::Error,
            TrayEvidence::Present,
            false,
        ),
        (
            TrayEvidence::Present,
            TrayEvidence::Present,
            TrayEvidence::Error,
            false,
        ),
    ];
    for (watcher, host, item, expected) in cases {
        let tray = observation(watcher, host, item);
        assert_eq!(tray.is_usable(), expected);
        assert_eq!(is_usable(&tray), expected);
    }
    assert_eq!(
        TrayObservation::unavailable(TrayEvidence::Error),
        observation(
            TrayEvidence::Error,
            TrayEvidence::Unknown,
            TrayEvidence::Unknown
        )
    );
    assert_eq!(
        TrayObservation::unavailable(TrayEvidence::Lost),
        observation(
            TrayEvidence::Lost,
            TrayEvidence::Unknown,
            TrayEvidence::Unknown
        )
    );

    let close_cases = [
        (true, true, true, CloseAction::Hide),
        (true, true, false, CloseAction::Quit),
        (true, false, true, CloseAction::Quit),
        (true, false, false, CloseAction::Quit),
        (false, false, true, CloseAction::Hide),
        (false, true, true, CloseAction::Hide),
        (false, false, false, CloseAction::Quit),
    ];
    for (config_present, setting, tray_usable, expected) in close_cases {
        let enabled = close_to_tray_enabled(config_present, setting);
        assert_eq!(on_close(enabled, tray_usable), expected);
    }

    let startup_cases = [
        (true, true, true, true, StartupAction::Hide),
        (true, true, true, false, StartupAction::Show),
        (true, true, false, true, StartupAction::Show),
        (true, true, false, false, StartupAction::Show),
        (true, false, true, true, StartupAction::Show),
        (false, true, true, true, StartupAction::Show),
        (false, false, false, false, StartupAction::Show),
    ];
    for (autostart, background, healthy, tray_usable, expected) in startup_cases {
        assert_eq!(
            on_startup(autostart, background, healthy, tray_usable),
            expected
        );
    }

    let loss_cases = [
        (true, false, true, false, TrayLossAction::Reveal),
        (true, false, true, true, TrayLossAction::None),
        (true, false, false, false, TrayLossAction::None),
        (true, false, false, true, TrayLossAction::None),
        (true, true, true, false, TrayLossAction::None),
        (false, true, true, false, TrayLossAction::None),
        (false, false, true, false, TrayLossAction::None),
    ];
    for (was_usable, now_usable, hidden, quitting, expected) in loss_cases {
        assert_eq!(
            on_tray_loss(was_usable, now_usable, hidden, quitting),
            expected
        );
    }
}

#[test]
fn invalid_address_and_budget_fail_closed_without_connecting() {
    let runtime = test_runtime();
    let handle = runtime.handle().clone();
    runtime.block_on(async move {
        for budget in [Duration::ZERO, Duration::from_millis(60_001)] {
            assert_eq!(
                observe("unix:path=/tmp/tray-invalid-budget", budget, &handle).await,
                unavailable_error()
            );
        }
        assert_eq!(
            observe(
                "tcp:host=127.0.0.1,port=1",
                Duration::from_millis(100),
                &handle
            )
            .await,
            unavailable_error()
        );

        let monitor = TrayMonitor::start(
            "tcp:host=127.0.0.1,port=1",
            Duration::from_millis(100),
            &handle,
        );
        let mut updates = monitor.subscribe();
        wait_for_update(&mut updates, unavailable_error()).await;
        let closed = tokio::time::timeout(Duration::from_secs(1), updates.changed()).await;
        assert!(matches!(closed, Ok(Err(_))), "monitor task must end");
        assert_eq!(monitor.latest(), Some(unavailable_error()));
        drop(monitor);
    });
}

#[test]
fn preloaded_watch_observation_is_consumed_before_changed() {
    let runtime = test_runtime();
    runtime.block_on(async {
        let (sender, mut updates) = watch::channel(None);
        sender.send_replace(Some(unavailable_error()));
        drop(sender);
        let observed =
            wait_for_update_within(&mut updates, unavailable_error(), Duration::from_secs(1)).await;
        assert_eq!(observed, unavailable_error());
        let closed = tokio::time::timeout(Duration::from_secs(1), updates.changed()).await;
        assert!(
            matches!(closed, Ok(Err(_))),
            "preloaded value must mark its version seen before reporting closure"
        );
    });
}

#[test]
fn signal_relevance_and_tracker_bounds_are_pure() {
    let watcher_signal = signal_message(
        WATCHER_PATH,
        WATCHER_INTERFACE,
        "StatusNotifierItemRegistered",
        ":1.42",
    )
    .build(&("item",))
    .expect("watcher signal");
    assert_eq!(
        snapshot::classify_signal(&watcher_signal),
        Ok(SignalRelevance::Relevant)
    );
    for member in [
        "StatusNotifierItemRegistered",
        "StatusNotifierItemUnregistered",
        "StatusNotifierHostRegistered",
        "StatusNotifierHostUnregistered",
    ] {
        let message = signal_message(WATCHER_PATH, WATCHER_INTERFACE, member, ":1.42")
            .build(&("item",))
            .expect("watcher member signal");
        assert_eq!(
            snapshot::classify_signal(&message),
            Ok(SignalRelevance::Relevant),
            "{member}"
        );
    }
    for message in [
        signal_message(
            "/Other",
            WATCHER_INTERFACE,
            "StatusNotifierItemRegistered",
            ":1.42",
        )
        .build(&("item",))
        .expect("wrong path"),
        signal_message(
            WATCHER_PATH,
            "org.example.Other",
            "StatusNotifierItemRegistered",
            ":1.42",
        )
        .build(&("item",))
        .expect("wrong interface"),
        signal_message(WATCHER_PATH, WATCHER_INTERFACE, "OtherSignal", ":1.42")
            .build(&("item",))
            .expect("wrong member"),
        Message::method_call(WATCHER_PATH, "Get")
            .expect("method call")
            .sender(":1.42")
            .expect("method sender")
            .build(&())
            .expect("method message"),
    ] {
        assert_eq!(
            snapshot::classify_signal(&message),
            Ok(SignalRelevance::Unrelated)
        );
    }

    let properties_changed = signal_message(
        WATCHER_PATH,
        "org.freedesktop.DBus.Properties",
        "PropertiesChanged",
        ":1.42",
    )
    .build(&(
        WATCHER_INTERFACE,
        HashMap::<&str, Value<'_>>::new(),
        Vec::<&str>::new(),
    ))
    .expect("PropertiesChanged signal");
    assert_eq!(
        snapshot::classify_signal(&properties_changed),
        Ok(SignalRelevance::Relevant)
    );
    let unrelated_properties = signal_message(
        WATCHER_PATH,
        "org.freedesktop.DBus.Properties",
        "PropertiesChanged",
        ":1.42",
    )
    .build(&(
        "org.example.Other",
        HashMap::<&str, Value<'_>>::new(),
        Vec::<&str>::new(),
    ))
    .expect("unrelated PropertiesChanged");
    assert_eq!(
        snapshot::classify_signal(&unrelated_properties),
        Ok(SignalRelevance::Unrelated)
    );

    let owner_changed = signal_message(
        "/org/freedesktop/DBus",
        "org.freedesktop.DBus",
        "NameOwnerChanged",
        "org.freedesktop.DBus",
    )
    .build(&(WATCHER_NAME, ":1.1", ":1.2"))
    .expect("NameOwnerChanged signal");
    assert_eq!(
        snapshot::classify_signal(&owner_changed),
        Ok(SignalRelevance::Relevant)
    );
    let unrelated_owner = signal_message(
        "/org/freedesktop/DBus",
        "org.freedesktop.DBus",
        "NameOwnerChanged",
        "org.freedesktop.DBus",
    )
    .build(&("org.example.Other", ":1.1", ":1.2"))
    .expect("unrelated NameOwnerChanged");
    assert_eq!(
        snapshot::classify_signal(&unrelated_owner),
        Ok(SignalRelevance::Unrelated)
    );
    let spoofed_owner = signal_message(
        "/org/freedesktop/DBus",
        "org.freedesktop.DBus",
        "NameOwnerChanged",
        ":1.42",
    )
    .build(&(WATCHER_NAME, ":1.1", ":1.2"))
    .expect("spoofed NameOwnerChanged");
    assert_eq!(
        snapshot::classify_signal(&spoofed_owner),
        Ok(SignalRelevance::Unrelated)
    );

    let malformed = signal_message(
        WATCHER_PATH,
        "org.freedesktop.DBus.Properties",
        "PropertiesChanged",
        ":1.42",
    )
    .build(&(42u32,))
    .expect("malformed signal");
    assert_eq!(snapshot::classify_signal(&malformed), Err(()));
    let oversized_text = "x".repeat(MAX_SIGNAL_BODY_BYTES + 1);
    let oversized = signal_message(
        WATCHER_PATH,
        "org.freedesktop.DBus.Properties",
        "PropertiesChanged",
        ":1.42",
    )
    .build(&(oversized_text.as_str(),))
    .expect("oversized signal");
    assert_eq!(snapshot::classify_signal(&oversized), Err(()));
    let oversized_host = signal_message(
        WATCHER_PATH,
        WATCHER_INTERFACE,
        "StatusNotifierHostRegistered",
        ":1.42",
    )
    .build(&(oversized_text.as_str(),))
    .expect("oversized host signal");
    assert_eq!(snapshot::classify_signal(&oversized_host), Err(()));

    let mut tracker = SignalTracker::new();
    for _ in 0..MAX_SIGNALS_PER_SNAPSHOT {
        assert_eq!(tracker.note(&watcher_signal), Ok(true));
    }
    assert_eq!(tracker.revision(), MAX_SIGNALS_PER_SNAPSHOT as u64);
    assert_eq!(tracker.note(&watcher_signal), Err(()));
    tracker.reset_bounds();
    assert_eq!(tracker.revision(), MAX_SIGNALS_PER_SNAPSHOT as u64);
    assert_eq!(tracker.note(&watcher_signal), Ok(true));
    assert_eq!(tracker.revision(), MAX_SIGNALS_PER_SNAPSHOT as u64 + 1);

    let mut tracker = SignalTracker::new();
    let unrelated = Message::method_call(WATCHER_PATH, "Get")
        .expect("method call")
        .build(&())
        .expect("method message");
    for _ in 0..MAX_MESSAGES_PER_SNAPSHOT {
        assert_eq!(tracker.note(&unrelated), Ok(false));
    }
    assert_eq!(tracker.note(&unrelated), Err(()));
}

#[test]
#[ignore = "requires private tray bus fixture"]
fn one_shot_evidence_bare_path_host_and_wrong_path() {
    on_private_bus(async |fixture, runtime_handle| {
        let (item_name, _item) = start_item(&fixture, &runtime_handle).await;
        let wrong_path_item = service_name();
        let _wrong = build_service(
            &fixture,
            &runtime_handle,
            &wrong_path_item,
            "/OtherPath",
            SniMock {
                id: "tray-test".into(),
            },
        )
        .await;

        let (state, _sender_rx) = watcher_state(true, vec![item_name.clone()]);
        let watcher = start_watcher(&fixture, &runtime_handle, state.clone()).await;

        assert_eq!(
            observe(&fixture.address, Duration::from_secs(2), &runtime_handle).await,
            usable()
        );

        state.lock().unwrap().items = vec![format!("{item_name}/StatusNotifierItem")];
        assert_eq!(
            observe(&fixture.address, Duration::from_secs(2), &runtime_handle).await,
            usable()
        );

        state.lock().unwrap().items = vec![format!("{item_name}/OtherPath")];
        assert_eq!(
            observe(&fixture.address, Duration::from_secs(2), &runtime_handle).await,
            observation(
                TrayEvidence::Present,
                TrayEvidence::Present,
                TrayEvidence::Lost
            )
        );

        let mut capped = vec!["x/".to_string(); 1023];
        capped.push(item_name.clone());
        state.lock().unwrap().items = capped;
        assert_eq!(
            observe(&fixture.address, Duration::from_secs(2), &runtime_handle).await,
            usable()
        );
        let mut over_cap = vec!["x/".to_string(); 1024];
        over_cap.push(item_name.clone());
        state.lock().unwrap().items = over_cap;
        assert_eq!(
            observe(&fixture.address, Duration::from_secs(2), &runtime_handle).await,
            unavailable_error()
        );

        state.lock().unwrap().items = vec![wrong_path_item.clone()];
        assert_eq!(
            observe(&fixture.address, Duration::from_secs(2), &runtime_handle).await,
            observation(
                TrayEvidence::Present,
                TrayEvidence::Present,
                TrayEvidence::Error
            )
        );
        state.lock().unwrap().items = vec![format!("{wrong_path_item}/OtherPath")];
        assert_eq!(
            observe(&fixture.address, Duration::from_secs(2), &runtime_handle).await,
            observation(
                TrayEvidence::Present,
                TrayEvidence::Present,
                TrayEvidence::Lost
            )
        );

        state.lock().unwrap().items = vec![item_name.clone()];
        state.lock().unwrap().host_registered = false;
        assert_eq!(
            observe(&fixture.address, Duration::from_secs(2), &runtime_handle).await,
            observation(
                TrayEvidence::Present,
                TrayEvidence::Lost,
                TrayEvidence::Present
            )
        );
        state.lock().unwrap().host_registered = true;
        assert_eq!(
            observe(&fixture.address, Duration::from_secs(2), &runtime_handle).await,
            usable()
        );

        watcher
            .release_name(WATCHER_NAME)
            .await
            .expect("release watcher");
        assert_eq!(
            observe(&fixture.address, Duration::from_secs(2), &runtime_handle).await,
            watcher_lost()
        );
    });
}

#[test]
#[ignore = "requires private tray bus fixture"]
fn item_identity_rejects_empty_and_wrong_type_id() {
    on_private_bus(async |fixture, runtime_handle| {
        let empty_name = service_name();
        let _empty = build_service(
            &fixture,
            &runtime_handle,
            &empty_name,
            "/StatusNotifierItem",
            SniMock { id: String::new() },
        )
        .await;
        let wrong_id_name = service_name();
        let _wrong_id = build_service(
            &fixture,
            &runtime_handle,
            &wrong_id_name,
            "/StatusNotifierItem",
            WrongIdSni,
        )
        .await;
        let oversized_id_name = service_name();
        let _oversized_id = build_service(
            &fixture,
            &runtime_handle,
            &oversized_id_name,
            "/StatusNotifierItem",
            SniMock {
                id: "x".repeat(5000),
            },
        )
        .await;
        let (state, _sender_rx) = watcher_state(true, vec![empty_name.clone()]);
        let watcher = start_watcher(&fixture, &runtime_handle, state.clone()).await;

        assert_eq!(
            observe(&fixture.address, Duration::from_secs(2), &runtime_handle).await,
            observation(
                TrayEvidence::Present,
                TrayEvidence::Present,
                TrayEvidence::Error
            )
        );
        state.lock().unwrap().items = vec![wrong_id_name];
        assert_eq!(
            observe(&fixture.address, Duration::from_secs(2), &runtime_handle).await,
            observation(
                TrayEvidence::Present,
                TrayEvidence::Present,
                TrayEvidence::Error
            )
        );
        state.lock().unwrap().items = vec![oversized_id_name];
        assert_eq!(
            observe(&fixture.address, Duration::from_secs(2), &runtime_handle).await,
            observation(
                TrayEvidence::Present,
                TrayEvidence::Present,
                TrayEvidence::Error
            )
        );
        watcher
            .release_name(WATCHER_NAME)
            .await
            .expect("release watcher");
    });
}

#[test]
#[ignore = "requires private tray bus fixture"]
fn monitor_coalesces_burst_and_rejects_stale_snapshot() {
    on_private_bus(async |fixture, runtime_handle| {
        let (item_name, _item) = start_item(&fixture, &runtime_handle).await;
        let (state, _sender_rx) = watcher_state(true, vec![item_name]);
        let (gate, entered_rx, release_tx) = Gate::new();
        state.lock().unwrap().items_gate = Some(gate);
        let watcher = start_watcher(&fixture, &runtime_handle, state.clone()).await;
        let monitor = TrayMonitor::start(
            fixture.address.clone(),
            Duration::from_secs(2),
            &runtime_handle,
        );
        let mut updates = monitor.subscribe();

        wait_entered(entered_rx, 1).await;
        // Change the evidence and send a finite mixed burst while the old
        // snapshot is held. The held snapshot must be rejected, and all queued
        // invalidations coalesced into one retry.
        state.lock().unwrap().host_registered = false;
        for index in 0..6 {
            watcher
                .emit_signal(
                    None::<&str>,
                    WATCHER_PATH,
                    WATCHER_INTERFACE,
                    "StatusNotifierItemRegistered",
                    &(format!("org.kde.StatusNotifierItem-burst-{index}"),),
                )
                .await
                .expect("emit watcher signal");
        }
        for _ in 0..6 {
            watcher
                .emit_signal(
                    None::<&str>,
                    WATCHER_PATH,
                    "org.freedesktop.DBus.Properties",
                    "PropertiesChanged",
                    &(
                        WATCHER_INTERFACE,
                        HashMap::from([("IsStatusNotifierHostRegistered", Value::new(false))]),
                        Vec::<&str>::new(),
                    ),
                )
                .await
                .expect("emit PropertiesChanged");
        }
        release_tx.send_replace(true);

        let expected = observation(
            TrayEvidence::Present,
            TrayEvidence::Lost,
            TrayEvidence::Present,
        );
        let mut observed = Vec::new();
        let wait = async {
            loop {
                let current = *updates.borrow_and_update();
                if let Some(observation) = current {
                    if observed.last() != Some(&observation) {
                        observed.push(observation);
                    }
                    if observation == expected {
                        break;
                    }
                }
                updates
                    .changed()
                    .await
                    .expect("monitor update channel closed before stale retry");
            }
        };
        tokio::time::timeout(Duration::from_secs(3), wait)
            .await
            .expect("timed out waiting for stale snapshot retry");
        assert!(
            observed.iter().all(|observation| !observation.is_usable()),
            "stale Present observation must never be delivered: {observed:?}"
        );
        assert_eq!(observed.last(), Some(&expected));
        assert_eq!(monitor.latest(), Some(expected));
        {
            let state = state.lock().unwrap();
            // A late queued signal may require a third attempt, but the retry
            // bound must reject divergence beyond three attempts.
            assert!(
                (2..=3).contains(&state.items_reads),
                "stale snapshot retries must stay bounded: items_reads={}",
                state.items_reads
            );
            assert!(state.host_reads >= 2);
        }
        watcher
            .release_name(WATCHER_NAME)
            .await
            .expect("release watcher");
    });
}

#[test]
#[ignore = "requires private tray bus fixture"]
fn monitor_host_removal_and_recovery() {
    on_private_bus(async |fixture, runtime_handle| {
        let (item_name, _item) = start_item(&fixture, &runtime_handle).await;
        let (state, _sender_rx) = watcher_state(true, vec![item_name]);
        let watcher = start_watcher(&fixture, &runtime_handle, state.clone()).await;
        let monitor = TrayMonitor::start(
            fixture.address.clone(),
            Duration::from_secs(2),
            &runtime_handle,
        );
        let mut updates = monitor.subscribe();
        wait_for_update(&mut updates, usable()).await;
        let reads_before = {
            let state = state.lock().unwrap();
            (state.host_reads, state.items_reads)
        };
        let idle = tokio::time::timeout(Duration::from_millis(80), updates.changed()).await;
        assert!(idle.is_err(), "monitor must not poll without a signal");
        let reads_after = {
            let state = state.lock().unwrap();
            (state.host_reads, state.items_reads)
        };
        assert_eq!(reads_before, reads_after);

        state.lock().unwrap().host_registered = false;
        watcher
            .emit_signal(
                None::<&str>,
                WATCHER_PATH,
                WATCHER_INTERFACE,
                "StatusNotifierHostUnregistered",
                &(),
            )
            .await
            .expect("emit host loss");
        let host_lost = observation(
            TrayEvidence::Present,
            TrayEvidence::Lost,
            TrayEvidence::Present,
        );
        wait_for_update(&mut updates, host_lost).await;

        state.lock().unwrap().host_registered = true;
        watcher
            .emit_signal(
                None::<&str>,
                WATCHER_PATH,
                WATCHER_INTERFACE,
                "StatusNotifierHostRegistered",
                &(),
            )
            .await
            .expect("emit host recovery");
        wait_for_update(&mut updates, usable()).await;
        watcher
            .release_name(WATCHER_NAME)
            .await
            .expect("release watcher");
    });
}

#[test]
#[ignore = "requires private tray bus fixture"]
fn monitor_owner_loss_and_recovery() {
    on_private_bus(async |fixture, runtime_handle| {
        let (item_name, _item) = start_item(&fixture, &runtime_handle).await;
        let (state, _sender_rx) = watcher_state(true, vec![item_name]);
        let watcher = start_watcher(&fixture, &runtime_handle, state.clone()).await;
        let monitor = TrayMonitor::start(
            fixture.address.clone(),
            Duration::from_secs(2),
            &runtime_handle,
        );
        let mut updates = monitor.subscribe();
        wait_for_update(&mut updates, usable()).await;

        watcher
            .release_name(WATCHER_NAME)
            .await
            .expect("release watcher");
        wait_for_update(&mut updates, watcher_lost()).await;

        watcher
            .request_name(WATCHER_NAME)
            .await
            .expect("reacquire watcher");
        wait_for_update(&mut updates, usable()).await;
        watcher
            .release_name(WATCHER_NAME)
            .await
            .expect("release watcher");
    });
}

#[test]
#[ignore = "requires private tray bus fixture"]
fn monitor_owner_replacement_revalidates_and_recovers() {
    on_private_bus(async |fixture, runtime_handle| {
        let (item_name, _item) = start_item(&fixture, &runtime_handle).await;
        let (state_a, _sender_a) = watcher_state(true, vec![item_name.clone()]);
        let (gate, entered_rx, release_tx) = Gate::new();
        state_a.lock().unwrap().host_gate = Some(gate);
        let watcher_a = start_watcher(&fixture, &runtime_handle, state_a.clone()).await;
        let monitor = TrayMonitor::start(
            fixture.address.clone(),
            Duration::from_secs(2),
            &runtime_handle,
        );
        let mut updates = monitor.subscribe();
        wait_entered(entered_rx, 1).await;

        watcher_a
            .release_name(WATCHER_NAME)
            .await
            .expect("release watcher A");
        let (state_b, _sender_b) = watcher_state(false, vec![item_name.clone()]);
        let watcher_b = start_watcher(&fixture, &runtime_handle, state_b.clone()).await;
        release_tx.send_replace(true);

        let host_lost = observation(
            TrayEvidence::Present,
            TrayEvidence::Lost,
            TrayEvidence::Present,
        );
        wait_for_update(&mut updates, host_lost).await;
        assert!(!monitor.latest().expect("observation").is_usable());

        state_b.lock().unwrap().host_registered = true;
        watcher_b
            .emit_signal(
                None::<&str>,
                WATCHER_PATH,
                WATCHER_INTERFACE,
                "StatusNotifierHostRegistered",
                &(),
            )
            .await
            .expect("emit host recovery");
        wait_for_update(&mut updates, usable()).await;
        drop(monitor);
        watcher_b
            .release_name(WATCHER_NAME)
            .await
            .expect("release watcher B");

        // One-shot observation without signal subscriptions must reject the
        // pinned watcher once its name moves to another connection, even when
        // the old owner still answers with usable-looking evidence.
        let (state_c, _sender_c) = watcher_state(true, vec![item_name.clone()]);
        let (gate_c, entered_c, release_c) = Gate::new();
        state_c.lock().unwrap().host_gate = Some(gate_c);
        let watcher_c = start_watcher(&fixture, &runtime_handle, state_c).await;
        let address = fixture.address.clone();
        let handle = runtime_handle.clone();
        let observe_task = runtime_handle
            .spawn(async move { observe(&address, Duration::from_secs(5), &handle).await });
        wait_entered(entered_c, 1).await;
        watcher_c
            .release_name(WATCHER_NAME)
            .await
            .expect("release watcher C");
        let (state_d, _sender_d) = watcher_state(false, vec![item_name]);
        let watcher_d = start_watcher(&fixture, &runtime_handle, state_d).await;
        release_c.send_replace(true);
        let replaced = tokio::time::timeout(Duration::from_secs(5), observe_task)
            .await
            .expect("one-shot observer did not return")
            .expect("one-shot observer task");
        assert_eq!(replaced, watcher_lost());
        assert!(!replaced.is_usable());
        watcher_d
            .release_name(WATCHER_NAME)
            .await
            .expect("release watcher D");
    });
}

#[test]
#[ignore = "requires private tray bus fixture"]
fn monitor_signal_flood_fails_closed_under_bound() {
    on_private_bus(async |fixture, runtime_handle| {
        let (item_name, _item) = start_item(&fixture, &runtime_handle).await;
        let (state, _sender_rx) = watcher_state(true, vec![item_name]);
        let (gate, entered_rx, release_tx) = Gate::new();
        state.lock().unwrap().items_gate = Some(gate);
        let watcher = start_watcher(&fixture, &runtime_handle, state).await;
        let monitor = TrayMonitor::start(
            fixture.address.clone(),
            Duration::from_secs(10),
            &runtime_handle,
        );
        let mut updates = monitor.subscribe();
        wait_entered(entered_rx, 1).await;

        // Bound the entire emission-to-Error path well inside the 10 s
        // held-gate snapshot budget; the inner deadlines remain 2 s and 1 s.
        let flood = async {
            for index in 0..=MAX_SIGNALS_PER_SNAPSHOT {
                watcher
                    .emit_signal(
                        None::<&str>,
                        WATCHER_PATH,
                        WATCHER_INTERFACE,
                        "StatusNotifierItemRegistered",
                        &(format!("org.kde.StatusNotifierItem-flood-{index}"),),
                    )
                    .await
                    .expect("emit flood signal");
            }
            wait_for_update_within(&mut updates, unavailable_error(), Duration::from_secs(2)).await;
        };
        tokio::time::timeout(Duration::from_secs(5), flood)
            .await
            .expect("signal flood bound must fail closed before the 10 s snapshot timeout");
        let closed = tokio::time::timeout(Duration::from_secs(1), updates.changed()).await;
        assert!(matches!(closed, Ok(Err(_))), "flooded monitor must end");
        assert_eq!(monitor.latest(), Some(unavailable_error()));
        drop(monitor);
        release_tx.send_replace(true);
        watcher
            .release_name(WATCHER_NAME)
            .await
            .expect("release watcher");
    });
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ManualReply {
    WrongHostSignature,
    WrongHostType,
    WrongItemsType,
    OversizeItems,
    OverCapItems,
    HangHost,
}

struct ManualWatcher {
    connection: Connection,
    entered: watch::Receiver<u64>,
}

async fn manual_watcher(fixture: &Fixture, runtime: &Handle, reply: ManualReply) -> ManualWatcher {
    let connection = open_connection(fixture).await;
    drive(&connection, runtime);
    connection
        .request_name(WATCHER_NAME)
        .await
        .expect("request manual watcher");
    let (entered_tx, entered) = watch::channel(0u64);
    let handler_connection = connection.clone();
    let mut stream = MessageStream::from(&connection);
    runtime.spawn(async move {
        while let Some(Ok(message)) = snapshot::next_message(&mut stream).await {
            if message.message_type() != zbus::message::Type::MethodCall
                || message.header().member().map(|name| name.as_str()) != Some("Get")
            {
                continue;
            }
            let Ok((interface, property)) = message.body().deserialize::<(String, String)>() else {
                continue;
            };
            if interface != WATCHER_INTERFACE {
                continue;
            }
            entered_tx.send_modify(|count| *count += 1);
            let header = message.header();
            match (reply, property.as_str()) {
                (ManualReply::WrongHostSignature, "IsStatusNotifierHostRegistered") => {
                    let _ = handler_connection.reply(&header, &42u32).await;
                }
                (ManualReply::WrongHostType, "IsStatusNotifierHostRegistered") => {
                    let _ = handler_connection
                        .reply(&header, &Value::new("not-a-bool"))
                        .await;
                }
                (ManualReply::WrongItemsType, "RegisteredStatusNotifierItems") => {
                    let _ = handler_connection.reply(&header, &Value::new(7u32)).await;
                }
                (ManualReply::OversizeItems, "RegisteredStatusNotifierItems") => {
                    let huge = vec!["x".repeat(600_000)];
                    let _ = handler_connection.reply(&header, &Value::new(huge)).await;
                }
                (ManualReply::OverCapItems, "RegisteredStatusNotifierItems") => {
                    let items = vec!["x/".to_string(); 1025];
                    let _ = handler_connection.reply(&header, &Value::new(items)).await;
                }
                (ManualReply::HangHost, "IsStatusNotifierHostRegistered") => {}
                (_, "IsStatusNotifierHostRegistered") => {
                    let _ = handler_connection.reply(&header, &Value::new(true)).await;
                }
                (_, "RegisteredStatusNotifierItems") => {
                    let _ = handler_connection
                        .reply(&header, &Value::new(Vec::<String>::new()))
                        .await;
                }
                _ => {}
            }
        }
    });
    ManualWatcher {
        connection,
        entered,
    }
}

#[test]
#[ignore = "requires private tray bus fixture"]
fn malformed_oversize_timeout_and_item_cap_fail_closed() {
    on_private_bus(async |fixture, runtime_handle| {
        for reply in [
            ManualReply::WrongHostSignature,
            ManualReply::WrongHostType,
            ManualReply::WrongItemsType,
            ManualReply::OversizeItems,
            ManualReply::OverCapItems,
        ] {
            let watcher = manual_watcher(&fixture, &runtime_handle, reply).await;
            assert_eq!(
                observe(&fixture.address, Duration::from_secs(2), &runtime_handle).await,
                unavailable_error(),
                "{reply:?}"
            );
            watcher
                .connection
                .release_name(WATCHER_NAME)
                .await
                .expect("release manual watcher");
        }

        // One-shot budget timeout while the watcher holds the property reply.
        let watcher = manual_watcher(&fixture, &runtime_handle, ManualReply::HangHost).await;
        let address = fixture.address.clone();
        let handle = runtime_handle.clone();
        let observe_task = runtime_handle
            .spawn(async move { observe(&address, Duration::from_millis(120), &handle).await });
        wait_entered(watcher.entered.clone(), 1).await;
        let result = tokio::time::timeout(Duration::from_secs(2), observe_task)
            .await
            .expect("observe did not respect its deadline")
            .expect("observe task");
        assert_eq!(result, unavailable_error());
        watcher
            .connection
            .release_name(WATCHER_NAME)
            .await
            .expect("release manual watcher");

        // Monitor timeout reports unavailable and ends.
        let watcher = manual_watcher(&fixture, &runtime_handle, ManualReply::HangHost).await;
        let monitor = TrayMonitor::start(
            fixture.address.clone(),
            Duration::from_millis(120),
            &runtime_handle,
        );
        let mut updates = monitor.subscribe();
        wait_entered(watcher.entered.clone(), 1).await;
        wait_for_update(&mut updates, unavailable_error()).await;
        let closed = tokio::time::timeout(Duration::from_secs(1), updates.changed()).await;
        assert!(matches!(closed, Ok(Err(_))), "timed-out monitor must end");
        drop(monitor);
        watcher
            .connection
            .release_name(WATCHER_NAME)
            .await
            .expect("release manual watcher");

        // An oversized pertinent watcher signal fails closed well before the
        // snapshot timeout, just like malformed property replies.
        let (item_name, _item) = start_item(&fixture, &runtime_handle).await;
        let (state, _sender_rx) = watcher_state(true, vec![item_name]);
        let signal_watcher = start_watcher(&fixture, &runtime_handle, state).await;
        let monitor = TrayMonitor::start(
            fixture.address.clone(),
            Duration::from_secs(10),
            &runtime_handle,
        );
        let mut updates = monitor.subscribe();
        wait_for_update_within(&mut updates, usable(), Duration::from_secs(2)).await;
        let oversized = "x".repeat(MAX_SIGNAL_BODY_BYTES + 1);
        signal_watcher
            .emit_signal(
                None::<&str>,
                WATCHER_PATH,
                WATCHER_INTERFACE,
                "StatusNotifierHostRegistered",
                &(oversized.as_str(),),
            )
            .await
            .expect("emit oversized host signal");
        wait_for_update_within(&mut updates, unavailable_error(), Duration::from_secs(2)).await;
        let closed = tokio::time::timeout(Duration::from_secs(1), updates.changed()).await;
        assert!(
            matches!(closed, Ok(Err(_))),
            "oversized signal monitor must end"
        );
        assert_eq!(monitor.latest(), Some(unavailable_error()));
        drop(monitor);
        signal_watcher
            .release_name(WATCHER_NAME)
            .await
            .expect("release signal watcher");
    });
}

#[test]
#[ignore = "requires private tray bus fixture"]
fn monitor_drop_cancels_and_closes_connection() {
    on_private_bus(async |fixture, runtime_handle| {
        let (item_name, _item) = start_item(&fixture, &runtime_handle).await;
        let (state, sender_rx) = watcher_state(true, vec![item_name]);
        let (gate, entered_rx, _release_tx) = Gate::new();
        state.lock().unwrap().host_gate = Some(gate);
        let watcher = start_watcher(&fixture, &runtime_handle, state).await;
        let monitor = TrayMonitor::start(
            fixture.address.clone(),
            Duration::from_secs(2),
            &runtime_handle,
        );
        let mut updates = monitor.subscribe();
        wait_entered(entered_rx, 1).await;
        let mut sender_watch = sender_rx;
        let unique = tokio::time::timeout(
            Duration::from_secs(2),
            sender_watch.wait_for(|sender| sender.is_some()),
        )
        .await
        .expect("timed out waiting for monitor unique name")
        .expect("sender channel closed")
        .clone()
        .expect("monitor sender");

        let observer = open_connection(&fixture).await;
        drive(&observer, &runtime_handle);
        let proxy = zbus::fdo::DBusProxy::new(&observer)
            .await
            .expect("dbus proxy");
        let mut owner_changes = proxy
            .receive_name_owner_changed_with_args(&[(0, unique.as_str())])
            .await
            .expect("name owner changed stream");
        drop(monitor);
        let signal = tokio::time::timeout(
            Duration::from_secs(2),
            std::future::poll_fn(|cx| Pin::new(&mut owner_changes).poll_next(cx)),
        )
        .await
        .expect("timed out waiting for monitor connection close")
        .expect("name owner changed stream ended");
        let args = signal.args().expect("name owner changed args");
        assert_eq!(args.name().as_str(), unique);
        assert!(
            args.new_owner().as_ref().is_none(),
            "dropped monitor must close its connection"
        );
        let closed = tokio::time::timeout(Duration::from_secs(1), updates.changed()).await;
        assert!(
            matches!(closed, Ok(Err(_))),
            "monitor task must be cancelled"
        );
        watcher
            .release_name(WATCHER_NAME)
            .await
            .expect("release watcher");
    });
}

struct ForeignChild {
    child: Child,
}

impl ForeignChild {
    fn spawn(service: &str) -> Self {
        let executable = std::env::current_exe().expect("current test executable");
        let child = Command::new(executable)
            .args([
                "--exact",
                "linux::tray::tests::foreign_helper_service",
                "--ignored",
                "--test-threads=1",
            ])
            .env("TALK_TRAY_FOREIGN_CHILD", "1")
            .env("TALK_TRAY_FOREIGN_SERVICE", service)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn foreign helper process");
        Self { child }
    }
}

impl Drop for ForeignChild {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
#[ignore = "spawned only by the tray foreign-process private bus test"]
fn foreign_helper_service() {
    let Ok(service) = std::env::var("TALK_TRAY_FOREIGN_SERVICE") else {
        return;
    };
    if std::env::var_os("TALK_TRAY_FOREIGN_CHILD").is_none() {
        return;
    }
    let fixture = private_fixture();
    let runtime = test_runtime();
    runtime.block_on(async {
        let runtime_handle = runtime.handle().clone();
        let connection = build_service(
            &fixture,
            &runtime_handle,
            &service,
            "/StatusNotifierItem",
            SniMock {
                id: "foreign-tray".into(),
            },
        )
        .await;
        std::future::pending::<()>().await;
        drop(connection);
    });
}

#[test]
#[ignore = "requires private tray bus fixture"]
fn foreign_process_pid_and_textual_pid_are_rejected() {
    on_private_bus(async |fixture, runtime_handle| {
        let foreign_name = format!("org.kde.StatusNotifierItem-{}-foreign", std::process::id());
        let (state, _sender_rx) =
            watcher_state(true, vec![format!("{foreign_name}/StatusNotifierItem")]);
        let watcher = start_watcher(&fixture, &runtime_handle, state.clone()).await;

        let observer = open_connection(&fixture).await;
        drive(&observer, &runtime_handle);
        let proxy = zbus::fdo::DBusProxy::new(&observer)
            .await
            .expect("dbus proxy");
        let mut acquired = proxy
            .receive_name_owner_changed_with_args(&[(0, foreign_name.as_str())])
            .await
            .expect("name owner changed stream");
        let child = ForeignChild::spawn(&foreign_name);
        let signal = tokio::time::timeout(
            Duration::from_secs(5),
            std::future::poll_fn(|cx| Pin::new(&mut acquired).poll_next(cx)),
        )
        .await
        .expect("timed out waiting for foreign helper to acquire its name")
        .expect("name owner changed stream ended");
        let args = signal.args().expect("name owner changed args");
        assert_eq!(args.name().as_str(), foreign_name);
        assert!(
            args.new_owner().as_ref().is_some(),
            "foreign helper must own its item service"
        );

        let expected = observation(
            TrayEvidence::Present,
            TrayEvidence::Present,
            TrayEvidence::Lost,
        );
        assert_eq!(
            observe(&fixture.address, Duration::from_secs(2), &runtime_handle).await,
            expected
        );
        state.lock().unwrap().items = vec![foreign_name.clone()];
        assert_eq!(
            observe(&fixture.address, Duration::from_secs(2), &runtime_handle).await,
            expected
        );
        drop(child);
        watcher
            .release_name(WATCHER_NAME)
            .await
            .expect("release watcher");
    });
}

#[test]
fn local_session_address_validation_excludes_remote_transports() {
    // Ignored bus tests panic before any bus access when TALK_TEST_ROOT is
    // absent; this ordinary test only exercises the fixture-free bounded path.
    assert!(bus::is_local_session_address(
        "unix:path=/tmp/talk-private-bus.abcdefgh/run/bus"
    ));
    assert!(!bus::is_local_session_address("tcp:host=127.0.0.1,port=1"));
}
