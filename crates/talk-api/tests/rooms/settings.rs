use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use crate::common::{AUTH, authenticated, session_with_features};
use crate::support::{Reply, Response, TestServer, push_reply, push_response};
use talk_api::{Client, ErrorCategory, Installation};
use tokio::sync::oneshot;

#[tokio::test]
async fn user_setting_validation_route_body_and_cache_changes_only_on_success() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &["chat-v2"]).await;
    assert!(!client.cached_capabilities().unwrap().chat.read_privacy);
    assert!(!client.cached_capabilities().unwrap().chat.typing_privacy);

    let max_depth = "/a/b/c/d/e/f/g/h/i/j/k/l/m/n/o/p";
    let too_deep = format!("{max_depth}/q");
    let too_long_segment = format!("/{}", "a".repeat(256));
    for (key, value) in [
        ("read_status_privacy", ""),
        ("read_status_privacy", "2"),
        ("read_status_privacy", "true"),
        ("typing_privacy", "yes"),
        ("unknown", "1"),
        ("attachment_folder", ""),
        ("attachment_folder", "/"),
        ("attachment_folder", "Talk"),
        ("attachment_folder", "/Talk/../Docs"),
        ("attachment_folder", "/ Talk"),
        ("attachment_folder", "/Talk "),
        ("attachment_folder", "/Talk//Docs"),
        ("attachment_folder", "/Talk/."),
        ("attachment_folder", "/Talk/bad\nname"),
        ("attachment_folder", &too_deep),
        ("attachment_folder", &too_long_segment),
    ] {
        let error = client.set_user_setting(key, value).await.unwrap_err();
        assert_eq!(
            error.category,
            ErrorCategory::InvalidRequest,
            "{key}={value}"
        );
        assert_eq!(error.operation, "set_user_setting");
    }
    assert_eq!(server.request_count(), 0);

    push_response(&queue, Response::ocs("{}"));
    client
        .set_user_setting("read_status_privacy", "1")
        .await
        .unwrap();
    let request = server.requests().last().unwrap().clone();
    assert_eq!(request.method, "POST");
    assert_eq!(
        request.target,
        "/ocs/v2.php/apps/spreed/api/v1/settings/user?format=json"
    );
    assert_eq!(
        request.body_text(),
        r#"{"key":"read_status_privacy","value":1}"#
    );
    assert_eq!(request.header("authorization"), Some(AUTH));
    assert!(client.cached_capabilities().unwrap().chat.read_privacy);

    push_response(&queue, Response::ocs("{}"));
    client
        .set_user_setting("typing_privacy", "1")
        .await
        .unwrap();
    assert_eq!(
        server.requests().last().unwrap().body_text(),
        r#"{"key":"typing_privacy","value":1}"#
    );
    assert!(client.cached_capabilities().unwrap().chat.typing_privacy);

    push_response(&queue, Response::ocs("{}"));
    client
        .set_user_setting("attachment_folder", "/Chat files")
        .await
        .unwrap();
    assert_eq!(
        server.requests().last().unwrap().body_text(),
        r#"{"key":"attachment_folder","value":"/Chat files"}"#
    );
    assert_eq!(
        client
            .cached_capabilities()
            .unwrap()
            .chat
            .attachments_folder,
        "/Chat files"
    );

    push_response(&queue, Response::ocs("{}"));
    client
        .set_user_setting("attachment_folder", max_depth)
        .await
        .unwrap();
    assert_eq!(
        client
            .cached_capabilities()
            .unwrap()
            .chat
            .attachments_folder,
        max_depth
    );

    // Failed writes never optimistically update the session cache.
    push_response(&queue, Response::text(400, "bad request"));
    let error = client
        .set_user_setting("read_status_privacy", "0")
        .await
        .unwrap_err();
    assert_eq!(error.category, ErrorCategory::InvalidRequest);
    assert_eq!(error.http_status, Some(400));
    assert!(!error.retryable);
    push_response(&queue, Response::ocs_failure(200, 403, "Forbidden"));
    let error = client
        .set_user_setting("attachment_folder", "/Other")
        .await
        .unwrap_err();
    assert_eq!(error.category, ErrorCategory::ProtocolError);
    assert_eq!(error.ocs_status, Some(403));
    push_response(&queue, Response::text(500, "boom"));
    let error = client
        .set_user_setting("typing_privacy", "0")
        .await
        .unwrap_err();
    assert_eq!(error.category, ErrorCategory::ServerError);
    assert!(!error.retryable);

    let cached = client.cached_capabilities().unwrap();
    assert!(cached.chat.read_privacy);
    assert!(cached.chat.typing_privacy);
    assert_eq!(cached.chat.attachments_folder, max_depth);

    // HTTP 204 and empty 200 bodies are successful void writes.
    push_response(&queue, Response::new(204));
    client
        .set_user_setting("read_status_privacy", "0")
        .await
        .unwrap();
    assert!(!client.cached_capabilities().unwrap().chat.read_privacy);
    push_response(&queue, Response::new(200));
    client
        .set_user_setting("typing_privacy", "0")
        .await
        .unwrap();
    assert!(!client.cached_capabilities().unwrap().chat.typing_privacy);

    let unauthenticated = Client::new(Installation::parse(&server.base_url()).unwrap()).unwrap();
    let before = server.request_count();
    let error = unauthenticated
        .set_user_setting("read_status_privacy", "1")
        .await
        .unwrap_err();
    assert_eq!(error.category, ErrorCategory::InvalidRequest);
    assert_eq!(server.request_count(), before);
}

#[tokio::test]
async fn delayed_user_setting_response_does_not_overwrite_replacement_session_cache() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &["chat-v2"]).await;
    let (started_tx, started_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    let disconnected = Arc::new(AtomicBool::new(false));
    push_reply(
        &queue,
        Reply::Hold {
            response: Response::ocs("{}"),
            started: Some(started_tx),
            release: Some(release_rx),
            disconnected,
        },
    );
    let mut future = Box::pin(client.set_user_setting("attachment_folder", "/Old"));
    tokio::select! {
        _ = &mut future => panic!("held settings write completed unexpectedly"),
        started = started_rx => started.expect("hold signal"),
    }
    client
        .set_session(session_with_features(&server, &["chat-v2"]))
        .unwrap();
    release_tx.send(()).unwrap();
    future.await.unwrap();
    assert_eq!(server.request_count(), 1);
    assert_eq!(
        client
            .cached_capabilities()
            .unwrap()
            .chat
            .attachments_folder,
        ""
    );
}
