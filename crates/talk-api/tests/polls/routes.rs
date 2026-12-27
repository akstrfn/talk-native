use crate::common::{
    AUTH, authenticated, create_request, query_value, update_draft_request, vote_request,
};
use crate::support::{Response, TestServer, push_response};
use talk_api::{CreatePoll, ErrorCategory, UpdateDraftPoll};

fn created_response(body: &str) -> Response {
    let mut response = Response::ocs(body);
    response.status = 201;
    response
}

#[tokio::test]
async fn poll_routes_bodies_defaults_and_success_statuses() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &["edit-draft-poll", "talk-polls-drafts"]).await;

    push_response(
        &queue,
        created_response(
            r#"{"id":"poll-1","question":"Lunch?","options":["Yes","No"],"votes":{"option-0":3,"option-1":1},"resultMode":0,"maxVotes":1,"votedSelf":[0],"numVoters":4,"status":0,"details":[{"actorType":"users","actorId":"bob","actorDisplayName":"Bob","optionId":1}]}"#,
        ),
    );
    let created = client
        .create_poll("a/b", create_request("Lunch?", &["Yes", "No"]))
        .await
        .unwrap();
    assert_eq!(created.id, "poll-1");
    assert_eq!(created.conversation_token, "a/b");
    assert_eq!(created.question, "Lunch?");
    assert_eq!(created.options, ["Yes", "No"]);
    assert_eq!(created.votes.get(&0), Some(&3));
    assert_eq!(created.votes.get(&1), Some(&1));
    assert_eq!(created.voted_self, [0]);
    assert_eq!(created.num_voters, 4);
    assert_eq!(created.details.len(), 1);
    assert_eq!(created.details[0].actor_id, "bob");
    assert_eq!(created.details[0].option_id, 1);
    assert!(created.has_settings);
    assert!(!created.draft);
    let request = server.requests().last().unwrap().clone();
    assert_eq!(request.method, "POST");
    assert_eq!(
        request.target,
        "/ocs/v2.php/apps/spreed/api/v1/poll/a%2Fb?format=json"
    );
    assert_eq!(
        request.body_text(),
        r#"{"question":"Lunch?","options":["Yes","No"],"resultMode":0,"maxVotes":1}"#
    );
    assert_eq!(request.header("authorization"), Some(AUTH));

    let mut draft = CreatePoll::default();
    draft.question = "Q \"x\"".to_owned();
    draft.options = vec!["A".to_owned(), "B".to_owned()];
    draft.result_mode = 1;
    draft.max_votes = 0;
    draft.draft = true;
    draft.thread_id = "thread-1".to_owned();
    push_response(
        &queue,
        created_response(
            r#"{"id":"poll-2","question":"Q","options":["A","B"],"status":2,"resultMode":1,"maxVotes":0,"draft":true,"threadId":"thread-1"}"#,
        ),
    );
    let created = client.create_poll("café", draft).await.unwrap();
    assert_eq!(created.id, "poll-2");
    assert_eq!(created.conversation_token, "café");
    assert!(created.draft);
    assert_eq!(created.thread_id, "thread-1");
    let request = server.requests().last().unwrap().clone();
    assert_eq!(request.method, "POST");
    assert_eq!(
        request.target,
        "/ocs/v2.php/apps/spreed/api/v1/poll/caf%C3%A9?format=json"
    );
    assert_eq!(
        request.body_text(),
        r#"{"question":"Q \"x\"","options":["A","B"],"resultMode":1,"maxVotes":0,"draft":true,"threadId":"thread-1"}"#
    );
    assert_eq!(request.header("authorization"), Some(AUTH));

    let mut update = UpdateDraftPoll::default();
    update.question = "Q2".to_owned();
    update.options = vec!["A".to_owned(), "B".to_owned()];
    update.result_mode = 1;
    update.max_votes = 2;
    push_response(
        &queue,
        Response::ocs(
            r#"{"id":"poll-1","question":"Q2","options":["A","B"],"status":2,"resultMode":1,"maxVotes":2}"#,
        ),
    );
    let updated = client
        .update_draft_poll("room-1", "poll-1", update)
        .await
        .unwrap();
    assert_eq!(updated.id, "poll-1");
    assert!(updated.draft);
    let request = server.requests().last().unwrap().clone();
    assert_eq!(request.method, "POST");
    assert_eq!(
        request.target,
        "/ocs/v2.php/apps/spreed/api/v1/poll/room-1/draft/poll-1?format=json"
    );
    assert_eq!(
        request.body_text(),
        r#"{"question":"Q2","options":["A","B"],"resultMode":1,"maxVotes":2}"#
    );
    assert_eq!(request.header("authorization"), Some(AUTH));

    push_response(
        &queue,
        Response::ocs(
            r#"{"id":"poll-1","question":"Lunch?","options":["Yes","No"],"votes":{"option-0":1},"resultMode":0,"maxVotes":1}"#,
        ),
    );
    let fetched = client.fetch_poll("room-1", "poll-1").await.unwrap();
    assert_eq!(fetched.id, "poll-1");
    assert_eq!(fetched.votes.get(&0), Some(&1));
    let request = server.requests().last().unwrap().clone();
    assert_eq!(request.method, "GET");
    assert_eq!(
        request.target,
        "/ocs/v2.php/apps/spreed/api/v1/poll/room-1/poll-1?format=json"
    );
    assert_eq!(request.header("authorization"), Some(AUTH));

    push_response(
        &queue,
        Response::ocs(
            r#"{"id":"poll-1","question":"Lunch?","options":["Yes","No"],"votes":{"option-0":2},"votedSelf":[0],"resultMode":0,"maxVotes":1}"#,
        ),
    );
    let voted = client
        .vote_poll("room-1", "poll-1", vote_request(&[0, 1]))
        .await
        .unwrap();
    assert_eq!(voted.voted_self, [0]);
    let request = server.requests().last().unwrap().clone();
    assert_eq!(request.method, "POST");
    assert_eq!(
        request.target,
        "/ocs/v2.php/apps/spreed/api/v1/poll/room-1/poll-1?format=json"
    );
    assert_eq!(request.body_text(), r#"{"optionIds":[0,1]}"#);

    push_response(
        &queue,
        Response::ocs(
            r#"{"id":"poll-1","question":"Lunch?","options":["Yes","No"],"votes":[],"votedSelf":[],"resultMode":0,"maxVotes":1}"#,
        ),
    );
    let withdrawn = client
        .vote_poll("room-1", "poll-1", vote_request(&[]))
        .await
        .unwrap();
    assert!(withdrawn.votes.is_empty());
    assert!(withdrawn.voted_self.is_empty());
    let request = server.requests().last().unwrap().clone();
    assert_eq!(request.method, "POST");
    assert_eq!(request.body_text(), r#"{"optionIds":[]}"#);

    push_response(
        &queue,
        Response::ocs(
            r#"{"id":"poll-1","question":"Lunch?","options":["Yes","No"],"status":1,"resultMode":0,"maxVotes":1}"#,
        ),
    );
    let closed = client.close_poll("room-1", "poll-1").await.unwrap();
    assert_eq!(closed.status, 1);
    let request = server.requests().last().unwrap().clone();
    assert_eq!(request.method, "DELETE");
    assert_eq!(
        request.target,
        "/ocs/v2.php/apps/spreed/api/v1/poll/room-1/poll-1?format=json"
    );
    assert!(request.body.is_empty());
    assert_eq!(request.header("authorization"), Some(AUTH));

    push_response(
        &queue,
        Response::ocs(
            r#"{"polls":[{"id":"d1","question":"Draft one","options":["A","B"],"status":2,"resultMode":0,"maxVotes":0},{"id":"d2","question":"Draft two","options":["C"],"draft":true,"resultMode":1,"maxVotes":1}]}"#,
        ),
    );
    let drafts = client.fetch_poll_drafts("room-1").await.unwrap();
    assert_eq!(drafts.len(), 2);
    assert_eq!(drafts[0].id, "d1");
    assert!(drafts[0].draft);
    assert_eq!(drafts[0].status, 2);
    assert_eq!(drafts[1].id, "d2");
    assert!(drafts[1].draft);
    let request = server.requests().last().unwrap().clone();
    assert_eq!(request.method, "GET");
    assert_eq!(
        request.target,
        "/ocs/v2.php/apps/spreed/api/v1/poll/room-1/drafts?format=json"
    );
    assert_eq!(query_value(&request.target, "format"), Some("json"));
    assert_eq!(request.header("authorization"), Some(AUTH));

    push_response(
        &queue,
        Response::ocs(
            r#"[{"id":"d3","question":"Bare","options":["A","B"],"draft":true,"resultMode":0,"maxVotes":1}]"#,
        ),
    );
    let drafts = client.fetch_poll_drafts("room-1").await.unwrap();
    assert_eq!(drafts.len(), 1);
    assert_eq!(drafts[0].id, "d3");

    push_response(
        &queue,
        Response::json(200, r#"{"ocs":{"meta":{"status":"ok","statuscode":100}}}"#),
    );
    assert!(client.fetch_poll_drafts("room-1").await.unwrap().is_empty());
    push_response(&queue, Response::ocs("42"));
    assert!(client.fetch_poll_drafts("room-1").await.unwrap().is_empty());
    push_response(&queue, Response::ocs(r#"{"polls":42}"#));
    assert!(client.fetch_poll_drafts("room-1").await.unwrap().is_empty());
    push_response(
        &queue,
        Response::ocs(
            r#"[42,"skip",{"id":"d4","question":"Kept","options":["A"],"status":2,"resultMode":0,"maxVotes":1}]"#,
        ),
    );
    let drafts = client.fetch_poll_drafts("room-1").await.unwrap();
    assert_eq!(drafts.len(), 1);
    assert_eq!(drafts[0].id, "d4");
    assert!(drafts[0].draft);
}

#[tokio::test]
async fn poll_capability_gates_preflight_autoload_and_validation() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &["chat-v2"]).await;

    let before = server.request_count();
    let error = client
        .update_draft_poll("room-1", "poll-1", update_draft_request("Q", &["A"]))
        .await
        .unwrap_err();
    assert_eq!(error.category, ErrorCategory::UnsupportedFeature);
    assert_eq!(error.operation, "update_draft_poll");
    let error = client.fetch_poll_drafts("room-1").await.unwrap_err();
    assert_eq!(error.category, ErrorCategory::UnsupportedFeature);
    assert_eq!(error.operation, "fetch_poll_drafts");
    assert_eq!(server.request_count(), before);

    // These poll operations require no preflight request.
    push_response(
        &queue,
        Response::ocs(
            r#"{"id":"poll-1","question":"Q","options":["A"],"resultMode":0,"maxVotes":1}"#,
        ),
    );
    client.fetch_poll("room-1", "poll-1").await.unwrap();
    let requests = server.requests();
    assert_eq!(requests.len(), before + 1);
    assert_eq!(
        requests.last().unwrap().target,
        "/ocs/v2.php/apps/spreed/api/v1/poll/room-1/poll-1?format=json"
    );

    // Capabilities are loaded once and cached for a gated method.
    let (fresh_server, fresh_queue) = TestServer::queued().await;
    let fresh = authenticated(&fresh_server, &[]).await;
    push_response(
        &fresh_queue,
        Response::ocs(
            r#"{"capabilities":{"spreed":{"features":["edit-draft-poll","talk-polls-drafts"]}}}"#,
        ),
    );
    push_response(
        &fresh_queue,
        Response::ocs(
            r#"{"id":"poll-1","question":"Q","options":["A"],"status":2,"resultMode":0,"maxVotes":1}"#,
        ),
    );
    fresh
        .update_draft_poll("room-1", "poll-1", update_draft_request("Q", &["A"]))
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
        "/ocs/v2.php/apps/spreed/api/v1/poll/room-1/draft/poll-1?format=json"
    );
    let cached = fresh.cached_capabilities().unwrap();
    assert!(cached.supports("edit-draft-poll"));
    assert!(cached.supports("talk-polls-drafts"));

    push_response(&fresh_queue, Response::ocs(r#"[]"#));
    fresh.fetch_poll_drafts("room-1").await.unwrap();
    assert_eq!(fresh_server.request_count(), 3);

    // A capabilities response without the feature denies without a second request.
    let (denied_server, denied_queue) = TestServer::queued().await;
    let denied = authenticated(&denied_server, &[]).await;
    push_response(
        &denied_queue,
        Response::ocs(r#"{"capabilities":{"spreed":{"features":["chat-v2"]}}}"#),
    );
    let error = denied.fetch_poll_drafts("room-1").await.unwrap_err();
    assert_eq!(error.category, ErrorCategory::UnsupportedFeature);
    assert_eq!(error.operation, "fetch_poll_drafts");
    assert_eq!(denied_server.request_count(), 1);

    // Raw validation rejects malformed requests before any IO.
    let (validation_server, _validation_queue) = TestServer::queued().await;
    let valid_client = authenticated(
        &validation_server,
        &["edit-draft-poll", "talk-polls-drafts"],
    )
    .await;
    let long_token = "t".repeat(256);
    let long_id = "p".repeat(256);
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
            valid_client
                .create_poll(token, create_request("Q", &["A"]))
                .await
                .unwrap_err(),
            valid_client.fetch_poll_drafts(token).await.unwrap_err(),
            valid_client.fetch_poll(token, "poll-1").await.unwrap_err(),
            valid_client
                .vote_poll(token, "poll-1", vote_request(&[]))
                .await
                .unwrap_err(),
            valid_client.close_poll(token, "poll-1").await.unwrap_err(),
            valid_client
                .update_draft_poll(token, "poll-1", update_draft_request("Q", &["A"]))
                .await
                .unwrap_err(),
        ] {
            assert_eq!(error.category, ErrorCategory::InvalidRequest, "{token:?}");
            assert!(!error.retryable);
        }
    }
    for poll_id in [
        "",
        ".",
        "..",
        " poll-1",
        "poll-1 ",
        "bad\npoll",
        long_id.as_str(),
    ] {
        for error in [
            valid_client
                .fetch_poll("room-1", poll_id)
                .await
                .unwrap_err(),
            valid_client
                .vote_poll("room-1", poll_id, vote_request(&[]))
                .await
                .unwrap_err(),
            valid_client
                .close_poll("room-1", poll_id)
                .await
                .unwrap_err(),
            valid_client
                .update_draft_poll("room-1", poll_id, update_draft_request("Q", &["A"]))
                .await
                .unwrap_err(),
        ] {
            assert_eq!(error.category, ErrorCategory::InvalidRequest, "{poll_id:?}");
        }
    }
    assert_eq!(
        valid_client
            .create_poll("room-1", CreatePoll::default())
            .await
            .unwrap_err()
            .category,
        ErrorCategory::InvalidRequest
    );
    assert_eq!(
        valid_client
            .create_poll("room-1", create_request("Q", &[]))
            .await
            .unwrap_err()
            .category,
        ErrorCategory::InvalidRequest
    );
    assert_eq!(
        valid_client
            .create_poll("room-1", create_request("", &["A"]))
            .await
            .unwrap_err()
            .category,
        ErrorCategory::InvalidRequest
    );
    assert_eq!(
        valid_client
            .update_draft_poll("room-1", "poll-1", UpdateDraftPoll::default())
            .await
            .unwrap_err()
            .category,
        ErrorCategory::InvalidRequest
    );
    assert_eq!(
        valid_client
            .update_draft_poll("room-1", "poll-1", update_draft_request("Q", &[]))
            .await
            .unwrap_err()
            .category,
        ErrorCategory::InvalidRequest
    );
    assert_eq!(validation_server.request_count(), 0);

    // Unauthenticated calls reject before IO.
    let unauth = talk_api::Client::new(
        talk_api::Installation::parse(&validation_server.base_url()).unwrap(),
    )
    .unwrap();
    assert_eq!(
        unauth
            .create_poll("room-1", create_request("Q", &["A"]))
            .await
            .unwrap_err()
            .category,
        ErrorCategory::InvalidRequest
    );
    assert_eq!(
        unauth
            .fetch_poll("room-1", "poll-1")
            .await
            .unwrap_err()
            .category,
        ErrorCategory::InvalidRequest
    );
    assert_eq!(validation_server.request_count(), 0);
}

#[tokio::test]
async fn poll_create_draft_and_thread_are_independent_and_ungated_uncached() {
    let (server, queue) = TestServer::queued().await;
    // Empty features means capabilities are not cached yet.
    let client = authenticated(&server, &[]).await;
    assert!(client.cached_capabilities().is_none());

    let mut draft_only = CreatePoll::default();
    draft_only.question = "Draft only".to_owned();
    draft_only.options = vec!["A".to_owned(), "B".to_owned()];
    draft_only.draft = true;
    push_response(
        &queue,
        Response::ocs(
            r#"{"id":"poll-1","question":"Draft only","options":["A","B"],"status":2,"resultMode":0,"maxVotes":1}"#,
        ),
    );
    let created = client.create_poll("room-1", draft_only).await.unwrap();
    assert_eq!(created.id, "poll-1");
    let request = server.requests().last().unwrap().clone();
    assert_eq!(request.method, "POST");
    assert_eq!(
        request.target,
        "/ocs/v2.php/apps/spreed/api/v1/poll/room-1?format=json"
    );
    assert_eq!(
        request.body_text(),
        r#"{"question":"Draft only","options":["A","B"],"resultMode":0,"maxVotes":1,"draft":true}"#
    );
    assert_eq!(server.request_count(), 1);

    let mut thread_only = CreatePoll::default();
    thread_only.question = "Thread only".to_owned();
    thread_only.options = vec!["A".to_owned()];
    thread_only.thread_id = "thread-1".to_owned();
    push_response(
        &queue,
        Response::ocs(
            r#"{"id":"poll-2","question":"Thread only","options":["A"],"resultMode":0,"maxVotes":1}"#,
        ),
    );
    let created = client.create_poll("room-1", thread_only).await.unwrap();
    assert_eq!(created.id, "poll-2");
    let request = server.requests().last().unwrap().clone();
    assert_eq!(
        request.target,
        "/ocs/v2.php/apps/spreed/api/v1/poll/room-1?format=json"
    );
    assert_eq!(
        request.body_text(),
        r#"{"question":"Thread only","options":["A"],"resultMode":0,"maxVotes":1,"threadId":"thread-1"}"#
    );
    assert_eq!(server.request_count(), 2);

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
    let request = server.requests().last().unwrap().clone();
    assert_eq!(request.method, "POST");
    assert_eq!(
        request.target,
        "/ocs/v2.php/apps/spreed/api/v1/poll/room-1/poll-1?format=json"
    );
    assert_eq!(request.body_text(), r#"{"optionIds":[0]}"#);
    assert_eq!(server.request_count(), 3);

    push_response(
        &queue,
        Response::ocs(
            r#"{"id":"poll-1","question":"Q","options":["A"],"status":1,"resultMode":0,"maxVotes":1}"#,
        ),
    );
    client.close_poll("room-1", "poll-1").await.unwrap();
    let request = server.requests().last().unwrap().clone();
    assert_eq!(request.method, "DELETE");
    assert_eq!(
        request.target,
        "/ocs/v2.php/apps/spreed/api/v1/poll/room-1/poll-1?format=json"
    );
    assert!(request.body.is_empty());
    assert_eq!(server.request_count(), 4);
    assert!(
        server
            .requests()
            .iter()
            .all(|request| !request.target.contains("/cloud/capabilities"))
    );
    assert!(client.cached_capabilities().is_none());
}
