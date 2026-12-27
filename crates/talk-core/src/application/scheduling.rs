//! Decisions about timers and request admission stay with the login.
//! The host supplies the clock, visible view and timer callbacks.
use super::{Application, Login, PollWake, PollWakeKind};
use crate::{
    driver::Refusal,
    session::{Completion, Effect, RequestHandle, RequestKind},
    sync::{
        ActivityState, FireOutcome, ManualKind, MarkerHandle, MarkerKind, POLL_SLOW, PUSH_DELAY,
        ReadTimer, ReadingView,
    },
};
use std::time::{Duration, Instant};

#[derive(Default)]
pub enum TimerAction<T> {
    #[default]
    Keep,
    Stop,
    Start(T, Duration),
}

pub type PollTimer = TimerAction<PollWake>;

/// Only admission failures need immediate host feedback. The matching
/// request is settled in core and a rejected poll may be retried quietly.
pub struct ReadFailure {
    pub request: RequestHandle,
    pub poll: PollTimer,
    pub notify: bool,
}

impl ReadFailure {
    // Keep the tail retry even when the sidebar also failed. Quiet polls
    // must not suppress a room-list error.
    fn combine(rooms: Option<Self>, tail: Option<Self>) -> Option<Self> {
        let Some(mut tail) = tail else { return rooms };
        tail.notify |= rooms.is_some();
        Some(tail)
    }
}

impl Application {
    pub fn update_activity(&mut self, tick: Option<u64>, now: Instant) -> Option<ActivityState> {
        let login = self.login.as_mut()?;
        let changed = match tick {
            Some(generation) if generation != login.generation => return None,
            Some(_) => login.activity.check(now),
            None => login.activity.input(now),
        };
        changed.then(|| login.activity.state())
    }

    pub fn sidebar_due(
        &mut self,
        generation: u64,
        now: Instant,
    ) -> Option<(TimerAction<u64>, Option<ReadFailure>)> {
        let login = self.current_login(generation)?;
        let failed = if login.sidebar.tick(now) {
            // Retry once on a normal reconciliation after losing a working
            // socket. Never loop on a failed handshake or bypass a 429.
            if login.push_retry_at.is_some_and(|due| now >= due) {
                login.start_push();
            }
            login.refresh_rooms(now)
        } else {
            None
        };
        Some((login.sidebar_timer(now), failed))
    }

    /// Each timer carries a single-use token, including retries of the same selection.
    pub fn poll_due(&mut self, wake: PollWake) -> Option<ReadFailure> {
        let login = self.current_login(wake.generation)?;
        if !login.ready || login.poll_wake != Some(wake) {
            return None;
        }
        login.poll_wake = None;
        let mut core = login.session.borrow_mut();
        if core.selection() != Some(wake.selection) {
            return None;
        }
        let effect = if core.fresh_loaded() {
            core.request_poll()
        } else {
            core.request_history()
        }?;
        drop(core);
        login.dispatch_read(effect)
    }

    pub fn older(&mut self) -> Option<ReadFailure> {
        let login = self.login.as_mut()?;
        let effect = login.session.borrow_mut().request_older()?;
        login.dispatch_read(effect)
    }

    /// A confirmed mutation invalidates both the room summary and any
    /// pre-write history. A running cooldown still owns the next retry.
    pub fn refresh_after_write(&mut self, now: Instant) -> Option<ReadFailure> {
        let login = self.login.as_mut()?;
        let rooms = login.refresh_rooms(now);
        if login.retry_active() {
            return rooms;
        }
        let effect = login.session.borrow_mut().invalidate_tail();
        ReadFailure::combine(rooms, effect.and_then(|e| login.dispatch_read(e)))
    }

    pub fn push_due(
        &mut self,
        generation: u64,
        in_context: bool,
        now: Instant,
    ) -> Option<ReadFailure> {
        let login = self.current_login(generation)?;
        if !login.poll.push_due() {
            return None;
        }
        let rooms = login.refresh_rooms(now);
        ReadFailure::combine(rooms, login.flush_tail(in_context))
    }

    pub fn flush_tail(&mut self, generation: u64, in_context: bool) -> Option<ReadFailure> {
        self.current_login(generation)?.flush_tail(in_context)
    }

    /// The returned handle identifies an already settled dispatch refusal.
    pub fn manual_marker(
        &mut self,
        token: &str,
        kind: ManualKind,
        in_context: bool,
    ) -> Option<MarkerHandle> {
        let login = self.login.as_mut()?;
        let handle =
            login
                .markers
                .begin_manual(&login.session.borrow(), token, kind, in_context)?;
        login.driver.mark(&handle).err()?;
        login
            .markers
            .finish_manual(&login.session.borrow(), &handle, false);
        Some(handle)
    }

    /// The host supplies view flags whenever focus, visibility or the displayed
    /// conversation changes. Core keeps one deadline per eligible tail.
    pub fn schedule_read(&mut self, view: ReadingView, now: Instant) -> TimerAction<ReadTimer> {
        let Some(login) = &mut self.login else {
            return TimerAction::Stop;
        };
        let previous = login.markers.timer();
        match login.markers.schedule(&login.session.borrow(), view, now) {
            Some(timer) if previous == Some(timer) => TimerAction::Keep,
            Some(timer) => TimerAction::Start(timer, timer.delay(now)),
            None => TimerAction::Stop,
        }
    }

    pub fn read_due(
        &mut self,
        expected: ReadTimer,
        view: ReadingView,
        now: Instant,
    ) -> TimerAction<ReadTimer> {
        let Some(login) = &mut self.login else {
            return TimerAction::Stop;
        };
        if login.markers.timer() != Some(expected) {
            return TimerAction::Keep;
        }
        let outcome = login
            .markers
            .fire(&login.session.borrow(), view, &expected, now);
        match outcome {
            FireOutcome::Cancelled => {}
            FireOutcome::Reschedule(timer) => return TimerAction::Start(timer, timer.delay(now)),
            FireOutcome::Issue(handle) => {
                if login.driver.mark(&handle).is_err() && login.finish_marker(&handle, false, now) {
                    return self.schedule_read(view, now);
                }
            }
        }
        TimerAction::Stop
    }
}

impl Login {
    pub(super) fn sidebar_timer(&self, now: Instant) -> TimerAction<u64> {
        TimerAction::Start(self.generation, self.sidebar.delay(now))
    }

    pub fn retry_active(&self) -> bool {
        self.poll_wake.is_some_and(|w| {
            w.kind == PollWakeKind::Retry && Some(w.selection) == self.session.borrow().selection()
        })
    }

    pub(super) fn schedule_poll(&mut self, kind: PollWakeKind) -> PollTimer {
        let core = self.session.borrow();
        let retry = kind == PollWakeKind::Retry;
        let Some(selection) = core
            .selection()
            .filter(|_| self.ready && (retry || core.fresh_loaded()))
        else {
            self.poll_wake = None;
            return PollTimer::Stop;
        };
        if retry && self.retry_active() {
            return PollTimer::Keep;
        }
        self.next_poll += 1;
        let wake = PollWake {
            generation: self.generation,
            sequence: self.next_poll,
            selection,
            kind,
        };
        self.poll_wake = Some(wake);
        PollTimer::Start(
            wake,
            if retry {
                POLL_SLOW
            } else {
                self.poll.interval()
            },
        )
    }

    // Only Application::send may submit a write. Unscheduled reads settle
    // with Cancellation and cannot modify rows, permissions or selection.
    pub(super) fn dispatch_read(&mut self, effect: Effect) -> Option<ReadFailure> {
        if matches!(effect, Effect::Send { .. }) {
            return None;
        }
        let retry = matches!(effect, Effect::History { .. } | Effect::Poll { .. });
        let rejected = if retry && self.retry_active() {
            crate::driver::DispatchRejected {
                handle: effect.handle().clone(),
                reason: Refusal::Capacity,
            }
        } else {
            self.driver.dispatch(effect).err()?
        };
        if let Completion::Stale = rejected.settle(&mut self.session.borrow_mut()) {
            return None;
        }
        let request = rejected.handle;
        let notify = request.kind != RequestKind::Poll || !self.session.borrow().fresh_loaded();
        let poll = if retry {
            self.schedule_poll(PollWakeKind::Retry)
        } else {
            PollTimer::Keep
        };
        Some(ReadFailure {
            request,
            poll,
            notify,
        })
    }

    pub(super) fn refresh_rooms(&mut self, now: Instant) -> Option<ReadFailure> {
        if !self.ready || !self.sidebar.request(now) {
            return None;
        }
        let effect = self.session.borrow_mut().begin_rooms_refresh()?;
        self.sidebar.started(true);
        self.dispatch_read(effect)
    }

    pub(super) fn refresh_history(&mut self) -> Option<ReadFailure> {
        if !self.ready || self.retry_active() || self.session.borrow().fresh_loaded() {
            return None;
        }
        let effect = self.session.borrow_mut().request_history()?;
        self.dispatch_read(effect)
    }

    fn flush_tail(&mut self, in_context: bool) -> Option<ReadFailure> {
        if self.retry_active() {
            return None;
        }
        let effect = self
            .poll
            .take_reload(&mut self.session.borrow_mut(), in_context)?;
        self.dispatch_read(effect)
    }

    pub(super) fn start_push(&mut self) {
        self.push_retry_at = None;
        if self
            .session()
            .capabilities()
            .is_none_or(|c| c.push_websocket_endpoint.is_none())
        {
            return;
        }
        if let Some(listener) = &mut self.push {
            listener.restart = true;
        } else if self.driver.push().is_ok() {
            self.push = Some(Default::default());
        }
    }

    pub(super) fn push_update(
        &mut self,
        status: Option<crate::driver::PushStatus>,
        now: Instant,
    ) -> Option<(PollTimer, TimerAction<u64>)> {
        use crate::driver::PushConnection;
        let Some(status) = status else {
            let listener = self.push.take()?;
            if listener.restart {
                self.start_push();
            }
            return Some((self.push_online(false), TimerAction::Keep));
        };
        let listener = self.push.as_mut()?;
        if status.connection == PushConnection::Disconnected {
            self.push_retry_at = Some(now + POLL_SLOW);
        }
        let last = std::mem::replace(&mut listener.last, status.serial);
        let poll = self.push_online(status.connection == PushConnection::Online);
        // A missing hint may refer to any room. Repeated serials only
        // change socket health and must not queue a redundant refresh.
        let mut push = TimerAction::Keep;
        if last != status.serial {
            self.inbox.hinted |= status.room.is_none();
            let room = if status.serial == last.wrapping_add(1) {
                status.room.as_deref()
            } else {
                None
            };
            if self.poll.invalidate(&self.session.borrow(), room) {
                push = TimerAction::Start(self.generation, PUSH_DELAY);
            }
        }
        Some((poll, push))
    }

    fn push_online(&mut self, online: bool) -> PollTimer {
        if self.poll.set_push_connected(online) && !self.retry_active() {
            self.schedule_poll(PollWakeKind::Poll)
        } else {
            PollTimer::Keep
        }
    }

    pub(super) fn finish_marker(
        &mut self,
        handle: &MarkerHandle,
        success: bool,
        now: Instant,
    ) -> bool {
        let session = self.session.borrow();
        if handle.kind() == MarkerKind::AutoRead {
            self.markers.finish_read(&session, handle, success, now)
        } else {
            self.markers.finish_manual(&session, handle, success)
        }
    }
}
