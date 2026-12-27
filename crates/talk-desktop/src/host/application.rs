//! Production desktop application lifecycle.
//!
//! [`run_desktop`] is the composition root for saved, session-only and
//! autostart launches: it shows the shell and applies zoom before profile or
//! network waiting, creates one bounded Tokio runtime, builds the safe browser
//! and saved profile sources, composes the caller's chat coordinator and
//! owns chat/profile shutdown until both asynchronous acknowledgements arrive.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use slint::{CloseRequestResponse, ComponentHandle, PlatformError};
use talk_api::AccountSession;
use tokio::runtime::{Builder, Handle};

use super::browser::NativeUrlOpener;
use super::environment::HostEnvironment;
#[cfg(target_os = "linux")]
use super::environment::{LaunchPathError, SavedEnvironment};
#[cfg(any(target_os = "linux", windows))]
use super::tray_policy::{self, CloseAction, StartupAction, TrayLossAction};
use super::{NativeNotice, configure_session, install_desktop_host};
use crate::accounts::{AccountsCoordinator, ProfileSource};
use crate::launch::LaunchMode;
use crate::profile::DesktopProfile;
use crate::{Desktop, Preferences};

/// Bounded worker count for the single runtime shared by login, chat and
/// desktop credential operations.
const DESKTOP_RUNTIME_WORKERS: usize = 2;

/// Small owned chat coordinator seam. The host calls [`Chat::replace`] once
/// per committed profile/session result and [`Chat::finish`] once when
/// shutdown begins. `finish` must invalidate work immediately and invoke its
/// acknowledgement asynchronously after outstanding work has drained; the
/// host keeps the handler and runtime alive until then.
pub trait Chat {
    /// Publish one committed profile/session on the Slint thread. Publication
    /// is non-reentrant: this call must not synchronously re-enter the host's
    /// publication path.
    fn replace(&mut self, profile: DesktopProfile, session: Option<AccountSession>);
    fn finish(&mut self, done: Box<dyn FnOnce()>);
}

#[derive(Debug)]
pub enum HostError {
    UnsupportedLaunchMode,
    UnsupportedSavedLaunch,
    ProfileSourceMismatch,
    Configuration(&'static str),
    Runtime,
    Platform(PlatformError),
    ShutdownFailed,
}

impl std::fmt::Display for HostError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnsupportedLaunchMode => formatter.write_str("Unsupported desktop launch mode."),
            Self::UnsupportedSavedLaunch => formatter
                .write_str("Saved profile launches are not supported on this platform yet."),
            Self::ProfileSourceMismatch => {
                formatter.write_str("Profile source does not match the launch mode.")
            }
            Self::Configuration(message) => formatter.write_str(message),
            Self::Runtime => formatter.write_str("Could not start the desktop runtime."),
            Self::Platform(error) => write!(formatter, "Desktop failed: {error}"),
            Self::ShutdownFailed => formatter.write_str(
                "Desktop closed with a profile load/save failure or an incomplete drain.",
            ),
        }
    }
}

impl std::error::Error for HostError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Platform(error) => Some(error),
            _ => None,
        }
    }
}

impl From<PlatformError> for HostError {
    fn from(error: PlatformError) -> Self {
        Self::Platform(error)
    }
}

#[cfg(target_os = "linux")]
impl From<LaunchPathError> for HostError {
    fn from(error: LaunchPathError) -> Self {
        Self::Configuration(error.message())
    }
}

/// Profile source input for the headless host entrypoint. Production callers
/// use [`run_desktop`], which resolves the process environment itself.
#[doc(hidden)]
pub enum HostProfile {
    Environment(HostEnvironment),
    Source(ProfileSource),
}

enum ProfilePlan {
    SessionOnly,
    #[cfg(target_os = "linux")]
    Saved(SavedEnvironment),
    Explicit(ProfileSource),
}

impl ProfilePlan {
    fn build(self, runtime: &Handle) -> Result<ProfileSource, HostError> {
        #[cfg(not(target_os = "linux"))]
        let _ = runtime;
        match self {
            Self::SessionOnly => Ok(ProfileSource::session_only()),
            Self::Explicit(source) => Ok(source),
            #[cfg(target_os = "linux")]
            Self::Saved(saved) => {
                let SavedEnvironment {
                    config_home,
                    config_file,
                    bus_address,
                } = saved;
                let runtime = runtime.clone();
                Ok(ProfileSource::saved_with_startup(
                    crate::profile::SettingsStore::new(config_file),
                    move || {
                        Box::new(crate::linux::secrets::LinuxSecretService::new(
                            bus_address.clone(),
                            runtime.clone(),
                        ))
                    },
                    crate::linux::autostart::LinuxAutostart::new(config_home),
                ))
            }
        }
    }
}

fn plan_for_mode(
    mode: LaunchMode,
    saved_supported: bool,
    load_environment: impl FnOnce() -> HostEnvironment,
) -> Result<ProfilePlan, HostError> {
    match mode {
        LaunchMode::SessionOnly => Ok(ProfilePlan::SessionOnly),
        LaunchMode::Saved | LaunchMode::Autostart => {
            if !saved_supported {
                return Err(HostError::UnsupportedSavedLaunch);
            }
            #[cfg(target_os = "linux")]
            {
                Ok(ProfilePlan::Saved(load_environment().resolve_saved()?))
            }
            #[cfg(not(target_os = "linux"))]
            {
                let _ = load_environment;
                Err(HostError::UnsupportedSavedLaunch)
            }
        }
        LaunchMode::Help | LaunchMode::Invalid => Err(HostError::UnsupportedLaunchMode),
    }
}

fn plan_for(
    profile: HostProfile,
    mode: LaunchMode,
    saved_supported: bool,
) -> Result<ProfilePlan, HostError> {
    if matches!(mode, LaunchMode::Help | LaunchMode::Invalid) {
        return Err(HostError::UnsupportedLaunchMode);
    }
    match profile {
        HostProfile::Environment(environment) => {
            plan_for_mode(mode, saved_supported, || environment)
        }
        HostProfile::Source(source) => {
            let saved_mode = mode.uses_saved_profile();
            if saved_mode && !saved_supported {
                return Err(HostError::UnsupportedSavedLaunch);
            }
            if source.is_saved() != saved_mode {
                return Err(HostError::ProfileSourceMismatch);
            }
            Ok(ProfilePlan::Explicit(source))
        }
    }
}

/// Runtime inputs for the headless host harness. Production uses
/// [`run_desktop`]; tests inject a prepared UI, environment or profile source,
/// and fake browser dispatcher without touching host configuration or services.
#[doc(hidden)]
pub fn run_desktop_on(
    ui: &Desktop,
    mode: LaunchMode,
    profile: HostProfile,
    browser: Option<NativeUrlOpener>,
    make_chat: impl FnOnce(&Desktop, Handle, NativeNotice, NativeUrlOpener) -> Box<dyn Chat>,
) -> Result<(), HostError> {
    let plan = plan_for(
        profile,
        mode,
        cfg!(any(target_os = "linux", windows, target_os = "android")),
    )?;
    run_desktop_ui(ui, mode, plan, browser, make_chat)
}

/// Runs the production desktop lifecycle until the window closes and both
/// profile and chat shutdown acknowledgements have arrived.
///
/// `make_chat` is the single composition seam for the forthcoming chat
/// coordinator. It returns the sole chat handler and must not be replaced by a
/// no-op production fallback.
pub fn run_desktop(
    mode: LaunchMode,
    make_chat: impl FnOnce(&Desktop, Handle, NativeNotice, NativeUrlOpener) -> Box<dyn Chat>,
) -> Result<(), HostError> {
    #[cfg(windows)]
    crate::win::prepare()?;
    crate::logging::run(mode, || {
        #[cfg(target_os = "linux")]
        let plan = plan_for_mode(mode, true, HostEnvironment::from_process)?;
        #[cfg(not(any(target_os = "linux", windows, target_os = "android")))]
        let plan = plan_for_mode(mode, false, HostEnvironment::default)?;
        #[cfg(any(windows, target_os = "android"))]
        let plan = match mode {
            LaunchMode::SessionOnly => ProfilePlan::SessionOnly,
            #[cfg(windows)]
            LaunchMode::Saved | LaunchMode::Autostart => {
                ProfilePlan::Explicit(crate::win::profile()?)
            }
            #[cfg(target_os = "android")]
            LaunchMode::Saved => ProfilePlan::Explicit(crate::android::profile()?),
            _ => return Err(HostError::UnsupportedLaunchMode),
        };
        #[cfg(not(target_os = "android"))]
        {
            super::select_desktop_backend()?;
            slint::set_xdg_app_id(super::APP_ID)?;
        }
        let ui = Desktop::new()?;
        ui.set_desktop_services(cfg!(native_media));
        ui.global::<Preferences>()
            .set_mobile(cfg!(target_os = "android"));
        #[cfg(target_os = "android")]
        crate::android::bind(&ui);
        run_desktop_ui(&ui, mode, plan, None, make_chat)
    })
}

fn run_desktop_ui(
    ui: &Desktop,
    mode: LaunchMode,
    plan: ProfilePlan,
    browser: Option<NativeUrlOpener>,
    make_chat: impl FnOnce(&Desktop, Handle, NativeNotice, NativeUrlOpener) -> Box<dyn Chat>,
) -> Result<(), HostError> {
    configure_session(ui, mode);
    let handles = install_desktop_host(ui);
    #[cfg(not(target_os = "android"))]
    super::configure_window(ui);

    // Show the shell and reapply the remembered zoom before any profile,
    // keyring or HTTP work can wait.
    let wait_for_tray =
        cfg!(any(target_os = "linux", windows)) && mode.autostart() && ui.get_desktop_services();
    if !wait_for_tray {
        ui.show()?;
        handles.zoom.reapply();
    }

    let runtime = Builder::new_multi_thread()
        .worker_threads(DESKTOP_RUNTIME_WORKERS)
        .thread_name("talk-desktop-runtime")
        .enable_all()
        .build()
        .map_err(|_| HostError::Runtime)?;
    let handle = runtime.handle().clone();

    let browser = browser.unwrap_or_else(|| NativeUrlOpener::for_desktop(ui));
    #[cfg(target_os = "linux")]
    let monitor = if ui.get_desktop_services()
        && let ProfilePlan::Saved(saved) = &plan
        && crate::linux::bus::is_local_session_address(&saved.bus_address)
    {
        crate::linux::services::install_alerts(ui, saved.bus_address.clone(), handle.clone());
        Some(crate::linux::tray::TrayMonitor::start(
            &saved.bus_address,
            crate::linux::tray::DEFAULT_TIMEOUT,
            &handle,
        ))
    } else {
        None
    };
    #[cfg(native_media)]
    if ui.get_desktop_services() && mode.uses_saved_profile() {
        super::alerts::install_sound(ui, handle.clone());
        #[cfg(not(target_os = "linux"))]
        super::alerts::install(ui, handle.clone());
    }
    let source = plan.build(&handle)?;
    let chat = make_chat(ui, handle.clone(), handles.notice.clone(), browser.clone());

    let state = Rc::new(HostState {
        ui: ui.as_weak(),
        browser: browser.clone(),
        zoom: handles.zoom.clone(),
        awaiting_startup: Cell::new(wait_for_tray),
        healthy: Cell::new(None),
        #[cfg(target_os = "linux")]
        monitor,
        closing: Cell::new(false),
        chat: RefCell::new(Some(chat)),
        accounts: RefCell::new(None),
        chat_finish_started: Cell::new(false),
        profile_finish_started: Cell::new(false),
        chat_done: Cell::new(false),
        profile_done: Cell::new(false),
        profile_ok: Cell::new(false),
        finished: Cell::new(false),
    });

    let accounts_browser = browser;
    let publish_state = Rc::downgrade(&state);
    let accounts = AccountsCoordinator::start(
        ui,
        handle.clone(),
        source,
        handles.notice.clone(),
        move |url| accounts_browser.open(url),
        move |profile, session| {
            if let Some(state) = publish_state.upgrade() {
                HostState::publish(&state, profile, session);
            }
        },
    );
    *state.accounts.borrow_mut() = Some(accounts);
    install_close_handler(ui, &state);
    #[cfg(target_os = "linux")]
    state.install_tray(ui);
    #[cfg(windows)]
    if ui.get_desktop_services() && mode.uses_saved_profile() {
        state.install_windows_tray(ui, &handle);
    }

    // `run_event_loop()` exits once the last window or tray icon is hidden;
    // keep Slint alive after hiding the window until both drain callbacks quit.
    let loop_result = slint::run_event_loop_until_quit();
    let outcome = state.finished.get()
        && state.chat_done.get()
        && state.profile_done.get()
        && state.profile_ok.get();
    drop(state);
    runtime.shutdown_background();
    drop(handles);
    loop_result?;
    if outcome {
        Ok(())
    } else {
        Err(HostError::ShutdownFailed)
    }
}

fn install_close_handler(ui: &Desktop, state: &Rc<HostState>) {
    let weak = Rc::downgrade(state);
    ui.on_quit_app(move || {
        if let Some(state) = weak.upgrade()
            && let Some(ui) = state.ui.upgrade()
        {
            HostState::request_close(&state, &ui);
        }
    });
    let weak = Rc::downgrade(state);
    ui.on_attention_required(move || {
        if let Some(state) = weak.upgrade()
            && let Some(ui) = state.ui.upgrade()
            && !ui.window().is_visible()
        {
            state.reveal(&ui);
        }
    });
    let weak = Rc::downgrade(state);
    ui.window().on_close_requested(move || {
        let Some(state) = weak.upgrade() else {
            return CloseRequestResponse::KeepWindowShown;
        };
        let Some(ui) = state.ui.upgrade() else {
            return CloseRequestResponse::KeepWindowShown;
        };
        #[cfg(any(target_os = "linux", windows))]
        if !state.closing.get()
            && tray_policy::on_close(
                ui.global::<Preferences>().get_close_to_tray(),
                state.usable_tray(),
            ) == CloseAction::Hide
        {
            if !ui.get_preview_file().is_empty() {
                ui.invoke_action("close-preview".into());
            }
            if !ui.get_call_view().title.is_empty() {
                ui.invoke_call_action("leave".into());
            }
            ui.invoke_forget_reading_focus();
            let _ = ui.hide();
            ui.invoke_tail_changed();
            return CloseRequestResponse::KeepWindowShown;
        }
        HostState::request_close(&state, &ui)
    });
}

struct HostState {
    zoom: super::NativeZoom,
    awaiting_startup: Cell<bool>,
    healthy: Cell<Option<bool>>,
    #[cfg(target_os = "linux")]
    monitor: Option<crate::linux::tray::TrayMonitor>,
    ui: slint::Weak<Desktop>,
    browser: NativeUrlOpener,
    closing: Cell<bool>,
    chat: RefCell<Option<Box<dyn Chat>>>,
    accounts: RefCell<Option<AccountsCoordinator>>,
    chat_finish_started: Cell<bool>,
    profile_finish_started: Cell<bool>,
    chat_done: Cell<bool>,
    profile_done: Cell<bool>,
    profile_ok: Cell<bool>,
    finished: Cell<bool>,
}

impl HostState {
    fn reveal(&self, ui: &Desktop) {
        if self.closing.get() {
            return;
        }
        self.awaiting_startup.set(false);
        if ui.show().is_ok() {
            self.zoom.reapply();
        }
    }

    #[cfg(any(target_os = "linux", windows))]
    fn usable_tray(&self) -> bool {
        #[cfg(target_os = "linux")]
        if let Some(m) = &self.monitor {
            return !m.is_finished()
                && m.latest().is_some_and(|o| o.is_usable())
                && self
                    .ui
                    .upgrade()
                    .is_some_and(|ui| ui.global::<Preferences>().get_tray_available());
        }
        #[cfg(windows)]
        return self
            .ui
            .upgrade()
            .is_some_and(|ui| ui.global::<Preferences>().get_tray_available());
        #[cfg(not(windows))]
        false
    }

    #[cfg(any(target_os = "linux", windows))]
    fn make_tray(self: &Rc<Self>, ui: &Desktop) -> Option<crate::NativeTray> {
        if self.awaiting_startup.get() {
            let weak = Rc::downgrade(self);
            slint::Timer::single_shot(std::time::Duration::from_secs(2), move || {
                if let Some(state) = weak.upgrade()
                    && state.awaiting_startup.get()
                    && let Some(ui) = state.ui.upgrade()
                {
                    state.reveal(&ui);
                }
            });
        }
        #[cfg(target_os = "linux")]
        self.monitor.as_ref()?;
        let tray = crate::NativeTray::new().ok()?;
        let weak = Rc::downgrade(self);
        tray.on_show_window(move || {
            if let Some(state) = weak.upgrade()
                && let Some(ui) = state.ui.upgrade()
            {
                state.reveal(&ui);
            }
        });
        let weak = Rc::downgrade(self);
        tray.on_quit_app(move || {
            if let Some(state) = weak.upgrade()
                && let Some(ui) = state.ui.upgrade()
            {
                Self::request_close(&state, &ui);
            }
        });
        let icon = tray.as_weak();
        ui.on_tray_changed(move |unread, symbolic| {
            if let Some(icon) = icon.upgrade() {
                icon.set_unread_count(unread);
                icon.set_symbolic(symbolic);
            }
        });
        Some(tray)
    }

    #[cfg(windows)]
    fn install_windows_tray(self: &Rc<Self>, ui: &Desktop, runtime: &Handle) {
        let Some(tray) = self.make_tray(ui) else {
            return;
        };
        if tray.show().is_err() {
            return;
        }
        let weak = Rc::downgrade(self);
        let runtime = runtime.clone();
        let _ = slint::spawn_local(async move {
            loop {
                // Slint show() can succeed with no Explorer running. Check
                // that the shell still recognizes our actual icon and
                // recover a hidden window if that ceases to be true.
                let usable = runtime
                    .spawn_blocking(crate::win::tray_available)
                    .await
                    .unwrap_or(false);
                let Some(state) = weak.upgrade().filter(|s| !s.closing.get()) else {
                    break;
                };
                let Some(ui) = state.ui.upgrade() else { break };
                state.tray_status(&ui, usable);
                drop(ui);
                drop(state);
                if runtime
                    .spawn(async { tokio::time::sleep(std::time::Duration::from_secs(2)).await })
                    .await
                    .is_err()
                {
                    break;
                }
            }
            let _ = tray.hide();
        });
    }

    #[cfg(any(target_os = "linux", windows))]
    fn tray_status(&self, ui: &Desktop, usable: bool) {
        let preferences = ui.global::<Preferences>();
        let was_usable = preferences.get_tray_available();
        preferences.set_tray_available(usable);
        if self.awaiting_startup.get() {
            if usable && self.healthy.get() == Some(true) {
                self.awaiting_startup.set(false);
            }
        } else if tray_policy::on_tray_loss(
            was_usable,
            usable,
            !ui.window().is_visible(),
            self.closing.get(),
        ) == TrayLossAction::Reveal
        {
            self.reveal(ui);
        }
    }

    #[cfg(target_os = "linux")]
    fn install_tray(self: &Rc<Self>, ui: &Desktop) {
        use crate::linux::tray::TrayEvidence;
        let Some(tray) = self.make_tray(ui) else {
            return;
        };
        let Some(monitor) = &self.monitor else { return };
        let mut updates = monitor.subscribe();
        let weak = Rc::downgrade(self);
        let _ = slint::spawn_local(async move {
            // Slint's show() only sets visibility. ksni handles watcher
            // restarts. Only monitor evidence can authorize hiding a window.
            let mut shown = false;
            loop {
                let observation = (*updates.borrow_and_update()).unwrap_or_default();
                if let Some(state) = weak.upgrade()
                    && !state.closing.get()
                    && let Some(ui) = state.ui.upgrade()
                {
                    if !shown
                        && observation.watcher == TrayEvidence::Present
                        && observation.host == TrayEvidence::Present
                    {
                        shown = tray.show().is_ok();
                    }
                    let usable = shown && observation.is_usable();
                    state.tray_status(&ui, usable);
                } else {
                    break;
                }
                if updates.changed().await.is_err() {
                    if let Some(state) = weak.upgrade()
                        && let Some(ui) = state.ui.upgrade()
                    {
                        ui.global::<Preferences>().set_tray_available(false);
                        if !ui.window().is_visible() {
                            state.reveal(&ui);
                        }
                    }
                    break;
                }
            }
            if shown {
                let _ = tray.hide();
            }
        });
    }

    fn publish(state: &Rc<Self>, profile: DesktopProfile, session: Option<AccountSession>) {
        if state.closing.get() {
            return;
        }
        state.healthy.set(Some(session.is_some()));
        #[cfg(any(target_os = "linux", windows))]
        if state.awaiting_startup.get()
            && let Some(ui) = state.ui.upgrade()
        {
            let background = profile.app.launch_in_background;
            let healthy = session.is_some();
            match tray_policy::on_startup(true, background, healthy, state.usable_tray()) {
                StartupAction::Hide => state.awaiting_startup.set(false),
                // The tray may still register before the startup deadline.
                StartupAction::Show if background && healthy => {}
                StartupAction::Show => state.reveal(&ui),
            }
        }
        if session.is_some()
            && let Some(ui) = state.ui.upgrade()
        {
            let preferences = ui.global::<Preferences>();
            #[cfg(target_os = "android")]
            {
                crate::android::hide_keyboard();
                if preferences.get_notifications() {
                    crate::android::notification_permission(false);
                }
            }
            if preferences.get_open() {
                preferences.set_open(false);
            }
        }
        if state.closing.get() {
            return;
        }
        // Publication is assumed non-reentrant: the handler is moved out
        // while `replace` runs, so a reentrant publish would find no chat.
        let Some(mut chat) = state.chat.borrow_mut().take() else {
            return;
        };
        chat.replace(profile, session);
        *state.chat.borrow_mut() = Some(chat);
        if state.closing.get() {
            Self::start_chat_finish(state);
        }
    }

    fn request_close(state: &Rc<Self>, ui: &Desktop) -> CloseRequestResponse {
        if state.closing.replace(true) {
            return CloseRequestResponse::KeepWindowShown;
        }
        state.browser.invalidate();
        ui.invoke_forget_reading_focus();
        let _ = ui.hide();
        // Hide explicitly and keep the window shown to Slint's close dispatch;
        // the remaining acknowledgements own the final event-loop exit.
        Self::start_chat_finish(state);
        Self::start_profile_finish(state);
        CloseRequestResponse::KeepWindowShown
    }

    fn start_chat_finish(state: &Rc<Self>) {
        if state.chat_finish_started.get() {
            return;
        }
        let Some(mut chat) = state.chat.borrow_mut().take() else {
            return;
        };
        state.chat_finish_started.set(true);
        let weak = Rc::downgrade(state);
        chat.finish(Box::new(move || {
            if let Some(state) = weak.upgrade()
                && !state.chat_done.replace(true)
            {
                Self::check_finished(&state);
            }
        }));
        *state.chat.borrow_mut() = Some(chat);
        Self::check_finished(state);
    }

    fn start_profile_finish(state: &Rc<Self>) {
        if state.profile_finish_started.replace(true) {
            return;
        }
        let weak = Rc::downgrade(state);
        let accounts = state.accounts.borrow();
        if let Some(accounts) = accounts.as_ref() {
            accounts.finish(move |ok| {
                if let Some(state) = weak.upgrade()
                    && !state.profile_done.replace(true)
                {
                    state.profile_ok.set(ok);
                    Self::check_finished(&state);
                }
            });
        } else {
            drop(accounts);
            state.profile_done.set(true);
            state.profile_ok.set(false);
            Self::check_finished(state);
        }
    }

    fn check_finished(state: &Rc<Self>) {
        if state.chat_done.get() && state.profile_done.get() && !state.finished.replace(true) {
            let _ = slint::quit_event_loop();
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::accounts::ProfileSource;
    use crate::launch::LaunchMode;
    use std::cell::Cell;
    use std::ffi::OsString;
    use std::path::PathBuf;

    #[test]
    fn process_planning_never_loads_environment_for_session_only() {
        for saved_supported in [true, false] {
            let called = Cell::new(false);
            let plan = plan_for_mode(LaunchMode::SessionOnly, saved_supported, || {
                called.set(true);
                HostEnvironment::default()
            })
            .expect("session-only plan");
            assert!(matches!(plan, ProfilePlan::SessionOnly));
            assert!(!called.get());
        }
        for mode in [LaunchMode::Help, LaunchMode::Invalid] {
            let called = Cell::new(false);
            let result = plan_for_mode(mode, true, || {
                called.set(true);
                HostEnvironment::default()
            });
            assert!(matches!(result, Err(HostError::UnsupportedLaunchMode)));
            assert!(!called.get());
        }
    }

    #[test]
    fn non_linux_saved_planning_fails_before_loading_or_resolving() {
        for mode in [LaunchMode::Saved, LaunchMode::Autostart] {
            let called = Cell::new(false);
            let result = plan_for_mode(mode, false, || {
                called.set(true);
                HostEnvironment::new(Some(OsString::from("relative/invalid")), None, None)
            });
            assert!(matches!(result, Err(HostError::UnsupportedSavedLaunch)));
            assert!(!called.get());

            let invalid_environment =
                HostEnvironment::new(Some(OsString::from("relative/invalid")), None, None);
            let result = plan_for(HostProfile::Environment(invalid_environment), mode, false);
            assert!(matches!(result, Err(HostError::UnsupportedSavedLaunch)));

            let result = plan_for(
                HostProfile::Source(ProfileSource::session_only()),
                mode,
                false,
            );
            assert!(matches!(result, Err(HostError::UnsupportedSavedLaunch)));
        }
    }

    #[test]
    fn linux_saved_planning_loads_lazy_environment_and_resolves_paths() {
        let called = Cell::new(false);
        let plan = plan_for_mode(LaunchMode::Autostart, true, || {
            called.set(true);
            HostEnvironment::new(
                Some(OsString::from("/synthetic/config")),
                Some(OsString::from("/synthetic/home")),
                Some(OsString::from("unix:path=/synthetic/bus")),
            )
        })
        .expect("linux saved plan");
        assert!(called.get());
        match plan {
            ProfilePlan::Saved(saved) => {
                assert_eq!(
                    saved.config_file,
                    PathBuf::from("/synthetic/config/Nextcloud/NextcloudTalkQtNative.conf")
                );
                assert_eq!(saved.bus_address, "unix:path=/synthetic/bus");
            }
            _ => panic!("expected saved plan"),
        }

        let result = plan_for_mode(LaunchMode::Saved, true, || {
            HostEnvironment::new(Some(OsString::from("relative/config")), None, None)
        });
        assert!(matches!(
            result,
            Err(HostError::Configuration(
                "An absolute configuration directory is required."
            ))
        ));
    }
}
