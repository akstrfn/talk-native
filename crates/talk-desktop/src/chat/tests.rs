//! Focused deterministic coordinator risk cases. One headless test owns the
//! single Slint testing-backend initialization for this module; no HTTP, host
//! window, services, credentials or network are used.

#![allow(clippy::field_reassign_with_default)]

use std::cell::{Cell, Ref, RefCell};
use std::rc::Rc;
use std::time::{Duration, Instant};

use i_slint_backend_testing::{
    TestingBackend, TestingBackendOptions, get_mocked_time, mock_elapsed_time,
};
use slint::platform::{Key, WindowEvent};
use slint::{ComponentHandle, Model};
use talk_api::{
    AccountSession, Capabilities, Conversation, ConversationList, Credentials, ErrorCategory,
    Installation, Message, MessagePage,
};
use talk_core::composer::Reply;
use talk_core::session::{
    AccountIdentity, Completion, Failure, RequestHandle, RequestId, RequestKind, SelectOutcome,
    SelectionId, SendOutcome, SendSettlement, Session, Update,
};
use talk_core::sync::{ManualKind, READ_DELAY};

use crate::driver::{Delivery, DriverEvent, NetworkDriver};
use crate::host::{NativeNotice, NativeUrlOpener};
use crate::profile::{DesktopProfile, SavedAccount as ProfileAccount};
use crate::{Desktop, Preferences};

use super::coordinator::{ChatCoordinator, Inner};
use super::state::{Login, encode_scope, scope_for_account};
use talk_core::application::PollWakeKind;

const SERVER: &str = "https://cloud.example.test";
const GEN: u64 = 41;

fn scope(account: &str, user: &str) -> String {
    encode_scope(account, SERVER, user)
}

fn profile(accounts: &[(&str, &str, &str)], active: &str) -> DesktopProfile {
    let mut value = DesktopProfile::default();
    value.app.last_active_account_id = active.to_owned();
    for (id, login, user) in accounts {
        let mut account = ProfileAccount::default();
        account.id = (*id).to_owned();
        account.server_url = SERVER.to_owned();
        account.login_name = (*login).to_owned();
        account.display_name = format!("Display {id}");
        account.user_id = (*user).to_owned();
        value.accounts.push(account);
    }
    value
}

fn account_session(id: &str, login: &str, user: &str) -> AccountSession {
    AccountSession::new(
        SERVER,
        Credentials::new(login, "synthetic-secret"),
        format!("Display {id}"),
        user,
    )
}

fn room(token: &str, name: &str, unread: i32) -> Conversation {
    let mut value = Conversation::default();
    value.token = token.to_owned();
    value.id = token.to_owned();
    value.display_name = name.to_owned();
    value.room_type = 1;
    value.permissions = 128;
    value.lobby_state = "0".to_owned();
    value.is_sensitive = false;
    value.unread_message_count = unread;
    value.last_activity = Some(10);
    value
}

fn message(token: &str, id: &str, text: &str) -> Message {
    let mut value = Message::default();
    value.id = id.to_owned();
    value.conversation_token = token.to_owned();
    value.text = text.to_owned();
    value.actor_type = "users".to_owned();
    value.author_id = "alice".to_owned();
    value.author_display_name = "Alice".to_owned();
    value.message_type = "comment".to_owned();
    value.is_replyable = true;
    value.timestamp = Some(id.parse().unwrap_or(1));
    value
}

fn capabilities() -> Capabilities {
    let mut capabilities = Capabilities::default();
    capabilities.insert_feature("silent-send");
    capabilities.insert_feature("chat-read-marker");
    capabilities.insert_feature("chat-read-status");
    capabilities.insert_feature("chat-unread");
    capabilities.chat.has_read_privacy = true;
    capabilities.chat.read_privacy = false;
    capabilities.chat.attachments_folder = "/Talk".to_owned();
    capabilities
}

fn api_failure(http: Option<u16>, ocs: Option<i32>, category: ErrorCategory) -> Failure {
    let mut error = Installation::parse("not a url").expect_err("invalid installation");
    error.category = category;
    error.http_status = http;
    error.ocs_status = ocs;
    Failure::Api(error)
}

fn ocs_failure(status: i32) -> Failure {
    api_failure(Some(200), Some(status), ErrorCategory::ProtocolError)
}

struct Harness {
    ui: Desktop,
    inner: Rc<Inner>,
    runtime: tokio::runtime::Runtime,
    browser_urls: Rc<RefCell<Vec<String>>>,
    notice: NativeNotice,
}

impl Harness {
    fn app(&self) -> Ref<'_, talk_core::Application> {
        Ref::map(self.inner.state.borrow(), |state| &state.app)
    }

    fn login(&self) -> Ref<'_, Login> {
        Ref::map(self.app(), |app| app.login().expect("active login"))
    }

    fn draft(&self) -> Ref<'_, talk_core::composer::Draft> {
        Ref::map(self.app(), |app| app.draft())
    }

    fn new() -> Self {
        let ui = Desktop::new().expect("testing backend must create Desktop");
        ui.set_native_host(true);
        ui.show().expect("testing backend must show Desktop");
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("synthetic runtime");
        let notice = NativeNotice::new(&ui);
        let browser_urls = Rc::new(RefCell::new(Vec::new()));
        let calls = browser_urls.clone();
        let browser = NativeUrlOpener::with_dispatch(&ui, move |_ui, url| {
            calls.borrow_mut().push(url.to_owned());
            true
        });
        let base = Instant::now();
        let coordinator = ChatCoordinator::start(
            &ui,
            runtime.handle().clone(),
            notice.clone(),
            browser,
            Rc::new(move || base + Duration::from_millis(get_mocked_time())),
        );
        let inner = coordinator.inner.clone();
        Self {
            ui,
            inner,
            runtime,
            browser_urls,
            notice,
        }
    }

    fn advance(&self, duration: Duration) {
        mock_elapsed_time(duration);
    }

    fn loaded(&self) -> (String, Rc<RefCell<Session>>) {
        let (rooms, messages) = loaded_room_values();
        self.install_loaded(GEN, "a", "alice", rooms, messages)
    }

    fn install_loaded(
        &self,
        generation: u64,
        account: &str,
        user: &str,
        rooms: Vec<Conversation>,
        messages: Vec<Message>,
    ) -> (String, Rc<RefCell<Session>>) {
        self.install_loaded_room(generation, account, user, rooms, "A", messages)
    }

    fn install_loaded_room(
        &self,
        generation: u64,
        account: &str,
        user: &str,
        rooms: Vec<Conversation>,
        selected: &str,
        messages: Vec<Message>,
    ) -> (String, Rc<RefCell<Session>>) {
        let session = Rc::new(RefCell::new(Session::new(AccountIdentity {
            profile_id: account.to_owned(),
            generation,
            user_id: user.to_owned(),
        })));
        {
            let mut core = session.borrow_mut();
            core.set_capabilities(capabilities());
            let effect = core.begin_rooms_refresh().expect("rooms effect");
            let handle = effect.handle().clone();
            let mut list = ConversationList::default();
            list.conversations = rooms;
            let completion = core.finish_rooms(&handle, Ok::<_, Failure>(list));
            assert!(matches!(completion, Completion::Applied(_)));
            let outcome = core.select(selected);
            let SelectOutcome::Selected(selection) = outcome else {
                panic!("synthetic room {selected} must select");
            };
            let handle = selection.effect.expect("history effect").handle().clone();
            let last = messages.last().map(|message| message.id.clone());
            let mut page = MessagePage::default();
            page.messages = messages;
            page.last_given_message_id = last;
            page.last_common_read_message_id = Some("2".to_owned());
            let completion = core.finish_page(&handle, Ok::<_, Failure>(page));
            assert!(matches!(completion, Completion::Applied(_)));
        }
        self.install_session_login(generation, account, user, session, Some(selected))
    }

    fn install_unselected(
        &self,
        generation: u64,
        account: &str,
        user: &str,
        rooms: Vec<Conversation>,
    ) -> (String, Rc<RefCell<Session>>) {
        let session = Rc::new(RefCell::new(Session::new(AccountIdentity {
            profile_id: account.to_owned(),
            generation,
            user_id: user.to_owned(),
        })));
        {
            let mut core = session.borrow_mut();
            core.set_capabilities(capabilities());
            let effect = core.begin_rooms_refresh().expect("rooms effect");
            let handle = effect.handle().clone();
            let mut list = ConversationList::default();
            list.conversations = rooms;
            let completion = core.finish_rooms(&handle, Ok::<_, Failure>(list));
            assert!(matches!(completion, Completion::Applied(_)));
        }
        self.install_session_login(generation, account, user, session, None)
    }

    fn install_session_login(
        &self,
        generation: u64,
        account: &str,
        user: &str,
        session: Rc<RefCell<Session>>,
        selected: Option<&str>,
    ) -> (String, Rc<RefCell<Session>>) {
        let driver = NetworkDriver::new(
            self.runtime.handle().clone(),
            |job| slint::spawn_local(job).is_ok(),
            generation,
            Rc::new(|_event| {}),
        );
        let scope = scope_for_account(&profile(&[(account, user, user)], account).accounts[0]);
        let models = Rc::new(crate::models::Models::new(session.clone()));
        {
            let mut state = self.inner.state.borrow_mut();
            assert_eq!(session.borrow().active_room(), selected);
            state
                .app
                .install_test_login(session.clone(), scope.clone(), driver, self.inner.now());
            state.view.models = Some(models.clone());
        }
        self.ui
            .set_account(format!("Display {account}").as_str().into());
        self.ui.set_presence(0);
        let _ = self.inner.with_busy(|| models.attach(&self.ui));
        self.inner.publish_capabilities();
        (scope, session)
    }

    fn set_authoring_draft(&self, text: &str) {
        {
            let mut state = self.inner.state.borrow_mut();
            state.app.test_authoring().set_text(text);
        }
        self.inner.publish_room();
    }
}

impl Inner {
    fn apply_update(&self, generation: u64, update: Update, origin: Option<RequestKind>) {
        if self.is_closing() {
            return;
        }
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        if !self.state.borrow().current(generation) {
            return;
        }
        // A successful live page cannot replace selection or permissions.
        // Capture the editor on live pages only if a quote actually changes.
        let live = origin == Some(RequestKind::Poll)
            && update.error.is_none()
            && update.lost_rooms.is_empty()
            && update.settled_sends.is_empty()
            && !ui.get_context();
        if !live {
            let _ = self.sync_draft_from_ui(&ui);
        }
        let changes =
            self.state
                .borrow_mut()
                .app
                .apply_test_update(generation, origin, update, self.now());
        if let Some(changes) = changes {
            self.publish_changes(generation, changes, live);
        }
    }
}

fn loaded_room_values() -> (Vec<Conversation>, Vec<Message>) {
    (
        vec![room("A", "Alpha room", 2), room("B", "Beta room", 1)],
        vec![message("A", "1", "one"), message("A", "2", "two")],
    )
}

fn scenario_avatar_expiry() {
    let harness = Harness::new();
    let (rooms, mut messages) = loaded_room_values();
    messages[0].actor_type.clear(); // Older posts may omit the user actor type.
    messages[1].actor_type = "guests".into();
    harness.install_loaded(GEN, "a", "alice", rooms, messages);
    let app = harness.app();
    assert!(
        app.message_picture(app.target().unwrap(), "2", None)
            .is_none()
    );
    let author = Rc::new(
        app.message_picture(app.target().unwrap(), "1", None)
            .unwrap(),
    );
    let cache = super::pictures::Pictures::default();
    let at = |seconds| harness.inner.now() + Duration::from_secs(seconds);
    cache.remember(&author, &slint::Image::default(), at(0));
    assert!(cache.avatar(&author, at(29)).is_some());
    assert!(cache.avatar(&author, at(30)).is_none());
    let photo = slint::Image::from_rgba8(slint::SharedPixelBuffer::new(1, 1));
    cache.remember(&author, &photo, at(30));
    assert_eq!(cache.avatar(&author, at(329)).unwrap().size().width, 1);
    assert!(cache.avatar(&author, at(330)).is_none());
    drop(app);
    harness
        .inner
        .state
        .borrow()
        .view
        .pictures
        .remember(&author, &photo, at(0));
    let ui = &harness.ui;
    ui.invoke_select_room("B".into());
    ui.invoke_select_room("A".into());
    assert!(!ui.get_room_scope().media_ready);
    let photo =
        ui.invoke_message_photo(ui.get_room_scope().target, "".into(), "1".into(), "".into());
    assert_eq!(photo.row_data(0).unwrap().size().width, 1, "cached avatar");
}

fn tap(ui: &Desktop, key: Key) {
    ui.window()
        .dispatch_event(WindowEvent::KeyPressed { text: key.into() });
    ui.window()
        .dispatch_event(WindowEvent::KeyReleased { text: key.into() });
}

fn scenario_reaction_picker() {
    let harness = Harness::new();
    let (mut rooms, mut messages) = loaded_room_values();
    rooms[0].permissions = 256;
    messages[0].reactions.insert("👍".into(), 1);
    messages[0].reactions_self.push("👍".into());
    let (_, session) = harness.install_loaded(GEN, "a", "alice", rooms, messages);
    let ui = &harness.ui;
    let mut caps = capabilities();
    for feature in ["chat-permission", "react-permission", "reactions"] {
        caps.insert_feature(feature);
    }
    session.borrow_mut().set_capabilities(caps);
    harness.inner.publish_room();
    assert!(!ui.get_writable() && ui.get_room_view().can_react);
    let options = ui.invoke_emoji_options("1".into());
    assert!(options.iter().any(|e| e.symbol == "👍" && e.mine));
    assert!(options.iter().any(|e| e.symbol == "❤️" && !e.mine));
    ui.invoke_message("1".into());
    let _ = ui.window().take_snapshot().unwrap();
    let react = ui
        .get_choices()
        .iter()
        .position(|choice| choice.label == "React")
        .unwrap();
    ui.invoke_choose(react as i32);
    let _ = ui.window().take_snapshot().unwrap();
    assert!(ui.get_modal() && ui.get_panel().is_empty());
    // A poll added our chosen reaction while the menu was open. Enter must
    // reach the popup and must not turn the stale add into a removal.
    let mut changed = session.borrow().message("1").unwrap().clone();
    changed
        .reactions_self
        .push(options.row_data(0).unwrap().symbol.to_string());
    session.borrow_mut().patch_message(changed).unwrap();
    tap(ui, Key::DownArrow);
    tap(ui, Key::Return);
    assert!(!ui.get_modal());
    assert!(ui.get_notice().contains("changed"));
    ui.invoke_show_reactions("1".into(), 120.);
    let _ = ui.window().take_snapshot().unwrap();
    assert!(ui.get_modal());

    // Permission loss closes the picker and invalidates its actions.
    session.borrow_mut().clear_capabilities();
    harness.inner.publish_room();
    slint::platform::update_timers_and_animations();
    assert!(!ui.get_modal());
    assert_eq!(ui.invoke_emoji_options("1".into()).row_count(), 0);
    ui.invoke_activate("1".into(), "more".into(), "".into());
    assert!(ui.get_info().contains("👍"));
    assert_eq!(ui.get_choices().row_count(), 0);
}

fn scenario_composer_controls() {
    let harness = Harness::new();
    let (mut rooms, messages) = loaded_room_values();
    rooms[0].unread_message_count = 0;
    let (_, session) = harness.install_loaded(GEN, "a", "alice", rooms, messages);
    let ui = &harness.ui;
    ui.set_desktop_services(true);
    let mut caps = capabilities();
    caps.chat.attachments_allowed = true;
    caps.insert_feature("voice-message-sharing");
    session.borrow_mut().set_capabilities(caps);
    harness.inner.publish_room();
    let _ = ui.window().take_snapshot().unwrap();
    let line = ui.get_composer_height();
    assert!(line <= 48.);
    assert_eq!(ui.get_show_mic(), cfg!(native_media));
    ui.set_draft("Keep this draft".into());
    ui.invoke_action("home".into());
    assert!(ui.get_home() && !ui.get_chat_visible());
    assert_eq!(ui.get_dashboard().row_count(), 2, "one draft, one unread");
    let draft = ui.get_dashboard().iter().find(|room| room.draft).unwrap();
    assert_eq!(draft.token, "A");
    assert!(!draft.preview.contains("Keep this draft"));
    ui.invoke_action("sort".into());
    ui.invoke_choose(1);
    assert!(ui.get_alphabetical());
    ui.invoke_select_room("A".into());
    assert!(!ui.get_home() && ui.get_chat_visible());
    assert_eq!(ui.get_draft(), "Keep this draft");
    ui.set_draft("a b ".repeat(110).into());
    let _ = ui.window().take_snapshot().unwrap();
    assert!(!ui.get_show_mic());
    assert!(ui.get_composer_height() > line && ui.get_composer_height() <= 148.);
    ui.set_draft("a b".into());
    ui.invoke_select_draft(1, 2);
    ui.invoke_show_menu(crate::ComposerMenu::Emoji);
    let _ = ui.window().take_snapshot().unwrap();
    assert!(ui.get_modal());
    tap(ui, Key::DownArrow);
    tap(ui, Key::Return);
    assert!(!ui.get_modal());
    assert_eq!(ui.get_draft(), "a😀b");
    ui.invoke_show_menu(crate::ComposerMenu::Emoji);
    tap(ui, Key::Escape);
    assert!(ui.get_composing() && !ui.get_modal());
    // A notice must leave the toolbar above the selected UTF-8 range clickable.
    ui.window().set_size(slint::LogicalSize::new(1100., 720.));
    ui.invoke_select_draft(1, 1);
    let _ = ui.window().take_snapshot().unwrap();
    let before_selection = ui.get_timeline_visible_height();
    ui.invoke_select_draft(1, 5);
    let _ = ui.window().take_snapshot().unwrap();
    assert_eq!(before_selection, ui.get_timeline_visible_height());
    ui.set_notice("Could not send message.\nPlease try again.".into());
    let _ = ui.window().take_snapshot().unwrap();
    let position = slint::LogicalPosition::new(395., 720. - 12. - line - 19.);
    let button = slint::platform::PointerEventButton::Left;
    ui.window()
        .dispatch_event(WindowEvent::PointerPressed { position, button });
    ui.window()
        .dispatch_event(WindowEvent::PointerReleased { position, button });
    assert_eq!(ui.get_draft(), "a**😀**b");
    ui.set_notice("".into());
    assert!(ui.get_send_enabled());
    ui.set_draft(" \n\t\u{2003}".into());
    assert!(!ui.get_send_enabled() && !ui.get_show_mic());
    ui.set_draft("".into());
    let _ = ui.window().take_snapshot().unwrap();
    assert_eq!(ui.get_composer_height(), line);
    #[cfg(any(target_os = "linux", windows))]
    {
        use super::paste::decode;
        let screenshot = |width| {
            let mut png = std::io::Cursor::new(Vec::new());
            image::DynamicImage::new_rgba8(width, 4)
                .write_to(&mut png, image::ImageFormat::Png)
                .unwrap();
            decode(png.into_inner(), false).unwrap()
        };
        assert!(decode(b"not an image".to_vec(), false).is_err());
        let batch = harness.inner.paste_batch(false).unwrap();
        ui.set_draft("unchanged".into());
        ui.set_paste_pending(true);
        assert!(!ui.get_send_enabled());
        ui.invoke_send(ui.get_room_scope().target);
        assert_eq!(ui.get_draft(), "unchanged");
        ui.set_paste_pending(false);
        for count in 1..=3 {
            harness
                .inner
                .review_paste(batch.clone(), screenshot(count as u32));
            let _ = ui.window().take_snapshot().unwrap();
            assert_eq!(ui.get_panel_view().pasted.row_count(), count);
            assert!(ui.get_modal() && !ui.get_attaching());
        }
        let sizes = || {
            ui.get_panel_view()
                .pasted
                .iter()
                .map(|photo| photo.size())
                .collect::<Vec<_>>()
        };
        let before = sizes();
        ui.set_paste_pending(true);
        ui.invoke_remove_pasted(1);
        ui.invoke_choose(0);
        assert_eq!(sizes(), before);
        ui.set_paste_pending(false);
        ui.invoke_remove_pasted(-1);
        ui.invoke_remove_pasted(3);
        assert_eq!(sizes(), before);
        // Tab past Close and the first remove button. Rebuilding the grid
        // must not strand keyboard focus on the deleted second button.
        for _ in 0..3 {
            tap(ui, Key::Tab);
        }
        tap(ui, Key::Return);
        let _ = ui.window().take_snapshot().unwrap();
        assert_eq!(sizes(), [before[0], before[2]]);
        assert_eq!(ui.get_choices().row_data(0).unwrap().label, "Send 2 images");
        tap(ui, Key::DownArrow);
        assert_eq!(ui.get_current_choice(), 0);
        ui.invoke_remove_pasted(0);
        assert_eq!(sizes(), [before[2]]);
        assert_eq!(ui.get_choices().row_data(0).unwrap().label, "Send image");
        ui.set_paste_pending(true);
        ui.invoke_choose(1);
        assert!(ui.get_panel().is_empty() && !ui.get_attaching());
        ui.set_paste_pending(false);
        // The synthetic driver refuses the first upload. The user must
        // know what happened to the remaining image in the confirmation.
        let batch = harness.inner.paste_batch(false).unwrap();
        harness.inner.review_paste(batch.clone(), screenshot(2));
        harness.inner.review_paste(batch, screenshot(3));
        ui.invoke_choose(0);
        assert!(ui.get_notice().contains("remaining images"));
        assert!(!ui.get_attaching());
        ui.set_notice("".into());
        assert_eq!(ui.get_draft(), "unchanged");
        ui.set_draft("".into());
        let mut drop_event = super::files::file_events(&harness.inner);
        use slint::winit_030::winit::event::WindowEvent::{
            DroppedFile, HoveredFile, HoveredFileCancelled,
        };
        let path = std::path::PathBuf::from(if cfg!(windows) {
            r"C:\test notes.txt"
        } else {
            "/tmp/test notes.txt"
        });
        let file = DroppedFile(path.clone());
        ui.invoke_action("home".into());
        drop_event(&HoveredFile(path.clone()));
        assert!(ui.get_file_drop_target().is_empty());
        ui.invoke_select_room("A".into());
        drop_event(&file);
        slint::platform::update_timers_and_animations();
        assert!(
            ui.get_panel().is_empty(),
            "a rejected hover must stay rejected"
        );
        drop_event(&HoveredFile(path.clone()));
        assert!(!ui.get_file_drop_target().is_empty());
        drop_event(&HoveredFileCancelled);
        assert!(ui.get_file_drop_target().is_empty() && ui.get_panel().is_empty());
        drop_event(&HoveredFile(path));
        drop_event(&file);
        drop_event(&file);
        slint::platform::update_timers_and_animations();
        assert!(ui.get_panel().is_empty());
        assert_eq!(ui.get_notice(), "Drop one local file at a time.");
        assert!(ui.get_file_drop_target().is_empty());
        drop_event(&file);
        slint::platform::update_timers_and_animations();
        assert_eq!(ui.get_panel(), "Send attachment?");
        assert!(!ui.get_attaching());
        ui.invoke_action("close".into());
    }
    #[cfg(native_media)]
    {
        harness.inner.review_voice(
            vec![0; 32044].into(),
            harness.inner.upload_target().unwrap(),
        );
        assert_eq!(ui.get_panel(), "Review voice message");
        let review = ui.get_panel_view();
        assert_eq!(review.voice, crate::VoiceMode::Review);
        assert_eq!(review.seconds, 1.0);
        assert_eq!(review.levels.row_count(), 48);
        ui.invoke_action("close".into());
        for settings in [false, true] {
            let mut active = harness.inner.menu("A", "Synthetic recording");
            active.view.voice = crate::VoiceMode::Recording;
            let (stop, mut rx) = tokio::sync::oneshot::channel();
            active.panel.stop_audio = Some(stop);
            active.show(&harness.inner);
            if settings {
                ui.global::<Preferences>().set_open(true);
            } else {
                ui.set_preview_file("123".into());
            }
            slint::platform::update_timers_and_animations();
            assert!(matches!(
                rx.try_recv(),
                Err(tokio::sync::oneshot::error::TryRecvError::Closed)
            ));
            ui.global::<Preferences>().set_open(false);
            ui.set_preview_file("".into());
        }
        assert!(ui.get_panel().is_empty() && !ui.get_attaching());
        #[cfg(target_os = "linux")]
        let queued_drop = harness.inner.drop_target.capture().unwrap();
        harness.inner.review_voice(
            vec![0; 32044].into(),
            harness.inner.upload_target().unwrap(),
        );
        #[cfg(target_os = "linux")]
        assert!(!queued_drop.has_changed().unwrap());
        ui.invoke_select_room("B".into());
        #[cfg(target_os = "linux")]
        assert!(queued_drop.has_changed().unwrap());
        ui.invoke_choose(1);
        assert!(ui.get_panel().is_empty() && !ui.get_attaching());
    }
}

fn scenario_shared_browse_requires_capabilities() {
    let harness = Harness::new();
    let (_, session) = harness.loaded();
    assert!(harness.ui.get_room_view().permissions_ready);
    assert!(harness.ui.get_room_scope().media_ready);
    session.borrow_mut().clear_capabilities();
    harness.inner.publish_room();
    assert!(harness.ui.get_room_scope().media_ready);
    assert!(!harness.ui.get_room_view().permissions_ready);

    let notice = harness.ui.get_notice();
    harness.ui.invoke_action("shared".into());
    assert!(
        harness.ui.get_panel().is_empty(),
        "shared must wait for capabilities instead of falling back locally"
    );
    harness.ui.invoke_browse_shared(crate::SharedTab::Files);
    assert!(
        harness.ui.get_panel().is_empty(),
        "shared tabs must not start a lookup without capabilities"
    );
    assert_eq!(
        harness.ui.get_notice(),
        notice,
        "a suppressed shared action must not report a lookup failure"
    );

    harness.inner.on_driver_event(DriverEvent::Capabilities {
        generation: GEN,
        result: Ok(Box::new(capabilities())),
    });
    assert!(harness.ui.get_room_view().permissions_ready);
    harness.ui.invoke_action("shared".into());
    assert_eq!(
        harness.ui.get_panel(),
        "Recent attachments",
        "missing overview capability keeps the local shared fallback"
    );
}

fn scenario_thread_withdrawal() {
    let harness = Harness::new();
    let (_, session) = harness.loaded();
    let mut caps = capabilities();
    caps.insert_feature("threads");
    session.borrow_mut().set_capabilities(caps);
    let inner = &harness.inner;
    inner.thread_menu(Some("A"), "Threads").show(inner);
    let pending = inner.lookup.get();
    let mut update = Update::default();
    update.withdrawn.push("1".into());
    inner.apply_update(GEN, update, Some(RequestKind::Poll));
    assert_ne!(
        inner.lookup.get(),
        pending,
        "ignore a delayed thread response"
    );
    assert!(harness.ui.get_panel().is_empty());
}

fn scenario_viewport_eviction() {
    use super::state::{MAX_UI_OFFSETS, View};
    use crate::viewport::{Anchor, SavedPosition};

    let harness = Harness::new();
    let (_, session) = harness.loaded();
    let mut view = View::default();
    let position = SavedPosition::Message(Anchor {
        id: "1".into(),
        offset: -3.0,
    });
    let core = session.borrow();
    for index in 0..MAX_UI_OFFSETS {
        view.remember(&core, &index.to_string(), position.clone());
    }
    view.remember(&core, "0", position.clone());
    view.remember(&core, "new", position);
    assert!(view.position("0").is_some());
    assert!(view.position("1").is_none());
    assert!(view.position("new").is_some());
}

fn scenario_shared_refresh_keeps_selected_tab() {
    let harness = Harness::new();
    let (_, session) = harness.loaded();
    let ui = &harness.ui;
    for (index, tab) in [
        crate::SharedTab::Files,
        crate::SharedTab::Media,
        crate::SharedTab::More,
    ]
    .into_iter()
    .enumerate()
    {
        ui.invoke_browse_shared(tab);
        if tab == crate::SharedTab::More {
            let polls = ui
                .get_choices()
                .iter()
                .position(|c| c.label == "Polls")
                .unwrap();
            ui.invoke_choose(polls as i32);
            assert_eq!(ui.get_panel(), "Polls");
        }
        // The synthetic driver has no server. Mark this panel as a loaded page.
        harness
            .inner
            .state
            .borrow_mut()
            .panel
            .as_mut()
            .unwrap()
            .results = true;
        assert_eq!(ui.get_panel_view().shared_tab, tab);

        let mut changed = session.borrow().message("1").unwrap().clone();
        changed.text = format!("edited {index}");
        let update = session.borrow_mut().patch_message(changed).unwrap();
        harness
            .inner
            .apply_update(GEN, update, Some(RequestKind::Poll));

        assert_eq!(ui.get_panel_view().section, "shared");
        assert_eq!(
            ui.get_panel_view().shared_tab,
            tab,
            "a live message refresh must keep the selected shared tab"
        );
        if tab == crate::SharedTab::More {
            assert_eq!(ui.get_panel(), "Polls");
            assert_eq!(ui.get_panel_view().shared_kind, "poll");
        }
    }

    ui.invoke_select_room("B".into());
    assert!(ui.get_panel_view().shared_kind.is_empty());
    assert_eq!(ui.get_panel_view().section, "shared");
    assert_eq!(
        ui.get_panel_view().shared_tab,
        crate::SharedTab::Recent,
        "a different room starts its shared section on the default tab"
    );
}

fn scenario_manual_image_preview() {
    for sensitive in [false, true] {
        let harness = Harness::new();
        let ui = &harness.ui;
        // Test a user opt-out and a sensitive room with auto-loading enabled.
        ui.global::<Preferences>().set_inline_images(sensitive);
        let mut chat = room("A", "Alpha", 0);
        chat.is_sensitive = sensitive;
        let mut file = talk_api::MessageParameter::default();
        file.name = "file".into();
        file.parameter_type = "file".into();
        file.id = "15".into();
        file.mimetype = "image/png".into();
        let mut post = message("A", "1", "{file} {other}");
        post.message_parameters.push(file.clone());
        file.name = "other".into();
        file.label = "second.png".into();
        file.id = "16".into();
        post.message_parameters.push(file);
        let requested = Rc::new(Cell::new(false));
        let seen = requested.clone();
        ui.on_message_photo(move |_, _, _, id| {
            if !id.is_empty() {
                seen.set(true);
            }
            Default::default()
        });
        let seen = requested.clone();
        ui.on_shared_photo(move |_, _| {
            seen.set(true);
            Default::default()
        });
        let mut captioned = post.clone();
        captioned.text = "A photo".into();
        let (_, session) = harness.install_loaded(GEN, "a", "alice", vec![chat], vec![captioned]);
        ui.invoke_message("1".into());
        assert!(ui.get_choices().iter().any(|c| c.label == "Copy text"));
        let update = session.borrow_mut().patch_message(post).unwrap();
        harness
            .inner
            .apply_update(GEN, update, Some(RequestKind::Poll));
        assert!(ui.get_panel().is_empty(), "caption was removed");
        ui.invoke_message("1".into());
        assert_eq!(ui.get_panel(), "Message");
        assert!(!ui.get_choices().iter().any(|c| c.label == "Copy text"));
        ui.invoke_action("close".into());
        ui.invoke_activate("1".into(), "delete".into(), "".into());
        assert_eq!(ui.get_panel(), "Delete message?");
        assert!(ui.get_info().contains("Attachment") && ui.get_info().contains("second.png"));
        ui.invoke_action("close".into());
        ui.invoke_action("shared".into());
        assert!(ui.get_panel_view().choice_previews > 0);
        assert!(
            ui.get_choices()
                .iter()
                .any(|c| c.label == "second.png" && c.preview)
        );
        ui.window().take_snapshot().unwrap();
        assert!(
            !requested.get(),
            "automatic preview leaked in sensitive={sensitive}"
        );
        ui.invoke_action("close".into());
        if !sensitive {
            ui.invoke_begin_restore(true);
            ui.global::<Preferences>().set_inline_images(true);
            ui.window().take_snapshot().unwrap();
            assert!(!requested.get(), "speculative first row fetched a preview");
            ui.global::<Preferences>().set_inline_images(false);
            ui.invoke_finish_restore();
        }
        ui.invoke_activate("1".into(), "preview".into(), "15".into());
        ui.window().take_snapshot().unwrap();
        assert!(ui.get_modal());
        assert_eq!(ui.get_preview_file(), "15");
        assert!(!super::pictures::preview_expired(ui, &harness.login()));
        ui.invoke_action("close-preview".into());
        assert!(!ui.get_modal());
        assert!(harness.browser_urls.borrow().is_empty());
    }
}

fn scenario_draft_selection_warm_reentrancy() {
    let harness = Harness::new();
    let (scope_, session) = harness.loaded();
    harness.ui.set_attaching(true);
    let old = harness.inner.transfer.get();
    harness.ui.invoke_action("attach".into());
    assert!(!harness.ui.get_attaching());
    assert_ne!(harness.inner.transfer.get(), old);
    assert_eq!(harness.ui.get_active().as_str(), "A");
    assert!(harness.ui.get_writable());
    assert_eq!(harness.ui.get_messages().row_count(), 2);

    let first_target = harness.ui.get_room_scope().target;
    // Capture text, byte selection, silent gate, and reply before switching.
    harness.ui.set_draft("draft A".into());
    harness.ui.invoke_restore_draft_selection(1, 5);
    harness.ui.set_silent(true);
    harness.inner.on_activate("1", "reply", "");
    assert!(
        harness
            .ui
            .get_replying()
            .as_str()
            .contains("Replying to Alice")
    );
    harness.ui.invoke_restore_draft_selection(1, 5);
    harness.ui.invoke_show_menu(crate::ComposerMenu::Emoji);
    assert!(harness.ui.get_modal());
    harness.ui.invoke_select_room("B".into());
    let _ = harness.ui.window().take_snapshot().unwrap();
    assert!(!harness.ui.get_modal());
    assert_eq!(harness.ui.get_active().as_str(), "B");
    assert_eq!(harness.login().session().active_room(), Some("B"));
    let rooms = harness.ui.get_rooms();
    let draft = rooms.iter().find(|room| room.draft).expect("saved draft");
    assert_eq!(draft.token, "A");
    assert!(!draft.preview.contains("draft A"));
    assert_eq!(harness.ui.get_draft().as_str(), "");
    assert_eq!(harness.ui.get_replying().as_str(), "");
    assert!(!harness.ui.get_writable());
    assert!(!harness.ui.get_warm_draft_preview());
    assert_eq!(harness.ui.get_messages().row_count(), 0);
    assert!(!harness.ui.get_silent());

    // A -> B -> A: warm rows, authored draft, selection and silent mode return
    // before revalidation, while the warm/disabled view cannot write or show a
    // stale quote.
    harness.ui.invoke_select_room("A".into());
    assert_eq!(harness.ui.get_active().as_str(), "A");
    assert_eq!(harness.ui.get_messages().row_count(), 2);
    assert_eq!(
        harness.ui.get_messages().row_data(0).unwrap().key.as_str(),
        "1"
    );
    assert_eq!(harness.ui.get_draft().as_str(), "draft A");
    assert!(rooms.iter().all(|room| !room.draft));
    assert_eq!(harness.ui.get_anchor(), 1);
    assert_eq!(harness.ui.get_cursor(), 5);
    assert!(harness.ui.get_silent());
    assert!(!harness.ui.get_writable());
    assert!(harness.ui.get_warm_draft_preview());
    assert_eq!(harness.ui.get_replying().as_str(), "");
    // Warm preview blocks row actions and link confirmation completely.
    harness.ui.invoke_activate(
        "1".into(),
        "link".into(),
        "https://example.test/warm".into(),
    );
    harness
        .ui
        .invoke_activate("1".into(), "reply".into(), "".into());
    harness.inner.on_message_action("1");
    assert_eq!(harness.ui.get_panel().as_str(), "");
    assert!(harness.browser_urls.borrow().is_empty());
    assert_eq!(harness.ui.get_replying().as_str(), "");
    let core = session.borrow();
    assert_eq!(core.active_room(), Some("A"));
    assert!(
        !core.fresh_loaded(),
        "revalidation was refused, warm state stays read-only"
    );
    assert_eq!(
        core.selection().map(|id| id.0),
        Some(3),
        "selection identity changed"
    );
    drop(core);
    assert!(harness.ui.get_notice().as_str().contains("Could not load"));
    assert!(harness.notice.pending());

    // The refused selection effect was settled through the core, not stranded.
    let effect = session
        .borrow_mut()
        .request_history()
        .expect("history submission must not stay stranded after dispatch refusal");
    let handle = effect.handle().clone();
    let mut page = MessagePage::default();
    page.messages = loaded_room_values().1;
    page.last_given_message_id = Some("2".to_owned());
    page.last_common_read_message_id = Some("2".to_owned());
    let completion = session
        .borrow_mut()
        .finish_page(&handle, Ok::<_, Failure>(page));
    let Completion::Applied(update) = completion else {
        panic!("synthetic revalidation must apply");
    };
    harness
        .inner
        .apply_update(GEN, update, Some(RequestKind::History));
    // Releasing identical warm data unblocks the authored draft and reply
    // without resetting the rows or losing selection.
    assert_eq!(harness.ui.get_messages().row_count(), 2);
    assert_eq!(harness.ui.get_draft().as_str(), "draft A");
    assert_eq!(harness.ui.get_anchor(), 1);
    assert_eq!(harness.ui.get_cursor(), 5);
    assert!(harness.ui.get_writable());
    let scope = harness.ui.get_room_scope();
    assert!(harness.ui.get_room_view().can_send && scope.target != first_target);
    harness.ui.set_draft("must not cross selections".into());
    harness
        .ui
        .invoke_compose_action(first_target.clone(), "emoji".into(), "👍".into());
    assert_eq!(harness.ui.get_draft(), "must not cross selections");
    harness.ui.invoke_send(first_target.clone());
    assert_eq!(harness.draft().text, "draft A");
    let mut previous = scope.clone();
    previous.target = first_target;
    harness.ui.set_room_scope(previous);
    let _ = harness.inner.sync_draft_from_ui(&harness.ui);
    assert_eq!(harness.draft().text, "draft A");
    harness.ui.set_room_scope(scope);
    harness.ui.set_draft("draft A".into());
    harness.ui.invoke_restore_draft_selection(1, 5);

    assert!(!harness.ui.get_warm_draft_preview());
    assert!(
        harness
            .ui
            .get_replying()
            .as_str()
            .contains("Replying to Alice")
    );
    assert!(harness.inner.timers.poll.running());

    // A reentrant UI signal raised during coherent publication is suppressed.
    {
        let mut state = harness.inner.state.borrow_mut();
        state.app.test_authoring().set_writable(true);
        state.app.test_authoring().set_silent(false);
    }
    let before_filter = session.borrow().rooms().filter();
    let before_search = session.borrow().rooms().search().to_owned();
    let before_active = session.borrow().active_room().map(str::to_owned);
    let before_draft = harness.draft().text.clone();
    let _ = harness.inner.with_busy(|| {
        harness.ui.set_query("needle".into());
        harness.ui.set_filter_index(2);
        harness.ui.invoke_filter_changed();
        harness.ui.invoke_select_room("B".into());
    });
    assert_eq!(session.borrow().rooms().filter(), before_filter);
    assert_eq!(session.borrow().rooms().search(), before_search);
    assert_eq!(
        session.borrow().active_room().map(str::to_owned),
        before_active
    );
    assert_eq!(harness.draft().text, before_draft);
    drop(scope_);

    // Ordinary filter search still works outside publication.
    harness.ui.set_filter_index(0);
    harness.ui.set_query("Alpha".into());
    harness.ui.invoke_filter_changed();
    assert_eq!(session.borrow().rooms().search(), "Alpha");
    assert_eq!(harness.ui.get_rooms().row_count(), 1);
    harness.ui.set_query("".into());
    harness.ui.invoke_filter_changed();
    assert_eq!(harness.ui.get_rooms().row_count(), 2);
}

fn scenario_reply_and_shortcut() {
    let harness = Harness::new();
    let (_scope, session) = harness.loaded();
    assert!(harness.ui.get_writable());
    assert!(harness.ui.get_messages().row_data(0).unwrap().replyable);
    harness.ui.set_draft("hello".into());
    harness.ui.invoke_restore_draft_selection(0, 5);
    harness.inner.on_shortcut("b");
    assert_eq!(harness.ui.get_draft().as_str(), "**hello**");
    assert_eq!(harness.ui.get_anchor(), 2);
    assert_eq!(harness.ui.get_cursor(), 7);
    let ui = &harness.ui;
    // Explicitly clearing a selection while editing is not a focus change.
    ui.invoke_restore_draft_selection(7, 7);
    assert!(harness.inner.sync_draft_from_ui(ui));
    assert_eq!(harness.draft().selection.anchor, 7);
    ui.invoke_message("1".into());
    let _ = ui.window().take_snapshot().unwrap();
    let reply = ui
        .get_choices()
        .iter()
        .position(|choice| choice.label == "Reply")
        .unwrap();
    ui.invoke_choose(reply as i32);
    let _ = ui.window().take_snapshot().unwrap();
    assert!(ui.get_replying().contains("Replying to Alice"));
    assert!(ui.get_composing(), "closing the menu stole reply focus");
    // Escape dismisses the active composer layer before docked Details.
    ui.window().set_size(slint::LogicalSize::new(1100., 720.));
    ui.invoke_action("details".into());
    ui.invoke_focus_composer();
    let _ = ui.window().take_snapshot().unwrap();
    ui.set_suggestions(slint::ModelRc::new(slint::VecModel::from(vec![
        crate::Choice::default(),
    ])));
    tap(ui, Key::Escape);
    assert!(ui.get_docked() && ui.get_suggestions().row_count() == 0);
    assert!(!ui.get_replying().is_empty());
    tap(ui, Key::Escape);
    assert!(ui.get_docked() && ui.get_replying().is_empty());
    assert_eq!(ui.get_draft(), "**hello**");
    tap(ui, Key::Escape);
    assert!(ui.get_panel().is_empty());
    harness.inner.edit_last();
    assert_eq!(harness.ui.get_value().as_str(), "two");
    harness.inner.on_action("close");
    harness.inner.on_activate("2", "delete", "");
    assert_eq!(harness.ui.get_panel().as_str(), "Delete message?");
    let mut replaced = message("A", "2", "changed");
    replaced.author_id = "bob".into();
    let update = session.borrow_mut().patch_message(replaced).unwrap();
    harness.inner.apply_update(GEN, update, None);
    assert!(harness.ui.get_panel().is_empty());
    harness.inner.on_activate("2", "delete", "");
    assert!(harness.ui.get_panel().is_empty());
    harness.inner.edit_last();
    assert_eq!(harness.ui.get_value().as_str(), "one");
    harness.inner.on_action("close");
    harness.inner.on_activate("1", "reply", "");
    assert!(!harness.ui.get_replying().is_empty());
    harness.inner.on_message_action("1");
    let choices = harness.ui.get_choices();
    let reply = (0..choices.row_count())
        .find(|&n| choices.row_data(n).unwrap().label == "Reply")
        .unwrap();
    let mut changed = message("A", "1", "one");
    changed.is_replyable = false;
    let update = session.borrow_mut().patch_message(changed).unwrap();
    harness.inner.apply_update(GEN, update, None);
    assert_eq!(harness.ui.get_draft().as_str(), "**hello**");
    assert!(harness.ui.get_replying().is_empty());
    let post = harness.ui.get_messages().row_data(0).unwrap();
    assert!(post.actionable && !post.replyable);
    harness.ui.invoke_choose(reply as i32);
    assert_eq!(harness.ui.get_replying().as_str(), "");
    let mut caps = capabilities();
    caps.insert_feature("remind-me-later");
    session.borrow_mut().set_capabilities(caps);
    harness.inner.on_activate("1", "reminder", "");
    assert_eq!(harness.ui.get_panel().as_str(), "Remind me");
    session.borrow_mut().set_capabilities(capabilities());
    harness.ui.invoke_choose(0);
    assert!(!harness.ui.get_notice().as_str().contains("busy"));
    assert!(harness.draft().reply.is_none());
    harness.ui.invoke_restore_draft_selection(9, 9);
    harness.ui.invoke_action("mention".into());
    assert_eq!(harness.ui.get_draft().as_str(), "**hello** @");
    assert_eq!(harness.ui.get_cursor(), 11);
}

fn scenario_driver_not_ready_send_refusal_keeps_draft() {
    let harness = Harness::new();
    let (_scope, session) = harness.loaded();
    harness.set_authoring_draft("keep this");
    assert_eq!(harness.ui.get_draft().as_str(), "keep this");
    harness.ui.invoke_send(harness.ui.get_room_scope().target);
    assert_eq!(harness.ui.get_draft().as_str(), "keep this");
    assert_eq!(harness.draft().text, "keep this");
    assert!(harness.ui.get_writable());
    assert!(!harness.ui.get_notice().as_str().is_empty());
    let core = session.borrow();
    assert_eq!(core.active_room(), Some("A"));
    assert!(!core.timeline().is_empty());
}

fn scenario_401_recovery_once_and_old_generation_inert(which: &str) {
    let harness = Harness::new();
    let (scope_, session) = harness.loaded();
    let send_id = {
        let mut state = harness.inner.state.borrow_mut();
        state.app.test_authoring().set_text("unsent payload");
        assert!(state.app.test_authoring().set_reply(Some(Reply {
            message_id: "1".to_owned(),
        })));
        let request = state
            .app
            .test_authoring()
            .begin_send()
            .expect("pending synthetic send");
        let id = request.id;
        state.app.test_authoring().set_text("newer text");
        assert!(state.app.test_authoring().set_reply(Some(Reply {
            message_id: "1".to_owned(),
        })));
        id
    };
    let _ = send_id;
    harness.inner.publish_room();
    assert_eq!(harness.ui.get_draft().as_str(), "newer text");
    assert!(harness.ui.get_replying().as_str().contains("Alice"));
    assert!(harness.ui.get_writable());
    // The newest UI text is captured even after a 401 reset the core session.
    harness.ui.set_draft("typed after publish".into());
    harness.ui.set_silent(true);
    harness.ui.invoke_restore_draft_selection(0, 6);

    match which {
        "stale" => {
            let handle = RequestHandle {
                generation: GEN,
                request: RequestId(9999),
                kind: RequestKind::History,
                selection: Some(SelectionId(9999)),
                room: Some("A".to_owned()),
            };
            harness
                .inner
                .on_driver_event(DriverEvent::Delivery(Delivery {
                    handle,
                    result: Err(Failure::Http(401)),
                }));
        }
        "capabilities" => {
            harness.inner.on_driver_event(DriverEvent::Capabilities {
                generation: GEN,
                result: Err(Failure::Http(401)),
            });
        }
        "marker" => {
            let handle = harness
                .inner
                .submit_marker("A", ManualKind::Read)
                .expect("offline marker");
            harness.inner.on_driver_event(DriverEvent::ReadMarker {
                handle,
                result: Err(Failure::Http(401)),
            });
        }
        _ => unreachable!(),
    }

    let preferences = harness.ui.global::<Preferences>();
    assert!(preferences.get_rejected());
    assert!(preferences.get_open());
    assert_eq!(harness.ui.get_active().as_str(), "");
    assert_eq!(harness.ui.get_draft().as_str(), "");
    assert_eq!(harness.ui.get_messages().row_count(), 0);
    assert!(!harness.ui.get_writable());
    assert!(!harness.ui.get_warm_draft_preview());
    assert_eq!(harness.app().login().map(|login| login.generation), None);
    assert!(harness.app().test_retiring().is_some());
    assert!(harness.ui.get_notice().as_str().is_empty());

    // A second observed 401/old event for the ended login is inert and must not
    // recover pending text a second time.
    harness.inner.on_driver_event(DriverEvent::Capabilities {
        generation: GEN,
        result: Err(Failure::Http(401)),
    });
    harness
        .inner
        .on_driver_event(DriverEvent::Delivery(Delivery {
            handle: RequestHandle {
                generation: GEN,
                request: RequestId(10000),
                kind: RequestKind::History,
                selection: Some(SelectionId(10000)),
                room: Some("A".to_owned()),
            },
            result: Err(Failure::Http(401)),
        }));

    // Recovery happened once above the newer text and server quotes were
    // scrubbed. Confirmed drafts remain scoped to this account until logout.
    let mut state = harness.inner.state.borrow_mut();
    let outcome = state.app.test_authoring().sign_in(scope_.clone());
    assert!(outcome.unrecovered_sends.is_empty());
    let _ = state
        .app
        .test_authoring()
        .switch_conversation(&room("A", "Alpha", 0));
    assert_eq!(
        state.app.draft().text,
        "unsent payload\ntyped after publish"
    );
    assert!(state.app.draft().reply.is_none());
    assert!(state.app.draft().silent);
    let _ = &session;
}

fn scenario_clear_logout_and_link_panel() {
    let harness = Harness::new();
    let (rooms, mut messages) = loaded_room_values();
    messages[0].text = "https://example.test/path?q=1\n\n```text\nhttps://code.test\n```".into();
    let (scope_, session) = harness.install_loaded(GEN, "a", "alice", rooms, messages);
    let ui = &harness.ui;
    ui.set_account_initials("DA".into());
    ui.window().set_size(slint::LogicalSize::new(1100., 720.));
    let click = |x, y| {
        let _ = ui.window().take_snapshot().unwrap();
        let position = slint::LogicalPosition::new(x, y);
        let button = slint::platform::PointerEventButton::Left;
        ui.window()
            .dispatch_event(WindowEvent::PointerMoved { position });
        ui.window()
            .dispatch_event(WindowEvent::PointerPressed { position, button });
        ui.window()
            .dispatch_event(WindowEvent::PointerReleased { position, button });
    };
    click(76., 686.);
    assert_eq!(ui.get_panel(), "Switch account");
    ui.invoke_action("close".into());
    harness.ui.set_draft("secret draft".into());
    let _ = harness.inner.sync_draft_from_ui(&harness.ui);
    assert_eq!(harness.draft().text, "secret draft");
    // A code sample is inert. The bare URL in the same post is clickable.
    click(457., 197.);
    assert!(ui.get_panel().is_empty());
    click(457., 160.);
    assert!(harness.browser_urls.borrow().is_empty());
    assert_eq!(harness.ui.get_panel().as_str(), "Open in browser?");
    assert_eq!(
        ui.get_choices().row_data(1).unwrap().label,
        "Copy link address"
    );
    ui.invoke_choose(1);
    assert!(harness.browser_urls.borrow().is_empty());
    assert!(ui.get_panel().is_empty());
    let _ = ui.window().take_snapshot().unwrap();
    // Paste from the testing backend's in-memory clipboard.
    ui.invoke_select_draft(0, ui.get_draft().len() as i32);
    assert!(ui.get_composing());
    for event in [
        WindowEvent::KeyPressed {
            text: Key::Control.into(),
        },
        WindowEvent::KeyPressed { text: "v".into() },
        WindowEvent::KeyReleased { text: "v".into() },
        WindowEvent::KeyReleased {
            text: Key::Control.into(),
        },
    ] {
        ui.window().dispatch_event(event);
    }
    assert_eq!(ui.get_draft(), "https://example.test/path?q=1");
    click(457., 160.);
    harness.inner.on_choose(0);
    assert_eq!(
        harness.browser_urls.borrow().as_slice(),
        ["https://example.test/path?q=1"]
    );
    assert_eq!(harness.ui.get_panel().as_str(), "");
    harness
        .inner
        .on_activate("1", "link", "javascript:alert(1)");
    assert_eq!(harness.ui.get_panel().as_str(), "");
    assert_eq!(harness.browser_urls.borrow().len(), 1);

    // Reopen a real confirmation before removing the account.
    harness
        .inner
        .on_activate("1", "link", "https://example.test/path?q=1");
    assert_eq!(harness.ui.get_panel().as_str(), "Open in browser?");
    harness.ui.set_preview(true);
    harness.ui.set_preview_file("f".into());
    harness.ui.set_attaching(true);
    harness.ui.set_context(true);
    harness.ui.set_focus_id("1".into());
    assert!(harness.notice.pending() || harness.ui.get_notice().as_str().is_empty());
    harness.inner.replace(DesktopProfile::default(), None);
    assert!(!harness.ui.get_attaching());
    assert!(!harness.ui.get_context());
    assert_eq!(harness.ui.get_focus_id().as_str(), "");
    assert_eq!(harness.ui.get_preview_file().as_str(), "");
    assert_eq!(harness.ui.get_active().as_str(), "");
    assert_eq!(harness.ui.get_draft().as_str(), "");
    assert_eq!(harness.ui.get_replying().as_str(), "");
    assert_eq!(harness.ui.get_messages().row_count(), 0);
    assert_eq!(harness.ui.get_rooms().row_count(), 0);
    assert_eq!(harness.ui.get_panel().as_str(), "");
    assert_eq!(harness.ui.get_choices().row_count(), 0);
    assert!(!harness.ui.get_panel_read_only());
    assert!(!harness.ui.get_recovery_available());
    assert_eq!(harness.ui.get_suggestions().row_count(), 0);
    assert!(!harness.ui.get_preview());
    assert!(!harness.ui.get_writable());
    assert!(!harness.ui.get_warm_draft_preview());
    assert_eq!(harness.ui.get_account().as_str(), "");
    assert_eq!(harness.ui.get_heading().as_str(), "");
    assert_eq!(harness.ui.get_subtitle().as_str(), "");
    assert_eq!(harness.ui.get_unread_total(), 0);
    assert_eq!(harness.ui.get_seen_id().as_str(), "");
    assert_eq!(harness.ui.get_presence(), -1);
    assert!(!harness.ui.get_silent_available());
    assert!(!harness.ui.get_silent());
    assert_eq!(harness.ui.get_query().as_str(), "");
    assert_eq!(harness.ui.get_filter_index(), 0);
    assert!(!harness.notice.pending());
    assert!(!harness.inner.viewport.pending());
    assert!(!harness.inner.timers.poll.running());
    assert!(!harness.inner.timers.read.running());
    assert!(!harness.inner.timers.sidebar.running());
    assert!(!harness.inner.timers.activity.running());
    let preferences = harness.ui.global::<Preferences>();
    assert!(!preferences.get_has_receipts());
    assert!(!preferences.get_has_typing());
    assert!(!preferences.get_has_folder());
    assert_eq!(preferences.get_folder().as_str(), "");
    assert!(!preferences.get_rejected());
    // Confirmed logout forgot the removed account's drafts and recovery.
    {
        let mut state = harness.inner.state.borrow_mut();
        assert_eq!(state.app.test_drafts().recovery_count(&scope_), 0);
        assert!(state.app.test_drafts().account().is_none());
        let _ = state.app.test_authoring().sign_in(scope_.clone());
        let _ = state
            .app
            .test_authoring()
            .switch_conversation(&room("A", "Alpha", 0));
        assert_eq!(state.app.draft().text, "");
    }
    drop(session);
}

fn scenario_retirement_queued_identity_and_removal() {
    {
        let harness = Harness::new();
        let (scope, _) = harness.loaded();
        harness.ui.set_draft("pending".into());
        assert!(harness.inner.sync_draft_from_ui(&harness.ui));
        let _request = harness
            .inner
            .state
            .borrow_mut()
            .app
            .test_authoring()
            .begin_send()
            .unwrap();
        harness.ui.set_draft("newer".into());
        let saved = profile(&[("a", "alice", "alice")], "a");
        harness.inner.replace(saved.clone(), None);
        harness
            .inner
            .replace(saved, Some(account_session("a", "alice", "alice")));
        assert!(harness.app().test_drafts().account().is_none());
        harness
            .inner
            .on_driver_event(DriverEvent::Drained { generation: GEN });
        let mut state = harness.inner.state.borrow_mut();
        assert_eq!(state.app.test_drafts().account(), Some(scope.as_str()));
        state
            .app
            .test_authoring()
            .switch_conversation(&room("A", "Alpha", 0));
        assert!(state.app.draft().text.contains("pending"));
        assert!(state.app.draft().text.contains("newer"));
        state.app.test_authoring().switch_room(None);
        let login = state.app.login().unwrap();
        let session = login.test_session();
        drop(state);
        let effect = session.borrow_mut().begin_rooms_refresh().unwrap();
        let mut unchanged = ConversationList::default();
        unchanged.not_modified = true;
        harness
            .inner
            .on_driver_event(DriverEvent::Delivery(Delivery {
                handle: effect.handle().clone(),
                result: Ok(crate::driver::Payload::Rooms(unchanged)),
            }));
        assert!(harness.app().test_drafts().recoveries(&scope).is_empty());
        let effect = session.borrow_mut().begin_rooms_refresh().unwrap();
        harness
            .inner
            .on_driver_event(DriverEvent::Delivery(Delivery {
                handle: effect.handle().clone(),
                result: Ok(crate::driver::Payload::Rooms(ConversationList::default())),
            }));
        let state = harness.inner.state.borrow();
        let entries = state.app.test_drafts().recoveries(&scope);
        assert_eq!(entries.len(), 1);
        assert_eq!(
            state.app.test_drafts().recovery_text(&scope, entries[0].id),
            Some("pending\nnewer")
        );
    }
    // Queue B, then replace with C before Drained; confirmed removal of a queued
    // B is covered first on a separate harness.
    {
        let harness = Harness::new();
        let (_scope, _session) = harness.loaded();
        let p_ab = profile(&[("a", "alice", "alice"), ("b", "bob", "bob")], "b");
        harness
            .inner
            .replace(p_ab, Some(account_session("b", "bob", "bob")));
        assert!(harness.app().test_pending().is_some());
        assert_eq!(
            harness.app().test_pending().unwrap().scope(),
            scope("b", "bob")
        );
        assert!(harness.app().test_retiring().is_some());
        assert!(harness.app().test_drafts().account().is_none());
        // Same-account reauthentication also replaces instead of being ignored.
        let p_a = profile(&[("a", "alice", "alice")], "a");
        harness
            .inner
            .replace(p_a.clone(), Some(account_session("a", "alice", "alice")));
        {
            let state = harness.inner.state.borrow();
            assert!(state.app.login().is_none());
            assert_eq!(
                state.app.test_pending().unwrap().scope(),
                scope("a", "alice")
            );
            assert_eq!(state.app.test_retiring().unwrap(), GEN);
        }
        // Confirmed removal arrives before any Drained event: drop the queued
        // replacement and purge its scope while preserving the retained scope.
        harness
            .inner
            .replace(profile(&[("b", "bob", "bob")], "b"), None);
        {
            let mut state = harness.inner.state.borrow_mut();
            assert!(state.app.test_pending().is_none());
            assert!(state.app.test_retiring().is_some());
            assert!(
                state
                    .app
                    .test_drafts()
                    .recoveries(&scope("a", "alice"))
                    .is_empty()
            );
            let _ = state.app.test_authoring().sign_in(scope("a", "alice"));
            let _ = state
                .app
                .test_authoring()
                .switch_conversation(&room("A", "Alpha", 0));
        }
        harness
            .inner
            .on_driver_event(DriverEvent::Drained { generation: GEN });
        assert!(harness.app().test_retiring().is_none());
        assert!(harness.app().login().is_none());
        // A stale delivery from the removed generation cannot reactivate it.
        harness
            .inner
            .on_driver_event(DriverEvent::Delivery(Delivery {
                handle: RequestHandle {
                    generation: GEN,
                    request: RequestId(77),
                    kind: RequestKind::History,
                    selection: Some(SelectionId(77)),
                    room: Some("A".to_owned()),
                },
                result: Err(Failure::Http(401)),
            }));
        assert!(harness.app().login().is_none());
        assert!(!harness.ui.global::<Preferences>().get_rejected());
    }

    // Newest queued identity launches after actual Drained, never the older one.
    {
        let harness = Harness::new();
        let (_scope, _session) = harness.loaded();
        let p_ab = profile(&[("a", "alice", "alice"), ("b", "bob", "bob")], "b");
        harness
            .inner
            .replace(p_ab, Some(account_session("b", "bob", "bob")));
        let p_ac = profile(&[("a", "alice", "alice"), ("c", "carol", "carol")], "c");
        harness
            .inner
            .replace(p_ac, Some(account_session("c", "carol", "carol")));
        {
            let state = harness.inner.state.borrow();
            assert_eq!(
                state.app.test_pending().unwrap().scope(),
                scope("c", "carol")
            );
            assert_eq!(
                state.app.test_pending().unwrap().account.display_name(),
                "Display c"
            );
            assert_eq!(state.app.test_retiring().unwrap(), GEN);
            assert!(state.app.login().is_none());
        }
        harness
            .inner
            .on_driver_event(DriverEvent::Drained { generation: GEN });
        {
            let state = harness.inner.state.borrow();
            assert!(state.app.test_pending().is_none());
            assert!(state.app.test_retiring().is_none());
            let login = state.app.login().expect("newest queued login launches");
            assert!(login.generation > GEN);
            assert_eq!(login.test_scope(), scope("c", "carol"));
            assert_eq!(harness.ui.get_account().as_str(), "Display c");
            assert_eq!(login.session().account().profile_id, "c");
        }
        let new_generation = harness.login().generation;
        // Old generation events are inert after the new login exists.
        harness
            .inner
            .on_driver_event(DriverEvent::Delivery(Delivery {
                handle: RequestHandle {
                    generation: GEN,
                    request: RequestId(88),
                    kind: RequestKind::Rooms,
                    selection: None,
                    room: None,
                },
                result: Err(Failure::Http(401)),
            }));
        let state = harness.inner.state.borrow();
        assert_eq!(state.app.login().unwrap().generation, new_generation);
        assert!(!harness.ui.global::<Preferences>().get_rejected());
        assert_eq!(harness.ui.get_account().as_str(), "Display c");
    }
}

fn scenario_live_history() {
    let harness = Harness::new();
    let ui = &harness.ui;
    let rows = (1..=48)
        .map(|id| message("A", &id.to_string(), "History"))
        .collect();
    let (_, session) = harness.install_loaded(GEN, "a", "alice", loaded_room_values().0, rows);
    let render = || {
        for _ in 0..5 {
            ui.window().take_snapshot().unwrap();
            harness.advance(Duration::from_millis(32));
        }
    };
    let poll = |row: Message| {
        let handle = session
            .borrow_mut()
            .request_poll()
            .unwrap()
            .handle()
            .clone();
        let mut page = MessagePage::default();
        page.last_given_message_id = Some(row.id.clone());
        page.messages.push(row);
        harness
            .inner
            .on_driver_event(DriverEvent::Delivery(Delivery {
                handle,
                result: Ok(crate::driver::Payload::Page(page)),
            }));
        render();
    };
    render();
    ui.invoke_latest();
    render();
    assert!(ui.get_at_end());
    ui.invoke_reveal_row(5);
    render();
    assert!(!ui.get_at_end());
    let anchor = ui.get_viewport_anchor_id();
    assert!(!anchor.is_empty());
    poll(message("A", "49", "From my other device"));
    assert!(ui.get_first_new().is_empty());
    let mut incoming = message("A", "50", "New reply");
    incoming.author_id = "bob".into();
    incoming.author_display_name = "Bob".into();
    poll(incoming.clone());
    assert_eq!(ui.get_first_new(), "50");
    assert_eq!(ui.get_viewport_anchor_id(), anchor);
    let mut deleted = message("A", "51", "");
    deleted.system_message = true;
    deleted.system_message_type = "message_deleted".into();
    let mut parent = talk_api::MessageReference::default();
    parent.id = anchor.to_string();
    deleted.parent = Some(Box::new(parent));
    poll(deleted.clone());
    assert!(session.borrow().message(&anchor).is_none());
    assert_eq!(
        ui.get_viewport_anchor_id(),
        (anchor.parse::<u32>().unwrap() + 1).to_string()
    );
    assert_eq!(ui.get_first_new(), "50");
    let mut placeholder = message("A", &ui.get_viewport_anchor_id(), "");
    placeholder.deleted = true;
    poll(placeholder);
    assert_eq!(
        ui.get_viewport_anchor_id(),
        (anchor.parse::<u32>().unwrap() + 2).to_string()
    );
    deleted.id = "52".into();
    deleted.parent.as_mut().unwrap().id = "50".into();
    poll(deleted);
    assert!(ui.get_first_new().is_empty());
    incoming.id = "53".into();
    poll(incoming);
    assert_eq!(ui.get_first_new(), "53");
    ui.invoke_latest();
    render();
    assert!(ui.get_at_end());
    assert!(ui.get_first_new().is_empty());

    // A delayed receipt must not supersede a pending Back to latest.
    ui.invoke_reveal_row(5);
    render();
    assert!(!ui.get_at_end());
    harness.inner.back_to_latest();
    assert!(harness.inner.viewport.pending());
    harness.inner.publish_changes(
        GEN,
        talk_core::application::Changes {
            read_through: Some("48".into()),
            ..Default::default()
        },
        false,
    );
    render();
    assert!(ui.get_at_end());

    ui.invoke_action("search".into());
    let previous_lookup = harness.inner.lookup.get();
    ui.set_value("New reply".into());
    render();
    assert_ne!(harness.inner.lookup.get(), previous_lookup);
    assert_eq!(ui.get_choices().row_count(), 1);
    poll(message("A", "53", "New reply edited"));
    assert_eq!(
        ui.get_choices().row_data(0).unwrap().label,
        "New reply edited"
    );
    ui.set_context(true);
    let mut withdrawn = message("A", "53", "");
    withdrawn.deleted = true;
    poll(withdrawn);
    assert!(!ui.get_context());
    assert_eq!(ui.get_panel(), "Search messages");
    assert_eq!(ui.get_value(), "New reply");
    assert_eq!(ui.get_choices().row_count(), 0);
}

fn scenario_read_timer_requires_stable_readability() {
    {
        let harness = Harness::new();
        let (_, session) = harness.loaded();
        // The context view can acknowledge the summary, never the hidden tail.
        let mut list = ConversationList::default();
        let mut summary = talk_api::MessageReference::default();
        summary.id = "1".into();
        summary.conversation_token = "A".into();
        let mut a = room("A", "Alpha room", 2);
        a.last_message = Some(summary);
        list.conversations = vec![a];
        {
            let mut core = session.borrow_mut();
            let refresh = core.begin_rooms_refresh().unwrap();
            core.finish_rooms(refresh.handle(), Ok::<_, Failure>(list));
            assert_eq!(core.timeline().last_id(), Some("2"));
        }
        harness.ui.set_context(true);
        let handle = harness
            .inner
            .submit_marker("A", ManualKind::Read)
            .expect("offline marker");
        assert_eq!(handle.message_id, "1");
    }

    let harness = Harness::new();
    let (rooms, mut messages) = loaded_room_values();
    messages[1].author_id = "bob".into();
    harness.install_loaded(GEN, "a", "alice", rooms, messages);
    harness.inner.state.borrow_mut().app.arm_test_read();
    harness.ui.invoke_focus_routing();
    harness
        .ui
        .window()
        .dispatch_event(WindowEvent::KeyPressed { text: "a".into() });
    let view = harness.inner.reading_view().expect("view");
    assert!(
        view.readable(),
        "synthetic reading view must be readable: {view:?}"
    );
    assert!(harness.ui.get_at_end());
    harness.inner.schedule_read();
    let first = harness
        .login()
        .test_markers()
        .timer()
        .expect("read timer armed");
    assert_eq!(first.delay(harness.inner.now()), READ_DELAY);
    assert!(harness.inner.timers.read.running());

    // Suppress the open chat's alert only while its tail is readable.
    let ui = &harness.ui;
    ui.set_desktop_services(true);
    let prefs = ui.global::<Preferences>();
    prefs.set_temporary(false);
    prefs.set_notifications(true);
    prefs.set_message_sound(true);
    let alert = Rc::new(Cell::new(None));
    let received = alert.clone();
    ui.on_alert(move |_, _, show| received.set(Some(show)));
    let tone = Rc::new(Cell::new(None));
    let played = tone.clone();
    ui.on_message_tone(move |play| played.set(Some(play)));
    let deliver = || {
        harness
            .inner
            .alert(GEN, true, vec![("A".into(), "2".into())]);
        (alert.take(), tone.take())
    };
    assert_eq!(deliver(), (None, None));

    // A real click into the composer is foreground evidence even before
    // typing. The keyboard may be the only way the user reads on mobile.
    ui.window().set_size(slint::LogicalSize::new(1100., 720.));
    let _ = ui.window().take_snapshot().unwrap();
    let position = slint::LogicalPosition::new(510., 684.);
    let button = slint::platform::PointerEventButton::Left;
    ui.window()
        .dispatch_event(WindowEvent::PointerPressed { position, button });
    ui.window()
        .dispatch_event(WindowEvent::PointerReleased { position, button });
    harness.advance(Duration::from_millis(1));
    assert!(ui.get_composing());
    assert!(
        ui.get_reading_focus() && harness.inner.timers.read.running(),
        "clicking the editor stopped the read timer"
    );

    // Focus loss cancels the pending read timer even for the same selection.
    harness.ui.invoke_forget_reading_focus();
    // Accessibility selection uses the direct route without a pointer or key.
    harness.ui.invoke_select_room("A".into());
    harness.advance(Duration::from_millis(1));
    assert!(!harness.ui.get_reading_focus());
    harness.inner.schedule_read();
    assert!(harness.login().test_markers().timer().is_none());
    assert!(!harness.inner.timers.read.running());

    // Regaining focus requires a fresh whole stable interval.
    harness.ui.invoke_focus_routing();
    harness
        .ui
        .window()
        .dispatch_event(WindowEvent::KeyPressed { text: "b".into() });
    assert!(harness.inner.reading_view().expect("view").readable());
    harness.inner.schedule_read();
    let next = harness
        .login()
        .test_markers()
        .timer()
        .expect("read timer rearmed");
    assert_ne!(first, next);
    assert_eq!(next.delay(harness.inner.now()), READ_DELAY);
    assert!(harness.inner.timers.read.running());

    // A modal panel cancels the read timer and closing it re-arms the full
    // stable interval through the panel publication path.
    harness.ui.invoke_activate(
        "1".into(),
        "link".into(),
        "https://example.test/modal".into(),
    );
    assert_eq!(harness.ui.get_panel().as_str(), "Open in browser?");
    assert_eq!(deliver(), (Some(true), Some(true)));
    assert!(harness.login().test_markers().timer().is_none());
    assert!(!harness.inner.timers.read.running());
    harness.ui.invoke_action("close".into());
    assert_eq!(harness.ui.get_panel().as_str(), "");
    assert!(harness.login().test_markers().timer().is_some());
    assert!(harness.inner.timers.read.running());

    // Transfer state is another visibility gate. Cancellation alone must
    // restart the whole interval, without an unrelated chat update.
    harness.ui.set_attaching(true);
    harness.advance(Duration::from_millis(1));
    assert!(harness.login().test_markers().timer().is_none());
    harness.ui.invoke_action("attach".into());
    harness.advance(Duration::from_millis(1));
    assert!(!harness.ui.get_attaching());
    assert!(harness.inner.timers.read.running());
    assert_eq!(
        harness
            .login()
            .test_markers()
            .timer()
            .unwrap()
            .delay(harness.inner.now()),
        READ_DELAY
    );

    // Background activation loss stops reading even for the same selection.
    harness
        .ui
        .window()
        .dispatch_event(WindowEvent::WindowActiveChanged(false));
    assert!(harness.ui.get_backgrounded());
    harness.inner.schedule_read();
    assert!(harness.login().test_markers().timer().is_none());
    assert!(!harness.inner.timers.read.running());
    harness
        .ui
        .window()
        .dispatch_event(WindowEvent::WindowActiveChanged(true));
    harness.ui.invoke_focus_routing();
    harness
        .ui
        .window()
        .dispatch_event(WindowEvent::KeyPressed { text: "c".into() });
    assert!(harness.inner.reading_view().expect("view").readable());
    harness.inner.schedule_read();
    assert!(harness.inner.timers.read.running());

    // Losing the window while typing must interrupt the read. Returning
    // to the same editor should restart it without another keypress.
    let ui = &harness.ui;
    ui.invoke_focus_composer();
    ui.window()
        .dispatch_event(WindowEvent::KeyPressed { text: "d".into() });
    harness.advance(Duration::from_millis(1));
    assert!(ui.get_reading_focus() && harness.inner.timers.read.running());
    ui.window()
        .dispatch_event(WindowEvent::WindowActiveChanged(false));
    harness.advance(Duration::from_millis(1));
    assert!(!ui.get_reading_focus() && !harness.inner.timers.read.running());
    ui.set_call_view(crate::CallView {
        live: true,
        ..Default::default()
    });
    assert_eq!(deliver(), (Some(true), Some(false)));
    ui.set_call_view(Default::default());
    assert_eq!(deliver(), (Some(true), Some(true)));
    ui.window()
        .dispatch_event(WindowEvent::WindowActiveChanged(true));
    harness.advance(Duration::from_millis(1));
    assert!(ui.get_composing());
    assert!(ui.get_reading_focus() && harness.inner.timers.read.running());
    assert_eq!(
        harness
            .login()
            .test_markers()
            .timer()
            .unwrap()
            .delay(harness.inner.now()),
        READ_DELAY
    );

    ui.invoke_focus_search();
    harness.advance(Duration::from_millis(1));
    ui.invoke_focus_composer();
    harness.advance(Duration::from_millis(1));
    assert!(!ui.get_reading_focus() && !harness.inner.timers.read.running());
}

fn scenario_scoped_recovery_panel() {
    let harness = Harness::new();
    let (scope_, _session) = harness.install_loaded(
        GEN,
        "a",
        "alice",
        vec![room("A", "Alpha", 0)],
        loaded_room_values().1,
    );
    seed_recovery(&harness, "failed overflow payload");
    harness.inner.publish_room();
    assert!(harness.ui.get_recovery_available());
    harness.ui.invoke_action("home".into());
    assert_eq!(harness.ui.get_dashboard().row_count(), 0);
    harness.inner.on_action("recover");
    assert_eq!(harness.ui.get_panel().as_str(), "Recovered messages");
    assert!(harness.ui.get_choices().row_count() >= 2);
    assert!(!harness.ui.get_panel_read_only());
    harness.inner.on_choose(0);
    assert_eq!(harness.ui.get_panel().as_str(), "");
    assert!(!harness.ui.get_panel_read_only());
    assert!(!harness.ui.get_recovery_available());
    assert_eq!(harness.ui.get_draft().as_str(), "failed overflow payload");
    assert!(
        harness
            .ui
            .get_dashboard()
            .row_data(0)
            .expect("restored draft")
            .draft
    );
    assert_eq!(harness.app().test_drafts().recovery_count(&scope_), 0);
    assert!(harness.ui.get_notice().as_str().contains("restored"));
    // Scoped recovery for the previous account is never shown after replacement.
    seed_recovery(&harness, "second overflow");
    harness.inner.publish_room();
    assert!(harness.ui.get_recovery_available());
    assert_eq!(harness.app().test_drafts().recovery_count(&scope_), 1);
    let p_b = profile(&[("b", "bob", "bob")], "b");
    harness
        .inner
        .replace(p_b, Some(account_session("b", "bob", "bob")));
    assert_eq!(harness.ui.get_panel().as_str(), "");
    assert_eq!(harness.ui.get_choices().row_count(), 0);
    assert!(!harness.ui.get_panel_read_only());
    assert!(!harness.ui.get_recovery_available());
    assert_eq!(harness.app().test_drafts().recovery_count(&scope_), 0);
    harness.inner.on_action("recover");
    assert_eq!(harness.ui.get_panel().as_str(), "");
}

fn seed_recovery(harness: &Harness, text: &str) {
    seed_recovery_in_room(harness, "A", text);
}

fn seed_recovery_in_room(harness: &Harness, token: &str, text: &str) {
    let mut state = harness.inner.state.borrow_mut();
    let authoring = state.app.test_authoring();
    let previous = authoring.room().map(str::to_owned);
    if previous.as_deref() != Some(token) {
        authoring.switch_conversation(&room(token, token, 0));
    }
    authoring.set_writable(true);
    authoring.set_text(text);
    let id = authoring.begin_send().expect("synthetic send").id;
    // Use the revoked-room path to save the payload separately from the draft.
    match authoring.recover_failed_send(id, &[token.to_owned()]) {
        Ok(talk_core::composer::RecoveryTarget::Recovery(_)) => {}
        other => panic!("expected exceptional recovery, got {other:?}"),
    }
    if previous.as_deref() != Some(token) {
        if let Some(previous) = &previous {
            authoring.switch_conversation(&room(previous, previous, 0));
        } else {
            authoring.switch_room(None);
        }
        authoring.set_writable(previous.is_some());
    }
}

fn scenario_finish_is_idempotent_after_drain() {
    let harness = Harness::new();
    let (_scope, _session) = harness.loaded();
    let done_count = Rc::new(Cell::new(0));
    let first = done_count.clone();
    harness
        .inner
        .finish(Box::new(move || first.set(first.get() + 1)));
    assert_eq!(
        done_count.get(),
        0,
        "finish acknowledgement is asynchronous"
    );
    assert!(!harness.ui.get_writable());
    assert_eq!(harness.ui.get_messages().row_count(), 0);
    assert!(harness.inner.state.borrow().closing);
    assert!(harness.app().test_retiring().is_some());
    let second = done_count.clone();
    harness
        .inner
        .finish(Box::new(move || second.set(second.get() + 1)));
    assert_eq!(done_count.get(), 0);
    harness
        .inner
        .on_driver_event(DriverEvent::Drained { generation: GEN });
    assert_eq!(done_count.get(), 0, "Drained schedules asynchronous done");
    mock_elapsed_time(std::time::Duration::from_millis(1));
    assert_eq!(done_count.get(), 1);
    harness
        .inner
        .on_driver_event(DriverEvent::Drained { generation: GEN });
    mock_elapsed_time(std::time::Duration::from_millis(1));
    assert_eq!(done_count.get(), 1);
    assert!(harness.app().test_retiring().is_none());
}

fn scenario_link_and_row_action_gating() {
    let harness = Harness::new();
    let (_scope, session) = harness.loaded();
    assert!(harness.ui.get_writable());
    harness.ui.invoke_activate(
        "1".into(),
        "link".into(),
        "https://example.test/alpha".into(),
    );
    assert_eq!(harness.ui.get_panel().as_str(), "Open in browser?");
    assert!(harness.browser_urls.borrow().is_empty());
    assert!(!harness.ui.get_panel_read_only());
    // Opening panel is cleared before/on a selection switch; no leak.
    harness.ui.invoke_select_room("B".into());
    assert_eq!(harness.ui.get_active().as_str(), "B");
    assert_eq!(harness.ui.get_panel().as_str(), "");
    // Returning to warm A keeps row actions blocked until fresh revalidation.
    harness.ui.invoke_select_room("A".into());
    assert_eq!(harness.ui.get_active().as_str(), "A");
    assert_eq!(harness.ui.get_messages().row_count(), 2);
    assert!(!harness.ui.get_writable());
    harness.ui.invoke_activate(
        "1".into(),
        "link".into(),
        "https://example.test/warm".into(),
    );
    harness
        .ui
        .invoke_activate("1".into(), "reply".into(), "".into());
    harness.inner.on_message_action("1");
    assert_eq!(harness.ui.get_panel().as_str(), "");
    assert!(harness.browser_urls.borrow().is_empty());
    assert_eq!(harness.ui.get_replying().as_str(), "");

    let effect = session
        .borrow_mut()
        .request_history()
        .expect("synthetic revalidation after refusal");
    let handle = effect.handle().clone();
    let mut page = MessagePage::default();
    page.messages = loaded_room_values().1;
    page.last_given_message_id = Some("2".to_owned());
    let Completion::Applied(update) = session
        .borrow_mut()
        .finish_page(&handle, Ok::<_, Failure>(page))
    else {
        panic!("history applies");
    };
    harness
        .inner
        .apply_update(GEN, update, Some(RequestKind::History));
    assert!(harness.ui.get_writable());
    harness.ui.invoke_activate(
        "1".into(),
        "link".into(),
        "https://example.test/alpha".into(),
    );
    assert_eq!(harness.ui.get_panel().as_str(), "Open in browser?");
    // Editing the live row invalidates its open link confirmation panel.
    let effect = session
        .borrow_mut()
        .request_history()
        .expect("synthetic history edit");
    let handle = effect.handle().clone();
    let mut edited = loaded_room_values().1;
    edited[0].text = "edited one".to_owned();
    let mut page = MessagePage::default();
    page.messages = edited;
    page.last_given_message_id = Some("2".to_owned());
    let Completion::Applied(update) = session
        .borrow_mut()
        .finish_page(&handle, Ok::<_, Failure>(page))
    else {
        panic!("edited history applies");
    };
    harness
        .inner
        .apply_update(GEN, update, Some(RequestKind::History));
    assert_eq!(harness.ui.get_panel().as_str(), "");

    harness.inner.on_activate("2", "reply", "");
    assert!(harness.ui.get_replying().contains("two"));
    // An open confirmation cannot survive a role or destination policy change.
    harness
        .inner
        .confirm("A", "Send attachment?", "synthetic", "Send", |_| {
            panic!("stale confirmation ran")
        });
    // Fresh read-only rooms retain safe link confirmation, but never reply/send.
    let mut rooms = loaded_room_values().0;
    rooms[0].read_only_state = 1;
    rooms[0].participant_type = "3".into();
    rooms[0].has_password = true;
    let refresh_rooms = |rooms| {
        let effect = session.borrow_mut().begin_rooms_refresh().unwrap();
        let mut list = ConversationList::default();
        list.conversations = rooms;
        let Completion::Applied(update) = session
            .borrow_mut()
            .finish_rooms(effect.handle(), Ok::<_, Failure>(list))
        else {
            panic!("rooms refresh applies");
        };
        harness
            .inner
            .apply_update(GEN, update, Some(RequestKind::Rooms));
    };
    let destination = harness.app().destination("A");
    let mut receipts = loaded_room_values().0;
    receipts[0].last_common_read_message_id = "3".into();
    receipts[0].last_activity = Some(30);
    receipts[0].is_favorite = !receipts[0].is_favorite;
    receipts[0].is_archived = !receipts[0].is_archived;
    receipts[0].notification_level = talk_api::NotificationLevel::from_wire(2);
    refresh_rooms(receipts);
    assert!(destination.current(&harness.login()));
    assert_eq!(harness.ui.get_panel().as_str(), "Send attachment?");
    refresh_rooms(rooms);
    harness.ui.invoke_choose(0);
    assert!(harness.ui.get_panel().is_empty());
    assert!(!harness.ui.get_writable());
    assert_eq!(harness.ui.get_active().as_str(), "A");
    harness.ui.invoke_activate(
        "1".into(),
        "link".into(),
        "https://example.test/readonly".into(),
    );
    assert_eq!(harness.ui.get_panel().as_str(), "Open in browser?");
    harness
        .ui
        .invoke_activate("1".into(), "reply".into(), "".into());
    assert_eq!(harness.ui.get_replying().as_str(), "");
    harness.ui.invoke_choose(0);
    assert_eq!(harness.ui.get_panel().as_str(), "");
    assert_eq!(
        harness.browser_urls.borrow().as_slice(),
        ["https://example.test/readonly"]
    );
    // Context view rejects row actions even when fresh and accessible.
    harness.ui.set_context(true);
    harness.ui.invoke_activate(
        "1".into(),
        "link".into(),
        "https://example.test/context".into(),
    );
    assert_eq!(harness.ui.get_panel().as_str(), "");
    assert_eq!(harness.browser_urls.borrow().len(), 1);
    let pending = harness.inner.lookup.get();
    harness.ui.invoke_action("latest".into());
    assert!(!harness.ui.get_context());
    assert_ne!(
        harness.inner.lookup.get(),
        pending,
        "ignore a delayed quote"
    );

    // A hidden reply must reflect edits made while posting was disabled.
    let update = session
        .borrow_mut()
        .patch_message(message("A", "2", "revised"))
        .unwrap();
    harness
        .inner
        .apply_update(GEN, update, Some(RequestKind::Poll));
    refresh_rooms(loaded_room_values().0);
    assert!(
        !destination.current(&harness.login()),
        "old confirmation revived"
    );
    assert!(harness.app().destination("A").current(&harness.login()));
    assert!(harness.ui.get_writable());
    assert!(harness.ui.get_replying().contains("revised"));
}

fn scenario_recovery_preserves_newer_edits() {
    let harness = Harness::new();
    let (scope, _session) = harness.loaded();
    seed_recovery(&harness, "same payload");
    seed_recovery(&harness, "same payload");
    assert_eq!(harness.app().test_drafts().recovery_count(&scope), 2);
    harness.inner.on_action("recover");
    assert_eq!(harness.ui.get_panel().as_str(), "Recovered messages");
    assert_eq!(harness.ui.get_choices().row_count(), 3);
    assert!(
        harness
            .ui
            .get_choices()
            .row_data(0)
            .expect("choice")
            .hint
            .contains("From conversation A")
    );
    // The draft changes after opening: restore merges above it, never overwrites.
    harness.ui.set_draft("fresh newer".into());
    harness.inner.on_choose(0);
    assert_eq!(harness.ui.get_panel().as_str(), "");
    assert_eq!(harness.ui.get_draft().as_str(), "same payload\nfresh newer");
    assert_eq!(harness.app().test_drafts().recovery_count(&scope), 1);
    assert!(harness.ui.get_notice().as_str().contains("restored"));
    harness.inner.on_action("recover");
    assert_eq!(harness.ui.get_choices().row_count(), 2);
    harness.inner.on_choose(0);
    assert_eq!(
        harness.ui.get_draft().as_str(),
        "same payload\nsame payload\nfresh newer"
    );
    assert_eq!(harness.app().test_drafts().recovery_count(&scope), 0);

    // A stale choice whose exact entry vanished cannot restore anything or
    // overwrite current unsynced UI draft text.
    seed_recovery(&harness, "stale payload");
    harness.inner.on_action("recover");
    assert_eq!(harness.ui.get_choices().row_count(), 2);
    harness.ui.set_draft("ui newer unsynced".into());
    {
        let mut state = harness.inner.state.borrow_mut();
        let id = state.app.test_drafts().recoveries(&scope)[0].id;
        let authoring = state.app.test_authoring();
        assert_eq!(
            authoring.restore_recovery(&scope, id, "A"),
            Ok(talk_core::composer::RecoveryTarget::Active)
        );
    }
    harness.inner.on_choose(0);
    assert_eq!(harness.ui.get_panel().as_str(), "");
    assert_eq!(harness.ui.get_draft().as_str(), "ui newer unsynced");
    assert!(
        harness
            .ui
            .get_notice()
            .as_str()
            .contains("Could not restore")
    );
    assert_eq!(harness.app().test_drafts().recovery_count(&scope), 0);

    // The draft budget includes membership. Fill it there so each text fits
    // separately but merging fails, without laying out 4 MiB in the editor.
    let harness = Harness::new();
    let (mut rooms, messages) = loaded_room_values();
    rooms[0].attendee_id = "1".repeat(talk_core::composer::DRAFT_BUDGET - 1024);
    let (scope, _) = harness.install_loaded(GEN, "a", "alice", rooms, messages);
    let pending = "p".repeat(600);
    let newer = "n".repeat(600);
    seed_recovery(&harness, &pending);
    harness.inner.on_action("recover");
    harness.ui.set_draft(newer.as_str().into());
    harness.inner.on_choose(0);
    assert_eq!(harness.ui.get_panel().as_str(), "Unsent message");
    assert!(harness.ui.get_multiline());
    assert!(harness.ui.get_panel_read_only());
    assert!(harness.ui.get_recovery_available());
    assert_eq!(harness.ui.get_value().as_str(), pending);
    assert_eq!(harness.ui.get_draft().as_str(), newer);
    assert_eq!(harness.draft().text, newer);
    assert_eq!(harness.app().test_drafts().recovery_count(&scope), 1);
    harness.ui.invoke_action("close".into());
    assert_eq!(harness.ui.get_panel().as_str(), "");
    assert!(!harness.ui.get_panel_read_only());
}

fn scenario_revoked_room_recovery_and_scope_notice() {
    let harness = Harness::new();
    let (scope, session) = harness.install_loaded_room(
        GEN,
        "a",
        "alice",
        loaded_room_values().0,
        "B",
        vec![
            message("B", "1", "quote-SENTINEL"),
            message("B", "2", "two"),
        ],
    );
    assert_eq!(harness.ui.get_active().as_str(), "B");
    let send_id = {
        let mut state = harness.inner.state.borrow_mut();
        let authoring = state.app.test_authoring();
        authoring.set_writable(true);
        authoring.set_text("pending X");
        let request = authoring.begin_send().expect("synthetic send");
        let id = request.id;
        let _started = session.borrow_mut().send(request).expect("core send");
        id
    };
    {
        let mut state = harness.inner.state.borrow_mut();
        let authoring = state.app.test_authoring();
        authoring.set_text("newer Y");
        authoring.set_silent(true);
        assert!(authoring.set_reply(Some(talk_core::composer::Reply {
            message_id: "1".to_owned(),
        })));
    }
    harness.inner.publish_room();
    assert_eq!(harness.ui.get_draft().as_str(), "newer Y");
    assert!(harness.ui.get_replying().as_str().contains("SENTINEL"));
    let handle = session
        .borrow_mut()
        .request_poll()
        .expect("poll effect for revoke")
        .handle()
        .clone();
    harness
        .inner
        .on_driver_event(DriverEvent::Delivery(Delivery {
            handle,
            result: Err(Failure::Http(403)),
        }));
    assert_eq!(harness.ui.get_active().as_str(), "");
    assert_eq!(harness.ui.get_draft().as_str(), "");
    assert_eq!(harness.ui.get_messages().row_count(), 0);
    assert_eq!(harness.ui.get_replying().as_str(), "");
    assert!(!harness.ui.get_writable());
    assert_eq!(harness.ui.get_panel().as_str(), "Recovered messages");
    assert_eq!(harness.ui.get_choices().row_count(), 3);
    assert!(harness.login().test_wake().is_none());
    assert!(!harness.inner.timers.poll.running());
    let recoveries = harness.app().test_drafts().recoveries(&scope);
    assert_eq!(recoveries.len(), 2);
    assert_eq!(recoveries[0].room, "B");
    assert_eq!(
        harness
            .app()
            .test_drafts()
            .recovery_text(&scope, recoveries[0].id),
        Some("pending X")
    );
    let combined = format!(
        "{:?} {:?}",
        harness.app().test_drafts(),
        harness.ui.get_draft()
    );
    assert!(!combined.contains("SENTINEL"), "quote leaked: {combined}");
    let _ = send_id;

    // Choosing with no destination opens a neutral multiline view; it does
    // not consume the recovery entry or touch any room composer.
    harness.inner.on_choose(0);
    assert_eq!(harness.ui.get_panel().as_str(), "Unsent message");
    assert!(harness.ui.get_multiline());
    assert!(harness.ui.get_panel_read_only());
    assert!(harness.ui.get_recovery_available());
    assert_eq!(harness.ui.get_value().as_str(), "pending X");
    assert_eq!(harness.ui.get_draft().as_str(), "");
    assert_eq!(harness.app().test_drafts().recovery_count(&scope), 2);
    harness.ui.invoke_action("close".into());
    assert_eq!(harness.ui.get_panel().as_str(), "");
    harness.ui.invoke_action("recover".into());
    assert_eq!(harness.ui.get_panel().as_str(), "Recovered messages");
    harness.inner.on_choose(1);
    assert_eq!(harness.ui.get_panel().as_str(), "Preserved draft");
    assert_eq!(harness.ui.get_value().as_str(), "newer Y");
    harness.ui.invoke_choose(0);
    assert_eq!(harness.ui.get_panel().as_str(), "Discard recovered text?");
    assert_eq!(harness.app().test_drafts().recovery_count(&scope), 2);
    harness.ui.invoke_choose(0);
    let state = harness.inner.state.borrow();
    assert_eq!(state.app.test_drafts().recovery_count(&scope), 1);
    assert_eq!(
        state
            .app
            .test_drafts()
            .recovery_text(&scope, recoveries[0].id),
        Some("pending X")
    );
    drop(state);

    // Inactive overflow for B while A is active is exposed across rooms and
    // opens neutrally without modifying A's composer.
    let harness = Harness::new();
    let (scope, _session) = harness.loaded();
    seed_recovery_in_room(&harness, "B", "inactive B payload");
    harness.inner.publish_room();
    assert_eq!(harness.ui.get_active().as_str(), "A");
    assert_eq!(harness.ui.get_draft().as_str(), "");
    harness.inner.on_action("recover");
    assert_eq!(harness.ui.get_panel().as_str(), "Recovered messages");
    assert_eq!(harness.ui.get_choices().row_count(), 2);
    assert!(
        harness
            .ui
            .get_choices()
            .row_data(0)
            .expect("choice")
            .hint
            .contains("From conversation B")
    );
    harness.inner.on_choose(0);
    assert_eq!(harness.ui.get_panel().as_str(), "Unsent message");
    assert!(harness.ui.get_panel_read_only());
    assert!(harness.ui.get_recovery_available());
    assert_eq!(harness.ui.get_value().as_str(), "inactive B payload");
    assert_eq!(harness.ui.get_draft().as_str(), "");
    assert_eq!(harness.ui.get_active().as_str(), "A");
    assert_eq!(harness.app().test_drafts().recovery_count(&scope), 1);
    assert_eq!(harness.draft().text, "");
    harness.ui.invoke_action("close".into());

    // Notify returning the same scope, never the replacement account.
    let harness = Harness::new();
    let (scope_a, _session) = harness.loaded();
    seed_recovery(&harness, "returning payload");
    let p_both = profile(&[("a", "alice", "alice"), ("b", "bob", "bob")], "b");
    harness
        .inner
        .replace(p_both.clone(), Some(account_session("b", "bob", "bob")));
    harness
        .inner
        .on_driver_event(DriverEvent::Drained { generation: GEN });
    let gen_b = harness.login().generation;
    assert!(gen_b > GEN);
    assert!(!harness.ui.get_notice().as_str().contains("Preserved"));
    assert_eq!(harness.app().test_drafts().recovery_count(&scope_a), 1);
    harness.inner.replace(
        {
            let mut p = p_both;
            p.app.last_active_account_id = "a".into();
            p
        },
        Some(account_session("a", "alice", "alice")),
    );
    harness
        .inner
        .on_driver_event(DriverEvent::Drained { generation: gen_b });
    assert!(harness.login().generation > gen_b);
    assert!(
        harness
            .ui
            .get_notice()
            .as_str()
            .contains("Preserved unsent text")
    );
    assert!(
        harness
            .ui
            .get_notice()
            .as_str()
            .contains("Recovered messages")
    );
    assert_eq!(harness.app().test_drafts().recovery_count(&scope_a), 1);
}

fn scenario_preedit_defer_and_forced_clear() {
    let harness = Harness::new();
    let (scope, session) = harness.loaded();
    let send_id = {
        let mut state = harness.inner.state.borrow_mut();
        let authoring = state.app.test_authoring();
        authoring.set_writable(true);
        authoring.set_text("failed preedit");
        authoring.begin_send().expect("synthetic send").id
    };
    {
        let mut state = harness.inner.state.borrow_mut();
        state.app.test_authoring().set_text("committed newer");
    }
    harness.inner.publish_room();
    assert_eq!(harness.ui.get_draft().as_str(), "committed newer");
    harness.inner.test_preedit.set(Some(true));
    let mut update = Update::default();
    update.settled_sends.push(SendSettlement {
        id: send_id,
        outcome: SendOutcome::Failed,
    });
    harness
        .inner
        .apply_update(GEN, update, Some(RequestKind::Send));
    assert_eq!(harness.ui.get_draft().as_str(), "committed newer");
    assert_eq!(harness.draft().text, "committed newer");
    assert_eq!(harness.app().test_drafts().recovery_count(&scope), 1);
    assert_eq!(harness.app().test_drafts().recoveries(&scope)[0].room, "A");
    assert!(harness.inner.state.borrow().deferred_composer);
    assert!(
        harness
            .ui
            .get_notice()
            .as_str()
            .contains("Send not confirmed")
    );
    harness.inner.test_preedit.set(None);
    harness.inner.on_mention_query();
    assert!(!harness.inner.state.borrow().deferred_composer);
    assert_eq!(harness.ui.get_draft().as_str(), "committed newer");

    // Voluntary selection is refused while composing; forced auth clears data.
    harness.inner.test_preedit.set(Some(true));
    harness.ui.set_draft("composition in progress".into());
    harness.ui.invoke_select_room("B".into());
    assert_eq!(harness.ui.get_active().as_str(), "A");
    assert_eq!(session.borrow().active_room(), Some("A"));
    assert!(
        harness
            .ui
            .get_notice()
            .as_str()
            .contains("Finish composing")
    );
    harness.inner.test_preedit.set(None);

    harness.ui.set_draft("committed secret".into());
    let _ = harness.inner.sync_draft_from_ui(&harness.ui);
    harness.inner.test_preedit.set(Some(true));
    // Slint keeps preedit in a separate property. draft contains only
    // committed text, including commits newer than the last sync.
    harness
        .ui
        .set_draft("committed secret + newest commit".into());
    harness.inner.on_driver_event(DriverEvent::Capabilities {
        generation: GEN,
        result: Err(Failure::Http(401)),
    });
    let preferences = harness.ui.global::<Preferences>();
    assert!(preferences.get_rejected());
    assert!(preferences.get_open());
    assert_eq!(harness.ui.get_active().as_str(), "");
    assert_eq!(harness.ui.get_draft().as_str(), "");
    assert_eq!(harness.ui.get_messages().row_count(), 0);
    assert!(!harness.ui.get_writable());
    harness.inner.test_preedit.set(None);
    {
        let mut state = harness.inner.state.borrow_mut();
        let _ = state.app.test_authoring().sign_in(scope.clone());
        let _ = state
            .app
            .test_authoring()
            .switch_conversation(&room("A", "Alpha", 0));
        assert_eq!(state.app.draft().text, "committed secret + newest commit");
    }

    // A disabled editor may still contain newer text that did not fit in core.
    let harness = Harness::new();
    let (_scope, session) = harness.loaded();
    let send_id = {
        let mut state = harness.inner.state.borrow_mut();
        let author = state.app.test_authoring();
        author.set_text("failed before refresh");
        author.begin_send().unwrap().id
    };
    harness
        .ui
        .set_draft("x".repeat(talk_core::composer::DRAFT_BUDGET + 1).into());
    assert!(!harness.inner.sync_draft_from_ui(&harness.ui));
    session.borrow_mut().clear_capabilities();
    harness.inner.publish_room();
    assert!(!harness.ui.get_writable());
    let mut update = Update::default();
    update.settled_sends.push(SendSettlement {
        id: send_id,
        outcome: SendOutcome::Failed,
    });
    harness
        .inner
        .apply_update(GEN, update, Some(RequestKind::Send));
    session.borrow_mut().set_capabilities(capabilities());
    harness.inner.publish_room();
    harness.ui.set_draft("trimmed".into());
    assert!(harness.inner.sync_draft_from_ui(&harness.ui));
    let app = harness.app();
    assert_eq!(app.draft().text, "trimmed");
    let stored = app.recoveries();
    assert_eq!(stored.len(), 1);
    assert_eq!(
        app.recovery(stored[0].id).unwrap().1,
        "failed before refresh"
    );
    drop(app);

    // Selection restore is kept across a preedit publish and applied only after
    // composition ends and committed text is synced.
    let harness = Harness::new();
    let (_scope, _session) = harness.loaded();
    {
        let mut state = harness.inner.state.borrow_mut();
        state.app.test_authoring().set_text("restore me");
        state.restore_selection = true;
    }
    harness.ui.set_draft("committed while preedit".into());
    harness.inner.test_preedit.set(Some(true));
    harness.inner.publish_room();
    assert!(harness.inner.state.borrow().restore_selection);
    assert_eq!(harness.ui.get_draft().as_str(), "committed while preedit");
    harness.inner.test_preedit.set(None);
    harness.ui.invoke_mention_query();
    assert!(!harness.inner.state.borrow().restore_selection);
    assert_eq!(harness.ui.get_draft().as_str(), "committed while preedit");
    assert_eq!(harness.draft().text, "committed while preedit");
}

fn scenario_finish_without_ui_and_stale_generation() {
    {
        let harness = Harness::new();
        let (_scope, _session) = harness.loaded();
        let Harness {
            ui,
            inner,
            runtime: _runtime,
            browser_urls: _browser_urls,
            notice: _notice,
        } = harness;
        drop(ui);
        let done_count = Rc::new(Cell::new(0));
        let first = done_count.clone();
        inner.finish(Box::new(move || first.set(first.get() + 1)));
        assert_eq!(done_count.get(), 0);
        assert!(inner.state.borrow().closing);
        assert!(inner.state.borrow().app.login().is_none());
        assert!(inner.state.borrow().app.test_retiring().is_some());
        // Synchronous fallback Drained callback only schedules the async timer.
        inner.on_driver_event(DriverEvent::Drained { generation: GEN });
        assert_eq!(done_count.get(), 0);
        mock_elapsed_time(std::time::Duration::from_millis(1));
        assert_eq!(done_count.get(), 1);
        assert!(inner.state.borrow().app.test_retiring().is_none());
        let second = done_count.clone();
        inner.finish(Box::new(move || second.set(second.get() + 1)));
        inner.on_driver_event(DriverEvent::Drained { generation: GEN });
        mock_elapsed_time(std::time::Duration::from_millis(1));
        assert_eq!(done_count.get(), 1);
    }
    {
        let harness = Harness::new();
        let (_scope, _session) = harness.loaded();
        let before = harness.draft().text.clone();
        harness.ui.set_draft("unsynced ui".into());
        harness.inner.reject_login(GEN + 1);
        assert!(!harness.ui.global::<Preferences>().get_rejected());
        assert_eq!(
            harness.app().login().map(|login| login.generation),
            Some(GEN)
        );
        assert_eq!(harness.draft().text, before);
        assert_eq!(harness.ui.get_draft().as_str(), "unsynced ui");
        harness.inner.on_driver_event(DriverEvent::Capabilities {
            generation: GEN + 1,
            result: Err(Failure::Http(401)),
        });
        harness.inner.on_driver_event(DriverEvent::Capabilities {
            generation: GEN + 1,
            result: Err(Failure::Http(500)),
        });
        assert!(!harness.ui.global::<Preferences>().get_rejected());
        assert_eq!(
            harness.app().login().map(|login| login.generation),
            Some(GEN)
        );
        assert!(harness.ui.get_notice().as_str().is_empty());
    }
}

fn scenario_hidden_active_refresh_auto_select_folder_and_viewport() {
    let harness = Harness::new();
    let (_scope, session) = harness.loaded();
    // Hidden active room under an active filter: a Rooms snapshot that does not
    // change visible rows still refreshes header, permission/writable, total
    // and Seen without resetting the live model.
    harness.ui.set_query("Beta".into());
    harness.ui.invoke_filter_changed();
    assert_eq!(harness.ui.get_rooms().row_count(), 1);
    let model_before = harness.ui.get_rooms();
    let mut rooms = loaded_room_values().0;
    rooms[0].description = "Updated alpha".to_owned();
    rooms[0].unread_message_count = 7;
    rooms[0].read_only_state = 1;
    let effect = session
        .borrow_mut()
        .begin_rooms_refresh()
        .expect("rooms refresh");
    let handle = effect.handle().clone();
    let mut list = ConversationList::default();
    list.conversations = rooms;
    let Completion::Applied(update) = session
        .borrow_mut()
        .finish_rooms(&handle, Ok::<_, Failure>(list))
    else {
        panic!("updated rooms apply");
    };
    assert!(
        update.rooms.is_empty(),
        "hidden active change has no visible delta"
    );
    harness
        .inner
        .apply_update(GEN, update, Some(RequestKind::Rooms));
    assert_eq!(harness.ui.get_active().as_str(), "A");
    assert_eq!(harness.ui.get_subtitle().as_str(), "Updated alpha");
    assert_eq!(harness.ui.get_unread_total(), 8);
    assert!(!harness.ui.get_writable());
    assert!(harness.ui.get_room_view().editor_hint.contains("read-only"));
    assert_eq!(harness.ui.get_rooms(), model_before);
    assert_eq!(harness.ui.get_rooms().row_count(), 1);
    // Older success with an empty row delta still refreshes chrome but keeps
    // the model handle (no reset for identical data).
    harness.ui.set_filter_index(0);
    harness.ui.set_query("".into());
    harness.ui.invoke_filter_changed();
    let rooms_handle = harness.ui.get_rooms();
    let messages_handle = harness.ui.get_messages();
    harness
        .inner
        .apply_update(GEN, Update::default(), Some(RequestKind::Older));
    assert_eq!(harness.ui.get_rooms(), rooms_handle);
    assert_eq!(harness.ui.get_messages(), messages_handle);

    // Edited Preferences.folder_draft survives unrelated Talk changes.
    let preferences = harness.ui.global::<Preferences>();
    assert!(preferences.get_has_folder());
    assert_eq!(preferences.get_folder().as_str(), "/Talk");
    preferences.set_folder_draft("Edited folder".into());
    harness
        .inner
        .save_setting("read_status_privacy", "0".into());
    assert_eq!(preferences.get_folder().as_str(), "/Talk");
    assert_eq!(preferences.get_folder_draft().as_str(), "Edited folder");
    let published = harness.inner.publications.get();
    harness
        .inner
        .apply_update(GEN, Update::default(), Some(RequestKind::Poll));
    assert_eq!(preferences.get_folder_draft().as_str(), "Edited folder");

    assert_eq!(harness.inner.publications.get(), published);

    let harness = Harness::new();
    let (_, session) = harness.loaded();
    harness.inner.on_activate("1", "reply", "");
    assert!(!harness.ui.get_replying().is_empty());
    let published = harness.inner.publications.get();
    harness.ui.set_draft("editing".into());
    for receipts_only in [false, true] {
        let handle = session
            .borrow_mut()
            .request_poll()
            .unwrap()
            .handle()
            .clone();
        let mut page = MessagePage::default();
        if receipts_only {
            page.not_modified = true;
            page.last_common_read_message_id = Some("3".into());
        } else {
            page.messages = vec![message("A", "3", "three")];
            page.last_given_message_id = Some("3".into());
        }
        harness
            .inner
            .on_driver_event(DriverEvent::Delivery(Delivery {
                handle,
                result: Ok(crate::driver::Payload::Page(page)),
            }));
        assert_eq!(
            harness.ui.get_seen_id().as_str(),
            if receipts_only { "3" } else { "2" }
        );
        assert_eq!(harness.ui.get_draft().as_str(), "editing");
        let state = harness.inner.state.borrow();
        assert!(state.app.draft().text.is_empty());
        assert_eq!(harness.inner.publications.get(), published);
    }
    let update = session
        .borrow_mut()
        .patch_message(message("A", "1", "revised"))
        .unwrap();
    harness
        .inner
        .apply_update(GEN, update, Some(RequestKind::Poll));
    assert!(harness.ui.get_replying().contains("revised"));
    assert_eq!(harness.ui.get_draft().as_str(), "editing");
    // A hidden edit can invalidate a search result without changing any live row.
    harness.ui.set_context(true);
    let mut results = super::commands::Menu::new("Results");
    results.panel.results = true;
    results.show(&harness.inner);
    let mut edit = message("A", "5", "");
    edit.system_message = true;
    edit.system_message_type = "message_edited".into();
    let mut parent = talk_api::MessageReference::default();
    parent.id = "4".into();
    parent.text = "changed".into();
    edit.parent = Some(Box::new(parent));
    let mut page = MessagePage::default();
    page.messages.push(edit);
    let handle = session
        .borrow_mut()
        .request_poll()
        .unwrap()
        .handle()
        .clone();
    harness
        .inner
        .on_driver_event(DriverEvent::Delivery(Delivery {
            handle,
            result: Ok(crate::driver::Payload::Page(page)),
        }));
    assert!(!harness.ui.get_context());
    assert!(harness.ui.get_panel().is_empty());
    assert_eq!(harness.ui.get_messages().row_count(), 3);

    // Initial auto-selection is deferred when the first query hides everything
    // and resumes once the filter reveals eligible rooms.
    let harness = Harness::new();
    let (_scope, session) = harness.install_unselected(GEN, "a", "alice", loaded_room_values().0);
    assert_eq!(harness.ui.get_active().as_str(), "");
    harness.ui.set_query("zzz".into());
    harness.ui.invoke_filter_changed();
    assert!(session.borrow().rooms().visible_tokens().is_empty());
    harness
        .inner
        .apply_update(GEN, Update::default(), Some(RequestKind::Rooms));
    assert!(session.borrow().active_room().is_none());
    harness.ui.set_query("Alpha".into());
    harness.ui.invoke_filter_changed();
    assert_eq!(harness.ui.get_active().as_str(), "A");
    assert_eq!(session.borrow().active_room(), Some("A"));

    // A sidebar candidate collected before automatic selection cannot be
    // rendered from the newly active timeline, even for a generic alert.
    harness.ui.hide().unwrap();
    harness.ui.set_desktop_services(true);
    let prefs = harness.ui.global::<Preferences>();
    prefs.set_temporary(false);
    prefs.set_notifications(true);
    let count = Rc::new(Cell::new(0));
    let calls = count.clone();
    harness
        .ui
        .on_alert(move |_, _, _| calls.set(calls.get() + 1));
    for preview in [false, true] {
        prefs.set_previews(preview);
        harness
            .inner
            .alert(GEN, false, vec![("A".into(), "1".into())]);
    }
    assert_eq!(count.get(), 0);

    // Cold selection cancels stale viewport settle work before replacing rows.
    let harness = Harness::new();
    let (_scope, _session) = harness.loaded();
    let _ = harness
        .inner
        .viewport
        .restore(crate::viewport::Target::Bottom);
    assert!(harness.inner.viewport.pending());
    harness.ui.invoke_select_room("B".into());
    assert_eq!(harness.ui.get_active().as_str(), "B");
    assert!(!harness.inner.viewport.pending());
}

fn arm_read_timer(harness: &Harness) {
    harness.inner.state.borrow_mut().app.arm_test_read();
    harness.ui.invoke_focus_routing();
    harness
        .ui
        .window()
        .dispatch_event(WindowEvent::KeyPressed { text: "a".into() });
    assert!(harness.inner.reading_view().expect("view").readable());
    harness.inner.schedule_read();
    assert!(harness.inner.timers.read.running());
}

fn scenario_capability_refresh_privacy_and_send_403() {
    {
        let harness = Harness::new();
        let (_scope, session) = harness.loaded();
        harness.ui.set_draft("draft A".into());
        harness.ui.invoke_restore_draft_selection(1, 5);
        harness.ui.set_silent(true);
        let _ = harness.inner.sync_draft_from_ui(&harness.ui);
        harness.inner.publish_room();
        let preferences = harness.ui.global::<Preferences>();
        preferences.set_folder_draft("Edited folder".into());
        arm_read_timer(&harness);
        let height = harness.ui.get_timeline_visible_height();
        assert!(height > 0.0);

        harness.ui.invoke_action("refresh".into());
        assert_eq!(harness.ui.get_timeline_visible_height(), height);
        assert!(harness.ui.get_warm_draft_preview());
        assert!(session.borrow().capabilities().is_none());
        assert!(!harness.ui.get_writable());
        assert!(harness.ui.get_room_view().retry_settings);
        assert!(!harness.ui.get_silent_available());
        assert_eq!(harness.ui.get_seen_id().as_str(), "");
        assert!(!harness.inner.timers.read.running());
        assert_eq!(harness.ui.get_draft().as_str(), "draft A");
        assert_eq!((harness.ui.get_anchor(), harness.ui.get_cursor()), (1, 5));
        assert!(harness.ui.get_silent());
        assert!(!preferences.get_has_receipts());
        assert!(!preferences.get_has_folder());
        assert_eq!(preferences.get_folder_draft().as_str(), "Edited folder");
        assert_eq!(preferences.get_folder().as_str(), "/Talk");
        assert!(harness.ui.get_notice().as_str().contains("Could not load"));
        assert!(!harness.ui.get_recovery_available());
        assert!(!harness.ui.get_panel_read_only());

        let mut recovered = capabilities();
        recovered.chat.read_privacy = true;
        harness.inner.on_driver_event(DriverEvent::Capabilities {
            generation: GEN,
            result: Ok(Box::new(recovered)),
        });
        assert!(session.borrow().writable() && harness.ui.get_writable());
        assert!(!harness.ui.get_room_view().retry_settings);
        assert_eq!(harness.ui.get_timeline_visible_height(), height);
        assert!(harness.ui.get_silent_available() && harness.ui.get_silent());
        assert_eq!(harness.ui.get_seen_id().as_str(), "");
        assert!(preferences.get_has_receipts() && !preferences.get_receipts());
        assert_eq!(harness.ui.get_draft().as_str(), "draft A");
        assert_eq!((harness.ui.get_anchor(), harness.ui.get_cursor()), (1, 5));
        assert!(harness.inner.timers.read.running());
        assert_eq!(
            harness
                .login()
                .test_markers()
                .timer()
                .expect("timer")
                .delay(harness.inner.now()),
            READ_DELAY
        );

        // Forced pending -> failure -> success with changed capabilities.
        harness.ui.invoke_action("refresh".into());
        assert!(!harness.ui.get_writable());
        harness.inner.on_driver_event(DriverEvent::Capabilities {
            generation: GEN,
            result: Err(Failure::Http(503)),
        });
        assert!(!harness.ui.get_writable());
        assert!(harness.ui.get_notice().as_str().contains("Could not load"));
        assert!(!harness.inner.timers.read.running());
        let mut changed = capabilities();
        changed.features.remove("silent-send");
        assert!(!harness.ui.get_room_scope().avatars);
        changed.insert_feature("avatar");
        changed.chat.read_privacy = false;
        changed.chat.attachments_folder = "/New".to_owned();
        harness.inner.on_driver_event(DriverEvent::Capabilities {
            generation: GEN,
            result: Ok(Box::new(changed)),
        });
        assert!(harness.ui.get_writable() && !harness.ui.get_silent_available());
        assert!(harness.ui.get_room_scope().avatars);
        assert!(!harness.ui.get_silent());
        assert_eq!(harness.ui.get_seen_id().as_str(), "2");
        assert_eq!(preferences.get_folder().as_str(), "/New");
        assert_eq!(preferences.get_folder_draft().as_str(), "Edited folder");
        assert_eq!(harness.ui.get_draft().as_str(), "draft A");
        assert_eq!((harness.ui.get_anchor(), harness.ui.get_cursor()), (1, 5));
        assert!(harness.inner.timers.read.running());
        let _ = harness.inner.sync_draft_from_ui(&harness.ui);
        assert!(!harness.draft().silent);
    }

    {
        let harness = Harness::new();
        let (_scope, session) = harness.loaded();
        let send_handle = {
            let mut state = harness.inner.state.borrow_mut();
            let authoring = state.app.test_authoring();
            authoring.set_writable(true);
            authoring.set_text("send me");
            let request = authoring.begin_send().expect("send");
            session
                .borrow_mut()
                .send(request)
                .expect("send accepted")
                .effect
                .handle()
                .clone()
        };
        let denied = Failure::Http(403);
        let Completion::Applied(update) = session
            .borrow_mut()
            .finish_send(&send_handle, Err::<Message, Failure>(denied.clone()))
        else {
            panic!("send 403 update");
        };
        harness
            .inner
            .apply_update(GEN, update, Some(RequestKind::Send));
        assert_eq!(harness.ui.get_messages().row_count(), 2);
        assert_eq!(session.borrow().active_room(), Some("A"));
        assert_eq!(harness.ui.get_draft().as_str(), "send me");
        assert!(session.borrow().capabilities().is_none() && !harness.ui.get_writable());
        assert_eq!(harness.ui.get_seen_id().as_str(), "");
        assert!(
            harness
                .ui
                .get_notice()
                .as_str()
                .contains("Send not confirmed")
        );
        harness.ui.invoke_send(harness.ui.get_room_scope().target);
        assert!(!harness.ui.get_room_view().can_send);
        assert_eq!(harness.ui.get_draft().as_str(), "send me");
        harness.inner.on_driver_event(DriverEvent::Capabilities {
            generation: GEN,
            result: Ok(Box::new(capabilities())),
        });
        assert!(harness.ui.get_writable());
        assert_eq!(harness.ui.get_messages().row_count(), 2);
        assert_eq!(harness.ui.get_draft().as_str(), "send me");
    }
}

fn scenario_chat_retry_cooldown_and_timer_scope() {
    // A failed first load must not look like a successfully loaded empty account.
    {
        let harness = Harness::new();
        let session = Rc::new(RefCell::new(Session::new(AccountIdentity {
            profile_id: "a".into(),
            generation: GEN,
            user_id: "alice".into(),
        })));
        let handle = session.borrow_mut().begin_rooms_refresh().unwrap();
        session.borrow_mut().set_capabilities(capabilities());
        let (_, session) = harness.install_session_login(GEN, "a", "alice", session, None);
        let ui = &harness.ui;
        assert_eq!(ui.get_room_view().list_state, crate::ListState::Loading);
        let Completion::Applied(failure) = session.borrow_mut().finish_rooms(
            handle.handle(),
            Err::<ConversationList, _>(ocs_failure(503)),
        ) else {
            panic!("room failure")
        };
        harness
            .inner
            .apply_update(GEN, failure, Some(RequestKind::Rooms));
        assert_eq!(ui.get_room_view().list_state, crate::ListState::Failed);
        assert!(ui.get_notice().is_empty());
        let handle = session.borrow_mut().begin_rooms_refresh().unwrap();
        let Completion::Applied(empty) = session.borrow_mut().finish_rooms(
            handle.handle(),
            Ok::<_, Failure>(ConversationList::default()),
        ) else {
            panic!("room retry")
        };
        harness
            .inner
            .apply_update(GEN, empty, Some(RequestKind::Rooms));
        assert_eq!(ui.get_room_view().list_state, crate::ListState::Ready);
    }
    // When paging forces a quiet poll, a separate refused room refresh
    // must still report its failure and the poll must retain its retry.
    {
        let harness = Harness::new();
        let (_, session) = harness.loaded();
        let _older = session.borrow_mut().request_older().unwrap();
        harness.inner.changed();
        assert!(harness.inner.timers.poll.running());
        assert!(matches!(harness.inner.refused_reads.borrow().as_slice(),
            [handle] if handle.kind == RequestKind::Poll));
        assert!(harness.ui.get_notice().as_str().contains("Could not load"));
    }
    {
        let harness = Harness::new();
        let (_scope, session) = harness.loaded();
        let selection = session.borrow().selection().expect("selection");
        let effect = session.borrow_mut().request_poll().expect("poll");
        let handle = effect.handle().clone();
        let failure = ocs_failure(429);
        let Completion::Applied(update) = session
            .borrow_mut()
            .finish_page(&handle, Err::<MessagePage, Failure>(failure.clone()))
        else {
            panic!("poll OCS 429 applies");
        };
        harness
            .inner
            .apply_update(GEN, update, Some(RequestKind::Poll));
        assert!(session.borrow().fresh_loaded());
        {
            let state = harness.inner.state.borrow();
            let login = state.app.login().expect("login");
            assert!(login.test_poll().throttled());
            assert!(matches!(
                login.test_wake(),
                Some(wake) if wake.selection == selection && wake.kind == PollWakeKind::Retry
            ));
        }
        assert!(harness.inner.timers.poll.running());

        // Independent sidebar 429 backoff.
        let rooms = session.borrow_mut().begin_rooms_refresh().expect("rooms");
        let rooms_handle = rooms.handle().clone();
        let room_failure = ocs_failure(429);
        let Completion::Applied(rooms_update) = session.borrow_mut().finish_rooms(
            &rooms_handle,
            Err::<ConversationList, Failure>(room_failure.clone()),
        ) else {
            panic!("rooms OCS 429 applies");
        };
        harness
            .inner
            .apply_update(GEN, rooms_update, Some(RequestKind::Rooms));
        assert!(harness.inner.timers.sidebar.running());
        {
            let state = harness.inner.state.borrow();
            let login = state.app.login().expect("login");
            assert!(login.test_sidebar().backing_off(harness.inner.now()));
            assert!(matches!(
                login.test_wake(),
                Some(wake) if wake.selection == selection && wake.kind == PollWakeKind::Retry
            ));
        }

        // Refresh/reselect cannot bypass or strand the cooldown.
        harness.inner.refused_reads.borrow_mut().clear();
        harness.ui.invoke_action("refresh".into());
        harness.ui.invoke_select_room("A".into());
        assert!(harness.inner.refused_reads.borrow().is_empty());
        assert!(matches!(
            harness.login().test_wake(),
            Some(wake) if wake.selection == selection && wake.kind == PollWakeKind::Retry
        ));
        assert!(harness.inner.timers.poll.running());

        // Both 30 s timers fire; expired chat retry polls once and rearms.
        harness.inner.refused_reads.borrow_mut().clear();
        harness.advance(Duration::from_secs(29));
        assert!(harness.inner.refused_reads.borrow().is_empty());
        harness.advance(Duration::from_secs(1));
        {
            let reads = harness.inner.refused_reads.borrow();
            assert_eq!(reads.len(), 2);
            assert!(
                reads
                    .iter()
                    .any(|h| h.kind == RequestKind::Poll && h.selection == Some(selection))
            );
            assert!(reads.iter().any(|h| h.kind == RequestKind::Rooms));
        }
        assert!(harness.inner.timers.sidebar.running());
        assert!(harness.login().test_sidebar().backoff_until().is_none());
        assert!(harness.inner.timers.poll.running());
        assert!(matches!(
            harness.login().test_wake(),
            Some(wake) if wake.selection == selection && wake.kind == PollWakeKind::Retry
        ));
    }

    // Cold/warm denial retries History; stale callbacks from another selection
    // or a closed generation are inert.
    {
        let harness = Harness::new();
        let (_scope, session) = harness.loaded();
        harness.set_authoring_draft("warm draft");
        harness.ui.invoke_select_room("B".into());
        assert_eq!(harness.ui.get_active().as_str(), "B");
        assert!(!session.borrow().fresh_loaded() && !harness.ui.get_writable());
        assert!(harness.ui.get_room_view().editor_hint.contains("Retrying"));
        let b_selection = session.borrow().selection().expect("B selection");
        let first = harness.login().test_wake().unwrap();
        assert!(matches!(
            harness.login().test_wake(),
            Some(wake) if wake.selection == b_selection && wake.kind == PollWakeKind::Retry
        ));
        assert!(harness.ui.get_notice().as_str().contains("Could not load"));
        harness.inner.refused_reads.borrow_mut().clear();
        harness.advance(Duration::from_secs(30));
        assert!(matches!(harness.inner.refused_reads.borrow().as_slice(),
            [handle] if handle.kind == RequestKind::History && handle.selection == Some(b_selection)));
        assert!(matches!(
            harness.login().test_wake(),
            Some(wake) if wake.selection == b_selection && wake.kind == PollWakeKind::Retry
        ));

        let retry = harness.login().test_wake().unwrap();
        harness.inner.refused_reads.borrow_mut().clear();
        harness.inner.on_poll_tick(first);
        assert!(harness.inner.refused_reads.borrow().is_empty());
        assert_eq!(harness.login().test_wake(), Some(retry));

        harness.ui.invoke_select_room("A".into());
        assert_eq!(harness.ui.get_active().as_str(), "A");
        assert_eq!(harness.ui.get_messages().row_count(), 2);
        assert_eq!(harness.ui.get_draft().as_str(), "warm draft");
        assert!(harness.ui.get_warm_draft_preview());
        assert!(!harness.ui.get_writable());
        let a_selection = session.borrow().selection().expect("A selection");
        assert_ne!(a_selection, b_selection);
        assert!(matches!(
            harness.login().test_wake(),
            Some(wake) if wake.selection == a_selection && wake.kind == PollWakeKind::Retry
        ));
        harness.inner.refused_reads.borrow_mut().clear();
        harness.inner.on_poll_tick(retry);
        assert!(harness.inner.refused_reads.borrow().is_empty());
        assert!(matches!(
            harness.login().test_wake(),
            Some(wake) if wake.selection == a_selection && wake.kind == PollWakeKind::Retry
        ));
        harness.advance(Duration::from_secs(30));
        assert!(matches!(harness.inner.refused_reads.borrow().as_slice(),
            [handle] if handle.kind == RequestKind::History && handle.selection == Some(a_selection)));
        harness.inner.refused_reads.borrow_mut().clear();
        let final_retry = harness.login().test_wake().unwrap();
        harness.inner.finish(Box::new(|| {}));
        assert!(harness.inner.state.borrow().closing);
        harness.inner.on_poll_tick(final_retry);
        assert!(harness.inner.refused_reads.borrow().is_empty());
    }
}

fn init_platform() {
    let platform = TestingBackend::new(TestingBackendOptions {
        mock_time: true,
        threading: true,
        renderer_name: Some("software".into()),
    });
    slint::platform::set_platform(Box::new(platform)).expect("install testing platform");
}

#[cfg(target_os = "linux")]
#[test]
fn private_diagnostics() {
    let detailed = option_env!("TALK_BUILD_DIAGNOSTICS") == Some("1");
    let room_id = "private-room-token";
    let message_id = "784290132";
    crate::logging::tests::saved_log(
        "chat::tests::private_diagnostics",
        || {
            init_platform();
            let h = Harness::new();
            let (_, session) = h.install_loaded_room(
                GEN,
                "private-account",
                "alice",
                vec![room(room_id, "Private room", 1)],
                room_id,
                vec![message(room_id, message_id, "private message")],
            );
            arm_read_timer(&h);
            h.ui.invoke_action("diagnostics".into());
            assert_eq!(h.ui.get_info().contains("Log: detailed"), detailed);
            let choices = h.ui.get_choices();
            assert_eq!(choices.row_data(0).unwrap().label, "Copy diagnostics");
            if detailed {
                assert_eq!(choices.row_data(1).unwrap().label, "Mark issue time");
                h.ui.invoke_choose(1);
            } else {
                assert_eq!(choices.row_count(), 1);
                assert!(!crate::logging::mark_issue());
                h.ui.invoke_action("close".into());
            }
            h.advance(READ_DELAY + Duration::from_millis(1));
            let handle = talk_core::sync::ReadMarkers::new()
                .begin_manual(&session.borrow(), room_id, ManualKind::Read, false)
                .unwrap();
            h.inner.on_driver_event(DriverEvent::ReadMarker {
                handle,
                result: Ok(Default::default()),
            });
        },
        |log| {
            for label in [
                "read timer delay_ms=",
                "read timer cancelled",
                "read timer fired",
                "read-marker manual ok",
                "modal=true",
                "issue marked",
            ] {
                assert_eq!(log.contains(label), detailed, "{label}");
            }
            for secret in [
                room_id,
                message_id,
                "Private room",
                "private-account",
                "private message",
                "alice",
                SERVER,
            ] {
                assert!(!log.contains(secret));
            }
        },
    );
}

#[cfg(all(native_media, not(target_os = "android")))]
fn scenario_expired_invitation() {
    let harness = Harness::new();
    let (rooms, messages) = loaded_room_values();
    harness.install_loaded(GEN, "a", "alice", rooms, messages);
    harness.ui.hide().unwrap();
    harness.inner.test_answer_expired(GEN);
    assert!(harness.ui.window().is_visible());
    assert_eq!(
        harness.ui.get_notice(),
        "The call invitation is no longer active."
    );
}

#[test]
fn coordinator_risk_cases_headless() {
    init_platform();
    #[cfg(all(native_media, not(target_os = "android")))]
    scenario_expired_invitation();
    scenario_composer_controls();
    scenario_avatar_expiry();
    scenario_reaction_picker();
    scenario_thread_withdrawal();
    scenario_shared_browse_requires_capabilities();
    scenario_viewport_eviction();
    scenario_shared_refresh_keeps_selected_tab();
    scenario_manual_image_preview();
    scenario_draft_selection_warm_reentrancy();
    scenario_driver_not_ready_send_refusal_keeps_draft();
    scenario_reply_and_shortcut();
    scenario_401_recovery_once_and_old_generation_inert("stale");
    scenario_401_recovery_once_and_old_generation_inert("capabilities");
    scenario_401_recovery_once_and_old_generation_inert("marker");
    scenario_clear_logout_and_link_panel();
    scenario_scoped_recovery_panel();
    scenario_retirement_queued_identity_and_removal();
    scenario_finish_is_idempotent_after_drain();
    scenario_live_history();
    scenario_read_timer_requires_stable_readability();
    scenario_link_and_row_action_gating();
    scenario_recovery_preserves_newer_edits();
    scenario_revoked_room_recovery_and_scope_notice();
    scenario_preedit_defer_and_forced_clear();
    scenario_finish_without_ui_and_stale_generation();
    scenario_hidden_active_refresh_auto_select_folder_and_viewport();
    scenario_capability_refresh_privacy_and_send_403();
    scenario_chat_retry_cooldown_and_timer_scope();
}
