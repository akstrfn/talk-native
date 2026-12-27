//! Credential types with redacted diagnostics.
//!
//! The app password is only exposed through an explicit accessor for profile
//! persistence or request construction inside this crate. `Debug` never prints
//! either credential component. This type does not promise memory zeroization.

use std::fmt;

/// Nextcloud login name and app password.
#[derive(Clone, PartialEq, Eq)]
pub struct Credentials {
    login_name: String,
    app_password: String,
}

impl Credentials {
    /// Creates credentials from a login name and app password.
    ///
    /// Empty values are rejected by [`Credentials::validate`] when installed
    /// into a client, so callers can surface a typed request error rather than
    /// constructing partially valid requests.
    pub fn new(login_name: impl Into<String>, app_password: impl Into<String>) -> Self {
        Self {
            login_name: login_name.into(),
            app_password: app_password.into(),
        }
    }

    pub fn login_name(&self) -> &str {
        &self.login_name
    }

    /// Explicit secret accessor, intended for credential persistence or tests.
    ///
    /// Do not format or log the returned value.
    pub fn app_password(&self) -> &str {
        &self.app_password
    }

    pub(crate) fn validate(&self) -> bool {
        !self.login_name.is_empty()
            && !self.app_password.is_empty()
            && self.login_name.len() <= 1024
            && self.app_password.len() <= 4096
            && !self.login_name.contains(':')
            && !self
                .login_name
                .bytes()
                .chain(self.app_password.bytes())
                .any(|byte| byte == 0 || byte == b'\r' || byte == b'\n')
    }
}

impl fmt::Debug for Credentials {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Credentials")
            .field("login_name", &"<redacted>")
            .field("app_password", &"<redacted>")
            .finish()
    }
}
