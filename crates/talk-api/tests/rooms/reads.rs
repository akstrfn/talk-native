use crate::common::{AUTH, authenticated, fetch_participants, query_value, session_with_features};
use crate::support::{Response, TestServer, push_response};
use talk_api::{ErrorCategory, MAX_JSON_RESPONSE_BYTES};

#[tokio::test]
async fn breakout_rooms_and_participants_parse_routes_and_capability_gate() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &["breakout-rooms-v1"]).await;

    push_response(
        &queue,
        Response::ocs(
            r#"[
                {"id":"2","token":"br-1","displayName":"Breakout A","objectType":"room","objectId":"room-1","breakoutRoomMode":"2","breakoutRoomStatus":"pending"},
                42,
                {"token":"br-2","displayName":"Breakout B","hasCall":true}
            ]"#,
        ),
    );
    let rooms = client.fetch_breakout_rooms("room-1").await.unwrap();
    assert_eq!(rooms.len(), 2);
    assert_eq!(rooms[0].token, "br-1");
    assert_eq!(rooms[0].display_name, "Breakout A");
    assert_eq!(rooms[0].object_type, "room");
    assert_eq!(rooms[0].object_id, "room-1");
    assert_eq!(rooms[0].breakout_room_mode, "2");
    assert_eq!(rooms[0].breakout_room_status, "pending");
    assert!(rooms[1].has_active_call);
    let request = server.requests().last().unwrap().clone();
    assert_eq!(request.method, "GET");
    assert_eq!(
        request.target,
        "/ocs/v2.php/apps/spreed/api/v4/room/room-1/breakout-rooms?format=json"
    );
    assert_eq!(request.header("authorization"), Some(AUTH));

    push_response(
        &queue,
        Response::ocs(r#"{"breakoutRooms":[{"token":"br-3","displayName":"Wrapped"}]}"#),
    );
    let rooms = client.fetch_breakout_rooms("room-1").await.unwrap();
    assert_eq!(rooms.len(), 1);
    assert_eq!(rooms[0].token, "br-3");
    push_response(
        &queue,
        Response::json(200, r#"{"ocs":{"meta":{"status":"ok","statuscode":100}}}"#),
    );
    assert!(
        client
            .fetch_breakout_rooms("room-1")
            .await
            .unwrap()
            .is_empty()
    );
    push_response(&queue, Response::ocs("{}"));
    assert!(
        client
            .fetch_breakout_rooms("room-1")
            .await
            .unwrap()
            .is_empty()
    );
    for malformed in ["42", "null"] {
        push_response(&queue, Response::ocs(malformed));
        let error = client.fetch_breakout_rooms("room-1").await.unwrap_err();
        assert_eq!(error.category, ErrorCategory::ParseError, "{malformed}");
    }

    push_response(
        &queue,
        Response::ocs(
            r#"[
                {"attendeeId":"9","actorType":"users","actorId":"alice","displayName":"Alice","participantType":2,"sessionId":"sess-1","sessionIds":["sess-1","sess-2",7,""],"permissions":31,"attendeePermissions":3,"inCallFlags":5,"lastPing":1700000100,"status":"online","statusIcon":"check","statusMessage":"Ready","roomToken":"br-1","phoneNumber":"+1","callId":"call-1"},
                "skip"
            ]"#,
        ),
    );
    let participants = client
        .fetch_breakout_room_participants("room-1", fetch_participants(true))
        .await
        .unwrap();
    assert_eq!(participants.len(), 1);
    let participant = &participants[0];
    assert_eq!(participant.attendee_id, "9");
    assert_eq!(participant.actor_type, "users");
    assert_eq!(participant.actor_id, "alice");
    assert_eq!(participant.display_name, "Alice");
    assert_eq!(participant.participant_type, "2");
    assert_eq!(participant.session_id, "sess-1");
    assert_eq!(participant.session_ids, ["sess-1", "sess-2", "7"]);
    assert_eq!(participant.permissions, 31);
    assert_eq!(participant.attendee_permissions, 3);
    assert_eq!(participant.in_call_flags, 5);
    assert_eq!(participant.last_ping, Some(1_700_000_100));
    assert_eq!(participant.status, "online");
    assert_eq!(participant.status_icon, "check");
    assert_eq!(participant.status_message, "Ready");
    assert_eq!(participant.room_token, "br-1");
    assert_eq!(participant.phone_number, "+1");
    assert_eq!(participant.call_id, "call-1");
    let request = server.requests().last().unwrap().clone();
    assert_eq!(request.method, "GET");
    assert_eq!(
        request.target,
        "/ocs/v2.php/apps/spreed/api/v4/room/room-1/breakout-rooms/participants?format=json&includeStatus=1"
    );

    push_response(
        &queue,
        Response::ocs(
            r#"{"participants":[{"attendeeId":10,"inCall":4,"participantType":"moderator"}]}"#,
        ),
    );
    let participants = client
        .fetch_breakout_room_participants("room-1", fetch_participants(false))
        .await
        .unwrap();
    assert_eq!(participants.len(), 1);
    assert_eq!(participants[0].attendee_id, "10");
    assert_eq!(participants[0].participant_type, "moderator");
    assert_eq!(participants[0].in_call_flags, 4);
    let target = server.requests().last().unwrap().target.clone();
    assert_eq!(query_value(&target, "includeStatus"), Some("0"));
    push_response(
        &queue,
        Response::json(200, r#"{"ocs":{"meta":{"status":"ok","statuscode":100}}}"#),
    );
    assert!(
        client
            .fetch_breakout_room_participants("room-1", fetch_participants(false))
            .await
            .unwrap()
            .is_empty()
    );
    push_response(&queue, Response::ocs(r#"{"participants":"bad"}"#));
    assert!(
        client
            .fetch_breakout_room_participants("room-1", fetch_participants(false))
            .await
            .unwrap()
            .is_empty()
    );
    push_response(&queue, Response::ocs("42"));
    let error = client
        .fetch_breakout_room_participants("room-1", fetch_participants(false))
        .await
        .unwrap_err();
    assert_eq!(error.category, ErrorCategory::ParseError);

    // The second participant feature-gated method is also validated and gated.
    client
        .set_session(session_with_features(&server, &["chat-v2"]))
        .unwrap();
    let before = server.request_count();
    for (call, operation) in [
        (
            client.fetch_breakout_rooms("room-1").await.unwrap_err(),
            "fetch_breakout_rooms",
        ),
        (
            client
                .fetch_breakout_room_participants("room-1", fetch_participants(false))
                .await
                .unwrap_err(),
            "fetch_breakout_room_participants",
        ),
    ] {
        assert_eq!(call.category, ErrorCategory::UnsupportedFeature);
        assert_eq!(call.operation, operation);
    }
    assert_eq!(server.request_count(), before);

    // A fresh session with no cached capabilities auto-loads the feature first.
    client
        .set_session(session_with_features(&server, &[]))
        .unwrap();
    push_response(
        &queue,
        Response::ocs(r#"{"capabilities":{"spreed":{"features":["breakout-rooms-v1"]}}}"#),
    );
    push_response(&queue, Response::ocs("[]"));
    assert!(
        client
            .fetch_breakout_rooms("room-1")
            .await
            .unwrap()
            .is_empty()
    );
    let requests = server.requests();
    assert!(
        requests[requests.len() - 2]
            .target
            .starts_with("/ocs/v2.php/cloud/capabilities?")
    );
    assert!(client.supports("breakout-rooms-v1"));

    let before = server.request_count();
    let long_token = "x".repeat(256);
    for token in ["", ".", "..", "bad\nroom", long_token.as_str()] {
        for error in [
            client.fetch_breakout_rooms(token).await.unwrap_err(),
            client
                .fetch_breakout_room_participants(token, fetch_participants(false))
                .await
                .unwrap_err(),
            client
                .fetch_participants(token, fetch_participants(false))
                .await
                .unwrap_err(),
        ] {
            assert_eq!(
                error.category,
                ErrorCategory::InvalidRequest,
                "token {token:?}"
            );
        }
    }
    assert_eq!(server.request_count(), before);
}

#[tokio::test]
async fn participant_list_parsing_leniency_errors_redaction_and_queries() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &[]).await;

    push_response(
        &queue,
        Response::ocs(
            r#"[{"attendeeId":9,"actorType":"users","actorId":"alice","displayName":"Alice","participantType":2,"sessionId":"sess-1","permissions":31,"inCall":3,"lastPing":"1700000100"}]"#,
        ),
    );
    let participants = client
        .fetch_participants("alpha", fetch_participants(false))
        .await
        .unwrap();
    assert_eq!(participants.len(), 1);
    assert_eq!(participants[0].attendee_id, "9");
    assert_eq!(participants[0].participant_type, "2");
    assert_eq!(participants[0].in_call_flags, 3);
    assert_eq!(participants[0].last_ping, Some(1_700_000_100));
    let request = server.requests().last().unwrap().clone();
    assert_eq!(request.method, "GET");
    assert_eq!(
        request.target,
        "/ocs/v2.php/apps/spreed/api/v4/room/alpha/participants?format=json&includeStatus=0"
    );
    assert_eq!(request.header("authorization"), Some(AUTH));

    // The reference participant list is deliberately lenient about payload shape.
    push_response(
        &queue,
        Response::ocs(r#"{"participants":[{"attendeeId":"1","displayName":"Wrapped"}]}"#),
    );
    assert_eq!(
        client
            .fetch_participants("alpha", fetch_participants(false))
            .await
            .unwrap()
            .len(),
        1
    );
    push_response(
        &queue,
        Response::json(200, r#"{"ocs":{"meta":{"status":"ok","statuscode":100}}}"#),
    );
    assert!(
        client
            .fetch_participants("alpha", fetch_participants(false))
            .await
            .unwrap()
            .is_empty()
    );
    for body in ["42", "null", r#"{"participants":"bad"}"#] {
        push_response(&queue, Response::ocs(body));
        assert!(
            client
                .fetch_participants("alpha", fetch_participants(false))
                .await
                .unwrap()
                .is_empty(),
            "{body}"
        );
    }
    push_response(&queue, Response::json(200, r#"{"unexpected":true}"#));
    let error = client
        .fetch_participants("alpha", fetch_participants(false))
        .await
        .unwrap_err();
    assert_eq!(error.category, ErrorCategory::ParseError);
    push_response(
        &queue,
        Response::ocs_failure(200, 403, "SENTINEL_FORBIDDEN"),
    );
    let error = client
        .fetch_participants("alpha", fetch_participants(false))
        .await
        .unwrap_err();
    assert_eq!(error.category, ErrorCategory::ProtocolError);
    assert_eq!(error.ocs_status, Some(403));
    assert!(!format!("{error} {error:?}").contains("SENTINEL"));
    push_response(&queue, Response::text(404, "missing"));
    let error = client
        .fetch_participants("alpha", fetch_participants(false))
        .await
        .unwrap_err();
    assert_eq!(error.category, ErrorCategory::InvalidRequest);
    assert_eq!(error.http_status, Some(404));
    push_response(&queue, Response::text(500, "boom"));
    let error = client
        .fetch_participants("alpha", fetch_participants(false))
        .await
        .unwrap_err();
    assert_eq!(error.category, ErrorCategory::ServerError);
    assert!(error.retryable);
    push_response(&queue, Response::text(401, "denied"));
    let error = client
        .fetch_participants("alpha", fetch_participants(false))
        .await
        .unwrap_err();
    assert_eq!(error.category, ErrorCategory::AuthenticationFailed);
    assert!(!error.retryable);
    push_response(
        &queue,
        Response::new(200).declared_length(MAX_JSON_RESPONSE_BYTES as u64 + 1),
    );
    let error = client
        .fetch_participants("alpha", fetch_participants(false))
        .await
        .unwrap_err();
    assert_eq!(error.category, ErrorCategory::ParseError);
    assert!(error.message.contains("size limit"));

    // Debug output never exposes identities, sessions, contact details, status
    // or room tokens.
    push_response(
        &queue,
        Response::ocs(
            r#"[{"attendeeId":"SENTINEL_ATTENDEE","actorType":"SENTINEL_ACTOR_TYPE","actorId":"SENTINEL_ACTOR","displayName":"SENTINEL_DISPLAY","participantType":"SENTINEL_ROLE","sessionId":"SENTINEL_SESSION","sessionIds":["SENTINEL_SESSIONS"],"permissions":31,"attendeePermissions":3,"inCall":5,"lastPing":1700000100,"status":"SENTINEL_STATUS","statusIcon":"SENTINEL_ICON","statusMessage":"SENTINEL_MESSAGE","roomToken":"SENTINEL_ROOM","phoneNumber":"SENTINEL_PHONE","callId":"SENTINEL_CALL"}]"#,
        ),
    );
    let participants = client
        .fetch_participants("alpha", fetch_participants(true))
        .await
        .unwrap();
    let debug = format!("{:?}", participants[0]);
    assert!(
        !debug.contains("SENTINEL"),
        "leaked participant debug: {debug}"
    );
    let target = server.requests().last().unwrap().target.clone();
    assert_eq!(query_value(&target, "includeStatus"), Some("1"));
}

#[tokio::test]
async fn directory_search_keeps_only_exact_local_user_ids() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &[]).await;
    assert!(client.search_users("  ").await.is_err());
    assert_eq!(server.request_count(), 0);
    push_response(
        &queue,
        Response::ocs(
            r#"[
        {"source":"users","id":"u.51","label":"Zoë Smith"},
        {"source":"groups","id":"sales","label":"Zoë Smith"},
        {"source":"remotes","id":"remote"},
        {"source":"users","attendeeId":"bad"},
        {"source":"users","id":"u.51"},
        {"source":"users","id":" invalid "},
        {"source":"users","id":"u.63","label":"Zoë Smith"}
    ]"#,
        ),
    );
    let people = client.search_users(" Zoë S ").await.unwrap();
    assert_eq!(people.len(), 2);
    assert_eq!(people[0].id, "u.51");
    assert_eq!(people[1].id, "u.63");
    assert_eq!(people[0].label, "Zoë Smith");
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    let req = &requests[0];
    assert_eq!(
        req.target,
        "/ocs/v2.php/core/autocomplete/get?format=json&limit=12&search=Zo%C3%AB%20S&shareTypes%5B%5D=0"
    );
    assert_eq!(req.method, "GET");
    assert_eq!(req.header("authorization"), Some(AUTH));
}
