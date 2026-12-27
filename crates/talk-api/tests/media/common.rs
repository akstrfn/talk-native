#![allow(dead_code)]

use crate::support::TestServer;
use talk_api::{AccountSession, Capabilities, Client, Credentials, Installation};

pub use crate::support::{AUTH, query_value};

pub fn session_with_credentials(
    base: &str,
    login: &str,
    password: &str,
    features: &[&str],
) -> AccountSession {
    let mut capabilities = Capabilities::default();
    for feature in features {
        capabilities.insert_feature(*feature);
    }
    AccountSession::new(base, Credentials::new(login, password), "Media User", login)
        .with_capabilities(capabilities)
}

pub fn session_with_features(base: &str, features: &[&str]) -> AccountSession {
    session_with_credentials(base, "alice", "secret", features)
}

pub fn authenticated_at(server: &TestServer, path: &str, features: &[&str]) -> Client {
    let base = if path.is_empty() {
        server.base_url()
    } else {
        server.base_url_with_path(path)
    };
    let client = Client::new(Installation::parse(&base).unwrap()).unwrap();
    client
        .set_session(session_with_features(&base, features))
        .unwrap();
    client
}

pub fn authenticated(server: &TestServer, features: &[&str]) -> Client {
    authenticated_at(server, "", features)
}

pub fn png_bytes() -> Vec<u8> {
    let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
    bytes.extend_from_slice(b"PNG-SENTINEL\0\xff");
    bytes
}

pub fn jpeg_bytes() -> Vec<u8> {
    let mut bytes = vec![0xFF, 0xD8, 0xFF, 0xE0];
    bytes.extend_from_slice(b"JPEG-SENTINEL\0\xff");
    bytes
}

pub fn avatar_ocs(token: &str) -> String {
    format!(
        r#"{{"id":"1","token":"{token}","displayName":"Engineering","description":"Avatar room","avatarVersion":"2","isCustomAvatar":true}}"#
    )
}

pub fn boundary_from_content_type(value: &str) -> &str {
    value
        .strip_prefix("multipart/form-data; boundary=")
        .expect("multipart content type carries boundary")
}

pub fn upload_request(data: Vec<u8>) -> talk_api::UploadAvatar {
    let mut request = talk_api::UploadAvatar::default();
    request.data = data;
    request
}

pub fn emoji_request(emoji: &str, color: &str) -> talk_api::EmojiAvatar {
    let mut request = talk_api::EmojiAvatar::default();
    request.emoji = emoji.to_owned();
    request.color = color.to_owned();
    request
}
