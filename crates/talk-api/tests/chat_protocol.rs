mod support;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use support::{Reply, ReplyQueue, Response, TestServer, push_reply, push_response};
use talk_api::{
    Client, ErrorCategory, FetchConversations, FetchMessages, MAX_JSON_RESPONSE_BYTES,
    NotificationLevel, SendMessage,
};
use tokio::sync::oneshot;

use support::{authenticated, query_value, session_with_features};

fn query_values(target: &str) -> Vec<(String, String)> {
    let Some((_, query)) = target.split_once('?') else {
        return Vec::new();
    };
    query
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .map(|(key, value)| (key.to_owned(), value.to_owned()))
        .collect()
}

#[tokio::test]
async fn capabilities_parse_cache_and_errors() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &[]).await;
    assert!(!client.supports("favorites"));
    assert!(client.cached_capabilities().is_none());

    let capabilities_json = r#"{
        "capabilities": {
            "spreed": {
                "features": ["chat-v2","favorites","chat-reference-id","multi-room-users","no-ping"],
                "config": {
                    "chat": {
                        "attachments-folder": "Legacy",
                        "typing-privacy": true,
                        "has-translation-providers": true,
                        "max-length": 4096,
                        "read-privacy": 0
                    },
                    "attachments": {
                        "folder": "/Team #1/Talk/",
                        "allowed": true,
                        "conversation-subfolders": true
                    },
                    "call": {
                        "breakout-rooms": true,
                        "recording": true,
                        "supported-reactions": ["ok","wave"],
                        "max-duration": 3600
                    },
                    "conversations": {"can-create": true, "description-length": 500},
                    "permissions": {"max-default": 31},
                    "federation": {"enabled": true},
                    "signaling": {"mode": "internal", "hello-v2-token-key": "pub-key"}
                }
            },
            "notify_push": {"endpoints": {"websocket": "wss://push.example/ws"}}
        }
    }"#;
    push_response(&queue, Response::ocs(capabilities_json));

    let capabilities = client.fetch_capabilities().await.unwrap();
    assert!(capabilities.supports("favorites"));
    assert!(!capabilities.supports("chat-unread"));
    assert_eq!(
        capabilities.push_websocket_endpoint.as_deref(),
        Some("wss://push.example/ws")
    );
    assert!(capabilities.chat.attachments_allowed);
    assert_eq!(capabilities.chat.attachments_folder, "/Team #1/Talk/");
    assert!(capabilities.chat.attachment_subfolders);
    assert!(capabilities.chat.has_read_privacy);
    assert!(!capabilities.chat.read_privacy);
    assert!(capabilities.chat.has_typing_privacy);
    assert!(capabilities.chat.typing_privacy);
    assert!(capabilities.chat.reference_id_enabled);
    assert!(capabilities.chat.has_translation_providers);
    assert_eq!(capabilities.chat.max_message_length, Some(4096));
    assert!(capabilities.call.breakout_rooms_enabled);
    assert!(capabilities.call.recording_enabled);
    assert_eq!(capabilities.call.supported_reactions, ["ok", "wave"]);
    assert_eq!(capabilities.call.max_duration_seconds, Some(3600));
    assert!(capabilities.conversations.can_create);
    assert_eq!(capabilities.conversations.description_length, Some(500));
    assert_eq!(capabilities.permissions.max_default, Some(31));
    assert!(capabilities.federation.enabled);
    assert_eq!(capabilities.signaling.mode, "internal");
    assert_eq!(capabilities.signaling.hello_v2_token_key, "pub-key");
    assert!(capabilities.signaling.multi_room_users);
    assert!(capabilities.signaling.no_ping);
    assert!(client.supports("favorites"));
    assert!(client.cached_capabilities().is_some());
    let capabilities_debug = format!("{capabilities:?}");
    assert!(!capabilities_debug.contains("wss://"));
    assert!(!capabilities_debug.contains("push.example"));

    // Cached capabilities do not refetch.
    let cached = client.fetch_capabilities().await.unwrap();
    assert_eq!(cached, capabilities);
    assert_eq!(server.request_count(), 1);
    let requests = server.requests();
    assert_eq!(
        requests[0].target,
        "/ocs/v2.php/cloud/capabilities?format=json"
    );
    assert_eq!(
        requests[0].header("authorization"),
        Some("Basic YWxpY2U6c2VjcmV0")
    );

    // A fresh session re-fetches and surfaces OCS failures as protocol errors.
    client
        .set_session(session_with_features(&server, &[]))
        .unwrap();
    push_response(&queue, Response::ocs_failure(200, 403, "Forbidden"));
    let error = client.fetch_capabilities().await.unwrap_err();
    assert_eq!(error.category, ErrorCategory::ProtocolError);
    assert_eq!(error.ocs_status, Some(403));
    assert!(error.message.contains("OCS error"));

    client
        .set_session(session_with_features(&server, &[]))
        .unwrap();
    push_response(&queue, Response::json(200, r#"{"unexpected":true}"#));
    let error = client.fetch_capabilities().await.unwrap_err();
    assert_eq!(error.category, ErrorCategory::ParseError);

    client
        .set_session(session_with_features(&server, &[]))
        .unwrap();
    push_response(&queue, Response::text(401, "denied"));
    let error = client.fetch_capabilities().await.unwrap_err();
    assert_eq!(error.category, ErrorCategory::AuthenticationFailed);
    assert_eq!(error.http_status, Some(401));
    assert!(!error.retryable);

    // A pre-populated session capability set is already loaded.
    let client = authenticated(&server, &["chat-read-marker"]).await;
    assert!(client.supports("chat-read-marker"));
    let count_before = server.request_count();
    let cached = client.fetch_capabilities().await.unwrap();
    assert!(cached.supports("chat-read-marker"));
    assert_eq!(server.request_count(), count_before);
}

#[tokio::test]
async fn conversations_snapshot_query_304_and_foreign_preview() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &[]).await;

    let conversations = r#"[
        {
            "id":"1","token":"alpha","displayName":"Engineering","description":"General",
            "unreadMessages":2,"unreadMention":true,
            "lastMessage":{
                "id":"40","message":{"text":"nested preview"},"actorType":"users",
                "actorId":"alice","actorDisplayName":"Alice","messageType":"comment",
                "token":"alpha"
            },
            "lastActivity":1700000100,"hasCall":true,"isFavorite":true,
            "notificationLevel":2,"readOnly":1,"listableScope":3,
            "canLeaveConversation":false,"isPublic":true,"participantType":2,
            "attendeeId":"9","lastReadMessage":"40","lastCommonReadMessage":"38",
            "status":"online","avatarVersion":"7","lobbyState":"0",
            "breakoutRoomMode":"2","messageExpiration":3600,"objectId":9,
            "isSensitive":false
        },
        {
            "id":"2","token":"beta","displayName":"Support",
            "lastMessage":{"conversationToken":"other","message":"foreign preview"}
        },
        {
            "id":"3","token":"gamma","displayName":"Photos","unreadMessages":1,
            "lastMessage":{"id":"55","silent":true,"message":"{photo} {file}","messageParameters":{
                "photo":{"type":"file","name":"pic.png"},"file":{"type":"file","name":"doc.pdf"}
            }}
        }
    ]"#;
    push_response(&queue, Response::ocs(conversations));

    let mut request = FetchConversations::default();
    request.modified_since = Some(1700001234);
    request.include_status = true;
    request.no_status_update = true;
    let list = client.fetch_conversations(request).await.unwrap();
    assert!(!list.not_modified);
    assert_eq!(list.conversations.len(), 3);
    let conversation = &list.conversations[0];
    assert_eq!(conversation.id, "1");
    assert_eq!(conversation.token, "alpha");
    assert_eq!(conversation.display_name, "Engineering");
    assert_eq!(conversation.unread_message_count, 2);
    assert!(conversation.has_unread_mention);
    assert_eq!(conversation.last_message_preview, "nested preview");
    assert!(conversation.last_message_notifies, "silent is optional");
    assert_eq!(conversation.last_activity, Some(1700000100));
    assert!(conversation.has_active_call);
    assert!(conversation.is_favorite);
    assert!(!conversation.is_sensitive);
    assert_eq!(conversation.notification_level, NotificationLevel::Mention);
    assert_eq!(conversation.read_only_state, 1);
    assert_eq!(conversation.listable_scope, 3);
    assert!(!conversation.can_leave_conversation);
    assert!(conversation.is_public);
    assert_eq!(conversation.participant_type, "2");
    assert_eq!(conversation.attendee_id, "9");
    assert_eq!(conversation.last_read_message_id, "40");
    assert_eq!(conversation.last_common_read_message_id, "38");
    assert_eq!(conversation.avatar_version, "7");
    assert_eq!(conversation.lobby_state, "0");
    assert_eq!(conversation.breakout_room_mode, "2");
    assert_eq!(conversation.message_expiration, 3600);
    assert_eq!(conversation.object_id, "9");
    let last = conversation.last_message.as_ref().unwrap();
    assert_eq!(last.id, "40");
    assert_eq!(last.text, "nested preview");
    assert_eq!(last.author_display_name, "Alice");

    let foreign = &list.conversations[1];
    assert_eq!(foreign.token, "beta");
    assert_eq!(foreign.last_message_preview, "");
    // isSensitive defaults to true when absent.
    assert!(foreign.is_sensitive);
    let photos = &list.conversations[2];
    assert!(!photos.last_message_notifies);
    assert_eq!(photos.last_message.as_ref().unwrap().file_only_count, 2);
    assert!(photos.last_message_parameters.is_empty());

    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "GET");
    assert_eq!(query_value(&requests[0].target, "format"), Some("json"));
    assert_eq!(
        query_value(&requests[0].target, "modifiedSince"),
        Some("1700001234")
    );
    assert_eq!(query_value(&requests[0].target, "includeStatus"), Some("1"));
    assert_eq!(
        query_value(&requests[0].target, "noStatusUpdate"),
        Some("1")
    );
    assert_eq!(
        query_value(&requests[0].target, "includeLastMessage"),
        Some("1")
    );

    push_response(&queue, Response::new(304));
    let list = client
        .fetch_conversations(Default::default())
        .await
        .unwrap();
    assert!(list.not_modified);
    assert!(list.conversations.is_empty());

    push_response(
        &queue,
        Response::ocs(r#"{"id":"1","token":"alpha","displayName":"Engineering"}"#),
    );
    let conversation = client.fetch_conversation("alpha").await.unwrap();
    assert_eq!(conversation.token, "alpha");
    assert_eq!(conversation.display_name, "Engineering");
    assert_eq!(
        server.requests().last().unwrap().target,
        "/ocs/v2.php/apps/spreed/api/v4/room/alpha?format=json"
    );

    // A mismatched token in the single conversation response is rejected.
    push_response(
        &queue,
        Response::ocs(r#"{"id":"1","token":"beta","displayName":"Wrong"}"#),
    );
    let error = client.fetch_conversation("alpha").await.unwrap_err();
    assert_eq!(error.category, ErrorCategory::ParseError);

    // Tokens are percent-encoded as one path segment.
    push_response(
        &queue,
        Response::ocs(r#"{"id":"1","token":"a/b","displayName":"Slash"}"#),
    );
    let conversation = client.fetch_conversation("a/b").await.unwrap();
    assert_eq!(conversation.token, "a/b");
    assert_eq!(
        server.requests().last().unwrap().target,
        "/ocs/v2.php/apps/spreed/api/v4/room/a%2Fb?format=json"
    );

    let before = server.request_count();
    for invalid in ["", ".", "..", "bad\nroom"] {
        let error = client.fetch_conversation(invalid).await.unwrap_err();
        assert_eq!(error.category, ErrorCategory::InvalidRequest);
    }
    assert_eq!(server.request_count(), before);
}

#[tokio::test]
async fn history_variants_query_shape_and_cursors() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &[]).await;

    // Initial history query shape.
    push_response(&queue, Response::ocs("[]"));
    let page = client
        .fetch_message_page("room-1", FetchMessages::default())
        .await
        .unwrap();
    assert!(page.messages.is_empty());
    assert!(!page.not_modified);
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "GET");
    let target = &requests[0].target;
    assert!(target.starts_with("/ocs/v2.php/apps/spreed/api/v1/chat/room-1?"));
    assert_eq!(query_value(target, "format"), Some("json"));
    assert_eq!(query_value(target, "lookIntoFuture"), Some("0"));
    assert_eq!(query_value(target, "lastKnownMessageId"), Some("0"));
    assert_eq!(query_value(target, "limit"), Some("100"));
    assert_eq!(query_value(target, "includeLastKnown"), Some("0"));
    assert_eq!(query_value(target, "markNotificationsAsRead"), Some("0"));
    assert_eq!(query_value(target, "setReadMarker"), Some("0"));
    assert_eq!(query_value(target, "timeout"), None);
    let rest = query_values(target)
        .into_iter()
        .map(|(key, _)| key)
        .collect::<Vec<_>>();
    assert_eq!(
        rest,
        vec![
            "format",
            "includeLastKnown",
            "lastKnownMessageId",
            "limit",
            "lookIntoFuture",
            "markNotificationsAsRead",
            "noStatusUpdate",
            "setReadMarker"
        ]
    );

    // Variants, sorting and foreign-token filtering with preserved cursors.
    let messages = r#"{
        "messages": [
            {"id":11,"timestamp":1700000100,"actorId":"b","actorDisplayName":"Bob","message":{"message":{"text":"nested object text"}},"systemMessage":false,"messageType":"comment"},
            {"id":10,"timestamp":1700000000,"actorId":"a","actorDisplayName":"Alice","messagePlaintext":"plain text","systemMessage":false,"messageType":"comment"},
            {"id":9,"timestamp":1700000000,"actorId":"a","actorDisplayName":"Alice","message":"first","systemMessage":false,"messageType":"comment"},
            {"id":12,"timestamp":1700000200,"actorId":"c","actorDisplayName":"Carol","message":[{"text":"ignored"},{"text":"array"}],"systemMessage":false,"messageType":"comment"},
            {"id":13,"timestamp":1700000300,"actorId":"d","actorDisplayName":"Dave","systemMessage":true,"systemMessageType":"call_started","messageType":"system"},
            {"id":99,"timestamp":1700000400,"conversationToken":"other","actorId":"x","actorDisplayName":"X","message":"foreign"}
        ]
    }"#;
    push_response(
        &queue,
        Response::ocs(messages)
            .header("X-Chat-Last-Given", "55")
            .header("x-chat-last-common-read", "44"),
    );
    let mut request = FetchMessages::default();
    request.since_message_id = Some("123".to_owned());
    request.look_into_future = true;
    request.last_common_read_message_id = Some("44".to_owned());
    request.set_read_marker = false;
    let page = client.fetch_message_page("room-1", request).await.unwrap();
    assert_eq!(page.last_given_message_id.as_deref(), Some("55"));
    assert_eq!(page.last_common_read_message_id.as_deref(), Some("44"));
    assert_eq!(page.messages.len(), 5);
    let ids: Vec<&str> = page.messages.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(ids, ["9", "10", "11", "12", "13"]);
    assert_eq!(page.messages[0].text, "first");
    assert_eq!(page.messages[1].text, "plain text");
    assert_eq!(page.messages[2].text, "nested object text");
    assert_eq!(page.messages[3].text, "comment");
    assert_eq!(page.messages[4].text, "call_started");
    assert!(page.messages[4].system_message);
    assert_eq!(page.messages[4].system_message_type, "call_started");

    let requests = server.requests();
    let target = &requests[1].target;
    assert_eq!(query_value(target, "lookIntoFuture"), Some("1"));
    assert_eq!(query_value(target, "lastKnownMessageId"), Some("123"));
    assert_eq!(query_value(target, "timeout"), Some("30"));
    assert_eq!(query_value(target, "lastCommonReadId"), Some("44"));

    // A body object with no messages key parses as an empty page, keeping headers.
    push_response(
        &queue,
        Response::ocs("{}")
            .header("X-Chat-Last-Given", "56")
            .header("X-Chat-Last-Common-Read", "45"),
    );
    let page = client
        .fetch_message_page("room-1", FetchMessages::default())
        .await
        .unwrap();
    assert!(page.messages.is_empty());
    assert_eq!(page.last_given_message_id.as_deref(), Some("56"));
    assert_eq!(page.last_common_read_message_id.as_deref(), Some("45"));

    // 304 preserves cursor headers too.
    push_response(
        &queue,
        Response::new(304)
            .header("X-Chat-Last-Given", "60")
            .header("X-Chat-Last-Common-Read", "59"),
    );
    let page = client
        .fetch_message_page("room-1", FetchMessages::default())
        .await
        .unwrap();
    assert!(page.not_modified);
    assert!(page.messages.is_empty());
    assert_eq!(page.last_given_message_id.as_deref(), Some("60"));
    assert_eq!(page.last_common_read_message_id.as_deref(), Some("59"));
}

#[tokio::test]
async fn message_details_poll_attachment_and_lifecycle_flags() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &[]).await;

    let huge = "x".repeat(40000);
    let messages = format!(
        r#"[
        {{
            "id":"42","timestamp":1700000000,"actorType":"users","actorId":"alice",
            "actorDisplayName":"Alice",
            "message":"Hi {{mention-user1}} see {{file1}}",
            "messageParameters": {{
                "mention-user1": {{"type":"user","id":"space user","name":"Alice"}},
                "file1": {{"type":"file","id":"77","name":"report.pdf","mimetype":"application/pdf","size":"12345","link":"https://files.example/report"}}
            }},
            "messageType":"comment",
            "reactions":{{"ok":2}},"reactionsSelf":["ok"],
            "isReplyable":true,"referenceId":"ref-1",
            "lastEditTimestamp":1700000050,"expirationTimestamp":1700009999,
            "parent":{{
                "id":"10","timestamp":1699999999,"actorType":"users","actorId":"bob",
                "actorDisplayName":"Bob","message":"parent","messageType":"comment",
                "reactions":{{}},"reactionsSelf":[]
            }},
            "poll":{{
                "id":"5","question":"Lunch?","options":["Yes",{{"label":"Maybe"}},null],
                "votes":{{"option-1":2,"option-2":"bad"}},"status":0,"resultMode":1,
                "maxVotes":2,"votedSelf":[1],"numVoters":3,"draft":true,"threadId":"thread-1",
                "details":[{{"actorType":"users","actorId":"bob","actorDisplayName":"Bob","optionId":1}}]
            }},
            "conversationToken":"room-1"
        }},
        {{
            "id":"43","timestamp":1700000100,"message":"gone","messageType":"comment",
            "systemMessage":"comment_deleted","silent":true
        }},
        {{
            "id":"44","timestamp":1700000200,"message":"{{actor}} joined",
            "systemMessage":"user_added",
            "messageParameters":{{"actor":{{"type":"user","name":"{{actor}}"}}}}
        }},
        {{
            "id":"45","timestamp":1700000300,"message":"poll alt","messageType":"poll",
            "pollId":"9","question":"Lunch?","options":["A"]
        }},
        {{
            "id":"46","timestamp":1700000400,"message":{{"message":{{"text":"{huge}"}}}},
            "messageType":"comment"
        }},
        {{
            "id":"47","timestamp":1700000500,"message":"child","messageType":"comment",
            "parent":{{"id":"10","conversationToken":"other","message":"foreign parent"}}
        }}
        ]"#
    );
    push_response(&queue, Response::ocs(&messages));
    let page = client
        .fetch_message_page("room-1", FetchMessages::default())
        .await
        .unwrap();
    assert_eq!(page.messages.len(), 6);

    let message = &page.messages[0];
    assert_eq!(message.id, "42");
    assert_eq!(message.text, "Hi @\"space user\" see {file1}");
    assert_eq!(message.reactions.get("ok"), Some(&2));
    assert_eq!(message.reactions_self, ["ok"]);
    assert!(message.is_replyable);
    assert_eq!(message.reference_id, "ref-1");
    assert_eq!(message.last_edited_timestamp, Some(1700000050));
    assert_eq!(message.expiration_timestamp, Some(1700009999));
    assert_eq!(message.message_parameters.len(), 2);
    let file = message.file_parameters().next().unwrap();
    assert_eq!(file.id, "77");
    assert_eq!(file.label, "report.pdf");
    assert_eq!(file.mimetype, "application/pdf");
    assert_eq!(file.size, Some(12345));
    assert_eq!(file.link, "https://files.example/report");
    let file_debug = format!("{file:?}");
    assert!(!file_debug.contains("files.example"));
    assert!(!file_debug.contains("https://"));
    let parent = message.parent.as_ref().unwrap();
    assert_eq!(parent.id, "10");
    assert_eq!(parent.text, "parent");
    assert_eq!(parent.reactions, Some(Default::default()));
    assert!(parent.reactions_self.is_empty());
    let poll = message.poll.as_ref().unwrap();
    assert_eq!(poll.id, "5");
    assert_eq!(poll.conversation_token, "room-1");
    assert_eq!(poll.question, "Lunch?");
    assert_eq!(poll.options, ["Yes", "Maybe", ""]);
    assert_eq!(poll.votes.get(&1), Some(&2));
    assert_eq!(poll.votes.len(), 1);
    assert!(poll.has_settings);
    assert_eq!(poll.max_votes, 2);
    assert_eq!(poll.voted_self, [1]);
    assert_eq!(poll.num_voters, 3);
    assert_eq!(poll.details.len(), 1);
    assert_eq!(poll.details[0].actor_id, "bob");
    assert_eq!(poll.details[0].option_id, 1);
    assert!(poll.draft);
    assert_eq!(poll.thread_id, "thread-1");

    let deleted = &page.messages[1];
    assert!(deleted.deleted);
    assert!(deleted.system_message);
    assert_eq!(deleted.system_message_type, "comment_deleted");
    assert!(deleted.silent);

    let joined = &page.messages[2];
    assert_eq!(joined.text, "{actor} joined");
    assert!(joined.system_message);
    assert_eq!(joined.system_message_type, "user_added");
    assert!(!joined.deleted);

    let alt_poll = &page.messages[3];
    assert_eq!(alt_poll.poll.as_ref().unwrap().id, "9");
    assert_eq!(alt_poll.poll.as_ref().unwrap().question, "Lunch?");

    let truncated = &page.messages[4];
    assert_eq!(truncated.text.len(), 16 * 1024);
    assert!(truncated.text_may_be_truncated);

    let child = &page.messages[5];
    assert!(child.parent.is_none());
}

#[tokio::test]
async fn schedule_binds_delivery_time_author_and_reply_without_an_immediate_send() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &["scheduled-messages"]).await;
    let draft = SendMessage::new("Later").reply_to("10").silent(true);
    for (actor, time, valid) in [
        ("alice", 2000000000, true),
        ("bob", 2000000000, false),
        ("alice", 2000000001, false),
    ] {
        let receipt = serde_json::json!({"id":"42","actorId":actor,"sendAt":time,"silent":true});
        push_response(&queue, Response::ocs(&receipt.to_string()));
        assert_eq!(
            client
                .schedule_message("room-1", draft.clone(), 2000000000)
                .await
                .is_ok(),
            valid
        );
    }
    let requests = server.requests();
    assert_eq!(requests.len(), 3);
    for req in requests {
        assert_eq!(req.method, "POST");
        assert_eq!(
            req.target,
            "/ocs/v2.php/apps/spreed/api/v1/chat/room-1/schedule?format=json"
        );
        assert_eq!(
            req.json(),
            serde_json::json!({"message":"Later","replyTo":"10","silent":true,"sendAt":2000000000})
        );
    }
    push_response(
        &queue,
        Response::ocs(r#"{"id":"43","actorId":"alice","sendAt":2000000000,"silent":true}"#),
    );
    client
        .schedule_message("room-1", draft.reply_to(""), 2000000000)
        .await
        .unwrap();
    assert!(
        server
            .requests()
            .last()
            .unwrap()
            .json()
            .get("replyTo")
            .is_none()
    );
}

#[tokio::test]
async fn send_message_with_reply_reference_and_response_checks() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &[]).await;

    push_response(
        &queue,
        Response::ocs(
            r#"{"id":"42","timestamp":1700000200,"actorId":"alice","actorDisplayName":"Alice","message":{"text":"say \"hi\"\nnext line"},"systemMessage":false,"messageType":"comment","conversationToken":"room-1"}"#,
        ).header("X-Chat-Last-Common-Read", "41"),
    );
    let request = SendMessage::new("say \"hi\"\nnext line")
        .reply_to("10")
        .reference_id("ref-1")
        .actor_display_name("Alice")
        .silent(true);
    let sent = client
        .send_message_with_receipt("room-1", request)
        .await
        .unwrap();
    assert_eq!(sent.last_common_read_message_id.as_deref(), Some("41"));
    let debug = format!("{sent:?}");
    assert!(!debug.contains("41") && !debug.contains("say"));
    let message = sent.value;
    assert_eq!(message.id, "42");
    assert_eq!(message.text, "say \"hi\"\nnext line");
    assert_eq!(message.conversation_token, "room-1");

    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "POST");
    assert_eq!(
        requests[0].target,
        "/ocs/v2.php/apps/spreed/api/v1/chat/room-1?format=json"
    );
    let raw_body = requests[0].body_text();
    assert!(raw_body.contains("\\\"hi\\\""));
    assert!(raw_body.contains("\\n"));
    let body = requests[0].json();
    assert_eq!(body["message"], "say \"hi\"\nnext line");
    assert_eq!(body["replyTo"], "10");
    assert_eq!(body["referenceId"], "ref-1");
    assert_eq!(body["actorDisplayName"], "Alice");
    assert_eq!(body["silent"], true);
    assert_eq!(
        requests[0].header("authorization"),
        Some("Basic YWxpY2U6c2VjcmV0")
    );
    assert_eq!(requests[0].header("ocs-apirequest"), Some("true"));

    // Default send omits optional fields.
    push_response(
        &queue,
        Response::ocs(
            r#"{"id":"43","timestamp":1700000300,"message":"hi","messageType":"comment"}"#,
        )
        .header("X-Chat-Last-Common-Read", "42")
        .header("X-Chat-Last-Common-Read", "43"),
    );
    let sent = client
        .send_message_with_receipt("room-1", SendMessage::new("hi"))
        .await
        .unwrap();
    assert!(sent.last_common_read_message_id.is_none());
    assert_eq!(sent.value.id, "43");
    assert_eq!(server.request_count(), 2);
    let body = server.requests().last().unwrap().json();
    assert_eq!(body["message"], "hi");
    assert!(body.get("replyTo").is_none());
    assert!(body.get("silent").is_none());

    // Foreign returned token is rejected.
    push_response(
        &queue,
        Response::ocs(r#"{"id":"44","message":"wrong","conversationToken":"other"}"#),
    );
    let error = client
        .send_message("room-1", SendMessage::new("hi"))
        .await
        .unwrap_err();
    assert_eq!(error.category, ErrorCategory::ParseError);

    // Missing payload is rejected.
    push_response(&queue, Response::ocs("null"));
    let error = client
        .send_message("room-1", SendMessage::new("hi"))
        .await
        .unwrap_err();
    assert_eq!(error.category, ErrorCategory::ParseError);

    let before = server.request_count();
    for (token, text) in [("", "hi"), ("room-1", "")] {
        let error = client
            .send_message(token, SendMessage::new(text))
            .await
            .unwrap_err();
        assert_eq!(error.category, ErrorCategory::InvalidRequest);
    }
    assert_eq!(server.request_count(), before);
}

#[tokio::test]
async fn read_marker_gate_routes_and_void_semantics() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &["chat-read-marker"]).await;

    push_response(
        &queue,
        Response::new(204).header("X-Chat-Last-Common-Read", "73"),
    );
    let receipt = client
        .set_read_marker_with_receipt("room-1", "77")
        .await
        .unwrap();
    assert_eq!(receipt.last_common_read_message_id.as_deref(), Some("73"));
    let request = server.requests().last().unwrap().clone();
    assert_eq!(request.method, "POST");
    assert_eq!(
        request.target,
        "/ocs/v2.php/apps/spreed/api/v1/chat/room-1/read?format=json"
    );
    assert_eq!(request.json()["lastReadMessage"], "77");
    assert_eq!(
        request.header("authorization"),
        Some("Basic YWxpY2U6c2VjcmV0")
    );

    // 200 with an empty body is a success.
    push_response(
        &queue,
        Response::new(200).header("X-Chat-Last-Common-Read", "0"),
    );
    let receipt = client
        .set_read_marker_with_receipt("room-1", "78")
        .await
        .unwrap();
    assert_eq!(receipt.last_common_read_message_id.as_deref(), Some("0"));
    // 200 with a successful OCS envelope is a success.
    push_response(
        &queue,
        Response::ocs("{}").header("X-Chat-Last-Common-Read", "079"),
    );
    let receipt = client
        .set_read_marker_with_receipt("room-1", "79")
        .await
        .unwrap();
    assert!(receipt.last_common_read_message_id.is_none());

    push_response(
        &queue,
        Response::ocs_failure(200, 403, "Forbidden").header("X-Chat-Last-Common-Read", "80"),
    );
    let error = client.set_read_marker("room-1", "80").await.unwrap_err();
    assert_eq!(error.category, ErrorCategory::ProtocolError);
    assert_eq!(error.ocs_status, Some(403));
    assert_eq!(error.operation, "set_read_marker");

    push_response(&queue, Response::text(200, "not json"));
    let error = client.set_read_marker("room-1", "81").await.unwrap_err();
    assert_eq!(error.category, ErrorCategory::ParseError);

    push_response(&queue, Response::new(404));
    let error = client.set_read_marker("room-1", "82").await.unwrap_err();
    assert_eq!(error.category, ErrorCategory::InvalidRequest);
    assert_eq!(error.http_status, Some(404));

    // Unsupported feature is rejected without any marker request.
    client
        .set_session(session_with_features(&server, &["chat-v2"]))
        .unwrap();
    let before = server.request_count();
    let error = client.set_read_marker("room-1", "83").await.unwrap_err();
    assert_eq!(error.category, ErrorCategory::UnsupportedFeature);
    assert_eq!(error.operation, "set_read_marker");
    assert_eq!(server.request_count(), before);

    // Capabilities are fetched when the session started without them.
    client
        .set_session(session_with_features(&server, &[]))
        .unwrap();
    push_response(
        &queue,
        Response::ocs(r#"{"capabilities":{"spreed":{"features":["chat-read-marker"]}}}"#),
    );
    push_response(&queue, Response::new(204));
    client.set_read_marker("room-1", "84").await.unwrap();
    assert_eq!(server.request_count(), before + 2);
    let requests = server.requests();
    assert!(
        requests[requests.len() - 2]
            .target
            .starts_with("/ocs/v2.php/cloud/capabilities?")
    );
    assert!(
        requests[requests.len() - 1]
            .target
            .ends_with("/read?format=json")
    );

    // Missing session is rejected locally.
    client.clear_session();
    let before = server.request_count();
    let error = client.set_read_marker("room-1", "85").await.unwrap_err();
    assert_eq!(error.category, ErrorCategory::InvalidRequest);
    assert_eq!(server.request_count(), before);
}

#[tokio::test]
async fn long_poll_cancellation_closes_request_and_client_recovers() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &[]).await;

    let (started_tx, started_rx) = oneshot::channel();
    let disconnected = Arc::new(AtomicBool::new(false));
    let mut request = FetchMessages::default();
    request.look_into_future = true;
    request.last_known_message_id = Some("7".to_owned());
    request.timeout_seconds = Some(30);
    push_reply(
        &queue,
        Reply::hold(
            Response::ocs("[]"),
            Some(started_tx),
            Arc::clone(&disconnected),
        ),
    );
    let mut future = Box::pin(client.fetch_message_page("room-1", request));
    tokio::select! {
        _ = &mut future => panic!("held long poll completed unexpectedly"),
        started = started_rx => {
            started.expect("hold signal");
        }
    }
    drop(future);

    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while !disconnected.load(Ordering::SeqCst) && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        disconnected.load(Ordering::SeqCst),
        "dropping the held poll should close the connection"
    );

    // The same client remains usable for a later interactive request.
    push_response(&queue, Response::ocs("[]"));
    let list = client
        .fetch_conversations(FetchConversations::default())
        .await
        .unwrap();
    assert!(list.conversations.is_empty());
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    let poll = &requests[0];
    assert!(
        poll.target
            .starts_with("/ocs/v2.php/apps/spreed/api/v1/chat/room-1?")
    );
    assert_eq!(query_value(&poll.target, "lookIntoFuture"), Some("1"));
    assert_eq!(query_value(&poll.target, "lastKnownMessageId"), Some("7"));
    assert_eq!(query_value(&poll.target, "timeout"), Some("30"));
    assert_eq!(requests[1].method, "GET");
}

#[tokio::test]
async fn snapshot_rows_wait_for_a_complete_successful_envelope() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &[]).await;

    // OCS failure wins even when a bad row precedes the metadata.
    let denied = r#"{"ocs":{"data":[{"token":"r"},null],"meta":{"statuscode":403}}}"#;
    push_response(&queue, Response::json(200, denied));
    let error = client
        .fetch_conversations(Default::default())
        .await
        .unwrap_err();
    assert_eq!(error.ocs_status, Some(403));

    for body in [
        r#"{"meta":{},"ocs":{"data":[{"id":7}]}}"#,
        r#"{"ocs":{"data":[{"id":7}],"meta":{}}}{}"#,
        r#"{"ocs":{"data":{"messages":[{"id":7}]},"meta":{},"other":"#,
    ] {
        push_response(&queue, Response::json(200, body));
        let error = client
            .fetch_messages("room-1", Default::default())
            .await
            .unwrap_err();
        assert_eq!(error.category, ErrorCategory::ParseError);
    }

    // Duplicate fields keep the last complete value, never a partial union.
    let repeated = r#"{"ocs":{"data":[{"id":1}],"data":{"messages":[{"id":2}]},"meta":{}}}"#;
    push_response(&queue, Response::json(200, repeated));
    let rows = client
        .fetch_messages("room-1", Default::default())
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].id, "2");
}

#[tokio::test]
async fn a_page_filtered_to_nothing_is_not_an_empty_conversation() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &[]).await;
    // Cover the streaming parser and the fallback for duplicate fields.
    for body in [
        r#"{"ocs":{"data":[{"id":99,"conversationToken":"other"}],"meta":{}}}"#,
        r#"{"ocs":{"data":[],"data":{"messages":[{"id":99,"roomToken":"other"}]},"meta":{}}}"#,
    ] {
        push_response(
            &queue,
            Response::json(200, body).header("X-Chat-Last-Given", "99"),
        );
        let error = client
            .fetch_message_page("room-1", Default::default())
            .await
            .unwrap_err();
        assert_eq!(error.category, ErrorCategory::ProtocolError);
    }
    // A discarded field must not contaminate the authoritative empty array.
    let empty = r#"{"ocs":{"data":[{"id":99,"token":"other"}],"data":[],"meta":{}}}"#;
    push_response(&queue, Response::json(200, empty));
    let page = client
        .fetch_message_page("room-1", Default::default())
        .await
        .unwrap();
    assert!(page.messages.is_empty());
}

#[tokio::test]
async fn strict_wire_errors_and_history_response_limit() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &[]).await;

    push_response(&queue, Response::ocs_failure(200, 403, "Forbidden"));
    let error = client
        .fetch_message_page("room-1", FetchMessages::default())
        .await
        .unwrap_err();
    assert_eq!(error.category, ErrorCategory::ProtocolError);
    assert_eq!(error.ocs_status, Some(403));
    assert!(error.message.contains("OCS error"));
    assert_eq!(error.operation, "fetch_message_page");
    assert!(!format!("{error} {error:?}").contains("Forbidden"));

    push_response(&queue, Response::json(200, r#"{"unexpected":true}"#));
    let error = client
        .fetch_message_page("room-1", FetchMessages::default())
        .await
        .unwrap_err();
    assert_eq!(error.category, ErrorCategory::ParseError);

    push_response(&queue, Response::text(401, "denied"));
    let error = client
        .fetch_message_page("room-1", FetchMessages::default())
        .await
        .unwrap_err();
    assert_eq!(error.category, ErrorCategory::AuthenticationFailed);
    assert_eq!(error.http_status, Some(401));

    push_response(&queue, Response::ocs(r#""not a list""#));
    let error = client
        .fetch_message_page("room-1", FetchMessages::default())
        .await
        .unwrap_err();
    assert_eq!(error.category, ErrorCategory::ParseError);

    push_response(&queue, Response::ocs(r#"{"messages":"bad"}"#));
    let error = client
        .fetch_message_page("room-1", FetchMessages::default())
        .await
        .unwrap_err();
    assert_eq!(error.category, ErrorCategory::ParseError);

    push_response(&queue, Response::ocs(r#""not a list""#));
    let error = client
        .fetch_conversations(Default::default())
        .await
        .unwrap_err();
    assert_eq!(error.category, ErrorCategory::ParseError);

    // History response larger than the byte cap is rejected from its declared
    // length before any JSON decode or body read.
    push_response(
        &queue,
        Response::new(200).declared_length(MAX_JSON_RESPONSE_BYTES as u64 + 1),
    );
    let error = client
        .fetch_message_page("room-1", FetchMessages::default())
        .await
        .unwrap_err();
    assert_eq!(error.category, ErrorCategory::ParseError);
    assert!(error.message.contains("size limit"));

    // Chunked/connection-delimited bodies without a Content-Length are also
    // bounded while streaming, before any JSON decode.
    let oversized = " ".repeat(MAX_JSON_RESPONSE_BYTES + 1);
    push_response(&queue, Response::text(200, oversized).omit_length());
    let error = client
        .fetch_message_page("room-1", FetchMessages::default())
        .await
        .unwrap_err();
    assert_eq!(error.category, ErrorCategory::ParseError);
    assert!(error.message.contains("size limit"));
}

#[tokio::test]
async fn replacing_session_cancels_stale_capability_fetch() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &[]).await;

    let (started_tx, started_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    let disconnected = Arc::new(AtomicBool::new(false));
    push_reply(
        &queue,
        Reply::Hold {
            response: Response::ocs(
                r#"{"capabilities":{"spreed":{"features":["chat-read-marker"]}}}"#,
            ),
            started: Some(started_tx),
            release: Some(release_rx),
            disconnected,
        },
    );

    let mut future = Box::pin(client.set_read_marker("room-1", "77"));
    tokio::select! {
        _ = &mut future => panic!("held capability fetch completed unexpectedly"),
        started = started_rx => {
            started.expect("hold signal");
        }
    }

    // Replace the session while the old capability fetch is outstanding.
    client
        .set_session(session_with_features(&server, &["chat-v2"]))
        .unwrap();
    release_tx.send(()).unwrap();
    let error = future.await.unwrap_err();
    assert_eq!(error.category, ErrorCategory::Cancelled);
    assert_eq!(error.operation, "set_read_marker");

    // The stale response did not overwrite the replacement session's cache.
    let cached = client.cached_capabilities().unwrap();
    assert!(cached.supports("chat-v2"));
    assert!(!cached.supports("chat-read-marker"));
}

#[tokio::test]
async fn malformed_conversation_snapshots_fail_closed() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &[]).await;

    for data in [
        r#"{"rooms":null}"#,
        r#"{"conversations":"bad"}"#,
        r#"{"rooms":[],"conversations":null}"#,
        "{}",
        "42",
        r#"[{"token":"ok"},42]"#,
    ] {
        push_response(&queue, Response::ocs(data));
        let error = client
            .fetch_conversations(Default::default())
            .await
            .unwrap_err();
        assert_eq!(error.category, ErrorCategory::ParseError, "data={data}");
    }

    push_response(&queue, Response::ocs(r#"{"rooms":[]}"#));
    let list = client
        .fetch_conversations(Default::default())
        .await
        .unwrap();
    assert!(list.conversations.is_empty());
    assert!(!list.not_modified);
    push_response(&queue, Response::ocs("[]"));
    let list = client
        .fetch_conversations(Default::default())
        .await
        .unwrap();
    assert!(list.conversations.is_empty());
    push_response(&queue, Response::new(304));
    let list = client
        .fetch_conversations(Default::default())
        .await
        .unwrap();
    assert!(list.not_modified);
}

#[tokio::test]
async fn out_of_range_wire_integers_fail_closed() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &[]).await;

    push_response(
        &queue,
        Response::json(
            200,
            r#"{"ocs":{"meta":{"status":"ok","statuscode":4294967296},"data":[]}}"#,
        ),
    );
    let error = client
        .fetch_conversations(Default::default())
        .await
        .unwrap_err();
    assert_eq!(error.category, ErrorCategory::ProtocolError);
    assert!(error.ocs_status.is_none());

    push_response(
        &queue,
        Response::json(
            200,
            r#"{"ocs":{"meta":{"status":true,"statuscode":100},"data":[]}}"#,
        ),
    );
    let error = client
        .fetch_conversations(Default::default())
        .await
        .unwrap_err();
    assert_eq!(error.category, ErrorCategory::ProtocolError);

    push_response(
        &queue,
        Response::ocs(
            r#"[{"token":"room-1","roomType":4294967299,"isPublic":false,"permissions":4294967295,"attendeePermissions":4294967295,"callPermissions":4294967295,"defaultPermissions":4294967295,"participantFlags":4294967295,"mentionPermissions":4294967295}]"#,
        ),
    );
    let list = client
        .fetch_conversations(Default::default())
        .await
        .unwrap();
    let conversation = &list.conversations[0];
    assert_eq!(conversation.room_type, 0);
    assert!(!conversation.is_public);
    assert_eq!(conversation.permissions, 0);
    assert_eq!(conversation.attendee_permissions, 0);
    assert_eq!(conversation.call_permissions, 0);
    assert_eq!(conversation.default_permissions, 0);
    assert_eq!(conversation.participant_flags, 0);
    assert_eq!(conversation.mention_permissions, 0);

    push_response(
        &queue,
        Response::ocs(
            r#"[{"id":"1","message":"poll","messageType":"comment","reactions":{"ok":4294967295},"poll":{"id":"5","question":"Q","options":["A"],"votes":{"option-1":4294967295},"votedSelf":[4294967296,1],"maxVotes":4294967296,"details":[{"actorId":"a","optionId":4294967296}]}}]"#,
        ),
    );
    let page = client
        .fetch_message_page("room-1", FetchMessages::default())
        .await
        .unwrap();
    let message = &page.messages[0];
    assert!(!message.reactions.contains_key("ok"));
    let poll = message.poll.as_ref().unwrap();
    assert!(!poll.votes.contains_key(&1));
    assert_eq!(poll.voted_self, [1]);
    assert_eq!(poll.max_votes, 1);
    assert_eq!(poll.details[0].option_id, 0);
}

#[tokio::test]
async fn multibyte_truncation_is_flagged_and_parameter_order_preserved() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &[]).await;
    let huge = "€".repeat(6000);
    let body = serde_json::json!([
        {"id":"1","timestamp":1700000001,"message":huge.clone(),"messageType":"comment"},
        {"id":"2","timestamp":1700000002,"message":{"message":{"text":huge.clone()}},"messageType":"comment"},
        {"id":"3","timestamp":1700000003,"message":"{name}","messageType":"comment","messageParameters":{"name":{"type":"user","name":huge.clone()}}},
        {"id":"4","timestamp":" 1700000004 ","message":"short","messageType":"comment",
         "referenceId":"文".repeat(257),"reactionsSelf":["é".repeat(200)]},
        {"id":"5","timestamp":1700000005,"message":"See {zfile} and {afile}","messageType":"comment","messageParameters":{"zfile":{"type":"file","id":"1","name":"z.txt","size":"10"},"afile":{"type":"file","id":"2","name":"a.txt","size":"20"}}},
        {"id":"6","timestamp":1700000006,"message":"","messageType":"comment","messageParameters":{"file":{"type":"file","id":"3"}}}
    ]);
    push_response(&queue, Response::ocs(&body.to_string()));
    let page = client
        .fetch_message_page("room-1", FetchMessages::default())
        .await
        .unwrap();
    for message in &page.messages[0..3] {
        assert_eq!(message.text.len(), 16383, "id={}", message.id);
        assert!(message.text_may_be_truncated, "id={}", message.id);
    }
    let short = &page.messages[3];
    assert_eq!(short.text, "short");
    assert!(!short.text_may_be_truncated);
    assert_eq!(short.timestamp, Some(1700000004));
    assert_eq!(short.reference_id, "文".repeat(256));
    assert_eq!(short.reactions_self, ["é".repeat(200)]);

    let ordered = &page.messages[4];
    let names: Vec<&str> = ordered
        .message_parameters
        .iter()
        .map(|parameter| parameter.name.as_str())
        .collect();
    assert_eq!(names, ["zfile", "afile"]);
    let files: Vec<&str> = ordered
        .file_parameters()
        .map(|parameter| parameter.name.as_str())
        .collect();
    assert_eq!(files, ["zfile", "afile"]);
    assert_eq!(ordered.file_only_count(), 0);
    assert_eq!(page.messages[5].text, "");
    assert_eq!(page.messages[5].file_only_count(), 1);
}

#[tokio::test]
async fn cursor_headers_only_parsed_on_304_or_after_ocs_success() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &[]).await;
    let invalid_cursor = "9".repeat(300);

    push_response(
        &queue,
        Response::text(401, "denied").header("X-Chat-Last-Given", &invalid_cursor),
    );
    let error = client
        .fetch_message_page("room-1", FetchMessages::default())
        .await
        .unwrap_err();
    assert_eq!(error.category, ErrorCategory::AuthenticationFailed);

    push_response(
        &queue,
        Response::ocs_failure(200, 403, "Forbidden").header("X-Chat-Last-Given", &invalid_cursor),
    );
    let error = client
        .fetch_message_page("room-1", FetchMessages::default())
        .await
        .unwrap_err();
    assert_eq!(error.category, ErrorCategory::ProtocolError);
    assert_eq!(error.ocs_status, Some(403));

    push_response(
        &queue,
        Response::ocs("[]").header("X-Chat-Last-Given", &invalid_cursor),
    );
    let error = client
        .fetch_message_page("room-1", FetchMessages::default())
        .await
        .unwrap_err();
    assert_eq!(error.category, ErrorCategory::ParseError);

    push_response(
        &queue,
        Response::new(304).header("X-Chat-Last-Given", &invalid_cursor),
    );
    let error = client
        .fetch_message_page("room-1", FetchMessages::default())
        .await
        .unwrap_err();
    assert_eq!(error.category, ErrorCategory::ParseError);
}

fn with_cursor_headers(mut response: Response, name: &str, values: &[&str]) -> Response {
    for value in values {
        response = response.header(name, *value);
    }
    response
}

async fn expect_cursor_parse_error(
    server: &TestServer,
    queue: &ReplyQueue,
    client: &Client,
    response: Response,
    label: &str,
) {
    let before = server.request_count();
    push_response(queue, response);
    let result = client
        .fetch_message_page("room-1", FetchMessages::default())
        .await;
    let error = match result {
        Ok(_) => panic!("{label}: expected ParseError, got success"),
        Err(error) => error,
    };
    assert_eq!(error.category, ErrorCategory::ParseError, "{label}");
    assert_eq!(error.operation, "fetch_message_page", "{label}");
    assert!(error.message.contains("cursor"), "{label}");
    assert_eq!(server.request_count(), before + 1, "{label}");
}

#[tokio::test]
async fn duplicate_cursor_headers_fail_closed_on_success_and_304() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &[]).await;

    for name in ["X-Chat-Last-Given", "X-Chat-Last-Common-Read"] {
        for (case, first, second) in [
            ("equal duplicate", "55", "55"),
            ("conflicting duplicate", "55", "66"),
        ] {
            let get = with_cursor_headers(Response::ocs("[]"), name, &[first, second]);
            expect_cursor_parse_error(&server, &queue, &client, get, &format!("GET {case} {name}"))
                .await;

            let not_modified = with_cursor_headers(Response::new(304), name, &[first, second]);
            expect_cursor_parse_error(
                &server,
                &queue,
                &client,
                not_modified,
                &format!("304 {case} {name}"),
            )
            .await;
        }
    }
}

#[tokio::test]
async fn unreadable_cursor_headers_fail_closed_on_success_and_304() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &[]).await;

    let too_long = "7".repeat(256);
    for name in ["X-Chat-Last-Given", "X-Chat-Last-Common-Read"] {
        for (case, values) in [
            ("one dot", vec!["."]),
            ("two dots", vec![".."]),
            ("too long for the next request", vec![too_long.as_str()]),
            ("single obs-text", vec!["55é"]),
            ("valid then obs-text", vec!["55", "66é"]),
            ("obs-text then valid", vec!["66é", "55"]),
        ] {
            let get = with_cursor_headers(Response::ocs("[]"), name, &values);
            expect_cursor_parse_error(&server, &queue, &client, get, &format!("GET {case} {name}"))
                .await;

            let not_modified = with_cursor_headers(Response::new(304), name, &values);
            expect_cursor_parse_error(
                &server,
                &queue,
                &client,
                not_modified,
                &format!("304 {case} {name}"),
            )
            .await;
        }
    }
}

#[tokio::test]
async fn history_row_cursors_can_be_sent_back_to_the_server() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &[]).await;

    // History uses the first and last row IDs as fallback cursors.
    expect_cursor_parse_error(
        &server,
        &queue,
        &client,
        Response::ocs(r#"[{"id":"1"},{"id":".."}]"#),
        "invalid history row",
    )
    .await;

    let limit = "x".repeat(255);
    push_response(
        &queue,
        Response::ocs("[]").header("X-Chat-Last-Given", &limit),
    );
    let page = client
        .fetch_message_page("room-1", FetchMessages::default())
        .await
        .unwrap();
    let mut next = FetchMessages::default();
    next.last_known_message_id = page.last_given_message_id;
    push_response(&queue, Response::new(304));
    client.fetch_message_page("room-1", next).await.unwrap();
    assert_eq!(
        query_value(
            &server.requests().last().unwrap().target,
            "lastKnownMessageId"
        ),
        Some(limit.as_str())
    );
}

#[tokio::test]
async fn cursor_denials_win_and_unrelated_headers_are_ignored() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &[]).await;

    for name in ["X-Chat-Last-Given", "X-Chat-Last-Common-Read"] {
        let denied = with_cursor_headers(Response::text(401, "denied"), name, &["55", "66é"]);
        push_response(&queue, denied);
        let error = client
            .fetch_message_page("room-1", FetchMessages::default())
            .await
            .unwrap_err();
        assert_eq!(error.category, ErrorCategory::AuthenticationFailed);
        assert_eq!(error.http_status, Some(401));

        let ocs_denied = with_cursor_headers(
            Response::ocs_failure(200, 403, "Forbidden"),
            name,
            &["55", "66é"],
        );
        push_response(&queue, ocs_denied);
        let error = client
            .fetch_message_page("room-1", FetchMessages::default())
            .await
            .unwrap_err();
        assert_eq!(error.category, ErrorCategory::ProtocolError);
        assert_eq!(error.ocs_status, Some(403));
    }

    let unrelated = Response::ocs("[]")
        .header("X-Media-Note", "café")
        .header("X-Other", "one")
        .header("X-Other", "deuxé");
    push_response(&queue, unrelated);
    let page = client
        .fetch_message_page("room-1", FetchMessages::default())
        .await
        .unwrap();
    assert!(page.last_given_message_id.is_none());
    assert!(page.last_common_read_message_id.is_none());

    let legacy = Response::ocs("[]")
        .header("X-Chat-Last-Given", "")
        .header("X-Chat-Last-Common-Read", " 44 ");
    push_response(&queue, legacy);
    let page = client
        .fetch_message_page("room-1", FetchMessages::default())
        .await
        .unwrap();
    assert!(page.last_given_message_id.is_none());
    assert_eq!(page.last_common_read_message_id.as_deref(), Some("44"));
}

#[tokio::test]
async fn debug_redacts_message_conversation_and_send_sentinels() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &[]).await;

    push_response(
        &queue,
        Response::ocs(
            r#"{"token":"room-1","id":"1","displayName":"SENTINEL_DISPLAY","description":"SENTINEL_DESC","attendeePin":"SENTINEL_PIN","sessionId":"SENTINEL_SESSION","statusMessage":"SENTINEL_STATUS","lastMessage":{"message":"SENTINEL_QUOTE","actorDisplayName":"SENTINEL_PARENT_AUTHOR"}}"#,
        ),
    );
    let conversation = client.fetch_conversation("room-1").await.unwrap();
    for debug in [
        format!("{conversation:?}"),
        format!("{:?}", conversation.last_message.as_ref().unwrap()),
    ] {
        assert!(!debug.contains("SENTINEL"), "leaked: {debug}");
    }

    push_response(
        &queue,
        Response::ocs(
            r#"[{"id":"1","message":"SENTINEL_BODY","actorDisplayName":"SENTINEL_AUTHOR","messageType":"comment","messageParameters":{"p":{"type":"file","id":"42","name":"SENTINEL_LABEL","label":"SENTINEL_PARAM_LABEL","link":"https://sentinel.example/SENTINEL_LINK","text":"SENTINEL_PARAM_TEXT","mimetype":"text/plain","size":"10"}},"parent":{"id":"0","message":"SENTINEL_PARENT_BODY","actorDisplayName":"SENTINEL_PARENT"},"poll":{"id":"5","question":"SENTINEL_QUESTION","options":["SENTINEL_OPTION"],"details":[{"actorDisplayName":"SENTINEL_VOTER","actorId":"a","optionId":1}]},"reactions":{"SENTINEL_EMOJI":1}}]"#,
        ),
    );
    let page = client
        .fetch_message_page("room-1", FetchMessages::default())
        .await
        .unwrap();
    let message = &page.messages[0];
    let parameter = &message.message_parameters[0];
    let parent = message.parent.as_ref().unwrap();
    let poll = message.poll.as_ref().unwrap();
    for debug in [
        format!("{message:?}"),
        format!("{parameter:?}"),
        format!("{parent:?}"),
        format!("{poll:?}"),
        format!("{:?}", poll.details[0]),
    ] {
        assert!(!debug.contains("SENTINEL"), "leaked: {debug}");
        assert!(!debug.contains("sentinel.example"), "leaked: {debug}");
    }

    let send = SendMessage::new("SENTINEL_SEND_BODY")
        .reference_id("SENTINEL_REF")
        .reply_to("SENTINEL_REPLY")
        .actor_display_name("SENTINEL_ACTOR");
    assert!(!format!("{send:?}").contains("SENTINEL"));
}

#[tokio::test]
async fn capabilities_refresh_forces_get_invalidation_and_recovery() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &["chat-read-marker"]).await;

    // Legacy fetch still returns seeded cache without network IO.
    let cached = client.fetch_capabilities().await.unwrap();
    assert!(cached.supports("chat-read-marker"));
    assert_eq!(server.request_count(), 0);

    // Explicit refresh forces a real GET and invalidates the old cache first.
    let (started_tx, started_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    push_reply(
        &queue,
        Reply::Hold {
            response: Response::ocs(r#"{"capabilities":{"spreed":{"features":["chat-unread"]}}}"#),
            started: Some(started_tx),
            release: Some(release_rx),
            disconnected: Arc::new(AtomicBool::new(false)),
        },
    );
    let mut refresh = Box::pin(client.refresh_capabilities());
    tokio::select! {
        _ = &mut refresh => panic!("held refresh completed unexpectedly"),
        started = started_rx => started.expect("refresh started"),
    }
    assert!(client.cached_capabilities().is_none());
    assert!(!client.supports("chat-read-marker"));
    release_tx.send(()).unwrap();
    let changed = refresh.await.unwrap();
    assert!(changed.supports("chat-unread"));
    assert!(!changed.supports("chat-read-marker"));
    assert_eq!(server.request_count(), 1);
    let request = server.requests().remove(0);
    assert_eq!(request.target, "/ocs/v2.php/cloud/capabilities?format=json");
    assert_eq!(
        request.header("authorization"),
        Some("Basic YWxpY2U6c2VjcmV0")
    );
    // Cached fetch now serves the refreshed values without another GET.
    let cached = client.fetch_capabilities().await.unwrap();
    assert!(cached.supports("chat-unread"));
    assert_eq!(server.request_count(), 1);

    // A failed current refresh propagates 401 and leaves the cache invalidated
    // so a later cached fetch recovers from the server.
    push_response(&queue, Response::text(401, "denied"));
    let error = client.refresh_capabilities().await.unwrap_err();
    assert_eq!(error.category, ErrorCategory::AuthenticationFailed);
    assert_eq!(error.http_status, Some(401));
    assert_eq!(error.operation, "refresh_capabilities");
    assert!(client.cached_capabilities().is_none());
    assert!(!client.supports("chat-unread"));
    push_response(
        &queue,
        Response::ocs(r#"{"capabilities":{"spreed":{"features":["favorites"]}}}"#),
    );
    let recovered = client.fetch_capabilities().await.unwrap();
    assert!(recovered.supports("favorites"));
    assert_eq!(server.request_count(), 3);
    assert!(client.cached_capabilities().is_some());
}

#[tokio::test]
async fn capability_refresh_revision_guards_stale_load_and_superseded_401() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &[]).await;

    // Hold an old gated-write capability autoload that would allow the marker.
    let (started_tx, started_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    push_reply(
        &queue,
        Reply::Hold {
            response: Response::ocs(
                r#"{"capabilities":{"spreed":{"features":["chat-read-marker"]}}}"#,
            ),
            started: Some(started_tx),
            release: Some(release_rx),
            disconnected: Arc::new(AtomicBool::new(false)),
        },
    );
    let mut write = Box::pin(client.set_read_marker("room-1", "77"));
    tokio::select! {
        _ = &mut write => panic!("held preflight completed unexpectedly"),
        started = started_rx => started.expect("autoload started"),
    }

    // Newer explicit refresh returns changed capabilities without the feature.
    push_response(
        &queue,
        Response::ocs(r#"{"capabilities":{"spreed":{"features":["chat-unread"]}}}"#),
    );
    let refreshed = client.refresh_capabilities().await.unwrap();
    assert!(!refreshed.supports("chat-read-marker"));
    release_tx.send(()).unwrap();
    let error = write.await.unwrap_err();
    assert_eq!(error.category, ErrorCategory::UnsupportedFeature);
    assert_eq!(error.operation, "set_read_marker");
    let cached = client.cached_capabilities().unwrap();
    assert!(cached.supports("chat-unread"));
    assert!(!cached.supports("chat-read-marker"));
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert!(requests.iter().all(|request| {
        request
            .target
            .starts_with("/ocs/v2.php/cloud/capabilities?")
    }));

    // A real 401 for the still-current login is not hushed by revision
    // supersession: newer refresh succeeds, then the old held 401 resolves.
    client
        .set_session(session_with_features(&server, &[]))
        .unwrap();
    let (started_tx, started_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    push_reply(
        &queue,
        Reply::Hold {
            response: Response::text(401, "denied"),
            started: Some(started_tx),
            release: Some(release_rx),
            disconnected: Arc::new(AtomicBool::new(false)),
        },
    );
    let mut first_refresh = Box::pin(client.refresh_capabilities());
    tokio::select! {
        _ = &mut first_refresh => panic!("held refresh completed unexpectedly"),
        started = started_rx => started.expect("first refresh started"),
    }
    push_response(
        &queue,
        Response::ocs(r#"{"capabilities":{"spreed":{"features":["favorites"]}}}"#),
    );
    let second = client.refresh_capabilities().await.unwrap();
    assert!(second.supports("favorites"));
    release_tx.send(()).unwrap();
    let error = first_refresh.await.unwrap_err();
    assert_eq!(error.category, ErrorCategory::AuthenticationFailed);
    assert_eq!(error.http_status, Some(401));
    assert_eq!(error.operation, "refresh_capabilities");
    let cached = client.cached_capabilities().unwrap();
    assert!(cached.supports("favorites"));

    // Dropping (cancelling) an invalidating refresh leaves the cache invalid;
    // a later fetch performs a real load and recovers.
    let (started_tx, started_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    push_reply(
        &queue,
        Reply::Hold {
            response: Response::ocs(r#"{"capabilities":{"spreed":{"features":["chat-v2"]}}}"#),
            started: Some(started_tx),
            release: Some(release_rx),
            disconnected: Arc::new(AtomicBool::new(false)),
        },
    );
    let mut cancelled = Box::pin(client.refresh_capabilities());
    tokio::select! {
        _ = &mut cancelled => panic!("held refresh completed unexpectedly"),
        started = started_rx => started.expect("cancelled refresh started"),
    }
    assert!(client.cached_capabilities().is_none());
    drop(cancelled);
    let _ = release_tx.send(());
    push_response(
        &queue,
        Response::ocs(r#"{"capabilities":{"spreed":{"features":["chat-read-marker"]}}}"#),
    );
    let recovered = client.fetch_capabilities().await.unwrap();
    assert!(recovered.supports("chat-read-marker"));
    assert!(client.cached_capabilities().is_some());
}

#[tokio::test]
async fn delayed_failed_capability_preflight_isolated_from_session_boundaries() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &[]).await;

    // Old malformed success body after set_session replacement -> Cancelled,
    // replacement cache intact, no marker POST follow-on.
    let (started_tx, started_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    push_reply(
        &queue,
        Reply::Hold {
            response: Response::json(200, "not-json"),
            started: Some(started_tx),
            release: Some(release_rx),
            disconnected: Arc::new(AtomicBool::new(false)),
        },
    );
    let mut write = Box::pin(client.set_read_marker("room-1", "77"));
    tokio::select! {
        _ = &mut write => panic!("held preflight completed unexpectedly"),
        started = started_rx => started.expect("preflight started"),
    }
    client
        .set_session(session_with_features(&server, &["chat-v2"]))
        .unwrap();
    release_tx.send(()).unwrap();
    let error = write.await.unwrap_err();
    assert_eq!(error.category, ErrorCategory::Cancelled);
    assert_eq!(error.operation, "set_read_marker");
    let cached = client.cached_capabilities().unwrap();
    assert!(cached.supports("chat-v2"));
    assert!(!cached.supports("chat-read-marker"));
    assert_eq!(server.request_count(), 1);
    assert!(
        server.requests()[0]
            .target
            .starts_with("/ocs/v2.php/cloud/capabilities?")
    );

    // Old 401 after clear_session -> Cancelled, not AuthenticationFailed.
    client
        .set_session(session_with_features(&server, &[]))
        .unwrap();
    let (started_tx, started_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    push_reply(
        &queue,
        Reply::Hold {
            response: Response::text(401, "denied"),
            started: Some(started_tx),
            release: Some(release_rx),
            disconnected: Arc::new(AtomicBool::new(false)),
        },
    );
    let mut write = Box::pin(client.set_read_marker("room-1", "78"));
    tokio::select! {
        _ = &mut write => panic!("held preflight completed unexpectedly"),
        started = started_rx => started.expect("preflight started"),
    }
    client.clear_session();
    release_tx.send(()).unwrap();
    let error = write.await.unwrap_err();
    assert_eq!(error.category, ErrorCategory::Cancelled);
    assert_eq!(error.operation, "set_read_marker");
    assert!(!client.has_session());
    assert!(client.cached_capabilities().is_none());
    assert_eq!(server.request_count(), 2);
    assert!(
        server
            .requests()
            .iter()
            .all(|request| !request.target.contains("/read?"))
    );

    // Old 500 after set_session replacement -> Cancelled, new seeded cache stays.
    client
        .set_session(session_with_features(&server, &[]))
        .unwrap();
    let (started_tx, started_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    push_reply(
        &queue,
        Reply::Hold {
            response: Response::text(500, "failed"),
            started: Some(started_tx),
            release: Some(release_rx),
            disconnected: Arc::new(AtomicBool::new(false)),
        },
    );
    let mut write = Box::pin(client.set_read_marker("room-1", "79"));
    tokio::select! {
        _ = &mut write => panic!("held preflight completed unexpectedly"),
        started = started_rx => started.expect("preflight started"),
    }
    client
        .set_session(session_with_features(&server, &["chat-unread"]))
        .unwrap();
    release_tx.send(()).unwrap();
    let error = write.await.unwrap_err();
    assert_eq!(error.category, ErrorCategory::Cancelled);
    assert_eq!(error.operation, "set_read_marker");
    let cached = client.cached_capabilities().unwrap();
    assert!(cached.supports("chat-unread"));
    assert_eq!(server.request_count(), 3);

    // Replacement also cancels a held explicit refresh without overwriting the
    // replacement session's seeded capabilities.
    let (started_tx, started_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    push_reply(
        &queue,
        Reply::Hold {
            response: Response::ocs(
                r#"{"capabilities":{"spreed":{"features":["chat-read-marker"]}}}"#,
            ),
            started: Some(started_tx),
            release: Some(release_rx),
            disconnected: Arc::new(AtomicBool::new(false)),
        },
    );
    let mut refresh = Box::pin(client.refresh_capabilities());
    tokio::select! {
        _ = &mut refresh => panic!("held refresh completed unexpectedly"),
        started = started_rx => started.expect("refresh started"),
    }
    client
        .set_session(session_with_features(&server, &["chat-v2"]))
        .unwrap();
    release_tx.send(()).unwrap();
    let error = refresh.await.unwrap_err();
    assert_eq!(error.category, ErrorCategory::Cancelled);
    assert_eq!(error.operation, "refresh_capabilities");
    let cached = client.cached_capabilities().unwrap();
    assert!(cached.supports("chat-v2"));
    assert!(!cached.supports("chat-read-marker"));
    assert!(
        server
            .requests()
            .iter()
            .all(|request| !request.target.contains("/read?"))
    );
}

#[test]
fn fetch_messages_debug_redacts_supplied_strings() {
    let mut request = FetchMessages::default();
    request.last_known_message_id = Some("SENTINEL_LAST".to_owned());
    request.since_message_id = Some("SENTINEL_SINCE".to_owned());
    request.last_common_read_message_id = Some("SENTINEL_COMMON".to_owned());
    request.thread_id = Some("SENTINEL_THREAD".to_owned());
    request.limit = 37;
    request.look_into_future = true;
    request.timeout_seconds = Some(12);
    request.set_read_marker = true;
    request.include_last_known = true;
    request.no_status_update = true;
    request.mark_notifications_as_read = true;
    let debug = format!("{request:?}");
    for sentinel in [
        "SENTINEL_LAST",
        "SENTINEL_SINCE",
        "SENTINEL_COMMON",
        "SENTINEL_THREAD",
    ] {
        assert!(
            !debug.contains(sentinel),
            "Debug leaked {sentinel}: {debug}"
        );
    }
    assert!(debug.contains("FetchMessages"));
    assert!(debug.contains("limit: 37"));
    assert!(debug.contains("look_into_future: true"));
    assert!(debug.contains("timeout_seconds: Some(12)"));
    assert!(debug.contains("has_last_known_message_id: true"));
    assert!(debug.contains("has_since_message_id: true"));
    assert!(debug.contains("has_last_common_read_message_id: true"));
    assert!(debug.contains("has_thread_id: true"));
}

#[tokio::test]
async fn ordinary_cold_autoloads_share_epoch_and_first_success_wins() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &[]).await;

    let (started1_tx, started1_rx) = oneshot::channel();
    let (release1_tx, release1_rx) = oneshot::channel();
    push_reply(
        &queue,
        Reply::Hold {
            response: Response::ocs(
                r#"{"capabilities":{"spreed":{"features":["chat-read-marker","chat-unread"]}}}"#,
            ),
            started: Some(started1_tx),
            release: Some(release1_rx),
            disconnected: Arc::new(AtomicBool::new(false)),
        },
    );
    let (started2_tx, started2_rx) = oneshot::channel();
    let (release2_tx, release2_rx) = oneshot::channel();
    push_reply(
        &queue,
        Reply::Hold {
            response: Response::ocs(r#"{"capabilities":{"spreed":{"features":["chat-v2"]}}}"#),
            started: Some(started2_tx),
            release: Some(release2_rx),
            disconnected: Arc::new(AtomicBool::new(false)),
        },
    );

    let mut read_op = Box::pin(client.set_read_marker("room-1", "77"));
    tokio::select! {
        _ = &mut read_op => panic!("held autoload completed unexpectedly"),
        started = started1_rx => started.expect("first autoload started"),
    }
    let mut unread_op = Box::pin(client.mark_conversation_unread("room-1"));
    tokio::select! {
        _ = &mut unread_op => panic!("held autoload completed unexpectedly"),
        started = started2_rx => started.expect("second autoload started"),
    }

    // Releasing the first ordinary response must let it proceed to its write;
    // the second unrelated autoload must not have invalidated its epoch.
    push_response(&queue, Response::new(204));
    release1_tx.send(()).unwrap();
    read_op
        .await
        .expect("first ordinary autoload must remain usable");
    let cached = client.cached_capabilities().unwrap();
    assert!(cached.supports("chat-read-marker"));
    assert!(cached.supports("chat-unread"));
    assert!(!cached.supports("chat-v2"));

    // The second same-epoch completion uses the first current successful
    // value, never overwrites it, and still lets its gated write proceed.
    push_response(&queue, Response::new(204));
    release2_tx.send(()).unwrap();
    unread_op
        .await
        .expect("second same-epoch autoload must use the current value");
    let cached = client.cached_capabilities().unwrap();
    assert!(cached.supports("chat-read-marker"));
    assert!(cached.supports("chat-unread"));
    assert!(!cached.supports("chat-v2"));

    let requests = server.requests();
    assert_eq!(requests.len(), 4);
    assert_eq!(
        requests
            .iter()
            .filter(|request| request
                .target
                .starts_with("/ocs/v2.php/cloud/capabilities?"))
            .count(),
        2
    );
    assert!(requests.iter().any(|request| {
        request.method == "POST"
            && request
                .target
                .starts_with("/ocs/v2.php/apps/spreed/api/v1/chat/room-1/read?")
    }));
    assert!(requests.iter().any(|request| {
        request.method == "DELETE"
            && request
                .target
                .starts_with("/ocs/v2.php/apps/spreed/api/v1/chat/room-1/read?")
    }));
}

#[tokio::test]
async fn explicit_refresh_wins_over_same_epoch_loads() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &["chat-read-marker"]).await;

    // Load starts while explicit refresh is pending, but refresh succeeds
    // first: the delayed load must not overwrite or authorize a write.
    let (refresh_started_tx, refresh_started_rx) = oneshot::channel();
    let (refresh_release_tx, refresh_release_rx) = oneshot::channel();
    push_reply(
        &queue,
        Reply::Hold {
            response: Response::ocs(r#"{"capabilities":{"spreed":{"features":["chat-unread"]}}}"#),
            started: Some(refresh_started_tx),
            release: Some(refresh_release_rx),
            disconnected: Arc::new(AtomicBool::new(false)),
        },
    );
    let mut refresh = Box::pin(client.refresh_capabilities());
    tokio::select! {
        _ = &mut refresh => panic!("held refresh completed unexpectedly"),
        started = refresh_started_rx => started.expect("refresh started"),
    }
    let (load_started_tx, load_started_rx) = oneshot::channel();
    let (load_release_tx, load_release_rx) = oneshot::channel();
    push_reply(
        &queue,
        Reply::Hold {
            response: Response::ocs(
                r#"{"capabilities":{"spreed":{"features":["chat-read-marker"]}}}"#,
            ),
            started: Some(load_started_tx),
            release: Some(load_release_rx),
            disconnected: Arc::new(AtomicBool::new(false)),
        },
    );
    let mut write = Box::pin(client.set_read_marker("room-1", "77"));
    tokio::select! {
        _ = &mut write => panic!("held autoload completed unexpectedly"),
        started = load_started_rx => started.expect("autoload started while refresh pending"),
    }
    refresh_release_tx.send(()).unwrap();
    let refreshed = refresh.await.unwrap();
    assert!(refreshed.supports("chat-unread"));
    assert!(!refreshed.supports("chat-read-marker"));
    load_release_tx.send(()).unwrap();
    let error = write.await.unwrap_err();
    assert_eq!(error.category, ErrorCategory::UnsupportedFeature);
    assert_eq!(error.operation, "set_read_marker");
    let cached = client.cached_capabilities().unwrap();
    assert!(cached.supports("chat-unread"));
    assert!(!cached.supports("chat-read-marker"));
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert!(requests.iter().all(|request| {
        request
            .target
            .starts_with("/ocs/v2.php/cloud/capabilities?")
    }));

    // Ordinary completion first in the same epoch may be used, but the later
    // explicit refresh still wins and overwrites it.
    let (server2, queue2) = TestServer::queued().await;
    let client2 = authenticated(&server2, &[]).await;
    let (refresh_started_tx, refresh_started_rx) = oneshot::channel();
    let (refresh_release_tx, refresh_release_rx) = oneshot::channel();
    push_reply(
        &queue2,
        Reply::Hold {
            response: Response::ocs(r#"{"capabilities":{"spreed":{"features":["chat-unread"]}}}"#),
            started: Some(refresh_started_tx),
            release: Some(refresh_release_rx),
            disconnected: Arc::new(AtomicBool::new(false)),
        },
    );
    let mut refresh = Box::pin(client2.refresh_capabilities());
    tokio::select! {
        _ = &mut refresh => panic!("held refresh completed unexpectedly"),
        started = refresh_started_rx => started.expect("refresh started"),
    }
    let (load_started_tx, load_started_rx) = oneshot::channel();
    let (load_release_tx, load_release_rx) = oneshot::channel();
    push_reply(
        &queue2,
        Reply::Hold {
            response: Response::ocs(
                r#"{"capabilities":{"spreed":{"features":["chat-read-marker"]}}}"#,
            ),
            started: Some(load_started_tx),
            release: Some(load_release_rx),
            disconnected: Arc::new(AtomicBool::new(false)),
        },
    );
    let mut write = Box::pin(client2.set_read_marker("room-1", "78"));
    tokio::select! {
        _ = &mut write => panic!("held autoload completed unexpectedly"),
        started = load_started_rx => started.expect("autoload started"),
    }
    push_response(&queue2, Response::new(204));
    load_release_tx.send(()).unwrap();
    write
        .await
        .expect("same-epoch load may authorize before refresh returns");
    let interim = client2.cached_capabilities().unwrap();
    assert!(interim.supports("chat-read-marker"));
    refresh_release_tx.send(()).unwrap();
    let refreshed = refresh.await.unwrap();
    assert!(refreshed.supports("chat-unread"));
    assert!(!refreshed.supports("chat-read-marker"));
    let cached = client2.cached_capabilities().unwrap();
    assert!(cached.supports("chat-unread"));
    assert!(!cached.supports("chat-read-marker"));
    assert!(server2.requests().iter().any(|request| {
        request.method == "POST"
            && request
                .target
                .starts_with("/ocs/v2.php/apps/spreed/api/v1/chat/room-1/read?")
    }));
}
