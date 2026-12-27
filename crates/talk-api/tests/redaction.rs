mod support;

use support::{Response, TestServer, push_response};
use support::{
    assert_debug_absent, assert_debug_contains, assert_debug_redacted, assert_error_redacted,
    authenticated,
};
use talk_api::{
    Client, ErrorCategory, FetchConversations, FetchMentionSuggestions, FetchMessages,
    FetchParticipants, Installation, JoinConversation, LoginPollResult,
};

#[tokio::test]
async fn debug_redacts_auth_session_and_capability_nested_models() {
    let (server, queue) = TestServer::queued().await;
    let base = server.base_url();
    let client = Client::new(Installation::parse(&base).unwrap()).unwrap();

    push_response(
        &queue,
        Response::json(
            200,
            format!(
                r#"{{"poll":{{"endpoint":"{base}/poll","token":"SENTINEL_POLL_TOKEN"}},"login":"{base}/SENTINEL_LOGIN_PATH"}}"#
            ),
        ),
    );
    let start = client.begin_login().await.unwrap();
    assert_eq!(start.poll_token, "SENTINEL_POLL_TOKEN");
    assert_eq!(start.poll_endpoint, format!("{base}/poll"));
    assert_eq!(start.browser_url, format!("{base}/SENTINEL_LOGIN_PATH"));
    assert_eq!(start.server_url, base);
    assert_debug_redacted(
        "LoginStart",
        &start,
        &["SENTINEL", "127.0.0.1", "http://"],
        "LoginStart",
    );

    push_response(
        &queue,
        Response::json(
            200,
            format!(
                r#"{{"server":"{base}","loginName":"SENTINEL_LOGIN","appPassword":"SENTINEL_APP_PASSWORD","displayName":"SENTINEL_DISPLAY","userId":"SENTINEL_USER"}}"#
            ),
        ),
    );
    let poll = client.poll_login(&start).await.unwrap();
    let LoginPollResult::Complete(session) = &poll else {
        panic!("expected complete login");
    };
    assert_eq!(session.server_url(), base);
    assert_eq!(session.login_name(), "SENTINEL_LOGIN");
    assert_eq!(session.app_password(), "SENTINEL_APP_PASSWORD");
    assert_eq!(session.display_name(), "SENTINEL_DISPLAY");
    assert_eq!(session.user_id(), "SENTINEL_USER");
    let auth_sentinels = ["SENTINEL", "127.0.0.1", "http://"];
    assert_debug_redacted(
        "AccountSession",
        session.as_ref(),
        &auth_sentinels,
        "AccountSession",
    );
    assert_debug_redacted(
        "Credentials",
        session.credentials(),
        &auth_sentinels,
        "Credentials",
    );
    assert_debug_redacted("LoginPollResult", &poll, &auth_sentinels, "LoginPollResult");

    // A failed poll must stay redacted before and after the failure.
    push_response(&queue, Response::text(500, "SENTINEL_POLL_FAILURE"));
    let error = client.poll_login(&start).await.unwrap_err();
    assert_eq!(error.category, ErrorCategory::ServerError);
    assert_eq!(error.operation, "poll_login");
    assert_error_redacted("poll_login", &error, &auth_sentinels);
    assert_debug_redacted(
        "LoginPollResult after failure",
        &poll,
        &auth_sentinels,
        "LoginPollResult",
    );
    client.set_session(session.as_ref().clone()).unwrap();

    let capabilities_json = r#"{
        "capabilities": {
            "spreed": {
                "features": ["SENTINEL_FEATURE","chat-reference-id","SENTINEL_EXTENSION_VALUE"],
                "config": {
                    "chat": {
                        "attachments-folder": "SENTINEL_CHAT_FOLDER",
                        "style": "SENTINEL_CHAT_STYLE",
                        "max-length": 4096,
                        "read-privacy": 0,
                        "typing-privacy": true,
                        "has-translation-providers": true,
                        "has-translation-task-processing-providers": true,
                        "summary-threshold": 7
                    },
                    "attachments": {
                        "folder": "SENTINEL_ATTACHMENTS_FOLDER",
                        "allowed": true,
                        "conversation-subfolders": true
                    },
                    "call": {
                        "enabled": true,
                        "breakout-rooms": true,
                        "recording": true,
                        "recording-consent": true,
                        "sip-enabled": true,
                        "sip-dialout-enabled": true,
                        "can-enable-sip": true,
                        "supported-reactions": ["SENTINEL_REACTION_A","SENTINEL_REACTION_B"],
                        "max-duration": 3600,
                        "grid-limit": 12,
                        "grid-limit-enforced": true
                    },
                    "conversations": {
                        "can-create": true,
                        "force-passwords": true,
                        "description-length": 500,
                        "list-style": "SENTINEL_LIST_STYLE"
                    },
                    "permissions": {"max-default": 31, "max-custom": 63, "default": 15},
                    "federation": {
                        "enabled": true,
                        "incoming-enabled": true,
                        "outgoing-enabled": true,
                        "only-trusted-servers": true
                    },
                    "signaling": {
                        "mode": "SENTINEL_SIGNALING_MODE",
                        "hello-v2-token-key": "SENTINEL_HELLO_KEY",
                        "session-ping-limit": 5
                    },
                    "previews": {
                        "conversation-retention-obligation": 1,
                        "meeting-retention-obligation": 2,
                        "call-retention-obligation": 3
                    }
                }
            },
            "notify_push": {"endpoints": {"websocket": "wss://SENTINEL_PUSH_HOST/ws"}}
        }
    }"#;
    push_response(&queue, Response::ocs(capabilities_json));
    let capabilities = client.fetch_capabilities().await.unwrap();
    assert!(capabilities.supports("SENTINEL_FEATURE"));
    assert!(capabilities.supports("SENTINEL_EXTENSION_VALUE"));
    assert_eq!(
        capabilities.chat.attachments_folder,
        "SENTINEL_ATTACHMENTS_FOLDER"
    );
    assert_eq!(capabilities.chat.style, "SENTINEL_CHAT_STYLE");
    assert_eq!(
        capabilities.call.supported_reactions,
        ["SENTINEL_REACTION_A", "SENTINEL_REACTION_B"]
    );
    assert_eq!(capabilities.conversations.list_style, "SENTINEL_LIST_STYLE");
    assert_eq!(capabilities.signaling.mode, "SENTINEL_SIGNALING_MODE");
    assert_eq!(
        capabilities.signaling.hello_v2_token_key,
        "SENTINEL_HELLO_KEY"
    );
    assert_eq!(
        capabilities.push_websocket_endpoint.as_deref(),
        Some("wss://SENTINEL_PUSH_HOST/ws")
    );

    let capability_sentinels = ["SENTINEL", "wss://"];
    assert_debug_redacted(
        "Capabilities",
        &capabilities,
        &capability_sentinels,
        "Capabilities",
    );
    assert_debug_redacted(
        "ChatCapabilities",
        &capabilities.chat,
        &capability_sentinels,
        "ChatCapabilities",
    );
    assert_debug_redacted(
        "CallCapabilities",
        &capabilities.call,
        &capability_sentinels,
        "CallCapabilities",
    );
    assert_debug_redacted(
        "ConversationCapabilities",
        &capabilities.conversations,
        &capability_sentinels,
        "ConversationCapabilities",
    );
    assert_debug_redacted(
        "SignalingCapabilities",
        &capabilities.signaling,
        &capability_sentinels,
        "SignalingCapabilities",
    );
    assert_debug_contains(
        "PermissionCapabilities",
        &capabilities.permissions,
        "PermissionCapabilities",
    );
    assert_debug_absent(
        "PermissionCapabilities",
        &capabilities.permissions,
        &capability_sentinels,
    );
    assert_debug_contains(
        "FederationCapabilities",
        &capabilities.federation,
        "FederationCapabilities",
    );
    assert_debug_absent(
        "FederationCapabilities",
        &capabilities.federation,
        &capability_sentinels,
    );
}

#[tokio::test]
async fn debug_redacts_conversation_message_page_and_related_models() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &[]).await;

    let conversation_body = r#"[
        {
            "token": "SENTINEL_ROOM_TOKEN",
            "id": "SENTINEL_ROOM_ID",
            "roomType": 2,
            "name": "SENTINEL_ROOM_NAME",
            "displayName": "SENTINEL_DISPLAY_NAME",
            "description": "SENTINEL_DESCRIPTION",
            "unreadMessages": 2,
            "unreadMention": true,
            "attendeePin": "SENTINEL_PIN",
            "actorType": "SENTINEL_ROOM_ACTOR_TYPE",
            "actorId": "SENTINEL_ROOM_ACTOR_ID",
            "sessionId": "SENTINEL_SESSION",
            "status": "SENTINEL_STATUS",
            "statusIcon": "SENTINEL_STATUS_ICON",
            "statusMessage": "SENTINEL_STATUS_MESSAGE",
            "participantType": "SENTINEL_PARTICIPANT_TYPE",
            "attendeeId": "SENTINEL_ATTENDEE_ID",
            "objectType": "SENTINEL_OBJECT_TYPE",
            "objectId": "SENTINEL_OBJECT_ID",
            "lobbyState": "SENTINEL_LOBBY",
            "breakoutRoomMode": "SENTINEL_BREAKOUT_MODE",
            "breakoutRoomStatus": "SENTINEL_BREAKOUT_STATUS",
            "avatarVersion": "SENTINEL_AVATAR",
            "lastReadMessage": 42,
            "lastCommonReadMessage": 40,
            "isPublic": true,
            "permissions": 31,
            "lastMessage": {
                "id": "SENTINEL_LAST_ID",
                "conversationToken": "SENTINEL_ROOM_TOKEN",
                "timestamp": 1700000000,
                "actorType": "SENTINEL_LAST_ACTOR_TYPE",
                "actorId": "SENTINEL_LAST_ACTOR_ID",
                "actorDisplayName": "SENTINEL_LAST_AUTHOR_NAME",
                "message": "SENTINEL_LAST_TEXT",
                "systemMessage": "SENTINEL_LAST_SYSTEM_TYPE",
                "messageType": "SENTINEL_LAST_MESSAGE_TYPE",
                "referenceId": "SENTINEL_LAST_REFERENCE",
                "silent": false,
                "reactions": {"SENTINEL_LAST_EMOJI": 1},
                "reactionsSelf": ["SENTINEL_LAST_SELF"],
                "messageParameters": {
                    "SENTINEL_LAST_PARAM_NAME": {
                        "type": "file",
                        "id": "SENTINEL_LAST_PARAM_ID",
                        "label": "SENTINEL_LAST_PARAM_LABEL",
                        "text": "SENTINEL_LAST_PARAM_TEXT",
                        "link": "https://SENTINEL.example/SENTINEL_LAST_LINK",
                        "mimetype": "SENTINEL_LAST_MIMETYPE",
                        "size": "10"
                    }
                }
            }
        }
    ]"#;
    push_response(&queue, Response::ocs(conversation_body));
    let list = client
        .fetch_conversations(FetchConversations::default())
        .await
        .unwrap();
    assert_eq!(list.conversations.len(), 1);
    let conversation = &list.conversations[0];
    assert_eq!(conversation.token, "SENTINEL_ROOM_TOKEN");
    assert_eq!(conversation.id, "SENTINEL_ROOM_ID");
    assert_eq!(conversation.display_name, "SENTINEL_DISPLAY_NAME");
    assert_eq!(conversation.description, "SENTINEL_DESCRIPTION");
    assert_eq!(conversation.last_message_preview, "SENTINEL_LAST_TEXT");
    let last_message = conversation.last_message.as_ref().unwrap();
    assert_eq!(last_message.id, "SENTINEL_LAST_ID");
    assert_eq!(
        last_message.author_display_name,
        "SENTINEL_LAST_AUTHOR_NAME"
    );
    assert_eq!(last_message.text, "SENTINEL_LAST_TEXT");
    assert_eq!(
        conversation.last_message_parameters.len(),
        1,
        "last message parameters are parsed for unread non-silent messages"
    );
    let last_parameter = &conversation.last_message_parameters[0];
    assert_eq!(last_parameter.name, "SENTINEL_LAST_PARAM_NAME");
    assert_eq!(last_parameter.mimetype, "SENTINEL_LAST_MIMETYPE");

    let conversation_sentinels = ["SENTINEL", "https://"];
    assert_debug_redacted(
        "ConversationList",
        &list,
        &conversation_sentinels,
        "ConversationList",
    );
    assert_debug_redacted(
        "Conversation",
        conversation,
        &conversation_sentinels,
        "Conversation",
    );
    assert_debug_redacted(
        "Conversation.last_message",
        last_message,
        &conversation_sentinels,
        "MessageReference",
    );
    assert_debug_redacted(
        "Conversation.last_message_parameters[0]",
        last_parameter,
        &conversation_sentinels,
        "MessageParameter",
    );

    let messages_body = r#"[
        {
            "id": "SENTINEL_MESSAGE_ID",
            "conversationToken": "SENTINEL_ROOM_TOKEN",
            "timestamp": 1700000100,
            "actorType": "SENTINEL_MSG_ACTOR_TYPE",
            "actorId": "SENTINEL_MSG_AUTHOR_ID",
            "actorDisplayName": "SENTINEL_MSG_AUTHOR_NAME",
            "message": "SENTINEL_MESSAGE_BODY",
            "systemMessage": "SENTINEL_SYSTEM_MESSAGE_TYPE",
            "messageType": "SENTINEL_MESSAGE_TYPE",
            "referenceId": "SENTINEL_REFERENCE_ID",
            "isReplyable": true,
            "reactions": {"SENTINEL_MESSAGE_EMOJI": 2},
            "reactionsSelf": ["SENTINEL_MESSAGE_SELF"],
            "messageParameters": {
                "SENTINEL_FILE_PARAM_NAME": {
                    "type": "file",
                    "id": "SENTINEL_FILE_ID",
                    "label": "SENTINEL_FILE_LABEL",
                    "text": "SENTINEL_FILE_TEXT",
                    "link": "https://SENTINEL.example/SENTINEL_FILE_LINK",
                    "mimetype": "SENTINEL_FILE_MIMETYPE",
                    "size": "123"
                },
                "SENTINEL_TYPE_PARAM_NAME": {
                    "type": "SENTINEL_PARAM_TYPE",
                    "id": "SENTINEL_TYPE_PARAM_ID",
                    "label": "SENTINEL_TYPE_LABEL",
                    "text": "SENTINEL_TYPE_TEXT",
                    "link": "SENTINEL_LINK",
                    "mimetype": "SENTINEL_TYPE_MIMETYPE"
                }
            },
            "parent": {
                "id": "SENTINEL_PARENT_ID",
                "conversationToken": "SENTINEL_ROOM_TOKEN",
                "timestamp": 1699999999,
                "actorType": "SENTINEL_PARENT_ACTOR_TYPE",
                "actorId": "SENTINEL_PARENT_AUTHOR_ID",
                "actorDisplayName": "SENTINEL_PARENT_AUTHOR_NAME",
                "message": "SENTINEL_PARENT_TEXT",
                "systemMessage": "SENTINEL_PARENT_SYSTEM_TYPE",
                "messageType": "SENTINEL_PARENT_MESSAGE_TYPE",
                "referenceId": "SENTINEL_PARENT_REFERENCE_ID",
                "reactions": {"SENTINEL_PARENT_EMOJI": 1},
                "reactionsSelf": ["SENTINEL_PARENT_SELF"]
            },
            "poll": {
                "id": "SENTINEL_POLL_ID",
                "conversationToken": "SENTINEL_ROOM_TOKEN",
                "question": "SENTINEL_POLL_QUESTION",
                "options": ["SENTINEL_POLL_OPTION"],
                "votes": {"option-0": 1},
                "votedSelf": [0],
                "status": 0,
                "resultMode": 0,
                "maxVotes": 1,
                "numVoters": 1,
                "actorType": "SENTINEL_POLL_ACTOR_TYPE",
                "actorId": "SENTINEL_POLL_ACTOR_ID",
                "actorDisplayName": "SENTINEL_POLL_ACTOR_NAME",
                "threadId": "SENTINEL_POLL_THREAD",
                "details": [
                    {
                        "actorType": "SENTINEL_DETAIL_ACTOR_TYPE",
                        "actorId": "SENTINEL_DETAIL_ACTOR_ID",
                        "actorDisplayName": "SENTINEL_DETAIL_ACTOR_NAME",
                        "optionId": 123456
                    }
                ]
            }
        }
    ]"#;
    push_response(
        &queue,
        Response::ocs(messages_body)
            .header("X-Chat-Last-Given", "SENTINEL_CURSOR_GIVEN")
            .header("X-Chat-Last-Common-Read", "SENTINEL_CURSOR_COMMON"),
    );
    let page = client
        .fetch_message_page("SENTINEL_ROOM_TOKEN", FetchMessages::default())
        .await
        .unwrap();
    assert_eq!(page.messages.len(), 1);
    assert_eq!(
        page.last_given_message_id.as_deref(),
        Some("SENTINEL_CURSOR_GIVEN")
    );
    assert_eq!(
        page.last_common_read_message_id.as_deref(),
        Some("SENTINEL_CURSOR_COMMON")
    );
    let message = &page.messages[0];
    assert_eq!(message.id, "SENTINEL_MESSAGE_ID");
    assert_eq!(message.conversation_token, "SENTINEL_ROOM_TOKEN");
    assert_eq!(message.author_id, "SENTINEL_MSG_AUTHOR_ID");
    assert_eq!(message.author_display_name, "SENTINEL_MSG_AUTHOR_NAME");
    assert_eq!(message.text, "SENTINEL_MESSAGE_BODY");
    assert_eq!(message.message_parameters.len(), 2);
    let file_parameter = message
        .message_parameters
        .iter()
        .find(|parameter| parameter.parameter_type == "file")
        .unwrap();
    assert_eq!(file_parameter.mimetype, "SENTINEL_FILE_MIMETYPE");
    let type_parameter = message
        .message_parameters
        .iter()
        .find(|parameter| parameter.name == "SENTINEL_TYPE_PARAM_NAME")
        .unwrap();
    assert_eq!(type_parameter.parameter_type, "SENTINEL_PARAM_TYPE");
    let parent = message.parent.as_ref().unwrap();
    assert_eq!(parent.id, "SENTINEL_PARENT_ID");
    assert_eq!(parent.text, "SENTINEL_PARENT_TEXT");
    let poll = message.poll.as_ref().unwrap();
    assert_eq!(poll.id, "SENTINEL_POLL_ID");
    assert_eq!(poll.question, "SENTINEL_POLL_QUESTION");
    let detail = &poll.details[0];
    assert_eq!(detail.actor_display_name, "SENTINEL_DETAIL_ACTOR_NAME");

    let message_sentinels = ["SENTINEL", "https://"];
    assert_debug_redacted("MessagePage", &page, &message_sentinels, "MessagePage");
    assert_debug_redacted("Message", message, &message_sentinels, "Message");
    assert_debug_redacted(
        "MessageParameter file",
        file_parameter,
        &message_sentinels,
        "MessageParameter",
    );
    assert_debug_redacted(
        "MessageParameter type",
        type_parameter,
        &message_sentinels,
        "MessageParameter",
    );
    assert_debug_redacted(
        "Message.parent",
        parent,
        &message_sentinels,
        "MessageReference",
    );
    assert_debug_redacted("Poll", poll, &message_sentinels, "Poll");
    assert_debug_redacted(
        "PollVoteDetail",
        detail,
        &message_sentinels,
        "PollVoteDetail",
    );

    let reaction_body = r#"{"ok":[{"actorType":"SENTINEL_REACTION_ACTOR_TYPE","actorId":"SENTINEL_REACTION_ACTOR_ID","actorDisplayName":"SENTINEL_REACTION_ACTOR_NAME","timestamp":1700000200}]}"#;
    push_response(&queue, Response::ocs(reaction_body));
    let actors = client
        .fetch_reactions("alpha", "42", Some("ok"))
        .await
        .unwrap();
    assert_eq!(actors[0].actor_id, "SENTINEL_REACTION_ACTOR_ID");
    assert_debug_redacted(
        "MessageReactionActor",
        &actors[0],
        &["SENTINEL"],
        "MessageReactionActor",
    );

    let mention_body = r#"[{"id":"SENTINEL_MENTION_ID","mentionId":"SENTINEL_MENTION_TARGET","label":"SENTINEL_MENTION_LABEL","source":"SENTINEL_MENTION_SOURCE","actorType":"SENTINEL_MENTION_ACTOR_TYPE","actorId":"SENTINEL_MENTION_ACTOR_ID","status":"SENTINEL_MENTION_STATUS","statusIcon":"SENTINEL_MENTION_ICON","statusMessage":"SENTINEL_MENTION_MESSAGE"}]"#;
    push_response(&queue, Response::ocs(mention_body));
    let mut mention_request = FetchMentionSuggestions::default();
    mention_request.search = "bob".to_owned();
    let suggestions = client
        .fetch_mention_suggestions("alpha", mention_request)
        .await
        .unwrap();
    assert_eq!(suggestions[0].label, "SENTINEL_MENTION_LABEL");
    assert_debug_redacted(
        "MentionSuggestion",
        &suggestions[0],
        &["SENTINEL"],
        "MentionSuggestion",
    );

    let participant_body = r#"[{"attendeeId":"SENTINEL_ATTENDEE_ID","actorType":"SENTINEL_PARTICIPANT_ACTOR_TYPE","actorId":"SENTINEL_PARTICIPANT_ACTOR_ID","displayName":"SENTINEL_PARTICIPANT_DISPLAY","participantType":"SENTINEL_PARTICIPANT_TYPE","sessionId":"SENTINEL_PARTICIPANT_SESSION","sessionIds":["SENTINEL_SESSION_1","SENTINEL_SESSION_2"],"permissions":31,"attendeePermissions":3,"inCallFlags":5,"lastPing":1700000300,"status":"SENTINEL_PARTICIPANT_STATUS","statusIcon":"SENTINEL_PARTICIPANT_ICON","statusMessage":"SENTINEL_PARTICIPANT_MESSAGE","roomToken":"SENTINEL_PARTICIPANT_ROOM","phoneNumber":"SENTINEL_PHONE","callId":"SENTINEL_CALL"}]"#;
    push_response(&queue, Response::ocs(participant_body));
    let participants = client
        .fetch_participants("alpha", FetchParticipants::default())
        .await
        .unwrap();
    assert_eq!(participants[0].attendee_id, "SENTINEL_ATTENDEE_ID");
    assert_debug_redacted(
        "Participant",
        &participants[0],
        &["SENTINEL"],
        "Participant",
    );

    let mut conflict_response = Response::ocs(
        r#"{"sessionId":"SENTINEL_CONFLICT_SESSION","inCallFlags":5,"lastPing":1700000400}"#,
    );
    conflict_response.status = 409;
    push_response(&queue, conflict_response);
    let join = client
        .join_conversation("alpha", JoinConversation::default())
        .await
        .unwrap();
    assert!(join.has_conflict());
    let conflict = join.conflict.as_ref().unwrap();
    assert_eq!(conflict.session_id, "SENTINEL_CONFLICT_SESSION");
    assert_debug_redacted(
        "ActiveSessionConflict",
        conflict,
        &["SENTINEL"],
        "ActiveSessionConflict",
    );
    assert_debug_redacted(
        "JoinConversationResult",
        &join,
        &["SENTINEL"],
        "JoinConversationResult",
    );
}

#[tokio::test]
async fn debug_redacts_api_errors_before_and_after_failures() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &[]).await;

    push_response(
        &queue,
        Response::ocs(
            r#"[{"token":"SENTINEL_ERROR_ROOM","id":"SENTINEL_ERROR_ID","displayName":"SENTINEL_ERROR_NAME","description":"SENTINEL_ERROR_DESC"}]"#,
        ),
    );
    let list = client
        .fetch_conversations(FetchConversations::default())
        .await
        .unwrap();
    assert_debug_redacted(
        "ConversationList before failure",
        &list,
        &["SENTINEL"],
        "ConversationList",
    );

    push_response(&queue, Response::text(403, "SENTINEL_HTTP_BODY"));
    let error = client
        .fetch_conversation("SENTINEL_ERROR_ROOM")
        .await
        .unwrap_err();
    assert_eq!(error.category, ErrorCategory::AuthorizationFailed);
    assert_eq!(error.operation, "fetch_conversation");
    assert_eq!(error.http_status, Some(403));
    assert!(!error.retryable);
    assert_error_redacted(
        "fetch_conversation HTTP 403",
        &error,
        &["SENTINEL", "127.0.0.1", "http://"],
    );
    assert_debug_redacted(
        "ConversationList after failure",
        &list,
        &["SENTINEL"],
        "ConversationList",
    );

    push_response(&queue, Response::text(401, "SENTINEL_AUTH_BODY"));
    let error = client
        .fetch_message_page("SENTINEL_ERROR_ROOM", FetchMessages::default())
        .await
        .unwrap_err();
    assert_eq!(error.category, ErrorCategory::AuthenticationFailed);
    assert_eq!(error.operation, "fetch_message_page");
    assert_eq!(error.http_status, Some(401));
    assert_error_redacted(
        "fetch_message_page HTTP 401",
        &error,
        &["SENTINEL", "127.0.0.1", "http://"],
    );

    push_response(
        &queue,
        Response::ocs_failure(200, 403, "SENTINEL_OCS_MESSAGE"),
    );
    let error = client
        .fetch_conversation("SENTINEL_ERROR_ROOM")
        .await
        .unwrap_err();
    assert_eq!(error.category, ErrorCategory::ProtocolError);
    assert_eq!(error.operation, "fetch_conversation");
    assert_eq!(error.http_status, Some(200));
    assert_eq!(error.ocs_status, Some(403));
    assert!(!error.retryable);
    assert_error_redacted(
        "fetch_conversation OCS 403",
        &error,
        &["SENTINEL", "127.0.0.1", "http://"],
    );

    push_response(
        &queue,
        Response::json(200, r#"{"SENTINEL_UNEXPECTED":"SENTINEL_JSON"}"#),
    );
    let error = client
        .fetch_conversations(FetchConversations::default())
        .await
        .unwrap_err();
    assert_eq!(error.category, ErrorCategory::ParseError);
    assert_eq!(error.operation, "fetch_conversations");
    assert_error_redacted(
        "fetch_conversations parse",
        &error,
        &["SENTINEL", "127.0.0.1", "http://"],
    );

    assert_debug_redacted(
        "ConversationList after all failures",
        &list,
        &["SENTINEL"],
        "ConversationList",
    );
}
