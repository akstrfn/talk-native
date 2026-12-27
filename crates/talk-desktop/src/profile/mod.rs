//! Saved desktop profile settings, legacy-compatible codec, platform-specific
//! atomic storage and single-owner account transactions.
//!
//! The model, codec and repository are cross-platform. Platform file
//! locking and private replacement are isolated behind `storage`/`private_file`.

mod codec;
mod credentials;
mod model;
#[cfg(any(target_os = "linux", target_os = "android"))]
pub mod private_file;
mod repository;
mod settings_store;
mod storage;

pub use credentials::{
    CredentialBackend, CredentialError, CredentialWrite, SessionCredentials, migrate_credential,
};
pub use model::{
    AccountChange, AppSettings, DesktopProfile, LegacySource, SavedAccount, SettingsError,
};
pub use repository::{AccountRepository, Change, Error, Observer, normalized_account_server};
pub use settings_store::{SettingsStore, new_account_id};

// Keep longer legacy keys usable on hosts without the native store's limit.
pub(crate) fn valid_credential_id(id: &str) -> bool {
    codec::valid_legacy_id(id) && (!cfg!(any(windows, target_os = "android")) || id.len() <= 128)
}

/// Strict account-server installation gate shared with the typed API client.
///
/// Validation is delegated to [`talk_api::Installation::parse`] so profile
/// login checks cannot drift from the protocol crate's raw installation rules.
pub fn is_safe_account_server(encoded: &str) -> bool {
    talk_api::Installation::parse(encoded).is_ok()
}

#[cfg(test)]
mod tests;
