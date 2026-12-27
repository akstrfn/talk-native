//! Event-thread chat coordinator: one UI owner, one core session per login.
//!
//! All generated callbacks hold only a weak reference to [`Inner`]. A mutable
//! state borrow never spans UI/model/driver callbacks; coherent UI publication
//! runs behind the `applying` reentrancy guard.

use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};
use std::time::Instant;

use slint::ComponentHandle;
use talk_api::AccountSession;
use talk_core::application::{DetachedLogin, EditorInput, SessionView};
use talk_core::composer::{EditError, Selection};

use crate::host::{Chat, NativeNotice, NativeUrlOpener};
use crate::models::Models;
use crate::profile::DesktopProfile;
use crate::viewport::Viewport;
use crate::{Desktop, Preferences};

use super::publish::apply_detached;
use super::state::{Login, PendingLaunch, State, account_scopes, prepare_launch};
use super::timers::Timers;

pub const ACTION_UNAVAILABLE: &str = "This action is not available yet.";
pub const DRAFT_TOO_LARGE: &str = "The draft was too large to save.";
pub const SEND_UNCONFIRMED: &str =
    "Send not confirmed. Check the conversation before resending your draft.";
pub const COULD_NOT_LOAD: &str = "Could not load conversation data. Try refreshing.";
pub const START_FAILED: &str = "Could not start chat. Please retry.";
pub const COULD_NOT_OPEN_BROWSER: &str = "Could not open the browser.";
pub const SEND_RECOVERY_SAVED: &str =
    "Send not confirmed. Saved in Recovered messages. Check Talk before retrying.";
pub const RECOVERY_RESTORED: &str = "Unsent message restored to the draft.";
pub const RECOVERY_UNAVAILABLE: &str = "Could not restore the unsent message.";
pub const RECOVERY_SAVED: &str =
    "Unsent text was preserved for recovery. Open Recovered messages to view or restore it.";
pub const RECOVERY_LOST: &str = "Some unsent text could not be preserved.";
pub const RECOVERY_RETURNED: &str =
    "Preserved unsent text is available from Recovered messages for this account.";
pub const DRAFT_SWITCH_REFUSED: &str =
    "The draft is too large to keep when switching conversations.";
pub const DRAFT_PREEDIT_REFUSED: &str = "Finish composing before switching conversations.";
pub const DRAFT_OVERSIZED_LOST: &str = "The draft was too large to preserve.";

pub(crate) struct Inner {
    pub(crate) ui: slint::Weak<Desktop>,
    pub(crate) runtime: tokio::runtime::Handle,
    pub(crate) notice: NativeNotice,
    pub(crate) browser: NativeUrlOpener,
    pub(crate) clock: Rc<dyn Fn() -> Instant>,
    pub(crate) timers: Timers,
    pub(super) mention_timer: slint::Timer,
    pub(super) highlight_timer: slint::Timer,
    #[cfg(native_media)]
    pub(super) call: super::calls::Presentation,
    pub(crate) viewport: Viewport,
    pub(super) lookup: Cell<u64>,
    pub(super) transfer: Cell<u64>,
    #[cfg(target_os = "linux")]
    pub(super) drop_target: crate::linux::file_drop::DropTarget,
    pub(crate) applying: Cell<bool>,
    pub(crate) me: Weak<Inner>,
    pub(crate) state: RefCell<State>,
    #[cfg(test)]
    pub(crate) test_preedit: Cell<Option<bool>>,
    #[cfg(test)]
    pub(crate) publications: Cell<usize>,
    #[cfg(test)]
    pub(crate) refused_reads: RefCell<Vec<talk_core::session::RequestHandle>>,
}

pub struct ChatCoordinator {
    pub(crate) inner: Rc<Inner>,
}

impl ChatCoordinator {
    /// Use the same monotonic clock as the host's timers.
    pub fn start(
        ui: &Desktop,
        runtime: tokio::runtime::Handle,
        notice: NativeNotice,
        browser: NativeUrlOpener,
        clock: Rc<dyn Fn() -> Instant>,
    ) -> Self {
        let viewport = Viewport::new(ui);
        let inner = Rc::new_cyclic(|me| Inner {
            ui: ui.as_weak(),
            runtime,
            notice,
            browser,
            clock,
            timers: Timers::default(),
            mention_timer: slint::Timer::default(),
            highlight_timer: slint::Timer::default(),
            #[cfg(native_media)]
            call: Default::default(),
            viewport,
            lookup: Cell::default(),
            transfer: Cell::default(),
            #[cfg(target_os = "linux")]
            drop_target: Default::default(),
            applying: Cell::new(false),
            me: me.clone(),
            state: RefCell::new(State::default()),
            #[cfg(test)]
            test_preedit: Cell::new(None),
            #[cfg(test)]
            publications: Cell::new(0),
            #[cfg(test)]
            refused_reads: RefCell::new(Vec::new()),
        });
        install_callbacks(&inner);
        Self { inner }
    }
}

pub fn make_chat(
    ui: &Desktop,
    runtime: tokio::runtime::Handle,
    notice: NativeNotice,
    browser: NativeUrlOpener,
) -> Box<dyn Chat> {
    Box::new(ChatCoordinator::start(
        ui,
        runtime,
        notice,
        browser,
        Rc::new(Instant::now),
    ))
}

impl Chat for ChatCoordinator {
    fn replace(&mut self, profile: DesktopProfile, session: Option<AccountSession>) {
        self.inner.replace(profile, session);
    }

    fn finish(&mut self, done: Box<dyn FnOnce()>) {
        self.inner.finish(done);
    }
}

impl Inner {
    pub(crate) fn now(&self) -> Instant {
        (self.clock)()
    }

    pub(crate) fn is_closing(&self) -> bool {
        self.state.borrow().closing
    }

    pub(crate) fn with_busy<R>(&self, f: impl FnOnce() -> R) -> Option<R> {
        if self.applying.replace(true) {
            return None;
        }
        struct Reset<'a>(&'a Cell<bool>);
        impl Drop for Reset<'_> {
            fn drop(&mut self) {
                self.0.set(false);
            }
        }
        let _reset = Reset(&self.applying);
        Some(f())
    }

    pub(super) fn session(&self) -> Option<SessionView> {
        let state = self.state.borrow();
        state
            .app
            .login()
            .filter(|_| !state.closing)
            .map(Login::view)
    }

    pub(super) fn conversation_url(&self, token: &str) -> Option<String> {
        self.state.borrow().app.login()?.conversation_url(token)
    }

    pub(crate) fn ui_has_preedit(&self, ui: &Desktop) -> bool {
        #[cfg(test)]
        if let Some(preedit) = self.test_preedit.get() {
            return preedit;
        }
        ui.get_has_preedit()
    }

    /// Only committed text is authoritative. Never capture a disabled preview.
    #[must_use]
    pub(crate) fn sync_draft_from_ui(&self, ui: &Desktop) -> bool {
        let scope = ui.get_room_scope();
        let text = ui.get_draft();
        let capture = ui.get_writable() || self.state.borrow().deferred_composer;
        let mut input = capture.then(|| editor_input(ui, &text));
        let focused = ui.get_composing();
        let preedit = self.ui_has_preedit(ui);
        let mut state = self.state.borrow_mut();
        // Slint collapses the selection when focus moves to another control.
        // Preserve the saved range if neither the text nor the caret moved.
        let saved = state.app.draft();
        if !focused
            && !preedit
            && let Some(input) = &mut input
            && saved.selection.anchor != saved.selection.cursor
            && input.selection == Selection::collapsed(saved.selection.cursor)
            && saved.text == input.text
        {
            input.selection = saved.selection;
        }
        match state
            .app
            .sync_editor(&scope.target, input, focused, preedit)
        {
            Err(EditError::TooLarge) => state.ui_draft_oversized = true,
            Ok(()) if capture => state.ui_draft_oversized = false,
            _ => {}
        }
        !state.ui_draft_oversized
    }

    /// Remember the rendered position before changing selection.
    pub(crate) fn capture_scroll_for_switch(&self, _ui: &Desktop) {
        let Some(saved) = self.viewport.capture() else {
            return;
        };
        let mut state = self.state.borrow_mut();
        let State { app, view, .. } = &mut *state;
        if let Some(login) = app.login() {
            let core = login.session();
            if let Some(active) = core.active_room() {
                view.remember(&core, active, saved);
            }
        }
    }

    pub(crate) fn reject_login(&self, generation: u64) {
        self.disconnect(generation, true);
    }

    pub(super) fn disconnect(&self, generation: u64, rejected: bool) {
        if self.is_closing() || !self.state.borrow().current(generation) {
            return;
        }
        if let Some(ui) = self.ui.upgrade() {
            let _ = self.sync_draft_from_ui(&ui);
        }
        let (login, outcome) = self.state.borrow_mut().app.disconnect(rejected);
        if let Some(login) = login {
            self.finish_disconnect(login, outcome, rejected);
        }
    }

    pub(super) fn finish_disconnect(
        &self,
        login: DetachedLogin,
        outcome: talk_core::composer::SessionOutcome,
        rejected: bool,
    ) {
        let mut state = self.state.borrow_mut();
        let failed = outcome.unrestored_active.is_some()
            || !outcome.unrecovered_sends.is_empty()
            || state.ui_draft_oversized;
        let stored = outcome.recovery_available;
        state.clear_view();
        drop(state);
        self.retire(Some(login), |preferences| {
            if rejected {
                preferences.set_rejected(true);
            } else {
                preferences.set_problem(START_FAILED.into());
            }
            preferences.set_open(true);
        });
        if failed {
            self.notice.show(RECOVERY_LOST);
        } else if stored {
            self.notice.show(RECOVERY_SAVED);
        }
    }

    // Core has already invalidated the generation. Publish before
    // retiring: a zero-slot driver may acknowledge synchronously.
    fn retire(&self, login: Option<DetachedLogin>, preferences: impl FnOnce(&Preferences)) {
        #[cfg(target_os = "linux")]
        self.drop_target.set(None);
        self.timers.stop_all();
        #[cfg(native_media)]
        {
            self.stop_listening();
            self.close_call();
        }
        let models = self.state.borrow_mut().view.models.take();
        if let Some(ui) = self.ui.upgrade() {
            let _ = self.with_busy(|| {
                apply_detached(&ui, models.as_deref(), &self.viewport);
                preferences(&ui.global::<Preferences>());
            });
        }
        if let Some(login) = login {
            login.retire();
        }
    }

    pub(crate) fn start_login(&self, pending: PendingLaunch) {
        if self.is_closing() {
            return;
        }
        let weak = self.me.clone();
        let callback = Rc::new(move |event| {
            if let Some(inner) = weak.upgrade() {
                inner.on_driver_event(event);
            }
        });
        let label = super::state::account_label(&pending.account);
        let (generation, models, initial_presence, has_recovery) = {
            let mut state = self.state.borrow_mut();
            let Ok(login) = state.app.connect(
                pending,
                self.runtime.clone(),
                |job| slint::spawn_local(job).is_ok(),
                callback,
                self.now(),
            ) else {
                drop(state);
                self.retire(None, |preferences| {
                    preferences.set_problem(START_FAILED.into());
                    preferences.set_open(true);
                });
                return;
            };
            let generation = login.generation;
            let models = Rc::new(Models::new(login.view()));
            let presence = super::publish::presence(login.presence());
            state.view.models = Some(models.clone());
            (generation, models, presence, state.app.has_recovery())
        };
        if let Some(ui) = self.ui.upgrade() {
            let _ = self.with_busy(|| {
                models.attach(&ui);
                ui.set_account_initials(crate::models::text::initials(&label).into());
                ui.set_account(label.into());
                ui.set_presence(initial_presence);
                self.project_room(&ui);
            });
        }
        self.start_activity_timer(generation);
        #[cfg(native_media)]
        self.listen_for_calls();
        if has_recovery {
            self.notice.show(RECOVERY_RETURNED);
        }
    }

    pub(crate) fn replace(&self, profile: DesktopProfile, session: Option<AccountSession>) {
        if self.is_closing() {
            return;
        }
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        let _ = self.sync_draft_from_ui(&ui);
        let keep = account_scopes(&profile);
        let candidate = prepare_launch(&profile, session);
        let (login, notice) = {
            let mut state = self.state.borrow_mut();
            let (login, outcome) = state.app.replace(candidate, |scope| keep.contains(scope));
            let notice = if state.ui_draft_oversized {
                Some(DRAFT_OVERSIZED_LOST)
            } else if outcome.unrestored_active.is_some() || !outcome.unrecovered_sends.is_empty() {
                Some(RECOVERY_LOST)
            } else if outcome.exceptional > 0 {
                Some(RECOVERY_SAVED)
            } else {
                None
            };
            state.clear_view();
            (login, notice)
        };
        self.notice.dismiss();
        self.retire(login, |p| {
            p.set_rejected(false);
            if let Some(text) = notice {
                self.notice.show(text);
            }
        });
        self.start_pending();
    }

    pub(super) fn start_pending(&self) {
        if self.is_closing() {
            return;
        }
        let pending = self.state.borrow_mut().app.take_pending();
        if let Some(pending) = pending {
            self.start_login(pending);
        }
    }

    pub(crate) fn finish(&self, done: Box<dyn FnOnce()>) {
        let (login, wait_for_drain) = {
            let mut state = self.state.borrow_mut();
            if state.closing {
                return;
            }
            state.closing = true;
            state.finish_done = Some(done);
            let shutdown = state.app.shutdown();
            state.clear_view();
            shutdown
        };
        self.retire(login, |_| {});
        if !wait_for_drain {
            self.schedule_finish_notification();
        }
    }

    /// Schedules the single asynchronous shutdown acknowledgement on the UI
    /// timer. This works even when the UI weak handle is gone and never calls
    /// `done` synchronously inside `finish` or a synchronous fallback Drained.
    pub(crate) fn schedule_finish_notification(&self) {
        let weak = self.me.clone();
        self.timers.finish.stop();
        self.timers.finish.start(
            slint::TimerMode::SingleShot,
            std::time::Duration::from_millis(1),
            move || {
                if let Some(inner) = weak.upgrade() {
                    inner.notify_finish_done();
                }
            },
        );
    }

    pub(crate) fn notify_finish_done(&self) {
        let done = self.state.borrow_mut().finish_done.take();
        if let Some(done) = done {
            done();
        }
    }
}

pub(super) fn editor_input<'a>(ui: &Desktop, text: &'a str) -> EditorInput<'a> {
    let offset = |value: i32| text.floor_char_boundary(value.max(0) as usize);
    EditorInput {
        text,
        selection: Selection {
            anchor: offset(ui.get_anchor()),
            cursor: offset(ui.get_cursor()),
        },
        silent: ui.get_silent(),
    }
}

fn install_callbacks(inner: &Rc<Inner>) {
    let Some(ui) = inner.ui.upgrade() else {
        return;
    };
    super::pictures::install(&ui, inner);
    ui.global::<Preferences>()
        .set_native_calls(cfg!(native_media));
    // Ignore input reflected back by a model publication. Completion and
    // preference callbacks below intentionally do not use this guard.
    macro_rules! input {
        ($name:ident, |$chat:ident $(,$arg:ident)*| $body:expr) => {{
            let weak = Rc::downgrade(inner);
            ui.$name(move |$($arg),*| {
                if let Some($chat) = weak.upgrade() && !$chat.applying.get() {
                    $body;
                }
            });
        }};
    }
    input!(on_select_room, |i, token| i.select_token(&token, true));
    input!(on_filter_changed, |i| i.on_filter_changed());
    input!(on_tail_changed, |i| {
        #[cfg(native_media)]
        i.audio_visibility();
        i.schedule_read();
    });
    input!(on_user_activity, |i| i.update_activity(None));
    input!(on_send, |i, target| i.on_send(&target));
    ui.set_spelling(cfg!(target_os = "linux"));
    ui.on_has_message(|text| !text.trim().is_empty());
    input!(on_compose_action, |i, target, command, value| i
        .compose_action(&target, &command, &value));
    let weak = Rc::downgrade(inner);
    ui.on_emoji_options(move |key| {
        weak.upgrade()
            .map(|i| i.emoji_options(&key))
            .unwrap_or_default()
    });
    input!(on_react, |i, target, key, emoji, mine| {
        if i.state.borrow().app.target() == Some(target.as_str()) {
            i.toggle_reaction(&key, &emoji, Some(mine));
        }
    });
    input!(on_action, |i, cmd| i.on_action(&cmd));
    input!(on_browse_shared, |i, tab| i.browse_shared(tab));
    #[cfg(native_media)]
    input!(on_call_action, |i, cmd| i.call_action(&cmd));
    input!(on_shortcut, |i, key| i.on_shortcut(&key));
    input!(on_activate, |i, key, kind, detail| i
        .on_activate(&key, &kind, &detail));
    input!(on_choose, |i, index| i.on_choose(index));
    input!(on_message, |i, key| i.on_message_action(&key));
    input!(on_room_menu, |i, token| i.room_menu(Some(&token)));
    input!(on_mention_query, |i| i.on_mention_query());
    input!(on_people_query, |i| i.people_query());
    input!(on_message_query, |i| i.queue_message_search());
    let weak = Rc::downgrade(inner);
    ui.on_complete_mention(move |index| {
        if let Some(inner) = weak.upgrade() {
            inner.complete_mention(index);
        }
    });
    let weak = Rc::downgrade(inner);
    ui.on_visible_poll(move |key, id| {
        if let Some(inner) = weak.upgrade() {
            inner.load_poll(&key, &id);
        }
    });
    let weak = Rc::downgrade(inner);
    ui.on_submit(move || {
        if let Some(inner) = weak.upgrade() {
            inner.submit_menu();
        }
    });
    #[cfg(not(target_os = "android"))]
    super::files::install_drop(&ui, inner);
    let preferences = ui.global::<Preferences>();
    let weak = Rc::downgrade(inner);
    preferences.on_set_receipts(move |enabled| {
        if let Some(inner) = weak.upgrade() {
            inner.save_setting(
                "read_status_privacy",
                if enabled { "0" } else { "1" }.into(),
            );
        }
    });
    let weak = Rc::downgrade(inner);
    preferences.on_set_typing(move |enabled| {
        if let Some(inner) = weak.upgrade() {
            inner.save_setting("typing_privacy", if enabled { "0" } else { "1" }.into());
        }
    });
    let weak = Rc::downgrade(inner);
    preferences.on_save_folder(move |path| {
        if let Some(inner) = weak.upgrade() {
            inner.save_setting("attachment_folder", path.to_string());
        }
    });
}
