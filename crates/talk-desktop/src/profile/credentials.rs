//! Synchronous injected credential backend and verified legacy migration.

use std::collections::BTreeMap;

use super::model::SettingsError;
use super::settings_store::SettingsStore;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CredentialError {
    Unavailable,
    Invalid,
    Conflict,
    Verification,
    Settings,
}

impl std::fmt::Display for CredentialError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let text = match self {
            Self::Unavailable => "credential backend unavailable",
            Self::Invalid => "invalid credential operation",
            Self::Conflict => "credential conflict",
            Self::Verification => "credential verification failed",
            Self::Settings => "credential settings update failed",
        };
        f.write_str(text)
    }
}

impl std::error::Error for CredentialError {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CredentialWrite {
    CreateOnly,
    Replace,
}

/// Synchronous, worker-owned credential backend.
///
/// A missing item is a successful empty read, not a locked store. A persistent
/// backend must perform fresh reads and must never verify against a cache.
/// Secrets are intentionally not formatted by any type in this module.
pub trait CredentialBackend {
    fn persistent(&self) -> bool;
    fn read(&mut self, id: &str) -> Result<String, CredentialError>;
    fn write(
        &mut self,
        id: &str,
        value: &str,
        mode: CredentialWrite,
    ) -> Result<(), CredentialError>;
    fn erase(&mut self, id: &str) -> Result<(), CredentialError>;
}

/// Volatile credentials for explicit session-only login. Never touches disk.
#[derive(Default)]
pub struct SessionCredentials {
    items: BTreeMap<String, String>,
}

impl CredentialBackend for SessionCredentials {
    fn persistent(&self) -> bool {
        false
    }

    fn read(&mut self, id: &str) -> Result<String, CredentialError> {
        Ok(self.items.get(id).cloned().unwrap_or_default())
    }

    fn write(
        &mut self,
        id: &str,
        value: &str,
        mode: CredentialWrite,
    ) -> Result<(), CredentialError> {
        if id.is_empty() || value.is_empty() {
            return Err(CredentialError::Invalid);
        }
        if mode == CredentialWrite::CreateOnly && self.items.contains_key(id) {
            return Err(CredentialError::Conflict);
        }
        self.items.insert(id.to_string(), value.to_string());
        Ok(())
    }

    fn erase(&mut self, id: &str) -> Result<(), CredentialError> {
        self.items.remove(id);
        Ok(())
    }
}

/// Move verified legacy plaintext into a persistent backend, then remove only
/// unchanged matching source lines from the explicit settings file.
///
/// Existing destinations are never overwritten, changed sources are never
/// deleted, and no new plaintext fallback is written.
pub fn migrate_credential(
    settings: &SettingsStore,
    backend: &mut dyn CredentialBackend,
    id: &str,
) -> Result<(), CredentialError> {
    if !backend.persistent() {
        return Err(CredentialError::Unavailable);
    }
    let mut failure = CredentialError::Settings;
    let migrated = settings.migrate_legacy(id, |source| {
        let stored = match backend.read(id) {
            Ok(stored) => stored,
            Err(error) => {
                failure = error;
                return false;
            }
        };
        if !stored.is_empty() {
            // A previous attempt may have completed the write but not cleanup.
            failure = CredentialError::Conflict;
            return stored == source;
        }
        if let Err(error) = backend.write(id, source, CredentialWrite::CreateOnly) {
            failure = error;
            return false;
        }
        match backend.read(id) {
            Ok(readback) if readback == source => true,
            _ => {
                failure = CredentialError::Verification;
                false
            }
        }
    });
    match migrated {
        Ok(()) => Ok(()),
        Err(SettingsError::Conflict) => Err(CredentialError::Conflict),
        Err(_) => Err(failure),
    }
}
