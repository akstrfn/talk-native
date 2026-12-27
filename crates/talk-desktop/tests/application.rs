//! Headless desktop application lifecycle integration test.
//!
//! Slint's testing backend can be initialized only once per process, so every
//! lifecycle scenario runs inside one `#[test]` function and one event-loop
//! context in this process. A standard-library thread watchdog bounds the
//! whole suite independently of the Slint loop and aborts only on a true
//! timeout.

use std::cell::{Cell, RefCell};
#[cfg(any(target_os = "linux", windows, target_os = "android"))]
use std::collections::BTreeMap;
use std::ffi::OsString;
#[cfg(any(target_os = "linux", windows, target_os = "android"))]
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;
#[cfg(any(target_os = "linux", windows, target_os = "android"))]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(any(target_os = "linux", windows, target_os = "android"))]
use std::sync::{Condvar, Mutex};
use std::time::Duration;

use i_slint_backend_testing::init_integration_test_with_system_time;
use slint::ComponentHandle;
use slint::platform::WindowEvent;
use talk_api::AccountSession;
use tokio::sync::{Notify, oneshot};

use talk_desktop::Desktop;
use talk_desktop::Preferences;
#[cfg(any(target_os = "linux", windows, target_os = "android"))]
use talk_desktop::accounts::ProfileSource;
#[cfg(any(target_os = "linux", windows, target_os = "android"))]
use talk_desktop::host::HostError;
use talk_desktop::host::{Chat, HostEnvironment, HostProfile, NativeUrlOpener, run_desktop_on};
use talk_desktop::launch::LaunchMode;
use talk_desktop::profile::DesktopProfile;
#[cfg(any(target_os = "linux", windows, target_os = "android"))]
use talk_desktop::profile::{
    AccountRepository, AppSettings, CredentialBackend, CredentialError, CredentialWrite,
    SavedAccount, SettingsStore,
};

#[cfg(any(target_os = "linux", windows, target_os = "android"))]
#[path = "common/root.rs"]
mod root;
#[cfg(any(target_os = "linux", windows, target_os = "android"))]
use root::TempRoot;
#[path = "common/turn.rs"]
mod turn;
#[path = "common/watchdog.rs"]
mod watchdog;
use turn::event_loop_turn;
#[derive(Clone)]
struct BrowserProbe {
    calls: Rc<Cell<usize>>,
    urls: Rc<RefCell<Vec<String>>>,
    result: Rc<Cell<bool>>,
}

impl BrowserProbe {
    fn new() -> Self {
        Self {
            calls: Rc::new(Cell::new(0)),
            urls: Rc::new(RefCell::new(Vec::new())),
            result: Rc::new(Cell::new(true)),
        }
    }

    fn opener(&self, ui: &Desktop) -> NativeUrlOpener {
        let probe = self.clone();
        NativeUrlOpener::with_dispatch(ui, move |ui, url| {
            assert!(ui.get_native_host());
            probe.calls.set(probe.calls.get() + 1);
            probe.urls.borrow_mut().push(url.to_owned());
            probe.result.get()
        })
    }

    fn calls(&self) -> usize {
        self.calls.get()
    }

    fn urls(&self) -> Vec<String> {
        self.urls.borrow().clone()
    }
}

struct MockChat {
    events: ChatEvents,
}

impl Chat for MockChat {
    fn replace(&mut self, profile: DesktopProfile, session: Option<AccountSession>) {
        self.events.replaces.borrow_mut().push((profile, session));
        self.events.replace_notify.notify_one();
    }

    fn finish(&mut self, done: Box<dyn FnOnce()>) {
        self.events
            .finish_calls
            .set(self.events.finish_calls.get() + 1);
        if self.events.auto_finish {
            done();
        } else {
            let previous = self.events.finish.borrow_mut().replace(done);
            assert!(previous.is_none(), "chat finish accepted twice");
        }
    }
}

impl Drop for MockChat {
    fn drop(&mut self) {
        self.events.dropped.set(true);
    }
}

type ReplaceLog = Rc<RefCell<Vec<(DesktopProfile, Option<AccountSession>)>>>;
type FinishSlot = Rc<RefCell<Option<Box<dyn FnOnce()>>>>;

#[derive(Clone)]
struct ChatEvents {
    replaces: ReplaceLog,
    replace_notify: Arc<Notify>,
    finish: FinishSlot,
    finish_calls: Rc<Cell<usize>>,
    dropped: Rc<Cell<bool>>,
    auto_finish: bool,
}

impl ChatEvents {
    fn new(auto_finish: bool) -> Self {
        Self {
            replaces: Rc::new(RefCell::new(Vec::new())),
            replace_notify: Arc::new(Notify::new()),
            finish: Rc::new(RefCell::new(None)),
            finish_calls: Rc::new(Cell::new(0)),
            dropped: Rc::new(Cell::new(false)),
            auto_finish,
        }
    }

    fn chat(&self) -> Box<dyn Chat> {
        Box::new(MockChat {
            events: self.clone(),
        })
    }

    fn replace_count(&self) -> usize {
        self.replaces.borrow().len()
    }

    fn replace_at(&self, index: usize) -> (DesktopProfile, Option<AccountSession>) {
        self.replaces
            .borrow()
            .get(index)
            .cloned()
            .expect("expected chat replace event")
    }
}

async fn wait_for_replaces(events: &ChatEvents, count: usize) {
    loop {
        if events.replace_count() >= count {
            return;
        }
        events.replace_notify.notified().await;
    }
}

#[cfg(any(target_os = "linux", windows, target_os = "android"))]
struct Gate {
    entered: Mutex<Option<oneshot::Sender<()>>>,
    released: Mutex<bool>,
    ready: Condvar,
}

#[cfg(any(target_os = "linux", windows, target_os = "android"))]
impl Gate {
    fn new() -> (Arc<Self>, oneshot::Receiver<()>) {
        let (sender, receiver) = oneshot::channel();
        (
            Arc::new(Self {
                entered: Mutex::new(Some(sender)),
                released: Mutex::new(false),
                ready: Condvar::new(),
            }),
            receiver,
        )
    }

    fn enter_and_wait(&self) {
        if let Some(sender) = self.entered.lock().expect("gate entry").take() {
            let _ = sender.send(());
        }
        let mut released = self.released.lock().expect("gate release");
        while !*released {
            released = self.ready.wait(released).expect("gate wait");
        }
    }

    fn release(&self) {
        *self.released.lock().expect("gate release") = true;
        self.ready.notify_all();
    }
}

#[cfg(any(target_os = "linux", windows, target_os = "android"))]
struct FakeHostCredentials {
    items: Arc<Mutex<BTreeMap<String, String>>>,
    read_gate: Option<Arc<Gate>>,
    erase_gate: Option<Arc<Gate>>,
    erase_error: Arc<AtomicBool>,
}

#[cfg(any(target_os = "linux", windows, target_os = "android"))]
impl CredentialBackend for FakeHostCredentials {
    fn persistent(&self) -> bool {
        true
    }

    fn read(&mut self, id: &str) -> Result<String, CredentialError> {
        if let Some(gate) = &self.read_gate {
            gate.enter_and_wait();
        }
        Ok(self
            .items
            .lock()
            .expect("fake credentials")
            .get(id)
            .cloned()
            .unwrap_or_default())
    }

    fn write(
        &mut self,
        id: &str,
        value: &str,
        mode: CredentialWrite,
    ) -> Result<(), CredentialError> {
        let mut items = self.items.lock().expect("fake credentials");
        if mode == CredentialWrite::CreateOnly && items.contains_key(id) {
            return Err(CredentialError::Conflict);
        }
        items.insert(id.to_owned(), value.to_owned());
        Ok(())
    }

    fn erase(&mut self, id: &str) -> Result<(), CredentialError> {
        if let Some(gate) = &self.erase_gate {
            gate.enter_and_wait();
        }
        if self.erase_error.load(Ordering::SeqCst) {
            return Err(CredentialError::Unavailable);
        }
        self.items.lock().expect("fake credentials").remove(id);
        Ok(())
    }
}

#[cfg(any(target_os = "linux", windows, target_os = "android"))]
struct HostBackendConfig {
    items: Arc<Mutex<BTreeMap<String, String>>>,
    read_gate: Option<Arc<Gate>>,
    erase_gate: Option<Arc<Gate>>,
    erase_error: bool,
}

#[cfg(any(target_os = "linux", windows, target_os = "android"))]
fn saved_source(path: &Path, config: HostBackendConfig) -> ProfileSource {
    let erase_error = Arc::new(AtomicBool::new(config.erase_error));
    ProfileSource::saved(SettingsStore::new(path.to_path_buf()), move || {
        Box::new(FakeHostCredentials {
            items: config.items.clone(),
            read_gate: config.read_gate.clone(),
            erase_gate: config.erase_gate.clone(),
            erase_error: erase_error.clone(),
        })
    })
}

#[cfg(any(target_os = "linux", windows, target_os = "android"))]
fn setup_saved_profile(
    path: &Path,
    settings: AppSettings,
    account: Option<(&str, &str, &str)>,
) -> (Option<SavedAccount>, Arc<Mutex<BTreeMap<String, String>>>) {
    let items = Arc::new(Mutex::new(BTreeMap::new()));
    let store = SettingsStore::new(path.to_path_buf());
    let mut backend = FakeHostCredentials {
        items: items.clone(),
        read_gate: None,
        erase_gate: None,
        erase_error: Arc::new(AtomicBool::new(false)),
    };
    let mut repository =
        AccountRepository::open(Some(store), &mut backend).expect("open setup repository");
    let saved = if let Some((server, login, password)) = account {
        repository
            .login(
                SavedAccount {
                    id: String::new(),
                    server_url: server.to_owned(),
                    login_name: login.to_owned(),
                    display_name: "Synthetic User".to_owned(),
                    user_id: login.to_owned(),
                    talk_capabilities: Default::default(),
                },
                password,
            )
            .expect("seed synthetic account");
        repository.profile().accounts.first().cloned()
    } else {
        None
    };
    if repository.profile().app != settings {
        repository
            .update_settings(settings)
            .expect("seed synthetic settings");
    }
    (saved, items)
}

const LIFECYCLE_WATCHDOG_TIMEOUT: Duration = Duration::from_secs(30);

/// Independent watchdog outside the Slint event loop. Only a true timeout
/// aborts; normal completion or an earlier panic (disconnected channel) exits
/// quietly. The message is a fixed synthetic-test diagnostic.
fn new_desktop() -> Desktop {
    Desktop::new().expect("testing backend must create Desktop")
}

fn android_back_dismisses_one_layer() {
    use slint::platform::Key;

    let ui = new_desktop();
    ui.set_native_host(true);
    ui.global::<Preferences>().set_mobile(true);
    ui.window().set_size(slint::LogicalSize::new(480., 800.));
    ui.set_show_rooms(true);
    ui.invoke_focus_routing();
    ui.global::<Preferences>().set_open(true);
    let background = Rc::new(Cell::new(false));
    let seen = background.clone();
    ui.on_background_app(move || seen.set(true));

    // Android 16 can send a native key and a predictive Back callback
    // for the same press. The next distinct Back must still work.
    let press = || {
        ui.window().dispatch_event(WindowEvent::KeyPressed {
            text: Key::Back.into(),
        })
    };
    let release = || {
        ui.window().dispatch_event(WindowEvent::KeyReleased {
            text: Key::Back.into(),
        })
    };
    press();
    press();
    release();
    release();
    assert!(!ui.global::<Preferences>().get_open());
    assert!(!background.get());
    press();
    release();
    assert!(background.get());
}

fn browser_contract() {
    let ui = new_desktop();
    ui.set_native_host(true);
    let probe = BrowserProbe::new();
    let opener = probe.opener(&ui);

    for url in [
        "https://example.com/a[b]/c]d?q=[x]#[y]",
        "https://example.com/a%20b/caf%C3%A9?q=na%C3%AFve#frag",
        "https://[::1]:8443/a?b=c#d",
        "http://example.com:8080/path",
    ] {
        for result in [true, false] {
            probe.result.set(result);
            let before = probe.calls();
            probe.urls.borrow_mut().clear();
            assert_eq!(opener.open(url), result, "dispatch result for {url}");
            assert_eq!(probe.calls(), before + 1, "dispatch count for {url}");
            assert_eq!(probe.urls(), vec![url.to_owned()], "exact bytes for {url}");
        }
    }

    let embedded_nul = "https://example.com/a\0b";
    for url in [
        "",
        "http:example.com",
        "javascript:alert(1)",
        "https://user@example.com/",
        "https://example.com:0/",
        "https://example.com/%0a",
        "https://example.com/a b",
        "https://example.com\\@evil.example",
        embedded_nul,
    ] {
        let before = probe.calls();
        assert!(!opener.open(url), "blocked URL {url:?}");
        assert_eq!(probe.calls(), before, "blocked dispatch {url:?}");
    }

    ui.set_native_host(false);
    let before = probe.calls();
    assert!(!opener.open("https://example.com"));
    assert_eq!(probe.calls(), before);
    ui.set_native_host(true);

    // A dropped component is the expired weak state and cannot dispatch.
    let expired_probe = BrowserProbe::new();
    let expired = {
        let dropped_ui = new_desktop();
        dropped_ui.set_native_host(true);
        expired_probe.opener(&dropped_ui)
    };
    assert!(!expired.open("https://example.com"));
    assert_eq!(expired_probe.calls(), 0);
    assert!(expired_probe.urls().is_empty());
}

fn session_only_delayed_chat_shutdown() {
    let ui = new_desktop();
    let probe = BrowserProbe::new();
    let events = ChatEvents::new(false);
    let chat_events = events.clone();
    let browser = probe.opener(&ui);
    let post_browser = browser.clone();
    let closure_probe = probe.clone();
    let result = run_desktop_on(
        &ui,
        LaunchMode::SessionOnly,
        HostProfile::Environment(HostEnvironment::new(
            Some(OsString::from("relative/ignored-config")),
            None,
            Some(OsString::from("invalid-bus")),
        )),
        Some(browser),
        move |ui, runtime, _notice, browser| {
            assert!(ui.window().is_visible(), "shell must be shown before start");
            assert!(ui.get_native_host());
            let preferences = ui.global::<Preferences>();
            assert!(preferences.get_temporary());
            assert!(preferences.get_session_only());
            assert!(preferences.get_open());
            assert!(!preferences.get_offline());
            assert!(browser.open("https://example.com/startup"));
            let weak = ui.as_weak();
            let events = chat_events.clone();
            let browser = browser.clone();
            let probe = closure_probe;
            slint::spawn_local(async move {
                wait_for_replaces(&events, 1).await;
                let (profile, session) = events.replace_at(0);
                assert!(profile.accounts.is_empty());
                assert!(session.is_none());

                let ui = weak.upgrade().expect("UI alive");
                let before = probe.calls();
                assert!(browser.open("https://example.org/room"));
                assert_eq!(probe.calls(), before + 1);

                ui.global::<Preferences>().set_open(false);
                ui.invoke_focus_routing();
                ui.window()
                    .dispatch_event(WindowEvent::WindowActiveChanged(true));
                ui.window()
                    .dispatch_event(WindowEvent::KeyPressed { text: "x".into() });
                assert!(ui.get_reading_focus(), "reading focus active before close");
                ui.window().dispatch_event(WindowEvent::CloseRequested);
                assert!(!ui.window().is_visible());
                assert!(!ui.get_reading_focus());
                assert_eq!(events.finish_calls.get(), 1);
                assert!(!events.dropped.get());

                let before = probe.calls();
                assert!(!browser.open("https://example.org/room"));
                assert_eq!(probe.calls(), before);

                // Repeated close requests are idempotent.
                ui.window().dispatch_event(WindowEvent::CloseRequested);
                assert_eq!(events.finish_calls.get(), 1);

                // The loop, runtime and chat handler remain alive until the
                // delayed chat acknowledgement arrives.
                event_loop_turn().await;
                let (sender, receiver) = oneshot::channel();
                runtime.spawn(async move {
                    let _ = sender.send(());
                });
                receiver.await.expect("runtime alive during shutdown");
                assert!(!events.dropped.get());

                let done = events.finish.borrow_mut().take();
                done.expect("chat finish callback")();
            })
            .expect("spawn session-only driver");
            chat_events.chat()
        },
    );

    assert!(result.is_ok(), "session-only shutdown: {result:?}");
    assert_eq!(events.replace_count(), 1);
    assert_eq!(events.finish_calls.get(), 1);
    assert!(events.dropped.get());

    let preferences = ui.global::<Preferences>();
    preferences.invoke_set_large(true);
    preferences.invoke_login();
    ui.window().dispatch_event(WindowEvent::CloseRequested);
    assert_eq!(events.replace_count(), 1);
    assert_eq!(events.finish_calls.get(), 1);
    assert!(!post_browser.open("https://example.org/room"));
}

#[cfg(any(target_os = "linux", windows, target_os = "android"))]
fn saved_profile_handoff_and_logout() {
    let root = TempRoot::new("saved-handoff");
    let profile_path = root.path().join("NextcloudTalkQtNative.conf");
    let (account, items) = setup_saved_profile(
        &profile_path,
        AppSettings::default(),
        Some(("https://example.invalid", "alice", "synthetic-secret")),
    );
    let account = account.expect("seeded account");
    let ui = new_desktop();
    let probe = BrowserProbe::new();
    let events = ChatEvents::new(false);
    let chat_events = events.clone();
    let source = saved_source(
        &profile_path,
        HostBackendConfig {
            items: items.clone(),
            read_gate: None,
            erase_gate: None,
            erase_error: false,
        },
    );
    let result = run_desktop_on(
        &ui,
        LaunchMode::Saved,
        HostProfile::Source(source),
        Some(probe.opener(&ui)),
        move |ui, _runtime, _notice, _browser| {
            assert!(ui.window().is_visible());
            let preferences = ui.global::<Preferences>();
            assert!(!preferences.get_temporary());
            assert!(!preferences.get_session_only());
            // Simulate the preferences pane being open before a session
            // arrives; login success must close it.
            preferences.set_open(true);
            let weak = ui.as_weak();
            let events = chat_events.clone();
            let logout_id = account.id.clone();
            slint::spawn_local(async move {
                wait_for_replaces(&events, 1).await;
                let (profile, session) = events.replace_at(0);
                assert_eq!(profile.accounts.len(), 1);
                let session = session.expect("saved session published");
                assert_eq!(session.login_name(), "alice");
                assert_eq!(session.app_password(), "synthetic-secret");
                let ui = weak.upgrade().expect("UI alive");
                assert!(!ui.global::<Preferences>().get_open());

                // A preference-only save must not reset chat, and logout
                // must publish None exactly once.
                let preferences = ui.global::<Preferences>();
                preferences.invoke_set_large(true);
                preferences.invoke_logout(logout_id.as_str().into());
                wait_for_replaces(&events, 2).await;
                assert_eq!(events.replace_count(), 2);
                let (profile, session) = events.replace_at(1);
                assert!(profile.accounts.is_empty());
                assert!(session.is_none());
                assert!(preferences.get_open());

                ui.window().dispatch_event(WindowEvent::CloseRequested);
                assert!(!ui.window().is_visible());
                assert_eq!(events.finish_calls.get(), 1);
                event_loop_turn().await;
                assert!(!events.dropped.get());
                let done = events.finish.borrow_mut().take();
                done.expect("chat finish callback")();
            })
            .expect("spawn saved handoff driver");
            chat_events.chat()
        },
    );

    assert!(result.is_ok(), "saved handoff shutdown: {result:?}");
    assert_eq!(events.replace_count(), 2);
    assert_eq!(events.finish_calls.get(), 1);
    assert!(events.dropped.get());
    let stored = SettingsStore::new(&profile_path)
        .load()
        .expect("reload synthetic profile");
    assert!(stored.accounts.is_empty());
    assert!(stored.app.large_text);
}

#[cfg(any(target_os = "linux", windows, target_os = "android"))]
fn close_during_profile_open() {
    let root = TempRoot::new("open");
    let profile_path = root.path().join("NextcloudTalkQtNative.conf");
    let (account, items) = setup_saved_profile(
        &profile_path,
        AppSettings::default(),
        Some(("https://example.invalid", "alice", "synthetic-secret")),
    );
    let _account = account.expect("seeded account");
    let (gate, entered) = Gate::new();
    let ui = new_desktop();
    let probe = BrowserProbe::new();
    let events = ChatEvents::new(true);
    let chat_events = events.clone();
    let browser = probe.opener(&ui);
    let chat_browser = browser.clone();
    let closure_probe = probe.clone();
    let source = saved_source(
        &profile_path,
        HostBackendConfig {
            items,
            read_gate: Some(gate.clone()),
            erase_gate: None,
            erase_error: false,
        },
    );
    let result = run_desktop_on(
        &ui,
        LaunchMode::Saved,
        HostProfile::Source(source),
        Some(browser),
        move |ui, _runtime, _notice, _browser| {
            assert!(ui.window().is_visible());
            let weak = ui.as_weak();
            let events = chat_events.clone();
            let browser = chat_browser;
            let probe = closure_probe;
            slint::spawn_local(async move {
                entered.await.expect("profile open reached credential read");
                assert_eq!(events.replace_count(), 0);
                let ui = weak.upgrade().expect("UI alive");
                ui.window().dispatch_event(WindowEvent::CloseRequested);
                assert!(!ui.window().is_visible());
                assert!(!ui.get_reading_focus());
                assert_eq!(events.finish_calls.get(), 1);
                let before = probe.calls();
                assert!(!browser.open("https://example.org/room"));
                assert_eq!(probe.calls(), before);
                event_loop_turn().await;
                assert!(!events.dropped.get());
                ui.window().dispatch_event(WindowEvent::CloseRequested);
                assert_eq!(events.finish_calls.get(), 1);
                gate.release();
            })
            .expect("spawn profile open driver");
            chat_events.chat()
        },
    );

    assert!(result.is_ok(), "profile open close outcome: {result:?}");
    assert_eq!(events.replace_count(), 0);
    assert_eq!(events.finish_calls.get(), 1);
    assert!(events.dropped.get());
}

#[cfg(any(target_os = "linux", windows, target_os = "android"))]
fn close_during_profile_write(erase_error: bool) {
    let root = TempRoot::new(if erase_error {
        "write-fail"
    } else {
        "write-ok"
    });
    let profile_path = root.path().join("NextcloudTalkQtNative.conf");
    let (account, items) = setup_saved_profile(
        &profile_path,
        AppSettings::default(),
        Some(("https://example.invalid", "alice", "synthetic-secret")),
    );
    let account = account.expect("seeded account");
    let (gate, entered) = Gate::new();
    let ui = new_desktop();
    let probe = BrowserProbe::new();
    let events = ChatEvents::new(true);
    let chat_events = events.clone();
    let browser = probe.opener(&ui);
    let chat_browser = browser.clone();
    let closure_probe = probe.clone();
    let source = saved_source(
        &profile_path,
        HostBackendConfig {
            items: items.clone(),
            read_gate: None,
            erase_gate: Some(gate.clone()),
            erase_error,
        },
    );
    let result = run_desktop_on(
        &ui,
        LaunchMode::Saved,
        HostProfile::Source(source),
        Some(browser),
        move |ui, _runtime, _notice, _browser| {
            assert!(ui.window().is_visible());
            let weak = ui.as_weak();
            let events = chat_events.clone();
            let browser = chat_browser;
            let probe = closure_probe;
            let active_id = account.id.clone();
            slint::spawn_local(async move {
                wait_for_replaces(&events, 1).await;
                assert!(events.replace_at(0).1.is_some());
                let ui = weak.upgrade().expect("UI alive");
                ui.global::<Preferences>()
                    .invoke_logout(active_id.as_str().into());
                entered
                    .await
                    .expect("profile write reached credential erase");
                assert_eq!(events.replace_count(), 1);
                ui.window().dispatch_event(WindowEvent::CloseRequested);
                assert!(!ui.window().is_visible());
                assert!(!ui.get_reading_focus());
                assert_eq!(events.finish_calls.get(), 1);
                let before = probe.calls();
                assert!(!browser.open("https://example.org/room"));
                assert_eq!(probe.calls(), before);
                event_loop_turn().await;
                assert!(!events.dropped.get());
                gate.release();
            })
            .expect("spawn profile write driver");
            chat_events.chat()
        },
    );

    assert_eq!(events.replace_count(), 1);
    assert_eq!(events.finish_calls.get(), 1);
    assert!(events.dropped.get());
    let stored = SettingsStore::new(&profile_path)
        .load()
        .expect("reload synthetic profile");
    if erase_error {
        assert!(matches!(result, Err(HostError::ShutdownFailed)));
        assert_eq!(stored.accounts.len(), 1);
    } else {
        assert!(result.is_ok(), "profile write close outcome: {result:?}");
        assert!(stored.accounts.is_empty());
    }
}

#[cfg(target_os = "linux")]
fn saved_environment_startup() {
    // Invalid injected paths fail pure resolution without showing UI or
    // invoking the chat composition factory.
    let invalid_ui = new_desktop();
    let called = Rc::new(Cell::new(false));
    let driver_called = called.clone();
    let invalid = run_desktop_on(
        &invalid_ui,
        LaunchMode::Saved,
        HostProfile::Environment(HostEnvironment::new(
            Some(OsString::from("relative/config")),
            None,
            None,
        )),
        None,
        move |_ui, _runtime, _notice, _browser| -> Box<dyn Chat> {
            driver_called.set(true);
            panic!("invalid paths must not compose chat");
        },
    );
    assert!(matches!(
        invalid,
        Err(HostError::Configuration(
            "An absolute configuration directory is required."
        ))
    ));
    assert!(!called.get());
    assert!(!invalid_ui.window().is_visible());

    // Production Linux saved/autostart resolution: injected synthetic XDG,
    // historical profile path, settings applied before publish, explicit
    // synthetic bus that fails closed without a temporary downgrade, and
    // autostart still showing the shell without a tray.
    let root = TempRoot::new("saved-env");
    let xdg = root.path().join("xdg");
    let profile_path = xdg.join("Nextcloud").join("NextcloudTalkQtNative.conf");
    let settings = AppSettings {
        large_text: true,
        zoom_percent: 125,
        ..AppSettings::default()
    };
    let (account, _items) = setup_saved_profile(
        &profile_path,
        settings,
        Some(("https://example.invalid", "bob", "synthetic-secret")),
    );
    assert!(account.is_some());
    let bus_address = format!("unix:path={}", root.path().join("no-bus").to_string_lossy());
    let environment = HostEnvironment::new(
        Some(xdg.as_os_str().to_os_string()),
        None,
        Some(OsString::from(bus_address)),
    );
    let ui = new_desktop();
    let probe = BrowserProbe::new();
    let events = ChatEvents::new(true);
    let chat_events = events.clone();
    let result = run_desktop_on(
        &ui,
        LaunchMode::Autostart,
        HostProfile::Environment(environment),
        Some(probe.opener(&ui)),
        move |ui, _runtime, _notice, _browser| {
            assert!(ui.window().is_visible(), "autostart must show safely");
            let preferences = ui.global::<Preferences>();
            assert!(!preferences.get_temporary());
            assert!(!preferences.get_session_only());
            let weak = ui.as_weak();
            let events = chat_events.clone();
            slint::spawn_local(async move {
                wait_for_replaces(&events, 1).await;
                let (profile, session) = events.replace_at(0);
                assert_eq!(profile.accounts.len(), 1);
                assert!(profile.app.large_text);
                assert_eq!(profile.app.zoom_percent, 125);
                assert!(session.is_none());
                let ui = weak.upgrade().expect("UI alive");
                let preferences = ui.global::<Preferences>();
                assert!(preferences.get_large());
                assert_eq!(preferences.get_zoom(), 125);
                assert!(!preferences.get_temporary());
                assert!(!preferences.get_session_only());
                assert!(!preferences.get_profile_unavailable());
                assert!(preferences.get_open());
                ui.window().dispatch_event(WindowEvent::CloseRequested);
                assert_eq!(events.finish_calls.get(), 1);
            })
            .expect("spawn saved environment driver");
            chat_events.chat()
        },
    );
    assert!(result.is_ok(), "saved environment outcome: {result:?}");
    assert_eq!(events.replace_count(), 1);
    assert_eq!(events.finish_calls.get(), 1);
    assert!(events.dropped.get());

    // An unreadable saved profile publishes an explicit unavailable result
    // with None instead of falling back to a temporary profile.
    let unavailable_root = TempRoot::new("saved-unavailable");
    let unavailable_xdg = unavailable_root.path().join("xdg");
    let unavailable_path = unavailable_xdg
        .join("Nextcloud")
        .join("NextcloudTalkQtNative.conf");
    std::fs::create_dir_all(unavailable_path.parent().expect("profile parent"))
        .expect("create synthetic profile parent");
    std::fs::write(&unavailable_path, b"\0").expect("write malformed synthetic profile");
    let unavailable_env = HostEnvironment::new(
        Some(unavailable_xdg.as_os_str().to_os_string()),
        None,
        Some(OsString::from("invalid-bus")),
    );
    let unavailable_ui = new_desktop();
    let unavailable_probe = BrowserProbe::new();
    let unavailable_events = ChatEvents::new(true);
    let unavailable_chat_events = unavailable_events.clone();
    let result = run_desktop_on(
        &unavailable_ui,
        LaunchMode::Saved,
        HostProfile::Environment(unavailable_env),
        Some(unavailable_probe.opener(&unavailable_ui)),
        move |ui, _runtime, _notice, _browser| {
            assert!(ui.window().is_visible());
            let weak = ui.as_weak();
            let events = unavailable_chat_events.clone();
            slint::spawn_local(async move {
                wait_for_replaces(&events, 1).await;
                let (profile, session) = events.replace_at(0);
                assert!(profile.accounts.is_empty());
                assert!(session.is_none());
                let ui = weak.upgrade().expect("UI alive");
                let preferences = ui.global::<Preferences>();
                assert!(preferences.get_profile_unavailable());
                assert!(preferences.get_open());
                assert!(!preferences.get_temporary());
                assert!(!preferences.get_session_only());
                ui.window().dispatch_event(WindowEvent::CloseRequested);
                assert_eq!(events.finish_calls.get(), 1);
            })
            .expect("spawn unavailable profile driver");
            unavailable_chat_events.chat()
        },
    );
    assert!(matches!(result, Err(HostError::ShutdownFailed)));
    assert_eq!(unavailable_events.replace_count(), 1);
    assert_eq!(unavailable_events.finish_calls.get(), 1);
    assert!(unavailable_events.dropped.get());
}

#[cfg(any(target_os = "linux", windows, target_os = "android"))]
fn profile_source_mode_mismatch_fails_closed() {
    let saved_backend_called = Arc::new(AtomicBool::new(false));
    let session_ui = new_desktop();
    let saved_flag = saved_backend_called.clone();
    let result = run_desktop_on(
        &session_ui,
        LaunchMode::SessionOnly,
        HostProfile::Source(ProfileSource::saved(
            SettingsStore::new("synthetic/unused.conf"),
            move || -> Box<dyn CredentialBackend> {
                saved_flag.store(true, Ordering::SeqCst);
                panic!("saved backend must not be constructed in SessionOnly");
            },
        )),
        None,
        move |_ui, _runtime, _notice, _browser| -> Box<dyn Chat> {
            panic!("chat must not be composed for a mismatched source");
        },
    );
    assert!(matches!(result, Err(HostError::ProfileSourceMismatch)));
    assert!(!saved_backend_called.load(Ordering::SeqCst));
    assert!(!session_ui.window().is_visible());

    for mode in [LaunchMode::Saved, LaunchMode::Autostart] {
        let ui = new_desktop();
        let chat_called = Rc::new(Cell::new(false));
        let flag = chat_called.clone();
        let result = run_desktop_on(
            &ui,
            mode,
            HostProfile::Source(ProfileSource::session_only()),
            None,
            move |_ui, _runtime, _notice, _browser| -> Box<dyn Chat> {
                flag.set(true);
                panic!("chat must not be composed for a mismatched source");
            },
        );
        assert!(
            matches!(result, Err(HostError::ProfileSourceMismatch)),
            "mode {mode:?}"
        );
        assert!(!chat_called.get());
        assert!(!ui.window().is_visible());
    }
}

#[test]
fn desktop_application_host_lifecycle_headless() {
    let watchdog = watchdog::Watchdog::start("application", LIFECYCLE_WATCHDOG_TIMEOUT);
    init_integration_test_with_system_time();
    browser_contract();
    android_back_dismisses_one_layer();
    session_only_delayed_chat_shutdown();
    #[cfg(any(target_os = "linux", windows, target_os = "android"))]
    {
        profile_source_mode_mismatch_fails_closed();
        saved_profile_handoff_and_logout();
        close_during_profile_open();
        close_during_profile_write(false);
        close_during_profile_write(true);
        #[cfg(target_os = "linux")]
        saved_environment_startup();
    }
    watchdog.stop();
}
