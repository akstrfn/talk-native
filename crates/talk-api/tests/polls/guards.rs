use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::common::{
    authenticated, create_request, session_with_features, update_draft_request, vote_request,
};
use crate::support::{Reply, Response, TestServer, push_reply, push_response};
use talk_api::{
    ApiError, Client, ErrorCategory, MAX_JSON_RESPONSE_BYTES, MAX_WRITE_RESPONSE_BYTES,
};
use tokio::sync::oneshot;

#[derive(Clone, Copy, Debug)]
enum PollOp {
    Create,
    UpdateDraft,
    FetchDrafts,
    Fetch,
    Vote,
    Close,
}

const ALL_OPS: [PollOp; 6] = [
    PollOp::Create,
    PollOp::UpdateDraft,
    PollOp::FetchDrafts,
    PollOp::Fetch,
    PollOp::Vote,
    PollOp::Close,
];

impl PollOp {
    fn name(self) -> &'static str {
        match self {
            Self::Create => "create_poll",
            Self::UpdateDraft => "update_draft_poll",
            Self::FetchDrafts => "fetch_poll_drafts",
            Self::Fetch => "fetch_poll",
            Self::Vote => "vote_poll",
            Self::Close => "close_poll",
        }
    }

    fn is_read(self) -> bool {
        matches!(self, Self::FetchDrafts | Self::Fetch)
    }
}

async fn invoke(client: &Client, op: PollOp) -> Result<(), ApiError> {
    match op {
        PollOp::Create => client
            .create_poll("room-1", create_request("Q", &["A"]))
            .await
            .map(|_| ()),
        PollOp::UpdateDraft => client
            .update_draft_poll("room-1", "poll-1", update_draft_request("Q", &["A"]))
            .await
            .map(|_| ()),
        PollOp::FetchDrafts => client.fetch_poll_drafts("room-1").await.map(|_| ()),
        PollOp::Fetch => client.fetch_poll("room-1", "poll-1").await.map(|_| ()),
        PollOp::Vote => client
            .vote_poll("room-1", "poll-1", vote_request(&[]))
            .await
            .map(|_| ()),
        PollOp::Close => client.close_poll("room-1", "poll-1").await.map(|_| ()),
    }
}

#[tokio::test]
async fn poll_feature_preflight_session_replacement_cancels_and_isolates() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &[]).await;
    let (started_tx, started_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    let disconnected = Arc::new(AtomicBool::new(false));
    push_reply(
        &queue,
        Reply::Hold {
            response: Response::ocs(
                r#"{"capabilities":{"spreed":{"features":["edit-draft-poll"]}}}"#,
            ),
            started: Some(started_tx),
            release: Some(release_rx),
            disconnected,
        },
    );
    let mut future =
        Box::pin(client.update_draft_poll("room-1", "poll-1", update_draft_request("Q", &["A"])));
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
    assert_eq!(error.operation, "update_draft_poll");
    assert_eq!(server.request_count(), 1);
    let cached = client.cached_capabilities().unwrap();
    assert!(cached.supports("chat-v2"));
    assert!(!cached.supports("edit-draft-poll"));
}

#[tokio::test]
async fn poll_held_read_and_write_cancel_without_replay() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(
        &server,
        &["chat-v2", "edit-draft-poll", "talk-polls-drafts"],
    )
    .await;

    let (started_tx, started_rx) = oneshot::channel();
    let disconnected = Arc::new(AtomicBool::new(false));
    push_reply(
        &queue,
        Reply::hold(
            Response::ocs(
                r#"{"id":"poll-1","question":"Q","options":["A"],"resultMode":0,"maxVotes":1}"#,
            ),
            Some(started_tx),
            Arc::clone(&disconnected),
        ),
    );
    let mut future = Box::pin(client.fetch_poll("room-1", "poll-1"));
    tokio::select! {
        _ = &mut future => panic!("held poll read completed unexpectedly"),
        started = started_rx => started.expect("hold signal"),
    }
    drop(future);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while !disconnected.load(Ordering::SeqCst) && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(disconnected.load(Ordering::SeqCst));
    assert_eq!(server.request_count(), 1);

    push_response(
        &queue,
        Response::ocs(
            r#"{"id":"poll-1","question":"Q","options":["A"],"resultMode":0,"maxVotes":1}"#,
        ),
    );
    client.fetch_poll("room-1", "poll-1").await.unwrap();
    assert_eq!(server.request_count(), 2);

    let (started_tx, started_rx) = oneshot::channel();
    let disconnected = Arc::new(AtomicBool::new(false));
    push_reply(
        &queue,
        Reply::hold(
            Response::ocs(
                r#"{"id":"poll-1","question":"Q","options":["A"],"votes":{"option-0":1},"votedSelf":[0],"resultMode":0,"maxVotes":1}"#,
            ),
            Some(started_tx),
            Arc::clone(&disconnected),
        ),
    );
    let mut future = Box::pin(client.vote_poll("room-1", "poll-1", vote_request(&[0])));
    tokio::select! {
        _ = &mut future => panic!("held vote write completed unexpectedly"),
        started = started_rx => started.expect("hold signal"),
    }
    drop(future);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while !disconnected.load(Ordering::SeqCst) && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(disconnected.load(Ordering::SeqCst));
    assert_eq!(server.request_count(), 3);

    push_response(
        &queue,
        Response::ocs(
            r#"{"id":"poll-1","question":"Q","options":["A"],"votes":{"option-0":1},"votedSelf":[0],"resultMode":0,"maxVotes":1}"#,
        ),
    );
    client
        .vote_poll("room-1", "poll-1", vote_request(&[0]))
        .await
        .unwrap();
    assert_eq!(server.request_count(), 4);
}

#[tokio::test]
async fn poll_status_denials_and_malformed_responses_per_method() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(
        &server,
        &["chat-v2", "edit-draft-poll", "talk-polls-drafts"],
    )
    .await;

    for op in ALL_OPS {
        let cases: [(&str, Response, ErrorCategory, Option<u16>, bool); 5] = [
            (
                "401",
                Response::text(401, "unauthorized"),
                ErrorCategory::AuthenticationFailed,
                Some(401),
                false,
            ),
            (
                "403",
                Response::text(403, "forbidden"),
                ErrorCategory::AuthorizationFailed,
                Some(403),
                false,
            ),
            (
                "404",
                Response::text(404, "missing"),
                ErrorCategory::InvalidRequest,
                Some(404),
                false,
            ),
            (
                "429",
                Response::text(429, "slow"),
                ErrorCategory::InvalidRequest,
                Some(429),
                false,
            ),
            (
                "500",
                Response::text(500, "boom"),
                ErrorCategory::ServerError,
                Some(500),
                op.is_read(),
            ),
        ];
        for (label, response, category, status, retryable) in cases {
            let before = server.request_count();
            push_response(&queue, response);
            let error = invoke(&client, op).await.unwrap_err();
            assert_eq!(error.category, category, "{} {label}", op.name());
            assert_eq!(error.operation, op.name(), "{} {label}", op.name());
            assert_eq!(error.http_status, status, "{} {label}", op.name());
            assert_eq!(error.retryable, retryable, "{} {label}", op.name());
            assert_eq!(
                server.request_count(),
                before + 1,
                "{} {label} replayed",
                op.name()
            );
        }

        let before = server.request_count();
        push_response(&queue, Response::ocs_failure(200, 403, "SENTINEL_OCS"));
        let error = invoke(&client, op).await.unwrap_err();
        assert_eq!(error.category, ErrorCategory::ProtocolError);
        assert_eq!(error.ocs_status, Some(403));
        assert_eq!(error.http_status, Some(200));
        assert!(!error.retryable);
        assert!(!format!("{error} {error:?}").contains("SENTINEL_OCS"));
        assert_eq!(server.request_count(), before + 1);

        let before = server.request_count();
        push_reply(&queue, Reply::Drop);
        let error = invoke(&client, op).await.unwrap_err();
        assert_eq!(error.category, ErrorCategory::Network);
        assert_eq!(error.retryable, op.is_read());
        assert_eq!(
            server.request_count(),
            before + 1,
            "{} network replayed",
            op.name()
        );

        let before = server.request_count();
        push_response(&queue, Response::text(200, "not json"));
        let error = invoke(&client, op).await.unwrap_err();
        assert_eq!(error.category, ErrorCategory::ParseError);
        assert_eq!(error.operation, op.name());
        assert_eq!(server.request_count(), before + 1);

        let before = server.request_count();
        push_response(&queue, Response::text(200, "{}"));
        let error = invoke(&client, op).await.unwrap_err();
        assert_eq!(error.category, ErrorCategory::ParseError);
        assert_eq!(error.operation, op.name());
        assert_eq!(server.request_count(), before + 1);

        let before = server.request_count();
        push_response(&queue, Response::new(204));
        let error = invoke(&client, op).await.unwrap_err();
        assert_eq!(error.category, ErrorCategory::ParseError);
        assert_eq!(error.operation, op.name());
        assert_eq!(server.request_count(), before + 1);
    }

    for op in [
        PollOp::Create,
        PollOp::UpdateDraft,
        PollOp::Fetch,
        PollOp::Vote,
        PollOp::Close,
    ] {
        for body in ["[]", "42"] {
            push_response(&queue, Response::ocs(body));
            let error = invoke(&client, op).await.unwrap_err();
            assert_eq!(
                error.category,
                ErrorCategory::ParseError,
                "{} {body}",
                op.name()
            );
            assert_eq!(error.operation, op.name());
        }
    }
    push_response(
        &queue,
        Response::ocs(r#"{"polls":[{"question":"missing id"}]}"#),
    );
    let error = client.fetch_poll_drafts("room-1").await.unwrap_err();
    assert_eq!(error.category, ErrorCategory::ParseError);
    assert_eq!(error.operation, "fetch_poll_drafts");

    let before = server.request_count();
    push_response(
        &queue,
        Response::new(200).declared_length(MAX_JSON_RESPONSE_BYTES as u64 + 1),
    );
    let error = client.fetch_poll("room-1", "poll-1").await.unwrap_err();
    assert_eq!(error.category, ErrorCategory::ParseError);
    assert!(error.message.contains("size limit"));
    assert_eq!(server.request_count(), before + 1);

    let before = server.request_count();
    push_response(
        &queue,
        Response::new(200).declared_length(MAX_WRITE_RESPONSE_BYTES as u64 + 1),
    );
    let error = client
        .vote_poll("room-1", "poll-1", vote_request(&[]))
        .await
        .err()
        .unwrap();
    assert_eq!(error.category, ErrorCategory::ParseError);
    assert!(error.message.contains("size limit"));
    assert_eq!(server.request_count(), before + 1);
}

#[tokio::test]
async fn poll_draft_list_skips_without_untrusted_preallocation_and_bounds_omitted_length() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &["chat-v2", "talk-polls-drafts"]).await;

    let mut entries = String::new();
    for _ in 0..50_000 {
        entries.push_str("0,");
    }
    entries.push_str(
        r#"{"id":"d1","question":"One real draft","options":["A","B"],"status":2,"resultMode":0,"maxVotes":1}"#,
    );
    let body = format!("[{entries}]");
    assert!(body.len() < 200_000);
    push_response(&queue, Response::ocs(&body));
    let drafts = client.fetch_poll_drafts("room-1").await.unwrap();
    assert_eq!(drafts.len(), 1);
    assert_eq!(drafts[0].id, "d1");
    assert!(drafts[0].draft);
    assert_eq!(drafts[0].options, ["A", "B"]);
    assert!(
        drafts.capacity() <= 8,
        "skipped non-objects must not preallocate output capacity: {}",
        drafts.capacity()
    );

    // Omitted Content-Length still enforces the GET response cap while streaming.
    let before = server.request_count();
    let mut oversized_read = Response::new(200);
    oversized_read.body = vec![b' '; MAX_JSON_RESPONSE_BYTES + 1];
    oversized_read.omit_length = true;
    push_response(&queue, oversized_read);
    let error = client.fetch_poll_drafts("room-1").await.unwrap_err();
    assert_eq!(error.category, ErrorCategory::ParseError);
    assert!(error.message.contains("size limit"));
    assert_eq!(server.request_count(), before + 1);

    // Omitted Content-Length also enforces the write response cap.
    let before = server.request_count();
    let mut oversized_write = Response::new(200);
    oversized_write.body = vec![b' '; MAX_WRITE_RESPONSE_BYTES + 1];
    oversized_write.omit_length = true;
    push_response(&queue, oversized_write);
    let error = client
        .vote_poll("room-1", "poll-1", vote_request(&[]))
        .await
        .unwrap_err();
    assert_eq!(error.category, ErrorCategory::ParseError);
    assert!(error.message.contains("size limit"));
    assert_eq!(server.request_count(), before + 1);
}
