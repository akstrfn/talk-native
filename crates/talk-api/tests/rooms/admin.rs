use crate::common::{
    AUTH, add_participant, all_attendee_permissions, attendee_permissions, authenticated,
    expect_void, session_with_features,
};
use crate::support::{Response, TestServer, push_response};
use talk_api::{CreateConversation, ErrorCategory, NotificationLevel};

macro_rules! invalid_request {
    ($call:expr, $operation:literal) => {{
        let error = $call.await.unwrap_err();
        assert_eq!(error.category, ErrorCategory::InvalidRequest);
        assert_eq!(error.operation, $operation);
    }};
}

macro_rules! denied_without_replay {
    (
        $server:expr,
        $queue:expr,
        $call:expr,
        $operation:literal,
        $response:expr,
        $category:expr,
        $http:literal,
        $ocs:expr
    ) => {{
        let before = $server.request_count();
        push_response($queue, $response);
        let error = $call.await.unwrap_err();
        assert_eq!(error.category, $category);
        assert_eq!(error.operation, $operation);
        assert_eq!(error.http_status, Some($http));
        assert_eq!(error.ocs_status, $ocs);
        assert!(!error.retryable);
        assert_eq!($server.request_count(), before + 1);
        assert!(!format!("{error} {error:?}").contains("SENTINEL"));
    }};
}

#[tokio::test]
async fn create_rename_delete_routes_validation_and_strict_404() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &[]).await;

    invalid_request!(
        client.create_conversation(CreateConversation::default()),
        "create_conversation"
    );
    let mut negative = CreateConversation::default();
    negative.room_type = -1;
    invalid_request!(client.create_conversation(negative), "create_conversation");
    assert_eq!(server.request_count(), 0);

    push_response(
        &queue,
        Response::ocs(r#"{"id":"1","token":"room-1","displayName":"Created","roomType":2}"#),
    );
    let mut minimal = CreateConversation::default();
    minimal.room_type = 2;
    let created = client.create_conversation(minimal).await.unwrap();
    assert_eq!(created.token, "room-1");
    assert_eq!(created.display_name, "Created");
    let request = server.requests().last().unwrap().clone();
    assert_eq!(request.method, "POST");
    assert_eq!(
        request.target,
        "/ocs/v2.php/apps/spreed/api/v4/room?format=json"
    );
    assert_eq!(request.body_text(), r#"{"roomType":2}"#);
    assert_eq!(request.header("authorization"), Some(AUTH));

    push_response(
        &queue,
        Response::ocs(r#"{"id":"2","token":"room-2","displayName":"Full"}"#),
    );
    let mut full = CreateConversation::default();
    full.room_type = 2;
    full.invite = "@alice".to_owned();
    full.room_name = "Team \"B\"".to_owned();
    full.source = "ldap".to_owned();
    full.object_type = "room".to_owned();
    full.object_id = "100".to_owned();
    full.password = "p\"w".to_owned();
    full.read_only = Some(0);
    full.listable = Some(2);
    full.message_expiration = Some(120);
    full.permissions = Some(31);
    full.recording_consent = Some(1);
    full.mention_permissions = Some(3);
    full.description = "Desc".to_owned();
    let created = client.create_conversation(full).await.unwrap();
    assert_eq!(created.token, "room-2");
    assert_eq!(
        server.requests().last().unwrap().body_text(),
        r#"{"roomType":2,"invite":"@alice","roomName":"Team \"B\"","source":"ldap","objectType":"room","objectId":"100","password":"p\"w","readOnly":0,"listable":2,"messageExpiration":120,"permissions":31,"recordingConsent":1,"mentionPermissions":3,"description":"Desc"}"#
    );

    let mut valid = CreateConversation::default();
    valid.room_type = 2;
    push_response(&queue, Response::ocs("[]"));
    assert_eq!(
        client
            .create_conversation(valid.clone())
            .await
            .unwrap_err()
            .category,
        ErrorCategory::ParseError
    );
    push_response(&queue, Response::text(500, "boom"));
    let error = client.create_conversation(valid.clone()).await.unwrap_err();
    assert_eq!(error.category, ErrorCategory::ServerError);
    assert!(!error.retryable);
    push_response(&queue, Response::ocs_failure(200, 403, "Forbidden"));
    assert_eq!(
        client
            .create_conversation(valid)
            .await
            .unwrap_err()
            .category,
        ErrorCategory::ProtocolError
    );

    invalid_request!(
        client.rename_conversation("", "Name"),
        "rename_conversation"
    );
    invalid_request!(
        client.rename_conversation("room-1", " \t\r\n "),
        "rename_conversation"
    );
    invalid_request!(client.delete_conversation(""), "delete_conversation");
    let before = server.request_count();
    expect_void(
        &server,
        &queue,
        client.rename_conversation("a/b", "  Team \"B\"  "),
        "PUT",
        "/ocs/v2.php/apps/spreed/api/v4/room/a%2Fb?format=json",
        r#"{"roomName":"Team \"B\""}"#,
    )
    .await;
    assert_eq!(server.request_count(), before + 1);

    push_response(&queue, Response::new(404));
    let error = client
        .rename_conversation("gone", "Name")
        .await
        .unwrap_err();
    assert_eq!(error.category, ErrorCategory::InvalidRequest);
    assert_eq!(error.http_status, Some(404));

    expect_void(
        &server,
        &queue,
        client.delete_conversation("a/b"),
        "DELETE",
        "/ocs/v2.php/apps/spreed/api/v4/room/a%2Fb?format=json",
        "",
    )
    .await;
    push_response(&queue, Response::text(404, "missing"));
    let error = client.delete_conversation("gone").await.unwrap_err();
    assert_eq!(error.category, ErrorCategory::InvalidRequest);
    assert_eq!(error.http_status, Some(404));
}

#[tokio::test]
async fn conversation_settings_routes_bodies_and_feature_gates() {
    let features = [
        "notification-levels",
        "room-description",
        "webinary-lobby",
        "read-only-rooms",
        "listable-rooms",
        "archived-conversations-v2",
    ];
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &features).await;
    let base = "/ocs/v2.php/apps/spreed/api/v4/room/room-1";

    expect_void(
        &server,
        &queue,
        client.set_notification_level("room-1", NotificationLevel::Mention),
        "POST",
        &format!("{base}/notify?format=json"),
        r#"{"level":2}"#,
    )
    .await;
    expect_void(
        &server,
        &queue,
        client.set_call_notification_level("room-1", NotificationLevel::Always),
        "POST",
        &format!("{base}/notify-calls?format=json"),
        r#"{"level":1}"#,
    )
    .await;
    expect_void(
        &server,
        &queue,
        client.set_conversation_description("room-1", "desc"),
        "PUT",
        &format!("{base}/description?format=json"),
        r#"{"description":"desc"}"#,
    )
    .await;
    expect_void(
        &server,
        &queue,
        client.set_conversation_description("room-1", ""),
        "PUT",
        &format!("{base}/description?format=json"),
        r#"{"description":""}"#,
    )
    .await;
    expect_void(
        &server,
        &queue,
        client.set_conversation_mention_permissions("room-1", 4),
        "PUT",
        &format!("{base}/mention-permissions?format=json"),
        r#"{"mentionPermissions":4}"#,
    )
    .await;
    expect_void(
        &server,
        &queue,
        client.set_conversation_password("room-1", "secret"),
        "PUT",
        &format!("{base}/password?format=json"),
        r#"{"password":"secret"}"#,
    )
    .await;
    expect_void(
        &server,
        &queue,
        client.set_conversation_password("room-1", ""),
        "PUT",
        &format!("{base}/password?format=json"),
        r#"{"password":""}"#,
    )
    .await;
    push_response(&queue, Response::text(403, "Forbidden"));
    let error = client
        .set_conversation_password("room-1", "SENTINEL_SECRET")
        .await
        .unwrap_err();
    assert_eq!(error.category, ErrorCategory::AuthorizationFailed);
    assert!(!format!("{error} {error:?}").contains("SENTINEL"));
    expect_void(
        &server,
        &queue,
        client.set_conversation_lobby("room-1", true),
        "PUT",
        &format!("{base}/webinar/lobby?format=json"),
        r#"{"state":1,"timer":null}"#,
    )
    .await;
    expect_void(
        &server,
        &queue,
        client.set_conversation_lobby("room-1", false),
        "PUT",
        &format!("{base}/webinar/lobby?format=json"),
        r#"{"state":0,"timer":null}"#,
    )
    .await;
    expect_void(
        &server,
        &queue,
        client.set_message_expiration("room-1", 3600),
        "POST",
        &format!("{base}/message-expiration?format=json"),
        r#"{"seconds":3600}"#,
    )
    .await;
    expect_void(
        &server,
        &queue,
        client.set_conversation_recording_consent("room-1", 1),
        "PUT",
        &format!("{base}/recording-consent?format=json"),
        r#"{"recordingConsent":1}"#,
    )
    .await;
    expect_void(
        &server,
        &queue,
        client.set_conversation_permissions("room-1", "default", 31),
        "PUT",
        &format!("{base}/permissions/default?format=json"),
        r#"{"permissions":31}"#,
    )
    .await;
    expect_void(
        &server,
        &queue,
        client.set_conversation_permissions("room-1", "a/b", 7),
        "PUT",
        &format!("{base}/permissions/a%2Fb?format=json"),
        r#"{"permissions":7}"#,
    )
    .await;
    expect_void(
        &server,
        &queue,
        client.set_attendee_permissions("room-1", attendee_permissions("55", "set", 7)),
        "PUT",
        &format!("{base}/attendees/permissions?format=json"),
        r#"{"attendeeId":"55","method":"set","permissions":7}"#,
    )
    .await;
    expect_void(
        &server,
        &queue,
        client.set_all_attendee_permissions("room-1", all_attendee_permissions("add", 3)),
        "PUT",
        &format!("{base}/attendees/permissions/all?format=json"),
        r#"{"method":"add","permissions":3}"#,
    )
    .await;
    expect_void(
        &server,
        &queue,
        client.set_conversation_public("room-1", true, None),
        "POST",
        &format!("{base}/public?format=json"),
        "{}",
    )
    .await;
    expect_void(
        &server,
        &queue,
        client.set_conversation_public("room-1", true, Some("guest-pass")),
        "POST",
        &format!("{base}/public?format=json"),
        r#"{"password":"guest-pass"}"#,
    )
    .await;
    expect_void(
        &server,
        &queue,
        client.set_conversation_public("room-1", true, Some("")),
        "POST",
        &format!("{base}/public?format=json"),
        "{}",
    )
    .await;
    expect_void(
        &server,
        &queue,
        client.set_conversation_public("room-1", false, Some("ignored")),
        "DELETE",
        &format!("{base}/public?format=json"),
        "{}",
    )
    .await;
    expect_void(
        &server,
        &queue,
        client.set_conversation_read_only("room-1", 2),
        "PUT",
        &format!("{base}/read-only?format=json"),
        r#"{"state":2}"#,
    )
    .await;
    expect_void(
        &server,
        &queue,
        client.set_conversation_listable_scope("room-1", 3),
        "PUT",
        &format!("{base}/listable?format=json"),
        r#"{"scope":3}"#,
    )
    .await;
    expect_void(
        &server,
        &queue,
        client.archive_conversation("room-1", true),
        "POST",
        &format!("{base}/archive?format=json"),
        "{}",
    )
    .await;
    expect_void(
        &server,
        &queue,
        client.archive_conversation("room-1", false),
        "DELETE",
        &format!("{base}/archive?format=json"),
        "{}",
    )
    .await;

    // Gated operations reject without a request when the session lacks the feature.
    client
        .set_session(session_with_features(&server, &["favorites"]))
        .unwrap();
    let before = server.request_count();
    for (error, operation) in [
        (
            client
                .set_notification_level("room-1", NotificationLevel::Always)
                .await
                .unwrap_err(),
            "set_notification_level",
        ),
        (
            client
                .set_conversation_description("room-1", "x")
                .await
                .unwrap_err(),
            "set_conversation_description",
        ),
        (
            client
                .set_conversation_lobby("room-1", true)
                .await
                .unwrap_err(),
            "set_conversation_lobby",
        ),
        (
            client
                .set_conversation_read_only("room-1", 2)
                .await
                .unwrap_err(),
            "set_conversation_read_only",
        ),
        (
            client
                .set_conversation_listable_scope("room-1", 3)
                .await
                .unwrap_err(),
            "set_conversation_listable_scope",
        ),
        (
            client
                .archive_conversation("room-1", true)
                .await
                .unwrap_err(),
            "archive_conversation",
        ),
    ] {
        assert_eq!(error.category, ErrorCategory::UnsupportedFeature);
        assert_eq!(error.operation, operation);
    }
    assert_eq!(server.request_count(), before);

    // Ungated room settings work without any capability preflight.
    expect_void(
        &server,
        &queue,
        client.set_message_expiration("room-1", 300),
        "POST",
        &format!("{base}/message-expiration?format=json"),
        r#"{"seconds":300}"#,
    )
    .await;
    expect_void(
        &server,
        &queue,
        client.set_conversation_public("room-1", false, None),
        "DELETE",
        &format!("{base}/public?format=json"),
        "{}",
    )
    .await;
    assert!(
        server
            .requests()
            .iter()
            .all(|request| !request.target.starts_with("/ocs/v2.php/cloud/capabilities"))
    );

    // Input validation happens before any session/network work.
    invalid_request!(
        client.set_notification_level("", NotificationLevel::Always),
        "set_notification_level"
    );
    invalid_request!(
        client.set_call_notification_level(".", NotificationLevel::Always),
        "set_call_notification_level"
    );
    invalid_request!(
        client.set_conversation_description("", "desc"),
        "set_conversation_description"
    );
    invalid_request!(
        client.set_conversation_mention_permissions("", 1),
        "set_conversation_mention_permissions"
    );
    invalid_request!(
        client.set_conversation_password("", "secret"),
        "set_conversation_password"
    );
    invalid_request!(
        client.set_conversation_lobby("", true),
        "set_conversation_lobby"
    );
    invalid_request!(
        client.set_message_expiration("", 300),
        "set_message_expiration"
    );
    invalid_request!(
        client.set_conversation_recording_consent("", 1),
        "set_conversation_recording_consent"
    );
    invalid_request!(
        client.set_conversation_permissions("room-1", "", 31),
        "set_conversation_permissions"
    );
    invalid_request!(
        client.set_conversation_permissions("room-1", "..", 31),
        "set_conversation_permissions"
    );
    invalid_request!(
        client.set_attendee_permissions("room-1", attendee_permissions("", "set", 7)),
        "set_attendee_permissions"
    );
    invalid_request!(
        client.set_attendee_permissions("room-1", attendee_permissions("55", "", 7)),
        "set_attendee_permissions"
    );
    invalid_request!(
        client.set_all_attendee_permissions("room-1", all_attendee_permissions("", 3)),
        "set_all_attendee_permissions"
    );
    invalid_request!(
        client.set_conversation_public("", true, None),
        "set_conversation_public"
    );
    invalid_request!(
        client.set_conversation_read_only("", 2),
        "set_conversation_read_only"
    );
    invalid_request!(
        client.set_conversation_listable_scope("", 3),
        "set_conversation_listable_scope"
    );
    invalid_request!(
        client.archive_conversation("", true),
        "archive_conversation"
    );
}

#[tokio::test]
async fn call_mention_and_recording_denied_http_and_ocs_are_strict_non_retryable_without_replay() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &[]).await;

    // HTTP 401/403 denials for set_call_notification_level.
    denied_without_replay!(
        &server,
        &queue,
        client.set_call_notification_level("room-1", NotificationLevel::Always),
        "set_call_notification_level",
        Response::text(401, "SENTINEL_DENIED"),
        ErrorCategory::AuthenticationFailed,
        401,
        None
    );
    denied_without_replay!(
        &server,
        &queue,
        client.set_call_notification_level("room-1", NotificationLevel::Always),
        "set_call_notification_level",
        Response::text(403, "SENTINEL_DENIED"),
        ErrorCategory::AuthorizationFailed,
        403,
        None
    );
    denied_without_replay!(
        &server,
        &queue,
        client.set_call_notification_level("room-1", NotificationLevel::Always),
        "set_call_notification_level",
        Response::ocs_failure(200, 403, "SENTINEL_DENIED"),
        ErrorCategory::ProtocolError,
        200,
        Some(403)
    );

    // HTTP 401/403 denials for set_conversation_mention_permissions.
    denied_without_replay!(
        &server,
        &queue,
        client.set_conversation_mention_permissions("room-1", 4),
        "set_conversation_mention_permissions",
        Response::text(401, "SENTINEL_DENIED"),
        ErrorCategory::AuthenticationFailed,
        401,
        None
    );
    denied_without_replay!(
        &server,
        &queue,
        client.set_conversation_mention_permissions("room-1", 4),
        "set_conversation_mention_permissions",
        Response::text(403, "SENTINEL_DENIED"),
        ErrorCategory::AuthorizationFailed,
        403,
        None
    );
    denied_without_replay!(
        &server,
        &queue,
        client.set_conversation_mention_permissions("room-1", 4),
        "set_conversation_mention_permissions",
        Response::ocs_failure(200, 403, "SENTINEL_DENIED"),
        ErrorCategory::ProtocolError,
        200,
        Some(403)
    );

    // HTTP 401/403 denials for set_conversation_recording_consent.
    denied_without_replay!(
        &server,
        &queue,
        client.set_conversation_recording_consent("room-1", 1),
        "set_conversation_recording_consent",
        Response::text(401, "SENTINEL_DENIED"),
        ErrorCategory::AuthenticationFailed,
        401,
        None
    );
    denied_without_replay!(
        &server,
        &queue,
        client.set_conversation_recording_consent("room-1", 1),
        "set_conversation_recording_consent",
        Response::text(403, "SENTINEL_DENIED"),
        ErrorCategory::AuthorizationFailed,
        403,
        None
    );
    denied_without_replay!(
        &server,
        &queue,
        client.set_conversation_recording_consent("room-1", 1),
        "set_conversation_recording_consent",
        Response::ocs_failure(200, 403, "SENTINEL_DENIED"),
        ErrorCategory::ProtocolError,
        200,
        Some(403)
    );
}

#[tokio::test]
async fn participant_management_routes_validation_and_strict_errors() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &[]).await;

    invalid_request!(
        client.add_participant("", add_participant("alice", "")),
        "add_participant"
    );
    invalid_request!(
        client.add_participant("room-1", add_participant("", "users")),
        "add_participant"
    );
    for attendee in [
        "",
        "alice",
        "0",
        "-1",
        "+1",
        " 42",
        "42x",
        "9223372036854775808",
    ] {
        invalid_request!(
            client.set_participant_moderator("room-1", attendee, true),
            "set_participant_moderator"
        );
        invalid_request!(
            client.set_participant_moderator("room-1", attendee, false),
            "set_participant_moderator"
        );
    }
    invalid_request!(
        client.remove_participant("room-1", ""),
        "remove_participant"
    );
    invalid_request!(client.remove_participant("", "42"), "remove_participant");
    let before = server.request_count();
    assert_eq!(before, 0);

    push_response(&queue, Response::ocs("{}"));
    let result = client
        .add_participant("a/b", add_participant("alice", "users"))
        .await
        .unwrap();
    assert_eq!(result.conversation_type, None);
    let request = server.requests().last().unwrap().clone();
    assert_eq!(request.method, "POST");
    assert_eq!(
        request.target,
        "/ocs/v2.php/apps/spreed/api/v4/room/a%2Fb/participants?format=json"
    );
    assert_eq!(
        request.body_text(),
        r#"{"newParticipant":"alice","source":"users"}"#
    );
    assert_eq!(request.header("authorization"), Some(AUTH));

    push_response(&queue, Response::ocs(r#"{"type":2}"#));
    let result = client
        .add_participant("room-1", add_participant("bob", ""))
        .await
        .unwrap();
    assert_eq!(result.conversation_type, Some(2));
    assert_eq!(
        server.requests().last().unwrap().body_text(),
        r#"{"newParticipant":"bob"}"#
    );
    // The advisory payload is deliberately tolerant after a successful POST.
    for (body, expected) in [
        ("42", None),
        (r#"{"type":"2"}"#, None),
        (r#"{"type":true}"#, None),
    ] {
        push_response(&queue, Response::ocs(body));
        let result = client
            .add_participant("room-1", add_participant("bob", ""))
            .await
            .unwrap();
        assert_eq!(result.conversation_type, expected, "{body}");
    }
    push_response(&queue, Response::text(500, "boom"));
    let error = client
        .add_participant("room-1", add_participant("bob", ""))
        .await
        .unwrap_err();
    assert_eq!(error.category, ErrorCategory::ServerError);
    assert!(!error.retryable);

    push_response(&queue, Response::ocs("{}"));
    client
        .set_participant_moderator("a/b", "9007199254740993", true)
        .await
        .unwrap();
    let request = server.requests().last().unwrap().clone();
    assert_eq!(request.method, "POST");
    assert_eq!(
        request.target,
        "/ocs/v2.php/apps/spreed/api/v4/room/a%2Fb/moderators?format=json"
    );
    assert_eq!(request.body_text(), r#"{"attendeeId":9007199254740993}"#);
    assert_eq!(request.header("authorization"), Some(AUTH));

    push_response(&queue, Response::ocs("{}"));
    client
        .set_participant_moderator("a/b", "42", false)
        .await
        .unwrap();
    let request = server.requests().last().unwrap().clone();
    assert_eq!(request.method, "DELETE");
    assert_eq!(
        request.target,
        "/ocs/v2.php/apps/spreed/api/v4/room/a%2Fb/moderators?attendeeId=42&format=json"
    );
    assert!(request.body.is_empty());
    push_response(&queue, Response::new(404));
    let error = client
        .set_participant_moderator("room-1", "42", true)
        .await
        .unwrap_err();
    assert_eq!(error.category, ErrorCategory::InvalidRequest);
    assert_eq!(error.http_status, Some(404));

    push_response(&queue, Response::ocs("{}"));
    client.remove_participant("a/b", "att 1").await.unwrap();
    let request = server.requests().last().unwrap().clone();
    assert_eq!(request.method, "DELETE");
    assert_eq!(
        request.target,
        "/ocs/v2.php/apps/spreed/api/v4/room/a%2Fb/attendees?attendeeId=att%201&format=json"
    );
    assert!(request.body.is_empty());
    push_response(&queue, Response::text(404, "missing"));
    let error = client.remove_participant("room-1", "42").await.unwrap_err();
    assert_eq!(error.category, ErrorCategory::InvalidRequest);
    assert_eq!(error.http_status, Some(404));
    push_response(&queue, Response::text(403, "denied"));
    let error = client.remove_participant("room-1", "42").await.unwrap_err();
    assert_eq!(error.category, ErrorCategory::AuthorizationFailed);
    assert!(!error.retryable);
}
