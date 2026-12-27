//! Applying core session updates to authoring state and UI publication.

use talk_core::application::{AccountChange, Changes, Notice};
use talk_core::composer::SwitchOutcome;

use crate::viewport::{SavedPosition, Target};

use super::coordinator::{
    COULD_NOT_LOAD, DRAFT_OVERSIZED_LOST, DRAFT_SWITCH_REFUSED, Inner, RECOVERY_LOST,
    RECOVERY_SAVED, SEND_RECOVERY_SAVED, SEND_UNCONFIRMED,
};
use super::publish::{apply_room_transients_cleared, clear_room_panel};
use super::state::State;

pub(super) fn note_switch(outcome: &SwitchOutcome, notices: &mut Vec<&'static str>) {
    if outcome.recovered_oversized || outcome.displaced_recovered > 0 {
        notices.push(RECOVERY_SAVED);
    }
    if outcome.lost_oversized || outcome.displaced_lost > 0 {
        notices.push(if outcome.lost_oversized {
            DRAFT_OVERSIZED_LOST
        } else {
            RECOVERY_LOST
        });
    }
    if outcome.refused_oversized_draft {
        notices.push(DRAFT_SWITCH_REFUSED);
    }
}

impl Inner {
    pub(super) fn publish_changes(&self, generation: u64, changes: Changes, live: bool) {
        match changes.account {
            AccountChange::Disconnected { previous, rejected } => {
                let (login, outcome) = *previous;
                self.finish_disconnect(login, outcome, rejected);
                return;
            }
            AccountChange::Drained => {
                if self.is_closing() {
                    self.schedule_finish_notification();
                } else {
                    self.start_pending();
                }
                return;
            }
            AccountChange::Timers { push } => {
                self.apply_poll_timer(changes.poll);
                self.apply_timer(&self.timers.push, push, Self::flush_push);
                return;
            }
            AccountChange::None => {}
        }
        let Changes {
            account: _,
            update,
            capabilities_changed,
            flush_tail,
            composer_changed,
            active_changed,
            read_through,
            restore_selection,
            present_recovery,
            switch,
            alerts,
            snippets_changed,
            notices: messages,
            poll,
            sidebar,
            open,
        } = changes;
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        // A delayed read can remove a divider after the user scrolls up.
        let rows_changed = !update.rows.is_empty();
        let keep_position = read_through.is_some()
            && !ui.get_context()
            && !ui.get_at_end()
            && !self.viewport.pending();
        let mut before_pos = (rows_changed || keep_position)
            .then(|| self.viewport.capture())
            .flatten();

        let mut notices: Vec<&'static str> = Vec::new();

        if update.history_limited {
            notices.push("Some older messages or reactions may be missing. Reopen this conversation to refresh its history.");
        }
        for message in messages {
            notices.push(match message {
                Notice::Scheduled => "Message scheduled.",
                Notice::Unconfirmed => SEND_UNCONFIRMED,
                Notice::UnsentSaved => SEND_RECOVERY_SAVED,
                Notice::Saved => RECOVERY_SAVED,
                Notice::Lost => RECOVERY_LOST,
                Notice::LoadFailed => COULD_NOT_LOAD,
                Notice::MarkerFailed => "Read status could not be updated.",
                Notice::SettingFailed => {
                    use slint::ComponentHandle;
                    ui.global::<crate::Preferences>()
                        .set_save_error("Could not save Talk settings.".into());
                    continue;
                }
            });
        }
        if let Some(switch) = switch {
            note_switch(&switch, &mut notices);
        }
        let messages_changed = !update.withdrawn.is_empty() || !update.changed.is_empty();
        let clear_transients = active_changed || ui.get_context() && messages_changed;
        let mut panel_changed = clear_transients;
        let mut refresh_search = false;
        let reload_section;
        let preview_expired;
        let mut restore_target: Option<Target> = None;
        let rooms_changed = !update.rooms.is_empty();
        let models;
        {
            let mut state = self.state.borrow_mut();
            if restore_selection {
                state.restore_selection = true;
            }
            if active_changed {
                if std::mem::take(&mut state.ui_draft_oversized) {
                    notices.push(RECOVERY_LOST);
                }
                state.restore_selection = false;
                state.force_composer_clear = true;
                state.panel = None;
            }
            let State {
                app, view, panel, ..
            } = &mut *state;
            let Some(login) = app.login() else {
                return;
            };
            let core = login.session();
            for token in &update.lost_rooms {
                view.forget(token);
            }
            if let Some(menu) = panel {
                let current = menu.keep_open(login);
                if clear_transients
                    || !current
                    || menu.results && (snippets_changed || messages_changed)
                    || menu.message.as_ref().is_some_and(|key| {
                        update.withdrawn.contains(key) || update.changed.contains(key)
                    })
                {
                    // Discard every old result and action, but keep the input
                    // when the same conversation is still readable.
                    refresh_search = current
                        && ui.get_panel_view().message_search
                        && core.ready_conversation().is_some();
                    *panel = None;
                    panel_changed = !refresh_search;
                }
            }
            if let Some(active) = core.active_room() {
                if view
                    .position(active)
                    .is_some_and(|a| update.withdrawn.iter().any(|id| id == a.id.as_str()))
                    || (rows_changed && core.timeline().is_empty())
                {
                    view.forget(active);
                }
                if !active_changed
                    && (rows_changed || before_pos.is_some())
                    && !core.timeline().is_empty()
                {
                    // When a deletion removes the top visible post, keep the
                    // next surviving post in view instead of jumping to today.
                    if let Some(SavedPosition::Message(anchor)) = &mut before_pos
                        && update.withdrawn.iter().any(|id| id == anchor.id.as_str())
                    {
                        let rows = core.timeline().rows();
                        let next = rows.partition_point(|m| {
                            !talk_core::timeline::id_before(&anchor.id, &m.id)
                        });
                        if let Some(row) = rows[next..].iter().find(|row| !row.deleted) {
                            anchor.id = row.id.as_str().into();
                            anchor.offset = 0.0;
                        }
                    }
                    if let Some(position) = before_pos {
                        view.remember(&core, active, position);
                    }
                    restore_target = Some(view.target(&core));
                }
            }
            preview_expired = super::pictures::preview_expired(&ui, login);
            reload_section = panel.is_none()
                && core.ready_conversation().is_some()
                && core.capabilities().is_some()
                && !ui.get_panel_view().section.is_empty();
            models = view.models();
        }
        let cancel_viewport = active_changed || rows_changed && restore_target.is_none();
        // Live rows and peer receipts do not change the editor, preferences
        // or room permissions. Context exit and changed replies still need them.
        let rows_only = live && !composer_changed && !clear_transients;
        if live && composer_changed && !clear_transients {
            let _ = self.sync_draft_from_ui(&ui);
        }
        if refresh_search {
            self.search_messages(&ui.get_value(), false);
        }
        let _ = self.with_busy(|| {
            if preview_expired {
                super::pictures::clear_preview(&ui);
            }
            if rooms_changed {
                models.apply_rooms(update.rooms);
            }
            if let Some(through) = read_through {
                models.confirm_read(&through);
            }
            if rows_changed {
                if !clear_transients && !ui.get_context() && !ui.get_at_end() {
                    let first = ui.get_first_new();
                    if live || !first.is_empty() {
                        ui.set_first_new(models.first_incoming(&first));
                    }
                }
                models.apply_rows(update.rows);
            }
            if clear_transients {
                if ui.get_context() {
                    ui.set_messages(models.message_handle());
                }
                apply_room_transients_cleared(&ui);
            }
            if rows_only {
                if ui.get_home() && (rooms_changed || !update.lost_rooms.is_empty()) {
                    self.project_dashboard(&ui);
                }
                let previous = ui.get_seen_id();
                let (seen, unread) = {
                    let state = self.state.borrow();
                    let Some(login) = state.app.login() else {
                        return;
                    };
                    let core = login.session();
                    let seen = talk_core::sync::seen_id(&core, false).unwrap_or_default();
                    (
                        (previous.as_str() != seen).then(|| slint::SharedString::from(seen)),
                        core.rooms().unread_total(),
                    )
                };
                if let Some(seen) = seen {
                    ui.set_seen_id(seen);
                }
                if ui.get_unread_total() != unread {
                    ui.set_unread_total(unread);
                }
            } else if !capabilities_changed {
                self.project_room(&ui);
            }
            if panel_changed {
                self.next_lookup();
                clear_room_panel(&ui, !active_changed);
            }
            if cancel_viewport {
                self.viewport.cancel();
            } else if !ui.get_context()
                && let Some(target) = restore_target
            {
                self.viewport.restore(target);
            }
        });
        if active_changed {
            self.stop_read();
        }
        self.apply_poll_timer(poll);
        self.apply_timer(&self.timers.sidebar, sidebar, Self::on_sidebar_tick);
        if capabilities_changed {
            self.stop_read();
            self.publish_capabilities();
        }
        if reload_section {
            let panel = ui.get_panel_view();
            match panel.section.as_str() {
                "participants" if ui.get_room_view().participants => self.participants(),
                "shared" => self.refresh_shared(panel.shared_tab, &panel.shared_kind),
                _ => self.room_menu(None),
            }
        }
        for text in notices {
            // The empty state already explains the failed first load and
            // exposes the retry action. Leave other notices visible.
            if text == COULD_NOT_LOAD
                && matches!(
                    ui.get_room_view().list_state,
                    crate::ListState::Failed | crate::ListState::Retrying
                )
            {
                continue;
            }
            self.notice.show(text);
        }
        if flush_tail {
            self.flush_tail(generation);
        }
        self.schedule_read();
        if let Some(room) = open
            && self.state.borrow().current(generation)
        {
            self.select_token(&room.token, room.explicit);
        }
        if snippets_changed && self.state.borrow().current(generation) && ui.get_context() {
            self.back_to_latest();
        }
        self.alert(generation, !update.full_room_list, alerts);
        if present_recovery && !self.is_closing() {
            let _ = self.open_recovery_list();
        }
    }
}
