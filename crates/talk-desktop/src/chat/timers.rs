//! Slint event-loop timers for the coordinator. All callbacks hold only a
//! weak reference and revalidate the current login generation.

use slint::{Timer, TimerMode};
use talk_core::sync::ACTIVITY_CHECK;

use super::coordinator::Inner;
use talk_core::application::{PollTimer, TimerAction};

#[derive(Default)]
pub(crate) struct Timers {
    pub push: Timer,
    pub sidebar: Timer,
    pub poll: Timer,
    pub read: Timer,
    pub(super) logged_view: std::cell::Cell<Option<talk_core::sync::ReadingView>>,
    pub activity: Timer,
    pub finish: Timer,
}

impl Timers {
    pub(crate) fn stop_all(&self) {
        self.push.stop();
        self.sidebar.stop();
        self.poll.stop();
        self.read.stop();
        self.logged_view.set(None);
        self.activity.stop();
        // `finish` is deliberately not stopped here: shutdown schedules its
        // single asynchronous acknowledgement through this timer.
    }
}

impl Inner {
    pub(crate) fn start_activity_timer(&self, generation: u64) {
        let weak = self.me.clone();
        self.timers
            .activity
            .start(TimerMode::Repeated, ACTIVITY_CHECK, move || {
                if let Some(inner) = weak.upgrade() {
                    inner.update_activity(Some(generation));
                }
            });
    }

    pub(super) fn apply_poll_timer(&self, timer: PollTimer) {
        self.apply_timer(&self.timers.poll, timer, Self::on_poll_tick);
    }

    pub(super) fn apply_timer<T: Copy + 'static>(
        &self,
        timer: &Timer,
        action: TimerAction<T>,
        fired: impl Fn(&Self, T) + 'static,
    ) {
        match action {
            TimerAction::Keep => {}
            TimerAction::Stop => timer.stop(),
            TimerAction::Start(token, delay) => {
                let weak = self.me.clone();
                timer.start(TimerMode::SingleShot, delay, move || {
                    if let Some(inner) = weak.upgrade() {
                        fired(&inner, token);
                    }
                });
            }
        }
    }
}
