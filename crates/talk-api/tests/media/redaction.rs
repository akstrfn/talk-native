use crate::support::{assert_debug_redacted, assert_error_redacted};

use crate::common::{authenticated, png_bytes, upload_request};
use crate::support::{Response, TestServer, push_response};
use talk_api::{EmojiAvatar, UploadAvatar};

#[tokio::test]
async fn debug_redacts_media_requests_and_signaling_models() {
    let mut upload = UploadAvatar::default();
    upload.filename = "SENTINEL_FILENAME".to_owned();
    upload.content_type = "SENTINEL_CONTENT_TYPE".to_owned();
    upload.data = b"SENTINEL_AVATAR_DATA".to_vec();
    assert_debug_redacted("UploadAvatar", &upload, &["SENTINEL"], "UploadAvatar");

    let mut emoji = EmojiAvatar::default();
    emoji.emoji = "SENTINEL_EMOJI".to_owned();
    emoji.color = "SENTINEL_COLOR".to_owned();
    assert_debug_redacted("EmojiAvatar", &emoji, &["SENTINEL"], "EmojiAvatar");

    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &[]);

    push_response(
        &queue,
        Response::ocs(
            r#"{
                "signalingMode":"SENTINEL_MODE",
                "userId":"SENTINEL_USER",
                "hideWarning":true,
                "server":"wss://SENTINEL.example/ws",
                "ticket":"SENTINEL_TICKET",
                "stunservers":["stun:SENTINEL.example:3478"],
                "turnservers":[{"urls":["turn:SENTINEL.example:3478"],"username":"SENTINEL_TURN_USER","credential":"SENTINEL_TURN_CREDENTIAL"}],
                "sipDialinInfo":"+1555 SENTINEL_PHONE",
                "helloAuthParams":{"2.0":{"token":"SENTINEL_HELLO_TOKEN"}}
            }"#,
        ),
    );
    let signaling = client
        .fetch_signaling_settings("SENTINEL_ROOM")
        .await
        .unwrap();
    assert_eq!(signaling.ticket, "SENTINEL_TICKET");
    assert_eq!(signaling.server, "wss://SENTINEL.example/ws");
    assert_eq!(
        signaling.turn_servers[0].credential,
        "SENTINEL_TURN_CREDENTIAL"
    );
    assert_eq!(
        signaling.hello_auth_params[0]
            .parameters
            .get("token")
            .map(String::as_str),
        Some("SENTINEL_HELLO_TOKEN")
    );
    let signaling_sentinels = [
        "SENTINEL",
        "wss://",
        "stun:",
        "turn:",
        "127.0.0.1",
        "http://",
        "+1555",
    ];
    assert_debug_redacted(
        "SignalingSettings",
        &signaling,
        &signaling_sentinels,
        "SignalingSettings",
    );
    assert_debug_redacted(
        "SignalingTurnServer",
        &signaling.turn_servers[0],
        &signaling_sentinels,
        "SignalingTurnServer",
    );
    assert_debug_redacted(
        "SignalingHelloAuthParameter",
        &signaling.hello_auth_params[0],
        &signaling_sentinels,
        "SignalingHelloAuthParameter",
    );

    let mut request = upload_request(png_bytes());
    request.filename = "SENTINEL_AVATAR_FILE.png".to_owned();
    push_response(
        &queue,
        Response::ocs(
            r#"{
                "id":"SENTINEL_ROOM_ID",
                "token":"SENTINEL_ROOM",
                "displayName":"SENTINEL_ROOM_NAME",
                "description":"SENTINEL_ROOM_DESCRIPTION",
                "avatarVersion":"SENTINEL_AVATAR_VERSION",
                "isCustomAvatar":true
            }"#,
        ),
    );
    let conversation = client
        .upload_conversation_avatar("SENTINEL_ROOM", request)
        .await
        .unwrap();
    assert_eq!(conversation.token, "SENTINEL_ROOM");
    assert_eq!(conversation.display_name, "SENTINEL_ROOM_NAME");
    assert_debug_redacted(
        "avatar Conversation",
        &conversation,
        &["SENTINEL"],
        "Conversation",
    );
}

#[tokio::test]
async fn debug_redacts_media_errors() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &[]);
    let sentinels = ["SENTINEL", "127.0.0.1", "http://"];

    push_response(&queue, Response::text(401, "SENTINEL_BODY"));
    let error = client.fetch_file_preview("42").await.unwrap_err();
    assert_error_redacted("preview HTTP 401", &error, &sentinels);

    let mut bad_magic = Response::new(200).header("Content-Type", "image/png");
    bad_magic.body = b"SENTINEL_NOT_A_PNG".to_vec();
    push_response(&queue, bad_magic);
    let error = client.fetch_file_preview("42").await.unwrap_err();
    assert_error_redacted("preview magic mismatch", &error, &sentinels);

    push_response(
        &queue,
        Response::ocs(r#"{"server":"javascript:SENTINEL_SERVER"}"#),
    );
    let error = client.fetch_signaling_settings("room-1").await.unwrap_err();
    assert_error_redacted("signaling malformed server", &error, &sentinels);

    push_response(
        &queue,
        Response::ocs_failure(200, 403, "SENTINEL_OCS_MESSAGE"),
    );
    let error = client.fetch_signaling_settings("room-1").await.unwrap_err();
    assert_error_redacted("signaling OCS failure", &error, &sentinels);

    push_response(
        &queue,
        Response::ocs(
            r#"{"id":"1","token":"SENTINEL_OTHER","displayName":"SENTINEL_NAME","avatarVersion":"2","isCustomAvatar":true}"#,
        ),
    );
    let error = client
        .upload_conversation_avatar("SENTINEL_ROOM", upload_request(png_bytes()))
        .await
        .unwrap_err();
    assert_error_redacted(
        "avatar token mismatch",
        &error,
        &["SENTINEL", "127.0.0.1", "http://"],
    );

    push_response(&queue, Response::json(200, "SENTINEL_NOT_JSON"));
    let error = client
        .set_conversation_emoji_avatar("room-1", crate::common::emoji_request("🙂", ""))
        .await
        .unwrap_err();
    assert_error_redacted("avatar malformed JSON", &error, &sentinels);
}
