use crate::common::{AUTH, authenticated, configure_request, update_attendees_request};
use crate::support::{Response, TestServer, push_response};
use talk_api::ErrorCategory;

fn created_response(body: &str) -> Response {
    let mut response = Response::ocs(body);
    response.status = 201;
    response
}

#[tokio::test]
async fn breakout_routes_bodies_statuses_and_single_result_targets() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &["breakout-rooms-v1"]).await;

    push_response(
        &queue,
        created_response(
            r#"[
                {"id":"2","token":"br-1","displayName":"Breakout A","objectType":"room","objectId":"room-1","breakoutRoomMode":"2"},
                42
            ]"#,
        ),
    );
    let configured = client
        .configure_breakout_rooms("a/b", configure_request(2, 3, &[("9", 1), ("10", 2)]))
        .await
        .unwrap();
    assert_eq!(configured.len(), 1);
    assert_eq!(configured[0].token, "br-1");
    assert_eq!(configured[0].breakout_room_mode, "2");
    let request = server.requests().last().unwrap().clone();
    assert_eq!(request.method, "POST");
    assert_eq!(
        request.target,
        "/ocs/v2.php/apps/spreed/api/v1/breakout-rooms/a%2Fb?format=json"
    );
    assert_eq!(
        request.body_text(),
        r#"{"mode":2,"amount":3,"attendeeMap":"{\"10\":2,\"9\":1}"}"#
    );
    let body = request.json();
    assert!(body["attendeeMap"].is_string());
    let inner: serde_json::Value =
        serde_json::from_str(body["attendeeMap"].as_str().unwrap()).unwrap();
    assert_eq!(inner, serde_json::json!({"10": 2, "9": 1}));
    assert_eq!(request.header("authorization"), Some(AUTH));

    push_response(
        &queue,
        Response::ocs(r#"{"rooms":[{"id":"2","token":"br-1","displayName":"Wrapped"}]}"#),
    );
    let configured = client
        .configure_breakout_rooms("room-1", configure_request(1, 2, &[]))
        .await
        .unwrap();
    assert_eq!(configured.len(), 1);
    let request = server.requests().last().unwrap().clone();
    assert_eq!(
        request.target,
        "/ocs/v2.php/apps/spreed/api/v1/breakout-rooms/room-1?format=json"
    );
    assert_eq!(request.body_text(), r#"{"mode":1,"amount":2}"#);

    push_response(&queue, Response::ocs("[]"));
    client
        .configure_breakout_rooms("room-1", configure_request(2, 2, &[("a\"b", 2)]))
        .await
        .unwrap();
    let body = server.requests().last().unwrap().json();
    let map = body["attendeeMap"]
        .as_str()
        .expect("attendeeMap is JSON string");
    assert_eq!(map, r#"{"a\"b":2}"#);

    push_response(
        &queue,
        Response::ocs(r#"{"id":"1","token":"room-1","displayName":"Parent Room"}"#),
    );
    let removed = client.remove_breakout_rooms("room-1").await.unwrap();
    assert_eq!(removed.token, "room-1");
    let request = server.requests().last().unwrap().clone();
    assert_eq!(request.method, "DELETE");
    assert_eq!(
        request.target,
        "/ocs/v2.php/apps/spreed/api/v1/breakout-rooms/room-1?format=json"
    );
    assert!(request.body.is_empty());
    assert_eq!(request.header("authorization"), Some(AUTH));

    push_response(
        &queue,
        created_response(
            r#"[
                {"id":"2","token":"br-1","displayName":"Breakout A"}
            ]"#,
        ),
    );
    let broadcast = client
        .broadcast_breakout_rooms_message("room-1", "Heads up")
        .await
        .unwrap();
    assert_eq!(broadcast.len(), 1);
    let request = server.requests().last().unwrap().clone();
    assert_eq!(request.method, "POST");
    assert_eq!(
        request.target,
        "/ocs/v2.php/apps/spreed/api/v1/breakout-rooms/room-1/broadcast?format=json"
    );
    assert_eq!(request.body_text(), r#"{"message":"Heads up"}"#);
    assert_eq!(request.header("authorization"), Some(AUTH));

    push_response(
        &queue,
        Response::ocs(
            r#"[{"id":"2","token":"br-1","displayName":"Breakout A"},{"id":"3","token":"br-2"}]"#,
        ),
    );
    let remapped = client
        .update_breakout_room_attendees("room-1", update_attendees_request(&[("9", 2)]))
        .await
        .unwrap();
    assert_eq!(remapped.len(), 2);
    let request = server.requests().last().unwrap().clone();
    assert_eq!(request.method, "POST");
    assert_eq!(
        request.target,
        "/ocs/v2.php/apps/spreed/api/v1/breakout-rooms/room-1/attendees?format=json"
    );
    assert_eq!(request.body_text(), r#"{"attendeeMap":"{\"9\":2}"}"#);
    assert!(request.json()["attendeeMap"].is_string());

    push_response(
        &queue,
        Response::ocs(
            r#"{"id":"2","token":"br-1","displayName":"Breakout A","breakoutRoomStatus":"needs-assistance"}"#,
        ),
    );
    let requested = client
        .request_breakout_room_assistance("br-1")
        .await
        .unwrap();
    assert_eq!(requested.token, "br-1");
    assert_eq!(requested.breakout_room_status, "needs-assistance");
    let request = server.requests().last().unwrap().clone();
    assert_eq!(request.method, "POST");
    assert_eq!(
        request.target,
        "/ocs/v2.php/apps/spreed/api/v1/breakout-rooms/br-1/request-assistance?format=json"
    );
    assert!(request.body.is_empty());
    assert_eq!(request.header("authorization"), Some(AUTH));

    push_response(
        &queue,
        Response::ocs(
            r#"{"id":"2","token":"br-1","displayName":"Breakout A","breakoutRoomStatus":"0"}"#,
        ),
    );
    let reset = client.reset_breakout_room_assistance("br-1").await.unwrap();
    assert_eq!(reset.token, "br-1");
    let request = server.requests().last().unwrap().clone();
    assert_eq!(request.method, "DELETE");
    assert_eq!(
        request.target,
        "/ocs/v2.php/apps/spreed/api/v1/breakout-rooms/br-1/request-assistance?format=json"
    );
    assert!(request.body.is_empty());

    push_response(
        &queue,
        Response::ocs(r#"[{"id":"2","token":"br-1","displayName":"Breakout A","hasCall":true}]"#),
    );
    let started = client.start_breakout_rooms("room-1").await.unwrap();
    assert!(started[0].has_active_call);
    let request = server.requests().last().unwrap().clone();
    assert_eq!(request.method, "POST");
    assert_eq!(
        request.target,
        "/ocs/v2.php/apps/spreed/api/v1/breakout-rooms/room-1/rooms?format=json"
    );
    assert!(request.body.is_empty());

    push_response(
        &queue,
        Response::ocs(r#"[{"id":"2","token":"br-1","displayName":"Breakout A","hasCall":false}]"#),
    );
    let stopped = client.stop_breakout_rooms("room-1").await.unwrap();
    assert!(!stopped[0].has_active_call);
    let request = server.requests().last().unwrap().clone();
    assert_eq!(request.method, "DELETE");
    assert_eq!(
        request.target,
        "/ocs/v2.php/apps/spreed/api/v1/breakout-rooms/room-1/rooms?format=json"
    );
    assert!(request.body.is_empty());

    push_response(
        &queue,
        Response::ocs(
            r#"{"id":"3","token":"br-2","displayName":"Breakout B","objectId":"room-1"}"#,
        ),
    );
    let switched = client.switch_breakout_room("café", "br-2").await.unwrap();
    assert_eq!(switched.token, "br-2");
    assert_eq!(switched.object_id, "room-1");
    let request = server.requests().last().unwrap().clone();
    assert_eq!(request.method, "POST");
    assert_eq!(
        request.target,
        "/ocs/v2.php/apps/spreed/api/v1/breakout-rooms/caf%C3%A9/switch?format=json"
    );
    assert_eq!(request.body_text(), r#"{"target":"br-2"}"#);
    assert_eq!(request.header("authorization"), Some(AUTH));
}

#[tokio::test]
async fn breakout_single_results_require_exact_room_or_target() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &["breakout-rooms-v1"]).await;

    for body in [
        r#"{"id":"1","token":"other"}"#,
        r#"{"id":"1"}"#,
        r#"{"token":" room-1 "}"#,
        "42",
        "[]",
    ] {
        let before = server.request_count();
        push_response(&queue, Response::ocs(body));
        let error = client.remove_breakout_rooms("room-1").await.unwrap_err();
        assert_eq!(error.category, ErrorCategory::ParseError, "remove {body}");
        assert_eq!(error.operation, "remove_breakout_rooms");
        assert_eq!(server.request_count(), before + 1);
    }
    for (operation, body, token) in [
        (
            "request_breakout_room_assistance",
            r#"{"id":"1","token":"room-1"}"#,
            "br-1",
        ),
        (
            "reset_breakout_room_assistance",
            r#"{"id":"1","token":"other"}"#,
            "br-1",
        ),
    ] {
        push_response(&queue, Response::ocs(body));
        let error = if operation == "request_breakout_room_assistance" {
            client
                .request_breakout_room_assistance(token)
                .await
                .unwrap_err()
        } else {
            client
                .reset_breakout_room_assistance(token)
                .await
                .unwrap_err()
        };
        assert_eq!(error.category, ErrorCategory::ParseError, "{operation}");
        assert_eq!(error.operation, operation);
    }
    for body in [
        r#"{"id":"1","token":"room-1"}"#,
        r#"{"id":"1","token":"br-3"}"#,
        r#"{"id":"1"}"#,
        r#"{"token":" br-2 "}"#,
        "42",
    ] {
        push_response(&queue, Response::ocs(body));
        let error = client
            .switch_breakout_room("room-1", "br-2")
            .await
            .unwrap_err();
        assert_eq!(error.category, ErrorCategory::ParseError, "switch {body}");
        assert_eq!(error.operation, "switch_breakout_room");
    }
    push_response(&queue, Response::new(204));
    let error = client
        .switch_breakout_room("room-1", "br-2")
        .await
        .unwrap_err();
    assert_eq!(error.category, ErrorCategory::ParseError);

    push_response(&queue, Response::ocs(r#"{"id":"1","token":"br-1"}"#));
    assert_eq!(
        client
            .request_breakout_room_assistance("br-1")
            .await
            .unwrap()
            .token,
        "br-1"
    );
    push_response(&queue, Response::ocs(r#"{"id":"1","token":"br-1"}"#));
    assert_eq!(
        client
            .reset_breakout_room_assistance("br-1")
            .await
            .unwrap()
            .token,
        "br-1"
    );
    push_response(&queue, Response::ocs(r#"{"id":"3","token":"br-2"}"#));
    assert_eq!(
        client
            .switch_breakout_room("room-1", "br-2")
            .await
            .unwrap()
            .token,
        "br-2"
    );
}

#[tokio::test]
async fn breakout_list_shapes_missing_data_and_invalid_tokens() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &["breakout-rooms-v1"]).await;

    push_response(
        &queue,
        Response::json(200, r#"{"ocs":{"meta":{"status":"ok","statuscode":100}}}"#),
    );
    assert!(
        client
            .start_breakout_rooms("room-1")
            .await
            .unwrap()
            .is_empty()
    );

    push_response(&queue, Response::ocs("{}"));
    assert!(
        client
            .stop_breakout_rooms("room-1")
            .await
            .unwrap()
            .is_empty()
    );

    for key in ["conversations", "rooms", "breakoutRooms", "breakout-rooms"] {
        let body = format!(r#"{{"{key}":[{{"token":"br-1"}},42]}}"#);
        push_response(&queue, Response::ocs(&body));
        let rooms = client
            .configure_breakout_rooms("room-1", configure_request(1, 1, &[]))
            .await
            .unwrap();
        assert_eq!(rooms.len(), 1, "{key}");
        assert_eq!(rooms[0].token, "br-1");
    }

    for body in ["42", "null"] {
        push_response(&queue, Response::ocs(body));
        let error = client
            .configure_breakout_rooms("room-1", configure_request(1, 1, &[]))
            .await
            .unwrap_err();
        assert_eq!(error.category, ErrorCategory::ParseError, "{body}");
    }
    for body in [
        r#"[{"token":" br-1 "}]"#.to_owned(),
        r#"[{"id":"1"}]"#.to_owned(),
        r#"[{"token":"bad\nroom"}]"#.to_owned(),
        format!("[{{\"token\":\"{}\"}}]", "t".repeat(256)),
    ] {
        push_response(&queue, Response::ocs(&body));
        let error = client.start_breakout_rooms("room-1").await.unwrap_err();
        assert_eq!(error.category, ErrorCategory::ParseError, "{body}");
        assert_eq!(error.operation, "start_breakout_rooms");
    }
}

#[tokio::test]
async fn breakout_validation_feature_gates_and_preflight_autoload() {
    let (server, _queue) = TestServer::queued().await;
    let client = authenticated(&server, &["breakout-rooms-v1", "chat-v2"]).await;
    let long_token = "t".repeat(256);
    let long_target = "b".repeat(256);

    for token in [
        "",
        ".",
        "..",
        " room-1",
        "room-1 ",
        "bad\nroom",
        long_token.as_str(),
    ] {
        for error in [
            client
                .configure_breakout_rooms(token, configure_request(1, 1, &[]))
                .await
                .unwrap_err(),
            client.remove_breakout_rooms(token).await.unwrap_err(),
            client
                .broadcast_breakout_rooms_message(token, "message")
                .await
                .unwrap_err(),
            client
                .update_breakout_room_attendees(token, update_attendees_request(&[("9", 1)]))
                .await
                .unwrap_err(),
            client
                .request_breakout_room_assistance(token)
                .await
                .unwrap_err(),
            client
                .reset_breakout_room_assistance(token)
                .await
                .unwrap_err(),
            client.start_breakout_rooms(token).await.unwrap_err(),
            client.stop_breakout_rooms(token).await.unwrap_err(),
            client
                .switch_breakout_room(token, "br-2")
                .await
                .unwrap_err(),
        ] {
            assert_eq!(error.category, ErrorCategory::InvalidRequest, "{token:?}");
            assert!(!error.retryable);
        }
    }
    for target in [
        "",
        ".",
        "..",
        " br-2",
        "br-2 ",
        "bad\ntarget",
        long_target.as_str(),
    ] {
        let error = client
            .switch_breakout_room("room-1", target)
            .await
            .unwrap_err();
        assert_eq!(error.category, ErrorCategory::InvalidRequest, "{target:?}");
    }
    for (mode, amount) in [
        (0, 1),
        (-1, 1),
        (i32::MIN, 1),
        (1, 0),
        (1, -5),
        (1, i32::MIN),
    ] {
        let error = client
            .configure_breakout_rooms("room-1", configure_request(mode, amount, &[]))
            .await
            .unwrap_err();
        assert_eq!(
            error.category,
            ErrorCategory::InvalidRequest,
            "{mode}/{amount}"
        );
    }
    assert_eq!(
        client
            .update_breakout_room_attendees("room-1", update_attendees_request(&[]))
            .await
            .unwrap_err()
            .category,
        ErrorCategory::InvalidRequest
    );
    assert_eq!(
        client
            .broadcast_breakout_rooms_message("room-1", "")
            .await
            .unwrap_err()
            .category,
        ErrorCategory::InvalidRequest
    );
    assert_eq!(server.request_count(), 0);

    // Validation happens before the capability gate.
    let denied = authenticated(&server, &["chat-v2"]).await;
    assert_eq!(
        denied
            .configure_breakout_rooms("room-1", configure_request(0, 1, &[]))
            .await
            .unwrap_err()
            .category,
        ErrorCategory::InvalidRequest
    );
    assert_eq!(
        denied
            .broadcast_breakout_rooms_message("room-1", "")
            .await
            .unwrap_err()
            .category,
        ErrorCategory::InvalidRequest
    );
    for error in [
        denied
            .configure_breakout_rooms("room-1", configure_request(1, 1, &[]))
            .await
            .unwrap_err(),
        denied.remove_breakout_rooms("room-1").await.unwrap_err(),
        denied
            .broadcast_breakout_rooms_message("room-1", "message")
            .await
            .unwrap_err(),
        denied
            .update_breakout_room_attendees("room-1", update_attendees_request(&[("9", 1)]))
            .await
            .unwrap_err(),
        denied
            .request_breakout_room_assistance("br-1")
            .await
            .unwrap_err(),
        denied
            .reset_breakout_room_assistance("br-1")
            .await
            .unwrap_err(),
        denied.start_breakout_rooms("room-1").await.unwrap_err(),
        denied.stop_breakout_rooms("room-1").await.unwrap_err(),
        denied
            .switch_breakout_room("room-1", "br-2")
            .await
            .unwrap_err(),
    ] {
        assert_eq!(error.category, ErrorCategory::UnsupportedFeature);
    }
    assert_eq!(server.request_count(), 0);

    let (fresh_server, fresh_queue) = TestServer::queued().await;
    let fresh = authenticated(&fresh_server, &[]).await;
    push_response(
        &fresh_queue,
        Response::ocs(r#"{"capabilities":{"spreed":{"features":["breakout-rooms-v1"]}}}"#),
    );
    push_response(&fresh_queue, Response::ocs("[]"));
    fresh
        .configure_breakout_rooms("room-1", configure_request(1, 1, &[("9", 2)]))
        .await
        .unwrap();
    let requests = fresh_server.requests();
    assert_eq!(requests.len(), 2);
    assert!(
        requests[0]
            .target
            .starts_with("/ocs/v2.php/cloud/capabilities?")
    );
    assert_eq!(
        requests[1].target,
        "/ocs/v2.php/apps/spreed/api/v1/breakout-rooms/room-1?format=json"
    );
    assert!(
        fresh
            .cached_capabilities()
            .unwrap()
            .supports("breakout-rooms-v1")
    );
    push_response(&fresh_queue, Response::ocs("[]"));
    fresh.stop_breakout_rooms("room-1").await.unwrap();
    assert_eq!(fresh_server.request_count(), 3);

    let (deny_server, deny_queue) = TestServer::queued().await;
    let deny = authenticated(&deny_server, &[]).await;
    push_response(
        &deny_queue,
        Response::ocs(r#"{"capabilities":{"spreed":{"features":["chat-v2"]}}}"#),
    );
    let error = deny.start_breakout_rooms("room-1").await.unwrap_err();
    assert_eq!(error.category, ErrorCategory::UnsupportedFeature);
    assert_eq!(error.operation, "start_breakout_rooms");
    assert_eq!(deny_server.request_count(), 1);

    let unauth =
        talk_api::Client::new(talk_api::Installation::parse(&server.base_url()).unwrap()).unwrap();
    assert_eq!(
        unauth
            .start_breakout_rooms("room-1")
            .await
            .unwrap_err()
            .category,
        ErrorCategory::InvalidRequest
    );
    assert_eq!(server.request_count(), 0);
}
