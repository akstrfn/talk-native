use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use crate::common::{AUTH, authenticated, session_with_features};
use crate::support::{Reply, Response, TestServer, push_reply, push_response};
use talk_api::{AccountSession, Client, Credentials, ErrorCategory, Installation};
use tokio::sync::oneshot;

#[tokio::test]
async fn reminder_routes_timestamp_body_and_errors() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &[]).await;

    let mut created = Response::ocs("{}");
    created.status = 201;
    push_response(&queue, created);
    client
        .set_message_reminder("alpha", "21", 1_900_000_000)
        .await
        .unwrap();
    assert_eq!(server.request_count(), 1);
    let request = server.requests().last().unwrap().clone();
    assert_eq!(request.method, "POST");
    assert_eq!(
        request.target,
        "/ocs/v2.php/apps/spreed/api/v1/chat/alpha/21/reminder?format=json"
    );
    assert_eq!(request.body_text(), r#"{"timestamp":1900000000}"#);
    assert_eq!(request.header("authorization"), Some(AUTH));

    push_response(&queue, Response::new(204));
    client.set_message_reminder("alpha", "21", 0).await.unwrap();
    let request = server.requests().last().unwrap().clone();
    assert_eq!(request.method, "DELETE");
    assert_eq!(
        request.target,
        "/ocs/v2.php/apps/spreed/api/v1/chat/alpha/21/reminder?format=json"
    );
    assert!(request.body.is_empty());

    push_response(&queue, Response::new(200));
    client.set_message_reminder("alpha", "21", 0).await.unwrap();
    push_response(&queue, Response::ocs("{}"));
    client
        .set_message_reminder("alpha", "21", 1_900_000_000)
        .await
        .unwrap();

    push_response(&queue, Response::text(404, "not found"));
    let error = client
        .set_message_reminder("alpha", "21", 1_900_000_000)
        .await
        .unwrap_err();
    assert_eq!(error.category, ErrorCategory::InvalidRequest);
    assert_eq!(error.http_status, Some(404));

    push_response(&queue, Response::ocs_failure(200, 403, "Forbidden"));
    let error = client
        .set_message_reminder("alpha", "21", 1_900_000_000)
        .await
        .unwrap_err();
    assert_eq!(error.category, ErrorCategory::ProtocolError);
    assert_eq!(error.ocs_status, Some(403));

    push_response(&queue, Response::text(500, "boom"));
    let before = server.request_count();
    let error = client
        .set_message_reminder("alpha", "21", 1_900_000_000)
        .await
        .unwrap_err();
    assert_eq!(error.category, ErrorCategory::ServerError);
    assert!(!error.retryable);
    assert_eq!(server.request_count(), before + 1);

    push_reply(&queue, Reply::Drop);
    let before = server.request_count();
    let error = client
        .set_message_reminder("alpha", "21", 0)
        .await
        .unwrap_err();
    assert_eq!(error.category, ErrorCategory::Network);
    assert!(!error.retryable);
    assert_eq!(server.request_count(), before + 1);

    let before = server.request_count();
    for (token, id, timestamp) in [
        ("", "21", 1),
        ("alpha", "", 1),
        ("alpha", "0", 1),
        ("alpha", "01", 1),
        ("alpha", "../21", 0),
        ("alpha", "21", -1),
    ] {
        let error = client
            .set_message_reminder(token, id, timestamp)
            .await
            .unwrap_err();
        assert_eq!(error.category, ErrorCategory::InvalidRequest);
    }
    assert_eq!(server.request_count(), before);
}

#[tokio::test]
async fn edit_message_unwraps_event_routes_and_rejects_mismatch() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &[]).await;

    push_response(
        &queue,
        Response::ocs(
            r#"{"id":53,"systemMessage":"message_edited","message":"Edited","parent":{"id":42,"message":"Updated","actorId":"alice","lastEditTimestamp":1700000000}}"#,
        ),
    );
    let edited = client
        .edit_message("room-1", "42", "Updated")
        .await
        .unwrap();
    assert_eq!(edited.id, "42");
    assert_eq!(edited.conversation_token, "room-1");
    assert_eq!(edited.text, "Updated");
    assert_eq!(edited.author_id, "alice");
    assert_eq!(edited.last_edited_timestamp, Some(1_700_000_000));
    assert!(!edited.system_message);

    let request = server.requests().last().unwrap().clone();
    assert_eq!(request.method, "PUT");
    assert_eq!(
        request.target,
        "/ocs/v2.php/apps/spreed/api/v1/chat/room-1/42?format=json"
    );
    assert_eq!(request.body_text(), r#"{"message":"Updated"}"#);
    assert_eq!(request.header("authorization"), Some(AUTH));
    assert_eq!(server.request_count(), 1);

    let text = "say \"hi\"\nnext";
    push_response(
        &queue,
        Response::ocs(r#"{"id":"42","message":"say \"hi\"\nnext"}"#),
    );
    let edited = client.edit_message("room-1", "42", text).await.unwrap();
    assert_eq!(edited.text, text);
    let request = server.requests().last().unwrap().clone();
    assert!(request.body_text().contains(r#"\"hi\""#));
    assert!(request.body_text().contains(r#"\n"#));
    assert_eq!(request.json()["message"], text);

    push_response(
        &queue,
        Response::ocs(r#"{"id":53,"systemMessage":"message_edited","message":"Edited"}"#),
    );
    let error = client
        .edit_message("room-1", "42", "Updated")
        .await
        .unwrap_err();
    assert_eq!(error.category, ErrorCategory::ParseError);

    push_response(
        &queue,
        Response::ocs(r#"{"id":"44","message":"Wrong row"}"#),
    );
    let error = client
        .edit_message("room-1", "42", "Updated")
        .await
        .unwrap_err();
    assert_eq!(error.category, ErrorCategory::ParseError);

    push_response(
        &queue,
        Response::ocs(r#"{"id":"42","conversationToken":"other","message":"x"}"#),
    );
    let error = client
        .edit_message("room-1", "42", "Updated")
        .await
        .unwrap_err();
    assert_eq!(error.category, ErrorCategory::ParseError);

    push_response(
        &queue,
        Response::ocs(
            r#"{"id":53,"systemMessage":"message_edited","parent":{"id":"42","conversationToken":"other","message":"x"}}"#,
        ),
    );
    let error = client
        .edit_message("room-1", "42", "Updated")
        .await
        .unwrap_err();
    assert_eq!(error.category, ErrorCategory::ParseError);

    push_response(&queue, Response::text(500, "boom"));
    let before = server.request_count();
    let error = client
        .edit_message("room-1", "42", "Updated")
        .await
        .unwrap_err();
    assert_eq!(error.category, ErrorCategory::ServerError);
    assert!(!error.retryable);
    assert_eq!(server.request_count(), before + 1);

    push_response(&queue, Response::text(403, "denied"));
    let error = client
        .edit_message("room-1", "42", "Updated")
        .await
        .unwrap_err();
    assert_eq!(error.category, ErrorCategory::AuthorizationFailed);
    assert!(!error.retryable);

    push_reply(&queue, Reply::Drop);
    let before = server.request_count();
    let error = client
        .edit_message("room-1", "42", "Updated")
        .await
        .unwrap_err();
    assert_eq!(error.category, ErrorCategory::Network);
    assert!(!error.retryable);
    assert_eq!(server.request_count(), before + 1);

    let before = server.request_count();
    for (token, id, body) in [
        ("", "42", "text"),
        ("room-1", "", "text"),
        ("room-1", "42", ""),
        ("room-1", "0", "text"),
        ("room-1", "01", "text"),
        ("room-1", "../42", "text"),
    ] {
        let error = client.edit_message(token, id, body).await.unwrap_err();
        assert_eq!(error.category, ErrorCategory::InvalidRequest);
    }
    assert_eq!(server.request_count(), before);
}

#[tokio::test]
async fn delete_message_returns_event_row_and_never_replays() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &[]).await;

    push_response(
        &queue,
        Response::ocs(r#"{"id":14,"systemMessage":"message_deleted","parent":{"id":12}}"#),
    );
    let event = client.delete_message("room-1", "12").await.unwrap();
    assert_eq!(event.id, "14");
    assert_eq!(event.conversation_token, "room-1");
    assert_eq!(event.system_message_type, "message_deleted");
    assert!(event.system_message);
    assert_eq!(event.parent.as_ref().unwrap().id, "12");
    let request = server.requests().last().unwrap().clone();
    assert_eq!(request.method, "DELETE");
    assert_eq!(
        request.target,
        "/ocs/v2.php/apps/spreed/api/v1/chat/room-1/12?format=json"
    );
    assert!(request.body.is_empty());
    assert_eq!(server.request_count(), 1);

    for body in [
        r#"{"id":12,"message":"unchanged"}"#,
        r#"{"id":14,"systemMessage":"message_deleted"}"#,
        r#"{"id":14,"systemMessage":"message_deleted","parent":{"id":13}}"#,
        r#"{"id":14,"systemMessage":"message_deleted","parent":{"id":12,"roomToken":"other"}}"#,
        r#"{"id":13,"messageType":"comment_deleted"}"#,
    ] {
        push_response(&queue, Response::ocs(body));
        let error = client.delete_message("room-1", "12").await.unwrap_err();
        assert_eq!(error.category, ErrorCategory::ParseError);
        assert!(!error.retryable);
    }
    push_response(
        &queue,
        Response::ocs(r#"{"id":12,"messageType":"comment_deleted"}"#),
    );
    assert!(client.delete_message("room-1", "12").await.unwrap().deleted);

    push_response(
        &queue,
        Response::ocs(r#"{"id":14,"conversationToken":"other","message":"x"}"#),
    );
    let error = client.delete_message("room-1", "12").await.unwrap_err();
    assert_eq!(error.category, ErrorCategory::ParseError);

    push_response(&queue, Response::ocs("null"));
    let error = client.delete_message("room-1", "12").await.unwrap_err();
    assert_eq!(error.category, ErrorCategory::ParseError);

    push_response(&queue, Response::text(500, "boom"));
    let before = server.request_count();
    let error = client.delete_message("room-1", "12").await.unwrap_err();
    assert_eq!(error.category, ErrorCategory::ServerError);
    assert!(!error.retryable);
    assert_eq!(server.request_count(), before + 1);

    push_reply(&queue, Reply::Drop);
    let before = server.request_count();
    let error = client.delete_message("room-1", "12").await.unwrap_err();
    assert_eq!(error.category, ErrorCategory::Network);
    assert!(!error.retryable);
    assert_eq!(server.request_count(), before + 1);

    let before = server.request_count();
    for (token, id) in [
        ("", "12"),
        ("room-1", ""),
        ("room-1", "0"),
        ("room-1", "01"),
        ("room-1", "../12"),
    ] {
        let error = client.delete_message(token, id).await.unwrap_err();
        assert_eq!(error.category, ErrorCategory::InvalidRequest);
    }
    assert_eq!(server.request_count(), before);
}

#[tokio::test]
async fn mark_unread_is_tolerant_of_404_and_gated_by_chat_unread() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &["chat-unread"]).await;

    push_response(&queue, Response::new(204));
    client.mark_conversation_unread("room-1").await.unwrap();
    let request = server.requests().last().unwrap().clone();
    assert_eq!(request.method, "DELETE");
    assert_eq!(
        request.target,
        "/ocs/v2.php/apps/spreed/api/v1/chat/room-1/read?format=json"
    );
    assert!(request.body.is_empty());
    assert_eq!(request.header("authorization"), Some(AUTH));

    push_response(&queue, Response::new(404));
    client.mark_conversation_unread("room-1").await.unwrap();
    push_response(&queue, Response::ocs_failure(200, 404, "Not found"));
    client.mark_conversation_unread("room-1").await.unwrap();
    push_response(&queue, Response::new(200));
    client.mark_conversation_unread("room-1").await.unwrap();
    push_response(&queue, Response::ocs("{}"));
    client.mark_conversation_unread("room-1").await.unwrap();

    push_response(&queue, Response::ocs_failure(200, 403, "Forbidden"));
    let error = client.mark_conversation_unread("room-1").await.unwrap_err();
    assert_eq!(error.category, ErrorCategory::ProtocolError);
    assert_eq!(error.ocs_status, Some(403));

    push_response(&queue, Response::json(200, r#"{"unexpected":true}"#));
    let error = client.mark_conversation_unread("room-1").await.unwrap_err();
    assert_eq!(error.category, ErrorCategory::ParseError);

    push_response(&queue, Response::text(500, "boom"));
    let before = server.request_count();
    let error = client.mark_conversation_unread("room-1").await.unwrap_err();
    assert_eq!(error.category, ErrorCategory::ServerError);
    assert!(!error.retryable);
    assert_eq!(server.request_count(), before + 1);

    push_reply(&queue, Reply::Drop);
    let before = server.request_count();
    let error = client.mark_conversation_unread("room-1").await.unwrap_err();
    assert_eq!(error.category, ErrorCategory::Network);
    assert!(!error.retryable);
    assert_eq!(server.request_count(), before + 1);

    client
        .set_session(session_with_features(&server, &["favorites"]))
        .unwrap();
    let before = server.request_count();
    let error = client.mark_conversation_unread("room-1").await.unwrap_err();
    assert_eq!(error.category, ErrorCategory::UnsupportedFeature);
    assert_eq!(error.operation, "mark_conversation_unread");
    assert_eq!(server.request_count(), before);

    // Capability preflight loads and caches the feature when absent.
    client
        .set_session(session_with_features(&server, &[]))
        .unwrap();
    push_response(
        &queue,
        Response::ocs(r#"{"capabilities":{"spreed":{"features":["chat-unread"]}}}"#),
    );
    push_response(&queue, Response::new(204));
    let before = server.request_count();
    client.mark_conversation_unread("room-1").await.unwrap();
    assert_eq!(server.request_count(), before + 2);
    let requests = server.requests();
    assert!(
        requests[requests.len() - 2]
            .target
            .starts_with("/ocs/v2.php/cloud/capabilities?")
    );
    assert!(
        requests[requests.len() - 1]
            .target
            .ends_with("/read?format=json")
    );
    assert!(
        client
            .cached_capabilities()
            .unwrap()
            .supports("chat-unread")
    );

    let before = server.request_count();
    for token in ["", ".", "..", "bad\nroom"] {
        let error = client.mark_conversation_unread(token).await.unwrap_err();
        assert_eq!(error.category, ErrorCategory::InvalidRequest);
    }
    assert_eq!(server.request_count(), before);
}

#[tokio::test]
async fn favorite_routes_methods_body_and_feature_gate() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &["favorites"]).await;

    push_response(&queue, Response::ocs("{}"));
    client.set_favorite("room-1", true).await.unwrap();
    let request = server.requests().last().unwrap().clone();
    assert_eq!(request.method, "POST");
    assert_eq!(
        request.target,
        "/ocs/v2.php/apps/spreed/api/v4/room/room-1/favorite?format=json"
    );
    assert_eq!(request.body_text(), "{}");
    assert_eq!(request.header("authorization"), Some(AUTH));

    push_response(&queue, Response::ocs("{}"));
    client.set_favorite("room-1", false).await.unwrap();
    let request = server.requests().last().unwrap().clone();
    assert_eq!(request.method, "DELETE");
    assert_eq!(
        request.target,
        "/ocs/v2.php/apps/spreed/api/v4/room/room-1/favorite?format=json"
    );
    assert_eq!(request.body_text(), "{}");

    push_response(&queue, Response::new(204));
    client.set_favorite("room-1", false).await.unwrap();
    push_response(&queue, Response::new(200));
    client.set_favorite("room-1", true).await.unwrap();

    push_response(&queue, Response::text(404, "missing"));
    let error = client.set_favorite("room-1", true).await.unwrap_err();
    assert_eq!(error.category, ErrorCategory::InvalidRequest);
    assert_eq!(error.http_status, Some(404));

    push_response(&queue, Response::ocs_failure(200, 404, "Not found"));
    let error = client.set_favorite("room-1", true).await.unwrap_err();
    assert_eq!(error.category, ErrorCategory::ProtocolError);
    assert_eq!(error.ocs_status, Some(404));

    push_response(&queue, Response::ocs_failure(200, 403, "Forbidden"));
    let error = client.set_favorite("room-1", true).await.unwrap_err();
    assert_eq!(error.category, ErrorCategory::ProtocolError);

    push_response(&queue, Response::json(200, r#"{"unexpected":true}"#));
    let error = client.set_favorite("room-1", true).await.unwrap_err();
    assert_eq!(error.category, ErrorCategory::ParseError);

    push_response(&queue, Response::text(500, "boom"));
    let before = server.request_count();
    let error = client.set_favorite("room-1", true).await.unwrap_err();
    assert_eq!(error.category, ErrorCategory::ServerError);
    assert!(!error.retryable);
    assert_eq!(server.request_count(), before + 1);

    push_reply(&queue, Reply::Drop);
    let before = server.request_count();
    let error = client.set_favorite("room-1", false).await.unwrap_err();
    assert_eq!(error.category, ErrorCategory::Network);
    assert!(!error.retryable);
    assert_eq!(server.request_count(), before + 1);

    client
        .set_session(session_with_features(&server, &["chat-unread"]))
        .unwrap();
    let before = server.request_count();
    let error = client.set_favorite("room-1", true).await.unwrap_err();
    assert_eq!(error.category, ErrorCategory::UnsupportedFeature);
    assert_eq!(error.operation, "set_favorite");
    assert_eq!(server.request_count(), before);

    let before = server.request_count();
    for token in ["", ".", "..", "bad\nroom"] {
        let error = client.set_favorite(token, true).await.unwrap_err();
        assert_eq!(error.category, ErrorCategory::InvalidRequest);
    }
    assert_eq!(server.request_count(), before);
}

#[tokio::test]
async fn feature_preflight_session_change_cancels_and_isolates() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &[]).await;
    let (started_tx, started_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    let disconnected = Arc::new(AtomicBool::new(false));
    push_reply(
        &queue,
        Reply::Hold {
            response: Response::ocs(r#"{"capabilities":{"spreed":{"features":["favorites"]}}}"#),
            started: Some(started_tx),
            release: Some(release_rx),
            disconnected,
        },
    );
    let mut future = Box::pin(client.set_favorite("room-1", true));
    tokio::select! {
        _ = &mut future => panic!("held capability fetch completed unexpectedly"),
        started = started_rx => started.expect("hold signal"),
    }
    assert_eq!(server.request_count(), 1);
    assert!(
        server.requests()[0]
            .target
            .starts_with("/ocs/v2.php/cloud/capabilities?")
    );

    client
        .set_session(session_with_features(&server, &["chat-v2"]))
        .unwrap();
    release_tx.send(()).unwrap();
    let error = future.await.unwrap_err();
    assert_eq!(error.category, ErrorCategory::Cancelled);
    assert_eq!(error.operation, "set_favorite");
    assert_eq!(server.request_count(), 1);
    let cached = client.cached_capabilities().unwrap();
    assert!(cached.supports("chat-v2"));
    assert!(!cached.supports("favorites"));
}

#[tokio::test]
async fn conversation_url_encodes_token_and_stays_in_installation() {
    let (server, _queue) = TestServer::queued().await;
    let base = server.base_url();
    let client = Client::new(Installation::parse(&base).unwrap()).unwrap();
    assert_eq!(client.conversation_url("room token"), None);
    client
        .set_session(session_with_features(&server, &[]))
        .unwrap();

    let expected_room = format!("{base}/index.php/call/room%20token");
    assert_eq!(
        client.conversation_url("room token").as_deref(),
        Some(expected_room.as_str())
    );
    let expected_unicode = format!("{base}/index.php/call/caf%C3%A9%2F%F0%9F%99%82%20%26x");
    assert_eq!(
        client.conversation_url("café/🙂 &x").as_deref(),
        Some(expected_unicode.as_str())
    );
    let injected = client.conversation_url("https://evil.test/x").unwrap();
    assert!(injected.starts_with(&format!("{base}/index.php/call/")));
    assert!(injected.contains("https%3A%2F%2Fevil.test%2Fx"));
    let parsed = url::Url::parse(&injected).unwrap();
    assert_eq!(parsed.host_str(), Some("127.0.0.1"));
    assert_eq!(parsed.port(), Some(server.addr.port()));

    for invalid in [
        "".to_owned(),
        ".".to_owned(),
        "..".to_owned(),
        "bad\ntoken".to_owned(),
        "x".repeat(256),
    ] {
        assert_eq!(client.conversation_url(&invalid), None);
    }

    let nested_base = server.base_url_with_path("nextcloud");
    let nested = Client::new(Installation::parse(&nested_base).unwrap()).unwrap();
    nested
        .set_session(AccountSession::new(
            nested_base.clone(),
            Credentials::new("alice", "secret"),
            "Alice",
            "alice",
        ))
        .unwrap();
    let expected_nested = format!("{nested_base}/index.php/call/room-1");
    assert_eq!(
        nested.conversation_url("room-1").as_deref(),
        Some(expected_nested.as_str())
    );
    nested.clear_session();
    assert_eq!(nested.conversation_url("room-1"), None);
}
