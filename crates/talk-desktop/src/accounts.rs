//! Desktop account and local-profile coordinator.
//!
//! The coordinator lives on the Slint thread and owns only UI state. A single
//! bounded blocking worker owns the profile repository and credential backend;
//! Login Flow v2 HTTP tasks run on the host-supplied Tokio runtime. Callbacks
//! hold weak references and queued results validate auth generations and the
//! closing state before touching Slint.

mod login;
mod owner;

use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

use slint::{ComponentHandle, ModelRc, VecModel};
use talk_api::{AccountSession, Installation};

use crate::host::NativeNotice;
use crate::profile::{AppSettings, DesktopProfile, Error as RepoError};
use crate::{Desktop, Preferences, SavedAccount as AccountChoice};

use owner::{AccountOp, Command, CommitResult, Loaded, Owner, Save, SettingsResult, Snapshot};
pub use owner::{ProfileSource, StartupBackend, StartupError};

const PROFILE_PROBLEM: &str = "Could not load the profile. No changes will be saved.";
const MISSING_LOGIN: &str = "Saved login unavailable. Retry or sign in again.";
const SETTINGS_FAILED: &str =
    "Could not save your settings. Check the profile and startup permissions.";
const STARTUP_INCONSISTENT: &str =
    "Startup settings may be inconsistent. Check your login settings.";

#[derive(Default)]
struct State {
    loaded: bool,
    closing: bool,
    busy: bool,
    failed: bool,
    drain_failed: bool,
    startup_pending: bool,
    startup_uncertain: bool,
    // A lost owner reply is not evidence that any account was removed.
    confirmed_accounts: Vec<crate::profile::SavedAccount>,
    committed: Snapshot,
    wanted: Snapshot,
    fallback: Snapshot,
    change: Option<AccountOp>,
    auth: Option<talk_core::application::SignIn>,
    finished: Option<Box<dyn FnOnce(bool)>>,
}

struct Inner {
    ui: slint::Weak<Desktop>,
    runtime: tokio::runtime::Handle,
    owner: Owner,
    notice: NativeNotice,
    browser: Box<dyn Fn(&str) -> bool>,
    publish: Box<dyn Fn(DesktopProfile, Option<AccountSession>)>,
    state: RefCell<State>,
    applying: Cell<bool>,
}

/// Slint-thread coordinator for saved/session-only profile operations, Login
/// Flow v2 and local preferences. The host must keep it alive while the UI is
/// running, share its `NativeNotice`, and call [`AccountsCoordinator::finish`]
/// before quitting.
pub struct AccountsCoordinator {
    inner: Rc<Inner>,
}

impl AccountsCoordinator {
    pub fn start(
        ui: &Desktop,
        runtime: tokio::runtime::Handle,
        source: ProfileSource,
        notice: NativeNotice,
        browser: impl Fn(&str) -> bool + 'static,
        publish: impl Fn(DesktopProfile, Option<AccountSession>) + 'static,
    ) -> Self {
        let preferences = ui.global::<Preferences>();
        preferences.set_account_progress("".into());
        preferences.set_login_error("".into());
        let inner = Rc::new(Inner {
            ui: ui.as_weak(),
            runtime,
            owner: Owner::spawn(source),
            notice,
            browser: Box::new(browser),
            publish: Box::new(publish),
            state: RefCell::new(State::default()),
            applying: Cell::new(false),
        });
        install_callbacks(&inner);
        inner.state.borrow_mut().busy = true;
        dispatch_open(&inner);
        Self { inner }
    }

    pub fn busy(&self) -> bool {
        self.inner.state.borrow().busy
    }

    pub fn finish(&self, finished: impl FnOnce(bool) + 'static) {
        {
            let mut state = self.inner.state.borrow_mut();
            if state.closing {
                return;
            }
            state.closing = true;
            state.finished = Some(Box::new(finished));
        }
        if let Some(ui) = self.inner.ui.upgrade() {
            ui.global::<Preferences>().set_account_progress("".into());
        }
        login::cancel(&self.inner);
        drain(&self.inner);
    }

    fn close(&self) -> bool {
        let mut state = self.inner.state.borrow_mut();
        if state.closing {
            return false;
        }
        state.closing = true;
        true
    }
}

impl Drop for AccountsCoordinator {
    fn drop(&mut self) {
        if self.close() {
            login::cancel(&self.inner);
        }
    }
}

fn install_callbacks(inner: &Rc<Inner>) {
    let Some(ui) = inner.ui.upgrade() else {
        return;
    };
    let preferences = ui.global::<Preferences>();
    let weak = Rc::downgrade(inner);

    preferences.on_login({
        let weak = weak.clone();
        move || {
            if let Some(inner) = account_allowed(&weak) {
                login::start_login(&inner, None);
            }
        }
    });
    preferences.on_retry({
        let weak = weak.clone();
        move || {
            let Some(inner) = live(&weak) else {
                return;
            };
            if inner.state.borrow().loaded {
                let Some(inner) = account_allowed(&weak) else {
                    return;
                };
                queue_change(&inner, AccountOp::Refresh);
                return;
            }
            {
                let mut state = inner.state.borrow_mut();
                if state.busy || state.closing {
                    return;
                }
                state.busy = true;
            }
            dispatch_open(&inner);
        }
    });
    preferences.on_switch_account({
        let weak = weak.clone();
        move |key| {
            let Some(inner) = account_allowed(&weak) else {
                return;
            };
            if key != active_id(&inner) {
                queue_change(&inner, AccountOp::Select(key.as_str().to_owned()));
            }
        }
    });
    preferences.on_logout({
        let weak = weak.clone();
        move |key| {
            let Some(inner) = account_allowed(&weak) else {
                return false;
            };
            if key.is_empty() || key != active_id(&inner) {
                return false;
            }
            queue_change(&inner, AccountOp::Remove(key.as_str().to_owned()));
            true
        }
    });

    preferences.on_choose_theme(setting(weak.clone(), |app| &mut app.theme_mode));
    preferences.on_save_zoom(setting(weak.clone(), |app| &mut app.zoom_percent));
    preferences.on_set_large(setting(weak.clone(), |app| &mut app.large_text));
    preferences.on_set_contrast(setting(weak.clone(), |app| &mut app.high_contrast));
    preferences.on_set_enter_sends(setting(weak.clone(), |app| &mut app.send_on_enter));
    preferences.on_set_inline_images(setting(weak.clone(), |app| &mut app.inline_images));
    preferences.on_set_close_to_tray(setting(weak.clone(), |app| &mut app.close_to_tray));
    preferences
        .on_set_background_launch(setting(weak.clone(), |app| &mut app.launch_in_background));
    preferences.on_set_monochrome(setting(weak.clone(), |app| &mut app.monochrome_tray));
    let notifications = setting(weak.clone(), |app| &mut app.show_notifications);
    preferences.on_set_notifications(move |show| {
        #[cfg(target_os = "android")]
        if show {
            crate::android::notification_permission(true);
        }
        notifications(show);
    });
    preferences.on_set_previews(setting(weak.clone(), |app| &mut app.notification_previews));
    preferences.on_set_call_sound(setting(weak.clone(), |app| &mut app.play_call_sound));
    preferences.on_set_message_sound(setting(weak.clone(), |app| &mut app.play_message_sound));
    preferences.on_set_startup(move |enabled| set_startup(&weak, enabled));
}

fn active_id(inner: &Rc<Inner>) -> slint::SharedString {
    inner
        .ui
        .upgrade()
        .map(|ui| ui.global::<Preferences>().get_active_id())
        .unwrap_or_default()
}

fn live(weak: &Weak<Inner>) -> Option<Rc<Inner>> {
    let inner = weak.upgrade()?;
    let closing = inner.state.borrow().closing;
    (!closing).then_some(inner)
}

fn account_allowed(weak: &Weak<Inner>) -> Option<Rc<Inner>> {
    let inner = live(weak)?;
    if !inner.state.borrow().loaded {
        return None;
    }
    let ui = inner.ui.upgrade()?;
    (!ui.global::<Preferences>().get_connecting()).then_some(inner)
}

fn setting<T: Copy + 'static>(
    weak: Weak<Inner>,
    field: fn(&mut AppSettings) -> &mut T,
) -> impl Fn(T) {
    move |value| {
        let Some(inner) = weak.upgrade() else { return };
        if inner.applying.get() {
            return;
        }
        {
            let mut state = inner.state.borrow_mut();
            if state.closing || !state.loaded {
                return;
            }
            *field(&mut state.wanted.app) = value;
            *field(&mut state.fallback.app) = value;
        }
        apply_preferences(&inner);
        drain(&inner);
    }
}

fn set_startup(weak: &Weak<Inner>, enabled: bool) {
    let Some(inner) = weak.upgrade() else {
        return;
    };
    if inner.applying.get() {
        return;
    }
    {
        let mut state = inner.state.borrow_mut();
        if state.closing || !state.loaded {
            return;
        }
        state.wanted.startup = enabled;
        state.wanted.app.run_on_startup = enabled;
        state.fallback.startup = enabled;
        state.fallback.app.run_on_startup = enabled;
        state.startup_pending = true;
    }
    if let Some(ui) = inner.ui.upgrade() {
        ui.global::<Preferences>().set_startup(enabled);
    }
    drain(&inner);
}

fn apply_preferences(inner: &Rc<Inner>) {
    let (app, startup) = {
        let state = inner.state.borrow();
        (state.wanted.app.clone(), state.wanted.startup)
    };
    let Some(ui) = inner.ui.upgrade() else {
        return;
    };
    let preferences = ui.global::<Preferences>();
    inner.applying.set(true);
    preferences.invoke_apply_theme_mode(app.theme_mode);
    let zoom = if (60..=200).contains(&app.zoom_percent) {
        app.zoom_percent
    } else {
        100
    };
    preferences.invoke_set_zoom(zoom);
    preferences.set_large(app.large_text);
    preferences.set_contrast(app.high_contrast);
    preferences.set_enterSends(app.send_on_enter);
    preferences.set_inline_images(app.inline_images);
    preferences.set_close_to_tray(app.close_to_tray);
    preferences.set_startup(startup);
    preferences.set_background_launch(app.launch_in_background);
    preferences.set_monochrome(app.monochrome_tray);
    preferences.set_notifications(app.show_notifications);
    preferences.set_previews(app.notification_previews);
    preferences.set_message_sound(app.play_message_sound);
    preferences.set_call_sound(app.play_call_sound);
    inner.applying.set(false);
}

fn dispatch_open(inner: &Rc<Inner>) {
    if let Some(ui) = inner.ui.upgrade() {
        ui.global::<Preferences>().set_profile_loading(true);
    }
    let (reply, receiver) = tokio::sync::oneshot::channel();
    let weak = Rc::downgrade(inner);
    let scheduled = slint::spawn_local(async move {
        let loaded = receiver.await.ok().flatten();
        let Some(inner) = weak.upgrade() else {
            return;
        };
        handle_loaded(&inner, loaded);
    });
    if scheduled.is_err() {
        handle_loaded(inner, None);
        return;
    }
    if let Some(Command::Open { reply }) = inner.owner.send(Command::Open { reply }) {
        let _ = reply.send(None);
    }
}

fn handle_loaded(inner: &Rc<Inner>, loaded: Option<Loaded>) {
    let closing = {
        let mut state = inner.state.borrow_mut();
        state.busy = false;
        state.closing
    };
    if closing {
        let mut state = inner.state.borrow_mut();
        state.failed = loaded.is_none();
        if loaded
            .as_ref()
            .is_some_and(|loaded| loaded.startup.is_err())
        {
            state.drain_failed = true;
            state.startup_uncertain = true;
        }
        drop(state);
        drain(inner);
        return;
    }
    let Some(loaded) = loaded else {
        inner.state.borrow_mut().failed = true;
        if let Some(ui) = inner.ui.upgrade() {
            let preferences = ui.global::<Preferences>();
            preferences.set_profile_unavailable(true);
            preferences.set_profile_loading(false);
            preferences.set_problem(PROFILE_PROBLEM.into());
            preferences.set_open(true);
        }
        invoke_publish(inner, DesktopProfile::default(), None);
        return;
    };
    let (startup, startup_failed) = match loaded.startup {
        Ok(enabled) => (enabled, false),
        Err(_) => (false, true),
    };
    {
        let mut state = inner.state.borrow_mut();
        state.failed = false;
        state.loaded = true;
        if startup_failed {
            state.drain_failed = true;
        }
        state.startup_uncertain = startup_failed;
        let snapshot = Snapshot {
            app: loaded.profile.app.clone(),
            startup,
        };
        state.committed = snapshot.clone();
        state.wanted = snapshot.clone();
        state.fallback = snapshot;
        state.startup_pending = false;
    }
    if let Some(ui) = inner.ui.upgrade() {
        let preferences = ui.global::<Preferences>();
        preferences.set_profile_unavailable(false);
        preferences.set_profile_loading(false);
        preferences.set_session_only(!loaded.persistent);
    }
    apply_preferences(inner);
    if startup_failed {
        inner.notice.show(STARTUP_INCONSISTENT);
    }
    publish(inner, loaded.profile, loaded.session);
    #[cfg(target_os = "android")]
    if !inner.state.borrow().closing {
        match loaded.pending_login {
            Ok(Some(flow)) => login::start_login(inner, Some(flow)),
            Ok(None) => (),
            Err(()) => login::login_error(
                inner,
                Some("Could not resume sign-in. Please sign in again."),
            ),
        }
    }
}

fn queue_change(inner: &Rc<Inner>, op: AccountOp) {
    {
        let mut state = inner.state.borrow_mut();
        if state.closing {
            return;
        }
        state.change = Some(op);
    }
    if let Some(ui) = inner.ui.upgrade() {
        let preferences = ui.global::<Preferences>();
        let message = if preferences.get_connecting() {
            "Sign-in approved. Updating account…"
        } else {
            "Updating account…"
        };
        preferences.set_account_progress(message.into());
        preferences.set_login_error("".into());
    }
    drain(inner);
}

fn failed_commit(error: RepoError) -> CommitResult {
    CommitResult {
        result: Err(error),
        profile: DesktopProfile::default(),
        session: None,
    }
}

fn commit_change(inner: &Rc<Inner>) {
    let op = {
        let mut state = inner.state.borrow_mut();
        if state.busy {
            return;
        }
        let Some(op) = state.change.take() else {
            return;
        };
        state.busy = true;
        op
    };
    let (reply, receiver) = tokio::sync::oneshot::channel();
    let weak = Rc::downgrade(inner);
    let scheduled = slint::spawn_local(async move {
        let result = receiver
            .await
            .unwrap_or_else(|_| failed_commit(RepoError::Rollback));
        let Some(inner) = weak.upgrade() else {
            return;
        };
        complete_change(&inner, result);
    });
    if scheduled.is_err() {
        complete_change(inner, failed_commit(RepoError::Settings));
        return;
    }
    if let Some(Command::Commit { reply, .. }) = inner.owner.send(Command::Commit { op, reply }) {
        let _ = reply.send(failed_commit(RepoError::Settings));
    }
}

fn complete_change(inner: &Rc<Inner>, result: CommitResult) {
    let CommitResult {
        result,
        profile,
        session,
    } = result;
    let uncertain = matches!(result, Err(RepoError::Rollback));
    let closing = {
        let mut state = inner.state.borrow_mut();
        if result.is_ok() {
            let id = profile.active_account_id(true).to_owned();
            state.wanted.app.last_active_account_id = id.clone();
            state.committed.app.last_active_account_id = id;
        }
        state.drain_failed |= uncertain || (state.closing && result.is_err());
        state.busy = false;
        state.closing
    };
    if closing {
        drain(inner);
        return;
    }
    if result.is_ok()
        && let Some(ui) = inner.ui.upgrade()
    {
        ui.global::<Preferences>().set_server("".into());
    }
    let error = result.as_ref().err().map(account_error_message);
    login::login_error(inner, error);
    drain(inner);
    if result.is_ok() {
        publish(inner, profile, session);
    } else if uncertain {
        let state = inner.state.borrow();
        let previous = DesktopProfile {
            accounts: state.confirmed_accounts.clone(),
            app: state.committed.app.clone(),
            ..Default::default()
        };
        drop(state);
        publish(inner, previous, None);
    }
}

fn dispatch_settings(
    inner: &Rc<Inner>,
    next: Snapshot,
    change_entry: bool,
    previous_startup: bool,
) {
    let fallback = {
        let state = inner.state.borrow();
        state.committed.clone()
    };
    let (reply, receiver) = tokio::sync::oneshot::channel();
    let committed_fallback = fallback.clone();
    let weak = Rc::downgrade(inner);
    let scheduled = slint::spawn_local(async move {
        let result = receiver.await.unwrap_or(SettingsResult {
            committed: committed_fallback,
            outcome: Save::Lost,
        });
        let Some(inner) = weak.upgrade() else {
            return;
        };
        saved(&inner, result.committed, result.outcome);
    });
    if scheduled.is_err() {
        saved(inner, fallback, Save::Rejected);
        return;
    }
    if let Some(Command::Settings { reply, .. }) = inner.owner.send(Command::Settings {
        next,
        change_entry,
        previous_startup,
        reply,
    }) {
        let _ = reply.send(SettingsResult {
            committed: fallback,
            outcome: Save::Rejected,
        });
    }
}

fn saved(inner: &Rc<Inner>, committed: Snapshot, outcome: Save) {
    let failed = outcome != Save::Ok;
    let uncertain = matches!(outcome, Save::Lost | Save::Rollback);
    let mut apply_after = false;
    let mut notice = None;
    {
        let mut state = inner.state.borrow_mut();
        state.busy = false;
        state.committed = committed;
        state.failed = failed;
        if failed {
            if matches!(outcome, Save::Rejected | Save::Lost) {
                let fallback = state.fallback.clone();
                state.wanted = fallback;
            }
            if !state.startup_pending {
                state.wanted.startup = state.committed.startup;
                state.wanted.app.run_on_startup = state.committed.app.run_on_startup;
            }
            state.drain_failed |= uncertain;
            if uncertain {
                state.startup_uncertain = true;
            }
            if !state.closing {
                apply_after = true;
                notice = Some(if outcome == Save::Rollback {
                    STARTUP_INCONSISTENT
                } else {
                    SETTINGS_FAILED
                });
            }
        }
    }
    if apply_after {
        apply_preferences(inner);
    }
    if let Some(text) = notice {
        inner.notice.show(text);
    }
    drain(inner);
}

fn drain(inner: &Rc<Inner>) {
    enum Next {
        None,
        Commit,
        Finish(Box<dyn FnOnce(bool)>),
        Save(Snapshot, bool, bool),
    }
    let next = {
        let mut state = inner.state.borrow_mut();
        if state.busy {
            return;
        }
        if state.change.is_some() {
            Next::Commit
        } else if state.wanted == state.committed {
            match state.finished.take() {
                Some(callback) => Next::Finish(callback),
                None => Next::None,
            }
        } else {
            state.busy = true;
            state.fallback = state.committed.clone();
            let previous_startup = state.committed.startup;
            let change_entry = state.wanted.startup != state.committed.startup
                || (state.wanted.startup
                    && state.wanted.app.launch_in_background
                        != state.committed.app.launch_in_background)
                || (state.startup_pending && state.startup_uncertain);
            state.startup_pending = false;
            Next::Save(state.wanted.clone(), change_entry, previous_startup)
        }
    };
    match next {
        Next::None => {}
        Next::Commit => commit_change(inner),
        Next::Finish(callback) => {
            let ok = {
                let state = inner.state.borrow();
                !state.failed && !state.drain_failed
            };
            callback(ok);
        }
        Next::Save(next, change_entry, previous_startup) => {
            dispatch_settings(inner, next, change_entry, previous_startup)
        }
    }
}

fn account_error_message(error: &RepoError) -> &'static str {
    match error {
        RepoError::Credentials => {
            "Could not update the login in your desktop keyring. Check that it’s running and unlocked."
        }
        RepoError::Conflict => {
            "The profile is busy or has changed. Close other copies of Talk and restart."
        }
        RepoError::Settings => {
            "Could not save your account. Check the profile and its file permissions."
        }
        RepoError::Rollback => {
            "The profile and keyring may be out of sync. Check your saved accounts before retrying."
        }
        RepoError::Invalid => "Invalid account details. Check the server and try again.",
    }
}

fn invoke_publish(inner: &Rc<Inner>, profile: DesktopProfile, session: Option<AccountSession>) {
    (inner.publish)(profile, session);
}

fn publish(inner: &Rc<Inner>, profile: DesktopProfile, session: Option<AccountSession>) {
    let Some(ui) = inner.ui.upgrade() else {
        return;
    };
    let preferences = ui.global::<Preferences>();
    inner
        .state
        .borrow_mut()
        .confirmed_accounts
        .clone_from(&profile.accounts);
    preferences.set_rejected(false);
    let id = if profile.accounts.is_empty() {
        ""
    } else {
        profile.active_account_id(true)
    };
    let mut choices = Vec::with_capacity(profile.accounts.len());
    for account in &profile.accounts {
        let installation = Installation::parse(&account.server_url).ok();
        let server = installation.as_ref().map_or("Invalid server", |server| {
            let base = server.as_str();
            base.strip_prefix("https://").unwrap_or(base)
        });
        let label = format!("{} · {}", account.login_name, server);
        choices.push(AccountChoice {
            key: account.id.clone().into(),
            label: label.into(),
        });
    }
    preferences.set_accounts(ModelRc::new(VecModel::from(choices)));
    preferences.set_active_id(id.into());
    let problem = if !id.is_empty() && session.is_none() {
        MISSING_LOGIN
    } else {
        ""
    };
    preferences.set_problem(problem.into());
    if session.is_none() {
        preferences.set_open(true);
    }
    invoke_publish(inner, profile, session);
}
