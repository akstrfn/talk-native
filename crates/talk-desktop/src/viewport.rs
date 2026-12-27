//! Warm timeline viewport anchoring and draft preview helpers.
//!
//! `desktop.slint` reports the first visible variable-height message and its
//! offset from the live delegate geometry. This module keeps the small
//! UI-thread controller the presenter drives with an id and row it already
//! resolved: it does not store history, take or hold core state, or depend on
//! core types, and supersedes pending settle work on selection, account,
//! replacement or drop.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use slint::{ComponentHandle, Model, SharedString, Timer, TimerMode, Weak};

use crate::Desktop;

/// One ListView settle turn between the model update and the target reveal.
const SETTLE_DELAY: Duration = Duration::from_millis(16);
/// Two turns let ListView lay out changed heights and deliver delegate change
/// handlers before deciding that an identical target is already displayed.
const CHECK_DELAY: Duration = Duration::from_millis(32);
const OFFSET_EPSILON: f32 = 0.5;

/// First visible message captured from a rendered timeline.
#[derive(Clone, Debug, PartialEq)]
pub struct Anchor {
    pub id: SharedString,
    /// Viewport top offset of the first visible row in logical pixels (`<= 0`).
    pub offset: f32,
}

/// Viewport position saved for a room and restored on a warm or refreshed view.
#[derive(Clone, Debug, PartialEq)]
pub enum SavedPosition {
    Bottom,
    Message(Anchor),
}

/// Presenter supplied restore target: pinned bottom or a message id and row.
#[derive(Clone, Debug, PartialEq)]
pub enum Target {
    Bottom,
    Message {
        id: SharedString,
        row: usize,
        offset: f32,
    },
}

impl Target {
    fn valid(&self, ui: &Desktop) -> bool {
        match self {
            Self::Bottom => true,
            Self::Message { id, row, .. } => {
                !id.is_empty()
                    && i32::try_from(*row).is_ok()
                    && ui
                        .get_messages()
                        .row_data(*row)
                        .is_some_and(|post| post.key == *id)
            }
        }
    }

    pub fn message(id: impl Into<SharedString>, row: usize, offset: f32) -> Self {
        Self::Message {
            id: id.into(),
            row,
            offset,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    SettleCheck,
    Decide,
    AnchorEnsure,
    AnchorAlign,
    LatestFirst,
    LatestFinal,
}

struct Pending {
    generation: u64,
    target: Target,
    scroll_sequence: i32,
    phase: Phase,
}

struct State {
    ui: Weak<Desktop>,
    timer: Timer,
    generation: Cell<u64>,
    ready: Cell<bool>,
    pending: RefCell<Option<Pending>>,
}

impl Drop for State {
    fn drop(&mut self) {
        self.timer.stop();
        if let Some(ui) = self.ui.upgrade() {
            ui.invoke_cancel_reveal();
        }
    }
}

/// Small UI-thread controller for warm timeline scroll restoration.
#[derive(Clone)]
pub struct Viewport {
    state: Rc<State>,
}

impl Viewport {
    pub fn new(ui: &Desktop) -> Self {
        Self {
            state: Rc::new(State {
                ui: ui.as_weak(),
                timer: Timer::default(),
                generation: Cell::new(0),
                ready: Cell::new(false),
                pending: RefCell::new(None),
            }),
        }
    }

    /// Reads the first visible row from the generated UI geometry.
    pub fn capture(&self) -> Option<SavedPosition> {
        let ui = self.state.ui.upgrade()?;
        if ui.get_messages().row_count() == 0 {
            return None;
        }
        if ui.get_at_end() {
            return Some(SavedPosition::Bottom);
        }
        let id = ui.get_viewport_anchor_id();
        if id.is_empty() {
            return None;
        }
        Some(SavedPosition::Message(Anchor {
            id,
            offset: ui.get_viewport_anchor_offset(),
        }))
    }

    /// Cancels pending settle work and clears Slint's align request. Call on
    /// selection/account changes, model replacement or detach.
    pub fn cancel(&self) {
        self.state.ready.set(false);
        self.clear_pending();
    }

    fn clear_pending(&self) {
        self.state
            .generation
            .set(self.state.generation.get().wrapping_add(1));
        self.state.timer.stop();
        *self.state.pending.borrow_mut() = None;
        if let Some(ui) = self.state.ui.upgrade() {
            ui.invoke_cancel_reveal();
        }
    }

    /// Superseding a scroll in the same conversation must not turn its
    /// next update into a first paint, which suppresses photo requests.
    pub(crate) fn cancel_pending(&self) {
        self.state.ready.set(true);
        self.clear_pending();
    }

    /// True while a settle callback is still scheduled.
    pub fn pending(&self) -> bool {
        self.state.timer.running()
    }

    /// Convenience for restoring the pinned bottom.
    pub fn latest(&self) -> bool {
        self.restore(Target::Bottom)
    }

    /// Restores the target and supersedes any earlier pending work. An
    /// already displayed, unchanged target settles without touching Slint's
    /// scroll position. Returns true when settle work was scheduled.
    pub fn restore(&self, target: Target) -> bool {
        let Some(ui) = self.state.ui.upgrade() else {
            self.cancel();
            return false;
        };
        // A scroll can clear Slint's initial restore before the timer runs.
        // Treat the pending work as superseded so the next update does not
        // re-arm the first-paint media suppression.
        let scrolled =
            self.state.pending.borrow().as_ref().is_some_and(|pending| {
                pending.scroll_sequence != ui.get_viewport_scroll_sequence()
            });
        if scrolled {
            self.state.ready.set(true);
        }
        self.clear_pending();
        // The presenter supplies both id and row; only validate that the row
        // still projects the same UI key (no row data or history is kept).
        if !target.valid(&ui) {
            return false;
        }
        let generation = self.state.generation.get();
        let was_ready = self.state.ready.get();
        ui.invoke_begin_restore(!was_ready);
        let scroll_sequence = ui.get_viewport_scroll_sequence();
        let (phase, initial_delay) = if was_ready {
            (Phase::SettleCheck, Duration::ZERO)
        } else {
            match &target {
                Target::Bottom => {
                    reveal_last_row(&ui);
                    (Phase::LatestFirst, Duration::ZERO)
                }
                Target::Message { row, .. } => {
                    reveal_row(&ui, *row);
                    (Phase::AnchorEnsure, Duration::ZERO)
                }
            }
        };
        *self.state.pending.borrow_mut() = Some(Pending {
            generation,
            target,
            scroll_sequence,
            phase,
        });
        self.schedule(initial_delay);
        true
    }

    fn schedule(&self, delay: Duration) {
        start_timer(&self.state, delay);
    }
}

fn last_row_index(ui: &Desktop) -> Option<usize> {
    ui.get_messages().row_count().checked_sub(1)
}

fn reveal_row(ui: &Desktop, row: usize) {
    if let Ok(row) = i32::try_from(row) {
        ui.invoke_reveal_row(row);
    }
}

fn reveal_last_row(ui: &Desktop) {
    if let Some(last) = last_row_index(ui).and_then(|row| i32::try_from(row).ok()) {
        ui.invoke_reveal_row(last);
    }
}

fn start_timer(state: &Rc<State>, delay: Duration) {
    let weak = Rc::downgrade(state);
    state.timer.start(TimerMode::SingleShot, delay, move || {
        if let Some(state) = weak.upgrade() {
            advance(&state);
        }
    });
}

fn matches_now(ui: &Desktop, target: &Target) -> bool {
    match target {
        Target::Bottom => ui.get_at_end(),
        Target::Message { id, offset, .. } => {
            !ui.get_at_end()
                && ui.get_viewport_anchor_id() == *id
                && (ui.get_viewport_anchor_offset() - *offset).abs() <= OFFSET_EPSILON
        }
    }
}

fn advance(state: &Rc<State>) {
    let Some(ui) = state.ui.upgrade() else {
        state.timer.stop();
        *state.pending.borrow_mut() = None;
        return;
    };
    let Some(mut pending) = state.pending.borrow_mut().take() else {
        return;
    };
    if pending.generation != state.generation.get() {
        return;
    }
    if ui.get_viewport_scroll_sequence() != pending.scroll_sequence {
        // User scroll supersedes a pending anchor restore.
        ui.invoke_cancel_reveal();
        state.ready.set(true);
        return;
    }
    if !pending.target.valid(&ui) {
        // Missing, reordered or replaced old key: leave the newer view alone.
        ui.invoke_cancel_reveal();
        state.ready.set(false);
        return;
    }
    match pending.phase {
        Phase::SettleCheck => {
            pending.phase = Phase::Decide;
            *state.pending.borrow_mut() = Some(pending);
            start_timer(state, CHECK_DELAY);
        }
        Phase::Decide => {
            if matches_now(&ui, &pending.target) {
                // cancel_reveal cleared follow-bottom. Even when the rows
                // still fit, the next composer resize needs that pin.
                if pending.target == Target::Bottom {
                    ui.invoke_pin_latest();
                }
                state.ready.set(true);
                ui.invoke_finish_restore();
                return;
            }
            match &pending.target {
                Target::Bottom => {
                    reveal_last_row(&ui);
                    pending.phase = Phase::LatestFinal;
                }
                Target::Message { row, .. } => {
                    reveal_row(&ui, *row);
                    pending.phase = Phase::AnchorAlign;
                }
            }
            *state.pending.borrow_mut() = Some(pending);
            start_timer(state, SETTLE_DELAY);
        }
        Phase::AnchorEnsure => {
            let Target::Message { row, .. } = &pending.target else {
                return;
            };
            reveal_row(&ui, *row);
            pending.phase = Phase::AnchorAlign;
            *state.pending.borrow_mut() = Some(pending);
            start_timer(state, SETTLE_DELAY);
        }
        Phase::AnchorAlign => {
            let Target::Message { id, offset, .. } = &pending.target else {
                return;
            };
            ui.invoke_align_anchor(id.clone(), *offset);
            state.ready.set(true);
            ui.invoke_finish_restore();
        }
        Phase::LatestFirst => {
            pending.phase = Phase::LatestFinal;
            *state.pending.borrow_mut() = Some(pending);
            start_timer(state, SETTLE_DELAY);
        }
        Phase::LatestFinal => {
            ui.invoke_pin_latest();
            state.ready.set(true);
            ui.invoke_finish_restore();
        }
    }
}

#[cfg(test)]
mod tests;
