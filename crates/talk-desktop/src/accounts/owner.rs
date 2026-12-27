//! Serialized blocking owner for profile storage and credentials.
//!
//! One bounded thread owns the `AccountRepository` and injected credential
//! backend. Callers submit short commands from the Slint thread and await their
//! oneshot replies without blocking the UI. No UI types or callbacks run here.

use std::sync::mpsc::{self, Receiver, SyncSender};

use talk_api::{AccountSession, Credentials};

use crate::profile::{
    AccountRepository, AppSettings, CredentialBackend, DesktopProfile, Error as RepoError,
    SavedAccount as ProfileAccount, SessionCredentials, SettingsStore, is_safe_account_server,
};

const OWNER_QUEUE: usize = 3;

/// Explicit failure marker for startup-entry inspection or mutation. Details
/// stay inside the platform backend; callers surface fixed user notices and
/// never paths or secrets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StartupError;

/// Owner-thread startup integration seam. `enabled` reports the actual entry
/// state (`Ok(false)` only for a missing/non-regular entry) and `set_enabled`
/// applies an explicit toggle. Implementations run only on the profile-owner
/// thread and never touch the UI.
pub trait StartupBackend: Send {
    fn enabled(&mut self) -> Result<bool, StartupError>;
    fn set_enabled(&mut self, enabled: bool) -> Result<(), StartupError>;
}

/// Explicit profile backend source. Session-only mode constructs only volatile
/// credentials and never opens `SettingsStore` or constructs startup state;
/// saved mode constructs the injected credential backend on the profile-owner
/// thread and rejects a non-persistent backend rather than downgrading to a
/// temporary session.
///
/// The existing [`ProfileSource::saved`] constructor has no startup/login
/// integration: it never reads the host environment or accepts startup
/// changes. Hosts with a startup registration and isolated owner tests use
/// [`ProfileSource::saved_with_startup`] with an explicit backend.
pub enum ProfileSource {
    SessionOnly,
    Saved {
        store: SettingsStore,
        backend: Box<dyn FnOnce() -> Box<dyn CredentialBackend> + Send>,
    },
    SavedWithStartup {
        store: SettingsStore,
        backend: Box<dyn FnOnce() -> Box<dyn CredentialBackend> + Send>,
        startup: Box<dyn StartupBackend + Send>,
    },
}

impl ProfileSource {
    pub fn session_only() -> Self {
        Self::SessionOnly
    }

    pub fn saved(
        store: SettingsStore,
        backend: impl FnOnce() -> Box<dyn CredentialBackend> + Send + 'static,
    ) -> Self {
        Self::Saved {
            store,
            backend: Box::new(backend),
        }
    }

    /// Saved profile with an explicit startup-entry backend. The startup
    /// backend is moved to and used only on the profile-owner thread.
    pub fn saved_with_startup(
        store: SettingsStore,
        backend: impl FnOnce() -> Box<dyn CredentialBackend> + Send + 'static,
        startup: impl StartupBackend + 'static,
    ) -> Self {
        Self::SavedWithStartup {
            store,
            backend: Box::new(backend),
            startup: Box::new(startup),
        }
    }

    pub(crate) fn is_saved(&self) -> bool {
        matches!(self, Self::Saved { .. } | Self::SavedWithStartup { .. })
    }
}

#[derive(Clone, PartialEq, Eq, Default)]
pub(super) struct Snapshot {
    pub(super) app: AppSettings,
    pub(super) startup: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Save {
    Ok,
    Startup,
    Rejected,
    Lost,
    Rollback,
}

pub(super) struct Loaded {
    #[cfg(target_os = "android")]
    pub(super) pending_login: Result<Option<talk_api::LoginStart>, ()>,
    pub(super) profile: DesktopProfile,
    pub(super) session: Option<AccountSession>,
    pub(super) persistent: bool,
    pub(super) startup: Result<bool, StartupError>,
}

pub(super) struct CommitResult {
    pub(super) result: Result<(), RepoError>,
    pub(super) profile: DesktopProfile,
    pub(super) session: Option<AccountSession>,
}

pub(super) struct SettingsResult {
    pub(super) committed: Snapshot,
    pub(super) outcome: Save,
}

pub(super) enum AccountOp {
    Login {
        account: ProfileAccount,
        password: String,
    },
    Select(String),
    Remove(String),
    Refresh,
}

pub(super) enum Command {
    Open {
        reply: tokio::sync::oneshot::Sender<Option<Loaded>>,
    },
    Commit {
        op: AccountOp,
        reply: tokio::sync::oneshot::Sender<CommitResult>,
    },
    Settings {
        next: Snapshot,
        change_entry: bool,
        previous_startup: bool,
        reply: tokio::sync::oneshot::Sender<SettingsResult>,
    },
}

pub(super) struct Owner {
    sender: SyncSender<Command>,
}

impl Owner {
    pub(super) fn spawn(source: ProfileSource) -> Self {
        let (sender, receiver) = mpsc::sync_channel::<Command>(OWNER_QUEUE);
        // A spawn failure drops the closure owning `receiver`, so every later
        // try_send observes Disconnected and returns the refused command. No
        // separate UI error path is needed.
        let _ = std::thread::Builder::new()
            .name("talk-profile-owner".to_owned())
            .spawn(move || owner_main(source, receiver));
        Self { sender }
    }

    /// Returns the refused command when the bounded queue is full/disconnected.
    pub(super) fn send(&self, command: Command) -> Option<Command> {
        match self.sender.try_send(command) {
            Ok(()) => None,
            Err(mpsc::TrySendError::Full(command))
            | Err(mpsc::TrySendError::Disconnected(command)) => Some(command),
        }
    }
}

type Startup = Option<Box<dyn StartupBackend + Send>>;

fn owner_main(source: ProfileSource, receiver: Receiver<Command>) {
    let (store, mut backend, mut startup): (_, Box<dyn CredentialBackend>, _) = match source {
        ProfileSource::SessionOnly => (None, Box::new(SessionCredentials::default()), None),
        ProfileSource::Saved { store, backend } => (Some(store), backend(), None),
        ProfileSource::SavedWithStartup {
            store,
            backend,
            startup,
        } => (Some(store), backend(), Some(startup)),
    };
    let persistent = store.is_some();
    if persistent && !backend.persistent() {
        return reject_unavailable(receiver);
    }
    loop {
        match receiver.recv() {
            Ok(Command::Open { reply }) => {
                match AccountRepository::open(store.clone(), backend.as_mut()) {
                    Ok(mut repo) => {
                        let loaded = load_snapshot(&mut repo, persistent, &mut startup);
                        let _ = reply.send(Some(loaded));
                        opened_loop(&mut repo, &receiver, persistent, &mut startup);
                        return;
                    }
                    Err(_) => {
                        let _ = reply.send(None);
                    }
                }
            }
            Ok(command) => reject_command(command),
            Err(_) => return,
        }
    }
}

fn reject_unavailable(receiver: Receiver<Command>) {
    while let Ok(command) = receiver.recv() {
        reject_command(command);
    }
}

fn reject_command(command: Command) {
    match command {
        Command::Open { reply } => {
            let _ = reply.send(None);
        }
        Command::Commit { reply, .. } => {
            let _ = reply.send(CommitResult {
                result: Err(RepoError::Settings),
                profile: DesktopProfile::default(),
                session: None,
            });
        }
        Command::Settings { reply, .. } => {
            let _ = reply.send(SettingsResult {
                committed: Snapshot::default(),
                outcome: Save::Rejected,
            });
        }
    }
}

fn opened_loop(
    repo: &mut AccountRepository<'_>,
    receiver: &Receiver<Command>,
    persistent: bool,
    startup: &mut Startup,
) {
    while let Ok(command) = receiver.recv() {
        match command {
            Command::Open { reply } => {
                let _ = reply.send(Some(load_snapshot(repo, persistent, startup)));
            }
            Command::Commit { op, reply } => {
                let result = match op {
                    AccountOp::Login { account, password } => repo.login(account, &password),
                    AccountOp::Select(id) => repo.select(&id),
                    AccountOp::Remove(id) => repo.remove(&id),
                    AccountOp::Refresh => Ok(()),
                };
                let session = if result.is_ok() {
                    active_session(repo)
                } else {
                    None
                };
                let _ = reply.send(CommitResult {
                    result,
                    profile: repo.profile().clone(),
                    session,
                });
            }
            Command::Settings {
                next,
                change_entry,
                previous_startup,
                reply,
            } => {
                let _ = reply.send(write_settings(
                    repo,
                    next,
                    change_entry,
                    previous_startup,
                    startup,
                ));
            }
        }
    }
}

fn load_snapshot(
    repo: &mut AccountRepository<'_>,
    persistent: bool,
    startup: &mut Startup,
) -> Loaded {
    let startup = startup
        .as_mut()
        .map_or(Ok(false), |backend| backend.enabled());
    Loaded {
        #[cfg(target_os = "android")]
        pending_login: if persistent {
            let profile = repo.profile();
            let active = if profile.accounts.is_empty() {
                ""
            } else {
                profile.active_account_id(true)
            };
            crate::android::login::restore(active)
        } else {
            Ok(None)
        },
        profile: repo.profile().clone(),
        session: active_session(repo),
        persistent,
        startup,
    }
}

fn active_session(repo: &mut AccountRepository<'_>) -> Option<AccountSession> {
    let current = {
        let profile = repo.profile();
        let active = profile.active_account_id(true);
        profile
            .accounts
            .iter()
            .find(|account| account.id == active)?
            .clone()
    };
    if !is_safe_account_server(&current.server_url)
        || current.login_name.is_empty()
        || current.login_name.contains(':')
        || current.login_name.contains('\0')
        || current.display_name.contains('\0')
        || current.user_id.contains('\0')
    {
        return None;
    }
    let password = repo.active_credential().ok()?;
    if password.is_empty() || password.contains('\0') {
        return None;
    }
    let user_id = if current.user_id.is_empty() {
        current.login_name.clone()
    } else {
        current.user_id
    };
    Some(AccountSession::new(
        current.server_url,
        Credentials::new(current.login_name, password),
        current.display_name,
        user_id,
    ))
}

fn write_settings(
    repo: &mut AccountRepository<'_>,
    next: Snapshot,
    change_entry: bool,
    previous_startup: bool,
    startup: &mut Startup,
) -> SettingsResult {
    // A source without startup integration cannot apply a login-setting
    // change at all; reject it before writing the profile or any entry.
    let committed = |repo: &AccountRepository<'_>, startup, outcome| SettingsResult {
        committed: Snapshot {
            app: repo.profile().app.clone(),
            startup,
        },
        outcome,
    };
    if (change_entry && startup.is_none()) || repo.update_settings(next.app.clone()).is_err() {
        return committed(repo, previous_startup, Save::Rejected);
    }
    let Some(backend) = startup.as_mut().filter(|_| change_entry) else {
        return committed(repo, next.startup, Save::Ok);
    };
    if backend.set_enabled(next.startup).is_ok() {
        return committed(repo, next.startup, Save::Ok);
    }
    let Ok(actual) = backend.enabled() else {
        return committed(repo, false, Save::Rollback);
    };
    let mut corrected = next.app;
    corrected.run_on_startup = actual;
    let outcome = if repo.update_settings(corrected).is_ok() {
        Save::Startup
    } else {
        Save::Rollback
    };
    committed(repo, actual, outcome)
}
