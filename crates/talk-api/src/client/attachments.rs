//! Attachment uploads to the authenticated user's DAV folder and Talk share.

use std::collections::BTreeMap;
use std::fmt;
use std::ops::Deref;

use bytes::Bytes;
use reqwest::Method;
use serde::Serialize;
use serde_json::Value;

use super::ocs::{encode_json, format_query};
use super::{
    ACCEPT_JSON, ApiRequest, Client, MAX_WRITE_RESPONSE_BYTES, OCS, SessionAuth, USER_AGENT,
};
use crate::error::{ApiError, ErrorCategory};
use crate::parse;
use crate::server::percent_encode;

/// Upper bound on one attachment upload (16 MiB).
pub const MAX_ATTACHMENT_BYTES: usize = 16 * 1024 * 1024;
const MAX_COLLISION_ATTEMPTS: u32 = 3;

/// Failure from `send_attachment`, keeping upload confirmation distinct from a
/// share that could not be confirmed. Never retry or delete on uncertainty.
#[derive(Clone, PartialEq, Eq)]
pub enum SendAttachmentError {
    NotUploaded(ApiError),
    /// The DAV PUT may have committed. Check Files before retrying.
    UploadOutcomeUnknown(ApiError),
    UploadedUnconfirmed(ApiError),
}

impl SendAttachmentError {
    fn not_uploaded(error: ApiError) -> Self {
        Self::NotUploaded(error)
    }

    fn upload_outcome_unknown(mut error: ApiError) -> Self {
        error.retryable = false;
        error.message = format!(
            "Upload not confirmed. Check Files before retrying. {}",
            error.message
        );
        Self::UploadOutcomeUnknown(error)
    }

    fn uploaded_unconfirmed(mut error: ApiError) -> Self {
        // Never DELETE on failure: a timeout can also mean the share succeeded
        // but its response was lost, or the path now belongs to another file.
        error.message = format!(
            "File uploaded to Files, but sharing could not be confirmed: {}",
            error.message
        );
        error.retryable = false;
        Self::UploadedUnconfirmed(error)
    }

    pub fn api_error(&self) -> &ApiError {
        match self {
            Self::NotUploaded(error)
            | Self::UploadOutcomeUnknown(error)
            | Self::UploadedUnconfirmed(error) => error,
        }
    }

    /// True only when the DAV PUT was confirmed with HTTP 201.
    pub fn uploaded(&self) -> bool {
        matches!(self, Self::UploadedUnconfirmed(_))
    }
}

impl Deref for SendAttachmentError {
    type Target = ApiError;

    fn deref(&self) -> &Self::Target {
        self.api_error()
    }
}

impl fmt::Display for SendAttachmentError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self.api_error(), formatter)
    }
}

impl fmt::Debug for SendAttachmentError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (name, error) = match self {
            Self::NotUploaded(error) => ("SendAttachmentError::NotUploaded", error),
            Self::UploadOutcomeUnknown(error) => {
                ("SendAttachmentError::UploadOutcomeUnknown", error)
            }
            Self::UploadedUnconfirmed(error) => ("SendAttachmentError::UploadedUnconfirmed", error),
        };
        formatter.debug_tuple(name).field(error).finish()
    }
}

struct AttachmentPolicy {
    folder: String,
    subfolders: bool,
    voice: bool,
}

#[derive(Serialize)]
struct FolderProbeBody<'a> {
    #[serde(rename = "fileNames")]
    file_names: [&'a str; 1],
    #[serde(rename = "allowUpdate")]
    allow_update: bool,
}

#[derive(Serialize)]
struct StagedShareBody<'a> {
    #[serde(rename = "talkMetaData", skip_serializing_if = "Option::is_none")]
    metadata: Option<&'static str>,
    #[serde(rename = "filePath")]
    file_path: &'a str,
    #[serde(rename = "fileName")]
    file_name: &'a str,
    #[serde(rename = "referenceId")]
    reference_id: &'a str,
    #[serde(rename = "allowUpdate")]
    allow_update: bool,
}

#[derive(Serialize)]
struct LegacyShareBody<'a> {
    #[serde(rename = "talkMetaData", skip_serializing_if = "Option::is_none")]
    metadata: Option<&'static str>,
    path: &'a str,
    #[serde(rename = "shareType")]
    share_type: i32,
    #[serde(rename = "shareWith")]
    share_with: &'a str,
    permissions: i32,
}

fn mkcol_method() -> Method {
    Method::from_bytes(b"MKCOL").expect("MKCOL is a valid method token")
}

fn status_error(operation: &'static str, status: u16, message: &str) -> ApiError {
    let mut error = if status >= 400 {
        ApiError::http(operation, status, false)
    } else {
        ApiError::unexpected_status(operation, status)
    };
    error.message = message.to_owned();
    error
}

fn upload_error(operation: &'static str, status: u16) -> ApiError {
    status_error(
        operation,
        status,
        match status {
            413 => "File exceeds the server's upload limit",
            507 => "Not enough space in Nextcloud Files",
            _ => "Cannot upload file to Nextcloud",
        },
    )
}

fn collision_error(operation: &'static str) -> ApiError {
    status_error(
        operation,
        412,
        "File already exists. Rename it and try again",
    )
}

fn random_hex(operation: &'static str) -> Result<String, ApiError> {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut random = [0u8; 32];
    getrandom::fill(&mut random).map_err(|_| {
        ApiError::new(
            ErrorCategory::TransportUnavailable,
            operation,
            "Secure random source unavailable",
        )
    })?;
    let mut value = String::with_capacity(64);
    for byte in random {
        value.push(HEX[(byte >> 4) as usize] as char);
        value.push(HEX[(byte & 0x0f) as usize] as char);
    }
    Ok(value)
}

fn collision_name(
    filename: &str,
    has_extension: bool,
    extension_start: Option<usize>,
    attempt: u32,
) -> String {
    let suffix = format!(" ({attempt})");
    let insertion = if has_extension {
        extension_start.unwrap_or(filename.len())
    } else {
        filename.len()
    };
    let mut name = String::with_capacity(filename.len() + suffix.len());
    name.push_str(&filename[..insertion]);
    name.push_str(&suffix);
    name.push_str(&filename[insertion..]);
    name
}

fn draft_folder(
    operation: &'static str,
    data: Option<&Value>,
    base: &[String],
) -> Result<Vec<String>, ApiError> {
    let invalid = || ApiError::parse(operation, "Unexpected conversation upload folder");
    let Some(Value::Object(object)) = data else {
        return Err(invalid());
    };
    if object.keys().any(|key| {
        let lower = key.to_ascii_lowercase();
        [
            "token",
            "password",
            "credential",
            "public",
            "share",
            "url",
            "link",
            "href",
            "path",
            "uri",
        ]
        .iter()
        .any(|needle| lower.contains(needle))
    }) {
        return Err(ApiError::parse(
            operation,
            "Unexpected public upload credentials",
        ));
    }
    let Some(Value::String(folder)) = object.get("folder") else {
        return Err(invalid());
    };
    let Some(parts) = parse::attachment_folder_segments(folder, base.len() + 2) else {
        return Err(invalid());
    };
    if parts.len() != base.len() + 2
        || !parts.iter().zip(base).all(|(left, right)| left == right)
        || parts.get(base.len() + 1).map(|part| part.as_str()) != Some("Draft")
    {
        return Err(invalid());
    }
    Ok(parts)
}

impl Client {
    fn ensure_attachment_stage(
        &self,
        auth: &SessionAuth,
        policy: &AttachmentPolicy,
    ) -> Result<(), ApiError> {
        const OPERATION: &str = "send_attachment";
        let state = self.lock_session(auth, OPERATION)?;
        if !state.capabilities_loaded
            || (policy.voice && !state.capabilities.supports("voice-message-sharing"))
            || state.capabilities.chat.attachments_policy_invalid
            || !state.capabilities.chat.attachments_allowed
            || state.capabilities.chat.attachment_subfolders != policy.subfolders
            || state.capabilities.chat.attachments_folder != policy.folder
        {
            return Err(ApiError::cancelled(OPERATION, "Attachment policy changed"));
        }
        Ok(())
    }

    /// Uploads one attachment to the authenticated user's Files folder and
    /// shares it into the conversation. Dropping the future cancels in-flight
    /// work and stops follow-up stages; no write is replayed on uncertainty.
    pub async fn send_attachment(
        &self,
        token: &str,
        filename: &str,
        bytes: Vec<u8>,
    ) -> Result<(), SendAttachmentError> {
        self.send_attachment_while(token, filename, bytes, || true)
            .await
    }

    /// Check the caller's room authorization before each new write. The
    /// caller may withdraw it while a previous stage is still in flight.
    pub async fn send_attachment_while(
        &self,
        token: &str,
        filename: &str,
        bytes: Vec<u8>,
        authorized: impl Fn() -> bool,
    ) -> Result<(), SendAttachmentError> {
        self.upload_while(token, filename, bytes, false, authorized)
            .await
    }

    pub async fn send_voice_while(
        &self,
        token: &str,
        bytes: Vec<u8>,
        authorized: impl Fn() -> bool,
    ) -> Result<(), SendAttachmentError> {
        let id = random_hex("send_attachment").map_err(SendAttachmentError::not_uploaded)?;
        self.upload_while(
            token,
            &format!("Voice-{}.wav", &id[..16]),
            bytes,
            true,
            authorized,
        )
        .await
    }

    async fn upload_while(
        &self,
        token: &str,
        filename: &str,
        bytes: Vec<u8>,
        voice: bool,
        authorized: impl Fn() -> bool,
    ) -> Result<(), SendAttachmentError> {
        let operation = "send_attachment";
        if !parse::valid_attachment_segment(token) || !parse::valid_attachment_segment(filename) {
            return Err(SendAttachmentError::not_uploaded(
                ApiError::invalid_request(operation, "Invalid conversation or file name"),
            ));
        }
        if bytes.len() > MAX_ATTACHMENT_BYTES {
            return Err(SendAttachmentError::not_uploaded(
                ApiError::invalid_request(operation, "Choose a file up to 16 MiB"),
            ));
        }
        let auth = self
            .session_auth(operation)
            .map_err(SendAttachmentError::not_uploaded)?;
        let dav_user = if auth.credentials.user_id().is_empty() {
            auth.credentials.login_name()
        } else {
            auth.credentials.user_id()
        };
        if !parse::valid_attachment_segment(dav_user) {
            return Err(SendAttachmentError::not_uploaded(
                ApiError::invalid_request(operation, "Invalid Nextcloud user ID"),
            ));
        }

        let policy = self
            .with_capabilities(operation, &auth, |caps| {
                let chat = &caps.chat;
                if !chat.attachments_allowed || (voice && !caps.supports("voice-message-sharing")) {
                    return Err(ApiError::new(
                        ErrorCategory::UnsupportedFeature,
                        operation,
                        "Attachments are disabled on this server",
                    ));
                }
                if chat.attachments_policy_invalid {
                    return Err(ApiError::invalid_request(
                        operation,
                        "Invalid attachment policy",
                    ));
                }
                Ok(AttachmentPolicy {
                    voice,
                    folder: chat.attachments_folder.clone(),
                    subfolders: chat.attachment_subfolders,
                })
            })
            .await;
        self.ensure_session_current(&auth, operation)
            .map_err(SendAttachmentError::not_uploaded)?;
        let policy = policy
            .flatten()
            .map_err(SendAttachmentError::not_uploaded)?;
        let Some(mut parts) =
            parse::attachment_folder_segments(&policy.folder, parse::MAX_ATTACHMENT_FOLDER_DEPTH)
        else {
            return Err(SendAttachmentError::not_uploaded(
                ApiError::invalid_request(operation, "Invalid Talk attachments folder"),
            ));
        };
        let check_stage = || {
            if !authorized() {
                return Err(ApiError::cancelled(operation, "Conversation changed"));
            }
            self.ensure_attachment_stage(&auth, &policy)
        };
        let staged = policy.subfolders;
        let chat_endpoint = super::chat::chat_path(token, "/attachment");
        let timeout = self.inner.options.request_timeout;

        if staged {
            check_stage().map_err(SendAttachmentError::not_uploaded)?;
            let body = encode_json(
                operation,
                &FolderProbeBody {
                    file_names: [filename],
                    allow_update: false,
                },
            )
            .map_err(SendAttachmentError::not_uploaded)?;
            let url = self
                .inner
                .installation
                .endpoint(&format!("{chat_endpoint}/folder"), &format_query());
            let request = ApiRequest::authenticated(
                &auth,
                Method::POST,
                url,
                MAX_WRITE_RESPONSE_BYTES,
                timeout,
            )
            .with_body(body);
            let raw_result = self.execute(operation, request).await;
            self.ensure_session_current(&auth, operation)
                .map_err(SendAttachmentError::not_uploaded)?;
            let raw = raw_result.map_err(SendAttachmentError::not_uploaded)?;
            if raw.status != 200 {
                return Err(SendAttachmentError::not_uploaded(status_error(
                    operation,
                    raw.status,
                    "Cannot prepare the conversation upload folder",
                )));
            }
            let payload = parse::extract_ocs_payload(operation, raw.status, &raw.body)
                .map_err(SendAttachmentError::not_uploaded)?;
            check_stage().map_err(SendAttachmentError::not_uploaded)?;
            parts = draft_folder(operation, payload.data.as_ref(), &parts)
                .map_err(SendAttachmentError::not_uploaded)?;
        }

        let mut dav_path = format!("remote.php/dav/files/{}", percent_encode(dav_user));
        let mut folder_path = String::new();
        for part in &parts {
            dav_path.push('/');
            dav_path.push_str(&percent_encode(part));
            folder_path.push('/');
            folder_path.push_str(part);
            if staged {
                continue;
            }
            check_stage().map_err(SendAttachmentError::not_uploaded)?;
            let url = self
                .inner
                .installation
                .endpoint(&dav_path, &BTreeMap::new());
            let request = ApiRequest::authenticated(
                &auth,
                mkcol_method(),
                url,
                MAX_WRITE_RESPONSE_BYTES,
                timeout,
            );
            let raw_result = self.execute(operation, request).await;
            self.ensure_session_current(&auth, operation)
                .map_err(SendAttachmentError::not_uploaded)?;
            let raw = raw_result.map_err(SendAttachmentError::not_uploaded)?;
            if raw.status != 201 && raw.status != 405 {
                return Err(SendAttachmentError::not_uploaded(status_error(
                    operation,
                    raw.status,
                    "Cannot create the Talk attachments folder",
                )));
            }
        }

        let extension_start = filename.rfind('.');
        let has_extension = extension_start.is_some_and(|index| index > 0);
        let mut name = if staged {
            let mut temporary = random_hex(operation).map_err(SendAttachmentError::not_uploaded)?;
            if has_extension
                && let Some(dot) = extension_start
                && filename.len() - dot <= 32
            {
                temporary.push_str(&filename[dot..]);
            }
            temporary
        } else {
            filename.to_owned()
        };

        // A legacy PUT can retry with a different name after a 412. Share
        // its immutable file buffer across attempts instead of copying it.
        let mut bytes = Bytes::from(bytes);
        let mut attempt = 1u32;
        loop {
            let mut item_path = dav_path.clone();
            item_path.push('/');
            item_path.push_str(&percent_encode(&name));
            let url = self
                .inner
                .installation
                .endpoint(&item_path, &BTreeMap::new());
            let body = if staged || attempt >= MAX_COLLISION_ATTEMPTS {
                std::mem::take(&mut bytes)
            } else {
                bytes.clone()
            };
            let mut request = ApiRequest::authenticated(
                &auth,
                Method::PUT,
                url,
                MAX_WRITE_RESPONSE_BYTES,
                timeout,
            );
            request.headers = &[
                ACCEPT_JSON,
                OCS,
                USER_AGENT,
                ("content-type", "application/octet-stream"),
                ("if-none-match", "*"),
            ];
            request.body = Some(body);
            check_stage().map_err(SendAttachmentError::not_uploaded)?;
            let result = self.execute(operation, request).await;
            let current = self.ensure_session_current(&auth, operation);
            let raw = match result {
                Ok(raw) => raw,
                // Preserve cancellation on a login change, even when the
                // server may already have committed the PUT.
                Err(error) => {
                    let classify = match error.category {
                        ErrorCategory::Timeout
                        | ErrorCategory::Network
                        | ErrorCategory::ParseError => SendAttachmentError::upload_outcome_unknown,
                        _ => SendAttachmentError::not_uploaded,
                    };
                    return Err(classify(current.err().unwrap_or(error)));
                }
            };
            if raw.status == 201 {
                current.map_err(SendAttachmentError::uploaded_unconfirmed)?;
                break;
            }
            // Neither an unexpected success code nor a server-side error
            // proves that Files left the destination untouched.
            if matches!(raw.status, 200..=299 | 500..=599) {
                return Err(SendAttachmentError::upload_outcome_unknown(
                    current
                        .err()
                        .unwrap_or_else(|| upload_error(operation, raw.status)),
                ));
            }
            current.map_err(SendAttachmentError::not_uploaded)?;
            if raw.status != 412 || staged {
                return Err(SendAttachmentError::not_uploaded(upload_error(
                    operation, raw.status,
                )));
            }
            if attempt >= MAX_COLLISION_ATTEMPTS {
                return Err(SendAttachmentError::not_uploaded(collision_error(
                    operation,
                )));
            }
            name = collision_name(filename, has_extension, extension_start, attempt + 1);
            if name.len() > parse::MAX_ATTACHMENT_SEGMENT_BYTES {
                return Err(SendAttachmentError::not_uploaded(collision_error(
                    operation,
                )));
            }
            attempt += 1;
        }
        drop(bytes);

        let metadata = voice.then_some(r#"{"messageType":"voice-message"}"#);
        let (share_path, body) = if staged {
            let reference_id =
                random_hex(operation).map_err(SendAttachmentError::uploaded_unconfirmed)?;
            let file_path = format!("{}/{}", folder_path.trim_start_matches('/'), name);
            let body = encode_json(
                operation,
                &StagedShareBody {
                    metadata,
                    file_path: &file_path,
                    file_name: filename,
                    reference_id: &reference_id,
                    allow_update: false,
                },
            )
            .map_err(SendAttachmentError::uploaded_unconfirmed)?;
            (chat_endpoint, body)
        } else {
            let path = format!("{folder_path}/{name}");
            let body = encode_json(
                operation,
                &LegacyShareBody {
                    metadata,
                    path: &path,
                    share_type: 10,
                    share_with: token,
                    permissions: 1,
                },
            )
            .map_err(SendAttachmentError::uploaded_unconfirmed)?;
            (
                "ocs/v2.php/apps/files_sharing/api/v1/shares".to_owned(),
                body,
            )
        };
        let url = self
            .inner
            .installation
            .endpoint(&share_path, &format_query());
        let request =
            ApiRequest::authenticated(&auth, Method::POST, url, MAX_WRITE_RESPONSE_BYTES, timeout)
                .with_body(body);
        check_stage().map_err(SendAttachmentError::uploaded_unconfirmed)?;
        let raw_result = self.execute(operation, request).await;
        self.ensure_session_current(&auth, operation)
            .map_err(SendAttachmentError::uploaded_unconfirmed)?;
        let raw = raw_result.map_err(SendAttachmentError::uploaded_unconfirmed)?;
        if !(200..300).contains(&raw.status) {
            return Err(SendAttachmentError::uploaded_unconfirmed(status_error(
                operation,
                raw.status,
                "Server rejected share",
            )));
        }
        parse::extract_ocs_payload(operation, raw.status, &raw.body)
            .map_err(SendAttachmentError::uploaded_unconfirmed)?;
        self.ensure_attachment_stage(&auth, &policy)
            .map_err(SendAttachmentError::uploaded_unconfirmed)
    }
}
