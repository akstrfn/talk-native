//! Typed transport and protocol failures.
//!
//! Errors deliberately carry no request URL, response body or server-supplied
//! OCS message: those can contain credentials, tokens or private text. Debug
//! output is therefore safe to include in diagnostics.

use std::fmt;

/// Broad failure classification preserved from the reference client.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ErrorCategory {
    Network,
    Timeout,
    Cancelled,
    AuthenticationFailed,
    AuthorizationFailed,
    ServerError,
    ProtocolError,
    ParseError,
    UnsupportedFeature,
    InvalidRequest,
    TransportUnavailable,
}

impl ErrorCategory {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Network => "network_error",
            Self::Timeout => "timeout",
            Self::Cancelled => "cancelled",
            Self::AuthenticationFailed => "authentication_failed",
            Self::AuthorizationFailed => "authorization_failed",
            Self::ServerError => "server_error",
            Self::ProtocolError => "protocol_error",
            Self::ParseError => "parse_error",
            Self::UnsupportedFeature => "unsupported_feature",
            Self::InvalidRequest => "invalid_request",
            Self::TransportUnavailable => "transport_unavailable",
        }
    }
}

impl fmt::Display for ErrorCategory {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.name())
    }
}

/// A failure from one API operation.
///
/// `message` is a bounded, locally generated description. It never contains a
/// request URL, response body, Basic credential or server-provided OCS message.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ApiError {
    pub category: ErrorCategory,
    /// Stable Rust method name, for example `fetch_message_page`.
    pub operation: &'static str,
    pub message: String,
    /// HTTP status when a response was received.
    pub http_status: Option<u16>,
    /// OCS `meta.statuscode` when a parseable OCS envelope rejected the call.
    pub ocs_status: Option<i32>,
    /// Whether retrying the same logical operation may be useful.
    ///
    /// Mutating operations must still not be replayed automatically: a timeout
    /// or network loss after a write is ambiguous.
    pub retryable: bool,
}

impl ApiError {
    pub(crate) fn new(
        category: ErrorCategory,
        operation: &'static str,
        message: impl Into<String>,
    ) -> Self {
        Self {
            category,
            operation,
            message: message.into(),
            http_status: None,
            ocs_status: None,
            retryable: false,
        }
    }

    pub(crate) fn invalid_request(operation: &'static str, message: impl Into<String>) -> Self {
        Self::new(ErrorCategory::InvalidRequest, operation, message)
    }

    pub(crate) fn unsupported(operation: &'static str, feature: &str) -> Self {
        // The caller passes a static capability name, but keep the message safe
        // even if a future caller supplies a wire-provided value.
        let safe = !feature.is_empty()
            && feature.len() <= 128
            && feature
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'));
        let message = if safe {
            format!("Feature unsupported by server: {feature}")
        } else {
            "Feature unsupported by server".to_owned()
        };
        Self::new(ErrorCategory::UnsupportedFeature, operation, message)
    }

    pub(crate) fn protocol(operation: &'static str, message: impl Into<String>) -> Self {
        Self::new(ErrorCategory::ProtocolError, operation, message)
    }

    pub(crate) fn parse(operation: &'static str, message: impl Into<String>) -> Self {
        Self::new(ErrorCategory::ParseError, operation, message)
    }

    pub(crate) fn cancelled(operation: &'static str, message: impl Into<String>) -> Self {
        Self::new(ErrorCategory::Cancelled, operation, message)
    }

    pub(crate) fn timeout(operation: &'static str) -> Self {
        let mut error = Self::new(ErrorCategory::Timeout, operation, "Request timed out");
        error.retryable = true;
        error
    }

    pub(crate) fn network(operation: &'static str, message: impl Into<String>) -> Self {
        let mut error = Self::new(ErrorCategory::Network, operation, message);
        error.retryable = true;
        error
    }

    pub(crate) fn transport_unavailable(operation: &'static str) -> Self {
        Self::new(
            ErrorCategory::TransportUnavailable,
            operation,
            "HTTP transport unavailable",
        )
    }

    pub(crate) fn http(operation: &'static str, status: u16, replay_safe: bool) -> Self {
        let category = match status {
            401 => ErrorCategory::AuthenticationFailed,
            403 => ErrorCategory::AuthorizationFailed,
            500..=599 => ErrorCategory::ServerError,
            _ => ErrorCategory::InvalidRequest,
        };
        Self {
            category,
            operation,
            message: format!("{operation} failed with HTTP {status}"),
            http_status: Some(status),
            ocs_status: None,
            retryable: replay_safe && status >= 500,
        }
    }

    pub(crate) fn unexpected_status(operation: &'static str, status: u16) -> Self {
        let mut error = Self::protocol(operation, "Unexpected HTTP response status");
        error.http_status = Some(status);
        error
    }

    pub(crate) fn ocs(operation: &'static str, http_status: u16, ocs_status: i32) -> Self {
        Self {
            category: ErrorCategory::ProtocolError,
            operation,
            message: format!("OCS error: status {ocs_status}"),
            http_status: Some(http_status),
            ocs_status: Some(ocs_status),
            retryable: false,
        }
    }
}

impl fmt::Display for ApiError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "{} ({}, operation {})",
            self.message,
            self.category.name(),
            self.operation
        )?;
        if let Some(status) = self.http_status {
            write!(formatter, " [HTTP {status}]")?;
        }
        if let Some(status) = self.ocs_status {
            write!(formatter, " [OCS {status}]")?;
        }
        Ok(())
    }
}

impl std::error::Error for ApiError {}
