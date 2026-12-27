//! Bounded raster file previews from the configured installation.

use std::collections::{BTreeMap, BTreeSet};

use reqwest::Method;

use super::{ApiRequest, Client, RawResponse, single_header_value};
use crate::error::ApiError;

/// Upper bound on a preview image response (2 MiB).
pub const MAX_PREVIEW_RESPONSE_BYTES: usize = 2 * 1024 * 1024;

const PNG_MAGIC: &[u8] = b"\x89PNG\r\n\x1a\n";
const JPEG_MAGIC: &[u8] = &[0xFF, 0xD8, 0xFF];

#[derive(Clone, Copy, PartialEq, Eq)]
enum ImageKind {
    Png,
    Jpeg,
}

impl ImageKind {
    fn matches_magic(self, body: &[u8]) -> bool {
        match self {
            Self::Png => body.starts_with(PNG_MAGIC),
            Self::Jpeg => body.starts_with(JPEG_MAGIC),
        }
    }
}

pub(super) fn valid_file_id(file_id: &str) -> bool {
    file_id.len() <= 19 && crate::parse_object_id(file_id).is_some()
}

fn is_token_char(byte: u8) -> bool {
    byte.is_ascii_alphanumeric()
        || matches!(
            byte,
            b'!' | b'#'
                | b'$'
                | b'%'
                | b'&'
                | b'\''
                | b'*'
                | b'+'
                | b'-'
                | b'.'
                | b'^'
                | b'_'
                | b'`'
                | b'|'
                | b'~'
        )
}

fn valid_parameter_value(value: &str) -> bool {
    if let Some(inner) = value
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
    {
        !inner
            .bytes()
            .any(|byte| byte == b'"' || byte == b'\\' || byte < 0x20 || byte == 0x7f)
    } else {
        !value.is_empty() && value.bytes().all(is_token_char)
    }
}

fn parse_image_mime(value: &str) -> Option<ImageKind> {
    let value = value.trim_matches([' ', '\t']);
    if value.is_empty() || value.bytes().any(|byte| byte < 0x20 || byte == 0x7f) {
        return None;
    }
    let mut segments = value.split(';');
    let media = segments.next()?.trim_matches([' ', '\t']);
    let kind = if media.eq_ignore_ascii_case("image/png") {
        ImageKind::Png
    } else if media.eq_ignore_ascii_case("image/jpeg") {
        ImageKind::Jpeg
    } else {
        return None;
    };
    let mut seen = BTreeSet::new();
    for segment in segments {
        let segment = segment.trim_matches([' ', '\t']);
        let (name, parameter) = segment.split_once('=')?;
        let name = name.trim_matches([' ', '\t']);
        let parameter = parameter.trim_matches([' ', '\t']);
        if name.is_empty() || !name.bytes().all(is_token_char) || !valid_parameter_value(parameter)
        {
            return None;
        }
        if !seen.insert(name.to_ascii_lowercase()) {
            return None;
        }
    }
    Some(kind)
}

fn response_image_kind(operation: &'static str, raw: &RawResponse) -> Result<ImageKind, ApiError> {
    let Some(value) = single_header_value(
        operation,
        &raw.headers,
        "content-type",
        "Duplicate preview content type",
        "Invalid preview content type",
    )?
    else {
        return Err(ApiError::parse(operation, "Missing preview content type"));
    };
    parse_image_mime(value)
        .ok_or_else(|| ApiError::parse(operation, "Unsupported preview content type"))
}

impl Client {
    /// Fetches a small raster preview for a positive canonical numeric file id.
    ///
    /// Only the configured installation is contacted; message links are never
    /// trusted. Returns JPEG or PNG bytes up to 2 MiB without decoding them.
    pub async fn fetch_file_preview(&self, file_id: &str) -> Result<Vec<u8>, ApiError> {
        self.file_preview(file_id, 640, 480).await
    }

    /// Only requested for an explicitly opened photo.
    pub async fn fetch_large_preview(&self, file_id: &str) -> Result<Vec<u8>, ApiError> {
        self.file_preview(file_id, 2048, 2048).await
    }

    async fn file_preview(&self, file_id: &str, x: u32, y: u32) -> Result<Vec<u8>, ApiError> {
        let operation = "fetch_file_preview";
        if !valid_file_id(file_id) {
            return Err(ApiError::invalid_request(operation, "Invalid file id"));
        }
        let path = format!(
            "index.php/core/preview?fileId={file_id}&x={x}&y={y}&a=1&forceIcon=0&mimeFallback=0"
        );
        self.fetch_raster(operation, &path, false).await
    }

    pub(super) async fn fetch_raster(
        &self,
        operation: &'static str,
        path: &str,
        ocs: bool,
    ) -> Result<Vec<u8>, ApiError> {
        let auth = self.session_auth(operation)?;
        let url = self.inner.installation.endpoint(path, &BTreeMap::new());
        let mut request = ApiRequest::authenticated(
            &auth,
            Method::GET,
            url,
            MAX_PREVIEW_RESPONSE_BYTES,
            self.inner.options.request_timeout,
        );
        const ACCEPT: (&str, &str) = ("accept", "image/jpeg, image/png");
        request.headers = if ocs {
            &[ACCEPT, super::OCS]
        } else {
            &[ACCEPT]
        };
        let raw_result = self.execute(operation, request).await;
        self.ensure_session_current(&auth, operation)?;
        let raw = raw_result?;
        if raw.status != 200 {
            return Err(if raw.status >= 400 {
                ApiError::http(operation, raw.status, raw.replay_safe)
            } else {
                ApiError::unexpected_status(operation, raw.status)
            });
        }
        let kind = response_image_kind(operation, &raw)?;
        if raw.body.is_empty() || raw.body.len() > MAX_PREVIEW_RESPONSE_BYTES {
            return Err(ApiError::parse(operation, "Unsupported preview response"));
        }
        if !kind.matches_magic(&raw.body) {
            return Err(ApiError::parse(
                operation,
                "Preview image content does not match declared type",
            ));
        }
        Ok(raw.body)
    }
}
