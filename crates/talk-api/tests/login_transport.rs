mod support;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use support::{Reply, Response, TestServer, push_reply, push_response};
use talk_api::{
    AccountSession, Client, ClientOptions, Credentials, ErrorCategory, FetchMessages, Installation,
    LoginPollResult, LoginStart, MAX_JSON_RESPONSE_BYTES, MAX_LOGIN_RESPONSE_BYTES, SendMessage,
};
use tokio::sync::oneshot;

fn session(server: &TestServer) -> AccountSession {
    AccountSession::new(
        server.base_url(),
        Credentials::new("alice", "secret"),
        "Alice",
        "alice",
    )
}

#[test]
fn installation_policy_and_base_paths() {
    let installation = Installation::parse("https://cloud.example.test/nextcloud/").unwrap();
    assert_eq!(
        installation.as_str(),
        "https://cloud.example.test/nextcloud"
    );
    assert!(!format!("{installation:?}").contains("cloud.example.test"));

    assert_eq!(
        Installation::parse("http://127.0.0.1:9000/")
            .unwrap()
            .as_str(),
        "http://127.0.0.1:9000"
    );
    assert_eq!(
        Installation::parse("http://[::1]:8080/nextcloud")
            .unwrap()
            .as_str(),
        "http://[::1]:8080/nextcloud"
    );
    assert!(Installation::parse("https://cloud.example.test/nextcloud/").is_ok());

    for invalid in [
        "",
        "not a url",
        "ftp://example.com",
        "ws://example.com",
        "http://example.com",
        "http://127.0.0.1.evil.test",
        "https://user:secret-pass@example.com",
        "https://example.com/nextcloud?x=1",
        "https://example.com/nextcloud#fragment",
        "https://example.com/a/../b",
        "https://example.com/./b",
        "https://example.com/a%2f../b",
        "https://example.com/a//b",
        "https://example.com/a\\b",
    ] {
        let error = Installation::parse(invalid).unwrap_err();
        assert_eq!(error.category, ErrorCategory::InvalidRequest);
        let rendered = format!("{error} {error:?}");
        assert!(!rendered.contains("example.com"));
        assert!(!rendered.contains("evil.test"));
        assert!(!rendered.contains("secret-pass"));
    }
}

#[tokio::test]
async fn login_flow_start_poll_and_redaction() {
    let (server, queue) = TestServer::queued().await;
    let base = server.base_url();
    let client = Client::new(Installation::parse(&base).unwrap()).unwrap();

    push_response(
        &queue,
        Response::json(
            200,
            format!(
                r#"{{"poll":{{"endpoint":"{base}/poll","token":"poll-token-1"}},"login":"{base}/login/flow/1"}}"#
            ),
        ),
    );
    let start = client.begin_login().await.unwrap();
    assert_eq!(start.server_url, base);
    assert_eq!(start.browser_url, format!("{base}/login/flow/1"));
    assert_eq!(start.poll_endpoint, format!("{base}/poll"));
    assert_eq!(start.poll_token, "poll-token-1");
    let debug = format!("{start:?}");
    assert!(!debug.contains("poll-token-1"));
    assert!(!debug.contains("127.0.0.1"));
    assert!(!debug.contains("http://"));

    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "POST");
    assert_eq!(requests[0].target, "/index.php/login/v2");
    assert!(requests[0].header("authorization").is_none());
    assert_eq!(requests[0].header("content-type"), Some("application/json"));

    push_response(&queue, Response::new(404));
    let pending = client.poll_login(&start).await.unwrap();
    assert!(matches!(pending, LoginPollResult::Pending));
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].method, "POST");
    assert_eq!(requests[1].target, "/poll");
    assert!(requests[1].header("authorization").is_none());
    assert_eq!(requests[1].json()["token"], "poll-token-1");

    push_response(
        &queue,
        Response::json(
            200,
            format!(
                r#"{{"server":"{base}","loginName":"alice","appPassword":"app-secret-123","displayName":"Alice","userId":"alice"}}"#
            ),
        ),
    );
    let complete = client.poll_login(&start).await.unwrap();
    let LoginPollResult::Complete(session) = complete else {
        panic!("expected complete login");
    };
    assert_eq!(session.server_url(), base);
    assert_eq!(session.login_name(), "alice");
    assert_eq!(session.app_password(), "app-secret-123");
    assert_eq!(session.display_name(), "Alice");
    assert_eq!(session.user_id(), "alice");
    let session_debug = format!("{session:?}");
    assert!(!session_debug.contains("app-secret-123"));
    assert!(!session_debug.contains("http://"));
    let credentials_debug = format!("{:?}", session.credentials());
    assert!(!credentials_debug.contains("app-secret-123"));
    assert!(!credentials_debug.contains("alice"));

    push_response(
        &queue,
        Response::json(200, format!(r#"{{"server":"{base}","loginName":"alice"}}"#)),
    );
    let incomplete = client.poll_login(&start).await.unwrap();
    assert!(matches!(incomplete, LoginPollResult::Pending));
}

#[tokio::test]
async fn login_flow_rejects_untrusted_endpoints_and_server_identity() {
    let (server, queue) = TestServer::queued().await;
    let base = server.base_url();
    let installation = Installation::parse(&server.base_url_with_path("nextcloud")).unwrap();
    let client = Client::new(installation).unwrap();

    // Same origin but outside the installation base path is rejected.
    let outside = format!(
        r#"{{"poll":{{"endpoint":"{base}/poll","token":"t"}},"login":"{base}/nextcloud/login/flow"}}"#
    );
    push_response(&queue, Response::json(200, outside));
    let error = client.begin_login().await.unwrap_err();
    assert_eq!(error.category, ErrorCategory::ProtocolError);
    assert!(!format!("{error} {error:?}").contains("127.0.0.1"));
    assert_eq!(server.request_count(), 1);

    // Cross-origin and scheme-downgrade/cross-scheme candidates fail too.
    let cross_origin = format!(
        r#"{{"poll":{{"endpoint":"http://evil.invalid/poll","token":"t"}},"login":"{base}/nextcloud/login/flow"}}"#
    );
    push_response(&queue, Response::json(200, cross_origin));
    let error = client.begin_login().await.unwrap_err();
    assert_eq!(error.category, ErrorCategory::ProtocolError);
    assert_eq!(server.request_count(), 2);

    let wrong_scheme = format!(
        r#"{{"poll":{{"endpoint":"https://127.0.0.1:{}/nextcloud/poll","token":"t"}},"login":"{base}/nextcloud/login/flow"}}"#,
        server.addr.port()
    );
    push_response(&queue, Response::json(200, wrong_scheme));
    let error = client.begin_login().await.unwrap_err();
    assert_eq!(error.category, ErrorCategory::ProtocolError);
    assert_eq!(server.request_count(), 3);

    // Valid base-bound start.
    let browser = format!("{base}/nextcloud/login/flow?next=%2Ffiles#authorize");
    let poll = format!("{base}/nextcloud/poll");
    push_response(
        &queue,
        Response::json(
            200,
            format!(r#"{{"poll":{{"endpoint":"{poll}","token":"t"}},"login":"{browser}"}}"#),
        ),
    );
    let start = client.begin_login().await.unwrap();
    assert_eq!(start.server_url, format!("{base}/nextcloud"));
    assert_eq!(server.request_count(), 4);

    // Forged start with an endpoint outside the base path fails before network.
    let mut forged = start.clone();
    for path in [
        "poll",
        "nextcloud/a%2f..%2f../poll",
        "nextcloud/a/%2e%2E/poll",
        "nextcloud/./poll",
    ] {
        forged.poll_endpoint = format!("{base}/{path}");
        let error = client.poll_login(&forged).await.unwrap_err();
        assert_eq!(error.category, ErrorCategory::ProtocolError);
    }
    assert_eq!(server.request_count(), 4);

    // Forged server_url in the start state also fails before network.
    let mut forged_server = start.clone();
    forged_server.server_url = "http://127.0.0.1:1/nextcloud".to_owned();
    let error = client.poll_login(&forged_server).await.unwrap_err();
    assert_eq!(error.category, ErrorCategory::ProtocolError);
    assert_eq!(server.request_count(), 4);

    // Credential server identity missing the base path is rejected.
    push_response(
        &queue,
        Response::json(
            200,
            format!(
                r#"{{"server":"{base}","loginName":"alice","appPassword":"secret","displayName":"Alice","userId":"alice"}}"#
            ),
        ),
    );
    let error = client.poll_login(&start).await.unwrap_err();
    assert_eq!(error.category, ErrorCategory::ProtocolError);
    assert!(!format!("{error:?}").contains("secret"));
    assert_eq!(server.request_count(), 5);

    // Correct identity works.
    push_response(
        &queue,
        Response::json(
            200,
            format!(
                r#"{{"server":"{base}/nextcloud/","loginName":"alice","appPassword":"secret","displayName":"Alice","userId":"alice"}}"#
            ),
        ),
    );
    let complete = client.poll_login(&start).await.unwrap();
    let LoginPollResult::Complete(session) = complete else {
        panic!("expected complete login");
    };
    assert_eq!(session.server_url(), format!("{base}/nextcloud"));
    assert_eq!(server.request_count(), 6);

    // Setting a session whose server does not match the installation rejects.
    let mismatched = AccountSession::new(
        base.clone(),
        Credentials::new("alice", "secret"),
        "Alice",
        "alice",
    );
    let error = client.set_session(mismatched).unwrap_err();
    assert_eq!(error.category, ErrorCategory::ProtocolError);
    assert!(!format!("{error:?}").contains("http://"));
}

#[tokio::test]
async fn base_path_is_used_for_authenticated_requests() {
    let (server, queue) = TestServer::queued().await;
    let base = server.base_url();
    let client = Client::new(Installation::parse(&format!("{base}/nextcloud")).unwrap()).unwrap();
    client
        .set_session(AccountSession::new(
            format!("{base}/nextcloud"),
            Credentials::new("alice", "secret"),
            "Alice",
            "alice",
        ))
        .unwrap();
    push_response(&queue, Response::ocs("[]"));
    let list = client
        .fetch_conversations(Default::default())
        .await
        .unwrap();
    assert!(list.conversations.is_empty());
    assert!(!list.not_modified);
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert!(
        requests[0]
            .target
            .starts_with("/nextcloud/ocs/v2.php/apps/spreed/api/v4/room?")
    );
    assert!(requests[0].target.contains("format=json"));
    assert_eq!(
        requests[0].header("authorization"),
        Some("Basic YWxpY2U6c2VjcmV0")
    );
    assert_eq!(requests[0].header("ocs-apirequest"), Some("true"));
}

#[tokio::test]
async fn redirects_are_not_followed_and_writes_are_not_replayed() {
    let (server, queue) = TestServer::queued().await;
    let base = server.base_url();
    let client = Client::new(Installation::parse(&base).unwrap()).unwrap();
    client.set_session(session(&server)).unwrap();

    push_response(
        &queue,
        Response::text(302, "moved").header("Location", "/nextcloud/other"),
    );
    let error = client
        .fetch_conversations(Default::default())
        .await
        .unwrap_err();
    assert_eq!(error.category, ErrorCategory::ProtocolError);
    assert_eq!(error.http_status, Some(302));
    assert_eq!(server.request_count(), 1);
    let first = &server.requests()[0];
    assert!(first.header("authorization").is_some());

    push_response(&queue, Response::text(500, "boom"));
    let error = client
        .send_message("room-1", talk_api::SendMessage::new("hello"))
        .await
        .unwrap_err();
    assert_eq!(error.category, ErrorCategory::ServerError);
    assert_eq!(error.http_status, Some(500));
    assert!(!error.retryable);
    assert_eq!(error.operation, "send_message");
    assert_eq!(server.request_count(), 2);
    let rendered = format!("{error} {error:?}");
    assert!(!rendered.contains("127.0.0.1"));
    assert!(!rendered.contains("secret"));
    assert!(!rendered.contains("boom"));

    push_response(&queue, Response::text(401, "denied"));
    let error = client
        .send_message("room-1", talk_api::SendMessage::new("hello"))
        .await
        .unwrap_err();
    assert_eq!(error.category, ErrorCategory::AuthenticationFailed);
    assert_eq!(error.http_status, Some(401));
    assert!(!error.retryable);
    assert_eq!(server.request_count(), 3);
    let rendered = format!("{error} {error:?}");
    assert!(!rendered.contains("127.0.0.1"));
    assert!(!rendered.contains("secret"));
    assert!(!rendered.contains("denied"));
}

#[tokio::test]
async fn response_size_limit_is_checked_before_json_decode() {
    let (server, queue) = TestServer::queued().await;
    let base = server.base_url();
    let client = Client::new(Installation::parse(&base).unwrap()).unwrap();
    push_response(
        &queue,
        Response::new(200).declared_length(MAX_LOGIN_RESPONSE_BYTES as u64 + 1),
    );
    let error = client.begin_login().await.unwrap_err();
    assert_eq!(error.category, ErrorCategory::ParseError);
    assert!(error.message.contains("size limit"));
    assert_eq!(server.request_count(), 1);
    assert!(!format!("{error} {error:?}").contains("127.0.0.1"));

    push_response(&queue, Response::text(200, "{not json"));
    let error = client.begin_login().await.unwrap_err();
    assert_eq!(error.category, ErrorCategory::ParseError);
    assert_eq!(server.request_count(), 2);
}

#[tokio::test]
async fn request_timeout_is_typed_and_cancels_held_get() {
    let (server, queue) = TestServer::queued().await;
    let base = server.base_url();
    let mut options = ClientOptions::default();
    options.request_timeout = Duration::from_millis(100);
    let client = Client::with_options(Installation::parse(&base).unwrap(), options).unwrap();
    client.set_session(session(&server)).unwrap();

    let (started_tx, started_rx) = oneshot::channel();
    let disconnected = Arc::new(AtomicBool::new(false));
    push_reply(
        &queue,
        Reply::hold(
            Response::ocs("[]"),
            Some(started_tx),
            Arc::clone(&disconnected),
        ),
    );
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        client.fetch_conversations(Default::default()),
    )
    .await
    .expect("client timeout should fire before outer guard");
    let error = result.unwrap_err();
    assert_eq!(error.category, ErrorCategory::Timeout);
    assert!(error.retryable);
    assert_eq!(error.operation, "fetch_conversations");
    assert!(!format!("{error} {error:?}").contains("127.0.0.1"));
    tokio::time::timeout(Duration::from_secs(2), started_rx)
        .await
        .expect("server saw request")
        .expect("started signal");

    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while !disconnected.load(Ordering::SeqCst) && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        disconnected.load(Ordering::SeqCst),
        "timed-out connection should be closed"
    );
}

#[tokio::test]
async fn session_requires_valid_credentials_and_errors_are_redacted() {
    let server = TestServer::responses(Vec::new()).await;
    let base = server.base_url();
    let client = Client::new(Installation::parse(&base).unwrap()).unwrap();
    let error = client
        .fetch_conversations(Default::default())
        .await
        .unwrap_err();
    assert_eq!(error.category, ErrorCategory::InvalidRequest);
    assert_eq!(error.operation, "fetch_conversations");

    let empty = AccountSession::new(
        base.clone(),
        Credentials::new("alice", ""),
        "Alice",
        "alice",
    );
    let error = client.set_session(empty).unwrap_err();
    assert_eq!(error.category, ErrorCategory::InvalidRequest);
    let empty_login = AccountSession::new(
        base.clone(),
        Credentials::new("", "secret"),
        "Alice",
        "alice",
    );
    assert!(client.set_session(empty_login).is_err());
    let colon_login = AccountSession::new(
        base,
        Credentials::new("alice:admin", "secret"),
        "Alice",
        "alice",
    );
    assert!(client.set_session(colon_login).is_err());
    // No request should ever have been sent for invalid local state.
    assert_eq!(server.request_count(), 0);
}

#[tokio::test]
async fn login_fields_are_validated_exactly_without_normalising() {
    let (server, queue) = TestServer::queued().await;
    let base = server.base_url();
    let client = Client::new(Installation::parse(&base).unwrap()).unwrap();

    for token in [
        " poll-token".to_owned(),
        "poll-token ".to_owned(),
        "poll\n".to_owned(),
        "x".repeat(4097),
    ] {
        push_response(
            &queue,
            Response::json(
                200,
                format!(
                    r#"{{"poll":{{"endpoint":"{base}/poll","token":"{token}"}},"login":"{base}/flow"}}"#
                ),
            ),
        );
        let error = client.begin_login().await.unwrap_err();
        assert_eq!(error.category, ErrorCategory::ParseError);
    }

    // Poll endpoint fragments are rejected; browser query/fragment is kept exact.
    push_response(
        &queue,
        Response::json(
            200,
            format!(
                r#"{{"poll":{{"endpoint":"{base}/poll#frag","token":"t"}},"login":"{base}/flow"}}"#
            ),
        ),
    );
    let error = client.begin_login().await.unwrap_err();
    assert_eq!(error.category, ErrorCategory::ProtocolError);

    let browser = format!("{base}/flow?x=1#frag");
    push_response(
        &queue,
        Response::json(
            200,
            format!(r#"{{"poll":{{"endpoint":"{base}/poll","token":"t"}},"login":"{browser}"}}"#),
        ),
    );
    let start = client.begin_login().await.unwrap();
    assert_eq!(start.browser_url, browser);

    let mut bad_token_start = start.clone();
    bad_token_start.poll_token = " t".to_owned();
    let before = server.request_count();
    let error = client.poll_login(&bad_token_start).await.unwrap_err();
    assert_eq!(error.category, ErrorCategory::InvalidRequest);
    assert_eq!(server.request_count(), before);
    let mut fragment_start = start.clone();
    fragment_start.poll_endpoint = format!("{base}/poll#frag");
    let error = client.poll_login(&fragment_start).await.unwrap_err();
    assert_eq!(error.category, ErrorCategory::ProtocolError);
    assert_eq!(server.request_count(), before);

    // Opaque password is neither trimmed nor truncated, but malformed metadata is rejected.
    push_response(
        &queue,
        Response::json(
            200,
            format!(
                r#"{{"server":"{base}","loginName":"alice","appPassword":" secret ","displayName":"Alice","userId":"alice"}}"#
            ),
        ),
    );
    let LoginPollResult::Complete(session) = client.poll_login(&start).await.unwrap() else {
        panic!("expected complete login");
    };
    assert_eq!(session.app_password(), " secret ");

    for payload in [
        format!(
            r#"{{"server":"{base}","loginName":"alice:evil","appPassword":"secret","displayName":"Alice","userId":"alice"}}"#
        ),
        format!(
            r#"{{"server":"{base}","loginName":"alice","appPassword":"secret","displayName":"Alice\u0000x","userId":"alice"}}"#
        ),
        format!(
            r#"{{"server":"{base}","loginName":"alice","appPassword":"secret","displayName":"Alice","userId":"alice\u0000x"}}"#
        ),
        format!(
            r#"{{"server":"{base}","loginName":"alice","appPassword":"{}","displayName":"Alice","userId":"alice"}}"#,
            "x".repeat(4097)
        ),
        format!(
            r#"{{"server":" {base}","loginName":"alice","appPassword":"secret","displayName":"Alice","userId":"alice"}}"#
        ),
    ] {
        push_response(&queue, Response::json(200, payload));
        let error = client.poll_login(&start).await.unwrap_err();
        assert!(
            matches!(
                error.category,
                ErrorCategory::ParseError | ErrorCategory::ProtocolError
            ),
            "unexpected error: {error:?}"
        );
    }
}

#[tokio::test]
async fn masked_error_statuses_skip_bodies_cursors_and_size_checks() {
    let (server, queue) = TestServer::queued().await;
    let base = server.base_url();
    let client = Client::new(Installation::parse(&base).unwrap()).unwrap();
    client.set_session(session(&server)).unwrap();
    let invalid_cursor = vec![("X-Chat-Last-Given".to_owned(), "9".repeat(300))];

    let cases = [
        (401, ErrorCategory::AuthenticationFailed, false),
        (403, ErrorCategory::AuthorizationFailed, false),
        (429, ErrorCategory::InvalidRequest, false),
        (500, ErrorCategory::ServerError, true),
        (502, ErrorCategory::ServerError, true),
        (504, ErrorCategory::ServerError, true),
    ];
    for (status, category, retryable) in cases {
        push_reply(
            &queue,
            Reply::head_then_hold(
                status,
                invalid_cursor.clone(),
                MAX_JSON_RESPONSE_BYTES as u64 + 100,
                None,
                Arc::new(AtomicBool::new(false)),
            ),
        );
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            client.fetch_message_page("room-1", FetchMessages::default()),
        )
        .await
        .expect("error status must return without waiting for the body")
        .unwrap_err();
        assert_eq!(result.category, category);
        assert_eq!(result.http_status, Some(status));
        assert_eq!(result.retryable, retryable);
        assert!(!result.message.contains("size limit"));
        assert!(!result.message.contains("cursor"));
    }

    // Login poll 404 stays pending even with an oversized, never-finished body.
    let start = LoginStart::new(
        base.clone(),
        format!("{base}/flow"),
        format!("{base}/poll"),
        "poll-token",
    );
    push_reply(
        &queue,
        Reply::head_then_hold(
            404,
            Vec::new(),
            MAX_LOGIN_RESPONSE_BYTES as u64 + 1,
            None,
            Arc::new(AtomicBool::new(false)),
        ),
    );
    let result = tokio::time::timeout(Duration::from_secs(2), client.poll_login(&start))
        .await
        .expect("404 poll must return pending without reading the body")
        .unwrap();
    assert!(matches!(result, LoginPollResult::Pending));
}

#[tokio::test]
async fn post_statuses_and_ambiguous_disconnect_are_not_replayed() {
    let (server, queue) = TestServer::queued().await;
    let base = server.base_url();
    let client = Client::new(Installation::parse(&base).unwrap()).unwrap();
    client.set_session(session(&server)).unwrap();

    push_response(
        &queue,
        Response::text(303, "see other").header("Location", "/nextcloud/other"),
    );
    let error = client
        .send_message("room-1", SendMessage::new("hello"))
        .await
        .unwrap_err();
    assert_eq!(error.category, ErrorCategory::ProtocolError);
    assert_eq!(error.http_status, Some(303));
    assert!(!error.retryable);
    assert_eq!(server.request_count(), 1);

    for status in [500, 502, 504] {
        push_response(&queue, Response::text(status, "boom"));
        let before = server.request_count();
        let error = client
            .send_message("room-1", SendMessage::new("hello"))
            .await
            .unwrap_err();
        assert_eq!(error.category, ErrorCategory::ServerError);
        assert_eq!(error.http_status, Some(status));
        assert!(!error.retryable);
        assert_eq!(server.request_count(), before + 1);
    }

    push_reply(&queue, Reply::Drop);
    let before = server.request_count();
    let error = client
        .send_message("room-1", SendMessage::new("hello"))
        .await
        .unwrap_err();
    assert_eq!(error.category, ErrorCategory::Network);
    assert!(!error.retryable);
    assert_eq!(server.request_count(), before + 1);

    push_reply(&queue, Reply::Drop);
    let error = client
        .fetch_conversations(Default::default())
        .await
        .unwrap_err();
    assert_eq!(error.category, ErrorCategory::Network);
    assert!(error.retryable);
}
