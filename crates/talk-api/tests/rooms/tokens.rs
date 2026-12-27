use crate::common::{authenticated, join_conversation};
use crate::support::{Response, TestServer, push_response};
use talk_api::{CreateConversation, ErrorCategory, FetchConversations};

fn token_object(token: &str) -> String {
    format!(
        r#"{{"token":{}}}"#,
        serde_json::to_string(token).expect("encode token")
    )
}

#[tokio::test]
async fn conversation_tokens_are_raw_validated_on_list_fetch_and_breakout() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &["breakout-rooms-v1"]).await;
    let token_255 = "t".repeat(255);
    let token_256 = "x".repeat(256);
    let token_300 = "y".repeat(300);

    let valid_list = serde_json::json!([
        {"token": "a/b"},
        {"token": "café"},
        {"token": "room token"},
        {"token": token_255.clone()}
    ])
    .to_string();
    push_response(&queue, Response::ocs(&valid_list));
    let list = client
        .fetch_conversations(FetchConversations::default())
        .await
        .unwrap();
    assert_eq!(list.conversations.len(), 4);
    assert_eq!(list.conversations[0].token, "a/b");
    assert_eq!(list.conversations[0].display_name, "a/b");
    assert_eq!(list.conversations[1].token, "café");
    assert_eq!(list.conversations[2].token, "room token");
    assert_eq!(list.conversations[3].token, token_255);
    assert_eq!(list.conversations[3].display_name, token_255);

    // Every malformed/missing server token fails closed rather than being
    // trimmed, truncated or skipped.
    for token in [
        "",
        ".",
        "..",
        " alpha",
        "alpha ",
        "\talpha",
        "bad\nroom",
        "bad\x7froom",
        "ro\u{85}om",
        token_256.as_str(),
        token_300.as_str(),
    ] {
        let body = format!(r#"[{}]"#, token_object(token));
        push_response(&queue, Response::ocs(&body));
        let error = client
            .fetch_conversations(FetchConversations::default())
            .await
            .unwrap_err();
        assert_eq!(error.category, ErrorCategory::ParseError, "token {token:?}");
    }
    for body in [
        r#"[{}]"#,
        r#"[{"token":null}]"#,
        r#"[{"token":42}]"#,
        r#"[{"token":true}]"#,
    ] {
        push_response(&queue, Response::ocs(body));
        let error = client
            .fetch_conversations(FetchConversations::default())
            .await
            .unwrap_err();
        assert_eq!(error.category, ErrorCategory::ParseError, "data {body}");
    }

    push_response(&queue, Response::ocs(r#"{"token":"a/b"}"#));
    let conversation = client.fetch_conversation("a/b").await.unwrap();
    assert_eq!(conversation.token, "a/b");
    assert_eq!(conversation.display_name, "a/b");
    assert_eq!(
        server.requests().last().unwrap().target,
        "/ocs/v2.php/apps/spreed/api/v4/room/a%2Fb?format=json"
    );

    push_response(&queue, Response::ocs(r#"{"token":"café"}"#));
    let conversation = client.fetch_conversation("café").await.unwrap();
    assert_eq!(conversation.token, "café");
    assert_eq!(
        server.requests().last().unwrap().target,
        "/ocs/v2.php/apps/spreed/api/v4/room/caf%C3%A9?format=json"
    );

    push_response(&queue, Response::ocs(&token_object(&token_255)));
    let conversation = client.fetch_conversation(&token_255).await.unwrap();
    assert_eq!(conversation.token, token_255);
    assert_eq!(conversation.display_name, token_255);

    for data in [
        r#"{"id":"1","displayName":"Missing token"}"#.to_owned(),
        r#"{"token":null}"#.to_owned(),
        r#"{"token":42}"#.to_owned(),
        token_object(" alpha "),
        token_object("alpha "),
        token_object("."),
        token_object(".."),
        token_object("bad\nroom"),
        token_object(&token_256),
    ] {
        let before = server.request_count();
        push_response(&queue, Response::ocs(&data));
        let error = client.fetch_conversation("alpha").await.unwrap_err();
        assert_eq!(error.category, ErrorCategory::ParseError, "data {data}");
        assert_eq!(server.request_count(), before + 1);
    }
    push_response(&queue, Response::ocs(r#"{"token":"beta"}"#));
    let error = client.fetch_conversation("alpha").await.unwrap_err();
    assert_eq!(error.category, ErrorCategory::ParseError);

    let before = server.request_count();
    for token in [
        "",
        ".",
        "..",
        " alpha",
        "alpha ",
        "\talpha",
        "bad\nroom",
        token_256.as_str(),
    ] {
        let error = client.fetch_conversation(token).await.unwrap_err();
        assert_eq!(
            error.category,
            ErrorCategory::InvalidRequest,
            "token {token:?}"
        );
        assert!(!error.retryable);
    }
    assert_eq!(server.request_count(), before);

    // Breakout rooms keep non-object skipping and wrapper/absent tolerance,
    // while any conversation object still needs a valid raw token.
    let valid_breakout = serde_json::json!([
        42,
        "skip",
        {"token": "a/b"},
        {"token": "café"},
        {"token": token_255.clone()}
    ])
    .to_string();
    push_response(&queue, Response::ocs(&valid_breakout));
    let rooms = client.fetch_breakout_rooms("room-1").await.unwrap();
    assert_eq!(rooms.len(), 3);
    assert_eq!(rooms[0].token, "a/b");
    assert_eq!(rooms[1].token, "café");
    assert_eq!(rooms[2].token, token_255);
    for body in [
        r#"[{"id":"1"}]"#.to_owned(),
        r#"[{"token":"br-1"},{"token":" br-1 "}]"#.to_owned(),
        format!("[{}]", token_object(".")),
        format!("[{}]", token_object("..")),
        format!("[{}]", token_object("bad\nroom")),
        format!("[{}]", token_object(&token_256)),
    ] {
        push_response(&queue, Response::ocs(&body));
        let error = client.fetch_breakout_rooms("room-1").await.unwrap_err();
        assert_eq!(error.category, ErrorCategory::ParseError, "data {body}");
    }
}

#[tokio::test]
async fn conversation_tokens_are_validated_for_create_and_join_success() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &[]).await;
    let mut create = CreateConversation::default();
    create.room_type = 2;
    let token_255 = "t".repeat(255);
    let token_256 = "x".repeat(256);

    for token in ["a/b", "café", token_255.as_str()] {
        push_response(&queue, Response::ocs(&token_object(token)));
        let created = client.create_conversation(create.clone()).await.unwrap();
        assert_eq!(created.token, token);
        assert_eq!(created.display_name, token);
    }
    for data in [
        r#"{"id":"1","displayName":"Missing token"}"#.to_owned(),
        r#"{"token":null}"#.to_owned(),
        r#"{"token":42}"#.to_owned(),
        r#"{"token":true}"#.to_owned(),
        token_object(""),
        token_object(" room-1 "),
        token_object("room-1 "),
        token_object("."),
        token_object(".."),
        token_object("bad\nroom"),
        token_object(&token_256),
    ] {
        let before = server.request_count();
        push_response(&queue, Response::ocs(&data));
        let error = client
            .create_conversation(create.clone())
            .await
            .unwrap_err();
        assert_eq!(error.category, ErrorCategory::ParseError, "create {data}");
        assert_eq!(server.request_count(), before + 1);
    }

    push_response(&queue, Response::ocs(r#"{"token":"a/b"}"#));
    let result = client
        .join_conversation("a/b", join_conversation("", false))
        .await
        .unwrap();
    assert!(result.joined());
    assert_eq!(result.conversation.unwrap().token, "a/b");
    assert_eq!(
        server.requests().last().unwrap().target,
        "/ocs/v2.php/apps/spreed/api/v4/room/a%2Fb/participants/active?format=json"
    );

    push_response(&queue, Response::ocs(r#"{"token":"café"}"#));
    let result = client
        .join_conversation("café", join_conversation("password", true))
        .await
        .unwrap();
    assert_eq!(result.conversation.unwrap().token, "café");
    assert_eq!(
        server.requests().last().unwrap().target,
        "/ocs/v2.php/apps/spreed/api/v4/room/caf%C3%A9/participants/active?format=json"
    );

    for data in [
        r#"{"id":"1","displayName":"Missing token"}"#.to_owned(),
        r#"{"token":"room-2"}"#.to_owned(),
        token_object(" room-1 "),
        token_object("room-1 "),
        token_object(""),
        token_object("."),
        token_object(".."),
        token_object("bad\nroom"),
        token_object(&token_256),
    ] {
        let before = server.request_count();
        push_response(&queue, Response::ocs(&data));
        let error = client
            .join_conversation("room-1", join_conversation("", false))
            .await
            .unwrap_err();
        assert_eq!(error.category, ErrorCategory::ParseError, "join {data}");
        assert_eq!(server.request_count(), before + 1);
    }

    let before = server.request_count();
    for token in [
        "",
        ".",
        "..",
        " room-1",
        "room-1 ",
        "\troom-1",
        "bad\nroom",
        token_256.as_str(),
    ] {
        let error = client
            .join_conversation(token, join_conversation("", false))
            .await
            .unwrap_err();
        assert_eq!(
            error.category,
            ErrorCategory::InvalidRequest,
            "token {token:?}"
        );
        assert!(!error.retryable);
    }
    assert_eq!(server.request_count(), before);
}
