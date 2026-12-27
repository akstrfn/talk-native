//! Pure tray/window policy decisions shared by the desktop host.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloseAction {
    Quit,
    Hide,
}

/// Hiding on close requires both the user setting and positive tray evidence.
pub const fn on_close(close_to_tray: bool, tray_usable: bool) -> CloseAction {
    if close_to_tray && tray_usable {
        CloseAction::Hide
    } else {
        CloseAction::Quit
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartupAction {
    Show,
    Hide,
}

/// A background autostart may start hidden only with a healthy account and
/// a usable tray. This is independent of the close-to-tray preference.
pub const fn on_startup(
    autostart: bool,
    launch_in_background: bool,
    account_healthy: bool,
    tray_usable: bool,
) -> StartupAction {
    if autostart && launch_in_background && account_healthy && tray_usable {
        StartupAction::Hide
    } else {
        StartupAction::Show
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayLossAction {
    None,
    Reveal,
}

/// Only losing a previously usable tray while the window is hidden reveals it.
/// Recovery never re-hides the window and an explicit quit suppresses reveal.
pub const fn on_tray_loss(
    was_usable: bool,
    now_usable: bool,
    window_hidden: bool,
    quitting: bool,
) -> TrayLossAction {
    if was_usable && !now_usable && window_hidden && !quitting {
        TrayLossAction::Reveal
    } else {
        TrayLossAction::None
    }
}
