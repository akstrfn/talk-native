use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::common::{AUTH, authenticated, query_value};
use crate::support::{Reply, Response, TestServer, push_reply, push_response};
use talk_api::{
    ErrorCategory, FetchMentionSuggestions, FetchMessageContext, FetchMessages, Installation,
    MAX_JSON_RESPONSE_BYTES,
};
use tokio::sync::oneshot;

#[tokio::test]
async fn thread_limit_counts_valid_unique_room_and_thread_pairs() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &[]).await;
    let thread = |room: &str, id: u64| {
        serde_json::json!({
            "thread": {"roomToken":room, "id":id, "title":"example", "numReplies":2}
        })
    };
    let mut rows = vec![thread("beta", 1), serde_json::json!({}), thread("alpha", 1)];
    rows.extend((1..=51).map(|id| thread("alpha", id)));
    let body = serde_json::to_string(&rows).unwrap();
    push_response(&queue, Response::ocs(&body));
    let recent = client.fetch_threads(Some("alpha")).await.unwrap();
    assert_eq!(recent.len(), 50);
    assert!(recent.iter().all(|t| t.room == "alpha"));
    assert!(recent.iter().map(|t| t.id).eq(1..=50));
    push_response(&queue, Response::ocs(&body));
    let all = client.fetch_threads(None).await.unwrap();
    assert_eq!(all.len(), 52);
    assert_eq!((all[0].room.as_str(), all[0].id), ("beta", 1));
    assert_eq!((all[1].room.as_str(), all[1].id), ("alpha", 1));
}

#[tokio::test]
async fn search_messages_filters_rooms_encodes_term_and_reports_unavailable() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &[]).await;
    let long_id = "9".repeat(300);
    let body = format!(
        r#"{{"entries":[
        {{"title":"Alice","subline":"release & QA","attributes":{{"conversation":"alpha","messageId":42,"actorId":"a","timestamp":"1700000000"}}}},
        {{"title":"String id","subline":"release & QA","attributes":{{"conversation":"alpha","messageId":"45"}}}},
        {{"title":"Padded room","subline":"foreign","attributes":{{"conversation":" alpha ","messageId":44}}}},
        {{"title":"Elsewhere","subline":"foreign","attributes":{{"conversation":"beta","messageId":"43"}}}},
        {{"title":"Zero","subline":"foreign","attributes":{{"conversation":"alpha","messageId":"0"}}}},
        {{"title":"Leading zero","subline":"foreign","attributes":{{"conversation":"alpha","messageId":"01"}}}},
        {{"title":"Traversal","subline":"foreign","attributes":{{"conversation":"alpha","messageId":"../42"}}}},
        {{"title":"Spaced","subline":"foreign","attributes":{{"conversation":"alpha","messageId":" 42"}}}},
        {{"title":"Bool","subline":"foreign","attributes":{{"conversation":"alpha","messageId":true}}}},
        {{"title":"Negative","subline":"foreign","attributes":{{"conversation":"alpha","messageId":-1}}}},
        {{"title":"Long","subline":"foreign","attributes":{{"conversation":"alpha","messageId":"{long_id}"}}}},
        {{"title":"No id","attributes":{{"conversation":"alpha"}}}},
        {{"title":"Missing attrs"}},
        "scalar"
    ]}}"#
    );
    push_response(&queue, Response::ocs(&body));
    let hits = client
        .search_messages("alpha", "release & QA")
        .await
        .unwrap();
    let ids: Vec<&str> = hits.iter().map(|hit| hit.id.as_str()).collect();
    assert_eq!(ids, ["42", "45"]);
    let hit = &hits[0];
    assert_eq!(hit.id, "42");
    assert_eq!(hit.conversation_token, "alpha");
    assert_eq!(hit.text, "release & QA");
    assert_eq!(hit.author_id, "a");
    assert_eq!(hit.author_display_name, "Alice");
    assert_eq!(hit.timestamp, Some(1_700_000_000));
    assert!(!hit.system_message);
    assert!(hits.iter().all(|hit| hit.id != long_id));

    let request = server.requests().last().unwrap().clone();
    assert_eq!(request.method, "GET");
    assert_eq!(
        request.target,
        "/ocs/v2.php/search/providers/talk-message/search?conversation=alpha&format=json&limit=25&term=release%20%26%20QA"
    );
    assert_eq!(request.header("authorization"), Some(AUTH));

    push_response(
        &queue,
        Response::ocs(
            r#"{"entries":[{"title":"Café","subline":"hit","attributes":{"conversation":"café","messageId":"7"}}]}"#,
        ),
    );
    let hits = client.search_messages("café", "café").await.unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].id, "7");
    let requests = server.requests();
    let target = &requests.last().unwrap().target;
    assert_eq!(query_value(target, "conversation"), Some("caf%C3%A9"));
    assert_eq!(query_value(target, "term"), Some("caf%C3%A9"));

    // Reference parser treats missing/non-array entries as no hits.
    push_response(&queue, Response::ocs("{}"));
    assert!(
        client
            .search_messages("alpha", "term")
            .await
            .unwrap()
            .is_empty()
    );

    // Provider errors propagate to the caller.
    push_response(&queue, Response::text(503, "unavailable"));
    let error = client.search_messages("alpha", "term").await.unwrap_err();
    assert_eq!(error.category, ErrorCategory::ServerError);
    assert_eq!(error.http_status, Some(503));
    assert!(error.retryable);
    assert!(!format!("{error} {error:?}").contains("unavailable"));

    push_response(&queue, Response::ocs_failure(200, 403, "SENTINEL_SECRET"));
    let error = client.search_messages("alpha", "term").await.unwrap_err();
    assert_eq!(error.category, ErrorCategory::ProtocolError);
    assert_eq!(error.ocs_status, Some(403));
    assert!(!format!("{error} {error:?}").contains("SENTINEL_SECRET"));

    push_response(&queue, Response::ocs("42"));
    let error = client.search_messages("alpha", "term").await.unwrap_err();
    assert_eq!(error.category, ErrorCategory::ParseError);

    push_response(
        &queue,
        Response::new(200).declared_length(MAX_JSON_RESPONSE_BYTES as u64 + 1),
    );
    let error = client.search_messages("alpha", "term").await.unwrap_err();
    assert_eq!(error.category, ErrorCategory::ParseError);
    assert!(error.message.contains("size limit"));

    let before = server.request_count();
    for (token, term) in [
        ("", "term"),
        ("alpha", ""),
        ("alpha", "bad\nterm"),
        (".", "term"),
    ] {
        let error = client.search_messages(token, term).await.unwrap_err();
        assert_eq!(error.category, ErrorCategory::InvalidRequest);
    }
    assert_eq!(server.request_count(), before);
}

#[tokio::test]
async fn shared_items_filters_foreign_tokens_and_parses_poll_reference() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &[]).await;
    let body = r#"[
        {"id":21,"message":"{object}","messageParameters":{"object":{"type":"talk-poll","id":9,"name":"Lunch?"}}},
        {"id":22,"conversationToken":"beta","message":"foreign"},
        {"id":23,"conversationToken":"alpha","message":"own"},
        {"id":24,"message":"implicit"},
        {"id":25,"conversationToken":"alpha","roomToken":"beta","message":"conflicting alias"},
        {"id":26,"conversationToken":"alpha","token":"beta","message":"conflicting token"},
        {"id":27,"message":"reply","parent":{"id":12,"conversationToken":"beta","message":"foreign quote"}},
        {"id":28,"message":"reply","parent":{"id":12,"conversationToken":"alpha","message":"own quote"}},
        {"id":29,"message":"implicit token"},
        {"id":30,"conversationToken":"alpha","roomToken":"alpha","message":"agreeing aliases"},
        42
    ]"#;
    push_response(&queue, Response::ocs(body));
    let items = client.fetch_shared_items("alpha", "other").await.unwrap();
    let ids: Vec<&str> = items.iter().map(|item| item.id.as_str()).collect();
    assert_eq!(ids, ["21", "23", "24", "27", "28", "29", "30"]);
    assert!(items.iter().all(|item| item.conversation_token == "alpha"));
    let poll = items[0].poll.as_ref().unwrap();
    assert_eq!(poll.id, "9");
    assert_eq!(poll.question, "Lunch?");
    let foreign_parent = items.iter().find(|item| item.id == "27").unwrap();
    assert!(foreign_parent.parent.is_none());
    let own_parent = items.iter().find(|item| item.id == "28").unwrap();
    assert_eq!(own_parent.parent.as_ref().unwrap().id, "12");
    let implicit = items.iter().find(|item| item.id == "29").unwrap();
    assert_eq!(implicit.conversation_token, "alpha");

    let request = server.requests().last().unwrap().clone();
    assert_eq!(request.method, "GET");
    assert_eq!(
        request.target,
        "/ocs/v2.php/apps/spreed/api/v1/chat/alpha/share?format=json&limit=25&objectType=other"
    );
    assert_eq!(request.header("authorization"), Some(AUTH));

    push_response(
        &queue,
        Response::ocs(r#"{"messages":[{"id":"30","message":"wrapped"}]}"#),
    );
    let items = client.fetch_shared_items("alpha", "file").await.unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].id, "30");
    assert_eq!(items[0].conversation_token, "alpha");

    // Missing `data` represents an empty list.
    push_response(
        &queue,
        Response::json(200, r#"{"ocs":{"meta":{"status":"ok","statuscode":100}}}"#),
    );
    assert!(
        client
            .fetch_shared_items("alpha", "other")
            .await
            .unwrap()
            .is_empty()
    );

    push_response(&queue, Response::ocs("42"));
    assert_eq!(
        client
            .fetch_shared_items("alpha", "other")
            .await
            .unwrap_err()
            .category,
        ErrorCategory::ParseError
    );
    push_response(&queue, Response::ocs(r#"{"messages":"bad"}"#));
    assert_eq!(
        client
            .fetch_shared_items("alpha", "other")
            .await
            .unwrap_err()
            .category,
        ErrorCategory::ParseError
    );
    push_response(&queue, Response::ocs_failure(200, 403, "Forbidden"));
    assert_eq!(
        client
            .fetch_shared_items("alpha", "other")
            .await
            .unwrap_err()
            .category,
        ErrorCategory::ProtocolError
    );
    push_response(&queue, Response::text(404, "missing"));
    let error = client
        .fetch_shared_items("alpha", "other")
        .await
        .unwrap_err();
    assert_eq!(error.category, ErrorCategory::InvalidRequest);
    assert_eq!(error.http_status, Some(404));

    let before = server.request_count();
    for (token, object_type) in [
        ("", "other"),
        ("alpha", ""),
        ("alpha", "bad\nobject"),
        (".", "other"),
    ] {
        let error = client
            .fetch_shared_items(token, object_type)
            .await
            .unwrap_err();
        assert_eq!(error.category, ErrorCategory::InvalidRequest);
    }
    assert_eq!(server.request_count(), before);
}

#[tokio::test]
async fn shared_history_accepts_id_keyed_rows_only_on_the_share_route() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &[]).await;
    let keyed = r#"{
        "43":{"id":"43","token":"alpha","message":"newer"},
        "42":{"id":42,"token":"beta","message":"wrong room"},
        "41":{"id":30,"message":"wrong identity"},
        "040":{"id":40,"message":"not canonical"},
        "39":{"id":39,"message":"older","messageParameters":{
            "file1":{"type":"file","name":"report.pdf","id":123}
        }}
    }"#;
    push_response(
        &queue,
        Response::ocs(keyed).header("X-Chat-Last-Given", "39"),
    );
    let page = client
        .fetch_shared_page("alpha", "file", Some("50"))
        .await
        .unwrap();
    assert_eq!(page.messages.len(), 2);
    assert_eq!(page.messages[0].file("123").unwrap().label, "report.pdf");
    assert_eq!(page.messages[1].id, "43");
    assert_eq!(page.last_given_message_id.as_deref(), Some("39"));
    assert_eq!(
        query_value(&server.requests()[0].target, "lastKnownMessageId"),
        Some("50")
    );

    push_response(&queue, Response::ocs(keyed));
    assert!(
        client
            .fetch_messages("alpha", Default::default())
            .await
            .unwrap()
            .is_empty()
    );

    // A full page can still advance if the pagination header was dropped.
    let mut rows = (21..=45)
        .rev()
        .map(|id| serde_json::json!({"id":id}))
        .collect::<Vec<_>>();
    for (header, expected) in [(None, Some("21")), (Some("50"), None), (Some("0"), None)] {
        let mut response = Response::ocs(&serde_json::to_string(&rows).unwrap());
        if let Some(cursor) = header {
            response = response.header("X-Chat-Last-Given", cursor);
        }
        push_response(&queue, response);
        let page = client
            .fetch_shared_page("alpha", "media", Some("50"))
            .await
            .unwrap();
        assert_eq!(page.last_given_message_id.as_deref(), expected);
    }
    // The full page still advances, using only a same-room offset.
    rows.last_mut().unwrap()["token"] = serde_json::json!("beta");
    push_response(
        &queue,
        Response::ocs(&serde_json::to_string(&rows).unwrap()),
    );
    let page = client
        .fetch_shared_page("alpha", "media", Some("50"))
        .await
        .unwrap();
    assert_eq!(page.messages.len(), 24);
    assert_eq!(page.last_given_message_id.as_deref(), Some("22"));
}

#[tokio::test]
async fn message_context_query_cursors_validation_and_redaction() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &[]).await;
    let body = r#"[
        {"id":4,"timestamp":100,"message":"old"},
        {"id":5,"timestamp":200,"message":"target","parent":{"id":4,"message":"old","actorDisplayName":"Alice"}},
        {"id":6,"conversationToken":"beta","timestamp":150,"message":"foreign"},
        {"id":7,"conversationToken":"alpha","timestamp":150,"message":"own"}
    ]"#;
    push_response(
        &queue,
        Response::ocs(body)
            .header("X-Chat-Last-Given", "12")
            .header("X-Chat-Last-Common-Read", "10"),
    );
    let mut request = FetchMessageContext::default();
    request.limit = 0;
    request.thread_id = Some("thread-1".to_owned());
    let page = client
        .fetch_message_context("alpha", "5", request)
        .await
        .unwrap();
    assert_eq!(page.last_given_message_id.as_deref(), Some("12"));
    assert_eq!(page.last_common_read_message_id.as_deref(), Some("10"));
    assert!(!page.not_modified);
    let ids: Vec<&str> = page.messages.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(ids, ["4", "7", "5"]);
    let target = page.messages[2].parent.as_ref().unwrap();
    assert_eq!(target.id, "4");
    assert_eq!(target.text, "old");
    assert_eq!(target.author_display_name, "Alice");

    let recorded = server.requests().last().unwrap().clone();
    assert_eq!(recorded.method, "GET");
    assert_eq!(
        recorded.target,
        "/ocs/v2.php/apps/spreed/api/v1/chat/alpha/5/context?format=json&limit=1&threadId=thread-1"
    );

    push_response(&queue, Response::ocs("[]"));
    let page = client
        .fetch_message_context("alpha", "5", FetchMessageContext::default())
        .await
        .unwrap();
    assert!(page.messages.is_empty());
    assert_eq!(
        query_value(&server.requests().last().unwrap().target, "limit"),
        Some("50")
    );
    assert_eq!(
        query_value(&server.requests().last().unwrap().target, "threadId"),
        None
    );

    let mut empty_thread = FetchMessageContext::default();
    empty_thread.thread_id = Some(String::new());
    push_response(&queue, Response::ocs("[]"));
    client
        .fetch_message_context("alpha", "5", empty_thread)
        .await
        .unwrap();
    assert_eq!(
        query_value(&server.requests().last().unwrap().target, "threadId"),
        None
    );

    // Cursors parse only after OCS success.
    push_response(
        &queue,
        Response::ocs_failure(200, 403, "Forbidden").header("X-Chat-Last-Given", "9".repeat(300)),
    );
    let error = client
        .fetch_message_context("alpha", "5", FetchMessageContext::default())
        .await
        .unwrap_err();
    assert_eq!(error.category, ErrorCategory::ProtocolError);
    assert_eq!(error.ocs_status, Some(403));

    // Missing data still carries independent cursor metadata.
    push_response(
        &queue,
        Response::json(200, r#"{"ocs":{"meta":{"status":"ok","statuscode":100}}}"#)
            .header("X-Chat-Last-Given", "8"),
    );
    let page = client
        .fetch_message_context("alpha", "5", FetchMessageContext::default())
        .await
        .unwrap();
    assert!(page.messages.is_empty());
    assert_eq!(page.last_given_message_id.as_deref(), Some("8"));

    push_response(&queue, Response::ocs("42"));
    assert_eq!(
        client
            .fetch_message_context("alpha", "5", FetchMessageContext::default())
            .await
            .unwrap_err()
            .category,
        ErrorCategory::ParseError
    );

    let before = server.request_count();
    for (token, id) in [("", "5"), ("alpha", ""), ("alpha", "../5")] {
        let error = client
            .fetch_message_context(token, id, FetchMessageContext::default())
            .await
            .unwrap_err();
        assert_eq!(error.category, ErrorCategory::InvalidRequest);
    }
    for bad_thread in [".", "..", "bad\nthread"] {
        let mut request = FetchMessageContext::default();
        request.thread_id = Some(bad_thread.to_owned());
        let error = client
            .fetch_message_context("alpha", "5", request)
            .await
            .unwrap_err();
        assert_eq!(error.category, ErrorCategory::InvalidRequest);
    }
    assert_eq!(server.request_count(), before);

    let mut debug_request = FetchMessageContext::default();
    debug_request.thread_id = Some("SENTINEL_THREAD".to_owned());
    assert!(!format!("{debug_request:?}").contains("SENTINEL"));
}

#[tokio::test]
async fn mention_suggestions_unicode_query_parse_and_errors() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &[]).await;
    let mention_request = |term: &str| {
        let mut request = FetchMentionSuggestions::default();
        request.search = term.to_owned();
        request
    };
    let suggestion = r#"[{"id":"a","mentionId":"team/Blue","label":"Blue","source":"users","actorType":"users","actorId":"bob","status":"online","statusIcon":"SENTINEL_ICON","statusMessage":"SENTINEL_STATUS"}]"#;
    push_response(&queue, Response::ocs(suggestion));
    let mut request = FetchMentionSuggestions::default();
    request.search = "mé".to_owned();
    request.limit = 0;
    request.include_status = true;
    let suggestions = client
        .fetch_mention_suggestions("alpha", request)
        .await
        .unwrap();
    assert_eq!(suggestions.len(), 1);
    let item = &suggestions[0];
    assert_eq!(item.id, "a");
    assert_eq!(item.mention_id, "team/Blue");
    assert_eq!(item.label, "Blue");
    assert_eq!(item.source, "users");
    assert_eq!(item.actor_type, "users");
    assert_eq!(item.actor_id, "bob");
    assert_eq!(item.status, "online");
    assert_eq!(item.status_icon, "SENTINEL_ICON");
    assert_eq!(item.status_message, "SENTINEL_STATUS");
    let debug = format!("{item:?}");
    assert!(!debug.contains("SENTINEL"));
    assert!(!debug.contains("Blue"));
    assert!(!debug.contains("bob"));

    let recorded = server.requests().last().unwrap().clone();
    assert_eq!(
        recorded.target,
        "/ocs/v2.php/apps/spreed/api/v1/chat/alpha/mentions?format=json&includeStatus=1&limit=1&search=m%C3%A9"
    );
    assert_eq!(recorded.header("authorization"), Some(AUTH));

    let mut default_request = FetchMentionSuggestions::default();
    default_request.search = "bob".to_owned();
    push_response(
        &queue,
        Response::ocs(r#"{"mentions":[{"id":"b","label":"Bob"}]}"#),
    );
    let suggestions = client
        .fetch_mention_suggestions("alpha", default_request)
        .await
        .unwrap();
    assert_eq!(suggestions.len(), 1);
    assert_eq!(suggestions[0].label, "Bob");
    let requests = server.requests();
    let target = &requests.last().unwrap().target;
    assert_eq!(query_value(target, "limit"), Some("20"));
    assert_eq!(query_value(target, "includeStatus"), Some("0"));
    assert_eq!(query_value(target, "search"), Some("bob"));

    push_response(&queue, Response::ocs("{}"));
    assert!(
        client
            .fetch_mention_suggestions("alpha", mention_request("bob"))
            .await
            .unwrap()
            .is_empty()
    );

    let mut debug_request = FetchMentionSuggestions::default();
    debug_request.search = "SENTINEL_SEARCH".to_owned();
    assert!(!format!("{debug_request:?}").contains("SENTINEL"));

    push_response(&queue, Response::ocs(r#"{"mentions":"bad"}"#));
    assert_eq!(
        client
            .fetch_mention_suggestions("alpha", mention_request("bob"))
            .await
            .unwrap_err()
            .category,
        ErrorCategory::ParseError
    );
    push_response(&queue, Response::ocs("42"));
    assert_eq!(
        client
            .fetch_mention_suggestions("alpha", mention_request("bob"))
            .await
            .unwrap_err()
            .category,
        ErrorCategory::ParseError
    );
    push_response(&queue, Response::ocs_failure(200, 403, "Forbidden"));
    assert_eq!(
        client
            .fetch_mention_suggestions("alpha", mention_request("bob"))
            .await
            .unwrap_err()
            .category,
        ErrorCategory::ProtocolError
    );
    push_response(&queue, Response::text(401, "denied"));
    let error = client
        .fetch_mention_suggestions("alpha", mention_request("bob"))
        .await
        .unwrap_err();
    assert_eq!(error.category, ErrorCategory::AuthenticationFailed);
    assert!(!error.retryable);

    let before = server.request_count();
    for (token, search) in [("", "bob"), ("alpha", ""), ("alpha", "bad\nsearch")] {
        let mut request = FetchMentionSuggestions::default();
        request.search = search.to_owned();
        let error = client
            .fetch_mention_suggestions(token, request)
            .await
            .unwrap_err();
        assert_eq!(error.category, ErrorCategory::InvalidRequest);
    }
    let mut too_long = FetchMentionSuggestions::default();
    too_long.search = "x".repeat(1025);
    assert_eq!(
        client
            .fetch_mention_suggestions("alpha", too_long)
            .await
            .unwrap_err()
            .category,
        ErrorCategory::InvalidRequest
    );
    assert_eq!(server.request_count(), before);
}

#[tokio::test]
async fn held_context_lookup_cancels_by_dropping_future() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &[]).await;
    let (started_tx, started_rx) = oneshot::channel();
    let disconnected = Arc::new(AtomicBool::new(false));
    push_reply(
        &queue,
        Reply::hold(
            Response::ocs("[]"),
            Some(started_tx),
            Arc::clone(&disconnected),
        ),
    );
    let mut future =
        Box::pin(client.fetch_message_context("alpha", "5", FetchMessageContext::default()));
    tokio::select! {
        _ = &mut future => panic!("held context lookup completed unexpectedly"),
        started = started_rx => started.expect("hold signal"),
    }
    drop(future);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while !disconnected.load(Ordering::SeqCst) && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(disconnected.load(Ordering::SeqCst));

    push_response(&queue, Response::ocs("[]"));
    let page = client
        .fetch_message_context("alpha", "5", FetchMessageContext::default())
        .await
        .unwrap();
    assert!(page.messages.is_empty());
    assert_eq!(server.request_count(), 2);
}

#[tokio::test]
async fn base_path_applies_to_new_lookup_routes() {
    let (server, queue) = TestServer::queued().await;
    let base = server.base_url_with_path("nextcloud");
    let client = talk_api::Client::new(Installation::parse(&base).unwrap()).unwrap();
    client
        .set_session(talk_api::AccountSession::new(
            base.clone(),
            talk_api::Credentials::new("alice", "secret"),
            "Alice",
            "alice",
        ))
        .unwrap();
    push_response(&queue, Response::ocs(r#"{"entries":[]}"#));
    client.search_messages("alpha", "term").await.unwrap();
    assert!(
        server
            .requests()
            .last()
            .unwrap()
            .target
            .starts_with("/nextcloud/ocs/v2.php/search/providers/talk-message/search?")
    );
    assert!(
        server
            .requests()
            .last()
            .unwrap()
            .target
            .contains("format=json")
    );
}

#[tokio::test]
async fn held_search_cancels_by_dropping_future() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &[]).await;
    let (started_tx, started_rx) = oneshot::channel();
    let disconnected = Arc::new(AtomicBool::new(false));
    push_reply(
        &queue,
        Reply::hold(
            Response::ocs(r#"{"entries":[]}"#),
            Some(started_tx),
            Arc::clone(&disconnected),
        ),
    );
    let mut future = Box::pin(client.search_messages("alpha", "term"));
    tokio::select! {
        _ = &mut future => panic!("held search completed unexpectedly"),
        started = started_rx => started.expect("hold signal"),
    }
    drop(future);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while !disconnected.load(Ordering::SeqCst) && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(disconnected.load(Ordering::SeqCst));
    assert_eq!(server.request_count(), 1);
}

#[tokio::test]
async fn search_hit_and_authentic_page_keep_snippets_and_cursors_independent_in_either_order() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &[]).await;

    // Search first: the snippet hit must not replace the authentic page row,
    // and both wire cursors must survive on the page.
    push_response(
        &queue,
        Response::ocs(
            r#"{"entries":[{"title":"SENTINEL_SEARCH_AUTHOR_A","subline":"SENTINEL_SNIPPET_A","attributes":{"conversation":"alpha","messageId":"42","actorId":"SENTINEL_SEARCH_ACTOR_A","timestamp":"1700000000"}}]}"#,
        ),
    );
    push_response(
        &queue,
        Response::ocs(
            r#"[{"id":"42","conversationToken":"alpha","actorDisplayName":"SENTINEL_PAGE_AUTHOR_A","message":"AUTHENTIC_BODY_A","timestamp":1700000100}]"#,
        )
        .header("X-Chat-Last-Given", "SENTINEL_GIVEN_A")
        .header("X-Chat-Last-Common-Read", "SENTINEL_COMMON_A"),
    );
    let search_a = client.search_messages("alpha", "term").await.unwrap();
    let page_a = client
        .fetch_message_page("alpha", FetchMessages::default())
        .await
        .unwrap();
    assert_eq!(search_a.len(), 1);
    let hit_a = &search_a[0];
    assert_eq!(hit_a.id, "42");
    assert_eq!(hit_a.text, "SENTINEL_SNIPPET_A");
    assert_eq!(hit_a.author_display_name, "SENTINEL_SEARCH_AUTHOR_A");
    assert_eq!(page_a.messages.len(), 1);
    let message_a = &page_a.messages[0];
    assert_eq!(message_a.id, hit_a.id);
    assert_eq!(message_a.text, "AUTHENTIC_BODY_A");
    assert_eq!(message_a.author_display_name, "SENTINEL_PAGE_AUTHOR_A");
    assert_ne!(message_a.text, hit_a.text);
    assert!(!message_a.text.contains("SENTINEL_SNIPPET_A"));
    assert!(!hit_a.text.contains("AUTHENTIC_BODY_A"));
    assert_eq!(
        page_a.last_given_message_id.as_deref(),
        Some("SENTINEL_GIVEN_A")
    );
    assert_eq!(
        page_a.last_common_read_message_id.as_deref(),
        Some("SENTINEL_COMMON_A")
    );

    // Page first: the following search hit must not alter the authentic row or
    // its cursors in the opposite call order.
    push_response(
        &queue,
        Response::ocs(
            r#"[{"id":"42","conversationToken":"alpha","actorDisplayName":"SENTINEL_PAGE_AUTHOR_B","message":"AUTHENTIC_BODY_B","timestamp":1700000200}]"#,
        )
        .header("X-Chat-Last-Given", "SENTINEL_GIVEN_B")
        .header("X-Chat-Last-Common-Read", "SENTINEL_COMMON_B"),
    );
    push_response(
        &queue,
        Response::ocs(
            r#"{"entries":[{"title":"SENTINEL_SEARCH_AUTHOR_B","subline":"SENTINEL_SNIPPET_B","attributes":{"conversation":"alpha","messageId":"42","actorId":"SENTINEL_SEARCH_ACTOR_B","timestamp":"1700000300"}}]}"#,
        ),
    );
    let page_b = client
        .fetch_message_page("alpha", FetchMessages::default())
        .await
        .unwrap();
    let search_b = client.search_messages("alpha", "term").await.unwrap();
    assert_eq!(page_b.messages.len(), 1);
    let message_b = &page_b.messages[0];
    assert_eq!(message_b.id, "42");
    assert_eq!(message_b.text, "AUTHENTIC_BODY_B");
    assert_eq!(message_b.author_display_name, "SENTINEL_PAGE_AUTHOR_B");
    assert_eq!(
        page_b.last_given_message_id.as_deref(),
        Some("SENTINEL_GIVEN_B")
    );
    assert_eq!(
        page_b.last_common_read_message_id.as_deref(),
        Some("SENTINEL_COMMON_B")
    );
    assert_eq!(search_b.len(), 1);
    let hit_b = &search_b[0];
    assert_eq!(hit_b.id, message_b.id);
    assert_eq!(hit_b.text, "SENTINEL_SNIPPET_B");
    assert_eq!(hit_b.author_display_name, "SENTINEL_SEARCH_AUTHOR_B");
    assert_ne!(hit_b.text, message_b.text);
    assert!(!hit_b.text.contains("AUTHENTIC_BODY_B"));
    assert!(!message_b.text.contains("SENTINEL_SNIPPET_B"));

    // Direct protocol evidence: one search provider GET followed by an
    // authentic chat page GET, then the reverse; no extra replay requests.
    let requests = server.requests();
    assert_eq!(requests.len(), 4);
    assert!(
        requests[0]
            .target
            .starts_with("/ocs/v2.php/search/providers/talk-message/search?")
    );
    assert!(
        requests[1]
            .target
            .starts_with("/ocs/v2.php/apps/spreed/api/v1/chat/alpha?")
    );
    assert!(
        requests[2]
            .target
            .starts_with("/ocs/v2.php/apps/spreed/api/v1/chat/alpha?")
    );
    assert!(
        requests[3]
            .target
            .starts_with("/ocs/v2.php/search/providers/talk-message/search?")
    );
}
