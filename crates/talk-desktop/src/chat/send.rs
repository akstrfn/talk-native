//! Forward committed editor input with the target bound by the displayed room.
use chrono::{Datelike, Local, NaiveDateTime, Timelike};
use slint::ComponentHandle;
use talk_core::composer::SendError;

use super::coordinator::{DRAFT_TOO_LARGE, Inner, editor_input};
use crate::Preferences;

impl Inner {
    pub(super) fn schedule_dialog(&self) {
        let (Some(token), Some(ui)) = (self.current_token(), self.ui.upgrade()) else {
            return;
        };
        let room = ui.get_room_view();
        let target = ui.get_room_scope().target;
        let text = ui.get_draft();
        if !room.can_schedule
            || !room.can_send
            || text.trim().is_empty()
            || self.ui_has_preedit(&ui)
        {
            return;
        }
        let reply = self.state.borrow().app.draft().reply.clone();
        let silent = ui.get_silent();
        let default = Local::now() + chrono::Duration::hours(1);
        let mut menu = self.menu(&token, "Send later");
        let delivery = if silent {
            " · Without notification"
        } else {
            ""
        };
        menu.view.info = format!("To {} · Local time{delivery}", room.heading).into();
        menu.view.schedule_date = crate::Date {
            year: default.year(),
            month: default.month() as i32,
            day: default.day() as i32,
        };
        menu.view.schedule_time = crate::Time {
            hour: default.hour() as i32,
            minute: default.minute() as i32,
            second: 0,
        };
        menu.input("", "", "", move |inner, value| {
            let Some(ui) = inner.ui.upgrade() else { return };
            if ui.get_draft() != text
                || ui.get_silent() != silent
                || inner.state.borrow().app.draft().reply != reply
            {
                inner
                    .notice
                    .show("Message changed. Choose Send later again.");
                return;
            }
            let Some(when) = NaiveDateTime::parse_from_str(&value, "%Y-%m-%d %H:%M")
                .ok()
                .and_then(|v| v.and_local_timezone(Local).single())
                .filter(|v| *v > Local::now())
            else {
                inner.notice.show("Choose an unambiguous future time.");
                return;
            };
            inner.send_at(&target, Some(when.timestamp()));
        });
        menu.show(self);
    }

    pub(super) fn on_send(&self, target: &str) {
        self.send_at(target, None);
    }

    fn send_at(&self, target: &str, when: Option<i64>) {
        let Some(ui) = self.ui.upgrade() else { return };
        if self.is_closing()
            || ui.get_paste_pending()
            || self.ui_has_preedit(&ui)
            || ui.get_room_scope().target.as_str() != target
            || !ui.get_writable()
            || ui.get_modal()
            || ui.global::<Preferences>().get_open()
        {
            return;
        }
        let text = ui.get_draft();
        if text.len() > talk_core::composer::DRAFT_BUDGET {
            let _ = self.sync_draft_from_ui(&ui);
            self.notice.show(DRAFT_TOO_LARGE);
            return;
        }
        let input = editor_input(&ui, &text);
        let result = self.state.borrow_mut().app.send_at(target, input, when);
        match result {
            Ok(timer) => {
                crate::logging::event("send queued");
                self.state.borrow_mut().ui_draft_oversized = false;
                if when.is_some() {
                    self.notice.show("Scheduling message…");
                }
                self.apply_poll_timer(timer);
                self.publish_room();
                if when.is_none() {
                    // Follow this send from older history. Scrolling again
                    // before the acknowledgement still takes precedence.
                    self.viewport.cancel_pending();
                    ui.invoke_latest();
                }
                self.schedule_read();
            }
            Err(SendError::RecoveryBudget) => self.notice.show(DRAFT_TOO_LARGE),
            Err(SendError::EmptyDraft | SendError::PreeditActive) => {}
            Err(_) if when.is_some() => self.notice.show("Message could not be scheduled."),
            Err(_) => self.notice.show("Message not sent. Please try again."),
        }
    }
}
