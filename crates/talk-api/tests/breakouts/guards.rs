use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::common::{
    authenticated, configure_request, session_with_features, update_attendees_request,
};
use crate::support::{Reply, Response, TestServer, push_reply, push_response};
use talk_api::{ApiError, Client, ConfigureBreakoutRooms, ErrorCategory, MAX_WRITE_RESPONSE_BYTES};
use tokio::sync::oneshot;

#[derive(Clone, Copy, Debug)]
enum BreakoutOp {
    Configure,
    Remove,
    Broadcast,
    UpdateAttendees,
    RequestAssistance,
    ResetAssistance,
    Start,
    Stop,
    Switch,
}

const ALL_OPS: [BreakoutOp; 9] = [
    BreakoutOp::Configure,
    BreakoutOp::Remove,
    BreakoutOp::Broadcast,
    BreakoutOp::UpdateAttendees,
    BreakoutOp::RequestAssistance,
    BreakoutOp::ResetAssistance,
    BreakoutOp::Start,
    BreakoutOp::Stop,
    BreakoutOp::Switch,
];

impl BreakoutOp {
    fn name(self) -> &'static str {
        match self {
            Self::Configure => "configure_breakout_rooms",
            Self::Remove => "remove_breakout_rooms",
            Self::Broadcast => "broadcast_breakout_rooms_message",
            Self::UpdateAttendees => "update_breakout_room_attendees",
            Self::RequestAssistance => "request_breakout_room_assistance",
            Self::ResetAssistance => "reset_breakout_room_assistance",
            Self::Start => "start_breakout_rooms",
            Self::Stop => "stop_breakout_rooms",
            Self::Switch => "switch_breakout_room",
        }
    }

    fn is_list(self) -> bool {
        matches!(
            self,
            Self::Configure | Self::Broadcast | Self::UpdateAttendees | Self::Start | Self::Stop
        )
    }
}

async fn invoke(client: &Client, op: BreakoutOp) -> Result<(), ApiError> {
    match op {
        BreakoutOp::Configure => client
            .configure_breakout_rooms("room-1", configure_request(1, 2, &[("9", 1)]))
            .await
            .map(|_| ()),
        BreakoutOp::Remove => client.remove_breakout_rooms("room-1").await.map(|_| ()),
        BreakoutOp::Broadcast => client
            .broadcast_breakout_rooms_message("room-1", "message")
            .await
            .map(|_| ()),
        BreakoutOp::UpdateAttendees => client
            .update_breakout_room_attendees("room-1", update_attendees_request(&[("9", 2)]))
            .await
            .map(|_| ()),
        BreakoutOp::RequestAssistance => client
            .request_breakout_room_assistance("br-1")
            .await
            .map(|_| ()),
        BreakoutOp::ResetAssistance => client
            .reset_breakout_room_assistance("br-1")
            .await
            .map(|_| ()),
        BreakoutOp::Start => client.start_breakout_rooms("room-1").await.map(|_| ()),
        BreakoutOp::Stop => client.stop_breakout_rooms("room-1").await.map(|_| ()),
        BreakoutOp::Switch => client
            .switch_breakout_room("room-1", "br-2")
            .await
            .map(|_| ()),
    }
}

#[tokio::test]
async fn breakout_preflight_session_replacement_cancels_and_isolates() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &[]).await;
    let (started_tx, started_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    let disconnected = Arc::new(AtomicBool::new(false));
    push_reply(
        &queue,
        Reply::Hold {
            response: Response::ocs(
                r#"{"capabilities":{"spreed":{"features":["breakout-rooms-v1"]}}}"#,
            ),
            started: Some(started_tx),
            release: Some(release_rx),
            disconnected,
        },
    );
    let mut future = Box::pin(client.start_breakout_rooms("room-1"));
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
    assert_eq!(error.operation, "start_breakout_rooms");
    assert_eq!(server.request_count(), 1);
    let cached = client.cached_capabilities().unwrap();
    assert!(cached.supports("chat-v2"));
    assert!(!cached.supports("breakout-rooms-v1"));
}

#[tokio::test]
async fn breakout_held_write_cancels_without_replay() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &["breakout-rooms-v1"]).await;
    let (started_tx, started_rx) = oneshot::channel();
    let disconnected = Arc::new(AtomicBool::new(false));
    push_reply(
        &queue,
        Reply::hold(
            Response::ocs(r#"{"id":"3","token":"br-2"}"#),
            Some(started_tx),
            Arc::clone(&disconnected),
        ),
    );
    let mut future = Box::pin(client.switch_breakout_room("room-1", "br-2"));
    tokio::select! {
        _ = &mut future => panic!("held switch write completed unexpectedly"),
        started = started_rx => started.expect("hold signal"),
    }
    drop(future);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while !disconnected.load(Ordering::SeqCst) && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(disconnected.load(Ordering::SeqCst));
    assert_eq!(server.request_count(), 1);

    push_response(&queue, Response::ocs(r#"{"id":"3","token":"br-2"}"#));
    client.switch_breakout_room("room-1", "br-2").await.unwrap();
    assert_eq!(server.request_count(), 2);
}

#[tokio::test]
async fn breakout_status_denials_malformed_and_no_replay_per_method() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &["breakout-rooms-v1"]).await;

    for op in ALL_OPS {
        let cases: [(&str, Response, ErrorCategory, Option<u16>); 5] = [
            (
                "401",
                Response::text(401, "unauthorized"),
                ErrorCategory::AuthenticationFailed,
                Some(401),
            ),
            (
                "403",
                Response::text(403, "forbidden"),
                ErrorCategory::AuthorizationFailed,
                Some(403),
            ),
            (
                "404",
                Response::text(404, "missing"),
                ErrorCategory::InvalidRequest,
                Some(404),
            ),
            (
                "429",
                Response::text(429, "slow"),
                ErrorCategory::InvalidRequest,
                Some(429),
            ),
            (
                "500",
                Response::text(500, "boom"),
                ErrorCategory::ServerError,
                Some(500),
            ),
        ];
        for (label, response, category, status) in cases {
            let before = server.request_count();
            push_response(&queue, response);
            let error = invoke(&client, op).await.unwrap_err();
            assert_eq!(error.category, category, "{} {label}", op.name());
            assert_eq!(error.operation, op.name(), "{} {label}", op.name());
            assert_eq!(error.http_status, status, "{} {label}", op.name());
            assert!(!error.retryable, "{} {label}", op.name());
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
        assert!(!error.retryable);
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

        let before = server.request_count();
        push_response(
            &queue,
            Response::ocs(r#"{"ocs":{"meta":{"status":"ok","statuscode":100}}}"#),
        );
        if op.is_list() {
            invoke(&client, op).await.unwrap();
            assert_eq!(server.request_count(), before + 1);
        } else {
            let error = invoke(&client, op).await.unwrap_err();
            assert_eq!(error.category, ErrorCategory::ParseError, "{}", op.name());
            assert_eq!(error.operation, op.name());
            assert_eq!(server.request_count(), before + 1);
        }

        for body in ["42", "[]"] {
            if op.is_list() && body == "[]" {
                push_response(&queue, Response::ocs(body));
                invoke(&client, op).await.unwrap();
                continue;
            }
            let before = server.request_count();
            push_response(&queue, Response::ocs(body));
            let error = invoke(&client, op).await.unwrap_err();
            assert_eq!(
                error.category,
                ErrorCategory::ParseError,
                "{} {body}",
                op.name()
            );
            assert_eq!(error.operation, op.name());
            assert_eq!(server.request_count(), before + 1);
        }

        let before = server.request_count();
        push_response(&queue, Response::ocs(r#"[{"token":" br-1 "}]"#));
        let error = invoke(&client, op).await.unwrap_err();
        assert_eq!(error.category, ErrorCategory::ParseError, "{}", op.name());
        assert_eq!(error.operation, op.name());
        assert_eq!(server.request_count(), before + 1);

        let before = server.request_count();
        push_response(
            &queue,
            Response::new(200).declared_length(MAX_WRITE_RESPONSE_BYTES as u64 + 1),
        );
        let error = invoke(&client, op).await.unwrap_err();
        assert_eq!(error.category, ErrorCategory::ParseError, "{}", op.name());
        assert!(error.message.contains("size limit"));
        assert_eq!(server.request_count(), before + 1);
    }
}

#[tokio::test]
async fn breakout_debug_redacts_request_attendee_identities() {
    let mut configure = ConfigureBreakoutRooms::default();
    configure.mode = 2;
    configure.amount = 3;
    configure
        .attendee_map
        .insert("SENTINEL_ATTENDEE_A".to_owned(), 1);
    configure
        .attendee_map
        .insert("SENTINEL_ATTENDEE_B".to_owned(), 2);
    let update = update_attendees_request(&[("SENTINEL_ATTENDEE_C", 3)]);
    for debug in [format!("{configure:?}"), format!("{update:?}")] {
        assert!(!debug.contains("SENTINEL"), "{debug}");
    }
    assert!(!format!("{configure:?}").contains("ATTENDEE"));
}

impl BreakoutOp {
    fn expected_room(self) -> &'static str {
        match self {
            Self::Remove => "room-1",
            Self::RequestAssistance | Self::ResetAssistance => "br-1",
            Self::Switch => "br-2",
            _ => "",
        }
    }
}

#[tokio::test]
async fn breakout_mutation_results_reject_duplicates_and_conflicting_aliases() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &["breakout-rooms-v1"]).await;

    for op in ALL_OPS {
        if op.is_list() {
            push_response(
                &queue,
                Response::ocs(
                    r#"[42,{"id":"2","token":"br-1","conversationToken":"br-1","roomToken":"br-1","displayName":"Breakout A"}]"#,
                ),
            );
            invoke(&client, op).await.unwrap();

            for body in [
                r#"[{"token":"br-1"},{"token":"br-1"}]"#,
                r#"[{"token":"br-1","roomToken":"br-1"},{"token":"br-1","conversationToken":"br-1"}]"#,
                r#"[{"token":"br-1","roomToken":"other"}]"#,
                r#"[{"token":"br-1","conversationToken":"other"}]"#,
                r#"[{"token":"br-1","conversationToken":"br-1","roomToken":"other"}]"#,
                r#"[{"token":"br-1","roomToken":5}]"#,
                r#"[{"token":"br-1","conversationToken":null}]"#,
                r#"[{"token":"br-1","conversationToken":["br-1"]}]"#,
            ] {
                let before = server.request_count();
                push_response(&queue, Response::ocs(body));
                let error = invoke(&client, op).await.unwrap_err();
                assert_eq!(
                    error.category,
                    ErrorCategory::ParseError,
                    "{} {body}",
                    op.name()
                );
                assert_eq!(error.operation, op.name());
                assert_eq!(server.request_count(), before + 1);
            }
        } else {
            let expected = op.expected_room();
            let accepted = format!(
                r#"{{"id":"3","token":"{expected}","conversationToken":"{expected}","roomToken":"{expected}","objectId":"room-1"}}"#
            );
            push_response(&queue, Response::ocs(&accepted));
            invoke(&client, op).await.unwrap();

            let mut bad_bodies = vec![
                format!(r#"{{"token":"{expected}","roomToken":"other"}}"#),
                format!(r#"{{"token":"{expected}","conversationToken":"other"}}"#),
                format!(
                    r#"{{"token":"{expected}","conversationToken":"{expected}","roomToken":"other"}}"#
                ),
                format!(r#"{{"token":"{expected}","roomToken":5}}"#),
                format!(r#"{{"token":"{expected}","conversationToken":null}}"#),
                format!(r#"{{"token":"{expected}","conversationToken":["{expected}"]}}"#),
            ];
            if matches!(op, BreakoutOp::Switch) {
                bad_bodies.push(
                    r#"{"token":"br-2","roomToken":"room-1","objectId":"room-1"}"#.to_owned(),
                );
            }
            for body in bad_bodies {
                let before = server.request_count();
                push_response(&queue, Response::ocs(&body));
                let error = invoke(&client, op).await.unwrap_err();
                assert_eq!(
                    error.category,
                    ErrorCategory::ParseError,
                    "{} {body}",
                    op.name()
                );
                assert_eq!(error.operation, op.name());
                assert_eq!(server.request_count(), before + 1);
            }
        }
    }
}
