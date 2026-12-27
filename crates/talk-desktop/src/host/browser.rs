//! Safe native browser handoff.
//!
//! Mirrors the historical `NativeUrlOpener`: raw encoded bytes are validated
//! before the generated Slint dispatch, the component is held weakly, and a
//! non-native host, dropped component or closed application never dispatches.

use std::cell::Cell;
use std::rc::Rc;

use slint::{ComponentHandle, Weak};

use crate::Desktop;

type Dispatch = Rc<dyn Fn(&Desktop, &str) -> bool>;

/// Cloneable browser handoff shared by login and future chat URL actions.
#[derive(Clone)]
pub struct NativeUrlOpener {
    ui: Weak<Desktop>,
    dispatch: Dispatch,
    live: Rc<Cell<bool>>,
}

impl NativeUrlOpener {
    /// Slint's NativeActivity backend has no Platform.open-url handler.
    pub(crate) fn for_desktop(ui: &Desktop) -> Self {
        #[cfg(target_os = "android")]
        return Self::with_dispatch(ui, |_, url| webbrowser::open(url).is_ok());
        #[cfg(not(target_os = "android"))]
        Self::with_dispatch(ui, |ui, url| ui.invoke_open_external_url(url.into()))
    }

    /// Construct an opener with an injected dispatcher. Tests use this seam to
    /// observe exact bytes and boolean results without reaching the platform.
    #[doc(hidden)]
    pub fn with_dispatch(
        ui: &Desktop,
        dispatch: impl Fn(&Desktop, &str) -> bool + 'static,
    ) -> Self {
        Self {
            ui: ui.as_weak(),
            dispatch: Rc::new(dispatch),
            live: Rc::new(Cell::new(true)),
        }
    }

    /// Validate and dispatch one encoded external URL.
    ///
    /// Returns false for unsafe URLs, a closed host, a dropped component or a
    /// non-native host. The dispatcher receives the original bytes and its
    /// boolean result is returned unchanged.
    pub fn open(&self, url: &str) -> bool {
        if !talk_api::server::is_safe_external_http_url(url) {
            return false;
        }
        if !self.live.get() {
            return false;
        }
        let Some(ui) = self.ui.upgrade() else {
            return false;
        };
        if !ui.get_native_host() {
            return false;
        }
        (self.dispatch)(&ui, url)
    }

    pub(crate) fn invalidate(&self) {
        self.live.set(false);
    }
}
