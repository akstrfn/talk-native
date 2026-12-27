//! Single-owner account repository for saved and temporary profile modes.

use super::credentials::{CredentialBackend, CredentialError, CredentialWrite};
use super::is_safe_account_server;
use super::model::{
    AccountChange, AppSettings, DesktopProfile, LegacySource, SavedAccount, SettingsError,
};
use super::settings_store::{SettingsStore, new_account_id};

pub type Observer<'a> = Box<dyn FnMut(Change, &DesktopProfile) + 'a>;

fn trimmed_account_server(server: &str) -> &str {
    server.trim_matches(|ch| matches!(ch, ' ' | '\t' | '\r' | '\n'))
}

/// Trim surrounding ASCII whitespace and one trailing slash, matching the
/// historical comparison rules for saved profiles and temporary logins.
pub fn normalized_account_server(server: &str) -> &str {
    let trimmed = trimmed_account_server(server);
    trimmed.strip_suffix('/').unwrap_or(trimmed)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Change {
    Settings,
    Selection,
    Login,
    Removal,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Invalid,
    Settings,
    Credentials,
    Conflict,
    Rollback,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let text = match self {
            Self::Invalid => "invalid account operation",
            Self::Settings => "profile settings failure",
            Self::Credentials => "credential failure",
            Self::Conflict => "profile or credential conflict",
            Self::Rollback => "credential rollback could not be confirmed",
        };
        f.write_str(text)
    }
}

impl std::error::Error for Error {}

fn account_error(error: SettingsError) -> Error {
    match error {
        SettingsError::Conflict => Error::Conflict,
        SettingsError::Credentials => Error::Credentials,
        SettingsError::Rollback => Error::Rollback,
        SettingsError::Io | SettingsError::Invalid => Error::Settings,
    }
}

fn set_credential(
    backend: &mut dyn CredentialBackend,
    id: &str,
    value: &str,
    exists: bool,
) -> Result<(), CredentialError> {
    if value.is_empty() {
        backend.erase(id)
    } else {
        backend.write(
            id,
            value,
            if exists {
                CredentialWrite::Replace
            } else {
                CredentialWrite::CreateOnly
            },
        )
    }
}

struct ReplaceCredentialEdit<'b> {
    id: String,
    backend: &'b mut dyn CredentialBackend,
    password: String,
    adding: bool,
    previous: String,
    attempted: bool,
}

impl<'b> ReplaceCredentialEdit<'b> {
    fn new(backend: &'b mut dyn CredentialBackend, id: &str, password: &str, adding: bool) -> Self {
        Self {
            id: id.to_string(),
            backend,
            password: password.to_string(),
            adding,
            previous: String::new(),
            attempted: false,
        }
    }
}

impl AccountChange for ReplaceCredentialEdit<'_> {
    fn id(&self) -> &str {
        &self.id
    }

    fn apply(&mut self) -> bool {
        let old = match self.backend.read(&self.id) {
            Ok(old) => old,
            Err(_) => return false,
        };
        if self.adding && !old.is_empty() {
            return false;
        }
        self.previous = old;
        if self.previous == self.password {
            return true;
        }
        let exists = !self.previous.is_empty();
        let result = set_credential(&mut *self.backend, &self.id, &self.password, exists);
        self.attempted = result.is_ok() || matches!(result, Err(CredentialError::Unavailable));
        if result.is_err() {
            return false;
        }
        match self.backend.read(&self.id) {
            Ok(readback) => readback == self.password,
            Err(_) => false,
        }
    }

    fn rollback(&mut self) -> bool {
        if !self.attempted {
            return true;
        }
        let current = match self.backend.read(&self.id) {
            Ok(current) => current,
            Err(_) => return false,
        };
        if current != self.password {
            return current == self.previous;
        }
        let exists = !self.password.is_empty();
        let _ = set_credential(&mut *self.backend, &self.id, &self.previous, exists);
        match self.backend.read(&self.id) {
            Ok(readback) => readback == self.previous,
            Err(_) => false,
        }
    }
}

/// A single worker owns this repository and its injected credential backend.
/// Session-only changes live only for the lifetime of the repository.
pub struct AccountRepository<'a> {
    store: Option<SettingsStore>,
    backend: &'a mut dyn CredentialBackend,
    profile: DesktopProfile,
    observer: Option<Observer<'a>>,
}

impl<'a> AccountRepository<'a> {
    /// Open with an optional explicit settings store. A missing store is an
    /// explicit blank in-memory profile and accepts only a non-persistent
    /// credential backend.
    pub fn open(
        store: Option<SettingsStore>,
        backend: &'a mut dyn CredentialBackend,
    ) -> Result<Self, Error> {
        Self::open_with_observer(store, backend, None)
    }

    /// Open and publish one notification per committed change.
    pub fn open_with_observer(
        store: Option<SettingsStore>,
        backend: &'a mut dyn CredentialBackend,
        observer: Option<Observer<'a>>,
    ) -> Result<Self, Error> {
        let Some(store) = store else {
            if backend.persistent() {
                return Err(Error::Invalid);
            }
            return Ok(Self {
                store: None,
                backend,
                profile: DesktopProfile::default(),
                observer,
            });
        };
        let profile = store.load().map_err(account_error)?;
        Ok(Self {
            store: Some(store),
            backend,
            profile,
            observer,
        })
    }

    pub fn profile(&self) -> &DesktopProfile {
        &self.profile
    }

    /// Read the active credential from the injected backend, then from legacy
    /// fallback records without mutating the file.
    pub fn active_credential(&mut self) -> Result<String, Error> {
        let id = self.profile.active_account_id(true).to_string();
        if id.is_empty() || self.profile.accounts.is_empty() {
            return Err(Error::Invalid);
        }
        let current = self.backend.read(&id).map_err(|_| Error::Credentials)?;
        if !current.is_empty() {
            return Ok(current);
        }
        let Some(store) = self.store.as_ref() else {
            return Err(Error::Credentials);
        };
        // Read through existing fallback records, but never mirror a new login.
        for source in [LegacySource::Fallback, LegacySource::Credentials] {
            match store.read_legacy(&id, source) {
                Err(_) => return Err(Error::Settings),
                Ok(existing) if !existing.is_empty() => return Ok(existing),
                Ok(_) => {}
            }
        }
        Err(Error::Credentials)
    }

    fn notify(&mut self, change: Change) {
        if let Some(observer) = self.observer.as_mut() {
            observer(change, &self.profile);
        }
    }

    fn commit_simple(&mut self, next: DesktopProfile, change: Change) -> Result<(), Error> {
        if self.backend.persistent() {
            let Some(store) = self.store.as_ref() else {
                return Err(Error::Invalid);
            };
            store
                .save(&self.profile, &next, None)
                .map_err(account_error)?;
        }
        self.profile = next;
        self.notify(change);
        Ok(())
    }

    pub fn update_settings(&mut self, mut settings: AppSettings) -> Result<(), Error> {
        settings.last_active_account_id = self.profile.app.last_active_account_id.clone();
        if settings == self.profile.app {
            return Ok(());
        }
        let mut next = self.profile.clone();
        next.app = settings;
        self.commit_simple(next, Change::Settings)
    }

    pub fn select(&mut self, id: &str) -> Result<(), Error> {
        if !self.profile.accounts.iter().any(|account| account.id == id) {
            return Err(Error::Invalid);
        }
        if id == self.profile.app.last_active_account_id {
            return Ok(());
        }
        let mut next = self.profile.clone();
        next.app.last_active_account_id = id.to_string();
        self.commit_simple(next, Change::Selection)
    }

    pub fn login(&mut self, mut account: SavedAccount, password: &str) -> Result<(), Error> {
        let raw_server = trimmed_account_server(&account.server_url);
        // Validate the raw trimmed input before historical suffix removal, so
        // ambiguous paths like `https://host//` cannot collapse to `/`.
        if !is_safe_account_server(raw_server)
            || account.login_name.is_empty()
            || password.is_empty()
            || password.contains('\0')
        {
            return Err(Error::Invalid);
        }
        let server = normalized_account_server(raw_server);
        let mut next = self.profile.clone();
        let matched = next.accounts.iter().position(|old| {
            normalized_account_server(&old.server_url) == server
                && (old.login_name == account.login_name
                    || (!account.user_id.is_empty() && old.user_id == account.user_id))
        });
        // Local IDs never come from the server. Reauthentication keeps the id.
        account.server_url = server.to_string();
        if let Some(index) = matched {
            let existing = &next.accounts[index];
            account.id = existing.id.clone();
            if account.talk_capabilities.is_empty() {
                account.talk_capabilities = existing.talk_capabilities.clone();
            }
            let id = account.id.clone();
            next.accounts[index] = account;
            next.app.last_active_account_id = id;
        } else {
            let id = new_account_id().map_err(|_| Error::Settings)?;
            account.id = id;
            next.app.last_active_account_id = account.id.clone();
            next.accounts.push(account);
        }
        let id = next.app.last_active_account_id.clone();
        self.replace_credential(&id, password, next, Change::Login)
    }

    pub fn remove(&mut self, id: &str) -> Result<(), Error> {
        let mut next = self.profile.clone();
        let before = next.accounts.len();
        next.accounts.retain(|account| account.id != id);
        if next.accounts.len() == before {
            return Err(Error::Invalid);
        }
        if self.profile.active_account_id(true) == id {
            next.app.last_active_account_id = next
                .accounts
                .first()
                .map(|account| account.id.clone())
                .unwrap_or_default();
        }
        self.replace_credential(id, "", next, Change::Removal)
    }

    fn replace_credential(
        &mut self,
        id: &str,
        password: &str,
        next: DesktopProfile,
        change: Change,
    ) -> Result<(), Error> {
        let adding = !self.profile.accounts.iter().any(|account| account.id == id);
        let persistent = self.backend.persistent();
        let result = {
            let Self {
                store,
                backend,
                profile,
                observer: _,
            } = self;
            let mut edit = ReplaceCredentialEdit::new(&mut **backend, id, password, adding);
            if persistent {
                match store.as_ref() {
                    Some(store) => store
                        .save(profile, &next, Some(&mut edit))
                        .map_err(account_error),
                    None => Err(Error::Invalid),
                }
            } else if !edit.apply() {
                Err(if edit.rollback() {
                    Error::Credentials
                } else {
                    Error::Rollback
                })
            } else {
                Ok(())
            }
        };
        result?;
        self.profile = next;
        self.notify(change);
        Ok(())
    }
}
