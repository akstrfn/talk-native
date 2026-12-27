//! Bridge driver completions and timer callbacks to the application.
use talk_core::application::{PollWake, ReadFailure};

use super::{
    coordinator::{COULD_NOT_LOAD, Inner},
    publish::presence,
};
use crate::driver::DriverEvent;

impl Inner {
    pub(crate) fn has_live_login(&self) -> bool {
        let state = self.state.borrow();
        !state.closing && state.app.login().is_some()
    }

    pub(super) fn read_result(&self, failure: Option<ReadFailure>) {
        let Some(failed) = failure else { return };
        #[cfg(test)]
        self.refused_reads.borrow_mut().push(failed.request);
        self.apply_poll_timer(failed.poll);
        if failed.notify {
            self.notice.show(COULD_NOT_LOAD);
        }
    }

    pub(crate) fn on_driver_event(&self, event: DriverEvent) {
        let generation = event.generation();
        let push = || {
            self.state
                .borrow()
                .app
                .login()
                .is_some_and(|l| l.push_connected())
        };
        let before = matches!(event, DriverEvent::Push { .. }).then(push);
        let current = self.state.borrow().current(generation);
        if current {
            crate::logging::driver(&event);
        }
        let ui = self.ui.upgrade();
        let seen = ui
            .as_ref()
            .filter(|_| current && crate::logging::detailed())
            .map(|ui| ui.get_seen_id());
        let live = event.preserves_editor(ui.as_ref().is_some_and(|ui| ui.get_context()));
        if !live
            && current
            && let Some(ui) = &ui
        {
            let _ = self.sync_draft_from_ui(ui);
        }
        let mode = ui
            .as_ref()
            .map(|ui| self.alert_mode(ui))
            .unwrap_or_default();
        let connected = matches!(event, DriverEvent::Ready { result: Ok(_), .. });
        let changes = self.state.borrow_mut().app.receive(event, mode, self.now());
        if let Some(changes) = changes {
            if connected && let Some(ui) = &ui {
                ui.set_account_photo(
                    self.photo(talk_core::Application::account_avatar)
                        .unwrap_or_default(),
                );
            }
            if let Some(online) = before
                && online != push()
            {
                crate::logging::event(if online {
                    "push disconnected"
                } else {
                    "push connected"
                });
            }
            self.publish_changes(generation, changes, live);
            if let (Some(before), Some(ui)) = (seen, ui) {
                let after = ui.get_seen_id();
                if before != after {
                    crate::logging::event(if after.is_empty() {
                        "seen indicator cleared"
                    } else {
                        "seen indicator updated"
                    });
                }
            }
        }
    }

    pub(super) fn flush_push(&self, generation: u64) {
        let Some(ui) = self.ui.upgrade() else { return };
        let result = self
            .state
            .borrow_mut()
            .app
            .push_due(generation, ui.get_context(), self.now());
        self.read_result(result);
    }

    pub(super) fn flush_tail(&self, generation: u64) {
        let Some(ui) = self.ui.upgrade() else { return };
        let result = self
            .state
            .borrow_mut()
            .app
            .flush_tail(generation, ui.get_context());
        self.read_result(result);
    }

    pub(crate) fn update_activity(&self, tick: Option<u64>) {
        let activity = self
            .state
            .borrow_mut()
            .app
            .update_activity(tick, self.now());
        if let Some(activity) = activity
            && let Some(ui) = self.ui.upgrade()
        {
            self.with_busy(|| ui.set_presence(presence(activity)));
        }
    }

    pub(super) fn on_sidebar_tick(&self, generation: u64) {
        let next = self
            .state
            .borrow_mut()
            .app
            .sidebar_due(generation, self.now());
        if let Some((timer, failed)) = next {
            self.apply_timer(&self.timers.sidebar, timer, Self::on_sidebar_tick);
            self.read_result(failed);
            if self
                .ui
                .upgrade()
                .is_some_and(|ui| ui.get_room_view().list_state != crate::ListState::Ready)
            {
                self.publish_room();
            }
        }
    }

    pub(super) fn on_poll_tick(&self, wake: PollWake) {
        let result = self.state.borrow_mut().app.poll_due(wake);
        self.read_result(result);
    }
}
