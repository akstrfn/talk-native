//! Resolve only the authenticated user's DAV path. Verify the file ID before
//! downloading and pin the GET to the verified version with If-Match.
use super::{ApiRequest, Client, require_success, single_header_value};
use crate::{ApiError, parse, server::percent_encode};
use reqwest::Method;
use std::collections::BTreeMap;

const OP: &str = "video_preview";
pub const MAX_VIDEO_BYTES: usize = 64 * 1024 * 1024;

fn invalid() -> ApiError {
    ApiError::protocol(OP, "Video unavailable or file identity changed")
}

fn etag(body: &[u8], id: &str, path: &str) -> Result<String, ApiError> {
    let xml = std::str::from_utf8(body).map_err(|_| invalid())?;
    let doc = roxmltree::Document::parse_with_options(
        xml,
        roxmltree::ParsingOptions {
            nodes_limit: 2048,
            ..Default::default()
        },
    )
    .map_err(|_| invalid())?;
    let mut replies = doc
        .descendants()
        .filter(|n| n.has_tag_name(("DAV:", "response")));
    let response = replies.next().ok_or_else(invalid)?;
    if replies.next().is_some() {
        return Err(invalid());
    }
    let href = response
        .children()
        .find(|n| n.has_tag_name(("DAV:", "href")))
        .and_then(|n| n.text());
    if href != Some(path) {
        return Err(invalid());
    }
    let props = response
        .children()
        .filter(|n| n.has_tag_name(("DAV:", "propstat")))
        .find(|n| {
            n.children()
                .find(|c| c.has_tag_name(("DAV:", "status")))
                .and_then(|c| c.text())
                .is_some_and(|s| s.split_ascii_whitespace().nth(1) == Some("200"))
        })
        .and_then(|n| n.children().find(|c| c.has_tag_name(("DAV:", "prop"))))
        .ok_or_else(invalid)?;
    let value = |ns, name| {
        props
            .children()
            .find(|n| n.has_tag_name((ns, name)))
            .and_then(|n| n.text())
            .ok_or_else(invalid)
    };
    if value("http://owncloud.org/ns", "fileid")? != id {
        return Err(invalid());
    }
    let tag = value("DAV:", "getetag")?;
    let inner = tag
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .ok_or_else(invalid)?;
    if inner.is_empty()
        || inner.len() > 512
        || !inner.bytes().all(|c| c.is_ascii_graphic() && c != b'"')
    {
        return Err(invalid());
    }
    Ok(tag.to_owned())
}

impl Client {
    pub async fn fetch_video(&self, file_id: &str, path: &str) -> Result<Vec<u8>, ApiError> {
        let auth = self.session_auth(OP)?;
        let user = auth.credentials.user_id();
        if !super::preview::valid_file_id(file_id)
            || !parse::valid_attachment_segment(user)
            || path.len() > 4096
        {
            return Err(invalid());
        }
        let mut endpoint = format!("remote.php/dav/files/{}", percent_encode(user));
        for part in path.strip_prefix('/').unwrap_or(path).split('/') {
            if !parse::valid_attachment_segment(part) {
                return Err(invalid());
            }
            endpoint.push('/');
            endpoint.push_str(&percent_encode(part));
        }
        let url = self.installation().endpoint(&endpoint, &BTreeMap::new());
        let mut check = ApiRequest::authenticated(
            &auth,
            Method::from_bytes(b"PROPFIND").unwrap(),
            url.clone(),
            64 * 1024,
            self.inner.options.request_timeout,
        );
        check.headers = &[("depth", "0"), ("content-type", "application/xml")];
        const BODY: &[u8] = br#"<d:propfind xmlns:d="DAV:" xmlns:oc="http://owncloud.org/ns"><d:prop><oc:fileid/><d:getetag/></d:prop></d:propfind>"#;
        let meta = self.execute(OP, check.with_body(BODY)).await?;
        self.ensure_session_current(&auth, OP)?;
        require_success(OP, &meta)?;
        if meta.status != 207 {
            return Err(invalid());
        }
        let verified = etag(&meta.body, file_id, url.path())?;
        let mut get = ApiRequest::authenticated(
            &auth,
            Method::GET,
            url,
            MAX_VIDEO_BYTES,
            self.inner.options.request_timeout,
        );
        let headers = [
            ("if-match", verified.as_str()),
            ("accept", "video/mp4, video/webm"),
        ];
        get.headers = &headers;
        let raw = self.execute(OP, get).await?;
        self.ensure_session_current(&auth, OP)?;
        require_success(OP, &raw)?;
        let mime = single_header_value(
            OP,
            &raw.headers,
            "content-type",
            "Duplicate content type",
            "Invalid content type",
        )?
        .and_then(|s| s.split(';').next());
        let data = &raw.body;
        if raw.status != 200
            || !match mime {
                Some("video/mp4") => data.get(4..8) == Some(b"ftyp"),
                Some("video/webm") => data.starts_with(&[0x1a, 0x45, 0xdf, 0xa3]),
                _ => false,
            }
        {
            return Err(invalid());
        }
        Ok(raw.body)
    }
}
