//! Selection, composer editing and confirmation actions.

use talk_core::application::DraftEdit;
use talk_core::composer::{EditError, RecoveryId, RecoveryKind};
use talk_core::rooms::RoomFilter;

use crate::{Preferences, models};
use slint::{ComponentHandle, Model, SharedString};

use super::commands::Menu;
use super::coordinator::{
    ACTION_UNAVAILABLE, COULD_NOT_OPEN_BROWSER, DRAFT_PREEDIT_REFUSED, DRAFT_SWITCH_REFUSED,
    DRAFT_TOO_LARGE, Inner, RECOVERY_RESTORED, RECOVERY_UNAVAILABLE,
};
use super::publish::apply_room_transients_cleared;

impl Inner {
    pub(crate) fn select_token(&self, token: &str, explicit: bool) {
        if self.is_closing() || self.applying.get() || token.is_empty() {
            return;
        }
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        let same_room = self
            .session()
            .is_some_and(|session| session.borrow().active_room() == Some(token));
        if !same_room && self.ui_has_preedit(&ui) {
            self.notice.show(DRAFT_PREEDIT_REFUSED);
            return;
        }
        if !self.sync_draft_from_ui(&ui) && !same_room {
            self.notice.show(DRAFT_TOO_LARGE);
            return;
        }
        self.capture_scroll_for_switch(&ui);
        let selected = self.state.borrow_mut().app.select_room(token, explicit);
        let Some(selected) = selected else {
            self.notice.show(DRAFT_SWITCH_REFUSED);
            return;
        };
        let Some(session) = self.session() else {
            return;
        };
        ui.set_home(false);
        if selected.changed {
            crate::logging::event(if selected.warm {
                "chat warm"
            } else {
                "chat cold"
            });
            self.timers.poll.stop();
            self.timers.read.stop();
            let (models, target) = {
                let mut state = self.state.borrow_mut();
                state.panel = None;
                state.restore_selection = true;
                state.ui_draft_oversized = false;
                state.deferred_composer = false;
                let core = session.borrow();
                (
                    state.view.models(),
                    selected.warm.then(|| state.view.target(&core)),
                )
            };
            self.with_busy(|| {
                self.viewport.cancel();
                if ui.get_context() {
                    ui.set_messages(models.message_handle());
                }
                models.reload_rows(selected.read_at_open);
                apply_room_transients_cleared(&ui);
                ui.set_show_rooms(false);
                self.project_room(&ui);
                super::publish::clear_room_panel(&ui, false);
                if let Some(target) = target {
                    self.viewport.restore(target);
                }
            });
            let mut notices = Vec::new();
            super::update::note_switch(&selected.switch, &mut notices);
            for text in notices {
                self.notice.show(text);
            }
        } else {
            self.with_busy(|| ui.set_show_rooms(false));
        }
        self.read_result(selected.refused);
        if explicit {
            self.schedule_read();
        }
    }

    pub(crate) fn on_filter_changed(&self) {
        if self.is_closing() {
            return;
        }
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        let query = ui.get_query().to_string();
        let filter = match ui.get_filter_index() {
            1 => RoomFilter::Unread,
            2 => RoomFilter::Mentions,
            3 => RoomFilter::Favourites,
            4 => RoomFilter::Archived,
            _ => RoomFilter::All,
        };
        let mut state = self.state.borrow_mut();
        let Some((rooms, open)) = state.app.filter_rooms(filter, query) else {
            return;
        };
        let models = state.view.models();
        drop(state);
        self.with_busy(|| models.apply_rooms(rooms));
        if let Some(token) = open {
            self.select_token(&token, false);
        }
    }

    pub(crate) fn on_shortcut(&self, key: &str) {
        match key {
            "b" => self.edit_draft(DraftEdit::Wrap("**")),
            "i" => self.edit_draft(DraftEdit::Wrap("_")),
            "strike" => self.edit_draft(DraftEdit::Wrap("~~")),
            "code" => self.edit_draft(DraftEdit::Wrap("`")),
            "link" => self.edit_draft(DraftEdit::Link),
            #[cfg(target_os = "linux")]
            "spelling" => self.check_spelling(),
            _ => {}
        }
    }

    pub(super) fn edit_draft(&self, edit: DraftEdit<'_>) {
        let Some(ui) = self.ui.upgrade() else { return };
        if self.is_closing()
            || self.applying.get()
            || !ui.get_writable()
            || self.ui_has_preedit(&ui)
        {
            return;
        }
        if !self.sync_draft_from_ui(&ui) {
            self.notice.show(DRAFT_TOO_LARGE);
            return;
        }
        let target = ui.get_room_scope().target;
        let result = self.state.borrow_mut().app.edit_draft(&target, edit);
        match result {
            Ok(selection) => {
                self.with_busy(|| {
                    self.project_room(&ui);
                    ui.invoke_select_draft(selection.anchor as i32, selection.cursor as i32);
                });
                self.queue_mentions(&ui);
                self.schedule_read();
            }
            Err(EditError::TooLarge) => self.notice.show("The message is too long."),
            Err(_) => {}
        }
    }

    pub(super) fn close_panel(&self) {
        self.state.borrow_mut().panel = None;
        self.publish_panel(Default::default(), Default::default());
    }

    pub(super) fn compose_action(&self, target: &str, command: &str, value: &str) {
        let Some(ui) = self.ui.upgrade() else { return };
        if self.is_closing()
            || !ui.get_writable()
            || !ui.get_chat_visible()
            || ui.get_modal()
            || ui.get_room_scope().target != target
            || self.ui_has_preedit(&ui)
            || self.state.borrow().app.target() != Some(target)
        {
            return;
        }
        match command {
            "attach" => self.pick_file(),
            "poll" => self.create_poll(),
            "emoji" => self.edit_draft(DraftEdit::Insert(value)),
            "schedule" => self.schedule_dialog(),
            "silent" | "notify" if ui.get_silent_available() => {
                ui.set_silent(command == "silent");
                let _ = self.sync_draft_from_ui(&ui);
                ui.invoke_focus_composer();
            }
            _ => {}
        }
    }

    pub(crate) fn on_action(&self, command: &str) {
        if self.is_closing() || self.applying.get() {
            return;
        }
        match command {
            "close" => self.close_panel(),
            #[cfg(native_media)]
            "toggle-video" => self.video_control(crate::media::player::Control::Toggle),
            #[cfg(native_media)]
            "video-files" => self.video_in_files(),
            "retry-preview" => self.retry_preview(),
            "close-preview" => {
                if let Some(ui) = self.ui.upgrade() {
                    super::pictures::clear_preview(&ui);
                    self.schedule_read();
                }
            }
            "dismiss" => self.notice.dismiss(),
            "home" if self.has_live_login() => {
                let Some(ui) = self.ui.upgrade() else { return };
                if !ui.get_home() {
                    self.close_panel();
                    let _ = self.sync_draft_from_ui(&ui);
                    self.project_dashboard(&ui);
                    ui.invoke_focus_routing();
                }
                ui.set_home(!ui.get_home());
            }
            "sort" => {
                let mut menu = Menu::new("Sort conversations");
                for (name, alpha) in [("Recent activity", false), ("Alphabetical", true)] {
                    menu.item(name, move |i| {
                        let state = i.state.borrow();
                        let Some(delta) = state.app.sort_rooms(alpha) else {
                            return;
                        };
                        let models = state.view.models();
                        drop(state);
                        i.with_busy(|| models.apply_rooms(delta));
                        if let Some(ui) = i.ui.upgrade() {
                            ui.set_alphabetical(alpha);
                        }
                    });
                }
                menu.show(self);
            }
            "refresh" => self.refresh_action(),
            "older" => self.older_action(),
            "cancel-reply" => self.cancel_reply(),
            #[cfg(all(native_media, not(target_os = "android")))]
            "voice" => self.voice(None),
            #[cfg(target_os = "android")]
            "voice" => self.request_voice(),
            #[cfg(native_media)]
            "stop-audio" => self.stop_audio(),
            "threads" => self.threads(None),
            "search" => self.search_dialog(),
            "details" => self.room_menu(None),
            "participants" => self.participants(),
            "shared" => self.browse_shared(crate::SharedTab::Recent),
            "new" => self.new_room(),
            #[cfg(native_media)]
            "call" => self.open_call(),
            #[cfg(not(native_media))]
            "call" => self.browser_call(),
            "mention" => self.edit_draft(DraftEdit::Mention),
            "edit-last" => self.edit_last(),
            "attach" => {
                if self.ui.upgrade().is_some_and(|ui| ui.get_attaching()) {
                    let cancelled = self
                        .state
                        .borrow()
                        .app
                        .login()
                        .is_some_and(|l| l.cancel_transfer());
                    if cancelled {
                        self.transfer.set(self.transfer.get().wrapping_add(1));
                        if let Some(ui) = self.ui.upgrade() {
                            ui.set_attaching(false);
                        }
                        self.notice.show("Transfer stopped. Files already uploaded or shared cannot be recalled.");
                    }
                } else {
                    self.pick_file();
                }
            }
            "accounts" => self.account_menu(),
            "diagnostics" => self.diagnostics(),
            "recover" => {
                if !self.open_recovery_list() {
                    self.notice.show(RECOVERY_UNAVAILABLE);
                }
            }
            "latest" => self.back_to_latest(),
            _ => {
                if self.has_live_login() {
                    self.notice.show(ACTION_UNAVAILABLE);
                }
            }
        }
    }

    fn account_menu(&self) {
        let Some(ui) = self.ui.upgrade() else { return };
        let prefs = ui.global::<Preferences>();
        if prefs.get_connecting() || !self.has_live_login() {
            return;
        }
        let active = prefs.get_active_id();
        let mut menu = Menu::new("Switch account");
        menu.view.wrap_choices = true;
        for account in prefs.get_accounts().iter() {
            if account.key == active {
                menu.view.info = format!("Current: {}", account.label).into();
            } else {
                menu.item(account.label, move |inner| {
                    if let Some(ui) = inner.ui.upgrade() {
                        ui.global::<Preferences>()
                            .invoke_switch_account(account.key);
                    }
                });
            }
        }
        menu.item("Add or manage accounts…", |inner| {
            if let Some(ui) = inner.ui.upgrade() {
                ui.global::<Preferences>().set_open(true);
            }
        });
        menu.show(self);
    }

    pub(super) fn refresh_action(&self) {
        if self.is_closing() {
            return;
        }
        let Some(ui) = self.ui.upgrade() else { return };
        let _ = self.sync_draft_from_ui(&ui);
        let mut state = self.state.borrow_mut();
        let Some(generation) = state.app.login().map(|l| l.generation) else {
            return;
        };
        let changes = state.app.refresh(self.now());
        drop(state);
        if let Some(changes) = changes {
            self.publish_changes(generation, changes, false);
        }
    }

    fn older_action(&self) {
        let Some(ui) = self.ui.upgrade() else { return };
        let _ = self.sync_draft_from_ui(&ui);
        let result = self.state.borrow_mut().app.older();
        self.publish_room();
        self.read_result(result);
    }

    fn cancel_reply(&self) {
        if self.is_closing() {
            return;
        }
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        let _ = self.sync_draft_from_ui(&ui);
        let target = ui.get_room_scope().target;
        let changed = self.state.borrow_mut().app.reply(&target, None);
        if changed {
            self.publish_room();
            if !self.ui_has_preedit(&ui) {
                self.schedule_read();
            }
        }
    }

    pub(crate) fn open_recovery_list(&self) -> bool {
        let state = self.state.borrow();
        let Some(login) = state.app.login().filter(|_| !state.closing) else {
            return false;
        };
        let generation = login.generation;
        let recoveries = state.app.recoveries();
        drop(state);
        if recoveries.is_empty() {
            return false;
        }
        let mut menu = Menu::new("Recovered messages");
        menu.view.info =
            "Preserved text is available for this account. Choose an item to view or restore it."
                .into();
        for entry in recoveries {
            let label = if entry.kind == RecoveryKind::FailedSend {
                "Recover unsent message"
            } else {
                "Recover draft"
            };
            let id = entry.id;
            menu.choice(
                label,
                format!("From conversation {}", entry.room),
                false,
                move |i| i.choose_recovery(generation, id),
            );
        }
        menu.item("Cancel", |_| {});
        menu.show(self);
        true
    }

    pub(crate) fn on_activate(&self, key: &str, kind: &str, detail: &str) {
        if self.is_closing() || self.applying.get() || !self.has_live_login() {
            return;
        }
        match kind {
            "reply" => self.reply_to(key),
            "link" => self.confirm_link(key, detail),
            _ => self.message_menu(key, kind, detail),
        }
    }

    pub(crate) fn on_message_action(&self, key: &str) {
        self.on_activate(key, "menu", "");
    }

    pub(super) fn with_message<T>(
        &self,
        key: &str,
        read: impl FnOnce(talk_core::application::operations::MessageActions<'_>) -> T,
    ) -> Option<T> {
        let ui = self.ui.upgrade()?;
        if ui.get_context() || self.is_closing() {
            return None;
        }
        let target = ui.get_room_scope().target;
        self.state.borrow().app.with_message(&target, key, read)
    }

    pub(super) fn row_action_available(&self, key: &str) -> bool {
        self.with_message(key, |_| ()).is_some()
    }

    pub(super) fn reply_to(&self, key: &str) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        if !ui.get_writable() || ui.get_context() {
            return;
        }
        if !self.sync_draft_from_ui(&ui) {
            self.notice.show(DRAFT_TOO_LARGE);
            return;
        }
        let target = ui.get_room_scope().target;
        let set = self.state.borrow_mut().app.reply(&target, Some(key));
        if !set {
            return;
        }
        let _ = self.with_busy(|| {
            self.project_room(&ui);
            ui.invoke_focus_composer();
        });
        self.schedule_read();
    }

    // A search context can supply displayed links and quotes, never a
    // target for a message mutation.
    pub(super) fn context_post(
        &self,
        ui: &crate::Desktop,
        key: &str,
    ) -> Option<(usize, crate::Post)> {
        if !ui.get_context() {
            return None;
        }
        let state = self.state.borrow();
        let core = state.app.login()?.session();
        if ui.get_room_scope().target != state.app.target()? || !core.timeline().allows_snippet(key)
        {
            return None;
        }
        ui.get_messages()
            .iter()
            .enumerate()
            .find(|(_, post)| post.key == key)
    }

    fn link_body(&self, ui: &crate::Desktop, key: &str) -> Option<SharedString> {
        if ui.get_context() {
            return self.context_post(ui, key).map(|(_, post)| post.body);
        }
        self.with_message(key, |row| {
            SharedString::from(models::display_body(row.message).as_ref())
        })
    }

    fn confirm_link(&self, key: &str, url: &str) {
        if !talk_api::server::is_safe_external_http_url(url) {
            return;
        }
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        let Some(room) = self.current_token() else {
            return;
        };
        let Some(body) = self.link_body(&ui, key) else {
            return;
        };
        let target = ui.get_room_scope().target;
        let context = ui.get_context();
        let mut menu = self.menu(&room, "Open in browser?");
        menu.panel.link_confirmation = true;
        menu.panel.results = context;
        menu.panel.message = Some(key.to_owned());
        menu.view.info = url.into();
        for (label, copy) in [("Open in browser", false), ("Copy link address", true)] {
            let key = key.to_owned();
            let url = menu.view.info.clone();
            let target = target.clone();
            let body = body.clone();
            menu.item(label, move |i| {
                let Some(ui) = i.ui.upgrade() else { return };
                if ui.get_room_scope().target != target
                    || ui.get_context() != context
                    || i.link_body(&ui, &key).as_ref() != Some(&body)
                    || !talk_api::server::is_safe_external_http_url(&url)
                {
                    return;
                }
                if copy {
                    i.copy_text(&url);
                } else if !i.browser.open(&url) {
                    i.notice.show(COULD_NOT_OPEN_BROWSER);
                }
            });
        }
        menu.item("Cancel", |_| {});
        menu.show(self);
    }

    pub(crate) fn on_mention_query(&self) {
        if self.is_closing() || self.applying.get() || !self.has_live_login() {
            return;
        }
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        if self.ui_has_preedit(&ui) {
            return;
        }
        let pending_restore = {
            let state = self.state.borrow();
            state.app.login().is_some() && (state.restore_selection || state.deferred_composer)
        };
        if pending_restore {
            let _ = self.sync_draft_from_ui(&ui);
            self.publish_room();
        }
        self.queue_mentions(&ui);
    }

    pub(crate) fn on_choose(&self, index: i32) {
        self.invoke_menu(Some(index));
    }

    fn choose_recovery(&self, generation: u64, id: RecoveryId) {
        if self.is_closing() || !self.state.borrow().current(generation) {
            self.notice.show(RECOVERY_UNAVAILABLE);
            return;
        }
        let Some(ui) = self.ui.upgrade() else { return };
        // Never overwrite input typed while the list was open.
        if ui.get_writable()
            && !ui.get_context()
            && !self.ui_has_preedit(&ui)
            && self.sync_draft_from_ui(&ui)
        {
            let target = ui.get_room_scope().target;
            if self
                .state
                .borrow_mut()
                .app
                .restore_recovery(&target, id)
                .is_ok()
            {
                self.state.borrow_mut().restore_selection = true;
                self.publish_room();
                self.notice.show(RECOVERY_RESTORED);
                self.schedule_read();
                return;
            }
        }
        let state = self.state.borrow();
        let Some((info, text)) = state.app.recovery(id) else {
            drop(state);
            self.notice.show(RECOVERY_UNAVAILABLE);
            return;
        };
        // Neutral viewing neither consumes the entry nor stores text in a handler.
        let mut menu = Menu::new(if info.kind == RecoveryKind::FailedSend {
            "Unsent message"
        } else {
            "Preserved draft"
        });
        menu.view.info = format!(
            "From conversation {}. This text is kept outside every conversation draft.",
            info.room
        )
        .into();
        menu.view.multiline = true;
        menu.view.read_only = true;
        menu.initial = text.into();
        drop(state);
        menu.choice("Discard…", "", true, move |i| {
            let mut confirm = Menu::new("Discard recovered text?");
            confirm.view.info = "This permanently removes the retained copy.".into();
            confirm.choice("Discard", "", true, move |i| {
                if i.state.borrow().current(generation) {
                    i.state.borrow_mut().app.discard_recovery(id);
                    i.close_panel();
                }
            });
            confirm.item("Cancel", |_| {});
            confirm.show(i);
        });
        menu.show(self);
    }
}
