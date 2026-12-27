use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::common::{
    AUTH, authenticated, avatar_ocs, boundary_from_content_type, emoji_request, png_bytes,
    session_with_credentials, session_with_features, upload_request,
};
use crate::support::{Reply, ReplyQueue, Response, TestServer, push_reply, push_response};
use talk_api::{
    ApiError, Client, ErrorCategory, Installation, MAX_AVATAR_BYTES, MAX_WRITE_RESPONSE_BYTES,
    UploadAvatar,
};
use tokio::sync::oneshot;

#[derive(Clone, Copy, Debug)]
enum AvatarOp {
    Upload,
    Emoji,
    Delete,
}

const ALL_AVATAR_OPS: [AvatarOp; 3] = [AvatarOp::Upload, AvatarOp::Emoji, AvatarOp::Delete];

impl AvatarOp {
    fn name(self) -> &'static str {
        match self {
            Self::Upload => "upload_conversation_avatar",
            Self::Emoji => "set_conversation_emoji_avatar",
            Self::Delete => "delete_conversation_avatar",
        }
    }

    async fn invoke(self, client: &Client) -> Result<(), ApiError> {
        match self {
            Self::Upload => client
                .upload_conversation_avatar("room-1", upload_request(png_bytes()))
                .await
                .map(|_| ()),
            Self::Emoji => client
                .set_conversation_emoji_avatar("room-1", emoji_request("🙂", "#fff000"))
                .await
                .map(|_| ()),
            Self::Delete => client
                .delete_conversation_avatar("room-1")
                .await
                .map(|_| ()),
        }
    }
}

async fn expect_avatar_error(
    server: &TestServer,
    queue: &ReplyQueue,
    client: &Client,
    op: AvatarOp,
    response: Response,
) -> ApiError {
    let before = server.request_count();
    push_response(queue, response);
    let error = op.invoke(client).await.unwrap_err();
    assert_eq!(error.operation, op.name());
    assert_eq!(server.request_count(), before + 1);
    error
}

#[tokio::test]
async fn avatar_uploads_use_random_multipart_boundary_without_json_content_type() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &[]);

    let mut data = b"PNG-BINARY\0\r\n--".to_vec();
    data.extend_from_slice(b"----talk-api-avatar-");
    data.extend_from_slice(&[0xFF, 0x00, b'\r', b'\n']);
    let mut request = UploadAvatar::default();
    request.filename = "avatar one.png".to_owned();
    request.content_type = "IMAGE/PNG".to_owned();
    request.data = data.clone();

    push_response(&queue, Response::ocs(&avatar_ocs("room-1")));
    let uploaded = client
        .upload_conversation_avatar("room-1", request.clone())
        .await
        .unwrap();
    assert_eq!(uploaded.id, "1");
    assert_eq!(uploaded.token, "room-1");
    assert_eq!(uploaded.display_name, "Engineering");
    assert_eq!(uploaded.description, "Avatar room");
    assert_eq!(uploaded.avatar_version, "2");
    assert!(uploaded.is_custom_avatar);

    push_response(&queue, Response::ocs(&avatar_ocs("room-1")));
    client
        .upload_conversation_avatar("room-1", request)
        .await
        .unwrap();

    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    let first = &requests[0];
    assert_eq!(first.method, "POST");
    assert_eq!(
        first.target,
        "/ocs/v2.php/apps/spreed/api/v1/room/room-1/avatar?format=json"
    );
    assert_eq!(first.header("authorization"), Some(AUTH));
    assert_eq!(first.header("accept"), Some("application/json"));
    assert_eq!(first.header("ocs-apirequest"), Some("true"));
    assert!(first.header("user-agent").is_some());

    let content_types: Vec<&str> = first
        .headers
        .iter()
        .filter(|(name, _)| name == "content-type")
        .map(|(_, value)| value.as_str())
        .collect();
    assert_eq!(content_types.len(), 1);
    assert!(!content_types[0].contains("application/json"));
    let boundary = boundary_from_content_type(content_types[0]);
    assert!(boundary.starts_with("----talk-api-avatar-"));
    assert_eq!(boundary.len(), "----talk-api-avatar-".len() + 32);
    assert!(
        boundary["----talk-api-avatar-".len()..]
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit())
    );
    assert!(
        !data
            .windows(boundary.len())
            .any(|window| window == boundary.as_bytes())
    );

    let mut expected = Vec::new();
    expected.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"avatar one.png\"\r\nContent-Type: image/png\r\n\r\n"
        )
        .as_bytes(),
    );
    expected.extend_from_slice(&data);
    expected.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    assert_eq!(first.body, expected);

    let second = &requests[1];
    let second_types: Vec<&str> = second
        .headers
        .iter()
        .filter(|(name, _)| name == "content-type")
        .map(|(_, value)| value.as_str())
        .collect();
    assert_eq!(second_types.len(), 1);
    let second_boundary = boundary_from_content_type(second_types[0]);
    assert_ne!(boundary, second_boundary);
    let mut second_expected = Vec::new();
    second_expected.extend_from_slice(
        format!(
            "--{second_boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"avatar one.png\"\r\nContent-Type: image/png\r\n\r\n"
        )
        .as_bytes(),
    );
    second_expected.extend_from_slice(&data);
    second_expected.extend_from_slice(format!("\r\n--{second_boundary}--\r\n").as_bytes());
    assert_eq!(second.body, second_expected);
}

#[tokio::test]
async fn avatar_input_validation_rejects_before_network() {
    let (server, _queue) = TestServer::queued().await;
    let client = authenticated(&server, &[]);
    assert_eq!(MAX_AVATAR_BYTES, 20 * 1024 * 1024);

    for token in ["", ".", "..", "bad\nroom"] {
        assert_eq!(
            client
                .upload_conversation_avatar(token, upload_request(png_bytes()))
                .await
                .unwrap_err()
                .category,
            ErrorCategory::InvalidRequest
        );
        assert_eq!(
            client
                .set_conversation_emoji_avatar(token, emoji_request("🙂", ""))
                .await
                .unwrap_err()
                .category,
            ErrorCategory::InvalidRequest
        );
        assert_eq!(
            client
                .delete_conversation_avatar(token)
                .await
                .unwrap_err()
                .category,
            ErrorCategory::InvalidRequest
        );
    }

    let empty = client
        .upload_conversation_avatar("room-1", upload_request(Vec::new()))
        .await
        .unwrap_err();
    assert_eq!(empty.category, ErrorCategory::InvalidRequest);
    assert_eq!(empty.operation, "upload_conversation_avatar");

    let oversized = client
        .upload_conversation_avatar("room-1", upload_request(vec![0u8; MAX_AVATAR_BYTES + 1]))
        .await
        .unwrap_err();
    assert_eq!(oversized.category, ErrorCategory::InvalidRequest);
    assert_eq!(oversized.operation, "upload_conversation_avatar");

    let mut request = UploadAvatar::default();
    request.data = png_bytes();
    for content_type in [
        "",
        "image/gif",
        "image/svg+xml",
        "image/png; charset=binary",
        "text/plain",
        "image/png\r\nX-Injected: 1",
    ] {
        request.content_type = content_type.to_owned();
        let error = client
            .upload_conversation_avatar("room-1", request.clone())
            .await
            .unwrap_err();
        assert_eq!(error.category, ErrorCategory::InvalidRequest);
        assert_eq!(error.operation, "upload_conversation_avatar");
    }

    request.content_type = "image/png".to_owned();
    for filename in [
        String::new(),
        "bad\r\nname.png".to_owned(),
        "bad\"name.png".to_owned(),
        "bad\\name.png".to_owned(),
        "dir/name.png".to_owned(),
        "a".repeat(256),
    ] {
        request.filename = filename;
        let error = client
            .upload_conversation_avatar("room-1", request.clone())
            .await
            .unwrap_err();
        assert_eq!(error.category, ErrorCategory::InvalidRequest);
        assert_eq!(error.operation, "upload_conversation_avatar");
    }

    for emoji in [
        String::new(),
        "line\nbreak".to_owned(),
        "nul\0byte".to_owned(),
        "a".repeat(257),
    ] {
        let error = client
            .set_conversation_emoji_avatar("room-1", emoji_request(&emoji, "#fff000"))
            .await
            .unwrap_err();
        assert_eq!(error.category, ErrorCategory::InvalidRequest);
        assert_eq!(error.operation, "set_conversation_emoji_avatar");
    }

    for color in [
        "#", "fff", "fff00", "fff0000", "gggggg", "##fff000", "fff 00", "#fff00g", "fff00\n",
    ] {
        let error = client
            .set_conversation_emoji_avatar("room-1", emoji_request("🙂", color))
            .await
            .unwrap_err();
        assert_eq!(error.category, ErrorCategory::InvalidRequest);
        assert_eq!(error.operation, "set_conversation_emoji_avatar");
    }

    assert_eq!(server.request_count(), 0);
}

#[tokio::test]
async fn avatar_accepts_exact_20_mib_and_rejects_over_limit_without_network() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &[]);

    let mut data = vec![0u8; MAX_AVATAR_BYTES];
    data[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
    let mut request = UploadAvatar::default();
    request.data = data;
    push_response(&queue, Response::ocs(&avatar_ocs("room-1")));
    let uploaded = client
        .upload_conversation_avatar("room-1", request)
        .await
        .unwrap();
    assert_eq!(uploaded.token, "room-1");
    assert_eq!(server.request_count(), 1);

    let mut oversized_data = vec![0u8; MAX_AVATAR_BYTES + 1];
    oversized_data[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
    let oversized = client
        .upload_conversation_avatar("room-1", upload_request(oversized_data))
        .await
        .unwrap_err();
    assert_eq!(oversized.category, ErrorCategory::InvalidRequest);
    assert_eq!(oversized.operation, "upload_conversation_avatar");
    assert_eq!(server.request_count(), 1);
}

#[tokio::test]
async fn avatar_emoji_route_body_color_rules_zwj_and_delete_route() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &[]);

    push_response(&queue, Response::ocs(&avatar_ocs("room-1")));
    let conversation = client
        .set_conversation_emoji_avatar("room-1", emoji_request("🙂", "#fff000"))
        .await
        .unwrap();
    assert_eq!(conversation.avatar_version, "2");

    push_response(&queue, Response::ocs(&avatar_ocs("room-1")));
    client
        .set_conversation_emoji_avatar("room-1", emoji_request("👨‍👩‍👧‍👦", "AbCdEf"))
        .await
        .unwrap();

    push_response(&queue, Response::ocs(&avatar_ocs("room-1")));
    client
        .set_conversation_emoji_avatar("room-1", emoji_request("👍", ""))
        .await
        .unwrap();

    push_response(&queue, Response::ocs(&avatar_ocs("room-1")));
    client.delete_conversation_avatar("room-1").await.unwrap();

    push_response(&queue, Response::ocs(&avatar_ocs("café/room")));
    client
        .delete_conversation_avatar("café/room")
        .await
        .unwrap();

    let requests = server.requests();
    assert_eq!(requests.len(), 5);

    let emoji_request = &requests[0];
    assert_eq!(emoji_request.method, "POST");
    assert_eq!(
        emoji_request.target,
        "/ocs/v2.php/apps/spreed/api/v1/room/room-1/avatar/emoji?format=json"
    );
    assert_eq!(emoji_request.header("authorization"), Some(AUTH));
    assert_eq!(emoji_request.header("accept"), Some("application/json"));
    assert_eq!(
        emoji_request.header("content-type"),
        Some("application/json")
    );
    assert_eq!(
        emoji_request.body_text(),
        "{\"emoji\":\"🙂\",\"color\":\"fff000\"}"
    );

    let zwj = &requests[1];
    let zwj_json = zwj.json();
    assert_eq!(zwj_json["emoji"], "👨‍👩‍👧‍👦");
    assert_eq!(zwj_json["color"], "AbCdEf");

    let no_color = &requests[2];
    assert_eq!(no_color.body_text(), "{\"emoji\":\"👍\"}");
    let no_color_json = no_color.json();
    assert!(no_color_json.as_object().unwrap().get("color").is_none());

    let delete = &requests[3];
    assert_eq!(delete.method, "DELETE");
    assert_eq!(
        delete.target,
        "/ocs/v2.php/apps/spreed/api/v1/room/room-1/avatar?format=json"
    );
    assert_eq!(delete.header("authorization"), Some(AUTH));
    assert_eq!(delete.header("content-type"), Some("application/json"));
    assert!(delete.body.is_empty());

    let encoded = &requests[4];
    assert_eq!(encoded.method, "DELETE");
    assert_eq!(
        encoded.target,
        "/ocs/v2.php/apps/spreed/api/v1/room/caf%C3%A9%2Froom/avatar?format=json"
    );
}

#[tokio::test]
async fn avatar_responses_require_strict_token_identity_and_report_errors_without_replay() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &[]);

    for op in ALL_AVATAR_OPS {
        let error = expect_avatar_error(
            &server,
            &queue,
            &client,
            op,
            Response::ocs(&avatar_ocs("other-room")),
        )
        .await;
        assert_eq!(error.category, ErrorCategory::ParseError);
        assert!(error.message.contains("token"));
    }

    for op in ALL_AVATAR_OPS {
        let error = expect_avatar_error(
            &server,
            &queue,
            &client,
            op,
            Response::json(200, "not-json"),
        )
        .await;
        assert_eq!(error.category, ErrorCategory::ParseError);
    }

    for op in ALL_AVATAR_OPS {
        for (status, category) in [
            (401, ErrorCategory::AuthenticationFailed),
            (403, ErrorCategory::AuthorizationFailed),
            (404, ErrorCategory::InvalidRequest),
            (500, ErrorCategory::ServerError),
        ] {
            let error = expect_avatar_error(
                &server,
                &queue,
                &client,
                op,
                Response::text(status, "denied"),
            )
            .await;
            assert_eq!(error.category, category);
            assert_eq!(error.http_status, Some(status));
            assert!(!error.retryable);
        }

        let redirect = Response::new(302).header("Location", "https://elsewhere.invalid/");
        let error = expect_avatar_error(&server, &queue, &client, op, redirect).await;
        assert_eq!(error.category, ErrorCategory::ProtocolError);
        assert_eq!(error.http_status, Some(302));

        let error = expect_avatar_error(
            &server,
            &queue,
            &client,
            op,
            Response::ocs_failure(200, 403, "Forbidden"),
        )
        .await;
        assert_eq!(error.category, ErrorCategory::ProtocolError);
        assert_eq!(error.ocs_status, Some(403));
        assert!(!error.retryable);
    }

    for op in ALL_AVATAR_OPS {
        let before = server.request_count();
        push_reply(&queue, Reply::Drop);
        let error = op.invoke(&client).await.unwrap_err();
        assert_eq!(error.category, ErrorCategory::Network);
        assert_eq!(error.operation, op.name());
        assert!(!error.retryable);
        assert_eq!(server.request_count(), before + 1);
    }

    let before = server.request_count();
    let mut oversized = Response::new(200)
        .header("Content-Type", "application/json")
        .declared_length(MAX_WRITE_RESPONSE_BYTES as u64 + 1);
    oversized.body = b"{}".to_vec();
    push_response(&queue, oversized);
    let error = client
        .upload_conversation_avatar("room-1", upload_request(png_bytes()))
        .await
        .unwrap_err();
    assert_eq!(error.category, ErrorCategory::ParseError);
    assert!(error.message.contains("size limit"));
    assert_eq!(server.request_count(), before + 1);
}

#[tokio::test]
async fn avatar_requires_session_and_cancels_or_retires_stale_generation() {
    let (server, queue) = TestServer::queued().await;
    let client = Client::new(Installation::parse(&server.base_url()).unwrap()).unwrap();
    for op in ALL_AVATAR_OPS {
        let error = op.invoke(&client).await.unwrap_err();
        assert_eq!(error.category, ErrorCategory::InvalidRequest);
        assert_eq!(error.operation, op.name());
    }
    assert_eq!(server.request_count(), 0);

    client
        .set_session(session_with_features(&server.base_url(), &[]))
        .unwrap();
    let (started_tx, started_rx) = oneshot::channel();
    let disconnected = Arc::new(AtomicBool::new(false));
    push_reply(
        &queue,
        Reply::hold(
            Response::ocs(&avatar_ocs("room-1")),
            Some(started_tx),
            Arc::clone(&disconnected),
        ),
    );
    let mut future =
        Box::pin(client.upload_conversation_avatar("room-1", upload_request(png_bytes())));
    tokio::select! {
        _ = &mut future => panic!("held upload completed unexpectedly"),
        started = started_rx => started.expect("upload started"),
    }
    drop(future);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while !disconnected.load(Ordering::SeqCst) && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(disconnected.load(Ordering::SeqCst));
    assert_eq!(server.request_count(), 1);

    push_response(&queue, Response::ocs(&avatar_ocs("room-1")));
    client
        .upload_conversation_avatar("room-1", upload_request(png_bytes()))
        .await
        .unwrap();
    assert_eq!(server.request_count(), 2);

    let (started_tx, started_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    let disconnected = Arc::new(AtomicBool::new(false));
    push_reply(
        &queue,
        Reply::Hold {
            response: Response::ocs(&avatar_ocs("room-1")),
            started: Some(started_tx),
            release: Some(release_rx),
            disconnected,
        },
    );
    let mut future =
        Box::pin(client.upload_conversation_avatar("room-1", upload_request(png_bytes())));
    tokio::select! {
        _ = &mut future => panic!("held upload completed unexpectedly"),
        started = started_rx => started.expect("upload started"),
    }
    let replacement = session_with_credentials(&server.base_url(), "bob", "secret2", &[]);
    client.set_session(replacement).unwrap();
    release_tx.send(()).unwrap();
    let error = future.await.unwrap_err();
    assert_eq!(error.category, ErrorCategory::Cancelled);
    assert_eq!(error.operation, "upload_conversation_avatar");
    assert_eq!(server.request_count(), 3);

    push_response(&queue, Response::ocs(&avatar_ocs("room-1")));
    client
        .upload_conversation_avatar("room-1", upload_request(png_bytes()))
        .await
        .unwrap();
    assert_eq!(server.request_count(), 4);
    let requests = server.requests();
    assert_eq!(
        requests[3].header("authorization"),
        Some("Basic Ym9iOnNlY3JldDI=")
    );
}
