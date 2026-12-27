//! Desktop UI host setup.
//!
//! This module owns backend and window selection, the generated `Desktop`
//! property/model defaults, the shared notice owner, the zoom adapter, room
//! navigation, the production application lifecycle ([`run_desktop`]) and the
//! safe native browser handoff. Presenter, transport and OS service callbacks
//! remain supplied by their own lanes.

#[cfg(native_media)]
mod alerts;
mod application;
mod browser;
mod environment;
#[cfg(any(target_os = "linux", windows))]
pub(crate) mod tray_policy;

pub use application::{Chat, HostError, HostProfile, run_desktop, run_desktop_on};
pub use browser::NativeUrlOpener;
#[doc(hidden)]
pub use environment::HostEnvironment;

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use slint::{ComponentHandle, ModelRc, SharedString, Timer, TimerMode, VecModel, Weak};
#[cfg(not(target_os = "android"))]
use slint::{LogicalSize, PlatformError};

use crate::launch::LaunchMode;
use crate::navigation::install_room_navigation;
pub use crate::zoom::NativeZoom;
use crate::{Channel, Choice, Desktop, Post, Preferences};

pub const APP_ID: &str = "nextcloud-talk-slint";
pub const INITIAL_WIDTH: f32 = 1100.0;
pub const INITIAL_HEIGHT: f32 = 720.0;
pub const NOTICE_LIFETIME: Duration = Duration::from_secs(5);

/// Shared owner of the desktop notice text and its five-second timeout.
///
/// Handles are cheap clones of one owner and keep only a weak reference to the
/// component, so callbacks, timers and navigation closures cannot form a
/// reference cycle. `show` restarts the single-shot timeout; expiry only clears
/// the notice when it still belongs to that generation and text.
#[derive(Clone)]
pub struct NativeNotice {
    state: Rc<NoticeState>,
}

struct NoticeState {
    ui: Weak<Desktop>,
    timer: Timer,
    generation: Cell<u64>,
    text: RefCell<SharedString>,
}

impl NativeNotice {
    pub fn new(ui: &Desktop) -> Self {
        let state = Rc::new(NoticeState {
            ui: ui.as_weak(),
            timer: Timer::default(),
            generation: Cell::new(0),
            text: RefCell::new(SharedString::new()),
        });
        let weak_state = Rc::downgrade(&state);
        ui.on_dismiss_notice(move || {
            if let Some(state) = weak_state.upgrade() {
                state.dismiss();
            }
        });
        Self { state }
    }

    pub fn show(&self, text: &str) {
        if text.is_empty() {
            self.dismiss();
            return;
        }
        let Some(ui) = self.state.ui.upgrade() else {
            return;
        };
        let generation = self.state.generation.get().wrapping_add(1);
        self.state.generation.set(generation);
        let text: SharedString = text.into();
        *self.state.text.borrow_mut() = text.clone();
        ui.set_notice(text);
        let weak_state = Rc::downgrade(&self.state);
        self.state
            .timer
            .start(TimerMode::SingleShot, NOTICE_LIFETIME, move || {
                let Some(state) = weak_state.upgrade() else {
                    return;
                };
                if state.generation.get() != generation {
                    return;
                }
                let Some(ui) = state.ui.upgrade() else {
                    return;
                };
                let current = ui.get_notice();
                if state.text.borrow().as_str() == current.as_str() {
                    ui.set_notice(SharedString::new());
                }
            });
    }

    pub fn dismiss(&self) {
        self.state.dismiss();
    }

    pub fn pending(&self) -> bool {
        self.state.timer.running()
    }
}

impl NoticeState {
    fn dismiss(&self) {
        self.generation.set(self.generation.get().wrapping_add(1));
        self.timer.stop();
        *self.text.borrow_mut() = SharedString::new();
        if let Some(ui) = self.ui.upgrade() {
            ui.set_notice(SharedString::new());
        }
    }
}

/// Handles the host keeps alive while the desktop runs: the shared notice
/// owner and the zoom handle used to re-apply a saved percentage after the
/// window is shown.
pub struct HostHandles {
    pub zoom: NativeZoom,
    pub notice: NativeNotice,
}

fn empty_model<T: Clone + 'static>() -> ModelRc<T> {
    ModelRc::new(VecModel::from(Vec::<T>::new()))
}

/// Prefer winit's filtered renderer. SLINT_BACKEND=winit-software remains
/// available on systems without OpenGL.
#[cfg(not(target_os = "android"))]
fn select_desktop_backend() -> Result<(), PlatformError> {
    slint::BackendSelector::new()
        .backend_name("winit".to_owned())
        .select()
}

/// Applies the startup-only session state before any profile, keyring or
/// network work.
fn configure_session(ui: &Desktop, mode: LaunchMode) {
    let saved = mode.uses_saved_profile();
    let preferences = ui.global::<Preferences>();
    preferences.set_temporary(!saved);
    preferences.set_session_only(!saved);
    preferences.set_offline(false);
    // Temporary sessions start on the account pane; saved and autostart
    // launches let profile publication open it only when needed.
    preferences.set_open(!saved);
}

fn install_zoom(ui: &Desktop) -> NativeZoom {
    let zoom = NativeZoom::new(ui);
    let callback_zoom = zoom.clone();
    ui.global::<Preferences>()
        .on_zoom_changed(move |percent| callback_zoom.set_percent(percent));
    zoom
}

#[cfg(not(target_os = "android"))]
fn configure_window(ui: &Desktop) {
    ui.window()
        .set_size(LogicalSize::new(INITIAL_WIDTH, INITIAL_HEIGHT));
}

/// Installs the small host contract on the generated `Desktop`: empty live
/// models, safe signed-out defaults, the shared notice owner, the zoom adapter,
/// room navigation and initial keyboard routing focus.
fn install_desktop_host(ui: &Desktop) -> HostHandles {
    ui.set_native_host(true);
    ui.set_rooms(empty_model::<Channel>());
    ui.set_messages(empty_model::<Post>());
    ui.set_suggestions(empty_model::<Choice>());
    ui.set_presence(-1);
    ui.set_current_choice(-1);
    let notice = NativeNotice::new(ui);
    let zoom = install_zoom(ui);
    install_room_navigation(ui, notice.clone());
    ui.invoke_focus_routing();
    HostHandles { zoom, notice }
}

#[cfg(test)]
impl Desktop {
    pub(crate) fn set_test_active(&self, active: slint::SharedString) {
        self.set_room_scope(crate::RoomScope {
            active,
            ..self.get_room_scope()
        });
    }
    pub(crate) fn set_test_writable(&self, writable: bool) {
        self.set_room_view(crate::RoomView {
            writable,
            ..self.get_room_view()
        });
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::time::Duration;

    use i_slint_backend_testing::{init_no_event_loop, mock_elapsed_time};
    use slint::platform::{Key, WindowEvent};
    use slint::{
        ComponentHandle, LogicalSize, Model, ModelRc, PhysicalSize, SharedString, VecModel,
    };

    use super::*;
    use crate::navigation::NO_UNREAD_NOTICE;

    fn key(value: Key) -> SharedString {
        value.into()
    }

    fn text(value: &str) -> SharedString {
        value.into()
    }

    fn press(ui: &Desktop, value: SharedString) {
        ui.window()
            .dispatch_event(WindowEvent::KeyPressed { text: value });
    }

    fn release(ui: &Desktop, value: SharedString) {
        ui.window()
            .dispatch_event(WindowEvent::KeyReleased { text: value });
    }

    fn tap(ui: &Desktop, value: impl Into<SharedString>) {
        let value = value.into();
        press(ui, value.clone());
        release(ui, value);
    }

    fn chord_with(ui: &Desktop, value: SharedString, shift: bool) {
        if shift {
            press(ui, key(Key::Shift));
        }
        press(ui, key(Key::Control));
        press(ui, value.clone());
        release(ui, value);
        release(ui, key(Key::Control));
        if shift {
            release(ui, key(Key::Shift));
        }
    }

    fn chord(ui: &Desktop, value: &str, shift: bool) {
        chord_with(ui, text(value), shift);
    }

    fn type_text(ui: &Desktop, value: &str) {
        for character in value.chars() {
            let value = text(&character.to_string());
            press(ui, value.clone());
            release(ui, value);
        }
    }

    fn channel(token: &str, unread: i32) -> Channel {
        Channel {
            token: token.into(),
            title: token.into(),
            initials: token.into(),
            unread,
            ..Default::default()
        }
    }

    fn rooms(rows: &[(&str, i32)]) -> ModelRc<Channel> {
        ModelRc::new(VecModel::from(
            rows.iter()
                .map(|(token, unread)| channel(token, *unread))
                .collect::<Vec<_>>(),
        ))
    }

    fn host_session() -> (Desktop, HostHandles) {
        let ui = Desktop::new().expect("testing backend must create Desktop");
        configure_session(&ui, LaunchMode::SessionOnly);
        let handles = install_desktop_host(&ui);
        #[cfg(not(target_os = "android"))]
        configure_window(&ui);
        #[cfg(target_os = "android")]
        ui.window()
            .set_size(LogicalSize::new(INITIAL_WIDTH, INITIAL_HEIGHT));
        (ui, handles)
    }

    // Compile-time contract for the generated tray properties and callbacks.
    #[cfg(not(target_os = "android"))]
    #[allow(dead_code)]
    fn tray_contract(tray: crate::NativeTray) {
        tray.set_unread_count(3);
        assert_eq!(tray.get_unread_count(), 3);
        tray.on_show_window(|| {});
        tray.on_quit_app(|| {});
    }

    fn check_contract_and_keyboards() {
        let (ui, handles) = host_session();
        ui.show().expect("testing backend must show Desktop");
        handles.zoom.reapply();

        // Generated contract: exported globals, structs, embedded app icon and
        // the tray component factory all exist in the generated Rust bindings.
        #[cfg(not(target_os = "android"))]
        let _native_tray_new: fn() -> Result<crate::NativeTray, PlatformError> =
            crate::NativeTray::new;
        let _: Option<crate::Detail> = None;
        let _: Option<crate::SavedAccount> = None;
        let app_icon = ui.get_app_icon();
        assert!(app_icon.size().width > 0 && app_icon.size().height > 0);

        let preferences = ui.global::<Preferences>();
        assert!(preferences.get_temporary());
        assert!(preferences.get_session_only());
        assert!(!preferences.get_offline());
        assert_eq!(preferences.get_zoom(), 100);
        assert_eq!(ui.get_presence(), -1);
        assert_eq!(ui.get_current_choice(), -1);
        assert!(!ui.get_writable());
        assert_eq!(ui.window().size().width, INITIAL_WIDTH as u32);
        assert_eq!(ui.window().size().height, INITIAL_HEIGHT as u32);

        // A signed-out empty session shows the account pane; close it before
        // exercising the keyboard routes.
        preferences.set_open(false);
        // Without an active chat Ctrl+F must still open a useful search.
        ui.invoke_focus_routing();
        chord(&ui, "f", false);
        type_text(&ui, "find");
        assert_eq!(ui.get_query(), "find");
        tap(&ui, key(Key::Escape));
        ui.set_test_active(text("b"));
        ui.set_test_writable(true);
        ui.set_draft(text(""));
        ui.set_query(text(""));
        ui.invoke_focus_routing();

        // Ctrl+K / Ctrl+L move focus to the search field and composer without
        // losing the other control's contents.
        chord(&ui, "k", false);
        type_text(&ui, "q");
        assert_eq!(ui.get_query().as_str(), "q");
        assert_eq!(ui.get_draft().as_str(), "");
        ui.set_query(text(""));
        chord(&ui, "l", false);
        assert!(ui.get_reading_focus(), "Ctrl+L is a foreground key");
        type_text(&ui, "c");
        assert_eq!(ui.get_draft().as_str(), "c");
        assert_eq!(ui.get_query().as_str(), "");

        // Ctrl+= / Ctrl+- / Ctrl+0 drive Preferences.zoom and the NativeZoom
        // adapter while preserving the physical window size and draft.
        chord(&ui, "=", false);
        assert_eq!(preferences.get_zoom(), 110);
        assert!((ui.window().scale_factor() - 1.1).abs() < 0.001);
        let physical = ui.window().size();
        type_text(&ui, "d");
        assert_eq!(ui.get_draft().as_str(), "cd");
        chord_with(&ui, text("+"), true);
        assert_eq!(preferences.get_zoom(), 120);
        chord(&ui, "-", false);
        assert_eq!(preferences.get_zoom(), 110);
        chord(&ui, "0", false);
        assert_eq!(preferences.get_zoom(), 100);
        assert!((ui.window().scale_factor() - 1.0).abs() < 0.001);
        assert_eq!(ui.window().size(), physical);

        // Ctrl+PageUp/PageDown walk the live filtered model, select through
        // the generated callback, wrap unread-only search and report an empty
        // unread result without changing the active room.
        let selected = Rc::new(RefCell::new(Vec::<String>::new()));
        let weak = ui.as_weak();
        let selected_cb = selected.clone();
        ui.on_select_room(move |token| {
            selected_cb.borrow_mut().push(token.as_str().to_owned());
            if let Some(ui) = weak.upgrade() {
                ui.set_room_scope(crate::RoomScope {
                    active: token.clone(),
                    target: token,
                    ..ui.get_room_scope()
                });
            }
        });

        ui.set_rooms(rooms(&[("a", 0), ("b", 1), ("c", 0), ("d", 1), ("e", 0)]));
        ui.set_test_active(text("b"));
        ui.set_notice(text(""));
        // Navigating out of search preserves the filter and directs typing
        // to the chosen chat once revalidation enables the editor.
        ui.invoke_focus_search();
        ui.set_query("kept".into());
        ui.set_test_writable(false);

        chord_with(&ui, key(Key::PageDown), false);
        assert_eq!(ui.get_active().as_str(), "c");
        assert_eq!(selected.borrow().as_slice(), ["c"]);
        ui.set_room_scope(crate::RoomScope {
            media_ready: true,
            ..ui.get_room_scope()
        });
        ui.set_room_view(crate::RoomView {
            permissions_pending: true,
            ..ui.get_room_view()
        });
        mock_elapsed_time(Duration::ZERO);
        assert!(!ui.get_composing());
        ui.set_room_view(crate::RoomView {
            writable: true,
            permissions_pending: false,
            ..ui.get_room_view()
        });
        mock_elapsed_time(Duration::ZERO);
        type_text(&ui, "z");
        assert_eq!(ui.get_query(), "kept");
        assert_eq!(ui.get_draft(), "cdz");
        assert!(ui.get_reading_focus());
        ui.set_query(text(""));
        selected.borrow_mut().clear();

        chord_with(&ui, key(Key::PageUp), false);
        assert_eq!(ui.get_active().as_str(), "b");
        assert_eq!(selected.borrow().as_slice(), ["b"]);
        selected.borrow_mut().clear();

        chord_with(&ui, key(Key::PageDown), true);
        assert_eq!(ui.get_active().as_str(), "d");
        assert_eq!(selected.borrow().as_slice(), ["d"]);
        selected.borrow_mut().clear();

        ui.set_rooms(rooms(&[("a", 0), ("b", 0), ("c", 0)]));
        ui.set_test_active(text("b"));
        ui.set_notice(text(""));
        chord_with(&ui, key(Key::PageDown), true);
        assert_eq!(ui.get_active().as_str(), "b");
        assert!(selected.borrow().is_empty());
        assert_eq!(ui.get_notice().as_str(), NO_UNREAD_NOTICE);
        assert!(handles.notice.pending());

        // Focus survives a closed panel: Escape routing returns to the
        // shortcut scope and plain typing no longer leaks into the editor.
        ui.set_panel_view(Default::default());
        ui.set_draft(text(""));
        ui.invoke_focus_composer();
        chord(&ui, "k", false);
        assert_eq!(ui.get_draft().as_str(), "");
        type_text(&ui, "s");
        assert_eq!(ui.get_query().as_str(), "s");
        assert_eq!(ui.get_draft().as_str(), "");
        tap(&ui, key(Key::Escape));
        assert_eq!(ui.get_query().as_str(), "");

        // A live update can reorder or remove a highlighted search result.
        selected.borrow_mut().clear();
        tap(&ui, key(Key::DownArrow));
        tap(&ui, key(Key::DownArrow));
        ui.set_rooms(rooms(&[("b", 0), ("a", 0), ("c", 0)]));
        tap(&ui, key(Key::Return));
        assert_eq!(selected.borrow().as_slice(), ["b"]);
        chord(&ui, "k", false);
        tap(&ui, key(Key::UpArrow));
        ui.set_rooms(rooms(&[("a", 0), ("b", 0)]));
        tap(&ui, key(Key::Return));
        assert_eq!(selected.borrow().as_slice(), ["b"]);
        let _ = ModelRc::<Channel>::default().row_count();

        // Selection keys and autorepeat must not start an edit, pick a
        // mention or send a draft. Check each positive shortcut too.
        preferences.set_enterSends(true);
        ui.set_room_view(crate::RoomView {
            can_send: true,
            ..ui.get_room_view()
        });
        let events = Rc::new(RefCell::new(Vec::new()));
        let record = events.clone();
        ui.on_action(move |action| record.borrow_mut().push(action.to_string()));
        let record = events.clone();
        ui.on_complete_mention(move |_| record.borrow_mut().push("mention".into()));
        let record = events.clone();
        ui.on_has_message(|text| !text.trim().is_empty());
        ui.on_send(move |_| record.borrow_mut().push("send".into()));
        ui.set_draft("".into());
        ui.invoke_focus_composer();
        assert!(ui.get_composing());
        chord_with(&ui, key(Key::UpArrow), false);
        ui.window().dispatch_event(WindowEvent::KeyPressRepeated {
            text: key(Key::UpArrow),
        });
        assert!(events.borrow().is_empty());
        tap(&ui, key(Key::UpArrow));
        type_text(&ui, "@b");
        ui.set_suggestions(ModelRc::new(VecModel::from(vec![crate::Choice::default()])));
        press(&ui, key(Key::Shift));
        tap(&ui, key(Key::Return));
        release(&ui, key(Key::Shift));
        assert_eq!(ui.get_draft(), "@b\n");
        ui.window().dispatch_event(WindowEvent::KeyPressRepeated {
            text: key(Key::Return),
        });
        assert_eq!(*events.borrow(), ["edit-last"]);
        tap(&ui, key(Key::Return));
        ui.set_suggestions(ModelRc::default());
        press(&ui, key(Key::Alt));
        tap(&ui, key(Key::Return));
        release(&ui, key(Key::Alt));
        assert_eq!(*events.borrow(), ["edit-last", "mention"]);
        preferences.set_enterSends(false);
        chord_with(&ui, key(Key::Return), false);
        assert_eq!(*events.borrow(), ["edit-last", "mention", "send"]);
    }

    fn check_notice_dismiss_expiry_repeat_and_replacement() {
        let (ui, handles) = host_session();
        ui.show().expect("testing backend must show Desktop");
        handles.zoom.reapply();

        // Generated dismiss callback clears the notice and stops its timer.
        handles.notice.show("dismiss me");
        assert_eq!(ui.get_notice().as_str(), "dismiss me");
        assert!(handles.notice.pending());
        ui.invoke_dismiss_notice();
        assert_eq!(ui.get_notice().as_str(), "");
        assert!(!handles.notice.pending());

        // Repeating a notice restarts its five-second timeout.
        handles.notice.show("repeat");
        mock_elapsed_time(Duration::from_millis(3000));
        assert_eq!(ui.get_notice().as_str(), "repeat");
        handles.notice.show("repeat");
        mock_elapsed_time(Duration::from_millis(3000));
        assert_eq!(ui.get_notice().as_str(), "repeat");
        mock_elapsed_time(Duration::from_millis(2000));
        assert_eq!(ui.get_notice().as_str(), "");

        // An expired generation must not clear an unrelated replacement.
        handles.notice.show("original");
        assert!(handles.notice.pending());
        mock_elapsed_time(Duration::from_millis(1000));
        ui.set_notice(text("unrelated replacement"));
        mock_elapsed_time(Duration::from_millis(5000));
        assert_eq!(ui.get_notice().as_str(), "unrelated replacement");
    }

    fn check_zoom_hidden_restore_and_fractional_scale() {
        let (ui, handles) = host_session();
        let preferences = ui.global::<Preferences>();

        // A saved percentage applied before show is remembered, not lost.
        preferences.invoke_set_zoom(125);
        assert_eq!(preferences.get_zoom(), 125);
        assert!((ui.window().scale_factor() - 1.0).abs() < 0.001);

        // Synthetic fractional display baseline and fixed physical size.
        ui.window().set_size(LogicalSize::new(1250.0, 875.0));
        ui.window()
            .dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: 1.25 });
        let physical = PhysicalSize::new(1250, 875);
        assert_eq!(ui.window().size(), physical);

        ui.show().expect("testing backend must show Desktop");
        assert!((ui.window().scale_factor() - 1.25).abs() < 0.001);
        handles.zoom.reapply();
        assert!((ui.window().scale_factor() - 1.5625).abs() < 0.001);
        assert_eq!(ui.window().size(), physical);
        assert!(ui.get_compact());

        // Changing zoom while hidden waits for the next show/reapply.
        ui.hide().expect("testing backend must hide Desktop");
        preferences.invoke_set_zoom(150);
        assert_eq!(preferences.get_zoom(), 150);
        assert!((ui.window().scale_factor() - 1.5625).abs() < 0.001);
        ui.show().expect("testing backend must show Desktop");
        assert!((ui.window().scale_factor() - 1.5625).abs() < 0.001);
        handles.zoom.reapply();
        assert!((ui.window().scale_factor() - 1.875).abs() < 0.001);
        assert_eq!(ui.window().size(), physical);

        // An external display scale event becomes the new baseline without
        // inheriting the previously applied zoom scale.
        ui.window()
            .dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: 1.5 });
        handles.zoom.reapply();
        assert!((ui.window().scale_factor() - 2.25).abs() < 0.001);
        assert_eq!(ui.window().size(), physical);

        // Resetting returns to the external baseline with no drift.
        preferences.invoke_set_zoom(100);
        assert!((ui.window().scale_factor() - 1.5).abs() < 1e-6);
        assert_eq!(ui.window().size(), physical);
        assert!(!ui.get_compact());

        // Grow only a dimension that would clip the logical minimum. On
        // fractional displays round up so the last pixel stays usable.
        preferences.invoke_set_zoom(200);
        assert_eq!(ui.window().size(), PhysicalSize::new(1275, 875));
        preferences.invoke_set_zoom(100);
        assert_eq!(ui.window().size(), PhysicalSize::new(1275, 875));
        ui.window().set_size(PhysicalSize::new(700, 500));
        preferences.invoke_set_zoom(125);
        assert_eq!(ui.window().size(), PhysicalSize::new(797, 544));

        ui.window()
            .dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: 1.0 });
        let exact = PhysicalSize::new(510, 348);
        ui.window().set_size(exact);
        preferences.invoke_set_zoom(120);
        assert_eq!(ui.window().size(), exact);
    }

    #[test]
    fn host_ui_contract_keyboards_notice_and_zoom_work_headless() {
        init_no_event_loop();
        check_contract_and_keyboards();
        check_notice_dismiss_expiry_repeat_and_replacement();
        check_zoom_hidden_restore_and_fractional_scale();
    }
}
