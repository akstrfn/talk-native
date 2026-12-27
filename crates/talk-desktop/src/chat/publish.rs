//! Coherent Slint publication for chrome, composer, panels and settings.

use slint::{ComponentHandle, ModelRc, SharedString};
use talk_core::sync::ActivityState;

use crate::models::{self, Models};
use crate::viewport::Viewport;
use crate::{Desktop, ListState, PanelView, Preferences, RoomScope, RoomView};

use super::coordinator::Inner;

pub(crate) fn presence(state: ActivityState) -> i32 {
    match state {
        ActivityState::Active => 0,
        ActivityState::Idle => 1,
        ActivityState::Away => 2,
    }
}

impl Inner {
    pub(super) fn project_dashboard(&self, ui: &Desktop) {
        if let Some(session) = self.session() {
            let drafts = self.state.borrow().app.draft_rooms(true);
            ui.set_dashboard(models::RoomModel::dashboard(session, drafts));
        }
    }

    /// Called inside the publication guard. Slint owns derived presentation;
    /// the editor is two-way, so never replace live composition or selection.
    pub(super) fn project_room(&self, ui: &Desktop) {
        #[cfg(test)]
        self.publications.set(self.publications.get() + 1);
        let editor = ui.get_draft();
        let preedit = self.ui_has_preedit(ui);
        let mut state = self.state.borrow_mut();
        let force = std::mem::take(&mut state.force_composer_clear);
        let preserve = !force && (preedit || state.ui_draft_oversized);
        state.deferred_composer = preserve && (preedit || state.deferred_composer);
        let restore = !preserve && !force && std::mem::take(&mut state.restore_selection);
        let Some(login) = state.app.login() else {
            return;
        };
        let core = login.session();
        let active = core.active_room().unwrap_or_default();
        let room = core.room(active);
        let writable = core.writable() && login.ready && !state.closing;
        let can_attach = core
            .capabilities()
            .is_some_and(|c| c.chat.attachments_allowed);
        let target = state.app.target().unwrap_or_default();
        let permissions_ready = login.ready && core.capabilities().is_some();
        let media_ready = core.ready_conversation().is_some() && login.ready && !state.closing;
        let cached = core.cached_history() && login.ready && !state.closing;
        let list_state = if core.has_room_list() {
            ListState::Ready
        } else if !login.ready || core.loading_rooms() {
            ListState::Loading
        } else if login.room_retry_pending() {
            ListState::Retrying
        } else {
            ListState::Failed
        };
        let retry_settings =
            login.ready && core.capabilities().is_none() && !login.settings_pending();
        let editor_hint = if writable {
            "Write a message…"
        } else if !media_ready {
            if login.retry_active() {
                "Could not load messages. Retrying automatically…"
            } else if cached {
                ""
            } else {
                "Loading messages…"
            }
        } else if retry_settings {
            "Could not load chat permissions."
        } else if core.capabilities().is_none() {
            "Checking chat permissions…"
        } else if room.is_some_and(|room| room.read_only_state != 0) {
            "This conversation is read-only."
        } else {
            "You don’t have permission to send messages here."
        };
        let now = models::text::now_timestamp();
        let sending = state.app.sending(target);
        let scope = RoomScope {
            target: target.into(),
            active: active.into(),
            avatars: core.supports("avatar"),
            avatar_version: room
                .map(|r| models::avatar_key(&core, r))
                .unwrap_or_default(),
            media_ready,
            cached,
            automatic_previews: room.is_some_and(|r| !r.is_sensitive),
        };
        let view = RoomView {
            list_state,
            editor_hint: editor_hint.into(),
            retry_settings,
            permissions_pending: core.capabilities().is_none() && login.settings_pending(),
            permissions_ready,
            can_send: writable && state.app.can_send(target),
            can_attach: can_attach && ui.get_desktop_services(),
            can_poll: core.can_create_poll(),
            can_react: login.ready && !state.closing && core.can_react(),
            sending_group: sending
                .map(|_| models::sending_group(&core, now))
                .unwrap_or_default(),
            sending: sending
                .map(|text| text[..text.floor_char_boundary(512)].into())
                .unwrap_or_default(),
            heading: room.map_or("", |r| r.display_name.as_str()).into(),
            initials: room
                .map(|r| models::text::initials(&r.display_name))
                .unwrap_or_default()
                .into(),
            status: room.map(models::peer_status).unwrap_or_default().into(),
            participants: core.supports("conversation-v4"),
            has_older: core.has_older() || (cached && !matches!(core.older_cursor(), "" | "0")),
            loading_older: core.loading_older(),
            subtitle: room.map_or_else(
                || "Select a conversation".into(),
                |r| models::room_subtitle(r, now),
            ),
            writable,
            silent_available: core.supports("silent-send"),
            can_schedule: login.ready && core.can_schedule(),
            threads: login.ready && core.supports("threads"),
            voice: cfg!(native_media) && can_attach && core.supports("voice-message-sharing"),
            poll_details: core.fresh_loaded()
                && core.accessible(active)
                && core.supports("talk-polls"),
            can_call: core.fresh_loaded()
                && room.is_some_and(|r| r.can_start_call || r.has_active_call),
            in_call: room.is_some_and(|r| r.has_active_call),
        };
        let draft = state.app.draft();
        let reply: SharedString = draft
            .reply
            .as_ref()
            .filter(|_| writable)
            .and_then(|r| core.message(&r.message_id))
            .filter(|m| models::replyable(m))
            .map(super::state::reply_label)
            .unwrap_or_default()
            .into();
        let text = (!preserve && draft.text != editor.as_str())
            .then(|| SharedString::from(draft.text.as_str()));
        let selection = draft.selection;
        let silent = (force || core.capabilities().is_some())
            .then_some(draft.silent && view.silent_available);
        let preview = !writable && !draft.text.is_empty() && !preserve;
        let recovery = !state.closing && state.app.has_recovery();
        let seen: SharedString = talk_core::sync::seen_id(&core, false)
            .unwrap_or_default()
            .into();
        let unread = core.rooms().unread_total();
        let models = state.view.models();
        let drafts = state.app.draft_rooms(false);
        #[cfg(target_os = "linux")]
        self.drop_target.set(
            core.selection()
                .zip(core.rooms().revision(active))
                .filter(|_| writable && view.can_attach)
                .map(|(selection, revision)| (login.generation, selection, revision)),
        );
        drop(core);
        drop(state);

        models.set_drafts(drafts);
        if ui.get_home() {
            self.project_dashboard(ui);
        }
        ui.set_room_scope(scope);
        ui.set_room_view(view);
        ui.set_unread_total(unread);
        ui.set_seen_id(seen);
        ui.set_recovery_available(recovery);
        ui.set_warm_draft_preview(preview);
        if ui.get_context() {
            return;
        }
        ui.set_replying(reply);
        if preserve {
            return;
        }
        if let Some(silent) = silent {
            ui.set_silent(silent);
        }
        if let Some(text) = text {
            ui.set_draft(text);
        }
        if restore && !ui.get_has_preedit() {
            ui.invoke_restore_draft_selection(
                i32::try_from(selection.anchor).unwrap_or(i32::MAX),
                i32::try_from(selection.cursor).unwrap_or(i32::MAX),
            );
        }
    }

    pub(super) fn publish_room(&self) {
        if let Some(ui) = self.ui.upgrade() {
            self.with_busy(|| self.project_room(&ui));
        }
    }

    pub(super) fn publish_capabilities(&self) {
        let Some(ui) = self.ui.upgrade() else { return };
        let Some(session) = self.session() else {
            return;
        };
        self.with_busy(|| {
            let settings = session
                .borrow()
                .capabilities()
                .map(|caps| {
                    let c = &caps.chat;
                    (
                        c.has_read_privacy.then_some(!c.read_privacy),
                        c.has_typing_privacy.then_some(!c.typing_privacy),
                        (c.attachments_allowed && !c.attachments_folder.is_empty())
                            .then(|| SharedString::from(c.attachments_folder.as_str())),
                    )
                })
                .unwrap_or_default();
            let prefs = ui.global::<Preferences>();
            let saving = self.state.borrow().app.saving();
            prefs.set_saving(saving);
            let (receipts, typing, folder) = settings;
            prefs.set_has_receipts(receipts.is_some());
            prefs.set_receipts(receipts.unwrap_or_default());
            prefs.set_has_typing(typing.is_some());
            prefs.set_typing(typing.unwrap_or_default());
            prefs.set_has_folder(folder.is_some());
            if let Some(folder) = folder {
                if prefs.get_folder_draft() == prefs.get_folder() {
                    prefs.set_folder_draft(folder.clone());
                }
                prefs.set_folder(folder);
            }
            self.project_room(&ui);
        });
    }

    pub(super) fn publish_panel(&self, view: PanelView, initial: SharedString) {
        self.next_lookup();
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        let recovery_available = {
            let state = self.state.borrow();
            !state.closing && state.app.has_recovery()
        };
        let _ = self.with_busy(|| {
            apply_panel(&ui, view, initial);
            ui.set_recovery_available(recovery_available);
        });
        self.schedule_read();
    }
}

pub(super) fn apply_panel(ui: &Desktop, view: PanelView, initial: SharedString) {
    ui.set_current_choice(-1);
    if ui.get_value() != initial {
        ui.set_value(initial);
    }
    ui.set_panel_view(view);
}

pub(crate) fn apply_detached(ui: &Desktop, models: Option<&Models>, viewport: &Viewport) {
    ui.invoke_cancel_alerts();
    ui.invoke_message_tone(false);
    ui.set_room_scope(RoomScope::default());
    ui.set_room_view(RoomView::default());
    ui.set_warm_draft_preview(false);
    ui.set_draft(SharedString::new());
    ui.set_replying(SharedString::new());
    ui.set_silent(false);
    ui.set_account(SharedString::new());
    ui.set_account_initials(SharedString::new());
    ui.set_account_photo(ModelRc::default());
    ui.set_recovery_available(false);
    ui.set_unread_total(0);
    ui.set_seen_id(SharedString::new());
    ui.set_presence(-1);
    apply_room_transients_cleared(ui);
    apply_panel(ui, PanelView::default(), SharedString::default());
    ui.set_query(SharedString::new());
    ui.set_filter_index(0);
    ui.set_alphabetical(false);
    ui.set_home(false);
    ui.set_dashboard(Default::default());
    let preferences = ui.global::<Preferences>();
    preferences.set_saving(false);
    preferences.set_save_error(SharedString::new());
    preferences.set_has_receipts(false);
    preferences.set_receipts(false);
    preferences.set_has_typing(false);
    preferences.set_typing(false);
    preferences.set_has_folder(false);
    preferences.set_folder_draft(SharedString::new());
    preferences.set_folder(SharedString::new());
    if let Some(models) = models {
        models.detach(ui);
    } else {
        ui.set_rooms(ModelRc::default());
        ui.set_messages(ModelRc::default());
    }
    viewport.cancel();
    ui.invoke_forget_reading_focus();
}

/// Clear per-room UI without carrying over any actions or previous room data.
/// Called inside a busy publication block on room switches or access loss.
pub(crate) fn apply_room_transients_cleared(ui: &Desktop) {
    ui.set_attaching(false);
    ui.set_context(false);
    ui.set_first_new(SharedString::new());
    ui.set_focus_id(SharedString::new());
    ui.set_preview(false);
    super::pictures::clear_preview(ui);
    ui.set_suggestions(ModelRc::default());
    ui.set_selected_mention(0);
}

/// Slint retains the sidebar page. Its contents and actions always belong
/// to the new selection and must wait for fresh permissions and history.
pub(super) fn clear_room_panel(ui: &Desktop, keep_shared_tab: bool) {
    let current = ui.get_panel_view();
    let section = current.section;
    let mut view = PanelView::default();
    if !section.is_empty() && !ui.get_active().is_empty() {
        view.section = section;
        if view.section == "shared" && keep_shared_tab {
            view.shared_tab = current.shared_tab;
            view.shared_kind = current.shared_kind;
        }
        view.title = "Loading…".into();
        if view.section == "details" {
            view.info = view.title.clone();
        }
    }
    apply_panel(ui, view, SharedString::default());
}
