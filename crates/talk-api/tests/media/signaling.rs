use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::common::{
    AUTH, authenticated, authenticated_at, query_value, session_with_credentials,
    session_with_features,
};
use crate::support::{Reply, ReplyQueue, Response, TestServer, push_reply, push_response};
use talk_api::{ApiError, Client, ErrorCategory, Installation, MAX_SIGNALING_RESPONSE_BYTES};
use tokio::sync::oneshot;

async fn expect_signaling_error(
    server: &TestServer,
    queue: &ReplyQueue,
    client: &Client,
    response: Response,
) -> ApiError {
    let before = server.request_count();
    push_response(queue, response);
    let error = client.fetch_signaling_settings("room-1").await.unwrap_err();
    assert_eq!(error.operation, "fetch_signaling_settings");
    assert_eq!(server.request_count(), before + 1);
    error
}

#[tokio::test]
async fn signaling_route_query_and_reference_fixture_parse() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &[]);

    push_response(
        &queue,
        Response::ocs(
            r#"{"signalingMode":"internal","userId":"alice","server":"wss://signal.example/ws","ticket":"ticket-1","stunservers":["stun:example.org"],"turnservers":[{"server":"turn:example.org","username":"u","credential":"c"}],"sipDialinInfo":"dial-in","helloAuthParams":{"2.0":{"token":"jwt"}}}"#,
        ),
    );
    let settings = client.fetch_signaling_settings("room-1").await.unwrap();
    assert_eq!(settings.conversation_token, "room-1");
    assert_eq!(settings.signaling_mode, "internal");
    assert_eq!(settings.user_id, "alice");
    assert!(!settings.hide_warning);
    assert_eq!(settings.server, "wss://signal.example/ws");
    assert_eq!(settings.ticket, "ticket-1");
    assert_eq!(settings.stun_servers, ["stun:example.org"]);
    assert_eq!(settings.turn_servers.len(), 1);
    assert_eq!(settings.turn_servers[0].urls, ["turn:example.org"]);
    assert_eq!(settings.turn_servers[0].username, "u");
    assert_eq!(settings.turn_servers[0].credential, "c");
    assert_eq!(settings.sip_dialin_info, "dial-in");
    assert_eq!(settings.hello_auth_params.len(), 1);
    assert_eq!(settings.hello_auth_params[0].version, "2.0");
    assert_eq!(
        settings.hello_auth_params[0].parameters.get("token"),
        Some(&"jwt".to_owned())
    );

    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(request.method, "GET");
    assert_eq!(
        request.target,
        "/ocs/v2.php/apps/spreed/api/v3/signaling/settings?format=json&token=room-1"
    );
    assert_eq!(request.header("authorization"), Some(AUTH));
    assert_eq!(request.header("accept"), Some("application/json"));
    assert_eq!(request.header("content-type"), Some("application/json"));
    assert!(request.body.is_empty());

    let (pather, pqueue) = TestServer::queued().await;
    let pathed = authenticated_at(&pather, "nextcloud", &[]);
    push_response(&pqueue, Response::ocs("{}"));
    let settings = pathed.fetch_signaling_settings("café/room").await.unwrap();
    assert_eq!(settings.conversation_token, "café/room");
    let target = &pather.requests()[0].target;
    assert_eq!(
        target,
        "/nextcloud/ocs/v2.php/apps/spreed/api/v3/signaling/settings?format=json&token=caf%C3%A9%2Froom"
    );
    assert_eq!(query_value(target, "token"), Some("caf%C3%A9%2Froom"));
}

#[tokio::test]
async fn signaling_parses_real_upstream_aliases_and_hello_auth_forms() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &[]);

    push_response(
        &queue,
        Response::ocs(
            r#"{
                "mode":"external",
                "userid":"alice-identity",
                "hideWarning":true,
                "server":"wss://signal.example/ws",
                "ticket":"  ticket-keep  ",
                "sipDialinInfo":"+1555 keep ",
                "stunservers":["stun:flat.example:3478",{"urls":["stun:a.example:3478","stuns:b.example:5349"]}],
                "turnservers":[
                    {"urls":["turn:turn.example:3478?transport=udp","turn:turn.example:3478?transport=tcp"],"username":"  u1  ","credential":"  c1  "},
                    {"server":"turn:two.example","username":"u2","password":"p2"},
                    {"url":"turns:three.example:5349","credential":"c3","password":"ignored"}
                ],
                "helloAuthParams":[
                    {"version":"2.0","token":"  jwt  ","nonce":123,"flag":true},
                    {"version":"1.0","token":"legacy"}
                ]
            }"#,
        ),
    );
    let settings = client.fetch_signaling_settings("room-1").await.unwrap();
    assert_eq!(settings.signaling_mode, "external");
    assert_eq!(settings.user_id, "alice-identity");
    assert!(settings.hide_warning);
    assert_eq!(settings.server, "wss://signal.example/ws");
    assert_eq!(settings.ticket, "  ticket-keep  ");
    assert_eq!(settings.sip_dialin_info, "+1555 keep ");
    assert_eq!(
        settings.stun_servers,
        [
            "stun:flat.example:3478",
            "stun:a.example:3478",
            "stuns:b.example:5349"
        ]
    );
    assert_eq!(settings.turn_servers.len(), 3);
    assert_eq!(
        settings.turn_servers[0].urls,
        [
            "turn:turn.example:3478?transport=udp",
            "turn:turn.example:3478?transport=tcp"
        ]
    );
    assert_eq!(settings.turn_servers[0].username, "  u1  ");
    assert_eq!(settings.turn_servers[0].credential, "  c1  ");
    assert_eq!(settings.turn_servers[1].urls, ["turn:two.example"]);
    assert_eq!(settings.turn_servers[1].credential, "p2");
    assert_eq!(settings.turn_servers[2].urls, ["turns:three.example:5349"]);
    assert_eq!(settings.turn_servers[2].credential, "c3");
    assert_eq!(settings.hello_auth_params.len(), 2);
    assert_eq!(settings.hello_auth_params[0].version, "2.0");
    assert_eq!(
        settings.hello_auth_params[0].parameters.get("token"),
        Some(&"  jwt  ".to_owned())
    );
    assert_eq!(
        settings.hello_auth_params[0].parameters.get("nonce"),
        Some(&"123".to_owned())
    );
    assert_eq!(
        settings.hello_auth_params[0].parameters.get("flag"),
        Some(&"true".to_owned())
    );
    assert_eq!(settings.hello_auth_params[1].version, "1.0");
    assert_eq!(
        settings.hello_auth_params[1].parameters.get("token"),
        Some(&"legacy".to_owned())
    );

    push_response(
        &queue,
        Response::ocs(
            r#"{"helloAuthParams":{"1.0":{"token":"a","nonce":1,"flag":true},"2.0":"jwt"},"signalingMode":"internal","mode":"ignored","userId":"u1","userid":"ignored","hideWarning":"1"}"#,
        ),
    );
    let settings = client.fetch_signaling_settings("room-1").await.unwrap();
    assert_eq!(settings.signaling_mode, "internal");
    assert_eq!(settings.user_id, "u1");
    assert!(settings.hide_warning);
    let versions: Vec<&str> = settings
        .hello_auth_params
        .iter()
        .map(|entry| entry.version.as_str())
        .collect();
    assert_eq!(versions, ["1.0", "2.0"]);
    assert_eq!(
        settings.hello_auth_params[0].parameters.get("token"),
        Some(&"a".to_owned())
    );
    assert_eq!(
        settings.hello_auth_params[0].parameters.get("nonce"),
        Some(&"1".to_owned())
    );
    assert_eq!(
        settings.hello_auth_params[1].parameters.get("value"),
        Some(&"jwt".to_owned())
    );

    push_response(&queue, Response::ocs("{}"));
    let settings = client.fetch_signaling_settings("room-1").await.unwrap();
    assert_eq!(settings.conversation_token, "room-1");
    assert!(settings.signaling_mode.is_empty());
    assert!(settings.stun_servers.is_empty());
    assert!(settings.turn_servers.is_empty());
    assert!(settings.hello_auth_params.is_empty());

    push_response(&queue, Response::ocs("null"));
    let settings = client.fetch_signaling_settings("room-1").await.unwrap();
    assert_eq!(settings.conversation_token, "room-1");
    let mut expected = talk_api::SignalingSettings::default();
    expected.conversation_token = "room-1".to_owned();
    assert_eq!(settings, expected);

    push_response(
        &queue,
        Response::json(200, r#"{"ocs":{"meta":{"status":"ok","statuscode":100}}}"#),
    );
    let settings = client.fetch_signaling_settings("room-1").await.unwrap();
    assert_eq!(settings.conversation_token, "room-1");
}

#[tokio::test]
async fn signaling_rejects_malformed_settings_and_count_amplification() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &[]);

    let error =
        expect_signaling_error(&server, &queue, &client, Response::json(200, "not-json")).await;
    assert_eq!(error.category, ErrorCategory::ParseError);

    for body in [
        "[]",
        "\"text\"",
        "42",
        r#"{"stunservers":{}}"#,
        r#"{"stunservers":[1]}"#,
        r#"{"stunservers":[{}]}"#,
        r#"{"stunservers":[{"urls":"stun:a.example"}]}"#,
        r#"{"stunservers":[{"urls":["http://stun.example"]}]}"#,
        r#"{"stunservers":["stun:user@host"]}"#,
        r#"{"stunservers":["stun:a b"]}"#,
        r#"{"stunservers":[""]}"#,
        r#"{"turnservers":{}}"#,
        r#"{"turnservers":[1]}"#,
        r#"{"turnservers":[{}]}"#,
        r#"{"turnservers":[{"urls":[]}]}"#,
        r#"{"turnservers":[{"server":"nope"}]}"#,
        r#"{"turnservers":[{"server":"turn:a.example","credential":42}]}"#,
        r#"{"turnservers":[{"server":"turn:a.example","username":42}]}"#,
        r#"{"helloAuthParams":"bad"}"#,
        r#"{"helloAuthParams":[1]}"#,
        r#"{"helloAuthParams":{"1.0":[]}}"#,
        r#"{"helloAuthParams":[{"version":1}]}"#,
        r#"{"server":"javascript:alert(1)"}"#,
        r#"{"server":"wss://user:pass@host"}"#,
        r#"{"server":" /ws"}"#,
        r#"{"server":"wss://signal.example/ws#fragment"}"#,
        r#"{"signalingMode":1}"#,
        r#"{"userId":{}}"#,
        r#"{"ticket":1}"#,
        r#"{"sipDialinInfo":[]}"#,
        r#"{"hideWarning":"maybe"}"#,
        r#"{"hideWarning":[]}"#,
    ] {
        let error = expect_signaling_error(&server, &queue, &client, Response::ocs(body)).await;
        assert_eq!(error.category, ErrorCategory::ParseError, "body={body}");
    }

    let long_url = format!("stun:{}", "a".repeat(2100));
    let overlong = format!(r#"{{"stunservers":["{long_url}"]}}"#);
    let error = expect_signaling_error(&server, &queue, &client, Response::ocs(&overlong)).await;
    assert_eq!(error.category, ErrorCategory::ParseError);
    let overlong_server = format!(r#"{{"server":"wss://{}.example/ws"}}"#, "a".repeat(2050));
    let error =
        expect_signaling_error(&server, &queue, &client, Response::ocs(&overlong_server)).await;
    assert_eq!(error.category, ErrorCategory::ParseError);
    let long_ticket = format!(r#"{{"ticket":"{}"}}"#, "t".repeat(4097));
    let error = expect_signaling_error(&server, &queue, &client, Response::ocs(&long_ticket)).await;
    assert_eq!(error.category, ErrorCategory::ParseError);

    let stun_entries = (0..65)
        .map(|index| format!("\"stun:host{index}.example\""))
        .collect::<Vec<_>>()
        .join(",");
    let error = expect_signaling_error(
        &server,
        &queue,
        &client,
        Response::ocs(&format!(r#"{{"stunservers":[{stun_entries}]}}"#)),
    )
    .await;
    assert_eq!(error.category, ErrorCategory::ParseError);

    let turn_entries = (0..65)
        .map(|index| format!(r#"{{"server":"turn:host{index}.example"}}"#))
        .collect::<Vec<_>>()
        .join(",");
    let error = expect_signaling_error(
        &server,
        &queue,
        &client,
        Response::ocs(&format!(r#"{{"turnservers":[{turn_entries}]}}"#)),
    )
    .await;
    assert_eq!(error.category, ErrorCategory::ParseError);

    let hello_entries = (0..33)
        .map(|index| format!(r#"{{"version":"{index}"}}"#))
        .collect::<Vec<_>>()
        .join(",");
    let error = expect_signaling_error(
        &server,
        &queue,
        &client,
        Response::ocs(&format!(r#"{{"helloAuthParams":[{hello_entries}]}}"#)),
    )
    .await;
    assert_eq!(error.category, ErrorCategory::ParseError);

    let fields = (0..129)
        .map(|index| format!(r#""k{index}":"x""#))
        .collect::<Vec<_>>()
        .join(",");
    let error = expect_signaling_error(
        &server,
        &queue,
        &client,
        Response::ocs(&format!(r#"{{"helloAuthParams":{{"2.0":{{{fields}}}}}}}"#)),
    )
    .await;
    assert_eq!(error.category, ErrorCategory::ParseError);
}

#[tokio::test]
async fn signaling_status_errors_oversized_bodies_and_cancellation() {
    let (server, queue) = TestServer::queued().await;
    let client = Client::new(Installation::parse(&server.base_url()).unwrap()).unwrap();
    let error = client.fetch_signaling_settings("room-1").await.unwrap_err();
    assert_eq!(error.category, ErrorCategory::InvalidRequest);
    assert_eq!(error.operation, "fetch_signaling_settings");
    assert_eq!(server.request_count(), 0);
    client
        .set_session(session_with_features(&server.base_url(), &[]))
        .unwrap();

    for (status, category, retryable) in [
        (401, ErrorCategory::AuthenticationFailed, false),
        (403, ErrorCategory::AuthorizationFailed, false),
        (404, ErrorCategory::InvalidRequest, false),
        (500, ErrorCategory::ServerError, true),
    ] {
        let error =
            expect_signaling_error(&server, &queue, &client, Response::text(status, "denied"))
                .await;
        assert_eq!(error.category, category);
        assert_eq!(error.http_status, Some(status));
        assert_eq!(error.retryable, retryable);
    }

    let redirect = Response::new(302).header("Location", "https://elsewhere.invalid/");
    let error = expect_signaling_error(&server, &queue, &client, redirect).await;
    assert_eq!(error.category, ErrorCategory::ProtocolError);
    assert_eq!(error.http_status, Some(302));

    let error = expect_signaling_error(
        &server,
        &queue,
        &client,
        Response::ocs_failure(200, 403, "Forbidden"),
    )
    .await;
    assert_eq!(error.category, ErrorCategory::ProtocolError);
    assert_eq!(error.ocs_status, Some(403));
    assert!(!error.retryable);

    let mut declared = Response::new(200)
        .header("Content-Type", "application/json")
        .declared_length(MAX_SIGNALING_RESPONSE_BYTES as u64 + 1);
    declared.body = b"{}".to_vec();
    let error = expect_signaling_error(&server, &queue, &client, declared).await;
    assert_eq!(error.category, ErrorCategory::ParseError);
    assert!(error.message.contains("size limit"));

    let mut streaming = Response::new(200)
        .header("Content-Type", "application/json")
        .omit_length();
    streaming.body = vec![b' '; MAX_SIGNALING_RESPONSE_BYTES + 1];
    let error = expect_signaling_error(&server, &queue, &client, streaming).await;
    assert_eq!(error.category, ErrorCategory::ParseError);
    assert!(error.message.contains("size limit"));

    let before = server.request_count();
    let (started_tx, started_rx) = oneshot::channel();
    let disconnected = Arc::new(AtomicBool::new(false));
    push_reply(
        &queue,
        Reply::hold(
            Response::ocs("{}"),
            Some(started_tx),
            Arc::clone(&disconnected),
        ),
    );
    let mut future = Box::pin(client.fetch_signaling_settings("room-1"));
    tokio::select! {
        _ = &mut future => panic!("held signaling read completed unexpectedly"),
        started = started_rx => started.expect("signaling started"),
    }
    drop(future);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while !disconnected.load(Ordering::SeqCst) && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(disconnected.load(Ordering::SeqCst));
    assert_eq!(server.request_count(), before + 1);

    push_response(&queue, Response::ocs("{}"));
    client.fetch_signaling_settings("room-1").await.unwrap();
    assert_eq!(server.request_count(), before + 2);

    let after_cancel = server.request_count();
    let (started_tx, started_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    let disconnected = Arc::new(AtomicBool::new(false));
    push_reply(
        &queue,
        Reply::Hold {
            response: Response::ocs(
                r#"{"ticket":"STALE-TICKET","server":"wss://stale.example/ws"}"#,
            ),
            started: Some(started_tx),
            release: Some(release_rx),
            disconnected,
        },
    );
    let mut future = Box::pin(client.fetch_signaling_settings("room-1"));
    tokio::select! {
        _ = &mut future => panic!("held signaling read completed unexpectedly"),
        started = started_rx => started.expect("signaling started"),
    }
    let replacement = session_with_credentials(&server.base_url(), "bob", "secret2", &[]);
    client.set_session(replacement).unwrap();
    release_tx.send(()).unwrap();
    let error = future.await.unwrap_err();
    assert_eq!(error.category, ErrorCategory::Cancelled);
    assert_eq!(error.operation, "fetch_signaling_settings");
    assert_eq!(server.request_count(), after_cancel + 1);

    push_response(&queue, Response::ocs("{}"));
    client.fetch_signaling_settings("room-1").await.unwrap();
    assert_eq!(server.request_count(), after_cancel + 2);
    let requests = server.requests();
    assert_eq!(
        requests.last().unwrap().header("authorization"),
        Some("Basic Ym9iOnNlY3JldDI=")
    );
}

#[tokio::test]
async fn signaling_endpoints_remain_inert_data() {
    let (server, queue) = TestServer::queued().await;
    let (secondary, _secondary_queue) = TestServer::queued().await;
    let client = authenticated(&server, &[]);
    let port = secondary.addr.port();
    let body = format!(
        r#"{{
            "signalingMode":"external",
            "userId":"alice",
            "hideWarning":true,
            "server":"ws://127.0.0.1:{port}/signal",
            "ticket":"ticket",
            "stunservers":["stun:127.0.0.1:{port}",{{"urls":["stuns:127.0.0.1:{port}"]}}],
            "turnservers":[
                {{"urls":["turn:127.0.0.1:{port}?transport=udp"],"username":"u","credential":"c"}},
                {{"server":"turns:127.0.0.1:{port}"}}
            ],
            "sipDialinInfo":"+15551234",
            "helloAuthParams":{{"2.0":{{"token":"jwt"}}}}
        }}"#
    );
    push_response(&queue, Response::ocs(&body));
    let settings = client.fetch_signaling_settings("room-1").await.unwrap();
    assert_eq!(settings.server, format!("ws://127.0.0.1:{port}/signal"));
    assert_eq!(settings.stun_servers.len(), 2);
    assert_eq!(settings.turn_servers.len(), 2);
    assert_eq!(settings.ticket, "ticket");
    assert_eq!(server.request_count(), 1);
    assert_eq!(secondary.request_count(), 0);
}

#[tokio::test]
async fn active_call_cookie_is_private_and_leave_never_removes_membership() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &[]);
    let mut call = client.call("room-1").unwrap();
    push_response(
        &queue,
        Response::ocs(r#"{"token":"room-1","sessionId":"active"}"#)
            .header("Set-Cookie", "oc=call; Secure; HttpOnly"),
    );
    assert!(call.activate(false).await.unwrap().is_some());
    // A successful join must survive a cookie update that would exceed
    // the jar limit. Even the early replacement must be rolled back.
    let mut joined = Response::ocs("{}").header("Set-Cookie", "oc=replaced");
    for i in 0..32 {
        joined = joined.header("Set-Cookie", format!("extra{i}=value"));
    }
    push_response(&queue, joined);
    for _ in 0..4 {
        push_response(&queue, Response::ocs("{}"));
    }
    call.join(7, true).await.unwrap();
    client.fetch_signaling_settings("room-1").await.unwrap();
    call.flags(3).await.unwrap();
    call.leave().await;
    let r = server.requests();
    assert_eq!(r.len(), 6);
    assert_eq!(r[2].header("cookie"), None);
    for i in [1, 3, 4, 5] {
        assert_eq!(r[i].header("cookie"), Some("oc=call"));
    }
    assert_eq!(r[4].method, "DELETE");
    assert!(r[4].target.contains("/v4/call/room-1?"));
    assert!(!r[4].target.contains("all="));
    assert_eq!(r[5].method, "DELETE");
    assert!(r[5].target.contains("/room/room-1/participants/active?"));
}

#[tokio::test]
async fn explicit_meeting_controls_are_scoped_to_the_joined_room() {
    use talk_api::client::calls::MeetingAction::*;
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &[]);
    let mut call = client.call("room-1").unwrap();
    assert!(call.moderate(EndForEveryone).await.is_err());
    assert!(call.join(7, false).await.is_err());
    assert_eq!(server.request_count(), 0);
    push_response(
        &queue,
        Response::ocs(r#"{"token":"room-1","sessionId":"active"}"#),
    );
    call.activate(false).await.unwrap();
    for _ in 0..5 {
        push_response(&queue, Response::ocs("{}"));
    }
    call.join_with_notifications(7, true, false).await.unwrap();
    for action in [RecordAudio, StopRecording, RecordVideo, EndForEveryone] {
        call.moderate(action).await.unwrap();
    }
    let requests = server.requests();
    let body = |i: usize| serde_json::from_slice::<serde_json::Value>(&requests[i].body).unwrap();
    assert_eq!(body(1)["silent"], true);
    assert_eq!(body(2)["status"], 2);
    assert_eq!(body(4)["status"], 1);
    assert_eq!(requests[3].method, "DELETE");
    for r in &requests[2..5] {
        assert!(r.target.contains("/v1/recording/room-1?"));
    }
    assert_eq!(requests[5].method, "DELETE");
    assert!(
        requests[5].target.contains("/v4/call/room-1?") && requests[5].target.contains("all=1")
    );
}

#[tokio::test]
async fn rejected_join_never_permits_moderation() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &[]);
    let mut call = client.call("room-1").unwrap();
    push_response(
        &queue,
        Response::ocs(r#"{"token":"room-1","sessionId":"active"}"#),
    );
    call.activate(false).await.unwrap();
    push_response(&queue, Response::new(403));
    assert!(call.join(7, false).await.is_err());
    assert!(call.join(7, false).await.is_err());
    assert!(
        call.moderate(talk_api::client::calls::MeetingAction::EndForEveryone)
            .await
            .is_err()
    );
    assert_eq!(server.request_count(), 2);
}

#[tokio::test]
async fn only_live_call_notifications_for_this_user_can_ring() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &[]);
    let active = serde_json::json!({
        "notification_id":42, "user":"alice", "app":"spreed", "object_type":"call",
        "object_id":"room-1", "datetime":"2026-12-17T19:00:00+01:00",
        "actions":[{"link":"https://other.invalid/call/room-1#direct-call","primary":true}]
    });
    let mut list = vec![active.clone()];
    for (field, value) in [
        ("user", "bob"),
        ("app", "other"),
        ("object_type", "chat"),
        ("object_id", "../x"),
        ("datetime", "invalid"),
    ] {
        let mut item = active.clone();
        item[field] = value.into();
        list.push(item);
    }
    let mut missed = active.clone();
    missed["actions"][0]["link"] = "/call/room-1".into();
    list.push(missed);
    let mut muted = active;
    muted["shouldNotify"] = false.into();
    list.push(muted);
    push_response(
        &queue,
        Response::ocs(&serde_json::to_string(&list).unwrap()),
    );
    let invitations = client.call_invitations().await.unwrap();
    assert_eq!(invitations.len(), 1);
    assert_eq!(invitations[0].token, "room-1");
    assert_eq!(invitations[0].id, 42);
    push_response(&queue, Response::ocs("[]"));
    client.dismiss_call_invitation(42).await.unwrap();
    let requests = server.requests();
    assert_eq!(
        requests[0].target,
        "/ocs/v2.php/apps/notifications/api/v2/notifications?app=spreed&format=json&objectType=call"
    );
    assert_eq!(requests[1].method, "DELETE");
    assert_eq!(
        requests[1].target,
        "/ocs/v2.php/apps/notifications/api/v2/notifications/42?format=json"
    );
}
