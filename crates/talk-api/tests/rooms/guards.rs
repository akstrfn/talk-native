use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::common::{
    add_participant, all_attendee_permissions, attendee_permissions, authenticated, conflict_ocs,
    fetch_participants, join_conversation, session_with_features,
};
use crate::support::{Reply, Response, TestServer, push_reply, push_response};
use talk_api::{CreateConversation, ErrorCategory};
use tokio::sync::oneshot;

#[tokio::test]
async fn feature_preflight_session_replacement_cancels_and_keeps_new_cache() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &[]).await;
    let (started_tx, started_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    let disconnected = Arc::new(AtomicBool::new(false));
    push_reply(
        &queue,
        Reply::Hold {
            response: Response::ocs(
                r#"{"capabilities":{"spreed":{"features":["archived-conversations-v2"]}}}"#,
            ),
            started: Some(started_tx),
            release: Some(release_rx),
            disconnected,
        },
    );
    let mut future = Box::pin(client.archive_conversation("room-1", true));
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
    assert_eq!(error.operation, "archive_conversation");
    assert_eq!(server.request_count(), 1);
    let cached = client.cached_capabilities().unwrap();
    assert!(cached.supports("chat-v2"));
    assert!(!cached.supports("archived-conversations-v2"));
}

#[tokio::test]
async fn held_read_and_write_cancel_connections_without_replay() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &["chat-v2"]).await;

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
    let mut future = Box::pin(client.fetch_participants("room-1", fetch_participants(false)));
    tokio::select! {
        _ = &mut future => panic!("held participant read completed unexpectedly"),
        started = started_rx => started.expect("hold signal"),
    }
    drop(future);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while !disconnected.load(Ordering::SeqCst) && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(disconnected.load(Ordering::SeqCst));
    assert_eq!(server.request_count(), 1);

    push_response(&queue, Response::ocs("[]"));
    assert!(
        client
            .fetch_participants("room-1", fetch_participants(false))
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(server.request_count(), 2);

    let (started_tx, started_rx) = oneshot::channel();
    let disconnected = Arc::new(AtomicBool::new(false));
    push_reply(
        &queue,
        Reply::hold(
            Response::ocs(r#"{"id":"1","token":"room-1","displayName":"Room"}"#),
            Some(started_tx),
            Arc::clone(&disconnected),
        ),
    );
    let mut future = Box::pin(client.join_conversation("room-1", join_conversation("", false)));
    tokio::select! {
        _ = &mut future => panic!("held join write completed unexpectedly"),
        started = started_rx => started.expect("hold signal"),
    }
    drop(future);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while !disconnected.load(Ordering::SeqCst) && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(disconnected.load(Ordering::SeqCst));
    // The cancelled write is not automatically replayed.
    assert_eq!(server.request_count(), 3);

    push_response(
        &queue,
        Response::ocs(r#"{"id":"1","token":"room-1","displayName":"Room"}"#),
    );
    assert!(
        client
            .join_conversation("room-1", join_conversation("", false))
            .await
            .unwrap()
            .joined()
    );
    assert_eq!(server.request_count(), 4);
}

#[tokio::test]
async fn debug_redacts_new_request_and_join_result_sentinels() {
    let mut create = CreateConversation::default();
    create.room_type = 2;
    create.invite = "SENTINEL_INVITE".to_owned();
    create.room_name = "SENTINEL_NAME".to_owned();
    create.source = "SENTINEL_SOURCE".to_owned();
    create.object_type = "SENTINEL_TYPE".to_owned();
    create.object_id = "SENTINEL_ID".to_owned();
    create.password = "SENTINEL_PASSWORD".to_owned();
    create.read_only = Some(0);
    create.listable = Some(1);
    create.message_expiration = Some(2);
    create.permissions = Some(3);
    create.recording_consent = Some(4);
    create.mention_permissions = Some(5);
    create.description = "SENTINEL_DESC".to_owned();
    let add = add_participant("SENTINEL_PARTICIPANT", "SENTINEL_SOURCE");
    let join = join_conversation("SENTINEL_JOIN_PASSWORD", true);
    let attendee = attendee_permissions("SENTINEL_ATTENDEE", "SENTINEL_METHOD", 7);
    let all = all_attendee_permissions("SENTINEL_METHOD", 3);
    for debug in [
        format!("{create:?}"),
        format!("{add:?}"),
        format!("{join:?}"),
        format!("{attendee:?}"),
        format!("{all:?}"),
    ] {
        assert!(!debug.contains("SENTINEL"), "leaked request debug: {debug}");
    }

    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &[]).await;
    push_response(
        &queue,
        Response::ocs(
            r#"{"id":"1","token":"SENTINEL_ROOM_TOKEN","displayName":"SENTINEL_ROOM_NAME"}"#,
        ),
    );
    let joined = client
        .join_conversation("SENTINEL_ROOM_TOKEN", join_conversation("", false))
        .await
        .unwrap();
    assert!(joined.joined());
    push_response(
        &queue,
        conflict_ocs(r#"{"sessionId":"SENTINEL_SESSION","inCallFlags":5}"#),
    );
    let conflict = client
        .join_conversation("room-1", join_conversation("", false))
        .await
        .unwrap();
    assert!(conflict.has_conflict());
    for debug in [format!("{joined:?}"), format!("{conflict:?}")] {
        assert!(!debug.contains("SENTINEL"), "leaked join debug: {debug}");
    }
}
