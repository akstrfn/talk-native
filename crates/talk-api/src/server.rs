//! Raw URL safety gate and installation-bound URL construction.
//!
//! Validation happens on the encoded bytes before WHATWG normalisation so
//! legacy numeric IPv4 forms, encoded hosts, userinfo, ambiguous slashes,
//! percent-encoded traversal and controls cannot be erased by the URL parser.

use std::collections::BTreeMap;
use std::fmt;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::str::FromStr;

use url::{Host, Url};

use crate::error::ApiError;

const MAX_INSTALLATION_URL_LEN: usize = 2048;

#[derive(Clone, Copy)]
enum RawHost<'a> {
    Ipv4(Ipv4Addr),
    Ipv6(Ipv6Addr),
    Name(&'a str),
}

struct RawParts<'a> {
    https: bool,
    host: RawHost<'a>,
    tail: &'a str,
    parsed: Url,
}

/// Validates the encoded bytes of an absolute HTTP(S) URL per the legacy
/// `UrlOpener`/`UrlSafetyTest` gate. Tail `[`/`]` bytes are kept in the input
/// and only encoded in a temporary copy for structural URL parsing.
pub fn is_safe_external_http_url(encoded: &str) -> bool {
    parse_raw_http_url(encoded).is_some()
}

fn parse_raw_http_url(encoded: &str) -> Option<RawParts<'_>> {
    if !has_safe_bytes(encoded) {
        return None;
    }
    let scheme_end = encoded.find("://")?;
    let scheme = &encoded[..scheme_end];
    let https = scheme.eq_ignore_ascii_case("https");
    let http = scheme.eq_ignore_ascii_case("http");
    if !https && !http {
        return None;
    }
    let rest = &encoded[scheme_end + 3..];
    let tail_start = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..tail_start];
    let tail = &rest[tail_start..];
    if !tail_bytes_allowed(tail) {
        return None;
    }
    let host = parse_raw_authority(authority)?;
    let sanitized = encode_tail_brackets(encoded, scheme_end, tail_start);
    let parsed = Url::parse(&sanitized).ok()?;
    if parsed.scheme() != if https { "https" } else { "http" }
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.host().is_none()
    {
        return None;
    }
    Some(RawParts {
        https,
        host,
        tail,
        parsed,
    })
}

fn has_safe_bytes(encoded: &str) -> bool {
    let bytes = encoded.as_bytes();
    let mut hash_seen = false;
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        if !(0x21..=0x7e).contains(&byte) || byte == b'\\' {
            return false;
        }
        if byte == b'#' {
            if hash_seen {
                return false;
            }
            hash_seen = true;
        }
        if byte == b'%' {
            let Some(high) = bytes.get(index + 1).and_then(|byte| hex_value(*byte)) else {
                return false;
            };
            let Some(low) = bytes.get(index + 2).and_then(|byte| hex_value(*byte)) else {
                return false;
            };
            let decoded = (high << 4) | low;
            if decoded < 0x20 || decoded == 0x7f || decoded == b'\\' {
                return false;
            }
            index += 2;
        }
        index += 1;
    }
    true
}

fn tail_bytes_allowed(tail: &str) -> bool {
    tail.bytes().all(|byte| {
        byte.is_ascii_alphanumeric()
            || matches!(
                byte,
                b'-' | b'.'
                    | b'_'
                    | b'~'
                    | b'%'
                    | b'!'
                    | b'$'
                    | b'&'
                    | b'\''
                    | b'('
                    | b')'
                    | b'*'
                    | b'+'
                    | b','
                    | b';'
                    | b'='
                    | b':'
                    | b'@'
                    | b'/'
                    | b'?'
                    | b'#'
                    | b'['
                    | b']'
            )
    })
}

fn encode_tail_brackets(encoded: &str, scheme_end: usize, tail_start: usize) -> String {
    let tail_offset = scheme_end + 3 + tail_start;
    let mut sanitized = String::with_capacity(encoded.len() + 8);
    sanitized.push_str(&encoded[..tail_offset]);
    for ch in encoded[tail_offset..].chars() {
        match ch {
            '[' => sanitized.push_str("%5B"),
            ']' => sanitized.push_str("%5D"),
            _ => sanitized.push(ch),
        }
    }
    sanitized
}

fn parse_raw_authority(authority: &str) -> Option<RawHost<'_>> {
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    if let Some(rest) = authority.strip_prefix('[') {
        let close = rest.find(']')?;
        let host = &rest[..close];
        if host.contains('%') {
            return None;
        }
        let parsed = Ipv6Addr::from_str(host).ok()?;
        let remainder = &rest[close + 1..];
        if !remainder.is_empty() {
            let port = remainder.strip_prefix(':')?;
            parse_port(port)?;
        }
        return Some(RawHost::Ipv6(parsed));
    }
    if authority.contains('[') || authority.contains(']') {
        return None;
    }
    let (host, port) = match authority.split_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (authority, None),
    };
    if host.is_empty() || host.contains('%') || host.contains(':') {
        return None;
    }
    if let Some(port) = port {
        parse_port(port)?;
    }
    if let Some(address) = parse_strict_ipv4(host) {
        return Some(RawHost::Ipv4(address));
    }
    is_name(host).then_some(RawHost::Name(host))
}

fn parse_port(port: &str) -> Option<u16> {
    if port.is_empty() || !port.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let port: u32 = port.parse().ok()?;
    (1..=65535).contains(&port).then_some(port as u16)
}

fn parse_strict_ipv4(host: &str) -> Option<Ipv4Addr> {
    let mut octets = [0u8; 4];
    let mut count = 0usize;
    for label in host.split('.') {
        if count >= 4
            || label.is_empty()
            || !label.bytes().all(|byte| byte.is_ascii_digit())
            || (label.len() > 1 && label.starts_with('0'))
        {
            return None;
        }
        let value: u16 = label.parse().ok()?;
        if value > 255 {
            return None;
        }
        octets[count] = value as u8;
        count += 1;
    }
    (count == 4).then_some(Ipv4Addr::from(octets))
}

fn is_name(mut host: &str) -> bool {
    if let Some(stripped) = host.strip_suffix('.') {
        host = stripped;
    }
    if host.is_empty() {
        return false;
    }
    let mut numeric = true;
    for label in host.split('.') {
        if label.is_empty() || label.starts_with('-') || label.ends_with('-') {
            return false;
        }
        if !label
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
        {
            return false;
        }
        let bytes = label.as_bytes();
        let decimal = bytes.iter().all(|byte| byte.is_ascii_digit());
        let hex = bytes.len() >= 2
            && bytes[0] == b'0'
            && matches!(bytes[1], b'x' | b'X')
            && bytes[2..].iter().all(|byte| byte.is_ascii_hexdigit());
        numeric = numeric && (decimal || hex);
    }
    !numeric
}

fn is_raw_loopback(host: RawHost<'_>) -> bool {
    match host {
        RawHost::Ipv4(address) => address.is_loopback(),
        RawHost::Ipv6(address) => address.is_loopback(),
        RawHost::Name(name) => name.eq_ignore_ascii_case("localhost"),
    }
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn percent_decode(value: &str) -> Option<Vec<u8>> {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let high = hex_value(*bytes.get(index + 1)?)?;
            let low = hex_value(*bytes.get(index + 2)?)?;
            decoded.push((high << 4) | low);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    Some(decoded)
}

fn validate_installation_path(raw_path: &str) -> Option<String> {
    if raw_path.is_empty() {
        return Some(String::new());
    }
    if !raw_path.starts_with('/')
        || raw_path.contains(['?', '#', '[', ']'])
        || raw_path.bytes().any(|byte| {
            !(byte.is_ascii_alphanumeric()
                || matches!(
                    byte,
                    b'-' | b'.'
                        | b'_'
                        | b'~'
                        | b'%'
                        | b'!'
                        | b'$'
                        | b'&'
                        | b'\''
                        | b'('
                        | b')'
                        | b'*'
                        | b'+'
                        | b','
                        | b';'
                        | b'='
                        | b':'
                        | b'@'
                        | b'/'
                ))
        })
    {
        return None;
    }
    if raw_path == "/" {
        return Some(String::new());
    }
    let stripped = raw_path.strip_suffix('/').unwrap_or(raw_path);
    for segment in stripped.split('/').skip(1) {
        if segment.is_empty() || segment == "." || segment == ".." {
            return None;
        }
        let decoded = percent_decode(segment)?;
        if decoded.is_empty() || decoded == b"." || decoded == b".." {
            return None;
        }
        if decoded.iter().any(|byte| {
            *byte <= 0x20 || *byte == 0x7f || matches!(*byte, b'/' | b'\\' | b'?' | b'#')
        }) {
            return None;
        }
    }
    Some(stripped.to_owned())
}

/// A validated Nextcloud installation, including its optional base path.
///
/// `Debug` intentionally omits the URL.
#[derive(Clone, PartialEq, Eq)]
pub struct Installation {
    base: String,
    origin: String,
    scheme: String,
    base_path: String,
    host: Host,
    effective_port: u16,
}

impl Installation {
    /// Validates an account server base URL without trimming or normalising
    /// ambiguous raw input. No query, fragment or userinfo is allowed.
    pub fn parse(input: &str) -> Result<Self, ApiError> {
        Self::parse_for("validate_server", input)
    }

    pub(crate) fn parse_for(operation: &'static str, input: &str) -> Result<Self, ApiError> {
        if input.is_empty() || input.len() > MAX_INSTALLATION_URL_LEN {
            return Err(ApiError::invalid_request(
                operation,
                "Server URL is required and must be bounded",
            ));
        }
        let parts = parse_raw_http_url(input).ok_or_else(|| {
            ApiError::invalid_request(operation, "Server URL is not a safe absolute http(s) URL")
        })?;
        if parts.tail.contains('?') || parts.tail.contains('#') {
            return Err(ApiError::invalid_request(
                operation,
                "Server URL must not contain a query or fragment",
            ));
        }
        if !parts.https && !is_raw_loopback(parts.host) {
            return Err(ApiError::invalid_request(
                operation,
                "Server URL must use https:// (http:// is only allowed for loopback)",
            ));
        }
        let base_path = validate_installation_path(parts.tail).ok_or_else(|| {
            ApiError::invalid_request(
                operation,
                "Server URL base path contains an invalid or ambiguous segment",
            )
        })?;
        let parsed = parts.parsed;
        if parsed.query().is_some() || parsed.fragment().is_some() {
            return Err(ApiError::invalid_request(
                operation,
                "Server URL must not contain a query or fragment",
            ));
        }
        let origin = parsed.origin().ascii_serialization();
        if origin == "null" || origin.is_empty() {
            return Err(ApiError::invalid_request(
                operation,
                "Server URL must have an http/https origin",
            ));
        }
        let effective_port = parsed.port_or_known_default().ok_or_else(|| {
            ApiError::invalid_request(operation, "Server URL must have a known port")
        })?;
        let host = parsed.host().map(owned_host).ok_or_else(|| {
            ApiError::invalid_request(operation, "Server URL must include a host")
        })?;
        let scheme = parsed.scheme().to_ascii_lowercase();
        let base = if base_path.is_empty() {
            origin.clone()
        } else {
            format!("{origin}{base_path}")
        };
        Ok(Self {
            base,
            origin,
            scheme,
            base_path,
            host,
            effective_port,
        })
    }

    /// Canonical installation URL without a trailing slash.
    ///
    /// Explicitly exposes the server address for configuration/profile code;
    /// do not log it together with credentials.
    pub fn as_str(&self) -> &str {
        &self.base
    }

    /// Map WS schemes to their HTTP equivalents for the existing raw URL
    /// checks. Never pass an unvalidated server string to URL resolution.
    pub(crate) fn push_url(&self, raw: &str, approved: Option<&str>) -> Option<Url> {
        if raw.is_empty()
            || raw.len() > 4096
            || raw.starts_with("//")
            || raw.contains('#')
            || !has_safe_bytes(raw)
        {
            return None;
        }
        let absolute = if let Some(tail) = raw.strip_prefix("wss://") {
            format!("https://{tail}")
        } else if let Some(tail) = raw.strip_prefix("ws://") {
            format!("http://{tail}")
        } else {
            let part = raw.split('?').next()?;
            if part.trim_start_matches('/').is_empty() || part.split('/').next()?.contains(':') {
                return None;
            }
            format!("{}/{}", self.base, raw.trim_start_matches('/'))
        };
        let parts = parse_raw_http_url(&absolute)?;
        let path = parts.tail.split('?').next()?;
        validate_installation_path(path)?;
        if !self.contains_url(&parts.parsed)
            && !(self.scheme == "https"
                && parts.https
                && approved == Some(raw)
                && raw.starts_with("wss://"))
        {
            return None;
        }
        let mut url = parts.parsed;
        url.set_scheme(if parts.https { "wss" } else { "ws" })
            .ok()?;
        Some(url)
    }

    pub(crate) fn endpoint(&self, path: &str, query: &BTreeMap<String, String>) -> Url {
        let path = path.trim_start_matches('/');
        let mut target = format!("{}/{}", self.base, path);
        if !query.is_empty() {
            target.push('?');
            for (index, (key, value)) in query.iter().enumerate() {
                if index != 0 {
                    target.push('&');
                }
                target.push_str(&percent_encode(key));
                target.push('=');
                target.push_str(&percent_encode(value));
            }
        }
        // The path suffix is supplied only by this crate and already contains
        // percent-encoded identifiers. Parsing gives reqwest a normalised URL.
        Url::parse(&target).expect("installation-bound endpoint is a valid absolute URL")
    }

    pub(crate) fn yields_equivalent_origin(&self, url: &Url) -> bool {
        let scheme = url.scheme();
        if scheme != "http" && scheme != "https" {
            return false;
        }
        if url.scheme() != self.scheme {
            return false;
        }
        if url.origin().ascii_serialization() != self.origin {
            return false;
        }
        if !url.username().is_empty() || url.password().is_some() {
            return false;
        }
        url.port_or_known_default() == Some(self.effective_port)
            && url.host().is_some_and(|host| owned_host(host) == self.host)
    }

    /// Whether `url` stays inside this installation's origin and base path.
    pub(crate) fn contains_url(&self, url: &Url) -> bool {
        if !self.yields_equivalent_origin(url) {
            return false;
        }
        if self.base_path.is_empty() {
            return true;
        }
        let path = url.path();
        path == self.base_path
            || path
                .strip_prefix(&self.base_path)
                .is_some_and(|rest| rest.starts_with('/'))
    }

    pub(crate) fn validate_login_url(
        &self,
        operation: &'static str,
        label: &str,
        candidate: &str,
        allow_fragment: bool,
    ) -> Result<Url, ApiError> {
        let parts = parse_raw_http_url(candidate).ok_or_else(|| {
            ApiError::protocol(
                operation,
                format!("{label} must be a safe absolute http(s) URL"),
            )
        })?;
        if !allow_fragment && parts.tail.contains('#') {
            return Err(ApiError::protocol(
                operation,
                format!("{label} must not contain a fragment"),
            ));
        }
        if !self.yields_equivalent_origin(&parts.parsed) {
            return Err(ApiError::protocol(
                operation,
                format!("{label} origin must match the configured server"),
            ));
        }
        // Check the original path before URL normalization can hide dot
        // segments. Escaped separators in a query or fragment are data.
        let path = parts.tail.split(['?', '#']).next().unwrap_or_default();
        if validate_installation_path(path).is_none() || !self.contains_url(&parts.parsed) {
            return Err(ApiError::protocol(
                operation,
                format!("{label} must stay within the configured installation path"),
            ));
        }
        Ok(parts.parsed)
    }

    /// Validates the `server` value returned by Login Flow v2 credentials.
    pub(crate) fn validate_session_server(
        &self,
        operation: &'static str,
        candidate: &str,
    ) -> Result<(), ApiError> {
        let other = Self::parse_for(operation, candidate).map_err(|_| {
            ApiError::protocol(
                operation,
                "Login server URL does not match the configured installation",
            )
        })?;
        if other.origin != self.origin || other.base_path != self.base_path {
            return Err(ApiError::protocol(
                operation,
                "Login server origin or base path does not match the installation",
            ));
        }
        Ok(())
    }

    /// Ensures a URL is safe to send an authenticated request to.
    pub(crate) fn ensure_bound(&self, operation: &'static str, url: &Url) -> Result<(), ApiError> {
        if !self.contains_url(url) {
            return Err(ApiError::protocol(
                operation,
                "Refusing to send request outside the configured installation",
            ));
        }
        Ok(())
    }
}

impl fmt::Debug for Installation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Installation(<redacted>)")
    }
}

fn owned_host(host: Host<&str>) -> Host<String> {
    match host {
        Host::Domain(name) => Host::Domain(name.to_owned()),
        Host::Ipv4(ip) => Host::Ipv4(ip),
        Host::Ipv6(ip) => Host::Ipv6(ip),
    }
}

/// Percent-encodes one path segment or query component using the reference
/// client's unreserved set.
pub(crate) fn percent_encode(value: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            encoded.push(byte as char);
        } else {
            encoded.push('%');
            encoded.push(HEX[(byte >> 4) as usize] as char);
            encoded.push(HEX[(byte & 0x0f) as usize] as char);
        }
    }
    encoded
}
