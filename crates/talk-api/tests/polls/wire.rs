use crate::common::{authenticated, create_request, update_draft_request, vote_request};
use crate::support::{Response, TestServer, push_response};
use talk_api::{ErrorCategory, FetchMessages, PollVoteDetail};

#[tokio::test]
async fn poll_wire_fixtures_zero_based_votes_partial_and_draft_status() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &["chat-v2"]).await;

    push_response(
        &queue,
        Response::ocs(
            r#"{
                "id":"poll-1","pollId":"poll-1","question":"Real poll",
                "options":["Zero",null,{"label":"Two"},7,"Four"],
                "votes":{"option-0":3,"option-1":"bad","option-2":-1,"bad":2,"option-4":0},
                "votedSelf":[0,4,-1,"x",2],
                "status":0,"resultMode":0,"maxVotes":0,"numVoters":2,
                "actorType":"users","actorId":"alice","actorDisplayName":"Alice",
                "details":[{"actorType":"users","actorId":"bob","actorDisplayName":"Bob","optionId":4}]
            }"#,
        ),
    );
    let poll = client.fetch_poll("room-1", "poll-1").await.unwrap();
    assert_eq!(poll.id, "poll-1");
    assert_eq!(poll.conversation_token, "room-1");
    assert_eq!(poll.question, "Real poll");
    assert_eq!(poll.options, ["Zero", "", "Two", "", "Four"]);
    assert_eq!(poll.votes.len(), 2);
    assert_eq!(poll.votes.get(&0), Some(&3));
    assert_eq!(poll.votes.get(&4), Some(&0));
    assert!(!poll.votes.contains_key(&1));
    assert!(!poll.votes.contains_key(&2));
    assert_eq!(poll.voted_self, [0, 4, 2]);
    assert_eq!(poll.status, 0);
    assert_eq!(poll.result_mode, 0);
    assert_eq!(poll.max_votes, 0);
    assert_eq!(poll.num_voters, 2);
    assert_eq!(poll.actor_type, "users");
    assert_eq!(poll.actor_id, "alice");
    assert_eq!(poll.actor_display_name, "Alice");
    assert_eq!(poll.details.len(), 1);
    assert_eq!(poll.details[0].actor_id, "bob");
    assert_eq!(poll.details[0].option_id, 4);
    assert!(poll.has_settings);
    assert!(!poll.draft);

    // Real draft render can carry status=2 without a boolean draft field.
    push_response(
        &queue,
        Response::ocs(
            r#"{"pollId":"poll-1","question":"Draft","options":["A","B"],"votes":[],"votedSelf":[0,1],"status":2,"resultMode":1,"maxVotes":0}"#,
        ),
    );
    let draft = client.fetch_poll("room-1", "poll-1").await.unwrap();
    assert_eq!(draft.id, "poll-1");
    assert!(draft.draft);
    assert_eq!(draft.status, 2);
    assert_eq!(draft.result_mode, 1);
    assert_eq!(draft.max_votes, 0);
    assert!(draft.votes.is_empty());
    assert_eq!(draft.voted_self, [0, 1]);
    assert!(draft.details.is_empty());
    assert_eq!(draft.conversation_token, "room-1");

    // Partial API response preserves missing fields with defaults.
    push_response(
        &queue,
        Response::ocs(r#"{"id":"poll-1","question":"Partial","options":["A","B"]}"#),
    );
    let partial = client.fetch_poll("room-1", "poll-1").await.unwrap();
    assert_eq!(partial.id, "poll-1");
    assert_eq!(partial.question, "Partial");
    assert_eq!(partial.options, ["A", "B"]);
    assert_eq!(partial.status, 0);
    assert_eq!(partial.result_mode, 0);
    assert_eq!(partial.max_votes, 1);
    assert_eq!(partial.num_voters, 0);
    assert!(!partial.has_settings);
    assert!(!partial.draft);
    assert!(partial.votes.is_empty());
    assert!(partial.details.is_empty());
    assert!(partial.thread_id.is_empty());
}

#[tokio::test]
async fn poll_identity_room_aliases_duplicates_and_malformed_fail_closed() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &["chat-v2", "talk-polls-drafts"]).await;

    push_response(
        &queue,
        Response::ocs(
            r#"{"id":"poll-1","pollId":"poll-1","question":"Q","options":["A"],"conversationToken":"room-1","roomToken":"room-1","token":"room-1"}"#,
        ),
    );
    let poll = client.fetch_poll("room-1", "poll-1").await.unwrap();
    assert_eq!(poll.id, "poll-1");
    assert_eq!(poll.conversation_token, "room-1");

    push_response(
        &queue,
        Response::ocs(r#"{"pollId":"poll-α/β","question":"Opaque","options":["A"]}"#),
    );
    let opaque = client.fetch_poll("room-1", "poll-α/β").await.unwrap();
    assert_eq!(opaque.id, "poll-α/β");
    assert_eq!(
        server.requests().last().unwrap().target,
        "/ocs/v2.php/apps/spreed/api/v1/poll/room-1/poll-%CE%B1%2F%CE%B2?format=json"
    );

    push_response(
        &queue,
        Response::ocs(r#"{"id":5,"question":"Numeric","options":["A"]}"#),
    );
    let numeric = client.fetch_poll("room-1", "5").await.unwrap();
    assert_eq!(numeric.id, "5");

    let long_id = "p".repeat(256);
    let bad_polls = [
        r#"{"id":"poll-1","question":"Q","options":["A"],"conversationToken":"room-1","roomToken":"other"}"#.to_owned(),
        r#"{"id":"poll-1","question":"Q","options":["A"],"token":"other"}"#.to_owned(),
        r#"{"id":"poll-1","question":"Q","options":["A"],"roomToken":5}"#.to_owned(),
        r#"{"id":"poll-1","pollId":"poll-2","question":"Q","options":["A"]}"#.to_owned(),
        r#"{"id":"poll-2","question":"Q","options":["A"]}"#.to_owned(),
        r#"{"question":"Q","options":["A"]}"#.to_owned(),
        r#"{"id":" poll-1 ","question":"Q","options":["A"]}"#.to_owned(),
        r#"{"id":"poll-1 ","question":"Q","options":["A"]}"#.to_owned(),
        r#"{"id":"bad\npoll","question":"Q","options":["A"]}"#.to_owned(),
        format!(r#"{{"id":"{long_id}","question":"Q","options":["A"]}}"#),
        r#"{"id":true,"question":"Q","options":["A"]}"#.to_owned(),
        r#"{"id":{},"question":"Q","options":["A"]}"#.to_owned(),
        "[]".to_owned(),
        "42".to_owned(),
        "null".to_owned(),
    ];
    for body in bad_polls {
        let before = server.request_count();
        push_response(&queue, Response::ocs(&body));
        let error = client.fetch_poll("room-1", "poll-1").await.unwrap_err();
        assert_eq!(error.category, ErrorCategory::ParseError, "{body}");
        assert_eq!(error.operation, "fetch_poll");
        assert_eq!(server.request_count(), before + 1);
        assert!(!format!("{error} {error:?}").contains("poll-2"));
    }

    // Draft list rejects cross-room, missing/conflicting and duplicate ids.
    for body in [
        r#"[{"id":"d1","question":"A","options":["A"],"roomToken":"other"}]"#,
        r#"[{"id":"d1"},{"id":"d2","pollId":"d3"}]"#,
        r#"[{"id":"d1"},{"id":"d1"}]"#,
        r#"[{"question":"no id","options":["A"]}]"#,
        r#"[{"id":"d1","question":"A","options":["A"],"token":"other"}]"#,
    ] {
        push_response(&queue, Response::ocs(body));
        let error = client.fetch_poll_drafts("room-1").await.unwrap_err();
        assert_eq!(error.category, ErrorCategory::ParseError, "{body}");
        assert_eq!(error.operation, "fetch_poll_drafts");
    }

    push_response(&queue, Response::text(200, "not json"));
    assert_eq!(
        client
            .fetch_poll("room-1", "poll-1")
            .await
            .unwrap_err()
            .category,
        ErrorCategory::ParseError
    );
    push_response(&queue, Response::text(200, "{}"));
    assert_eq!(
        client
            .fetch_poll("room-1", "poll-1")
            .await
            .unwrap_err()
            .category,
        ErrorCategory::ParseError
    );
    push_response(&queue, Response::ocs_failure(200, 403, "SENTINEL_DENIED"));
    let error = client.fetch_poll("room-1", "poll-1").await.unwrap_err();
    assert_eq!(error.category, ErrorCategory::ProtocolError);
    assert_eq!(error.ocs_status, Some(403));
    assert!(!format!("{error} {error:?}").contains("SENTINEL_DENIED"));

    // Embedded message polls stay lenient for partial payloads, drop foreign
    // aliases and preserve valid poll ids without conflicting aliases.
    let messages = r#"[
        {"id":"1","message":"poll","messageType":"poll","poll":{"id":"p1","question":"Embedded","options":["A","B"],"status":2,"votes":[],"votedSelf":[0]}},
        {"id":"2","message":"poll","messageType":"poll","poll":{"id":"p2","question":"Foreign","options":["A"],"roomToken":"other"}},
        {"id":"3","message":"poll","messageType":"poll","messageParameters":{"p":{"type":"talk-poll","id":"p3","name":"Param poll"}}},
        {"id":"4","message":"poll","messageType":"poll","poll":{"id":"p4","pollId":"p5","question":"Conflict","options":["A"]}},
        {"id":"5","message":"poll","messageType":"poll","pollId":"poll-9","question":"Outer","options":["A"]}
    ]"#;
    push_response(&queue, Response::ocs(messages));
    let page = client
        .fetch_message_page("room-1", FetchMessages::default())
        .await
        .unwrap();
    let embedded = page.messages[0].poll.as_ref().unwrap();
    assert_eq!(embedded.id, "p1");
    assert!(embedded.draft);
    assert!(embedded.votes.is_empty());
    assert_eq!(embedded.voted_self, [0]);
    assert!(page.messages[1].poll.is_none());
    let parameter_poll = page.messages[2].poll.as_ref().unwrap();
    assert_eq!(parameter_poll.id, "p3");
    assert_eq!(parameter_poll.question, "Param poll");
    assert_eq!(page.messages[3].poll.as_ref().unwrap().id, "");
    let outer_poll = page.messages[4].poll.as_ref().unwrap();
    assert_eq!(outer_poll.id, "poll-9");
}

#[tokio::test]
async fn poll_debug_redacts_ballot_identity_and_request_sentinels() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &["chat-v2"]).await;
    push_response(
        &queue,
        Response::ocs(
            r#"{"id":"SENTINEL_POLL_ID","conversationToken":"SENTINEL_ROOM_TOKEN","question":"SENTINEL_QUESTION","options":["SENTINEL_OPTION"],"votes":{"option-0":987654},"votedSelf":[876543],"status":0,"resultMode":0,"maxVotes":1,"numVoters":3,"actorType":"SENTINEL_ACTOR_TYPE","actorId":"SENTINEL_ACTOR_ID","actorDisplayName":"SENTINEL_ACTOR_NAME","threadId":"SENTINEL_THREAD","details":[{"actorType":"SENTINEL_DETAIL_ACTOR_TYPE","actorId":"SENTINEL_DETAIL_ACTOR_ID","actorDisplayName":"SENTINEL_DETAIL_ACTOR_NAME","optionId":765432}]}"#,
        ),
    );
    let poll = client
        .fetch_poll("SENTINEL_ROOM_TOKEN", "SENTINEL_POLL_ID")
        .await
        .unwrap();
    let poll_debug = format!("{poll:?}");
    assert!(!poll_debug.contains("SENTINEL"), "{poll_debug}");
    for ballot in ["987654", "876543"] {
        assert!(!poll_debug.contains(ballot), "{poll_debug}");
    }
    let detail_debug = format!("{:?}", poll.details[0]);
    assert!(!detail_debug.contains("SENTINEL"), "{detail_debug}");
    assert!(!detail_debug.contains("765432"), "{detail_debug}");

    let mut manual_detail = PollVoteDetail::default();
    manual_detail.actor_type = "SENTINEL_ACTOR_TYPE".to_owned();
    manual_detail.actor_id = "SENTINEL_ACTOR_ID".to_owned();
    manual_detail.actor_display_name = "SENTINEL_DISPLAY".to_owned();
    manual_detail.option_id = 765432;
    let manual_debug = format!("{manual_detail:?}");
    assert!(!manual_debug.contains("SENTINEL"), "{manual_debug}");
    assert!(!manual_debug.contains("765432"), "{manual_debug}");

    let mut create = create_request("SENTINEL_CREATE_Q", &["SENTINEL_CREATE_OPT"]);
    create.thread_id = "SENTINEL_THREAD".to_owned();
    let update = update_draft_request("SENTINEL_UPDATE_Q", &["SENTINEL_UPDATE_OPT"]);
    let vote = vote_request(&[987654321]);
    for debug in [
        format!("{create:?}"),
        format!("{update:?}"),
        format!("{vote:?}"),
    ] {
        assert!(!debug.contains("SENTINEL"), "{debug}");
    }
    assert!(!format!("{vote:?}").contains("987654321"));
    assert!(!format!("{create:?}").contains("987654321"));
}

#[tokio::test]
async fn embedded_poll_identity_partial_foreign_and_outer_poll_id() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &["chat-v2"]).await;
    let long_id = "p".repeat(256);
    let messages = serde_json::json!([
        {
            "id":"01","message":"poll","messageType":"poll","pollId":long_id,
            "question":"Outer bad","options":["A","B"]
        },
        {
            "id":"02","message":"poll","messageType":"poll",
            "poll":{"id":long_id,"question":"Nested long","options":["A","B"]}
        },
        {
            "id":"03","message":"poll","messageType":"poll",
            "pollData":{"id":"pd-1","question":"PollData","options":["A"]}
        },
        {
            "id":"04","message":"poll","messageType":"poll",
            "pollData":{"id":"pd-1","pollId":"pd-2","question":"PollData conflict","options":["B"]}
        },
        {
            "id":"05","message":"poll","messageType":"poll","pollId":"poll-9",
            "question":"Outer valid","options":["A"]
        },
        {
            "id":"06","message":"poll","messageType":"poll",
            "question":"Outer missing id","options":["A"]
        },
        {
            "id":"07","message":"poll","messageType":"poll",
            "poll":{"id":"pf","question":"Foreign","options":["A"],"roomToken":"other"}
        },
        {
            "id":"08","message":"poll","messageType":"poll",
            "pollData":{"id":"pf2","question":"Foreign data","options":["A"],"conversationToken":"other"}
        },
        {
            "id":"09","message":"poll","messageType":"poll",
            "messageParameters":{"p":{"type":"talk-poll","id":"p3","name":"Foreign param","roomToken":"other"}}
        },
        {
            "id":"10","message":"poll","messageType":"poll",
            "messageParameters":{"p":{"type":"talk-poll","id":"p4","name":"Param poll"}}
        }
    ])
    .to_string();
    push_response(&queue, Response::ocs(&messages));
    let page = client
        .fetch_message_page("room-1", FetchMessages::default())
        .await
        .unwrap();
    assert_eq!(page.messages.len(), 10);

    let outer_bad = page.messages[0].poll.as_ref().unwrap();
    assert_eq!(outer_bad.id, "");
    assert_eq!(outer_bad.question, "Outer bad");
    assert_eq!(outer_bad.options, ["A", "B"]);
    assert_ne!(outer_bad.id, "01");

    let nested_long = page.messages[1].poll.as_ref().unwrap();
    assert_eq!(nested_long.id, "");
    assert_eq!(nested_long.question, "Nested long");
    assert_eq!(nested_long.options, ["A", "B"]);

    let poll_data = page.messages[2].poll.as_ref().unwrap();
    assert_eq!(poll_data.id, "pd-1");
    assert_eq!(poll_data.question, "PollData");

    let conflict = page.messages[3].poll.as_ref().unwrap();
    assert_eq!(conflict.id, "");
    assert_eq!(conflict.question, "PollData conflict");
    assert_eq!(conflict.options, ["B"]);

    let outer_valid = page.messages[4].poll.as_ref().unwrap();
    assert_eq!(outer_valid.id, "poll-9");
    assert_eq!(outer_valid.question, "Outer valid");

    assert!(page.messages[5].poll.is_none());
    assert!(page.messages[6].poll.is_none());
    assert!(page.messages[7].poll.is_none());
    assert!(page.messages[8].poll.is_none());

    let param_poll = page.messages[9].poll.as_ref().unwrap();
    assert_eq!(param_poll.id, "p4");
    assert_eq!(param_poll.question, "Param poll");
}
