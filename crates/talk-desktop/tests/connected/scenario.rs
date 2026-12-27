//! Production-wired B2 connected acceptance scenario.
//!
//! The single integration test calls this with the real
//! `talk_desktop::chat::make_chat(&Desktop, Handle, NativeNotice,
//! NativeUrlOpener) -> Box<dyn host::Chat>`. All assertions go through the
//! generated UI callbacks/properties, real `Window::take_snapshot` output in a
//! stable timeline-only body band, the shared `Model` tracker and real
//! numeric loopback HTTP requests. No chat stub or scratch host proof exists.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use slint::platform::{Key, WindowEvent};
use slint::{ComponentHandle, LogicalPosition, Model, SharedString};
use talk_api::AccountSession;
use talk_desktop::accounts::ProfileSource;
use talk_desktop::host::{Chat, HostProfile, NativeNotice, NativeUrlOpener, run_desktop_on};
use talk_desktop::launch::LaunchMode;
use talk_desktop::profile::DesktopProfile;
use talk_desktop::{ComposerMenu, Desktop, Preferences, SharedTab};
use tokio::runtime::Handle;
use tokio::sync::{Notify, mpsc};

use super::fixture::{
    ALPHA_LAST, ALPHA_LONG, ALPHA_MEDIUM, ALPHA_SHORT, BOB_COLOR, CAROL_COLOR, ConnectedFixture,
    DRAFT_UTF8, FILE_COLOR, FixtureEvent, FixtureLatches, HeldPollRecord, INCOMING_BODY,
    PollStarted, REPLY_TARGET, REPLY_TEXT, ROOM_B, ROOM_C, ROOM_COLOR, ROOM_FAVOURITE, query_value,
    request_path,
};
use super::harness::{
    BrowserProbe, Checkpoints, Flag, Frame, ModelChange, TimelineBand, event_loop_turn,
    interact_turns, same_message_model, timeline_row_diff, wait_for_response, watch_model,
    yield_until,
};

const FINAL_CHECKPOINT: &str = "connected scenario final checkpoint";
const CLOSE_CHECKPOINT: &str = "connected close under blocked poll";
const CHAT_A_PATH: &str = "/ocs/v2.php/apps/spreed/api/v1/chat/room-a";
const BETA_102_PREFIX: &str = "Beta 102";

#[derive(Clone, Debug)]
struct ReplaceMeta {
    accounts: usize,
    has_session: bool,
}

#[derive(Clone)]
struct ChatObservation {
    replaces: Rc<RefCell<Vec<ReplaceMeta>>>,
    notify: Arc<Notify>,
    finish_calls: Rc<Cell<usize>>,
}

impl ChatObservation {
    fn new() -> Self {
        Self {
            replaces: Rc::new(RefCell::new(Vec::new())),
            notify: Arc::new(Notify::new()),
            finish_calls: Rc::new(Cell::new(0)),
        }
    }

    async fn wait_replaces(&self, count: usize) {
        loop {
            if self.replaces.borrow().len() >= count {
                return;
            }
            self.notify.notified().await;
        }
    }

    fn meta(&self, index: usize) -> ReplaceMeta {
        self.replaces
            .borrow()
            .get(index)
            .cloned()
            .expect("expected chat handoff event")
    }
}

/// Strict delegating observer around the real production `Box<dyn Chat>`. It
/// does not emulate chat behavior; it only records handoff metadata and routes
/// every call to the real factory product so the driver has a deterministic
/// initial-load latch.
struct ObservedChat {
    inner: Box<dyn Chat>,
    events: ChatObservation,
    fixture: Arc<ConnectedFixture>,
    watch: ScenarioWatch,
}

impl Chat for ObservedChat {
    fn replace(&mut self, profile: DesktopProfile, session: Option<AccountSession>) {
        let meta = ReplaceMeta {
            accounts: profile.accounts.len(),
            has_session: session.is_some(),
        };
        self.inner.replace(profile, session);
        self.events.replaces.borrow_mut().push(meta);
        self.events.notify.notify_one();
    }

    fn finish(&mut self, done: Box<dyn FnOnce()>) {
        self.events
            .finish_calls
            .set(self.events.finish_calls.get() + 1);
        let fixture = Arc::clone(&self.fixture);
        let watch = self.watch.clone();
        let host_done = done;
        let checked_done = Box::new(move || {
            let record = watch
                .final_hold()
                .expect("Chat::finish acknowledged without retained final blocked A poll");
            let index = record.index;
            assert!(
                fixture.wait_for_disconnect(&record, Duration::from_secs(5)),
                "Chat::finish acknowledged before blocked A long poll {index} disconnected from the server"
            );
            assert!(
                record.is_disconnected(),
                "final blocked A poll {index} must remain disconnected"
            );
            watch.finish_disconnect_checked.set(true);
            host_done();
        });
        self.inner.finish(checked_done);
    }
}

#[derive(Clone)]
struct ScenarioWatch {
    checkpoints: Checkpoints,
    final_reached: Flag,
    final_poll_held: Flag,
    finish_disconnect_checked: Flag,
    final_poll_index: Rc<RefCell<Option<u32>>>,
    final_hold: Rc<RefCell<Option<Arc<HeldPollRecord>>>>,
}

impl ScenarioWatch {
    fn new() -> Self {
        Self {
            checkpoints: Checkpoints::default(),
            final_reached: Flag::default(),
            final_poll_held: Flag::default(),
            finish_disconnect_checked: Flag::default(),
            final_poll_index: Rc::new(RefCell::new(None)),
            final_hold: Rc::new(RefCell::new(None)),
        }
    }

    fn mark(&self, name: &'static str) {
        self.checkpoints.mark(name);
    }

    fn set_final_poll_index(&self, index: u32) {
        *self.final_poll_index.borrow_mut() = Some(index);
    }

    fn final_poll_index(&self) -> Option<u32> {
        *self.final_poll_index.borrow()
    }

    fn set_final_hold(&self, hold: Arc<HeldPollRecord>) {
        *self.final_hold.borrow_mut() = Some(hold);
    }

    fn final_hold(&self) -> Option<Arc<HeldPollRecord>> {
        self.final_hold.borrow().clone()
    }
}

/// Runs the full B2 acceptance scenario with the production chat factory.
pub fn run<F>(make_chat: F)
where
    F: FnOnce(&Desktop, Handle, NativeNotice, NativeUrlOpener) -> Box<dyn Chat>,
{
    let ui = Desktop::new().expect("testing backend must create Desktop");
    // Android normally takes its window size from the device. Supply the
    // desktop viewport used by TimelineBand on the headless backend.
    #[cfg(target_os = "android")]
    ui.window().set_size(slint::LogicalSize::new(
        talk_desktop::host::INITIAL_WIDTH,
        talk_desktop::host::INITIAL_HEIGHT,
    ));
    let probe = BrowserProbe::new();
    let opener = probe.opener(&ui);
    let observation = ChatObservation::new();
    let watch = ScenarioWatch::new();
    let fixture_slot: Rc<RefCell<Option<Arc<ConnectedFixture>>>> = Rc::new(RefCell::new(None));

    let result = {
        let observation = observation.clone();
        let watch = watch.clone();
        let fixture_slot = fixture_slot.clone();
        let probe = probe.clone();
        run_desktop_on(
            &ui,
            LaunchMode::SessionOnly,
            HostProfile::Source(ProfileSource::session_only()),
            Some(opener),
            move |ui, runtime, notice, browser| {
                assert!(
                    ui.window().is_visible(),
                    "host must show shell before start"
                );
                assert!(ui.get_native_host());
                let (fixture, latches) = ConnectedFixture::start(&runtime);
                let base = fixture.base_url();
                *fixture_slot.borrow_mut() = Some(Arc::clone(&fixture));

                let weak = ui.as_weak();
                let driver_fixture = Arc::clone(&fixture);
                let driver_observation = observation.clone();
                let driver_watch = watch.clone();
                let driver_probe = probe.clone();
                slint::spawn_local(async move {
                    drive_scenario(
                        weak,
                        driver_fixture,
                        latches,
                        base,
                        driver_observation,
                        driver_watch,
                        driver_probe,
                    )
                    .await;
                })
                .expect("spawn connected B2 scenario driver");

                let inner = make_chat(ui, runtime, notice, browser);
                Box::new(ObservedChat {
                    inner,
                    events: observation,
                    fixture,
                    watch,
                })
            },
        )
    };

    assert!(
        result.is_ok(),
        "connected scenario host run failed: {result:?}"
    );
    assert_eq!(
        observation.meta(0).accounts,
        0,
        "initial temporary handoff must have no account"
    );
    assert!(!observation.meta(0).has_session);
    assert_eq!(observation.meta(1).accounts, 1, "login commits one account");
    assert!(observation.meta(1).has_session, "login publishes a session");
    assert_eq!(
        observation.finish_calls.get(),
        1,
        "host must request exactly one real chat finish"
    );
    watch.checkpoints.require(FINAL_CHECKPOINT);
    watch.checkpoints.require(CLOSE_CHECKPOINT);
    assert!(
        watch.final_reached.get(),
        "scenario did not reach final checkpoint"
    );
    assert!(
        watch.final_poll_held.get(),
        "close must happen while the final long poll is blocked"
    );
    assert!(
        watch.finish_disconnect_checked.get(),
        "Chat::finish must be acknowledged only after the exact final held poll disconnects"
    );
    let final_index = watch
        .final_poll_index()
        .expect("final blocked A poll index recorded before close");
    assert!(
        final_index >= 3,
        "expected initial, cancelled selection and final held A polls, got final index {final_index}"
    );
    let final_hold = watch
        .final_hold()
        .expect("final exact held A poll retained through disconnect");
    assert_eq!(final_hold.index, final_index);
    assert!(final_hold.is_disconnected());
    assert_eq!(probe.calls.get(), 1, "exactly one fake browser handoff");
    let base = fixture_slot
        .borrow()
        .as_ref()
        .expect("fixture stored")
        .base_url();
    assert_eq!(
        probe.urls.borrow().as_slice(),
        [format!("{base}/login/flow/1")],
        "browser handoff must match the validated login URL"
    );

    let fixture = fixture_slot
        .borrow_mut()
        .take()
        .expect("connected fixture retained for final assertions");
    let final_record = fixture
        .held_poll(ROOM_FAVOURITE, final_index)
        .expect("final held A poll record");
    assert!(Arc::ptr_eq(&final_hold, &final_record));
    assert!(
        final_record.is_disconnected(),
        "final blocked A long poll must be disconnected after host finishes"
    );
    let switched_record = fixture
        .held_poll(ROOM_FAVOURITE, 2)
        .expect("old selection A poll record");
    assert!(
        switched_record.is_disconnected(),
        "old selection A poll must remain disconnected after room switch"
    );
    assert_eq!(
        fixture.send_requests(),
        1,
        "exactly one message POST acknowledgement"
    );
    assert!(
        fixture.held_polls_for(ROOM_FAVOURITE) >= 3,
        "initial, cancelled selection and final A long polls must all have been held"
    );
    let requests = fixture.requests();
    assert_no_writes_or_reads(&requests);
    assert_requests_never_implicitly_read(&requests);
    assert_eq!(
        requests
            .iter()
            .filter(
                |request| request.method == "POST" && request_path(&request.target) == CHAT_A_PATH
            )
            .count(),
        1,
        "exactly one chat POST is allowed in this scenario"
    );
}

struct DriverContext<'a> {
    ui: &'a Desktop,
    fixture: Arc<ConnectedFixture>,
    latches: FixtureLatches,
    base: String,
    observation: ChatObservation,
    watch: ScenarioWatch,
    probe: BrowserProbe,
}

async fn drive_scenario(
    weak: slint::Weak<Desktop>,
    fixture: Arc<ConnectedFixture>,
    latches: FixtureLatches,
    base: String,
    observation: ChatObservation,
    watch: ScenarioWatch,
    probe: BrowserProbe,
) {
    let ui = weak.upgrade().expect("UI alive");
    let mut ctx = DriverContext {
        ui: &ui,
        fixture,
        latches,
        base,
        observation,
        watch,
        probe,
    };
    ctx.run().await;
}

impl DriverContext<'_> {
    async fn run(&mut self) {
        let ui = self.ui;
        let base = self.base.clone();

        // 1. Temporary profile, real Preferences.login and real factory handoff.
        self.observation.wait_replaces(1).await;
        let first = self.observation.meta(0);
        assert_eq!(first.accounts, 0);
        assert!(!first.has_session);
        let preferences = ui.global::<Preferences>();
        assert!(preferences.get_temporary());
        assert!(preferences.get_session_only());
        assert!(preferences.get_open());
        self.watch.mark("temporary profile loaded");

        preferences.set_server(base.as_str().into());
        preferences.invoke_login();
        self.observation.wait_replaces(2).await;
        let second = self.observation.meta(1);
        assert_eq!(second.accounts, 1);
        assert!(second.has_session);
        assert!(!preferences.get_open(), "login must close Preferences");
        assert_eq!(
            preferences.get_accounts().row_data(0).unwrap().label,
            format!("{} · {base}", super::fixture::LOGIN_NAME).as_str()
        );
        assert!(!preferences.get_active_id().is_empty());
        assert_eq!(preferences.get_accounts().row_count(), 1);
        assert_eq!(self.probe.calls.get(), 1);
        self.watch.mark("real login and browser handoff");

        // 2. Capabilities, favourite-first rooms and A history. Wait on
        //    server-side request latches plus the production model notification,
        //    then bounded event-loop turns for the capabilities publication.
        let message_model = ui.get_messages();
        let initial_watch = watch_model(&message_model);
        let _ = initial_watch.take();
        wait_fixture_events(
            &mut self.latches.events,
            &[
                FixtureEvent::Capabilities,
                FixtureEvent::Rooms,
                FixtureEvent::HistoryA,
            ],
            "initial capabilities/rooms/A-history requests",
        )
        .await;
        initial_watch
            .wait_until(|| message_keys(ui) == ["101", "102", "103", "104", "105"])
            .await;
        assert!(
            same_message_model(&ui.get_messages(), &message_model),
            "initial A history must retain the production message model handle"
        );
        wait_for_response("capabilities applied", || {
            ui.get_silent_available()
                && ui.get_heading().as_str() == "Alpha"
                && ui.get_rooms().row_count() >= 3
        })
        .await;
        let rooms = ui.get_rooms();
        let first_room = rooms.row_data(0).expect("first room row");
        assert_eq!(first_room.token.as_str(), ROOM_FAVOURITE);
        assert!(first_room.favourite, "favourite room must sort first");
        assert_eq!(first_room.title.as_str(), "Alpha");
        assert_eq!(first_room.status.as_str(), "Online");
        assert!(self.fixture.requests().iter().any(|request| {
            request_path(&request.target).ends_with("/v4/room")
                && query_value(&request.target, "includeStatus") == Some("1")
        }));
        assert_eq!(ui.get_subtitle().as_str(), "Online · At the desk");
        let room_order: Vec<String> = (0..rooms.row_count())
            .filter_map(|row| rooms.row_data(row).map(|room| room.token.to_string()))
            .collect();
        assert_eq!(
            room_order,
            vec![
                ROOM_FAVOURITE.to_owned(),
                ROOM_C.to_owned(),
                ROOM_B.to_owned()
            ],
            "favourites sort before later non-favourite activity"
        );
        assert_eq!(ui.get_heading().as_str(), "Alpha");
        assert_eq!(message_keys(ui), ["101", "102", "103", "104", "105"]);
        assert_eq!(message_body(ui, "101").as_deref(), Some(ALPHA_SHORT));
        assert_eq!(message_body(ui, "102").as_deref(), Some(ALPHA_LONG));
        assert_eq!(message_body(ui, "103").as_deref(), Some(ALPHA_MEDIUM));
        assert_eq!(message_body(ui, "105").as_deref(), Some(ALPHA_LAST));
        assert!(
            !messages_contain(ui, "Beta "),
            "room B text must not leak into A"
        );
        assert_requests_never_implicitly_read(&self.fixture.requests());
        assert_eq!(self.fixture.send_requests(), 0);
        self.watch
            .mark("capabilities rooms history first favourite");

        yield_until(32, "two room avatars and the message author", || {
            let frame = Frame::take(ui);
            frame.pixels(ROOM_COLOR) > 1800 && frame.pixels(BOB_COLOR) > 500
        })
        .await;

        // Exercise the same generated menu callbacks as pointer and keyboard
        // users. These read-only paths must not start a write or publish PII.
        ui.invoke_action("diagnostics".into());
        assert_eq!(ui.get_panel(), "Diagnostics");
        let diagnostics = ui.get_info();
        assert!(diagnostics.contains("Push:") && diagnostics.contains("Last message POST: none"));
        assert!(!diagnostics.contains("features:") && !diagnostics.contains("unread:"));
        for secret in [
            super::fixture::APP_PASSWORD,
            super::fixture::LOGIN_NAME,
            ROOM_FAVOURITE,
            ALPHA_SHORT,
            "127.0.0.1",
        ] {
            assert!(
                !diagnostics.contains(secret),
                "diagnostics leaked synthetic data"
            );
        }
        assert_eq!(
            ui.get_choices().row_data(0).unwrap().label,
            "Copy diagnostics"
        );
        ui.invoke_action("close".into());
        ui.invoke_action("details".into());
        assert!(
            ui.get_choices()
                .iter()
                .any(|row| row.label == "Remove favourite")
        );
        assert!(ui.get_docked() && !ui.get_modal());
        let tap = |text: SharedString| {
            ui.window()
                .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
            ui.window()
                .dispatch_event(WindowEvent::KeyReleased { text });
        };
        ui.invoke_action("participants".into());
        ui.invoke_focus_search();
        assert_eq!(ui.get_panel_view().section, "participants");
        wait_for_response("participants in the same sidebar", || {
            ui.get_choices()
                .row_data(0)
                .is_some_and(|c| c.label == "Bob")
        })
        .await;
        assert!(ui.get_docked());
        let _ = Frame::take(ui);
        tap("a".into());
        assert_eq!(
            ui.get_query(),
            "a",
            "loading a sidebar must preserve search focus"
        );
        tap(Key::Backspace.into());
        ui.invoke_choose(0);
        assert_eq!(ui.get_panel(), "Bob");
        assert!(ui.get_docked());
        ui.invoke_action("shared".into());
        assert_eq!(ui.get_panel_view().section, "shared");
        assert_eq!(ui.get_panel_view().shared_tab, SharedTab::Recent);
        ui.invoke_focus_search();
        let size = ui.window().size();
        ui.window().set_size(slint::LogicalSize::new(480., 640.));
        assert!(ui.get_modal() && !ui.get_docked());
        let _ = Frame::take(ui);
        tap("b".into());
        assert_eq!(
            ui.get_query(),
            "",
            "modal overlay must block the covered search"
        );
        ui.window().set_size(size);
        ui.invoke_action("close".into());
        ui.invoke_message(REPLY_TARGET.into());
        assert_eq!(ui.get_panel(), "Message");
        assert!(
            ui.get_choices()
                .iter()
                .any(|row| row.label == "Copy message link")
        );
        ui.invoke_action("close".into());
        ui.invoke_action("search".into());
        assert_eq!(ui.get_panel(), "Search messages");
        let _ = Frame::take(ui);
        for ch in "neighbour".chars() {
            tap(ch.to_string().into());
        }
        wait_for_response("local matches while typing", || {
            ui.get_choices().row_count() == 1
        })
        .await;
        tap("s".into());
        assert_eq!(ui.get_value(), "neighbours");
        wait_for_response("local matches after refining the term", || {
            ui.get_choices().row_count() == 1
        })
        .await;
        assert!(!self.fixture.requests().iter().any(|request| {
            request_path(&request.target) == "/ocs/v2.php/search/providers/talk-message/search"
        }));
        ui.invoke_submit();
        // Before the server gets a turn, the match at the very end is visible.
        assert_eq!(ui.get_choices().row_count(), 1);
        assert!(
            ui.get_choices()
                .row_data(0)
                .unwrap()
                .label
                .contains("neighbours")
        );
        let _ = Frame::take(ui);
        tap(Key::DownArrow.into());
        wait_for_response("older search result appended once", || {
            ui.get_choices().row_count() == 2
        })
        .await;
        assert_eq!(ui.get_current_choice(), 0);
        assert_eq!(
            ui.get_choices().row_data(1).unwrap().label,
            "Our neighbours"
        );
        ui.set_value("medium".into());
        assert_eq!(ui.get_choices().row_count(), 0);
        ui.invoke_choose(0);
        assert_eq!(ui.get_panel(), "Search messages");
        // The second result is outside the live timeline. A read-only
        // context still has clickable links but cannot start a reply.
        ui.set_value("neighbours".into());
        ui.invoke_choose(1);
        wait_for_response("older search result opens in context", || ui.get_context()).await;
        assert!(timeline_row_diff(ui, "84") > 0);
        assert_eq!(ui.get_focus_id(), "84");
        ui.invoke_activate("84".into(), "quote".into(), "".into());
        assert_eq!(
            ui.get_focus_id(),
            "83",
            "follow a quote inside a search result"
        );
        assert!(ui.get_context());
        ui.invoke_activate("84".into(), "reply".into(), "".into());
        assert!(ui.get_replying().is_empty());
        let activate_link = || {
            ui.invoke_activate(
                "84".into(),
                "link".into(),
                "https://example.test/older".into(),
            );
            assert_eq!(ui.get_panel(), "Open in browser?");
            assert_eq!(ui.get_info(), "https://example.test/older");
        };
        activate_link();
        ui.invoke_choose(1);
        assert!(ui.get_context() && ui.get_panel().is_empty());
        activate_link();
        ui.invoke_action("latest".into());
        assert!(!ui.get_context());
        ui.invoke_choose(0);
        assert_eq!(
            self.probe.calls.get(),
            1,
            "stale context link was discarded"
        );

        ui.invoke_action("search".into());
        let (started, release) = self.fixture.hold_next_search();
        ui.set_value("neighbours".into());
        ui.invoke_submit();
        let connection = started.await.expect("second server search started");
        ui.set_value("revising".into());
        wait_for_response(
            "a new local query supersedes the older server request",
            || ui.get_panel_view().search_term == "revising",
        )
        .await;
        release.send(()).expect("release earlier matches");
        // The reply handler owns the only other reference until it finishes
        // writing the response or sees the client disconnect.
        wait_for_response("earlier search reply sent", || {
            Arc::strong_count(&connection) == 1
        })
        .await;
        assert!(!connection.load(std::sync::atomic::Ordering::SeqCst));
        let _ = Frame::take(ui);
        event_loop_turn().await;
        assert_eq!(ui.get_value(), "revising");
        assert_eq!(ui.get_choices().row_count(), 0);
        assert!(ui.get_info().contains("No matches"));
        ui.set_value("medium".into());
        ui.invoke_submit();
        wait_for_response("failed search keeps local matches", || {
            ui.get_panel_view().info.contains("unavailable")
        })
        .await;
        assert!(ui.get_choices().row_count() > 0);
        ui.set_value("revising".into());
        assert_eq!(ui.get_value(), "revising");
        assert!(ui.get_info().is_empty() && ui.get_choices().row_count() == 0);
        ui.set_value("medium".into());
        let _ = Frame::take(ui);
        tap(Key::DownArrow.into());
        tap(Key::Return.into());
        assert_eq!(ui.get_focus_id(), "103");
        wait_for_response("selected search hit rendered", || {
            let _ = Frame::take(ui);
            timeline_row_diff(ui, "103") > 0
        })
        .await;
        ui.invoke_action("latest".into());

        ui.invoke_action("details".into());
        ui.set_draft("test".into());
        ui.invoke_select_draft(0, 4);
        let _ = Frame::take(ui);
        for silent in [true, false] {
            ui.invoke_show_menu(ComposerMenu::Delivery);
            let _ = Frame::take(ui);
            assert!(ui.get_modal() && ui.get_docked());
            tap(Key::DownArrow.into());
            tap(Key::Return.into());
            assert!(!ui.get_modal() && ui.get_docked());
            assert_eq!(ui.get_silent(), silent);
        }
        ui.invoke_action("close".into());
        ui.invoke_shortcut("strike".into());
        assert_eq!(ui.get_draft(), "~~test~~");
        ui.invoke_shortcut("strike".into());
        assert_eq!(ui.get_draft(), "test");
        assert_eq!((ui.get_anchor(), ui.get_cursor()), (0, 4));
        ui.set_draft("Read café".into());
        ui.invoke_select_draft(10, 5);
        ui.invoke_shortcut("link".into());
        assert_eq!(ui.get_draft(), "Read [café](https://)");
        assert_eq!((ui.get_anchor(), ui.get_cursor()), (13, 21));
        ui.set_draft("".into());

        // 3. The initial long poll is held: a reply must still complete.
        (&mut self.latches.initial_poll_started)
            .await
            .expect("initial A long poll reached the server");
        self.watch.mark("initial A long poll held");
        assert_eq!(self.fixture.send_requests(), 0);

        ui.invoke_activate(
            SharedString::from(REPLY_TARGET),
            SharedString::from("reply"),
            SharedString::from(""),
        );
        yield_until(16, "reply banner visible", || !ui.get_replying().is_empty()).await;
        ui.set_draft(REPLY_TEXT.into());
        let reply_end = REPLY_TEXT.len() as i32;
        ui.invoke_restore_draft_selection(reply_end, reply_end);
        yield_until(16, "reply draft visible", || {
            ui.get_draft().as_str() == REPLY_TEXT
        })
        .await;
        let ack_watch = watch_model(&message_model);
        let _ = ack_watch.take();
        let repeat_enter = || {
            ui.window().dispatch_event(WindowEvent::KeyPressRepeated {
                text: Key::Return.into(),
            })
        };
        ui.invoke_action("details".into());
        ui.invoke_focus_composer();
        repeat_enter();
        assert_eq!(
            ui.get_draft(),
            REPLY_TEXT,
            "held Enter must not send a draft"
        );
        // Reply from older history. A local send should reveal its own row.
        let _ = Frame::take(ui);
        wheel(ui, 1000.0);
        event_loop_turn().await;
        let _ = Frame::take(ui);
        assert!(!ui.get_at_end(), "reply starts above the latest post");
        tap(Key::Return.into());
        assert_eq!(ui.get_room_view().sending, REPLY_TEXT);
        assert!(ui.get_draft().is_empty());
        wait_fixture_events(
            &mut self.latches.events,
            &[FixtureEvent::Send],
            "reply POST reaches fixture while poll held",
        )
        .await;
        ack_watch
            .wait_until(|| {
                message_keys(ui).contains(&"106".to_owned()) && ui.get_draft().is_empty()
            })
            .await;
        assert!(ui.get_room_view().sending.is_empty());
        assert!(
            Frame::take(ui).pixels(BOB_COLOR) > 500,
            "acknowledging a reply must not blank existing author photos"
        );
        assert!(!ack_watch.take().contains(&ModelChange::Reset));
        for _ in 0..16 {
            let _ = Frame::take(ui);
            if ui.get_at_end() {
                break;
            }
            event_loop_turn().await;
        }
        assert!(ui.get_at_end(), "reply should be visible after sending");
        assert!(
            same_message_model(&ui.get_messages(), &message_model),
            "reply acknowledgement must retain the production message model handle"
        );

        assert!(
            ui.get_docked(),
            "the conversation stays usable alongside Details"
        );
        ui.invoke_action("close".into());
        ui.invoke_action("diagnostics".into());
        assert!(ui.get_info().contains(" ms (OK)"));
        assert!(!ui.get_info().contains(REPLY_TEXT));
        ui.invoke_action("close".into());
        assert_eq!(self.fixture.send_requests(), 1, "exactly one write POST");
        let posts: Vec<_> = self
            .fixture
            .requests()
            .into_iter()
            .filter(|request| {
                request.method == "POST" && request_path(&request.target) == CHAT_A_PATH
            })
            .collect();
        assert_eq!(posts.len(), 1, "send must not retry");
        let sent = posts[0].json();
        assert_eq!(
            sent.get("message").and_then(|value| value.as_str()),
            Some(REPLY_TEXT)
        );
        assert_eq!(
            sent.get("replyTo").and_then(|value| value.as_str()),
            Some(REPLY_TARGET)
        );
        assert!(posts[0].header("authorization").is_some());
        assert_eq!(posts[0].header("ocs-apirequest"), Some("true"));
        let own = message_post(ui, "106").expect("reply acknowledgement row");
        assert!(own.own, "acknowledged reply must be marked own");
        assert_eq!(own.body.as_str(), REPLY_TEXT);
        assert!(ui.get_replying().is_empty());
        self.watch
            .mark("reply acknowledgement while held long poll");

        // 4. Releasing the held poll echoes 106 and adds incoming 107 once.
        let poll_model = ui.get_messages();
        assert!(
            same_message_model(&poll_model, &message_model),
            "poll release must start from the retained production message model"
        );
        let poll_watch = watch_model(&poll_model);
        let _ = poll_watch.take();
        self.latches
            .initial_poll_release
            .take()
            .expect("initial poll release latch still present")
            .send(())
            .expect("release initial long poll");
        poll_watch
            .wait_until(|| message_keys(ui).contains(&"107".to_owned()))
            .await;
        assert!(
            same_message_model(&ui.get_messages(), &poll_model),
            "poll echo/incoming must retain the watched message model handle"
        );
        assert!(
            same_message_model(&ui.get_messages(), &message_model),
            "poll update must not replace the login message model"
        );
        let keys = message_keys(ui);
        assert_eq!(keys, ["101", "102", "103", "104", "105", "106", "107"]);
        assert_eq!(
            keys.iter().filter(|key| key.as_str() == "106").count(),
            1,
            "poll echo of 106 must deduplicate"
        );
        assert_eq!(
            keys.iter().filter(|key| key.as_str() == "107").count(),
            1,
            "incoming 107 must appear once"
        );
        assert_eq!(message_body(ui, "106").as_deref(), Some(REPLY_TEXT));
        assert_eq!(message_body(ui, "107").as_deref(), Some(INCOMING_BODY));
        assert!(
            Frame::take(ui).pixels(BOB_COLOR) > 500,
            "the first frame after the echo keeps the author's avatar"
        );
        let poll_changes = poll_watch.take();
        assert!(
            !poll_changes.contains(&ModelChange::Reset),
            "poll batch must not reset the message model"
        );
        assert!(
            poll_changes
                .iter()
                .all(|change| matches!(change, ModelChange::RowAdded { .. })),
            "poll echo must not change or remove the acknowledged 106 row: {poll_changes:?}"
        );
        assert_eq!(self.fixture.send_requests(), 1, "poll echo must not resend");
        self.watch
            .mark("one POST ack and poll echo incoming deduplicated");

        // The fixture returns 404 for our avatar. Wait for the fallback, then
        // drop our handle so switching away can release the live slot.
        let own_avatar = || {
            let room = ui.get_room_scope();
            ui.invoke_message_photo(room.target, room.avatar_version, "106".into(), "".into())
        };
        let missing = own_avatar();
        wait_for_response("missing author avatar settles on initials", || {
            missing
                .row_data(0)
                .is_some_and(|image| image.size().width == 0)
        })
        .await;
        drop(missing);

        // 5. Author UTF-8 draft + byte selection, establish a saved A anchor,
        //    and capture the saved A baseline before switching to B.
        ui.set_draft(DRAFT_UTF8.into());
        let draft_start = DRAFT_UTF8.find("你好").expect("authored UTF-8 selection") as i32;
        let draft_end = draft_start + "你好".len() as i32;
        ui.invoke_restore_draft_selection(draft_start, draft_end);
        assert_eq!(ui.get_draft().as_str(), DRAFT_UTF8);
        assert_eq!(ui.get_anchor(), draft_start);
        assert_eq!(ui.get_cursor(), draft_end);

        // Use a real generated pointer-wheel scroll to reach the top of A.
        // This cancels any pending automated bottom restore via the generated
        // user-scroll sequence, so the saved anchor stays stable across the
        // later selection-poll wait.
        let before_saved_scroll = ui.get_viewport_scroll_sequence();
        let mut saved_anchor_ready = false;
        for _ in 0..8 {
            let _ = Frame::take(ui);
            saved_anchor_ready = !ui.get_at_end()
                && ui.get_viewport_anchor_id().as_str() == "101"
                && ui.get_viewport_anchor_offset().abs() <= 1.0;
            if saved_anchor_ready {
                break;
            }
            wheel(ui, 500.0);
            event_loop_turn().await;
        }
        // Park the synthetic pointer outside the timeline so hover backgrounds
        // cannot contaminate the stable saved/warm pixel comparison.
        ui.window().dispatch_event(WindowEvent::PointerMoved {
            position: LogicalPosition::new(10.0, 10.0),
        });
        let _ = Frame::take(ui);
        assert!(
            saved_anchor_ready,
            "saved A top anchor rendered: at_end={} anchor={:?} offset={} rows={} scroll_seq={}",
            ui.get_at_end(),
            ui.get_viewport_anchor_id(),
            ui.get_viewport_anchor_offset(),
            ui.get_messages().row_count(),
            ui.get_viewport_scroll_sequence()
        );
        assert!(
            ui.get_viewport_scroll_sequence() > before_saved_scroll,
            "real wheel scroll must supersede pending automated viewport restore"
        );
        let saved_anchor_id = ui.get_viewport_anchor_id().to_string();
        let saved_anchor_offset = ui.get_viewport_anchor_offset();
        assert!(
            ui.get_focus_id().is_empty(),
            "saved A baseline must start with no transient row highlight"
        );
        let saved_a_band = TimelineBand::capture(ui);
        let saved_a_ink = saved_a_band.ink_pixels();
        assert!(
            saved_a_ink > 500,
            "saved A timeline ink discriminator must be non-blank"
        );
        let saved_a_row_diff = timeline_row_diff(ui, &saved_anchor_id);
        assert!(
            saved_a_row_diff > 100,
            "saved A anchor row must be rendered in the first frame"
        );
        self.watch
            .mark("saved A variable-height anchor and baseline");

        // Wait for a second A poll to be held, then switch to B and verify that
        // exact selection poll disconnects while the host is still alive.
        let switch_poll =
            wait_for_poll_index(&mut self.latches.poll_events, ROOM_FAVOURITE, 2).await;
        let switch_record = self
            .fixture
            .held_poll(ROOM_FAVOURITE, switch_poll.index)
            .expect("old selection A poll record retained");

        // 6. Switch to B with coincident ids and capture its distinct baseline.
        let b_watch = watch_model(&message_model);
        let _ = b_watch.take();
        let preferences = ui.global::<Preferences>();
        assert!(preferences.get_inline_images());
        preferences.invoke_set_inline_images(false);
        assert!(!preferences.get_inline_images());
        let requests = self.fixture.requests();
        let startup: Vec<_> = requests
            .iter()
            .filter(|r| request_path(&r.target) == "/ocs/v2.php/apps/spreed/api/v1/chat/room-b")
            .collect();
        assert_eq!(startup.len(), 1);
        assert_eq!(query_value(&startup[0].target, "limit"), Some("15"));
        assert_eq!(query_value(&startup[0].target, "noStatusUpdate"), Some("1"));
        assert_eq!(query_value(&startup[0].target, "lookIntoFuture"), Some("0"));
        ui.invoke_action("details".into());
        ui.invoke_action("shared".into());
        assert!(ui.get_docked());
        ui.invoke_focus_search();
        ui.set_query("Beta".into());
        yield_until(16, "Beta search result", || ui.get_rooms().row_count() == 1).await;
        tap(Key::Return.into());
        assert_eq!(ui.get_active(), ROOM_B);
        assert!(ui.get_docked());
        assert_eq!(ui.get_panel_view().section, "shared");
        assert_eq!(
            ui.get_choices().row_count(),
            0,
            "no old room handlers while loading"
        );
        assert_eq!(
            message_body(ui, "101").as_deref(),
            Some(super::fixture::BETA_101),
            "first selection must have preloaded text before the event loop runs"
        );
        assert!(!ui.get_writable(), "a preload never authorizes sending");
        wait_fixture_events(
            &mut self.latches.events,
            &[FixtureEvent::HistoryB],
            "B history request",
        )
        .await;
        wait_for_response("preloaded B revalidated", || ui.get_writable()).await;
        let _ = Frame::take(ui);
        tap("z".into());
        assert_eq!(ui.get_draft(), "z", "the chosen chat must receive typing");
        assert_eq!(ui.get_query(), "");
        tap(Key::Backspace.into());
        assert!(ui.get_docked());
        assert_eq!(ui.get_panel_view().section, "shared");
        assert_eq!(ui.get_panel_view().shared_tab, SharedTab::Recent);
        wait_for_response("reloaded shares for Beta", || {
            ui.get_choices().iter().any(|c| c.label == "100.pdf")
        })
        .await;
        assert!(!ui.get_choices().iter().any(|c| c.label == "Wrong room"));
        ui.invoke_action("close".into());
        b_watch
            .wait_until(|| {
                ui.get_active().as_str() == ROOM_B
                    && message_keys(ui) == ["101".to_owned(), "102".to_owned(), "103".to_owned()]
                    && message_body(ui, "101").as_deref() == Some(super::fixture::BETA_101)
            })
            .await;
        assert!(
            same_message_model(&ui.get_messages(), &message_model),
            "B selection/history must retain the single production message model"
        );
        assert!(
            self.fixture
                .wait_for_disconnect(&switch_record, Duration::from_secs(5)),
            "old A selection poll {} must disconnect on room switch",
            switch_poll.index
        );
        assert!(
            switch_record.is_disconnected(),
            "old A selection poll must be cancelled on room switch"
        );
        let mut b_at_end = false;
        for _ in 0..64 {
            let _ = Frame::take(ui);
            b_at_end = ui.get_at_end();
            if b_at_end {
                break;
            }
            event_loop_turn().await;
        }
        assert!(
            b_at_end,
            "B history must render at the pinned bottom: at_end={} anchor={:?} rows={}",
            ui.get_at_end(),
            ui.get_viewport_anchor_id(),
            ui.get_messages().row_count()
        );
        assert_eq!(ui.get_heading().as_str(), "Beta");
        assert_eq!(ui.get_subtitle().as_str(), "Synthetic room");
        assert_eq!(
            message_body(ui, "102").as_deref(),
            Some(super::fixture::BETA_102)
        );
        assert!(
            message_body(ui, "102")
                .as_deref()
                .is_some_and(|body| body.starts_with(BETA_102_PREFIX)),
            "coincident 102 must carry B text, not A text"
        );
        assert!(
            !messages_contain(ui, "Alpha "),
            "A rows or bodies must not remain in B"
        );
        assert!(ui.get_focus_id().is_empty());
        yield_until(
            32,
            "three visible groups show their author's avatar",
            || Frame::take(ui).pixels(CAROL_COLOR) > 1500,
        )
        .await;
        assert_eq!(
            self.fixture
                .requests()
                .iter()
                .filter(|r| request_path(&r.target) == "/index.php/avatar/carol/96")
                .count(),
            1,
            "one avatar request per live author"
        );
        assert_eq!(Frame::take(ui).pixels(FILE_COLOR), 0);
        let calls = self.probe.calls.get();
        let previews = || {
            self.fixture
                .requests()
                .iter()
                .filter(|r| request_path(&r.target) == "/index.php/core/preview")
                .count()
        };
        assert_eq!(previews(), 0);
        preferences.invoke_set_inline_images(true);
        yield_until(32, "inline preview starts without a click", || {
            let _ = Frame::take(ui);
            previews() == 1
        })
        .await;
        let room = ui.get_room_scope();
        let image =
            ui.invoke_message_photo(room.target, room.avatar_version, "103".into(), "73".into());
        wait_for_response("503 leaves the card available to retry", || {
            image.row_data(0).is_some_and(|i| i.size().width == 0)
        })
        .await;
        drop(image);
        let _ = Frame::take(ui);
        assert_eq!(previews(), 1);
        ui.invoke_activate("103".into(), "preview".into(), "73".into());
        assert!(
            ui.get_preview_file().is_empty(),
            "retry must not enlarge the failed card"
        );
        yield_until(32, "one click recovers the inline preview", || {
            Frame::take(ui).pixels(FILE_COLOR) > 10000
        })
        .await;
        assert_eq!(previews(), 2);
        ui.invoke_activate("103".into(), "file".into(), "73".into());
        assert_eq!(self.probe.calls.get(), calls, "image stays in Talk");
        assert_eq!(ui.get_preview_file(), "73");
        assert!(ui.get_modal());
        yield_until(64, "large preview replaces the thumbnail", || {
            let _ = Frame::take(ui);
            ui.get_preview_photo()
                .row_data(0)
                .is_some_and(|image| image.size().width == 1200)
        })
        .await;
        assert!(Frame::take(ui).pixels(FILE_COLOR) > 100_000);
        tap(Key::Escape.into());
        assert!(ui.get_preview_file().is_empty());
        ui.invoke_action("details".into());
        let choose = |label: &str| {
            ui.invoke_choose(
                ui.get_choices()
                    .iter()
                    .position(|c| c.label == label)
                    .expect("available action") as i32,
            )
        };
        let keys = message_keys(ui);
        let original = ui.get_draft();
        ui.set_draft("For tomorrow".into());
        let schedule = |when: &str| {
            let _ = Frame::take(ui);
            ui.invoke_show_menu(ComposerMenu::Delivery);
            assert!(ui.get_modal() && ui.get_room_view().can_schedule);
            let _ = Frame::take(ui);
            tap(Key::Tab.into());
            tap(Key::UpArrow.into());
            tap(Key::Return.into());
            assert!(ui.get_panel_view().schedule_date.year > 0);
            ui.set_value(when.into());
            ui.invoke_submit();
        };
        schedule("1999-01-01 09:00");
        assert_eq!(ui.get_draft(), "For tomorrow");
        assert!(ui.get_notice().contains("future"));
        schedule("2099-01-15 12:34");
        wait_for_response("server accepted schedule", || {
            ui.get_notice() == "Message scheduled."
        })
        .await;
        assert!(ui.get_draft().is_empty());
        assert_eq!(keys, message_keys(ui));
        let writes: Vec<_> = self
            .fixture
            .requests()
            .into_iter()
            .filter(|r| r.method == "POST" && request_path(&r.target).contains("/chat/room-b"))
            .collect();
        assert_eq!(writes.len(), 1);
        assert!(request_path(&writes[0].target).ends_with("/room-b/schedule"));
        let body: serde_json::Value = serde_json::from_slice(&writes[0].body).unwrap();
        assert_eq!(body["message"], "For tomorrow");
        ui.invoke_dismiss_notice();
        ui.set_draft(original);
        assert!(ui.get_room_view().threads);
        let draft = ui.get_draft();
        ui.invoke_action("threads".into());
        wait_for_response("subscribed threads", || {
            ui.get_panel() == "Subscribed threads"
        })
        .await;
        assert!(!ui.get_choices().iter().any(|c| c.label == "Hidden thread"));
        choose("Discussion A");
        wait_for_response("read-only thread", || ui.get_panel_view().thread).await;
        assert!(ui.get_panel_read_only() && ui.get_value().contains("Thread reply"));
        assert!(!ui.get_value().contains("Wrong"));
        assert_eq!(ui.get_active(), ROOM_B);
        assert_eq!(ui.get_draft(), draft);
        choose("Back to threads");
        wait_for_response("subscriptions again", || {
            ui.get_panel() == "Subscribed threads"
        })
        .await;
        choose("Recent threads");
        wait_for_response("recent threads", || ui.get_panel() == "Recent threads").await;
        assert!(ui.get_choices().iter().any(|c| c.label == "Discussion B"));
        assert!(!ui.get_choices().iter().any(|c| c.label == "Discussion A"));
        ui.invoke_action("close".into());
        ui.invoke_action("shared".into());
        wait_for_response("recent shares include files outside the timeline", || {
            ui.get_choices().iter().any(|c| c.label == "100.pdf")
        })
        .await;
        assert_eq!(ui.get_choices().row_count(), 3);
        assert!(
            ui.get_choices()
                .iter()
                .any(|c| c.label == "photo.png" && c.preview)
        );
        assert!(ui.get_choices().iter().any(|c| c.label == "sample.ogg"));
        ui.invoke_browse_shared(SharedTab::More);
        choose("Audio files");
        wait_for_response("separate audio history", || {
            ui.get_choices()
                .row_data(0)
                .is_some_and(|c| c.label == "sample.ogg")
        })
        .await;
        ui.invoke_browse_shared(SharedTab::Files);
        wait_for_response("one large share stays paged", || {
            ui.get_choices().iter().any(|c| c.label == "Next items")
        })
        .await;
        assert_eq!(ui.get_choices().row_count(), 26);
        choose("Next items");
        choose("last.png");
        assert_eq!(ui.get_preview_file(), "125");
        tap(Key::Escape.into());
        choose("Previous items");
        assert!(ui.get_choices().iter().any(|c| c.label == "100.pdf"));
        choose("Next items");
        choose("Older items");
        wait_for_response("older document with author and date", || {
            ui.get_choices()
                .iter()
                .any(|c| c.label == "minutes.pdf" && c.hint.starts_with("Carol · "))
        })
        .await;
        assert!(!message_keys(ui).contains(&"52".to_owned()));
        choose("Newer items");
        wait_for_response("original album", || {
            ui.get_choices().iter().any(|c| c.label == "100.pdf")
        })
        .await;
        // A pending overview must not overwrite the selected tab.
        ui.invoke_action("shared".into());
        ui.invoke_browse_shared(SharedTab::Media);
        let shared = super::fixture::SHARED_COLOR;
        yield_until(64, "thumbnail outside the loaded history", || {
            Frame::take(ui).pixels(shared) > 1000
        })
        .await;
        assert!(!message_keys(ui).contains(&"99".to_owned()));
        assert_eq!(
            ui.get_choices().row_count(),
            3,
            "two attachments from one message plus an older page"
        );
        choose("second.png");
        assert_eq!(ui.get_preview_file(), "77");
        yield_until(64, "second attachment opens its own preview", || {
            Frame::take(ui).pixels(shared) > 100_000
        })
        .await;
        tap(Key::Escape.into());
        choose("Older items");
        wait_for_response("server cursor fetches older shares", || {
            ui.get_choices().iter().any(|c| c.label == "earlier.png")
        })
        .await;
        assert!(!ui.get_choices().iter().any(|c| c.label == "Older items"));
        assert_eq!(
            ui.get_choices().row_count(),
            2,
            "the newer page withdrew 98"
        );
        let _ = Frame::take(ui);
        choose("earlier.png");
        wait_for_response("large request fails with a pending thumbnail", || {
            ui.get_preview_photo().row_count() == 1 && ui.get_preview_fallback().row_count() == 1
        })
        .await;
        assert_eq!(
            Frame::take(ui).pixels(shared),
            64,
            "keep small originals at native size"
        );
        tap(Key::Return.into());
        yield_until(64, "retry recovers the full image in place", || {
            Frame::take(ui).pixels(shared) > 100_000
        })
        .await;
        tap(Key::Escape.into());
        choose("Newer items");
        yield_until(64, "newer page restores thumbnail", || {
            Frame::take(ui).pixels(shared) > 1000
        })
        .await;
        choose("older.png");
        assert_eq!(ui.get_preview_file(), "74");
        assert!(ui.get_modal());
        yield_until(64, "shared image loads at viewer size", || {
            Frame::take(ui).pixels(shared) > 100_000
        })
        .await;
        tap(Key::Escape.into());
        assert!(ui.get_preview_file().is_empty() && ui.get_docked());
        assert_eq!(ui.get_panel_view().shared_tab, SharedTab::Media);
        assert_eq!(self.probe.calls.get(), calls, "shared image stays in Talk");

        // A newly loaded history row overrides an older shared-media result.
        ui.set_draft("Draft while paging".into());
        ui.invoke_action("older".into());
        assert!(ui.get_room_view().loading_older);
        wait_for_response("history conflicts with shared image", || {
            message_keys(ui).iter().any(|id| id == "99")
        })
        .await;
        assert!(!ui.get_choices().iter().any(|c| c.label == "older.png"));
        assert!(!ui.get_choices().iter().any(|c| c.label == "second.png"));
        assert_eq!(Frame::take(ui).pixels(shared), 0);
        assert!(ui.get_room_view().has_older);
        ui.invoke_action("older".into());
        wait_for_response("first message reached", || !ui.get_room_view().has_older).await;
        assert!(!ui.get_room_view().loading_older);
        assert_eq!(ui.get_draft(), "Draft while paging");
        ui.set_draft(draft);
        ui.invoke_action("details".into());
        choose("Invite participant");
        assert!(ui.get_people_search());
        ui.set_value("Bell".into());
        wait_for_people(ui, &mut self.latches).await;
        ui.invoke_choose(1);
        assert_eq!(ui.get_panel(), "Invite participant?");
        assert!(ui.get_info().contains("@u.63") && ui.get_info().contains("Beta"));
        choose("Invite");
        wait_fixture_events(
            &mut self.latches.events,
            &[FixtureEvent::Invite, FixtureEvent::Rooms],
            "invitation and refresh",
        )
        .await;
        let requests = self.fixture.requests();
        let invites: Vec<_> = requests
            .iter()
            .filter(|r| r.method == "POST" && request_path(&r.target).ends_with("/participants"))
            .collect();
        assert_eq!(invites.len(), 1);
        let body: serde_json::Value = serde_json::from_slice(&invites[0].body).unwrap();
        assert_eq!(body["newParticipant"], "u.63");
        assert_eq!(body["source"], "users");
        let b_band = TimelineBand::capture(ui);
        let b_ink = b_band.ink_pixels();
        assert!(
            b_ink > 500,
            "B timeline ink discriminator must be non-blank"
        );
        let b_row_diff = timeline_row_diff(ui, "102");
        assert!(b_row_diff > 100, "B coincident-id row must actually render");
        let a_vs_b = saved_a_band.diff_pixels(&b_band);
        assert!(
            a_vs_b > 2_000,
            "timeline baseline must distinguish saved A from B (diff {a_vs_b})"
        );
        self.watch
            .mark("B baseline distinct from saved A and old selection poll cancelled");

        // 7. Warm A return: capture the actual first rendered frame immediately,
        //    with no extra snapshots/timers, while returning history is blocked.
        let before_warm_model = ui.get_messages();
        assert!(
            same_message_model(&before_warm_model, &message_model),
            "B return must still own the retained message model"
        );
        let warm_start = std::time::Instant::now();
        ui.invoke_select_room(ROOM_FAVOURITE.into());
        // First actual rasterized warm A frame: take the first snapshot before
        // any event-loop turn, frame timer, or settle tick.
        let warm_first_frame = Frame::take(ui);
        eprintln!(
            "warm selection through first snapshot: {:?}",
            warm_start.elapsed()
        );
        assert_eq!(ui.get_active().as_str(), ROOM_FAVOURITE);
        assert!(
            same_message_model(&ui.get_messages(), &before_warm_model),
            "warm A selection must retain the production message model handle"
        );
        assert_eq!(
            message_keys(ui),
            ["101", "102", "103", "104", "105", "106", "107"],
            "warm selection must publish the full A tail in one update"
        );
        assert!(
            !messages_contain(ui, "Beta "),
            "warm A return must never show stale B rows"
        );
        assert_eq!(
            ui.get_draft().as_str(),
            DRAFT_UTF8,
            "authored UTF-8 draft restored"
        );
        assert_eq!(
            ui.get_anchor(),
            draft_start,
            "UTF-8 byte selection anchor preserved"
        );
        assert_eq!(
            ui.get_cursor(),
            draft_end,
            "UTF-8 byte selection cursor preserved"
        );
        assert!(
            ui.get_replying().is_empty(),
            "warm draft preview must not show a stale server quote"
        );
        assert!(
            ui.get_warm_draft_preview(),
            "warm return should show the authored draft as a disabled preview"
        );
        let warm_first_band = TimelineBand::from_frame(&warm_first_frame);
        // Real first-frame row evidence for the saved anchor row. Coincident
        // ids look the same here, so this is combined with the band comparison
        // against saved A vs B below.
        let warm_row_diff = timeline_row_diff(ui, &saved_anchor_id);

        // The returning history response is now definitely held at the server;
        // nothing below can receive the refresh until we release it.
        (&mut self.latches.return_history_started)
            .await
            .expect("returning A history request held");
        let history_requests: Vec<_> = self
            .fixture
            .requests()
            .into_iter()
            .filter(|request| {
                request.method == "GET"
                    && request_path(&request.target) == CHAT_A_PATH
                    && query_value(&request.target, "lookIntoFuture") == Some("0")
            })
            .collect();
        let (threads, history_requests): (Vec<_>, Vec<_>) = history_requests
            .into_iter()
            .partition(|req| query_value(&req.target, "threadId").is_some());
        assert_eq!(threads.len(), 1);
        assert_eq!(query_value(&threads[0].target, "threadId"), Some("80"));
        assert_eq!(
            history_requests.len(),
            2,
            "returning history must be the held second A history request"
        );
        assert_eq!(
            self.fixture.send_requests(),
            1,
            "warm return must not write"
        );

        assert!(
            same_message_model(&ui.get_messages(), &before_warm_model),
            "held returning A history must retain the production message model handle"
        );
        let warm_ink = warm_first_band.ink_pixels();
        assert!(
            warm_ink > 500,
            "warm A first frame ink discriminator must be non-blank (ink {warm_ink})"
        );
        let held = Frame::take(ui);
        for frame in [&warm_first_frame, &held] {
            assert_eq!(frame.pixels(FILE_COLOR), 0);
            assert_eq!(frame.pixels(CAROL_COLOR), 0, "no avatar from room B");
            assert!(
                frame.pixels(BOB_COLOR) > 500,
                "reuse the settled avatar in A"
            );
        }
        let warm_vs_b = warm_first_band.diff_pixels(&b_band);
        assert!(
            warm_vs_b > 2_000,
            "warm A first frame must not display stale B (diff to B {warm_vs_b})"
        );
        let warm_vs_a = warm_first_band.diff_pixels(&saved_a_band);
        assert_eq!(
            warm_vs_a, 0,
            "warm A first frame must exactly equal the saved A timeline pixels \
             (ink {warm_ink}, A-vs-B {a_vs_b}, warm-vs-B {warm_vs_b})"
        );
        assert!(
            warm_row_diff > 100,
            "warm A first frame must actually render the saved anchor row \
             (focus-id timeline diff {warm_row_diff})"
        );
        let warm_metrics = format!(
            "saved_ink={saved_a_ink} b_ink={b_ink} saved_vs_b={a_vs_b} \
             warm_ink={warm_ink} warm_vs_b={warm_vs_b} warm_vs_a={warm_vs_a} \
             warm_row_diff={warm_row_diff}"
        );
        self.watch
            .mark("warm A first rendered frame under held response");

        // Settle any pending viewport geometry while the history stays held,
        // then probe every blocked generated callback from that stable state.
        yield_until(64, "warm A anchor settles while history held", || {
            ui.get_viewport_anchor_id().as_str() == saved_anchor_id.as_str()
                && (ui.get_viewport_anchor_offset() - saved_anchor_offset).abs() <= 1.0
        })
        .await;

        let before_requests = self.fixture.request_count();
        let before_posts = self.fixture.send_requests();
        let before_probe = self.probe.calls.get();
        let before_scroll = ui.get_viewport_scroll_sequence();
        let before_anchor = ui.get_viewport_anchor_id();
        let before_offset = ui.get_viewport_anchor_offset();
        let before_draft = ui.get_draft();
        let before_draft_anchor = ui.get_anchor();
        let before_draft_cursor = ui.get_cursor();
        let before_replying = ui.get_replying();
        let before_panel = ui.get_panel();
        let before_silent = ui.get_silent();
        let before_keys = message_keys(ui);
        let before_active = ui.get_active();
        let before_heading = ui.get_heading();

        ui.invoke_send(ui.get_room_scope().target);
        ui.invoke_activate(
            saved_anchor_id.as_str().into(),
            SharedString::from("reply"),
            SharedString::from(""),
        );
        ui.invoke_activate(
            saved_anchor_id.as_str().into(),
            SharedString::from("link"),
            SharedString::from("https://example.invalid/warm"),
        );
        ui.invoke_message(saved_anchor_id.as_str().into());
        ui.invoke_tail_changed();
        ui.invoke_visible_poll(saved_anchor_id.as_str().into(), SharedString::from(""));
        ui.invoke_user_activity();
        ui.invoke_focus_composer();
        ui.invoke_select_draft(0, 1);
        interact_turns(4).await;

        assert_eq!(
            ui.get_draft(),
            before_draft,
            "blocked warm callbacks must preserve authored UTF-8 draft"
        );
        assert_eq!(
            ui.get_draft().as_str(),
            DRAFT_UTF8,
            "authored text must remain the original UTF-8 value"
        );
        assert_eq!(
            ui.get_anchor(),
            before_draft_anchor,
            "blocked warm callbacks must preserve draft selection anchor"
        );
        assert_eq!(
            ui.get_cursor(),
            before_draft_cursor,
            "blocked warm callbacks must preserve draft selection cursor"
        );
        assert_eq!(
            ui.get_silent(),
            before_silent,
            "blocked warm callbacks must preserve silent state"
        );
        assert_eq!(
            ui.get_active(),
            before_active,
            "blocked warm callbacks must not change the active room"
        );
        assert_eq!(
            ui.get_heading(),
            before_heading,
            "blocked warm callbacks must not change the header"
        );
        assert_eq!(
            message_keys(ui),
            before_keys,
            "blocked warm callbacks must not change timeline rows"
        );
        assert_eq!(
            ui.get_replying(),
            before_replying,
            "reply callback must not arm a reply while warm history is held"
        );
        assert!(
            ui.get_replying().is_empty(),
            "warm preview must keep the reply banner empty"
        );
        assert_eq!(
            self.fixture.request_count(),
            before_requests,
            "blocked warm callbacks must not issue requests"
        );
        assert_eq!(
            self.fixture.send_requests(),
            before_posts,
            "blocked warm callbacks must not issue a POST write"
        );
        assert_eq!(
            self.probe.calls.get(),
            before_probe,
            "link callback must not open a URL while warm history is held"
        );
        assert_eq!(
            ui.get_viewport_scroll_sequence(),
            before_scroll,
            "blocked warm callbacks must not scroll the timeline"
        );
        assert_eq!(
            ui.get_viewport_anchor_id(),
            before_anchor,
            "blocked warm callbacks must not change the viewport anchor"
        );
        assert_eq!(
            ui.get_viewport_anchor_offset(),
            before_offset,
            "blocked warm callbacks must not move the viewport offset"
        );
        assert_no_writes_or_reads(&self.fixture.requests());
        assert_requests_never_implicitly_read(&self.fixture.requests());
        assert_eq!(
            ui.get_panel(),
            before_panel,
            "blocked warm callbacks must not open a stale panel/action ({warm_metrics})"
        );
        assert!(
            ui.get_panel().is_empty(),
            "warm preview must keep panels closed"
        );
        self.watch
            .mark("blocked warm callbacks keep draft and state without actions");

        // 8. Release identical authoritative history. Retain the exact same
        //    message model handle, attach the tracker to it, and prove the
        //    refresh produces no empty/reset/intermediate delta or scroll jump.
        let retained_model = ui.get_messages();
        assert!(
            same_message_model(&retained_model, &message_model),
            "warm A return must keep the same production message model before refresh"
        );
        let identical_watch = watch_model(&retained_model);
        let _ = identical_watch.take();
        let pre_release_band = TimelineBand::capture(ui);
        let pre_release_scroll = ui.get_viewport_scroll_sequence();
        let pre_release_anchor = ui.get_viewport_anchor_id();
        let pre_release_offset = ui.get_viewport_anchor_offset();
        while self.latches.poll_events.try_recv().is_ok() {}
        self.latches
            .return_history_release
            .take()
            .expect("return history release latch still present")
            .send(())
            .expect("release returning A history");
        let final_poll =
            wait_for_poll_index(&mut self.latches.poll_events, ROOM_FAVOURITE, 3).await;
        assert!(
            final_poll.index >= 3,
            "a later A long poll must start after identical history"
        );
        let final_hold = self
            .fixture
            .held_poll(ROOM_FAVOURITE, final_poll.index)
            .expect("final held A poll record retained");
        assert!(
            !final_hold.is_disconnected(),
            "final exact A hold must be held after identical history"
        );
        self.watch.set_final_poll_index(final_poll.index);
        self.watch.final_poll_held.set(true);
        self.watch.set_final_hold(Arc::clone(&final_hold));
        assert!(
            same_message_model(&ui.get_messages(), &retained_model),
            "identical history refresh must keep the retained message model handle"
        );
        assert!(
            same_message_model(&ui.get_messages(), &message_model),
            "identical history refresh must keep the login message model handle"
        );
        let identical_changes = identical_watch.take();
        assert!(
            identical_changes.is_empty(),
            "identical history refresh must emit no reset/change/add/remove delta: \
             {identical_changes:?}"
        );
        assert_eq!(
            retained_model.row_count(),
            7,
            "identical refresh must not pass through an empty intermediate model"
        );
        assert_eq!(
            message_keys(ui),
            ["101", "102", "103", "104", "105", "106", "107"]
        );
        assert_eq!(
            ui.get_viewport_scroll_sequence(),
            pre_release_scroll,
            "identical refresh must not scroll the reader"
        );
        assert_eq!(
            ui.get_viewport_anchor_id(),
            pre_release_anchor,
            "identical refresh must not move the viewport anchor"
        );
        assert_eq!(
            ui.get_viewport_anchor_offset(),
            pre_release_offset,
            "identical refresh must not move the viewport offset"
        );
        let room = ui.get_room_scope();
        let bob =
            ui.invoke_message_photo(room.target, room.avatar_version, "101".into(), "".into());
        assert!(
            bob.row_data(0).is_some_and(|image| image.size().width > 0),
            "an author seen before switching rooms should be available synchronously"
        );
        assert_eq!(
            self.fixture
                .requests()
                .iter()
                .filter(|r| request_path(&r.target) == "/index.php/avatar/bob/96")
                .count(),
            1
        );
        assert_eq!(own_avatar().row_count(), 1);
        assert_eq!(
            self.fixture
                .requests()
                .iter()
                .filter(|r| request_path(&r.target) == "/index.php/avatar/alice/96")
                .count(),
            1,
            "a known missing avatar should not be fetched on every room change"
        );
        let post_release_band = TimelineBand::capture(ui);
        assert_eq!(
            pre_release_band.diff_pixels(&post_release_band),
            0,
            "identical refresh must not change stable timeline pixels"
        );
        assert_eq!(
            ui.get_draft().as_str(),
            DRAFT_UTF8,
            "identical refresh must keep the authored UTF-8 draft"
        );
        assert_eq!(ui.get_anchor(), draft_start);
        assert_eq!(ui.get_cursor(), draft_end);
        self.watch
            .mark("identical history keeps same model with no changes or jump");

        // Open an existing direct conversation by name. No typed label or
        // unconfirmed result may be used as the invitation ID.
        ui.invoke_action("new".into());
        assert!(ui.get_people_search());
        ui.set_value("Discard".into());
        ui.invoke_people_query();
        assert_eq!(ui.get_choices().row_count(), 0);
        ui.invoke_action("close".into());
        // The final request trace must exclude the closed picker's term.
        ui.invoke_action("new".into());
        choose("New group conversation");
        assert_eq!(ui.get_prompt(), "Conversation name");
        assert!(!ui.get_people_search());
        ui.invoke_action("close".into());
        ui.invoke_action("new".into());
        let _ = Frame::take(ui);
        // Holding Return across the transition into the exact-ID form
        // must never confirm the next step.
        tap(Key::UpArrow.into());
        ui.window().dispatch_event(WindowEvent::KeyPressed {
            text: Key::Return.into(),
        });
        let _ = Frame::take(ui);
        assert_eq!(ui.get_panel(), "Direct message");
        repeat_enter();
        ui.window().dispatch_event(WindowEvent::KeyReleased {
            text: Key::Return.into(),
        });
        assert_eq!(
            ui.get_panel(),
            "Direct message",
            "held Enter submitted the follow-up form"
        );
        tap(Key::Escape.into());
        assert!(ui.get_panel().is_empty());
        ui.invoke_action("new".into());
        let _ = Frame::take(ui);
        for c in ["A", "n", "a"] {
            tap(c.into());
        }
        assert_eq!(ui.get_value(), "Ana");
        wait_for_people(ui, &mut self.latches).await;
        // An edit can beat Slint's deferred changed-value callback.
        ui.set_value("Someone else".into());
        ui.invoke_choose(0);
        assert!(ui.get_people_search());
        ui.set_value("Ana".into());
        tap(Key::Return.into());
        assert!(
            ui.get_people_search(),
            "Enter without a selection stays in search"
        );
        tap(Key::DownArrow.into());
        tap(Key::DownArrow.into());
        assert_eq!(ui.get_current_choice(), 1);
        tap(Key::Return.into());
        wait_fixture_events(
            &mut self.latches.events,
            &[FixtureEvent::Direct, FixtureEvent::Rooms],
            "direct chat and refresh",
        )
        .await;
        let requests = self.fixture.requests();
        let searches: Vec<_> = requests
            .iter()
            .filter(|r| request_path(&r.target).ends_with("/autocomplete/get"))
            .map(|r| query_value(&r.target, "search"))
            .collect();
        assert_eq!(searches, [Some("Bell"), Some("Ana")]);
        let direct: Vec<_> = requests
            .iter()
            .filter(|r| r.method == "POST" && request_path(&r.target).ends_with("/v4/room"))
            .collect();
        assert_eq!(direct.len(), 1);
        let body: serde_json::Value = serde_json::from_slice(&direct[0].body).unwrap();
        assert_eq!(body["invite"], "u.63");
        assert_eq!(body["source"], "users");
        assert_eq!(body["roomType"], 1);
        assert!(ui.get_panel().is_empty());
        assert_eq!(ui.get_draft(), DRAFT_UTF8);

        // 9. Close the real window while the final long poll is still blocked.
        self.watch.checkpoints.mark(CLOSE_CHECKPOINT);
        let stored_hold = self
            .fixture
            .held_poll(ROOM_FAVOURITE, final_poll.index)
            .expect("final held A poll record retained before close");
        assert!(Arc::ptr_eq(&stored_hold, &final_hold));
        assert!(
            !final_hold.is_disconnected(),
            "final exact A hold must still be live immediately before CloseRequested"
        );
        ui.window().dispatch_event(WindowEvent::CloseRequested);
        assert!(
            !ui.window().is_visible(),
            "CloseRequested must hide the window"
        );
        self.watch.checkpoints.mark(FINAL_CHECKPOINT);
        self.watch.final_reached.set(true);
    }
}

fn wheel(ui: &Desktop, delta_y: f32) {
    let position = LogicalPosition::new(700.0, 350.0);
    ui.window()
        .dispatch_event(WindowEvent::PointerMoved { position });
    ui.window().dispatch_event(WindowEvent::PointerScrolled {
        position,
        delta_x: 0.0,
        delta_y,
    });
}

async fn wait_for_poll_index(
    events: &mut mpsc::UnboundedReceiver<PollStarted>,
    room: &'static str,
    min_index: u32,
) -> PollStarted {
    loop {
        let event = events.recv().await.expect("poll event channel closed");
        if event.room == room && event.index >= min_index {
            return event;
        }
    }
}

async fn wait_fixture_events(
    events: &mut mpsc::UnboundedReceiver<FixtureEvent>,
    needed: &[FixtureEvent],
    label: &str,
) {
    let mut pending: Vec<FixtureEvent> = needed.to_vec();
    while !pending.is_empty() {
        let event = events
            .recv()
            .await
            .unwrap_or_else(|| panic!("{label}: fixture event channel closed"));
        pending.retain(|expected| *expected != event);
    }
}

fn message_keys(ui: &Desktop) -> Vec<String> {
    let model = ui.get_messages();
    (0..model.row_count())
        .filter_map(|row| model.row_data(row).map(|post| post.key.to_string()))
        .collect()
}

fn message_post(ui: &Desktop, id: &str) -> Option<talk_desktop::Post> {
    let model = ui.get_messages();
    (0..model.row_count())
        .filter_map(|row| model.row_data(row))
        .find(|post| post.key.as_str() == id)
}

fn message_body(ui: &Desktop, id: &str) -> Option<String> {
    message_post(ui, id).map(|post| post.body.to_string())
}

fn messages_contain(ui: &Desktop, needle: &str) -> bool {
    let model = ui.get_messages();
    (0..model.row_count())
        .filter_map(|row| model.row_data(row))
        .any(|post| {
            post.body.contains(needle)
                || post.author.contains(needle)
                || post.quote.contains(needle)
        })
}

fn assert_no_writes_or_reads(requests: &[super::support::RecordedRequest]) {
    assert_eq!(
        requests
            .iter()
            .filter(
                |request| request.method == "POST" && request_path(&request.target) == CHAT_A_PATH
            )
            .count(),
        1,
        "exactly one chat POST acknowledgement allowed"
    );
    assert!(
        !requests
            .iter()
            .any(|request| request.method == "POST"
                && request_path(&request.target).ends_with("/read")),
        "no read marker POST may be sent in this scenario"
    );
}

async fn wait_for_people(ui: &Desktop, latches: &mut FixtureLatches) {
    wait_fixture_events(
        &mut latches.events,
        &[FixtureEvent::Directory],
        "directory request",
    )
    .await;
    wait_for_response("directory results include IDs", || {
        ui.get_choices()
            .row_data(1)
            .is_some_and(|c| c.hint == "@u.63")
    })
    .await;
}

fn assert_requests_never_implicitly_read(requests: &[super::support::RecordedRequest]) {
    for request in requests {
        let path = request_path(&request.target);
        let chat_path = path == format!("/ocs/v2.php/apps/spreed/api/v1/chat/{ROOM_FAVOURITE}")
            || path == format!("/ocs/v2.php/apps/spreed/api/v1/chat/{ROOM_B}");
        if chat_path && request.method == "GET" {
            assert_eq!(
                query_value(&request.target, "setReadMarker"),
                Some("0"),
                "history/poll must explicitly disable automatic read markers"
            );
            assert_eq!(
                query_value(&request.target, "markNotificationsAsRead"),
                Some("0"),
                "history/poll must explicitly disable notification marking"
            );
        }
        assert!(
            !(request.method == "POST" && path.ends_with("/read")),
            "no implicit or explicit read marker request expected"
        );
        if request.method == "GET" {
            assert_ne!(
                query_value(&request.target, "setReadMarker"),
                Some("1"),
                "no history/poll may request implicit read marking"
            );
            assert_ne!(
                query_value(&request.target, "markNotificationsAsRead"),
                Some("1"),
                "no history/poll may mark notifications read implicitly"
            );
        }
    }
}
