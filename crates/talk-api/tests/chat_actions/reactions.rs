use crate::common::{AUTH, authenticated, query_value};
use crate::support::{Reply, Response, TestServer, push_reply, push_response};
use talk_api::ErrorCategory;

#[tokio::test]
async fn reaction_buckets_routes_unicode_and_wire_shapes() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &[]).await;

    let both = r#"{"👍":[{"actorType":"users","actorId":"alice","actorDisplayName":"Alice","timestamp":1700000000}],"😄":[{"actorId":"bob","actorDisplayName":"Bob"}]}"#;
    let mut created = Response::ocs(both);
    created.status = 201;
    push_response(&queue, created);
    let added = client.add_reaction("room-1", "42", "👍").await.unwrap();
    assert_eq!(added.len(), 1);
    assert_eq!(added[0].actor_type, "users");
    assert_eq!(added[0].actor_id, "alice");
    assert_eq!(added[0].actor_display_name, "Alice");
    assert_eq!(added[0].timestamp, Some(1_700_000_000));

    let request = server.requests().last().unwrap().clone();
    assert_eq!(request.method, "POST");
    assert_eq!(
        request.target,
        "/ocs/v2.php/apps/spreed/api/v1/reaction/room-1/42?format=json"
    );
    assert_eq!(request.body_text(), r#"{"reaction":"👍"}"#);
    assert_eq!(request.header("authorization"), Some(AUTH));

    push_response(&queue, Response::ocs(both));
    let fetched = client
        .fetch_reactions("room-1", "42", Some("😄"))
        .await
        .unwrap();
    assert_eq!(fetched.len(), 1);
    assert_eq!(fetched[0].actor_id, "bob");
    let request = server.requests().last().unwrap().clone();
    assert_eq!(request.method, "GET");
    assert_eq!(
        request.target,
        "/ocs/v2.php/apps/spreed/api/v1/reaction/room-1/42?format=json&reaction=%F0%9F%98%84"
    );

    let flat = r#"[{"actorType":"users","actorId":"alice","actorDisplayName":"SENTINEL_ACTOR","timestamp":1700000000}]"#;
    push_response(&queue, Response::ocs(flat));
    let fetched = client.fetch_reactions("room-1", "42", None).await.unwrap();
    assert_eq!(fetched.len(), 1);
    assert_eq!(fetched[0].actor_id, "alice");
    assert_eq!(fetched[0].actor_display_name, "SENTINEL_ACTOR");
    assert_eq!(fetched[0].timestamp, Some(1_700_000_000));
    let debug = format!("{:?}", fetched[0]);
    assert!(!debug.contains("SENTINEL"));
    assert!(!debug.contains("alice"));
    let target = server.requests().last().unwrap().target.clone();
    assert_eq!(
        target,
        "/ocs/v2.php/apps/spreed/api/v1/reaction/room-1/42?format=json"
    );

    // Empty optional filter behaves like no filter and returns all buckets in wire order.
    push_response(&queue, Response::ocs(both));
    let all = client
        .fetch_reactions("room-1", "42", Some(""))
        .await
        .unwrap();
    assert_eq!(all.len(), 2);
    assert_eq!(all[0].actor_id, "alice");
    assert_eq!(all[1].actor_id, "bob");
    assert_eq!(
        query_value(&server.requests().last().unwrap().target, "reaction"),
        None
    );

    push_response(&queue, Response::ocs(r#"{"😄":[{"actorId":"bob"}]}"#));
    let removed = client.remove_reaction("room-1", "42", "👍").await.unwrap();
    assert!(removed.is_empty());
    let request = server.requests().last().unwrap().clone();
    assert_eq!(request.method, "DELETE");
    assert_eq!(
        request.target,
        "/ocs/v2.php/apps/spreed/api/v1/reaction/room-1/42?format=json&reaction=%F0%9F%91%8D"
    );
    assert!(request.body.is_empty());

    push_response(&queue, Response::ocs("{}"));
    assert!(
        client
            .remove_reaction("room-1", "42", "😄")
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn reaction_errors_no_replay_and_input_validation() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &[]).await;

    push_response(&queue, Response::text(500, "boom"));
    let error = client
        .fetch_reactions("room-1", "42", None)
        .await
        .unwrap_err();
    assert_eq!(error.category, ErrorCategory::ServerError);
    assert!(error.retryable);
    assert_eq!(server.request_count(), 1);

    push_response(&queue, Response::text(500, "boom"));
    let error = client.add_reaction("room-1", "42", "ok").await.unwrap_err();
    assert_eq!(error.category, ErrorCategory::ServerError);
    assert!(!error.retryable);
    assert_eq!(server.request_count(), 2);

    push_response(&queue, Response::text(500, "boom"));
    let error = client
        .remove_reaction("room-1", "42", "ok")
        .await
        .unwrap_err();
    assert_eq!(error.category, ErrorCategory::ServerError);
    assert!(!error.retryable);
    assert_eq!(server.request_count(), 3);

    push_reply(&queue, Reply::Drop);
    let error = client.add_reaction("room-1", "42", "ok").await.unwrap_err();
    assert_eq!(error.category, ErrorCategory::Network);
    assert!(!error.retryable);
    assert_eq!(server.request_count(), 4);

    push_reply(&queue, Reply::Drop);
    let error = client
        .remove_reaction("room-1", "42", "ok")
        .await
        .unwrap_err();
    assert_eq!(error.category, ErrorCategory::Network);
    assert!(!error.retryable);
    assert_eq!(server.request_count(), 5);

    push_response(&queue, Response::ocs_failure(200, 403, "Forbidden"));
    let error = client.add_reaction("room-1", "42", "ok").await.unwrap_err();
    assert_eq!(error.category, ErrorCategory::ProtocolError);
    assert_eq!(error.ocs_status, Some(403));

    push_response(&queue, Response::ocs("42"));
    assert_eq!(
        client
            .fetch_reactions("room-1", "42", None)
            .await
            .unwrap_err()
            .category,
        ErrorCategory::ParseError
    );
    push_response(&queue, Response::text(404, "not found"));
    let error = client
        .remove_reaction("room-1", "42", "ok")
        .await
        .unwrap_err();
    assert_eq!(error.category, ErrorCategory::InvalidRequest);
    assert_eq!(error.http_status, Some(404));

    let before = server.request_count();
    for (token, id, reaction) in [
        ("", "42", "ok"),
        ("room-1", "", "ok"),
        ("room-1", "42", ""),
        ("room-1", "42", "bad\nreaction"),
        ("room-1", "0", "ok"),
        ("room-1", "01", "ok"),
        ("room-1", "../42", "ok"),
    ] {
        let error = client.add_reaction(token, id, reaction).await.unwrap_err();
        assert_eq!(error.category, ErrorCategory::InvalidRequest);
    }
    let error = client
        .fetch_reactions("room-1", "42", Some("bad\nfilter"))
        .await
        .unwrap_err();
    assert_eq!(error.category, ErrorCategory::InvalidRequest);
    assert_eq!(server.request_count(), before);
}
