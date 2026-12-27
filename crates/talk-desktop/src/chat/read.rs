//! Report Slint's current reading conditions to the application.

use slint::ComponentHandle;
use talk_core::application::TimerAction;
use talk_core::sync::{ReadTimer, ReadingView};

use super::coordinator::Inner;
use crate::logging;

impl Inner {
    pub(crate) fn reading_view(&self) -> Option<ReadingView> {
        let ui = self.ui.upgrade()?;
        let preferences = ui.global::<crate::Preferences>();
        Some(ReadingView {
            window_visible: ui.window().is_visible() && !ui.window().is_minimized(),
            focused: ui.get_reading_focus() && !ui.get_backgrounded(),
            chat_visible: ui.get_chat_visible(),
            at_bottom: ui.get_at_end(),
            modal: ui.get_modal() || ui.get_attaching(),
            preferences: preferences.get_open(),
            context: ui.get_context(),
        })
    }

    pub(crate) fn schedule_read(&self) {
        self.update_read(self.reading_view().unwrap_or_default());
    }

    pub(crate) fn stop_read(&self) {
        self.update_read(ReadingView::default());
    }

    fn update_read(&self, view: ReadingView) {
        let action = self.state.borrow_mut().app.schedule_read(view, self.now());
        self.set_read_timer(view, action, false);
    }

    fn on_read_tick(&self, timer: ReadTimer) {
        let view = self.reading_view().unwrap_or_default();
        let action = self
            .state
            .borrow_mut()
            .app
            .read_due(timer, view, self.now());
        self.set_read_timer(view, action, true);
    }

    fn set_read_timer(&self, view: ReadingView, action: TimerAction<ReadTimer>, fired: bool) {
        if logging::detailed() {
            // Repeated polls with the same reading conditions are silent.
            let previous = self.timers.logged_view.replace(Some(view));
            if previous != Some(view)
                && (view.chat_visible || previous.is_some_and(|v| v.chat_visible))
            {
                logging::reading_view(view);
            }
            if fired {
                logging::event("read timer fired");
            }
            match &action {
                TimerAction::Start(_, delay) => logging::read_scheduled(*delay),
                TimerAction::Stop if !fired && self.timers.read.running() => {
                    logging::event("read timer cancelled");
                }
                _ => {}
            }
        }
        self.apply_timer(&self.timers.read, action, Self::on_read_tick);
    }
}
