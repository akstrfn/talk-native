use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use crate::common::{
    AUTH, authenticated, conflict_ocs, join_conversation, session_with_features, v2_conflict_ocs,
};
use crate::support::{Reply, Response, TestServer, push_reply, push_response};
use talk_api::{Client, ClientOptions, ErrorCategory, Installation, MAX_WRITE_RESPONSE_BYTES};

#[tokio::test]
async fn join_conversation_payloads_conflict_parsing_and_validation() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &[]).await;

    let long_token = "x".repeat(256);
    for token in ["", ".", "..", "bad\nroom", long_token.as_str()] {
        let error = client
            .join_conversation(token, join_conversation("", false))
            .await
            .unwrap_err();
        assert_eq!(error.category, ErrorCategory::InvalidRequest);
        assert_eq!(error.operation, "join_conversation");
    }
    assert_eq!(server.request_count(), 0);

    push_response(
        &queue,
        Response::ocs(r#"{"id":"1","token":"room-1","displayName":"Room"}"#),
    );
    let result = client
        .join_conversation("room-1", join_conversation("", false))
        .await
        .unwrap();
    assert!(result.joined());
    assert!(!result.has_conflict());
    assert!(result.conflict.is_none());
    assert_eq!(result.conversation.unwrap().token, "room-1");
    let request = server.requests().last().unwrap().clone();
    assert_eq!(request.method, "POST");
    assert_eq!(
        request.target,
        "/ocs/v2.php/apps/spreed/api/v4/room/room-1/participants/active?format=json"
    );
    assert_eq!(request.body_text(), r#"{"force":false}"#);
    assert_eq!(request.header("authorization"), Some(AUTH));

    push_response(
        &queue,
        Response::ocs(r#"{"id":"1","token":"room-1","displayName":"Room"}"#),
    );
    client
        .join_conversation("room-1", join_conversation("join-pass", true))
        .await
        .unwrap();
    assert_eq!(
        server.requests().last().unwrap().body_text(),
        r#"{"password":"join-pass","force":true}"#
    );

    push_response(
        &queue,
        Response::ocs(r#"{"id":"1","token":"room-1","displayName":"Room"}"#),
    );
    client
        .join_conversation("room-1", join_conversation("", false))
        .await
        .unwrap();
    assert_eq!(
        server.requests().last().unwrap().body_text(),
        r#"{"force":false}"#
    );

    push_response(
        &queue,
        conflict_ocs(r#"{"sessionId":"sess-2","inCallFlags":5,"lastPing":1700000100}"#),
    );
    let result = client
        .join_conversation("room-1", join_conversation("", true))
        .await
        .unwrap();
    assert!(!result.joined());
    assert!(result.has_conflict());
    assert!(!format!("{result:?}").contains("sess-2"));
    let conflict = result.conflict.as_ref().unwrap();
    assert_eq!(conflict.session_id, "sess-2");
    assert_eq!(conflict.in_call_flags, 5);
    assert_eq!(conflict.last_ping, Some(1_700_000_100));
    assert!(!format!("{conflict:?}").contains("sess-2"));

    push_response(
        &queue,
        conflict_ocs(r#"{"sessionId":"session-1","inCall":4,"lastPing":1710000000}"#),
    );
    let result = client
        .join_conversation("room-1", join_conversation("", false))
        .await
        .unwrap();
    let conflict = result.conflict.unwrap();
    assert_eq!(conflict.session_id, "session-1");
    assert_eq!(conflict.in_call_flags, 4);

    // Real Nextcloud OCS v2 renders DataResponse(..., 409) as failure/409.
    let before = server.request_count();
    push_response(
        &queue,
        v2_conflict_ocs(r#"{"sessionId":"sess-real","inCall":4,"lastPing":1710000000}"#),
    );
    let result = client
        .join_conversation("room-1", join_conversation("", false))
        .await
        .unwrap();
    assert_eq!(server.request_count(), before + 1);
    assert!(!result.joined());
    assert!(result.has_conflict());
    assert!(!format!("{result:?}").contains("sess-real"));
    let conflict = result.conflict.as_ref().unwrap();
    assert_eq!(conflict.session_id, "sess-real");
    assert_eq!(conflict.in_call_flags, 4);
    assert_eq!(conflict.last_ping, Some(1_710_000_000));

    push_response(&queue, conflict_ocs("{}"));
    let result = client
        .join_conversation("room-1", join_conversation("", false))
        .await
        .unwrap();
    let conflict = result.conflict.unwrap();
    assert!(conflict.session_id.is_empty());
    assert_eq!(conflict.in_call_flags, 0);
    assert_eq!(conflict.last_ping, None);

    // Conflict envelopes are strictly parsed; malformed ones are errors.
    for body in ["[]", "42", "null"] {
        push_response(&queue, conflict_ocs(body));
        let error = client
            .join_conversation("room-1", join_conversation("", false))
            .await
            .unwrap_err();
        assert_eq!(error.category, ErrorCategory::ParseError, "{body}");
    }
    push_response(&queue, Response::json(409, r#"{"unexpected":true}"#));
    assert_eq!(
        client
            .join_conversation("room-1", join_conversation("", false))
            .await
            .unwrap_err()
            .category,
        ErrorCategory::ParseError
    );
    push_response(&queue, Response::new(409));
    assert_eq!(
        client
            .join_conversation("room-1", join_conversation("", false))
            .await
            .unwrap_err()
            .category,
        ErrorCategory::ParseError
    );
    push_response(&queue, Response::text(409, "<html>"));
    assert_eq!(
        client
            .join_conversation("room-1", join_conversation("", false))
            .await
            .unwrap_err()
            .category,
        ErrorCategory::ParseError
    );
    push_response(
        &queue,
        Response::ocs_failure(409, 403, "SENTINEL_FORBIDDEN"),
    );
    let error = client
        .join_conversation("room-1", join_conversation("", false))
        .await
        .unwrap_err();
    assert_eq!(error.category, ErrorCategory::ProtocolError);
    assert_eq!(error.ocs_status, Some(403));
    assert!(!format!("{error} {error:?}").contains("SENTINEL"));

    // The exact failure/409 combination is only a conflict for a 409 join
    // response whose data is an object. OCS auth denial, other status codes,
    // mixed success/failure meta, HTTP 200 failures and non-object data stay
    // ordinary errors.
    let before = server.request_count();
    push_response(
        &queue,
        Response::json(
            409,
            r#"{"ocs":{"meta":{"status":"failure","statuscode":401,"message":"SENTINEL_OCS_AUTH"},"data":{"sessionId":"SENTINEL_SESSION"}}}"#,
        ),
    );
    let error = client
        .join_conversation("room-1", join_conversation("", false))
        .await
        .unwrap_err();
    assert_eq!(server.request_count(), before + 1);
    assert_eq!(error.category, ErrorCategory::ProtocolError);
    assert_eq!(error.ocs_status, Some(401));
    assert_eq!(error.http_status, Some(409));
    assert!(!format!("{error} {error:?}").contains("SENTINEL"));

    for body in [
        r#"{"ocs":{"meta":{"status":"ok","statuscode":409,"message":"Mixed"},"data":{}}}"#,
        r#"{"ocs":{"meta":{"statuscode":409,"message":"Missing status"},"data":{}}}"#,
        r#"{"ocs":{"meta":{"status":"failure","statuscode":403,"message":"Forbidden"},"data":{}}}"#,
    ] {
        push_response(&queue, Response::json(409, body));
        let error = client
            .join_conversation("room-1", join_conversation("", false))
            .await
            .unwrap_err();
        assert_eq!(error.category, ErrorCategory::ProtocolError, "{body}");
        assert!(!format!("{error} {error:?}").contains("SENTINEL"));
    }
    for body in ["[]", "42", "null"] {
        push_response(&queue, v2_conflict_ocs(body));
        let error = client
            .join_conversation("room-1", join_conversation("", false))
            .await
            .unwrap_err();
        assert_eq!(error.category, ErrorCategory::ParseError, "{body}");
    }
    push_response(
        &queue,
        Response::json(
            409,
            r#"{"ocs":{"meta":{"status":"failure","statuscode":409,"message":"Conflict"}}}"#,
        ),
    );
    assert_eq!(
        client
            .join_conversation("room-1", join_conversation("", false))
            .await
            .unwrap_err()
            .category,
        ErrorCategory::ParseError
    );
    push_response(&queue, Response::ocs_failure(200, 409, "SENTINEL_CONFLICT"));
    let error = client
        .join_conversation("room-1", join_conversation("", false))
        .await
        .unwrap_err();
    assert_eq!(error.category, ErrorCategory::ProtocolError);
    assert_eq!(error.ocs_status, Some(409));
    assert!(!format!("{error} {error:?}").contains("SENTINEL"));
    push_response(&queue, Response::ocs_failure(200, 401, "SENTINEL_AUTH"));
    let error = client
        .join_conversation("room-1", join_conversation("", false))
        .await
        .unwrap_err();
    assert_eq!(error.category, ErrorCategory::ProtocolError);
    assert_eq!(error.ocs_status, Some(401));
    assert!(!format!("{error} {error:?}").contains("SENTINEL"));

    // Non-join endpoints never recognize the v2 failure/409 envelope as data.
    push_response(
        &queue,
        v2_conflict_ocs(r#"{"sessionId":"SENTINEL_SESSION"}"#),
    );
    let error = client.delete_conversation("room-1").await.unwrap_err();
    assert_eq!(error.category, ErrorCategory::InvalidRequest);
    assert_eq!(error.http_status, Some(409));
    assert!(!format!("{error} {error:?}").contains("SENTINEL"));

    push_response(&queue, Response::ocs_failure(200, 403, "Forbidden"));
    assert_eq!(
        client
            .join_conversation("room-1", join_conversation("", false))
            .await
            .unwrap_err()
            .category,
        ErrorCategory::ProtocolError
    );
    push_response(&queue, Response::text(500, "boom"));
    let error = client
        .join_conversation("room-1", join_conversation("", false))
        .await
        .unwrap_err();
    assert_eq!(error.category, ErrorCategory::ServerError);
    assert!(!error.retryable);
    push_response(&queue, Response::text(401, "denied"));
    let error = client
        .join_conversation("room-1", join_conversation("", false))
        .await
        .unwrap_err();
    assert_eq!(error.category, ErrorCategory::AuthenticationFailed);
    assert!(!error.retryable);
}

#[tokio::test]
async fn join_conflict_body_is_bounded_and_only_join_reads_409() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &[]).await;
    let oversized = MAX_WRITE_RESPONSE_BYTES as u64 + 1;

    let oversized_conflict =
        v2_conflict_ocs(r#"{"sessionId":"SENTINEL_BOUNDED"}"#).declared_length(oversized);
    push_response(&queue, oversized_conflict);
    let error = client
        .join_conversation("room-1", join_conversation("", false))
        .await
        .unwrap_err();
    assert_eq!(error.category, ErrorCategory::ParseError);
    assert!(error.message.contains("size limit"));
    assert!(!format!("{error} {error:?}").contains("SENTINEL"));

    // The cap also applies when the server omits Content-Length and streams a
    // body above the write-response limit.
    let mut chunked_oversized = Response::new(409);
    chunked_oversized.body = vec![b'x'; MAX_WRITE_RESPONSE_BYTES + 1];
    chunked_oversized.omit_length = true;
    push_response(&queue, chunked_oversized);
    let error = client
        .join_conversation("room-1", join_conversation("", false))
        .await
        .unwrap_err();
    assert_eq!(error.category, ErrorCategory::ParseError);
    assert!(error.message.contains("size limit"));

    // A trickled conflict body is bounded by the request timeout and a timed-out
    // write stays non-retryable.
    let mut options = ClientOptions::default();
    options.request_timeout = Duration::from_millis(250);
    let timeout_client =
        Client::with_options(Installation::parse(&server.base_url()).unwrap(), options).unwrap();
    timeout_client
        .set_session(session_with_features(&server, &[]))
        .unwrap();
    push_reply(
        &queue,
        Reply::head_then_hold(409, Vec::new(), 10, None, Arc::new(AtomicBool::new(false))),
    );
    let error = tokio::time::timeout(
        Duration::from_secs(3),
        timeout_client.join_conversation("room-1", join_conversation("", false)),
    )
    .await
    .expect("trickled conflict must time out")
    .unwrap_err();
    assert_eq!(error.category, ErrorCategory::Timeout);
    assert!(!error.retryable);

    // Other endpoints keep the status-first rule: a 409 with a large declared
    // body is reported as HTTP status without reading or size-checking it.
    push_response(&queue, Response::new(409).declared_length(oversized));
    let error = client.delete_conversation("room-1").await.unwrap_err();
    assert_eq!(error.category, ErrorCategory::InvalidRequest);
    assert_eq!(error.http_status, Some(409));
    assert_ne!(error.category, ErrorCategory::ParseError);

    // A trickled/held body on 401 must not mask authentication failure or wait
    // for the body to finish. The server writes only the head and holds.
    push_reply(
        &queue,
        Reply::head_then_hold(
            401,
            vec![("Content-Type".to_owned(), "application/json".to_owned())],
            oversized,
            None,
            Arc::new(AtomicBool::new(false)),
        ),
    );
    let error = tokio::time::timeout(
        Duration::from_secs(1),
        client.join_conversation("room-1", join_conversation("", false)),
    )
    .await
    .expect("401 must not wait for the response body")
    .unwrap_err();
    assert_eq!(error.category, ErrorCategory::AuthenticationFailed);
    assert_eq!(error.http_status, Some(401));
    assert!(!error.retryable);
}

#[tokio::test]
async fn leave_active_leave_and_session_state_routes_tolerance_and_errors() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &[]).await;

    for token in ["", ".", "..", "bad\nroom"] {
        assert_eq!(
            client
                .leave_active_conversation(token)
                .await
                .unwrap_err()
                .category,
            ErrorCategory::InvalidRequest
        );
        assert_eq!(
            client.leave_conversation(token).await.unwrap_err().category,
            ErrorCategory::InvalidRequest
        );
        assert_eq!(
            client
                .set_session_state(token, 1)
                .await
                .unwrap_err()
                .category,
            ErrorCategory::InvalidRequest
        );
    }
    assert_eq!(server.request_count(), 0);

    push_response(&queue, Response::new(204));
    client.leave_active_conversation("room-1").await.unwrap();
    let request = server.requests().last().unwrap().clone();
    assert_eq!(request.method, "DELETE");
    assert_eq!(
        request.target,
        "/ocs/v2.php/apps/spreed/api/v4/room/room-1/participants/active?format=json"
    );
    assert!(request.body.is_empty());
    assert_eq!(request.header("authorization"), Some(AUTH));
    push_response(&queue, Response::new(404));
    client.leave_active_conversation("room-1").await.unwrap();
    push_response(&queue, Response::ocs_failure(200, 404, "Not found"));
    client.leave_active_conversation("room-1").await.unwrap();
    push_response(&queue, Response::new(200));
    client.leave_active_conversation("room-1").await.unwrap();
    push_response(&queue, Response::ocs_failure(200, 403, "Forbidden"));
    let error = client
        .leave_active_conversation("room-1")
        .await
        .unwrap_err();
    assert_eq!(error.category, ErrorCategory::ProtocolError);
    assert_eq!(error.ocs_status, Some(403));
    push_response(&queue, Response::json(200, r#"{"unexpected":true}"#));
    assert_eq!(
        client
            .leave_active_conversation("room-1")
            .await
            .unwrap_err()
            .category,
        ErrorCategory::ParseError
    );
    push_response(&queue, Response::text(500, "boom"));
    let error = client
        .leave_active_conversation("room-1")
        .await
        .unwrap_err();
    assert_eq!(error.category, ErrorCategory::ServerError);
    assert!(!error.retryable);
    push_reply(&queue, Reply::Drop);
    let error = client
        .leave_active_conversation("room-1")
        .await
        .unwrap_err();
    assert_eq!(error.category, ErrorCategory::Network);
    assert!(!error.retryable);

    push_response(&queue, Response::ocs("{}"));
    client.leave_conversation("room-1").await.unwrap();
    let request = server.requests().last().unwrap().clone();
    assert_eq!(request.method, "DELETE");
    assert_eq!(
        request.target,
        "/ocs/v2.php/apps/spreed/api/v4/room/room-1/participants/self?format=json"
    );
    assert!(request.body.is_empty());
    assert_eq!(request.header("authorization"), Some(AUTH));
    push_response(&queue, Response::new(404));
    client.leave_conversation("room-1").await.unwrap();
    push_response(&queue, Response::ocs_failure(200, 404, "Not found"));
    client.leave_conversation("room-1").await.unwrap();
    push_response(&queue, Response::ocs_failure(200, 403, "Forbidden"));
    let error = client.leave_conversation("room-1").await.unwrap_err();
    assert_eq!(error.category, ErrorCategory::ProtocolError);
    assert_eq!(error.ocs_status, Some(403));
    push_response(&queue, Response::ocs_failure(200, 404, "Not found"));
    client.leave_conversation("room-1").await.unwrap();
    push_response(&queue, Response::text(500, "boom"));
    let error = client.leave_conversation("room-1").await.unwrap_err();
    assert_eq!(error.category, ErrorCategory::ServerError);
    assert!(!error.retryable);

    let before = server.request_count();
    for state in [-1, 2, i32::MIN, i32::MAX] {
        let error = client.set_session_state("room-1", state).await.unwrap_err();
        assert_eq!(error.category, ErrorCategory::InvalidRequest);
        assert_eq!(error.operation, "set_session_state");
        assert!(!error.retryable);
    }
    assert_eq!(server.request_count(), before);

    for state in [0, 1] {
        push_response(&queue, Response::ocs("{}"));
        client.set_session_state("room-1", state).await.unwrap();
        let request = server.requests().last().unwrap().clone();
        assert_eq!(request.method, "PUT");
        assert_eq!(
            request.target,
            "/ocs/v2.php/apps/spreed/api/v4/room/room-1/participants/state?format=json"
        );
        assert_eq!(request.body_text(), format!("{{\"state\":{state}}}"));
        assert_eq!(request.header("authorization"), Some(AUTH));
    }
    push_response(&queue, Response::text(404, "missing"));
    let error = client.set_session_state("room-1", 1).await.unwrap_err();
    assert_eq!(error.category, ErrorCategory::InvalidRequest);
    assert_eq!(error.http_status, Some(404));
    push_response(&queue, Response::ocs_failure(200, 404, "Not found"));
    let error = client.set_session_state("room-1", 1).await.unwrap_err();
    assert_eq!(error.category, ErrorCategory::ProtocolError);
    assert_eq!(error.ocs_status, Some(404));
    push_response(&queue, Response::text(401, "denied"));
    let error = client.set_session_state("room-1", 0).await.unwrap_err();
    assert_eq!(error.category, ErrorCategory::AuthenticationFailed);
    assert!(!error.retryable);
}
