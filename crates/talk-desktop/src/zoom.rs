//! Native content zoom adapter.
//!
//! Slint 1.19 has no public content-zoom property. Dispatching a scale change
//! followed by a logical resize preserves the window size while the content
//! fits. Smaller windows grow to the layout's minimum size. The display
//! baseline is kept separate from the last scale this adapter applied, so a
//! saved percentage survives hidden windows and external scale events do not
//! accumulate drift.

use std::cell::RefCell;
use std::rc::Rc;

use slint::platform::WindowEvent;
use slint::{ComponentHandle, LogicalSize, PhysicalSize, Weak};

use crate::Desktop;

pub const MIN_PERCENT: i32 = 60;
pub const MAX_PERCENT: i32 = 200;

#[derive(Clone)]
pub struct NativeZoom {
    ui: Weak<Desktop>,
    state: Rc<RefCell<ZoomState>>,
}

struct ZoomState {
    desired_percent: i32,
    baseline: Option<f32>,
    applied_scale: Option<f32>,
}

impl NativeZoom {
    pub fn new(ui: &Desktop) -> Self {
        Self {
            ui: ui.as_weak(),
            state: Rc::new(RefCell::new(ZoomState {
                desired_percent: 100,
                baseline: None,
                applied_scale: None,
            })),
        }
    }

    /// Records the desired percentage relative to the display's scale factor
    /// and applies it when the window is visible. Percentages are clamped to
    /// the Preferences range.
    pub fn set_percent(&self, percent: i32) {
        self.state.borrow_mut().desired_percent = clamp_percent(percent);
        self.apply_if_visible();
    }

    /// Re-applies the desired zoom after the window is shown or revealed (for
    /// example after startup or from the tray). Hidden windows only remember
    /// the percentage, so nothing is dispatched before the first show.
    pub fn reapply(&self) {
        self.apply_if_visible();
    }

    fn apply_if_visible(&self) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        let window = ui.window();
        if !window.is_visible() {
            return;
        }
        let reported = window.scale_factor();
        if !reported.is_finite() || reported <= 0.0 {
            return;
        }

        let target = {
            let mut state = self.state.borrow_mut();
            // Only our own last dispatched scale may reuse the stored display
            // baseline. Any other reported scale is a new external baseline
            // (new monitor/OS setting), not a multiplier on the old one.
            let baseline = match state.applied_scale {
                Some(applied) if applied == reported => state.baseline.unwrap_or(reported),
                _ => {
                    state.baseline = Some(reported);
                    reported
                }
            };
            let target = target_scale(baseline, state.desired_percent);
            state.baseline = Some(baseline);
            state.applied_scale = Some(target);
            target
        };

        window.dispatch_event(WindowEvent::ScaleFactorChanged {
            scale_factor: target,
        });
        let mut physical = window.size();
        if physical.width == 0 || physical.height == 0 {
            return;
        }
        // The window manager may apply the new minimum only at the next
        // user resize. Request physical pixels including the content zoom.
        if !window.is_fullscreen() && !window.is_maximized() && !window.is_minimized() {
            // Match the native backend's precision. Rounding down by even
            // a fraction here can trigger a second resize at display scale.
            let min_pixels = |logical: f32| (f64::from(logical) * f64::from(target)).ceil() as u32;
            let fitted = PhysicalSize::new(
                physical.width.max(min_pixels(ui.get_min_view_width())),
                physical.height.max(min_pixels(ui.get_min_view_height())),
            );
            if fitted != physical {
                window.set_size(fitted);
                physical = window.size();
            }
        }
        let size = logical_size(physical.width, physical.height, target);
        window.dispatch_event(WindowEvent::Resized { size });
    }
}

fn clamp_percent(percent: i32) -> i32 {
    percent.clamp(MIN_PERCENT, MAX_PERCENT)
}

fn target_scale(baseline: f32, percent: i32) -> f32 {
    // A scale rounded upward can push an exact fit over a pixel boundary
    // (425 at 120% becomes slightly wider than 510).
    let exact = f64::from(baseline) * f64::from(percent) / 100.0;
    let scale = exact as f32;
    if f64::from(scale) > exact {
        scale.next_down()
    } else {
        scale
    }
}

fn logical_size(physical_width: u32, physical_height: u32, target: f32) -> LogicalSize {
    LogicalSize::new(
        physical_width as f32 / target,
        physical_height as f32 / target,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clamps_percentages_to_the_preferences_range() {
        assert_eq!(clamp_percent(0), MIN_PERCENT);
        assert_eq!(clamp_percent(59), MIN_PERCENT);
        assert_eq!(clamp_percent(60), 60);
        assert_eq!(clamp_percent(125), 125);
        assert_eq!(clamp_percent(200), 200);
        assert_eq!(clamp_percent(1000), MAX_PERCENT);
    }

    #[test]
    fn scale_and_logical_size_keep_the_physical_window_fixed() {
        assert!((target_scale(1.25, 200) - 2.5).abs() < f32::EPSILON);
        assert!((target_scale(1.0, 60) - 0.6).abs() < f32::EPSILON);
        assert_eq!(target_scale(1.1, 100), 1.1);
        let size = logical_size(1000, 700, 1.25);
        assert!((size.width - 800.0).abs() < f32::EPSILON);
        assert!((size.height - 560.0).abs() < f32::EPSILON);
    }
}
