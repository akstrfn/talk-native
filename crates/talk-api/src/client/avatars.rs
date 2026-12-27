//! Conversation avatar operations for the typed Talk client.

use std::fmt;

use reqwest::Method;
use serde::Serialize;

use super::ocs::{encode_json, format_query};
use super::{ACCEPT_JSON, ApiRequest, Client, MAX_WRITE_RESPONSE_BYTES, OCS, USER_AGENT};
use crate::error::{ApiError, ErrorCategory};
use crate::model::Conversation;
use crate::parse;
use crate::server::percent_encode;

/// Upper bound on a conversation avatar upload (20 MiB).
pub const MAX_AVATAR_BYTES: usize = 20 * 1024 * 1024;

const MAX_EMOJI_BYTES: usize = 256;
const MAX_FILENAME_BYTES: usize = 255;
const BOUNDARY_ATTEMPTS: usize = 8;
const BOUNDARY_PREFIX: &str = "----talk-api-avatar-";

/// Request parameters for `upload_conversation_avatar`.
///
/// `Debug` redacts the filename, content type and image data.
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct UploadAvatar {
    pub filename: String,
    pub content_type: String,
    pub data: Vec<u8>,
}

impl Default for UploadAvatar {
    fn default() -> Self {
        Self {
            filename: "avatar.png".to_owned(),
            content_type: "image/png".to_owned(),
            data: Vec::new(),
        }
    }
}

impl fmt::Debug for UploadAvatar {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("UploadAvatar")
            .field("filename", &"<redacted>")
            .field("content_type", &"<redacted>")
            .field("data_len", &self.data.len())
            .finish()
    }
}

/// Request parameters for `set_conversation_emoji_avatar`.
///
/// `Debug` redacts the emoji and background color.
#[derive(Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct EmojiAvatar {
    pub emoji: String,
    pub color: String,
}

impl fmt::Debug for EmojiAvatar {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("EmojiAvatar")
            .field("emoji", &"<redacted>")
            .field("color", &"<redacted>")
            .finish()
    }
}

#[derive(Serialize)]
struct EmojiAvatarBody<'a> {
    emoji: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    color: Option<&'a str>,
}

fn avatar_path(token: &str, suffix: &str) -> String {
    format!(
        "ocs/v2.php/apps/spreed/api/v1/room/{}/avatar{suffix}",
        percent_encode(token)
    )
}

fn avatar_content_type(value: &str) -> Option<&'static str> {
    if value.eq_ignore_ascii_case("image/png") {
        Some("image/png")
    } else if value.eq_ignore_ascii_case("image/jpeg") {
        Some("image/jpeg")
    } else {
        None
    }
}

fn valid_avatar_filename(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_FILENAME_BYTES
        && !value
            .chars()
            .any(|ch| ch.is_ascii_control() || matches!(ch, '"' | '\\' | '/'))
}

fn validate_emoji(operation: &'static str, emoji: &str) -> Result<(), ApiError> {
    if emoji.is_empty()
        || emoji.len() > MAX_EMOJI_BYTES
        || emoji.bytes().any(|byte| byte < 0x20 || byte == 0x7f)
    {
        return Err(ApiError::invalid_request(operation, "Invalid avatar emoji"));
    }
    Ok(())
}

fn normalized_color<'a>(
    operation: &'static str,
    color: &'a str,
) -> Result<Option<&'a str>, ApiError> {
    if color.is_empty() {
        return Ok(None);
    }
    let digits = color.strip_prefix('#').unwrap_or(color);
    if digits.len() != 6 || !digits.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(ApiError::invalid_request(
            operation,
            "Avatar color must be six hexadecimal digits",
        ));
    }
    Ok(Some(digits))
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

fn random_boundary(
    operation: &'static str,
    filename: &str,
    content_type: &str,
    data: &[u8],
) -> Result<String, ApiError> {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut random = [0u8; 16];
    for _ in 0..BOUNDARY_ATTEMPTS {
        getrandom::fill(&mut random).map_err(|_| {
            ApiError::new(
                ErrorCategory::TransportUnavailable,
                operation,
                "Secure random source unavailable",
            )
        })?;
        let mut boundary = String::with_capacity(BOUNDARY_PREFIX.len() + random.len() * 2);
        boundary.push_str(BOUNDARY_PREFIX);
        for byte in random {
            boundary.push(HEX[(byte >> 4) as usize] as char);
            boundary.push(HEX[(byte & 0x0f) as usize] as char);
        }
        let needle = boundary.as_bytes();
        if !contains_bytes(data, needle)
            && !contains_bytes(filename.as_bytes(), needle)
            && !contains_bytes(content_type.as_bytes(), needle)
        {
            return Ok(boundary);
        }
    }
    Err(ApiError::new(
        ErrorCategory::TransportUnavailable,
        operation,
        "Unable to generate a unique multipart boundary",
    ))
}

fn build_multipart_body(
    boundary: &str,
    filename: &str,
    content_type: &str,
    data: &[u8],
) -> Vec<u8> {
    let overhead = boundary.len() * 2 + filename.len() + content_type.len() + 128;
    let mut body = Vec::with_capacity(overhead.saturating_add(data.len()));
    body.extend_from_slice(b"--");
    body.extend_from_slice(boundary.as_bytes());
    body.extend_from_slice(b"\r\nContent-Disposition: form-data; name=\"file\"; filename=\"");
    body.extend_from_slice(filename.as_bytes());
    body.extend_from_slice(b"\"\r\nContent-Type: ");
    body.extend_from_slice(content_type.as_bytes());
    body.extend_from_slice(b"\r\n\r\n");
    body.extend_from_slice(data);
    body.extend_from_slice(b"\r\n--");
    body.extend_from_slice(boundary.as_bytes());
    body.extend_from_slice(b"--\r\n");
    body
}

fn validate_avatar_segment(op: &'static str, id: &str) -> Result<(), ApiError> {
    if !parse::valid_path_segment(id) || id.contains(['/', '\\', '%']) {
        return Err(ApiError::invalid_request(op, "Invalid avatar identifier"));
    }
    Ok(())
}

impl Client {
    /// Fetch the room image, including the peer's avatar in a direct chat.
    pub async fn fetch_conversation_avatar(&self, token: &str) -> Result<Vec<u8>, ApiError> {
        let op = "fetch_conversation_avatar";
        validate_avatar_segment(op, token)?;
        self.fetch_raster(op, &avatar_path(token, ""), true).await
    }

    /// Fetch a local user's avatar from this installation. A user ID is a
    /// single path segment, never a message-supplied link or federated host.
    pub async fn fetch_user_avatar(&self, id: &str) -> Result<Vec<u8>, ApiError> {
        let op = "fetch_user_avatar";
        validate_avatar_segment(op, id)?;
        let path = format!("index.php/avatar/{}/96", percent_encode(id));
        self.fetch_raster(op, &path, false).await
    }

    /// Uploads a PNG or JPEG conversation avatar via multipart POST.
    ///
    /// The multipart boundary is generated from OS randomness, avoids the
    /// supplied image and filename safely, and invalid/oversized inputs fail
    /// before any network request.
    pub async fn upload_conversation_avatar(
        &self,
        token: &str,
        request: UploadAvatar,
    ) -> Result<Conversation, ApiError> {
        let operation = "upload_conversation_avatar";
        parse::validate_conversation_token(operation, token)?;
        if request.data.is_empty() {
            return Err(ApiError::invalid_request(
                operation,
                "Avatar image data is required",
            ));
        }
        if request.data.len() > MAX_AVATAR_BYTES {
            return Err(ApiError::invalid_request(
                operation,
                "Avatar image exceeds 20 MiB",
            ));
        }
        let Some(content_type) = avatar_content_type(&request.content_type) else {
            return Err(ApiError::invalid_request(
                operation,
                "Avatar image must be PNG or JPEG",
            ));
        };
        if !valid_avatar_filename(&request.filename) {
            return Err(ApiError::invalid_request(
                operation,
                "Avatar filename is invalid",
            ));
        }
        let auth = self.session_auth(operation)?;
        let boundary = random_boundary(operation, &request.filename, content_type, &request.data)?;
        let body = build_multipart_body(&boundary, &request.filename, content_type, &request.data);
        let path = avatar_path(token, "");
        let url = self.inner.installation.endpoint(&path, &format_query());
        let mut http_request = ApiRequest::authenticated(
            &auth,
            Method::POST,
            url,
            MAX_WRITE_RESPONSE_BYTES,
            self.inner.options.request_timeout,
        );
        let content_type = format!("multipart/form-data; boundary={boundary}");
        let headers = [
            ACCEPT_JSON,
            OCS,
            USER_AGENT,
            ("content-type", content_type.as_str()),
        ];
        http_request.headers = &headers;
        let raw_result = self.execute(operation, http_request.with_body(body)).await;
        self.ensure_session_current(&auth, operation)?;
        raw_result?.into_conversation(operation, token)
    }

    /// Sets a conversation emoji avatar with an optional six-digit color.
    pub async fn set_conversation_emoji_avatar(
        &self,
        token: &str,
        request: EmojiAvatar,
    ) -> Result<Conversation, ApiError> {
        let operation = "set_conversation_emoji_avatar";
        parse::validate_conversation_token(operation, token)?;
        validate_emoji(operation, &request.emoji)?;
        let color = normalized_color(operation, &request.color)?;
        let auth = self.session_auth(operation)?;
        let body = encode_json(
            operation,
            &EmojiAvatarBody {
                emoji: &request.emoji,
                color,
            },
        )?;
        let path = avatar_path(token, "/emoji");
        let raw_result = self
            .ocs_execute(
                operation,
                &auth,
                Method::POST,
                &path,
                format_query(),
                Some(body),
            )
            .await;
        self.ensure_session_current(&auth, operation)?;
        raw_result?.into_conversation(operation, token)
    }

    /// Deletes a conversation avatar and returns the updated conversation.
    pub async fn delete_conversation_avatar(&self, token: &str) -> Result<Conversation, ApiError> {
        let operation = "delete_conversation_avatar";
        parse::validate_conversation_token(operation, token)?;
        let auth = self.session_auth(operation)?;
        let path = avatar_path(token, "");
        let raw_result = self
            .ocs_execute(
                operation,
                &auth,
                Method::DELETE,
                &path,
                format_query(),
                None,
            )
            .await;
        self.ensure_session_current(&auth, operation)?;
        raw_result?.into_conversation(operation, token)
    }
}
