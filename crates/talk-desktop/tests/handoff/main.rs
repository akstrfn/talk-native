//! End-to-end desktop account-handoff acceptance test over synthetic loopback.
//!
//! One test process initializes Slint's testing backend once and drives real
//! production `host::run_desktop_on`, `chat::make_chat`, generated Preferences
//! callbacks, `AccountsCoordinator`, network driver and `Client`. All service
//! responses come from the local synthetic server; the saved profile and fake
//! persistent credential backend live only in a random private temporary root.

// Linux-only proof: saved persistent storage and saved `run_desktop_on` sources
// intentionally return `UnsupportedSavedLaunch` on non-Linux; session-only
// connected coverage remains cross-platform.
#![cfg(target_os = "linux")]

mod server;
#[path = "../../../talk-api/tests/support/mod.rs"]
mod support;
#[path = "../common/turn.rs"]
mod turn;

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use i_slint_backend_testing::init_integration_test_with_system_time;
use slint::platform::WindowEvent;
use slint::{ComponentHandle, Model, Timer, TimerMode};
use talk_desktop::accounts::ProfileSource;
use talk_desktop::chat;
use talk_desktop::host::{HostProfile, NativeUrlOpener, run_desktop_on};
use talk_desktop::launch::LaunchMode;
use talk_desktop::profile::{
    AccountRepository, CredentialBackend, CredentialError, CredentialWrite, SavedAccount,
    SettingsStore,
};
use talk_desktop::{Desktop, Preferences};
use tokio::runtime::Builder;
use tokio::sync::{mpsc as tokio_mpsc, oneshot};

use server::{
    ALICE_PASSWORD, ALICE_REJECTED_PASSWORD, ALICE_ROTATED_PASSWORD, BOB_LOGIN, BOB_PASSWORD,
    BOB_RETURN_PASSWORD, Event, Fixture, Key, ROOM_TOKEN, ServerState, Who, history_response,
    rooms_response, sent_response,
};

const LATCH_DEADLINE: Duration = Duration::from_secs(10);
const WATCHDOG_TIMEOUT: Duration = Duration::from_secs(30);
const DRAFT_A: &str = "ALPHA-DRAFT";
const DRAFT_B: &str = "BRAVO-DRAFT";
const DRAFT_REAUTH: &str = "ALPHA-REAUTH-DRAFT";
const DRAFT_RECOVERY: &str = "ALPHA-UNCONFIRMED";
const DRAFT_FAILED_SEND: &str = "ALPHA-FAILED-SEND";
const DRAFT_RETRY: &str = "BRAVO-RETRY-DRAFT";
const REPLY_A: &str = "Replying to Alice Alpha: ALPHA-ONLY-102";

#[path = "../common/root.rs"]
mod root;
use root::TempRoot;
#[path = "../common/watchdog.rs"]
mod watchdog;
#[derive(Clone, Default)]
struct BackendControl {
    items: Arc<Mutex<BTreeMap<String, String>>>,
    fail_erase: Arc<Mutex<Option<String>>>,
    reject_write: Arc<Mutex<Option<String>>>,
}

struct FakeBackend {
    control: BackendControl,
}

impl CredentialBackend for FakeBackend {
    fn persistent(&self) -> bool {
        true
    }

    fn read(&mut self, id: &str) -> Result<String, CredentialError> {
        Ok(self
            .control
            .items
            .lock()
            .expect("synthetic credentials")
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
        if self
            .control
            .reject_write
            .lock()
            .expect("synthetic reject")
            .as_deref()
            == Some(value)
        {
            return Err(CredentialError::Unavailable);
        }
        let mut items = self.control.items.lock().expect("synthetic credentials");
        if mode == CredentialWrite::CreateOnly && items.contains_key(id) {
            return Err(CredentialError::Conflict);
        }
        items.insert(id.to_owned(), value.to_owned());
        Ok(())
    }

    fn erase(&mut self, id: &str) -> Result<(), CredentialError> {
        if self
            .control
            .fail_erase
            .lock()
            .expect("synthetic erase")
            .as_deref()
            == Some(id)
        {
            return Err(CredentialError::Unavailable);
        }
        self.control
            .items
            .lock()
            .expect("synthetic credentials")
            .remove(id);
        Ok(())
    }
}

fn seed_profile(path: &Path, base: &str, control: BackendControl) -> (String, String) {
    let store = SettingsStore::new(path.to_path_buf());
    let mut backend = FakeBackend { control };
    let mut repository =
        AccountRepository::open(Some(store), &mut backend).expect("open synthetic saved profile");
    let account = |who: Who| SavedAccount {
        id: String::new(),
        server_url: base.to_owned(),
        login_name: who.login().to_owned(),
        display_name: who.display().to_owned(),
        user_id: who.user_id().to_owned(),
        talk_capabilities: Default::default(),
    };
    repository
        .login(account(Who::Alice), ALICE_PASSWORD)
        .expect("seed synthetic Alice");
    let alice_id = repository
        .profile()
        .accounts
        .iter()
        .find(|entry| entry.login_name == Who::Alice.login())
        .expect("seeded Alice")
        .id
        .clone();
    repository
        .login(account(Who::Bob), BOB_PASSWORD)
        .expect("seed synthetic Bob");
    let bob_id = repository
        .profile()
        .accounts
        .iter()
        .find(|entry| entry.login_name == Who::Bob.login())
        .expect("seeded Bob")
        .id
        .clone();
    repository
        .select(&alice_id)
        .expect("select synthetic Alice");
    (alice_id, bob_id)
}

#[derive(Default)]
struct TestCheckpoints {
    final_poll: AtomicU64,
    requests_at_close: AtomicU64,
    holds_at_close: AtomicU64,
}

async fn bounded<F: Future>(label: &'static str, future: F) -> F::Output {
    let (sender, timeout) = oneshot::channel();
    let sender = RefCell::new(Some(sender));
    let timer = Timer::default();
    timer.start(TimerMode::SingleShot, LATCH_DEADLINE, move || {
        if let Some(sender) = sender.take() {
            let _ = sender.send(());
        }
    });
    tokio::select! {
        value = future => value,
        _ = timeout => panic!("timed out waiting for {label}"),
    }
}

async fn wait_until(label: &'static str, condition: impl Fn() -> bool) {
    bounded(label, async {
        while !condition() {
            turn::event_loop_turn().await;
        }
    })
    .await;
}

async fn wait_held_after(
    events: &mut tokio_mpsc::UnboundedReceiver<Event>,
    expected: Key,
    after: u64,
) -> u64 {
    loop {
        let event = bounded("held server request", events.recv())
            .await
            .expect("server event channel closed");
        match event {
            Event::Held { id, key } if key == expected && id > after => return id,
            Event::Held {
                key: Key::Poll(_), ..
            } => continue,
            Event::Held { key, .. } if key == expected => continue,
            Event::Held { key, .. } => panic!("unexpected held request {key:?}"),
        }
    }
}

async fn wait_disconnected(server: &Arc<ServerState>, id: u64, label: &'static str) {
    wait_until(label, || server.hold_disconnected(id) == Some(true)).await;
}

fn wait_disconnected_blocking(server: &ServerState, id: u64, label: &'static str) {
    let deadline = Instant::now() + LATCH_DEADLINE;
    while server.hold_disconnected(id) != Some(true) {
        assert!(Instant::now() < deadline, "{label}");
        std::thread::yield_now();
    }
}

fn assert_server_clean(server: &ServerState) {
    let unexpected = server.unexpected();
    assert!(
        unexpected.is_empty(),
        "unexpected synthetic server failure: {unexpected:?}"
    );
}

fn assert_only_account_after(server: &ServerState, start: usize, who: Who) {
    assert!(
        server.only_chat_account_after(start, who),
        "stale or foreign-account chat traffic after boundary"
    );
    assert_server_clean(server);
}

fn assert_browser_calls(urls: &[String], base: &str) {
    let expected = format!("{base}/login/approve?flow=synthetic");
    assert_eq!(urls.len(), 3, "browser open count for sign-in flows");
    for url in urls {
        assert!(url == &expected, "browser URL mismatch");
    }
}

#[track_caller]
fn assert_rows(ui: &Desktop, who: Who) {
    let messages = ui.get_messages();
    assert_eq!(messages.row_count(), 2, "synthetic history row count");
    let first = messages.row_data(0).expect("first row");
    assert_eq!(first.body.as_str(), who.body("101"));
    assert!(!first.own);
    assert!(first.actionable);
    assert!(!first.editable);
    assert!(first.quote.is_empty());
    let second = messages.row_data(1).expect("second row");
    assert_eq!(second.body.as_str(), who.body("102"));
    assert!(second.own);
    assert!(second.actionable);
    assert!(second.editable);
    assert_eq!(
        second.quote.as_str(),
        format!("{}: {}", who.other_name(), who.body("101"))
    );
    let rooms = ui.get_rooms();
    assert_eq!(rooms.row_count(), 1);
    let room = rooms.row_data(0).expect("room row");
    assert_eq!(room.token.as_str(), ROOM_TOKEN);
    assert_eq!(room.title.as_str(), who.room_name());
    assert_eq!(room.preview.as_str(), who.body("102"));
    assert_eq!(ui.get_account().as_str(), who.display());
    assert_eq!(ui.get_heading().as_str(), who.room_name());
    assert_eq!(ui.get_active().as_str(), ROOM_TOKEN);
    assert!(ui.get_writable());
}

// A login fetches chat permissions and history independently.
fn account_ready(ui: &Desktop, who: Who) -> bool {
    let messages = ui.get_messages();
    ui.get_room_view().permissions_ready
        && messages.row_count() == 2
        && messages
            .row_data(0)
            .is_some_and(|row| row.body.as_str() == who.body("101"))
        && messages
            .row_data(1)
            .is_some_and(|row| row.body.as_str() == who.body("102"))
}

async fn wait_for_account(ui: &Desktop, who: Who) {
    wait_until("account history and permissions", || account_ready(ui, who)).await;
}

fn assert_alpha_panel(ui: &Desktop) {
    assert_eq!(ui.get_panel().as_str(), "Open in browser?");
    let choices = ui.get_choices();
    let labels: Vec<_> = choices.iter().map(|choice| choice.label).collect();
    assert_eq!(labels, ["Open in browser", "Copy link address", "Cancel"]);
}

fn assert_cleared_for_account_switch(ui: &Desktop, next: Who) {
    assert_eq!(ui.get_messages().row_count(), 0);
    assert!(ui.get_replying().is_empty());
    assert!(ui.get_panel().is_empty());
    assert_eq!(ui.get_choices().row_count(), 0);
    assert!(ui.get_draft().is_empty());
    assert!(!ui.get_writable());
    assert_eq!(ui.get_account().as_str(), next.display());
    assert_eq!(ui.get_heading().as_str(), next.room_name());
    assert_eq!(ui.get_active().as_str(), ROOM_TOKEN);
}

fn assert_reauth_and_removal_disk(
    profile_path: &Path,
    alice_id: &str,
    old_bob_id: &str,
    control: &BackendControl,
) {
    let stored = SettingsStore::new(profile_path.to_path_buf())
        .load()
        .expect("load final synthetic profile");
    assert_eq!(stored.accounts.len(), 2);
    assert!(stored.app.large_text);
    assert!(stored.accounts.iter().any(|entry| entry.id == alice_id));
    let active_id = stored.app.last_active_account_id.clone();
    assert!(active_id != alice_id && active_id != old_bob_id);
    let active = stored
        .accounts
        .iter()
        .find(|entry| entry.id == active_id)
        .expect("returned active account");
    assert_eq!(active.login_name, BOB_LOGIN);
    let bytes = std::fs::read(profile_path).expect("read synthetic profile");
    let text = String::from_utf8_lossy(&bytes);
    for secret in [
        ALICE_PASSWORD,
        BOB_PASSWORD,
        ALICE_ROTATED_PASSWORD,
        ALICE_REJECTED_PASSWORD,
        BOB_RETURN_PASSWORD,
    ] {
        assert!(
            !text.contains(secret),
            "synthetic profile must not persist plaintext credentials"
        );
    }
    let items = control.items.lock().expect("synthetic credentials");
    assert!(
        items
            .get(alice_id)
            .is_some_and(|value| value == ALICE_ROTATED_PASSWORD)
    );
    assert!(
        items
            .get(&active_id)
            .is_some_and(|value| value == BOB_RETURN_PASSWORD)
    );
    assert!(!items.contains_key(old_bob_id));
}

struct Driver {
    ui: slint::Weak<Desktop>,
    server: Arc<ServerState>,
    events: tokio_mpsc::UnboundedReceiver<Event>,
    profile_path: PathBuf,
    control: BackendControl,
    alice_id: String,
    bob_id: String,
    base: String,
    initial_hold: u64,
    checkpoints: Arc<TestCheckpoints>,
}

async fn run_driver(driver: Driver) {
    let Driver {
        ui: weak_ui,
        server,
        mut events,
        profile_path,
        control,
        alice_id,
        bob_id,
        base,
        initial_hold,
        checkpoints,
    } = driver;
    let ui = weak_ui.upgrade().expect("Desktop alive");
    let preferences = ui.global::<Preferences>();

    // 1. Initial saved account A loads through the real Client and driver.
    wait_for_account(&ui, Who::Alice).await;
    assert_rows(&ui, Who::Alice);
    assert!(server.only_chat_account_after(0, Who::Alice));
    assert_server_clean(&server);
    assert_eq!(preferences.get_active_id().as_str(), alice_id);
    assert!(!preferences.get_temporary());
    assert!(!preferences.get_session_only());
    assert!(!preferences.get_open());
    assert!(ui.get_notice().is_empty());

    // Populate outgoing quote, row action flags, reply and panel state.
    ui.set_draft(DRAFT_A.into());
    ui.invoke_activate("102".into(), "reply".into(), "".into());
    assert_eq!(ui.get_replying().as_str(), REPLY_A);
    let open_link = || {
        ui.invoke_activate(
            "102".into(),
            "link".into(),
            "https://example.invalid/alpha".into(),
        );
    };
    open_link();
    assert_alpha_panel(&ui);

    // Hold A's outgoing long poll; switching must cancel it by socket close.
    let outgoing_poll = wait_held_after(&mut events, Key::Poll(Who::Alice), initial_hold).await;
    assert_eq!(server.hold_disconnected(outgoing_poll), Some(false));

    // 2. Settings-only persistence must not replace the live session.
    let caps_before = server.request_count(Key::Caps(Who::Alice));
    let history_before = server.request_count(Key::History(Who::Alice));
    let rooms_before = server.request_count(Key::Rooms(Who::Alice));
    preferences.invoke_set_large(true);
    assert!(preferences.get_large());
    wait_until("settings-only profile save", || {
        SettingsStore::new(profile_path.clone())
            .load()
            .is_ok_and(|stored| stored.app.large_text)
    })
    .await;
    assert_rows(&ui, Who::Alice);
    assert_eq!(ui.get_draft().as_str(), DRAFT_A);
    assert_eq!(ui.get_replying().as_str(), REPLY_A);
    assert_alpha_panel(&ui);

    // A settings-only save issues nothing. A subsequent explicit refresh
    // must revalidate capabilities and rooms without replacing the login.
    assert_eq!(server.request_count(Key::Caps(Who::Alice)), caps_before);
    assert_eq!(server.request_count(Key::Rooms(Who::Alice)), rooms_before);
    let refresh_marker = server.hold_marker();
    server.hold(Key::Rooms(Who::Alice), rooms_response(Who::Alice));
    let refresh_start = server.total_requests();
    ui.invoke_action("refresh".into());
    // The dialog stays visible during revalidation. Trying to use it now
    // must not dispatch the URL (also checked by assert_browser_calls).
    assert!(ui.get_room_view().permissions_pending);
    assert_alpha_panel(&ui);
    ui.invoke_choose(0);
    assert!(ui.get_panel().is_empty());
    assert!(ui.get_notice().contains("Conversation changed"));
    open_link();
    let rooms_hold = wait_held_after(&mut events, Key::Rooms(Who::Alice), refresh_marker).await;
    wait_until("explicit capability refresh", || {
        server.request_count(Key::Caps(Who::Alice)) > caps_before && ui.get_writable()
    })
    .await;
    let traffic = server.chat_keys_after(refresh_start);
    assert_eq!(traffic.len(), 2);
    assert!(traffic.contains(&Key::Rooms(Who::Alice)));
    assert!(traffic.contains(&Key::Caps(Who::Alice)));
    assert_eq!(
        server.request_count(Key::History(Who::Alice)),
        history_before,
        "settings-only save must not reload history"
    );
    assert_eq!(
        server.request_count(Key::Rooms(Who::Alice)),
        rooms_before + 1
    );
    assert_eq!(
        server.hold_disconnected(outgoing_poll),
        Some(false),
        "settings-only save must keep the original poll connected"
    );
    assert_rows(&ui, Who::Alice);
    assert_eq!(ui.get_draft().as_str(), DRAFT_A);
    assert_eq!(ui.get_replying().as_str(), REPLY_A);
    assert_alpha_panel(&ui);
    assert!(
        server.release(rooms_hold),
        "release settings refresh response"
    );
    assert_server_clean(&server);

    // 3. Switch account while A's poll is held; hold B's new history so stale
    //    rows, quotes, actions and panel state must clear before new rows.
    server.hold(Key::History(Who::Bob), history_response(Who::Bob));
    let switch_start = server.total_requests();
    let switch_hold = server.hold_marker();
    preferences.invoke_switch_account(bob_id.clone().into());
    let bob_history = wait_held_after(&mut events, Key::History(Who::Bob), switch_hold).await;
    assert_eq!(preferences.get_active_id().as_str(), bob_id);
    assert_cleared_for_account_switch(&ui, Who::Bob);
    assert_only_account_after(&server, switch_start, Who::Bob);
    wait_disconnected(
        &server,
        outgoing_poll,
        "outgoing poll must close on account switch",
    )
    .await;
    assert_eq!(server.request_count(Key::History(Who::Bob)), 1);
    assert!(server.release(bob_history), "release held B history");
    wait_for_account(&ui, Who::Bob).await;
    assert_rows(&ui, Who::Bob);
    assert!(server.latest_password_matches(Who::Bob, BOB_PASSWORD));
    assert_only_account_after(&server, switch_start, Who::Bob);
    assert!(ui.get_draft().is_empty());
    assert!(ui.get_replying().is_empty());
    assert!(ui.get_panel().is_empty());
    ui.set_draft(DRAFT_B.into());
    let b1_poll = wait_held_after(&mut events, Key::Poll(Who::Bob), switch_hold).await;
    assert_eq!(server.hold_disconnected(b1_poll), Some(false));

    // 4. Return to A: account-scoped draft and A quote restore, B state does not leak.
    let switch2_start = server.total_requests();
    let switch2_hold = server.hold_marker();
    wait_until("Bob account avatar", || {
        ui.get_account_photo()
            .row_data(0)
            .is_some_and(|photo| photo.size().width > 0)
    })
    .await;
    assert_eq!(ui.get_account_initials(), "BB");
    ui.invoke_action("accounts".into());
    assert_eq!(ui.get_panel(), "Switch account");
    let alice = ui
        .get_choices()
        .iter()
        .position(|choice| choice.label.starts_with(Who::Alice.login()))
        .unwrap();
    assert_eq!(
        ui.get_choices().row_data(alice).unwrap().label,
        format!("{} · {base}", Who::Alice.login()).as_str()
    );
    ui.invoke_choose(alice as i32);
    wait_for_account(&ui, Who::Alice).await;
    assert_eq!(ui.get_account_initials(), "AA");
    assert!(
        ui.get_account_photo()
            .row_data(0)
            .is_none_or(|photo| photo.size().width == 0)
    );
    wait_until("Alice draft restored", || {
        ui.get_draft().as_str() == DRAFT_A
    })
    .await;
    wait_until("Alice reply quote restored", || {
        ui.get_replying().as_str() == REPLY_A
    })
    .await;
    wait_disconnected(&server, b1_poll, "outgoing B poll must close on switch").await;
    assert_rows(&ui, Who::Alice);
    assert_eq!(ui.get_replying().as_str(), REPLY_A);
    assert_only_account_after(&server, switch2_start, Who::Alice);
    ui.invoke_action("cancel-reply".into());
    wait_until("reply cleared", || ui.get_replying().is_empty()).await;
    let a2_poll = wait_held_after(&mut events, Key::Poll(Who::Alice), switch2_hold).await;
    assert_eq!(server.hold_disconnected(a2_poll), Some(false));

    // 5. Hold an outgoing send, switch away, and prove unconfirmed text is
    //    recovered into A's draft exactly once with cancellation by socket close.
    let send_hold_marker = server.hold_marker();
    server.hold(Key::Send(Who::Alice), sent_response(Who::Alice, "103"));
    ui.set_draft(DRAFT_RECOVERY.into());
    ui.invoke_send(ui.get_room_scope().target);
    let held_send = wait_held_after(&mut events, Key::Send(Who::Alice), send_hold_marker).await;
    wait_until("send cleared composer", || ui.get_draft().is_empty()).await;
    assert_eq!(
        server.send_texts(Who::Alice),
        vec![DRAFT_RECOVERY.to_owned()]
    );
    let send_switch_start = server.total_requests();
    let send_switch_marker = server.hold_marker();
    preferences.invoke_switch_account(bob_id.clone().into());
    wait_for_account(&ui, Who::Bob).await;
    wait_until("Bob draft restored", || ui.get_draft().as_str() == DRAFT_B).await;
    assert_rows(&ui, Who::Bob);
    assert_only_account_after(&server, send_switch_start, Who::Bob);
    wait_disconnected(
        &server,
        a2_poll,
        "outgoing A poll must close on send switch",
    )
    .await;
    wait_disconnected(
        &server,
        held_send,
        "held outgoing send must close on switch",
    )
    .await;
    assert_eq!(
        server.send_texts(Who::Alice).len(),
        1,
        "cancelled send must not be replayed automatically"
    );
    assert_server_clean(&server);
    let b2_poll = wait_held_after(&mut events, Key::Poll(Who::Bob), send_switch_marker).await;
    assert_eq!(server.hold_disconnected(b2_poll), Some(false));

    let recovery_start = server.total_requests();
    let recovery_marker = server.hold_marker();
    preferences.invoke_switch_account(alice_id.clone().into());
    wait_for_account(&ui, Who::Alice).await;
    wait_until("unconfirmed send recovered once", || {
        ui.get_draft().as_str() == DRAFT_RECOVERY
    })
    .await;
    wait_disconnected(&server, b2_poll, "outgoing B poll must close on return").await;
    assert_eq!(
        server.send_texts(Who::Alice).len(),
        1,
        "cancelled send must not be replayed automatically"
    );
    assert_only_account_after(&server, recovery_start, Who::Alice);
    let a3_poll = wait_held_after(&mut events, Key::Poll(Who::Alice), recovery_marker).await;
    assert_eq!(server.hold_disconnected(a3_poll), Some(false));

    // Explicit failed send restores the exact authored text once and stops.
    server.immediate(
        Key::Send(Who::Alice),
        support::Response::text(500, "synthetic failure"),
    );
    ui.set_draft(DRAFT_FAILED_SEND.into());
    ui.invoke_send(ui.get_room_scope().target);
    wait_until("failed send restored draft", || {
        ui.get_draft().as_str() == DRAFT_FAILED_SEND
            && ui.get_notice().as_str().contains("Send not confirmed")
    })
    .await;
    assert_eq!(
        server.send_texts(Who::Alice),
        vec![DRAFT_RECOVERY.to_owned(), DRAFT_FAILED_SEND.to_owned()]
    );
    assert_rows(&ui, Who::Alice);
    assert_server_clean(&server);

    // 6. Failed reauth preserves the existing session; successful reauth
    //    preserves stable id/scope/draft and switches credentials atomically.
    ui.set_draft(DRAFT_REAUTH.into());
    *control.reject_write.lock().expect("synthetic reject") =
        Some(ALICE_REJECTED_PASSWORD.to_owned());
    server.set_login_approval(Who::Alice, ALICE_REJECTED_PASSWORD);
    let failed_reauth_start = server.total_requests();
    preferences.set_server(base.clone().into());
    preferences.invoke_login();
    wait_until("failed reauth reported", || {
        !preferences.get_connecting() && !preferences.get_login_error().is_empty()
    })
    .await;
    assert!(preferences.get_login_error().as_str().contains("keyring"));
    assert_eq!(preferences.get_active_id().as_str(), alice_id);
    assert_rows(&ui, Who::Alice);
    assert_eq!(ui.get_draft().as_str(), DRAFT_REAUTH);
    assert_eq!(
        server.chat_request_count_after(failed_reauth_start),
        0,
        "failed reauth must not replace live chat traffic"
    );
    assert_eq!(
        server.hold_disconnected(a3_poll),
        Some(false),
        "failed reauth must keep original poll connected"
    );
    assert_server_clean(&server);
    *control.reject_write.lock().expect("synthetic reject") = None;

    server.expect_password(Who::Alice, ALICE_ROTATED_PASSWORD);
    let reauth_start = server.total_requests();
    let reauth_marker = server.hold_marker();
    server.set_login_approval(Who::Alice, ALICE_ROTATED_PASSWORD);
    preferences.set_server(base.clone().into());
    preferences.invoke_login();
    wait_until("successful reauth chat relogin", || {
        !preferences.get_connecting()
            && preferences.get_login_error().is_empty()
            && preferences.get_active_id().as_str() == alice_id
            && server.password_uses_after(reauth_start, Who::Alice, ALICE_ROTATED_PASSWORD) > 0
            && account_ready(&ui, Who::Alice)
            && ui.get_draft().as_str() == DRAFT_REAUTH
    })
    .await;
    wait_disconnected(&server, a3_poll, "old poll must close after reauth handoff").await;
    assert_only_account_after(&server, reauth_start, Who::Alice);
    assert!(server.password_uses_after(reauth_start, Who::Alice, ALICE_ROTATED_PASSWORD) > 0);
    assert!(server.latest_password_matches(Who::Alice, ALICE_ROTATED_PASSWORD));
    assert_rows(&ui, Who::Alice);
    assert!(!preferences.get_open());
    assert!(!preferences.get_rejected());
    let a4_poll = wait_held_after(&mut events, Key::Poll(Who::Alice), reauth_marker).await;
    assert_eq!(server.hold_disconnected(a4_poll), Some(false));

    // 7. Failed removal retains account and live session; confirmed removal
    //    erases the credential and stale scope.
    let removal_switch_start = server.total_requests();
    let removal_switch_marker = server.hold_marker();
    preferences.invoke_switch_account(bob_id.clone().into());
    wait_for_account(&ui, Who::Bob).await;
    wait_until("Bob draft restored before removal", || {
        ui.get_draft().as_str() == DRAFT_B
    })
    .await;
    wait_disconnected(
        &server,
        a4_poll,
        "outgoing A poll must close for removal switch",
    )
    .await;
    assert_only_account_after(&server, removal_switch_start, Who::Bob);
    let b3_poll = wait_held_after(&mut events, Key::Poll(Who::Bob), removal_switch_marker).await;
    assert_eq!(server.hold_disconnected(b3_poll), Some(false));

    *control.fail_erase.lock().expect("synthetic erase") = Some(bob_id.clone());
    let failed_logout_start = server.total_requests();
    preferences.invoke_logout(bob_id.clone().into());
    wait_until("failed removal reported", || {
        !preferences.get_connecting() && !preferences.get_login_error().is_empty()
    })
    .await;
    assert!(preferences.get_login_error().as_str().contains("keyring"));
    assert_eq!(preferences.get_active_id().as_str(), bob_id);
    assert_rows(&ui, Who::Bob);
    assert_eq!(ui.get_draft().as_str(), DRAFT_B);
    assert_eq!(
        SettingsStore::new(profile_path.clone())
            .load()
            .expect("profile during failed removal")
            .accounts
            .len(),
        2
    );
    assert!(
        control
            .items
            .lock()
            .expect("synthetic credentials")
            .contains_key(&bob_id)
    );
    assert_eq!(
        server.chat_request_count_after(failed_logout_start),
        0,
        "failed removal must not reload or replace live chat traffic"
    );
    assert_eq!(
        server.hold_disconnected(b3_poll),
        Some(false),
        "failed removal must keep original poll connected"
    );
    assert_server_clean(&server);
    *control.fail_erase.lock().expect("synthetic erase") = None;

    let removal_start = server.total_requests();
    let removal_marker = server.hold_marker();
    preferences.invoke_logout(bob_id.clone().into());
    wait_until("confirmed removal switches to Alice", || {
        preferences.get_active_id().as_str() == alice_id
            && account_ready(&ui, Who::Alice)
            && ui.get_draft().as_str() == DRAFT_REAUTH
    })
    .await;
    wait_disconnected(&server, b3_poll, "removed B poll must close on logout").await;
    assert_only_account_after(&server, removal_start, Who::Alice);
    assert_rows(&ui, Who::Alice);
    assert!(preferences.get_login_error().is_empty());
    assert_eq!(preferences.get_accounts().row_count(), 1);
    assert!(!ui.get_draft().as_str().contains("BRAVO"));
    let after_removal = SettingsStore::new(profile_path.clone())
        .load()
        .expect("profile after removal");
    assert_eq!(after_removal.accounts.len(), 1);
    assert_eq!(after_removal.accounts[0].id, alice_id);
    assert!(
        !control
            .items
            .lock()
            .expect("synthetic credentials")
            .contains_key(&bob_id)
    );
    let a5_poll = wait_held_after(&mut events, Key::Poll(Who::Alice), removal_marker).await;
    assert_eq!(server.hold_disconnected(a5_poll), Some(false));

    // Returning the removed account creates a fresh id/scope; the old B draft
    // must never revive, and the first poll delivers a current-login 401.
    let return_start = server.total_requests();
    let return_marker = server.hold_marker();
    server.hold(Key::Poll(Who::Bob), support::Response::text(401, ""));
    server.expect_password(Who::Bob, BOB_RETURN_PASSWORD);
    server.set_login_approval(Who::Bob, BOB_RETURN_PASSWORD);
    preferences.set_server(base.clone().into());
    preferences.invoke_login();
    wait_until("removed account returns with fresh scope", || {
        let active = preferences.get_active_id().to_string();
        !preferences.get_connecting()
            && preferences.get_login_error().is_empty()
            && !active.is_empty()
            && active != alice_id
            && active != bob_id
            && account_ready(&ui, Who::Bob)
            && ui.get_draft().is_empty()
            && server.password_uses_after(return_start, Who::Bob, BOB_RETURN_PASSWORD) > 0
            && server.only_chat_account_after(return_start, Who::Bob)
    })
    .await;
    wait_disconnected(&server, a5_poll, "outgoing A poll must close on B return").await;
    assert_only_account_after(&server, return_start, Who::Bob);
    let new_bob_id = preferences.get_active_id().to_string();
    assert_ne!(new_bob_id, bob_id);
    assert_rows(&ui, Who::Bob);
    assert!(ui.get_draft().is_empty());
    assert!(ui.get_replying().is_empty());
    assert!(ui.get_panel().is_empty());
    assert_eq!(preferences.get_accounts().row_count(), 2);
    assert_eq!(
        SettingsStore::new(profile_path.clone())
            .load()
            .expect("profile after return")
            .accounts
            .len(),
        2
    );
    assert!(server.latest_password_matches(Who::Bob, BOB_RETURN_PASSWORD));
    let current_401 = wait_held_after(&mut events, Key::Poll(Who::Bob), return_marker).await;
    assert_eq!(server.hold_disconnected(current_401), Some(false));
    assert_rows(&ui, Who::Bob);
    assert!(!preferences.get_rejected());
    ui.set_draft(DRAFT_RETRY.into());
    assert!(
        server.release(current_401),
        "release current-login 401 poll"
    );
    wait_until("current 401 rejects login and clears UI", || {
        preferences.get_rejected()
            && preferences.get_open()
            && ui.get_messages().row_count() == 0
            && ui.get_active().is_empty()
            && !ui.get_writable()
            && ui.get_draft().is_empty()
    })
    .await;
    assert_eq!(preferences.get_active_id().as_str(), new_bob_id);
    assert!(ui.get_account().is_empty());
    assert!(ui.get_replying().is_empty());
    assert!(ui.get_panel().is_empty());
    assert_eq!(preferences.get_accounts().row_count(), 2);
    assert!(
        control
            .items
            .lock()
            .expect("synthetic credentials")
            .contains_key(&new_bob_id)
    );

    // 8. Explicit retry refreshes capabilities and session, reloads history
    //    and recovers the scoped draft without a new account id.
    let retry_start = server.total_requests();
    let retry_caps_before = server.request_count(Key::Caps(Who::Bob));
    let retry_marker = server.hold_marker();
    preferences.invoke_retry();
    wait_until("explicit retry reloads current account", || {
        !preferences.get_rejected()
            && !preferences.get_open()
            && !preferences.get_connecting()
            && preferences.get_login_error().is_empty()
            && preferences.get_active_id().as_str() == new_bob_id
            && account_ready(&ui, Who::Bob)
            && ui.get_draft().as_str() == DRAFT_RETRY
            && server.password_uses_after(retry_start, Who::Bob, BOB_RETURN_PASSWORD) > 0
            && server.request_count(Key::Caps(Who::Bob)) > retry_caps_before
            && server.only_chat_account_after(retry_start, Who::Bob)
    })
    .await;
    let final_poll = wait_held_after(&mut events, Key::Poll(Who::Bob), retry_marker).await;
    assert!(
        server.request_count(Key::Caps(Who::Bob)) > retry_caps_before,
        "explicit retry must refresh capabilities"
    );
    assert_only_account_after(&server, retry_start, Who::Bob);
    assert!(
        server
            .chat_keys_after(retry_start)
            .iter()
            .all(|key| matches!(
                key,
                Key::Caps(Who::Bob)
                    | Key::Avatar(Who::Bob)
                    | Key::Rooms(Who::Bob)
                    | Key::History(Who::Bob)
                    | Key::Poll(Who::Bob)
            )),
        "retry must not replay unrelated or stale effects"
    );
    assert_rows(&ui, Who::Bob);
    assert_eq!(ui.get_draft().as_str(), DRAFT_RETRY);

    // 9. Close while the exact final held long poll is still connected.
    assert_eq!(
        server.hold_disconnected(final_poll),
        Some(false),
        "final held poll must be connected before close"
    );
    checkpoints.final_poll.store(final_poll, Ordering::SeqCst);
    checkpoints
        .requests_at_close
        .store(server.total_requests() as u64, Ordering::SeqCst);
    checkpoints
        .holds_at_close
        .store(server.hold_marker(), Ordering::SeqCst);
    ui.window().dispatch_event(WindowEvent::CloseRequested);
}

#[test]
fn desktop_account_handoff_boundary_end_to_end() {
    let watchdog = watchdog::Watchdog::start("handoff", WATCHDOG_TIMEOUT);
    init_integration_test_with_system_time();

    let runtime = Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("synthetic test runtime");
    let Fixture {
        state: server,
        server: test_server,
        events,
        base,
    } = runtime.block_on(Fixture::start());
    let root = TempRoot::new("account-handoff");
    let profile_path = root.path().join("NextcloudTalkQtNative.conf");
    let control = BackendControl::default();
    let (alice_id, bob_id) = seed_profile(&profile_path, &base, control.clone());

    let ui = Desktop::new().expect("testing backend must create Desktop");
    let browser_urls = Rc::new(RefCell::new(Vec::<String>::new()));
    let browser_calls = browser_urls.clone();
    let browser = NativeUrlOpener::with_dispatch(&ui, move |ui, url| {
        assert!(ui.get_native_host(), "browser open requires native host");
        browser_calls.borrow_mut().push(url.to_owned());
        true
    });
    let source_control = control.clone();
    let source = ProfileSource::saved(SettingsStore::new(profile_path.clone()), move || {
        Box::new(FakeBackend {
            control: source_control.clone(),
        })
    });

    let initial_hold = server.hold_marker();
    server.hold(Key::Poll(Who::Alice), support::Response::new(304));
    let checkpoints = Arc::new(TestCheckpoints::default());
    let driver = Driver {
        ui: ui.as_weak(),
        server: server.clone(),
        events,
        profile_path: profile_path.clone(),
        control: control.clone(),
        alice_id: alice_id.clone(),
        bob_id: bob_id.clone(),
        base: base.clone(),
        initial_hold,
        checkpoints: Arc::clone(&checkpoints),
    };
    slint::spawn_local(async move {
        run_driver(driver).await;
    })
    .expect("spawn handoff driver");

    let result = run_desktop_on(
        &ui,
        LaunchMode::Saved,
        HostProfile::Source(source),
        Some(browser),
        chat::make_chat,
    );
    assert!(
        result.is_ok(),
        "host must return successfully after held-poll close"
    );
    assert_server_clean(&server);
    let final_poll = checkpoints.final_poll.load(Ordering::SeqCst);
    assert!(final_poll != 0, "driver must record the final held poll");
    wait_disconnected_blocking(
        &server,
        final_poll,
        "final held poll must disconnect after host returns",
    );
    assert_eq!(server.hold_disconnected(final_poll), Some(true));
    assert_eq!(
        server.total_requests() as u64,
        checkpoints.requests_at_close.load(Ordering::SeqCst),
        "no synthetic request may occur after CloseRequested"
    );
    assert_eq!(
        server.hold_marker(),
        checkpoints.holds_at_close.load(Ordering::SeqCst),
        "no new held request may occur after CloseRequested"
    );
    assert_browser_calls(&browser_urls.borrow(), &base);
    assert_reauth_and_removal_disk(&profile_path, &alice_id, &bob_id, &control);
    assert_server_clean(&server);

    server.release_all_holds();
    drop(test_server);
    runtime.shutdown_background();

    watchdog.stop();
}
