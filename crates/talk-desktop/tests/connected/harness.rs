//! Headless harness for the connected B2 integration binary.
//!
//! One software-rendered Slint testing backend and one event loop belong to
//! the binary. Helpers stay on the Slint thread, use bounded event-loop turns
//! and frames, and reject blank or stale timeline pixels through a stable
//! timeline-only region of interest. The deadline watchdog is an independent
//! thread so it also covers startup before Slint's event loop exists.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::pin::Pin;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use slint::private_unstable_api::re_exports::{ModelChangeListener, ModelChangeListenerBox};
use slint::{ComponentHandle, Model, ModelRc, SharedString};
use talk_desktop::Desktop;
use talk_desktop::Post;
use talk_desktop::host::{INITIAL_HEIGHT, INITIAL_WIDTH, NativeUrlOpener};
use tokio::sync::Notify;

// Stable timeline body band at the host's 1100x720 window and 100% zoom.
// It stays inside the message ListView after the header (y 0..73), the active
// room bar (y 73..107), the right-side scrollbar, and the footer composer/tool
// area (starts at y 608). Include the full text column, excluding avatars
// at x 342..382 that require fresh authorization after a warm switch.
const TIMELINE_ROI_X: usize = 390;
const TIMELINE_ROI_Y: usize = 140;
const TIMELINE_ROI_WIDTH: usize = 640;
const TIMELINE_ROI_HEIGHT: usize = 400;

#[path = "../common/software.rs"]
mod software;
#[path = "../common/turn.rs"]
mod turn;
#[path = "../common/watchdog.rs"]
mod watchdog;
pub use software::init;
pub use turn::event_loop_turn;
pub use watchdog::Watchdog;

pub struct Frame(slint::SharedPixelBuffer<slint::Rgba8Pixel>);

impl Frame {
    fn rgba(&self) -> &[[u8; 4]] {
        self.0.as_bytes().as_chunks::<4>().0
    }

    pub fn pixels(&self, color: [u8; 4]) -> usize {
        self.rgba().iter().filter(|pixel| **pixel == color).count()
    }

    pub fn take(ui: &Desktop) -> Self {
        Self(
            ui.window()
                .take_snapshot()
                .expect("software renderer must produce a frame"),
        )
    }
}

/// Real rendered pixels cropped to the stable message timeline body.
#[derive(Clone)]
pub struct TimelineBand {
    pixels: Vec<[u8; 4]>,
}

impl TimelineBand {
    pub fn capture(ui: &Desktop) -> Self {
        Self::from_frame(&Frame::take(ui))
    }

    pub fn from_frame(frame: &Frame) -> Self {
        let width = frame.0.width() as usize;
        assert_eq!(
            (width, frame.0.height() as usize),
            (INITIAL_WIDTH as usize, INITIAL_HEIGHT as usize),
            "timeline ROI is calibrated for the host 1100x720 default window"
        );
        assert!(TIMELINE_ROI_X + TIMELINE_ROI_WIDTH <= width);
        let mut pixels = Vec::with_capacity(TIMELINE_ROI_WIDTH * TIMELINE_ROI_HEIGHT);
        for y in TIMELINE_ROI_Y..TIMELINE_ROI_Y + TIMELINE_ROI_HEIGHT {
            let start = y * width + TIMELINE_ROI_X;
            pixels.extend_from_slice(&frame.rgba()[start..start + TIMELINE_ROI_WIDTH]);
        }
        Self { pixels }
    }

    pub fn background_color(&self) -> [u8; 4] {
        let mut counts: HashMap<[u8; 4], usize> = HashMap::new();
        for pixel in &self.pixels {
            *counts.entry(*pixel).or_default() += 1;
        }
        counts
            .into_iter()
            .max_by_key(|(pixel, count)| (*count, std::cmp::Reverse(*pixel)))
            .map(|(pixel, _)| pixel)
            .expect("timeline band is nonempty")
    }

    /// Pixels that are not the timeline background (glyphs, avatars, row
    /// decoration). A blank timeline band has zero ink.
    pub fn ink_pixels(&self) -> usize {
        let background = self.background_color();
        self.pixels
            .iter()
            .filter(|pixel| **pixel != background)
            .count()
    }

    pub fn diff_pixels(&self, other: &Self) -> usize {
        self.pixels
            .iter()
            .zip(other.pixels.iter())
            .filter(|(left, right)| left != right)
            .count()
    }
}

/// Real first-frame row evidence inside the timeline ROI: toggle the generated
/// row highlight for `id` and diff the timeline body. Coincident ids across
/// rooms look identical here, so callers must combine this with the timeline
/// band comparison against saved A/B frames.
pub fn timeline_row_diff(ui: &Desktop, id: &str) -> usize {
    let previous = ui.get_focus_id();
    ui.set_focus_id(SharedString::new());
    let plain = TimelineBand::capture(ui);
    ui.set_focus_id(id.into());
    let marked = TimelineBand::capture(ui);
    ui.set_focus_id(previous);
    plain.diff_pixels(&marked)
}

// Loopback replies run on separate workers. A fast UI can exhaust a
// fixed number of turns before the server thread gets scheduled.
pub async fn wait_for_response(label: &str, ready: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(2);
    while !ready() {
        assert!(Instant::now() < deadline, "timed out waiting for {label}");
        event_loop_turn().await;
    }
}

pub async fn yield_until(turns: usize, label: &str, mut ready: impl FnMut() -> bool) {
    for _ in 0..turns {
        if ready() {
            return;
        }
        event_loop_turn().await;
    }
    assert!(
        ready(),
        "{label}: UI state was not reached after {turns} event-loop turns"
    );
}

pub async fn interact_turns(turns: usize) {
    for _ in 0..turns {
        event_loop_turn().await;
    }
}

#[derive(Clone)]
struct Recorder {
    log: Rc<RefCell<Vec<ModelChange>>>,
    notify: Arc<Notify>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelChange {
    Reset,
    RowChanged(usize),
    RowAdded { index: usize, count: usize },
    RowRemoved { index: usize, count: usize },
}

impl Recorder {
    fn record(&self, change: ModelChange) {
        self.log.borrow_mut().push(change);
        self.notify.notify_one();
    }
}

impl ModelChangeListener for Recorder {
    fn row_changed(self: Pin<&Self>, row: usize) {
        self.record(ModelChange::RowChanged(row));
    }

    fn row_added(self: Pin<&Self>, index: usize, count: usize) {
        self.record(ModelChange::RowAdded { index, count });
    }

    fn row_removed(self: Pin<&Self>, index: usize, count: usize) {
        self.record(ModelChange::RowRemoved { index, count });
    }

    fn reset(self: Pin<&Self>) {
        self.record(ModelChange::Reset);
    }
}

pub struct ModelWatch {
    log: Rc<RefCell<Vec<ModelChange>>>,
    notify: Arc<Notify>,
    _listener: ModelChangeListenerBox<Recorder>,
}

impl ModelWatch {
    pub fn take(&self) -> Vec<ModelChange> {
        std::mem::take(&mut *self.log.borrow_mut())
    }

    pub async fn wait_until(&self, mut ready: impl FnMut() -> bool) {
        loop {
            if ready() {
                return;
            }
            self.notify.notified().await;
        }
    }
}

pub fn watch_model<M: Model>(model: &M) -> ModelWatch {
    let log = Rc::new(RefCell::new(Vec::new()));
    let notify = Arc::new(Notify::new());
    let listener = ModelChangeListenerBox::new(Recorder {
        log: log.clone(),
        notify: notify.clone(),
    });
    let peer = listener.as_ref().model_peer();
    model.model_tracker().attach_peer(peer);
    ModelWatch {
        log,
        notify,
        _listener: listener,
    }
}

/// Explicit pointer identity for the production message model. Comparing
/// `ModelRc` handles via a trait-object data pointer avoids ambiguity if the
/// UI property is silently replaced with another model instance.
pub fn same_message_model(left: &ModelRc<Post>, right: &ModelRc<Post>) -> bool {
    let (Some(left), Some(right)) = (
        left.as_any()
            .downcast_ref::<talk_desktop::models::MessageModel>(),
        right
            .as_any()
            .downcast_ref::<talk_desktop::models::MessageModel>(),
    ) else {
        return false;
    };
    std::ptr::eq(left, right)
}

/// Fake browser handoff that records exact URL bytes without opening a browser.
#[derive(Clone)]
pub struct BrowserProbe {
    pub calls: Rc<Cell<usize>>,
    pub urls: Rc<RefCell<Vec<String>>>,
    pub allow: Rc<Cell<bool>>,
}

impl BrowserProbe {
    pub fn new() -> Self {
        Self {
            calls: Rc::new(Cell::new(0)),
            urls: Rc::new(RefCell::new(Vec::new())),
            allow: Rc::new(Cell::new(true)),
        }
    }

    pub fn opener(&self, ui: &Desktop) -> NativeUrlOpener {
        let probe = self.clone();
        NativeUrlOpener::with_dispatch(ui, move |ui, url| {
            assert!(ui.get_native_host(), "fake opener requires native host");
            probe.calls.set(probe.calls.get() + 1);
            probe.urls.borrow_mut().push(url.to_owned());
            probe.allow.get()
        })
    }
}

#[derive(Clone, Default)]
pub struct Checkpoints {
    flags: Rc<RefCell<std::collections::BTreeMap<&'static str, bool>>>,
}

impl Checkpoints {
    pub fn mark(&self, name: &'static str) {
        self.flags.borrow_mut().insert(name, true);
    }

    pub fn require(&self, name: &str) {
        assert!(
            self.flags.borrow().get(name).copied().unwrap_or(false),
            "scenario did not reach checkpoint {name}"
        );
    }
}

#[derive(Clone, Default)]
pub struct Flag(Rc<Cell<bool>>);

impl Flag {
    pub fn set(&self, value: bool) {
        self.0.set(value);
    }

    pub fn get(&self) -> bool {
        self.0.get()
    }
}
