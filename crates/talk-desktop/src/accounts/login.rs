//! Present browser sign-in and commit the approved credentials on the profile owner.
use super::{AccountOp, Inner, live, queue_change};
use crate::{Preferences, profile::SavedAccount as ProfileAccount};
use slint::ComponentHandle;
use std::rc::Rc;
use talk_core::application::{SignIn, SignInError};

const START_FAILED: &str = "Could not start sign-in. Check the server address.";
const INVALID_SERVER: &str = "Enter a valid HTTPS server address.";
const POLL_FAILED: &str = "Could not confirm sign-in. Please try again.";
const POLL_TIMEOUT: &str = "Sign-in timed out. Please try again.";
const BROWSER_FAILED: &str = "Could not open the browser for sign-in.";
const SERVER_MISMATCH: &str = "The sign-in response did not match this server.";

pub(super) fn cancel(inner: &Rc<Inner>) {
    inner.state.borrow_mut().auth = None;
}

fn problem(error: SignInError) -> &'static str {
    match error {
        SignInError::InvalidServer => INVALID_SERVER,
        SignInError::Start => START_FAILED,
        SignInError::Browser => BROWSER_FAILED,
        SignInError::Checkpoint => "Could not securely save the sign-in request. Please try again.",
        SignInError::Poll => POLL_FAILED,
        SignInError::Timeout => POLL_TIMEOUT,
        SignInError::ServerMismatch => SERVER_MISMATCH,
    }
}

pub(super) fn login_error(inner: &Rc<Inner>, error: Option<&str>) {
    cancel(inner);
    #[cfg(target_os = "android")]
    crate::android::login::clear();
    let Some(ui) = inner.ui.upgrade() else {
        return;
    };
    let preferences = ui.global::<Preferences>();
    preferences.set_account_progress("".into());
    let text = error.unwrap_or("");
    preferences.set_login_error(text.into());
    if !text.is_empty() && !preferences.get_open() {
        inner.notice.show(text);
    }
}

pub(super) fn start_login(inner: &Rc<Inner>, resume: Option<talk_api::LoginStart>) {
    let Some(ui) = inner.ui.upgrade() else {
        return;
    };
    let preferences = ui.global::<Preferences>();
    let browser = Rc::downgrade(inner);
    let weak = browser.clone();
    let resuming = resume.is_some();
    if let Some(flow) = &resume {
        preferences.set_server(flow.server_url.clone().into());
        preferences.set_open(true);
    }
    #[cfg(target_os = "android")]
    let options = crate::android::login::options(preferences.get_active_id().to_string(), resume);
    #[cfg(not(target_os = "android"))]
    let options = talk_core::application::SignInOptions::default();
    let attempt = SignIn::start_with(
        &preferences.get_server(),
        &inner.runtime,
        |job| slint::spawn_local(job).is_ok(),
        options,
        move |url| {
            let Some(inner) = live(&browser) else {
                return false;
            };
            // Dispatch can return before Android sends Pause. Only a new
            // Resume may release the first poll after browser handoff.
            #[cfg(target_os = "android")]
            crate::android::login::foreground(false);
            if !(inner.browser)(url) || inner.state.borrow().closing {
                return false;
            }
            if let Some(ui) = inner.ui.upgrade() {
                ui.global::<Preferences>()
                    .set_account_progress("Waiting for browser confirmation…".into());
            }
            true
        },
        move |result| {
            let Some(inner) = live(&weak) else {
                return;
            };
            match result {
                Ok(session) => approve_login(&inner, session),
                Err(error) => login_error(&inner, Some(problem(error))),
            }
        },
    );
    match attempt {
        Ok(attempt) => {
            inner.state.borrow_mut().auth = Some(attempt);
            let progress = if resuming {
                "Resuming browser sign-in…"
            } else {
                "Starting browser sign-in…"
            };
            preferences.set_account_progress(progress.into());
            preferences.set_login_error("".into());
        }
        Err(error) => login_error(inner, Some(problem(error))),
    }
}

fn approve_login(inner: &Rc<Inner>, session: talk_api::AccountSession) {
    let account = ProfileAccount {
        id: String::new(),
        server_url: session.server_url().to_owned(),
        login_name: session.login_name().to_owned(),
        display_name: session.display_name().to_owned(),
        user_id: session.user_id().to_owned(),
        talk_capabilities: Default::default(),
    };
    let password = session.app_password().to_owned();
    cancel(inner);
    #[cfg(target_os = "android")]
    crate::android::login::clear();
    queue_change(inner, AccountOp::Login { account, password });
}
