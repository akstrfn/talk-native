//! Inert signaling settings retrieval for the typed Talk client.

use std::collections::BTreeMap;
use std::fmt;
use std::net::Ipv6Addr;

use reqwest::Method;
use serde_json::{Map, Value};
use url::Url;

use super::ocs::format_query;
use super::{ApiRequest, Client};
use crate::error::ApiError;
use crate::parse;

/// Upper bound on signaling settings responses (1 MiB).
pub const MAX_SIGNALING_RESPONSE_BYTES: usize = 1024 * 1024;

const MAX_SIGNALING_SERVERS: usize = 64;
const MAX_SIGNALING_URLS: usize = 128;
const MAX_SIGNALING_HELLO_AUTH: usize = 32;
const MAX_SIGNALING_PARAMETERS: usize = 128;
const MAX_SIGNALING_URL_BYTES: usize = 2048;
const MAX_SIGNALING_OPAQUE_BYTES: usize = 4096;
const MAX_SIGNALING_TEXT_BYTES: usize = 4096;
const MAX_SIGNALING_ID_BYTES: usize = 1024;
const MAX_SIGNALING_MODE_BYTES: usize = 256;
const MAX_SIGNALING_PARAM_NAME_BYTES: usize = 256;

/// One TURN server entry from signaling settings.
///
/// `Debug` redacts endpoints, username and credential.
#[derive(Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct SignalingTurnServer {
    pub urls: Vec<String>,
    pub username: String,
    pub credential: String,
}

impl fmt::Debug for SignalingTurnServer {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SignalingTurnServer")
            .field("urls_count", &self.urls.len())
            .field("username", &"<redacted>")
            .field("credential", &"<redacted>")
            .finish()
    }
}

/// One hello authentication parameter set from signaling settings.
///
/// `Debug` redacts the version and every authentication parameter.
#[derive(Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct SignalingHelloAuthParameter {
    pub version: String,
    pub parameters: BTreeMap<String, String>,
}

impl fmt::Debug for SignalingHelloAuthParameter {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SignalingHelloAuthParameter")
            .field("version", &"<redacted>")
            .field("parameters", &"<redacted>")
            .field("parameters_count", &self.parameters.len())
            .finish()
    }
}

/// Parsed signaling settings. Endpoints are inert data and are never contacted.
///
/// `Debug` redacts the token, mode, identities, endpoints, ticket, credentials,
/// hello-auth parameters and SIP details.
#[derive(Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct SignalingSettings {
    pub conversation_token: String,
    pub signaling_mode: String,
    pub federated: bool,
    pub user_id: String,
    pub hide_warning: bool,
    pub server: String,
    pub ticket: String,
    pub stun_servers: Vec<String>,
    pub turn_servers: Vec<SignalingTurnServer>,
    pub sip_dialin_info: String,
    pub hello_auth_params: Vec<SignalingHelloAuthParameter>,
}

impl fmt::Debug for SignalingSettings {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SignalingSettings")
            .field("conversation_token", &"<redacted>")
            .field("signaling_mode", &"<redacted>")
            .field("user_id", &"<redacted>")
            .field("hide_warning", &self.hide_warning)
            .field("server", &"<redacted>")
            .field("ticket", &"<redacted>")
            .field("stun_servers_count", &self.stun_servers.len())
            .field("turn_servers_count", &self.turn_servers.len())
            .field("sip_dialin_info", &"<redacted>")
            .field("hello_auth_params_count", &self.hello_auth_params.len())
            .finish()
    }
}

impl SignalingSettings {
    fn empty(token: &str) -> Self {
        Self {
            conversation_token: token.to_owned(),
            ..Self::default()
        }
    }
}

fn safe_url_bytes(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_SIGNALING_URL_BYTES
        && value
            .bytes()
            .all(|byte| (0x21..=0x7e).contains(&byte) && !matches!(byte, b'\\' | b'"' | b'\''))
}

fn valid_host(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= 253
        && host.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        })
}

fn valid_port(port: &str) -> bool {
    !port.is_empty()
        && port.bytes().all(|byte| byte.is_ascii_digit())
        && port.parse::<u16>().is_ok_and(|value| value != 0)
}

fn valid_port_suffix(remainder: &str) -> bool {
    remainder.strip_prefix(':').is_some_and(valid_port)
}

fn valid_signal_server(value: &str) -> bool {
    if !safe_url_bytes(value) {
        return false;
    }
    let Ok(url) = Url::parse(value) else {
        return false;
    };
    matches!(url.scheme(), "ws" | "wss" | "http" | "https")
        && url.username().is_empty()
        && url.password().is_none()
        && url.host().is_some()
        && url.fragment().is_none()
}

fn valid_media_uri(value: &str) -> bool {
    if !safe_url_bytes(value) {
        return false;
    }
    let Some((scheme, rest)) = value.split_once(':') else {
        return false;
    };
    if !matches!(
        scheme.to_ascii_lowercase().as_str(),
        "stun" | "stuns" | "turn" | "turns"
    ) {
        return false;
    }
    let rest = rest.strip_prefix("//").unwrap_or(rest);
    if rest.is_empty() || rest.starts_with('/') || rest.contains('#') {
        return false;
    }
    let (authority, query) = match rest.split_once('?') {
        Some((authority, query)) => (authority, Some(query)),
        None => (rest, None),
    };
    if authority.is_empty() || authority.contains('@') || authority.contains('/') {
        return false;
    }
    let authority_valid = if let Some(bracketed) = authority.strip_prefix('[') {
        let Some(close) = bracketed.find(']') else {
            return false;
        };
        let host = &bracketed[..close];
        let remainder = &bracketed[close + 1..];
        host.parse::<Ipv6Addr>().is_ok() && (remainder.is_empty() || valid_port_suffix(remainder))
    } else {
        let (host, port) = match authority.rsplit_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (authority, None),
        };
        valid_host(host) && port.is_none_or(valid_port)
    };
    if !authority_valid {
        return false;
    }
    if let Some(query) = query {
        if query.is_empty() {
            return false;
        }
        for segment in query.split('&') {
            let Some((key, value)) = segment.split_once('=') else {
                return false;
            };
            if key.is_empty()
                || value.is_empty()
                || !key
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
                || !value
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
            {
                return false;
            }
        }
    }
    true
}

fn string_alias(
    operation: &'static str,
    object: &Map<String, Value>,
    keys: &[&str],
    max_bytes: usize,
    skip_empty: bool,
) -> Result<String, ApiError> {
    for key in keys {
        match object.get(*key) {
            None | Some(Value::Null) => continue,
            Some(Value::String(text)) => {
                if text.len() > max_bytes {
                    return Err(ApiError::parse(
                        operation,
                        "Signaling string exceeds size limit",
                    ));
                }
                if skip_empty && text.is_empty() {
                    continue;
                }
                return Ok(text.clone());
            }
            Some(_) => {
                return Err(ApiError::parse(operation, "Invalid signaling string field"));
            }
        }
    }
    Ok(String::new())
}

fn opaque_field(
    operation: &'static str,
    object: &Map<String, Value>,
    key: &str,
    max_bytes: usize,
) -> Result<String, ApiError> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(String::new()),
        Some(Value::String(text)) => {
            if text.len() > max_bytes {
                return Err(ApiError::parse(
                    operation,
                    "Signaling string exceeds size limit",
                ));
            }
            Ok(text.clone())
        }
        Some(_) => Err(ApiError::parse(operation, "Invalid signaling string field")),
    }
}

fn bool_field(
    operation: &'static str,
    object: &Map<String, Value>,
    key: &str,
) -> Result<bool, ApiError> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(value)) => Ok(*value),
        Some(Value::Number(number)) => number
            .as_i64()
            .map(|value| value != 0)
            .ok_or_else(|| ApiError::parse(operation, "Invalid signaling boolean")),
        Some(Value::String(text)) => match text.as_str() {
            "true" | "1" => Ok(true),
            "false" | "0" => Ok(false),
            _ => Err(ApiError::parse(operation, "Invalid signaling boolean")),
        },
        Some(_) => Err(ApiError::parse(operation, "Invalid signaling boolean")),
    }
}

fn parse_url_array(
    operation: &'static str,
    value: &Value,
    remaining: &mut usize,
) -> Result<Vec<String>, ApiError> {
    let Some(array) = value.as_array() else {
        return Err(ApiError::parse(operation, "Expected signaling URL array"));
    };
    if array.len() > MAX_SIGNALING_URLS || array.len() > *remaining {
        return Err(ApiError::parse(operation, "Too many signaling server URLs"));
    }
    *remaining -= array.len();
    let mut urls = Vec::new();
    for entry in array {
        let Some(text) = entry.as_str() else {
            return Err(ApiError::parse(operation, "Invalid signaling server URL"));
        };
        if !valid_media_uri(text) {
            return Err(ApiError::parse(operation, "Invalid signaling server URL"));
        }
        urls.push(text.to_owned());
    }
    Ok(urls)
}

fn parse_stun_servers(operation: &'static str, value: &Value) -> Result<Vec<String>, ApiError> {
    let Some(array) = value.as_array() else {
        return Err(ApiError::parse(operation, "Expected stunservers array"));
    };
    if array.len() > MAX_SIGNALING_SERVERS {
        return Err(ApiError::parse(operation, "Too many STUN servers"));
    }
    let mut remaining = MAX_SIGNALING_URLS;
    let mut servers = Vec::new();
    for entry in array {
        match entry {
            Value::String(text) => {
                if remaining == 0 {
                    return Err(ApiError::parse(operation, "Too many signaling server URLs"));
                }
                remaining -= 1;
                if !valid_media_uri(text) {
                    return Err(ApiError::parse(operation, "Invalid signaling server URL"));
                }
                servers.push(text.clone());
            }
            Value::Object(object) => {
                let Some(urls) = object.get("urls").filter(|value| !value.is_null()) else {
                    return Err(ApiError::parse(
                        operation,
                        "STUN server entry is missing urls",
                    ));
                };
                let parsed = parse_url_array(operation, urls, &mut remaining)?;
                if parsed.is_empty() {
                    return Err(ApiError::parse(
                        operation,
                        "STUN server entry is missing urls",
                    ));
                }
                servers.extend(parsed);
            }
            _ => return Err(ApiError::parse(operation, "Invalid STUN server entry")),
        }
    }
    Ok(servers)
}

fn credential_alias(
    operation: &'static str,
    object: &Map<String, Value>,
    max_bytes: usize,
) -> Result<String, ApiError> {
    for key in ["credential", "password"] {
        match object.get(key) {
            None | Some(Value::Null) => continue,
            Some(Value::String(text)) if text.is_empty() => continue,
            Some(Value::String(text)) => {
                if text.len() > max_bytes {
                    return Err(ApiError::parse(
                        operation,
                        "Signaling credential exceeds size limit",
                    ));
                }
                return Ok(text.clone());
            }
            Some(_) => {
                return Err(ApiError::parse(operation, "Invalid TURN credential field"));
            }
        }
    }
    Ok(String::new())
}

fn parse_turn_servers(
    operation: &'static str,
    value: &Value,
) -> Result<Vec<SignalingTurnServer>, ApiError> {
    let Some(array) = value.as_array() else {
        return Err(ApiError::parse(operation, "Expected turnservers array"));
    };
    if array.len() > MAX_SIGNALING_SERVERS {
        return Err(ApiError::parse(operation, "Too many TURN servers"));
    }
    let mut remaining = MAX_SIGNALING_URLS;
    let mut servers = Vec::new();
    for entry in array {
        let Some(object) = entry.as_object() else {
            return Err(ApiError::parse(operation, "Invalid TURN server entry"));
        };
        let mut urls = Vec::new();
        if let Some(urls_value) = object.get("urls").filter(|value| !value.is_null()) {
            urls = parse_url_array(operation, urls_value, &mut remaining)?;
        }
        if urls.is_empty() {
            let mut fallback = None;
            for key in ["server", "url"] {
                match object.get(key) {
                    None | Some(Value::Null) => continue,
                    Some(Value::String(text)) if text.is_empty() => continue,
                    Some(Value::String(text)) => {
                        fallback = Some(text.clone());
                        break;
                    }
                    Some(_) => {
                        return Err(ApiError::parse(operation, "Invalid TURN server URL field"));
                    }
                }
            }
            if let Some(text) = fallback {
                if remaining == 0 {
                    return Err(ApiError::parse(operation, "Too many signaling server URLs"));
                }
                remaining -= 1;
                if !valid_media_uri(&text) {
                    return Err(ApiError::parse(operation, "Invalid signaling server URL"));
                }
                urls.push(text);
            }
        }
        if urls.is_empty() {
            return Err(ApiError::parse(
                operation,
                "TURN server entry is missing URLs",
            ));
        }
        let username = opaque_field(operation, object, "username", MAX_SIGNALING_OPAQUE_BYTES)?;
        let credential = credential_alias(operation, object, MAX_SIGNALING_OPAQUE_BYTES)?;
        servers.push(SignalingTurnServer {
            urls,
            username,
            credential,
        });
    }
    Ok(servers)
}

fn scalar_credential(
    operation: &'static str,
    value: &Value,
    max_bytes: usize,
) -> Result<Option<String>, ApiError> {
    match value {
        Value::String(text) => {
            if text.len() > max_bytes {
                return Err(ApiError::parse(
                    operation,
                    "Signaling credential exceeds size limit",
                ));
            }
            Ok(Some(text.clone()))
        }
        Value::Number(number) => {
            let integer = number
                .as_i64()
                .or_else(|| number.as_u64().and_then(|value| i64::try_from(value).ok()));
            Ok(integer.map(|value| value.to_string()))
        }
        Value::Bool(value) => Ok(Some(if *value {
            "true".to_owned()
        } else {
            "false".to_owned()
        })),
        _ => Ok(None),
    }
}

fn insert_named_parameter(
    operation: &'static str,
    parameters: &mut BTreeMap<String, String>,
    total: &mut usize,
    key: &str,
    value: String,
) -> Result<(), ApiError> {
    if *total >= MAX_SIGNALING_PARAMETERS {
        return Err(ApiError::parse(
            operation,
            "Too many signaling authentication parameters",
        ));
    }
    *total += 1;
    parameters.insert(key.to_owned(), value);
    Ok(())
}

fn insert_auth_parameter(
    operation: &'static str,
    parameters: &mut BTreeMap<String, String>,
    total: &mut usize,
    key: &str,
    value: &Value,
) -> Result<(), ApiError> {
    if key.len() > MAX_SIGNALING_PARAM_NAME_BYTES {
        return Err(ApiError::parse(
            operation,
            "Signaling authentication parameter name exceeds size limit",
        ));
    }
    if let Some(text) = scalar_credential(operation, value, MAX_SIGNALING_OPAQUE_BYTES)? {
        insert_named_parameter(operation, parameters, total, key, text)?;
    }
    Ok(())
}

fn parse_hello_auth_params(
    operation: &'static str,
    value: &Value,
) -> Result<Vec<SignalingHelloAuthParameter>, ApiError> {
    let mut total = 0usize;
    match value {
        Value::Array(entries) => {
            if entries.len() > MAX_SIGNALING_HELLO_AUTH {
                return Err(ApiError::parse(
                    operation,
                    "Too many signaling authentication entries",
                ));
            }
            let mut result = Vec::new();
            for entry in entries {
                let Some(object) = entry.as_object() else {
                    return Err(ApiError::parse(operation, "Invalid helloAuthParams entry"));
                };
                let version = match object.get("version") {
                    None | Some(Value::Null) => String::new(),
                    Some(Value::String(text)) => {
                        if text.len() > MAX_SIGNALING_ID_BYTES {
                            return Err(ApiError::parse(
                                operation,
                                "Signaling authentication version exceeds size limit",
                            ));
                        }
                        text.clone()
                    }
                    Some(_) => {
                        return Err(ApiError::parse(
                            operation,
                            "Invalid helloAuthParams version",
                        ));
                    }
                };
                let mut parameters = BTreeMap::new();
                for (key, value) in object {
                    if key == "version" {
                        continue;
                    }
                    insert_auth_parameter(operation, &mut parameters, &mut total, key, value)?;
                }
                result.push(SignalingHelloAuthParameter {
                    version,
                    parameters,
                });
            }
            Ok(result)
        }
        Value::Object(map) => {
            if map.len() > MAX_SIGNALING_HELLO_AUTH {
                return Err(ApiError::parse(
                    operation,
                    "Too many signaling authentication entries",
                ));
            }
            let mut result = Vec::new();
            for (version, value) in map {
                if version.len() > MAX_SIGNALING_ID_BYTES {
                    return Err(ApiError::parse(
                        operation,
                        "Signaling authentication version exceeds size limit",
                    ));
                }
                let mut parameters = BTreeMap::new();
                match value {
                    Value::Object(inner) => {
                        for (key, value) in inner {
                            insert_auth_parameter(
                                operation,
                                &mut parameters,
                                &mut total,
                                key,
                                value,
                            )?;
                        }
                    }
                    Value::String(_) | Value::Number(_) | Value::Bool(_) => {
                        if let Some(text) =
                            scalar_credential(operation, value, MAX_SIGNALING_OPAQUE_BYTES)?
                        {
                            insert_named_parameter(
                                operation,
                                &mut parameters,
                                &mut total,
                                "value",
                                text,
                            )?;
                        }
                    }
                    Value::Null => {}
                    _ => {
                        return Err(ApiError::parse(operation, "Invalid helloAuthParams entry"));
                    }
                }
                result.push(SignalingHelloAuthParameter {
                    version: version.clone(),
                    parameters,
                });
            }
            Ok(result)
        }
        _ => Err(ApiError::parse(operation, "Invalid helloAuthParams")),
    }
}

fn parse_signaling_settings(
    operation: &'static str,
    value: &Value,
    token: &str,
) -> Result<SignalingSettings, ApiError> {
    let Some(object) = value.as_object() else {
        return Err(ApiError::parse(
            operation,
            "Expected signaling settings object",
        ));
    };
    let mut settings = SignalingSettings::empty(token);
    settings.federated = object.get("federation").is_some_and(|v| !v.is_null());
    settings.signaling_mode = string_alias(
        operation,
        object,
        &["signalingMode", "mode"],
        MAX_SIGNALING_MODE_BYTES,
        true,
    )?;
    settings.user_id = string_alias(
        operation,
        object,
        &["userId", "userid"],
        MAX_SIGNALING_ID_BYTES,
        true,
    )?;
    settings.hide_warning = bool_field(operation, object, "hideWarning")?;
    let server = string_alias(
        operation,
        object,
        &["server"],
        MAX_SIGNALING_URL_BYTES,
        false,
    )?;
    if !server.is_empty() && !valid_signal_server(&server) {
        return Err(ApiError::parse(operation, "Invalid signaling server URL"));
    }
    settings.server = server;
    settings.ticket = opaque_field(operation, object, "ticket", MAX_SIGNALING_OPAQUE_BYTES)?;
    settings.sip_dialin_info =
        opaque_field(operation, object, "sipDialinInfo", MAX_SIGNALING_TEXT_BYTES)?;
    if let Some(stun) = object.get("stunservers").filter(|value| !value.is_null()) {
        settings.stun_servers = parse_stun_servers(operation, stun)?;
    }
    if let Some(turn) = object.get("turnservers").filter(|value| !value.is_null()) {
        settings.turn_servers = parse_turn_servers(operation, turn)?;
    }
    if let Some(hello) = object
        .get("helloAuthParams")
        .filter(|value| !value.is_null())
    {
        settings.hello_auth_params = parse_hello_auth_params(operation, hello)?;
    }
    Ok(settings)
}

impl Client {
    /// Fetches signaling settings for one conversation.
    ///
    /// The returned endpoints, ticket and authentication parameters are inert
    /// data: no audio/video or push transport is created or contacted.
    pub async fn fetch_signaling_settings(
        &self,
        token: &str,
    ) -> Result<SignalingSettings, ApiError> {
        let operation = "fetch_signaling_settings";
        parse::validate_conversation_token(operation, token)?;
        let auth = self.session_auth(operation)?;
        let mut query = format_query();
        query.insert("token".to_owned(), token.to_owned());
        let path = "ocs/v2.php/apps/spreed/api/v3/signaling/settings";
        let url = self.inner.installation.endpoint(path, &query);
        let request = ApiRequest::authenticated(
            &auth,
            Method::GET,
            url,
            MAX_SIGNALING_RESPONSE_BYTES,
            self.inner.options.request_timeout,
        );
        let raw_result = self.execute(operation, request).await;
        self.ensure_session_current(&auth, operation)?;
        let (_, data) = raw_result?.into_ocs(operation)?;
        match data {
            None | Some(Value::Null) => Ok(SignalingSettings::empty(token)),
            Some(value) => parse_signaling_settings(operation, &value, token),
        }
    }
}
