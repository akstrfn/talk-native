use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::common::{
    AUTH, authenticated, authenticated_at, jpeg_bytes, png_bytes, session_with_credentials,
    session_with_features,
};
use crate::support::{Reply, ReplyQueue, Response, TestServer, push_reply, push_response};
use talk_api::{ApiError, Client, ErrorCategory, Installation, MAX_PREVIEW_RESPONSE_BYTES};
use tokio::sync::oneshot;

const PNG_MAGIC: &[u8] = b"\x89PNG\r\n\x1a\n";

fn image_response(content_type: &str, body: Vec<u8>) -> Response {
    let mut response = Response::new(200).header("Content-Type", content_type);
    response.body = body;
    response
}

async fn expect_preview_error(
    server: &TestServer,
    queue: &ReplyQueue,
    client: &Client,
    response: Response,
) -> ApiError {
    let before = server.request_count();
    push_response(queue, response);
    let error = client.fetch_file_preview("42").await.unwrap_err();
    assert_eq!(error.operation, "fetch_file_preview");
    assert_eq!(server.request_count(), before + 1);
    error
}

#[tokio::test]
async fn avatar_reads_are_scoped_to_the_installation_and_require_raster_data() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated_at(&server, "cloud", &["avatar"]);
    for bad in ["", "..", ".", "../other", "x%2fy", "a\\b", "id\n"] {
        assert!(client.fetch_user_avatar(bad).await.is_err());
    }
    assert!(client.fetch_conversation_avatar("a/b").await.is_err());
    assert_eq!(server.request_count(), 0);

    push_response(&queue, image_response("image/png", png_bytes()));
    assert_eq!(
        client.fetch_user_avatar("amé@example.org").await.unwrap(),
        png_bytes()
    );
    push_response(&queue, image_response("image/jpeg", jpeg_bytes()));
    assert_eq!(
        client.fetch_conversation_avatar("room-1").await.unwrap(),
        jpeg_bytes()
    );
    let requests = server.requests();
    assert_eq!(
        requests[0].target,
        "/cloud/index.php/avatar/am%C3%A9%40example.org/96"
    );
    assert_eq!(
        requests[1].target,
        "/cloud/ocs/v2.php/apps/spreed/api/v1/room/room-1/avatar"
    );
    assert_eq!(requests[1].header("ocs-apirequest"), Some("true"));
    for request in &requests {
        assert_eq!(request.method, "GET");
        assert_eq!(request.header("authorization"), Some(AUTH));
    }
    push_response(&queue, image_response("text/html", png_bytes()));
    assert!(client.fetch_user_avatar("alice").await.is_err());
}

#[tokio::test]
async fn preview_route_exact_query_accept_basic_and_binary_body() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &[]);

    let body = png_bytes();
    push_response(
        &queue,
        image_response("image/png; charset=binary", body.clone()),
    );
    let preview = client.fetch_file_preview("42").await.unwrap();
    assert_eq!(preview, body);

    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(request.method, "GET");
    assert_eq!(
        request.target,
        "/index.php/core/preview?fileId=42&x=640&y=480&a=1&forceIcon=0&mimeFallback=0"
    );
    assert_eq!(request.header("accept"), Some("image/jpeg, image/png"));
    assert_eq!(request.header("authorization"), Some(AUTH));
    assert!(request.header("content-type").is_none());
    assert!(request.header("ocs-apirequest").is_none());
    assert!(request.body.is_empty());

    let (pather, pqueue) = TestServer::queued().await;
    let pathed = authenticated_at(&pather, "nextcloud", &[]);
    let jpeg = jpeg_bytes();
    push_response(
        &pqueue,
        image_response("IMAGE/JPEG; charset=\"binary\"", jpeg.clone()),
    );
    let preview = pathed
        .fetch_file_preview("9223372036854775807")
        .await
        .unwrap();
    assert_eq!(preview, jpeg);
    let requests = pather.requests();
    assert_eq!(
        requests[0].target,
        "/nextcloud/index.php/core/preview?fileId=9223372036854775807&x=640&y=480&a=1&forceIcon=0&mimeFallback=0"
    );
    assert_eq!(requests[0].header("accept"), Some("image/jpeg, image/png"));
    assert_eq!(requests[0].header("authorization"), Some(AUTH));
}

#[tokio::test]
async fn preview_rejects_invalid_file_ids_before_network() {
    let (server, _queue) = TestServer::queued().await;
    let client = authenticated(&server, &[]);

    for invalid in [
        "",
        "0",
        "00",
        "01",
        "-1",
        "+1",
        " 1",
        "1 ",
        "1.0",
        "abc",
        "12345678901234567890",
        "4&x=-1",
        "../4",
        "1%2F2",
        "https://other.invalid/image",
        "١",
    ] {
        let error = client.fetch_file_preview(invalid).await.unwrap_err();
        assert_eq!(
            error.category,
            ErrorCategory::InvalidRequest,
            "id={invalid:?}"
        );
        assert_eq!(error.operation, "fetch_file_preview");
    }
    assert_eq!(server.request_count(), 0);
}

#[tokio::test]
async fn preview_rejects_status_malformed_mime_magic_and_oversized_responses() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &[]);

    let redirect = Response::new(302).header("Location", "https://elsewhere.invalid/");
    assert_eq!(
        expect_preview_error(&server, &queue, &client, redirect)
            .await
            .category,
        ErrorCategory::ProtocolError
    );

    let mut created = Response::new(201).header("Content-Type", "image/png");
    created.body = png_bytes();
    assert_eq!(
        expect_preview_error(&server, &queue, &client, created)
            .await
            .category,
        ErrorCategory::ProtocolError
    );
    assert_eq!(
        expect_preview_error(&server, &queue, &client, Response::new(204))
            .await
            .category,
        ErrorCategory::ProtocolError
    );
    assert_eq!(
        expect_preview_error(&server, &queue, &client, Response::text(401, "denied"))
            .await
            .category,
        ErrorCategory::AuthenticationFailed
    );
    assert_eq!(
        expect_preview_error(&server, &queue, &client, Response::text(404, "missing"))
            .await
            .category,
        ErrorCategory::InvalidRequest
    );
    assert_eq!(
        expect_preview_error(&server, &queue, &client, Response::text(500, "boom"))
            .await
            .category,
        ErrorCategory::ServerError
    );

    let mut missing = Response::new(200);
    missing.body = png_bytes();
    assert_eq!(
        expect_preview_error(&server, &queue, &client, missing)
            .await
            .category,
        ErrorCategory::ParseError
    );

    let duplicated = image_response("image/png", png_bytes()).header("Content-Type", "image/jpeg");
    let error = expect_preview_error(&server, &queue, &client, duplicated).await;
    assert_eq!(error.category, ErrorCategory::ParseError);
    assert!(error.message.contains("Duplicate"));

    for content_type in [
        "image/svg+xml",
        "text/plain",
        "image/png;",
        "image/png; charset",
        "image/png; =binary",
        "image/png; charset=a; charset=b",
        "image/png, image/jpeg",
    ] {
        let error = expect_preview_error(
            &server,
            &queue,
            &client,
            image_response(content_type, png_bytes()),
        )
        .await;
        assert_eq!(
            error.category,
            ErrorCategory::ParseError,
            "type={content_type:?}"
        );
    }

    for (content_type, body) in [
        ("image/jpeg", png_bytes()),
        ("image/png", jpeg_bytes()),
        ("image/png", b"not an image".to_vec()),
        ("image/png", Vec::new()),
    ] {
        let error =
            expect_preview_error(&server, &queue, &client, image_response(content_type, body))
                .await;
        assert_eq!(
            error.category,
            ErrorCategory::ParseError,
            "type={content_type:?}"
        );
    }

    let mut declared = Response::new(200)
        .header("Content-Type", "image/png")
        .declared_length(MAX_PREVIEW_RESPONSE_BYTES as u64 + 1);
    declared.body = png_bytes();
    let error = expect_preview_error(&server, &queue, &client, declared).await;
    assert_eq!(error.category, ErrorCategory::ParseError);
    assert!(error.message.contains("size limit"));

    let mut streaming = Response::new(200)
        .header("Content-Type", "image/png")
        .omit_length();
    streaming.body = vec![0u8; MAX_PREVIEW_RESPONSE_BYTES + 1];
    let error = expect_preview_error(&server, &queue, &client, streaming).await;
    assert_eq!(error.category, ErrorCategory::ParseError);
    assert!(error.message.contains("size limit"));

    let mut exact = vec![0u8; MAX_PREVIEW_RESPONSE_BYTES];
    exact[..PNG_MAGIC.len()].copy_from_slice(PNG_MAGIC);
    let before = server.request_count();
    push_response(&queue, image_response("image/png", exact));
    let preview = client
        .fetch_file_preview("1844674407370955161")
        .await
        .unwrap();
    assert_eq!(preview.len(), MAX_PREVIEW_RESPONSE_BYTES);
    assert_eq!(&preview[..PNG_MAGIC.len()], PNG_MAGIC);
    assert_eq!(server.request_count(), before + 1);
}

#[tokio::test]
async fn preview_rejects_duplicate_and_invalid_unreadable_content_types() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &[]);

    let valid_then_invalid =
        image_response("image/png", png_bytes()).header("Content-Type", "image/jpég");
    let error = expect_preview_error(&server, &queue, &client, valid_then_invalid).await;
    assert_eq!(error.category, ErrorCategory::ParseError);
    assert!(error.message.contains("Duplicate"));

    let mut invalid_then_valid = Response::new(200)
        .header("Content-Type", "image/jpég")
        .header("Content-Type", "image/png");
    invalid_then_valid.body = png_bytes();
    let error = expect_preview_error(&server, &queue, &client, invalid_then_valid).await;
    assert_eq!(error.category, ErrorCategory::ParseError);
    assert!(error.message.contains("Duplicate"));

    let mut single_invalid = Response::new(200).header("Content-Type", "image/jpég");
    single_invalid.body = png_bytes();
    let error = expect_preview_error(&server, &queue, &client, single_invalid).await;
    assert_eq!(error.category, ErrorCategory::ParseError);
    assert!(error.message.contains("Invalid preview content type"));

    let status_before_mime = Response::text(401, "denied")
        .header("Content-Type", "image/png")
        .header("Content-Type", "image/jpég");
    let error = expect_preview_error(&server, &queue, &client, status_before_mime).await;
    assert_eq!(error.category, ErrorCategory::AuthenticationFailed);

    let unrelated = image_response("image/png", png_bytes()).header("X-Media-Note", "café");
    let before = server.request_count();
    push_response(&queue, unrelated);
    let preview = client.fetch_file_preview("42").await.unwrap();
    assert_eq!(preview, png_bytes());
    assert_eq!(server.request_count(), before + 1);
}

#[tokio::test]
async fn preview_requires_session_and_cancels_without_replay_or_stale_session() {
    let (server, queue) = TestServer::queued().await;
    let client = Client::new(Installation::parse(&server.base_url()).unwrap()).unwrap();
    let error = client.fetch_file_preview("42").await.unwrap_err();
    assert_eq!(error.category, ErrorCategory::InvalidRequest);
    assert_eq!(error.operation, "fetch_file_preview");
    assert_eq!(server.request_count(), 0);

    client
        .set_session(session_with_features(&server.base_url(), &[]))
        .unwrap();
    let (started_tx, started_rx) = oneshot::channel();
    let disconnected = Arc::new(AtomicBool::new(false));
    push_reply(
        &queue,
        Reply::hold(
            image_response("image/png", png_bytes()),
            Some(started_tx),
            Arc::clone(&disconnected),
        ),
    );
    let mut future = Box::pin(client.fetch_file_preview("42"));
    tokio::select! {
        _ = &mut future => panic!("held preview completed unexpectedly"),
        started = started_rx => started.expect("preview started"),
    }
    drop(future);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while !disconnected.load(Ordering::SeqCst) && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(disconnected.load(Ordering::SeqCst));
    assert_eq!(server.request_count(), 1);

    push_response(&queue, image_response("image/png", png_bytes()));
    client.fetch_file_preview("42").await.unwrap();
    assert_eq!(server.request_count(), 2);

    let (started_tx, started_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    let disconnected = Arc::new(AtomicBool::new(false));
    let mut stale = image_response("image/png", png_bytes());
    stale.body.extend_from_slice(b"STALE-SESSION");
    push_reply(
        &queue,
        Reply::Hold {
            response: stale,
            started: Some(started_tx),
            release: Some(release_rx),
            disconnected,
        },
    );
    let mut future = Box::pin(client.fetch_file_preview("43"));
    tokio::select! {
        _ = &mut future => panic!("held preview completed unexpectedly"),
        started = started_rx => started.expect("preview started"),
    }
    let replacement = session_with_credentials(&server.base_url(), "bob", "secret2", &[]);
    client.set_session(replacement).unwrap();
    release_tx.send(()).unwrap();
    let error = future.await.unwrap_err();
    assert_eq!(error.category, ErrorCategory::Cancelled);
    assert_eq!(error.operation, "fetch_file_preview");
    assert_eq!(server.request_count(), 3);

    push_response(&queue, image_response("image/png", png_bytes()));
    let preview = client.fetch_file_preview("43").await.unwrap();
    assert_eq!(preview, png_bytes());
    assert_eq!(server.request_count(), 4);
    let requests = server.requests();
    assert_eq!(
        requests[3].header("authorization"),
        Some("Basic Ym9iOnNlY3JldDI=")
    );
}

#[tokio::test]
async fn video_requires_the_exact_dav_file_and_version() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, &[]);
    let prop = || {
        let mut r = Response::new(207);
        r.body=br#"<d:multistatus xmlns:d="DAV:" xmlns:oc="http://owncloud.org/ns"><d:response><d:href>/remote.php/dav/files/alice/Talk/clip%20%233.mp4</d:href><d:propstat><d:status>HTTP/1.1 200 OK</d:status><d:prop><oc:fileid>42</oc:fileid><d:getetag>"revision"</d:getetag></d:prop></d:propstat></d:response></d:multistatus>"#.to_vec();
        r
    };
    for bad in [
        "../secret",
        "Talk//clip",
        "Talk/./clip",
        "https://foreign.invalid/",
    ] {
        assert!(client.fetch_video("42", bad).await.is_err());
    }
    assert_eq!(server.request_count(), 0);
    let path = "Talk/clip #3.mp4";
    push_response(&queue, prop());
    assert!(client.fetch_video("43", path).await.is_err());
    assert_eq!(server.request_count(), 1);
    push_response(&queue, prop());
    let bytes = b"\0\0\0\x18ftypisom".to_vec();
    push_response(&queue, image_response("video/mp4", bytes.clone()));
    assert_eq!(client.fetch_video("42", path).await.unwrap(), bytes);
    let r = server.requests();
    assert_eq!(r[1].method, "PROPFIND");
    assert_eq!(r[1].header("Depth"), Some("0"));
    assert_eq!(r[2].header("If-Match"), Some("\"revision\""));
    assert_eq!(r[2].header("Authorization"), Some(AUTH));
    assert_eq!(r[2].target, r[1].target);
    assert!(
        r[1].target
            .ends_with("/remote.php/dav/files/alice/Talk/clip%20%233.mp4")
    );
    for (from, to) in [("200 OK", "404 Not Found"), ("Talk/clip", "Other/clip")] {
        let mut r = prop();
        r.body = String::from_utf8(r.body)
            .unwrap()
            .replace(from, to)
            .into_bytes();
        push_response(&queue, r);
        assert!(client.fetch_video("42", path).await.is_err());
    }
    assert_eq!(server.request_count(), 5);
}
