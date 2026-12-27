//! Cross-platform profile model shared by the settings codec, repository and
//! platform storage. No Linux dependencies are allowed in this module.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// Desktop preferences stored under `[app]`, plus the account selection mirrored
/// under `[app] lastActiveAccountId` for hosts with an app config section.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct AppSettings {
    pub theme_mode: i32,
    pub log_level: i32,
    pub zoom_percent: i32,
    pub high_contrast: bool,
    pub large_text: bool,
    pub launch_in_background: bool,
    pub monochrome_tray: bool,
    pub notification_previews: bool,
    pub inline_images: bool,
    pub send_on_enter: bool,
    pub run_on_startup: bool,
    pub close_to_tray: bool,
    pub play_message_sound: bool,
    pub play_call_sound: bool,
    pub show_notifications: bool,
    pub last_active_account_id: String,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            theme_mode: 0,
            log_level: 1,
            zoom_percent: 100,
            high_contrast: false,
            large_text: false,
            launch_in_background: false,
            monochrome_tray: false,
            notification_previews: true,
            inline_images: true,
            send_on_enter: true,
            run_on_startup: false,
            close_to_tray: true,
            play_message_sound: true,
            play_call_sound: true,
            show_notifications: true,
            last_active_account_id: String::new(),
        }
    }
}

/// Account metadata persisted in the QSettings `accounts/list` byte array.
/// Credentials are deliberately not part of this type.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SavedAccount {
    pub id: String,
    pub server_url: String,
    pub login_name: String,
    pub display_name: String,
    pub user_id: String,
    pub talk_capabilities: Map<String, Value>,
}

/// Complete desktop profile snapshot as read from or written to the explicit
/// settings file. Unknown QSettings keys, comments and account extensions are
/// preserved by the codec and are not represented here.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DesktopProfile {
    pub app: AppSettings,
    pub accounts: Vec<SavedAccount>,
    pub root_active_account_id: String,
}

impl DesktopProfile {
    /// Resolve the selected account without rewriting the profile on load.
    ///
    /// The connected desktop uses `[app]`; hosts without an app config section
    /// fall back to `[General]`. A stale selection resolves to the first
    /// account when accounts exist, otherwise to the selected value itself.
    pub fn active_account_id(&self, with_app_config: bool) -> &str {
        let selected = if with_app_config {
            &self.app.last_active_account_id
        } else {
            &self.root_active_account_id
        };
        if self.accounts.iter().any(|account| account.id == *selected) {
            return selected;
        }
        match self.accounts.first() {
            Some(account) => &account.id,
            None => selected,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingsError {
    Io,
    Invalid,
    Conflict,
    Credentials,
    Rollback,
}

impl std::fmt::Display for SettingsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let text = match self {
            Self::Io => "profile I/O failure",
            Self::Invalid => "invalid profile data",
            Self::Conflict => "profile conflict",
            Self::Credentials => "credential operation failed",
            Self::Rollback => "credential rollback could not be confirmed",
        };
        f.write_str(text)
    }
}

impl std::error::Error for SettingsError {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LegacySource {
    Credentials,
    Fallback,
}

/// Credential side effect accompanying a profile transaction.
///
/// `apply` runs under the cooperating-writer lock after the new profile text
/// has been prepared and validated, but before it is written. If anything after
/// `apply` fails, `rollback` is called. Implementations must decide success from
/// a fresh read-back, not from an acknowledgement alone.
pub trait AccountChange {
    fn id(&self) -> &str;
    fn apply(&mut self) -> bool;
    fn rollback(&mut self) -> bool;
}
