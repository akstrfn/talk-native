//! Search the active conversation and navigate to messages or temporary context.

use super::{commands::Menu, coordinator::Inner};
use crate::{
    Desktop,
    models::{self, text},
    viewport::Target,
};
use slint::{ModelRc, TimerMode, VecModel};
use std::time::Duration;
use talk_api::Message;
use talk_core::application::operations;

impl Menu {
    pub(super) fn message_result(&mut self, message: &Message, label: &str) {
        let id = message.id.clone();
        self.choice(
            label,
            text::result_details(&message.author_display_name, message.timestamp),
            false,
            move |i| i.context_for(id),
        );
    }
}

impl Inner {
    pub(super) fn search_dialog(&self) {
        let Some(room) = self.current_token() else {
            return;
        };
        self.search_form(&room, "").show(self);
    }

    fn search_form(&self, room: &str, term: &str) -> Menu {
        let mut menu = self.menu(room, "Search messages");
        menu.view.message_search = true;
        menu.input(
            "Search this conversation",
            term,
            "Search server",
            |i, input| i.search_messages(&input, true),
        );
        menu
    }

    /// Replacing or closing the panel drops its timer. Only an explicit
    /// submission sends the search term to the server.
    pub(super) fn queue_message_search(&self) {
        let state = self.state.borrow();
        let Some(panel) = &state.panel else { return };
        let weak = self.me.clone();
        panel.search_timer.start(
            TimerMode::SingleShot,
            Duration::from_millis(120),
            move || {
                let Some(inner) = weak.upgrade() else { return };
                let Some(ui) = inner.ui.upgrade() else { return };
                let view = ui.get_panel_view();
                let input = ui.get_value();
                if view.message_search && view.search_term != input {
                    inner.search_messages(&input, false);
                }
            },
        );
    }

    pub(super) fn search_messages(&self, input: &str, server: bool) {
        let Some(room) = self.current_token() else {
            return;
        };
        let mut menu = self.search_form(&room, input);
        let term = input.trim();
        if term.is_empty() {
            if server {
                menu.view.info = "Enter a word or phrase to search for.".into();
            }
            return menu.show(self);
        }
        menu.panel.results = true;
        menu.view.search_term = input.into();
        let lower = term.to_lowercase();
        let Some(session) = self.session() else {
            return;
        };
        let mut displayed = std::collections::HashSet::new();
        for (msg, label) in models::loaded_matches(session.borrow().timeline(), &lower).take(50) {
            if server {
                displayed.insert(msg.id.clone());
            }
            menu.message_result(msg, &text::search_preview(label, &lower));
        }
        if !server {
            menu.view.info = match menu.choices.len() {
                0 => "No matches in loaded messages.".into(),
                1 => "1 match in loaded messages".into(),
                50 => "Showing the first 50 matches in loaded messages".into(),
                n => format!("{n} matches in loaded messages").into(),
            };
            return menu.show(self);
        }
        menu.view.info = "Searching the server…".into();
        menu.show(self);
        let work = operations::search(self.destination(&room), term.to_owned());
        if !self.run_action(work, move |i, result| {
            let Some(session) = i.session() else { return };
            let mut more = Menu::default();
            if let Ok(hits) = &result {
                for (msg, label) in
                    models::additional_matches(session.borrow().timeline(), hits, &lower, displayed)
                        .take(25)
                {
                    more.message_result(msg, &text::search_preview(label, &lower));
                }
            }
            more.append_search(i, result.is_ok());
        }) {
            Menu::default().append_search(self, false);
        }
    }

    fn cancel_pending_jump(&self, ui: &Desktop) {
        // A visible panel already superseded the jump and may have its own lookup.
        if ui.get_panel().is_empty() {
            self.next_lookup();
        }
    }

    // Context is a temporary projection, never part of chat history or the warm cache.
    pub(super) fn context_for(&self, id: String) {
        let Some(room) = self.current_token() else {
            return;
        };
        let Some(s) = self.session() else {
            return;
        };
        let Some(ui) = self.ui.upgrade() else { return };
        if let Some((row, post)) = self.context_post(&ui, &id) {
            self.cancel_pending_jump(&ui);
            ui.set_focus_id(post.key.clone());
            self.viewport.restore(Target::message(post.key, row, 0.0));
            return;
        }
        let loaded = s.borrow().timeline().row_index(&id);
        if let Some(row) = loaded {
            if ui.get_context() {
                self.back_to_latest();
            } else {
                self.cancel_pending_jump(&ui);
            }
            ui.set_focus_id(id.as_str().into());
            let weak = self.ui.clone();
            self.highlight_timer
                .start(TimerMode::SingleShot, Duration::from_secs(3), move || {
                    if let Some(ui) = weak.upgrade()
                        && !ui.get_context()
                    {
                        ui.set_focus_id(Default::default());
                    }
                });
            self.viewport
                .restore(Target::message(id.as_str(), row, 0.0));
            return;
        }
        if ui.get_docked() {
            self.close_panel();
        }
        let query = id.clone();
        self.api(
            operations::context(self.destination(&room), query),
            move |i, page| {
                let Some(ui) = i.ui.upgrade() else { return };
                let Some(s) = i.session() else {
                    return;
                };
                if i.ui_has_preedit(&ui) || !i.sync_draft_from_ui(&ui) || !ui.get_panel().is_empty()
                {
                    return;
                }
                let rows = s.borrow().timeline().context_rows(page.messages);
                let Some(row) = rows.iter().position(|m| m.id == id && !m.deleted) else {
                    i.notice.show("Message unavailable.");
                    return;
                };
                let now = text::now_timestamp();
                let user = s.borrow().account().user_id.clone();
                let posts = rows
                    .iter()
                    .enumerate()
                    .map(|(n, m)| {
                        models::post_row(n, m, n.checked_sub(1).map(|p| &rows[p]), "", &user, now)
                    })
                    .collect::<Vec<_>>();
                i.stop_read();
                i.viewport.cancel();
                ui.set_context(true);
                ui.set_focus_id(id.as_str().into());
                ui.set_messages(ModelRc::new(VecModel::from(posts)));
                i.viewport.restore(Target::message(id.as_str(), row, 0.0));
            },
        );
    }

    pub(super) fn back_to_latest(&self) {
        let Some(ui) = self.ui.upgrade() else { return };
        self.cancel_pending_jump(&ui);
        let state = self.state.borrow();
        let Some(login) = state.app.login().filter(|_| !state.closing) else {
            return;
        };
        let generation = login.generation;
        let models = state.view.models();
        drop(state);
        ui.set_messages(models.message_handle());
        ui.set_context(false);
        ui.set_focus_id(Default::default());
        self.publish_room();
        self.viewport.latest();
        self.schedule_read();
        self.flush_tail(generation);
    }
}
