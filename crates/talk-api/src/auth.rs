//! Login Flow v2 start state and authenticated account session.

use std::fmt;

use crate::capabilities::Capabilities;
use crate::credentials::Credentials;

/// Result of starting Login Flow v2.
///
/// `Debug` redacts both URLs and the poll token.
#[derive(Clone, PartialEq, Eq)]
pub struct LoginStart {
    /// Canonical installation URL the flow was started against.
    pub server_url: String,
    /// Browser URL the user must open to approve the login.
    pub browser_url: String,
    /// Server-provided polling endpoint.
    pub poll_endpoint: String,
    /// Opaque polling token.
    pub poll_token: String,
}

impl LoginStart {
    pub fn new(
        server_url: impl Into<String>,
        browser_url: impl Into<String>,
        poll_endpoint: impl Into<String>,
        poll_token: impl Into<String>,
    ) -> Self {
        Self {
            server_url: server_url.into(),
            browser_url: browser_url.into(),
            poll_endpoint: poll_endpoint.into(),
            poll_token: poll_token.into(),
        }
    }
}

impl fmt::Debug for LoginStart {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("LoginStart")
            .field("server_url", &"<redacted>")
            .field("browser_url", &"<redacted>")
            .field("poll_endpoint", &"<redacted>")
            .field("poll_token", &"<redacted>")
            .finish()
    }
}

/// Outcome of one Login Flow v2 poll.
///
/// A 404 or incomplete credential payload is a normal pending poll. Only a
/// complete, installation-bound credential payload yields `Complete`.
#[derive(Clone, PartialEq, Eq)]
pub enum LoginPollResult {
    Pending,
    Complete(Box<AccountSession>),
}

impl fmt::Debug for LoginPollResult {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Pending => formatter.write_str("LoginPollResult::Pending"),
            Self::Complete(_) => formatter.write_str("LoginPollResult::Complete(<redacted>)"),
        }
    }
}

/// An authenticated Nextcloud Talk session.
///
/// `Debug` redacts the server URL, credentials, display name, user id and
/// capabilities. The explicit accessors exist for profile persistence and
/// request binding.
#[derive(Clone, PartialEq, Eq)]
pub struct AccountSession {
    server_url: String,
    credentials: Credentials,
    display_name: String,
    user_id: String,
    capabilities: Capabilities,
}

impl AccountSession {
    pub fn new(
        server_url: impl Into<String>,
        credentials: Credentials,
        display_name: impl Into<String>,
        user_id: impl Into<String>,
    ) -> Self {
        Self {
            server_url: server_url.into(),
            credentials,
            display_name: display_name.into(),
            user_id: user_id.into(),
            capabilities: Capabilities::default(),
        }
    }

    pub fn with_capabilities(mut self, capabilities: Capabilities) -> Self {
        self.capabilities = capabilities;
        self
    }

    pub fn server_url(&self) -> &str {
        &self.server_url
    }

    pub fn credentials(&self) -> &Credentials {
        &self.credentials
    }

    pub fn login_name(&self) -> &str {
        self.credentials.login_name()
    }

    /// Explicit secret accessor. Never format or log the returned value.
    pub fn app_password(&self) -> &str {
        self.credentials.app_password()
    }

    pub fn display_name(&self) -> &str {
        &self.display_name
    }

    pub fn user_id(&self) -> &str {
        &self.user_id
    }

    pub fn capabilities(&self) -> &Capabilities {
        &self.capabilities
    }

    pub(crate) fn take_capabilities(&mut self) -> Capabilities {
        std::mem::take(&mut self.capabilities)
    }
}

impl fmt::Debug for AccountSession {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AccountSession")
            .field("server_url", &"<redacted>")
            .field("credentials", &self.credentials)
            .field("display_name", &"<redacted>")
            .field("user_id", &"<redacted>")
            .field("capabilities", &"<redacted>")
            .finish()
    }
}
