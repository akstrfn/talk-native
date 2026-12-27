mod support;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::support::{RecordedRequest, Reply, Response, TestServer, push_reply, push_response};
use talk_api::{
    AccountSession, Capabilities, Client, Credentials, ErrorCategory, Installation,
    MAX_ATTACHMENT_BYTES, SendAttachmentError,
};
use tokio::sync::oneshot;

const AUTH: &str = "Basic YWxpY2U6c2VjcmV0";

fn session(
    base: &str,
    user_id: &str,
    folder: &str,
    allowed: bool,
    subfolders: bool,
) -> AccountSession {
    let mut capabilities = Capabilities::default();
    capabilities.chat.attachments_folder = folder.to_owned();
    capabilities.chat.attachments_allowed = allowed;
    capabilities.chat.attachment_subfolders = subfolders;
    capabilities.insert_feature("voice-message-sharing");
    if folder.is_empty() {
        capabilities.insert_feature("chat-v2");
    }
    AccountSession::new(
        base,
        Credentials::new("alice", "secret"),
        "Display Name",
        user_id,
    )
    .with_capabilities(capabilities)
}

fn unloaded(base: &str) -> AccountSession {
    AccountSession::new(
        base,
        Credentials::new("alice", "secret"),
        "Display Name",
        "alice",
    )
}

fn build_client(server: &TestServer, session: AccountSession) -> Client {
    let client = Client::new(Installation::parse(&server.base_url()).unwrap()).unwrap();
    client.set_session(session).unwrap();
    client
}

fn authenticated(server: &TestServer, folder: &str, allowed: bool, subfolders: bool) -> Client {
    build_client(
        server,
        session(&server.base_url(), "alice", folder, allowed, subfolders),
    )
}

fn folder_ocs(folder: &str) -> Response {
    Response::ocs(&serde_json::json!({ "folder": folder }).to_string())
}

fn assert_auth(request: &RecordedRequest) {
    assert_eq!(request.header("authorization"), Some(AUTH));
}

fn is_hex64(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

#[tokio::test]
async fn legacy_route_encoding_collision_and_share_are_exact() {
    let (server, queue) = TestServer::queued().await;
    let client = build_client(
        &server,
        session(
            &server.base_url(),
            "a+b@example.test",
            "/Team #1/Talk/",
            true,
            false,
        ),
    );
    push_response(&queue, Response::new(405));
    push_response(&queue, Response::new(201));
    push_response(&queue, Response::new(412));
    push_response(&queue, Response::new(201));
    push_response(&queue, Response::ocs(r#"{"id":"40"}"#));

    let bytes = vec![0, b'a', b'\n', 0xff];
    client
        .send_attachment("room-1", "März 10%.txt", bytes.clone())
        .await
        .unwrap();

    let requests = server.requests();
    assert_eq!(requests.len(), 5);
    let prefix = "/remote.php/dav/files/a%2Bb%40example.test";
    assert_eq!(requests[0].method, "MKCOL");
    assert_eq!(requests[0].target, format!("{prefix}/Team%20%231"));
    assert_eq!(requests[1].method, "MKCOL");
    assert_eq!(requests[1].target, format!("{prefix}/Team%20%231/Talk"));
    assert_eq!(
        requests[2].target,
        format!("{prefix}/Team%20%231/Talk/M%C3%A4rz%2010%25.txt")
    );
    assert_eq!(
        requests[3].target,
        format!("{prefix}/Team%20%231/Talk/M%C3%A4rz%2010%25%20%282%29.txt")
    );
    assert_eq!(requests[4].method, "POST");
    assert_eq!(
        requests[4].target,
        "/ocs/v2.php/apps/files_sharing/api/v1/shares?format=json"
    );
    for request in &requests {
        assert_auth(request);
        assert_ne!(request.method, "HEAD");
        assert_ne!(request.method, "DELETE");
    }
    for index in [2, 3] {
        assert_eq!(requests[index].method, "PUT");
        assert_eq!(requests[index].body, bytes);
        assert_eq!(
            requests[index].header("content-type"),
            Some("application/octet-stream")
        );
        assert_eq!(requests[index].header("if-none-match"), Some("*"));
    }
    assert_eq!(requests[4].header("ocs-apirequest"), Some("true"));
    assert_eq!(
        requests[4].body_text(),
        r#"{"path":"/Team #1/Talk/März 10% (2).txt","shareType":10,"shareWith":"room-1","permissions":1}"#
    );

    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, "", true, false);
    push_response(&queue, Response::new(405));
    push_response(&queue, Response::new(201));
    push_response(&queue, Response::ocs(r#"{"id":"1"}"#));
    client
        .send_attachment("room", "test.txt", b"data".to_vec())
        .await
        .unwrap();
    assert_eq!(
        server.requests()[0].target,
        "/remote.php/dav/files/alice/Talk"
    );
}

#[tokio::test]
async fn voice_is_flagged_on_both_share_routes() {
    for staged in [false, true] {
        let (server, queue) = TestServer::queued().await;
        let client = authenticated(&server, "/Talk", true, staged);
        push_response(
            &queue,
            if staged {
                folder_ocs("/Talk/Team-abc1/Draft")
            } else {
                Response::new(405)
            },
        );
        push_response(&queue, Response::new(201));
        push_response(&queue, Response::ocs("{}"));
        client
            .send_voice_while("abc1", vec![0; 48], || true)
            .await
            .unwrap();
        let requests = server.requests();
        assert_eq!(requests.len(), 3);
        assert!(requests[1].target.ends_with(".wav"));
        assert_eq!(
            requests[2].json()["talkMetaData"],
            r#"{"messageType":"voice-message"}"#
        );
    }
}

#[tokio::test]
async fn staged_probe_put_and_share_are_exact_and_reject_unsafe_probe() {
    let (server, queue) = TestServer::queued().await;
    let folder = "/a/b/c/d/e/f/g/h/i/j/k/l/m/n/o/p";
    let client = authenticated(&server, folder, true, true);
    push_response(&queue, folder_ocs(&format!("{folder}/Team-abc1/Draft")));
    push_response(&queue, Response::new(201));
    push_response(&queue, Response::ocs("{}"));
    let bytes = vec![b'b', b'i', b'n', b'a', b'r', b'y', 0, 0xff];
    client
        .send_attachment("abc1", "report.pdf", bytes.clone())
        .await
        .unwrap();

    let requests = server.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0].method, "POST");
    assert_eq!(
        requests[0].target,
        "/ocs/v2.php/apps/spreed/api/v1/chat/abc1/attachment/folder?format=json"
    );
    assert_eq!(
        requests[0].body_text(),
        r#"{"fileNames":["report.pdf"],"allowUpdate":false}"#
    );
    let relative = folder.trim_start_matches('/');
    assert!(requests[1].target.starts_with(&format!(
        "/remote.php/dav/files/alice/{relative}/Team-abc1/Draft/"
    )));
    let temporary = requests[1].target.rsplit('/').next().unwrap();
    assert_eq!(temporary.len(), 68);
    assert!(temporary.ends_with(".pdf"));
    assert!(is_hex64(&temporary[..64]));
    assert_eq!(requests[1].body, bytes);
    assert_eq!(
        requests[1].header("content-type"),
        Some("application/octet-stream")
    );
    assert_eq!(requests[1].header("if-none-match"), Some("*"));
    assert_eq!(requests[2].method, "POST");
    assert_eq!(
        requests[2].target,
        "/ocs/v2.php/apps/spreed/api/v1/chat/abc1/attachment?format=json"
    );
    let share = requests[2].json();
    assert_eq!(
        share["filePath"],
        format!("{relative}/Team-abc1/Draft/{temporary}")
    );
    assert_eq!(share["fileName"], "report.pdf");
    assert_eq!(share["allowUpdate"], false);
    assert!(is_hex64(share["referenceId"].as_str().unwrap()));
    assert_ne!(share["referenceId"].as_str().unwrap(), &temporary[..64]);
    for request in &requests {
        assert_auth(request);
        assert_ne!(request.method, "MKCOL");
        assert_ne!(request.method, "HEAD");
        assert_ne!(request.method, "DELETE");
    }

    let probe_folder = format!("{folder}/Team-abc1/Draft");
    let before = server.request_count();
    push_response(
        &queue,
        Response::ocs(
            &serde_json::json!({ "folder": probe_folder, "uploadToken": "SENTINEL" }).to_string(),
        ),
    );
    let error = client
        .send_attachment("abc1", "report.pdf", b"binary".to_vec())
        .await
        .unwrap_err();
    assert_eq!(error.category, ErrorCategory::ParseError);
    assert!(!error.uploaded());
    assert!(!format!("{error} {error:?}").contains("SENTINEL"));
    assert_eq!(server.request_count(), before + 1);

    push_response(&queue, folder_ocs("Other/Team-abc1/Draft"));
    let error = client
        .send_attachment("abc1", "report.pdf", b"binary".to_vec())
        .await
        .unwrap_err();
    assert_eq!(error.category, ErrorCategory::ParseError);
    assert_eq!(server.request_count(), before + 2);
    assert!(
        server.requests()[before..]
            .iter()
            .all(|request| request.method != "PUT")
    );

    push_response(&queue, folder_ocs(&probe_folder));
    push_response(&queue, Response::new(412));
    let before = server.request_count();
    let error = client
        .send_attachment("abc1", "report.pdf", b"binary".to_vec())
        .await
        .unwrap_err();
    assert_eq!(error.category, ErrorCategory::InvalidRequest);
    assert_eq!(error.http_status, Some(412));
    assert!(!error.uploaded());
    assert_eq!(server.request_count(), before + 2);
    assert_eq!(server.requests().last().unwrap().method, "PUT");
}

#[tokio::test]
async fn lost_put_response_is_ambiguous_and_never_replayed_or_shared() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, "/Talk", true, false);
    for reply in [
        Reply::Drop,
        Reply::immediate(Response::new(201).declared_length(100)),
        Reply::immediate(Response::new(204)),
        Reply::immediate(Response::new(500)),
        Reply::immediate(Response::new(504)),
    ] {
        push_response(&queue, Response::new(405));
        push_reply(&queue, reply);
        let error = client
            .send_attachment("room", "test.txt", vec![1])
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            SendAttachmentError::UploadOutcomeUnknown(_)
        ));
        assert!(!error.retryable && !error.uploaded());
    }
    let requests = server.requests();
    assert_eq!(
        requests
            .iter()
            .map(|r| r.method.as_str())
            .collect::<Vec<_>>(),
        ["MKCOL", "PUT"].repeat(5)
    );
}

#[tokio::test]
async fn validation_capability_policy_and_failures_stop_without_replay() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, "/Talk", true, false);
    let error = client
        .send_attachment("room", "folder/name", b"data".to_vec())
        .await
        .unwrap_err();
    assert_eq!(error.category, ErrorCategory::InvalidRequest);
    client
        .set_session(session(
            &server.base_url(),
            "alice",
            "/Talk/../Docs",
            true,
            false,
        ))
        .unwrap();
    let error = client
        .send_attachment("room", "test", b"data".to_vec())
        .await
        .unwrap_err();
    assert_eq!(error.category, ErrorCategory::InvalidRequest);
    client
        .set_session(session(&server.base_url(), "alice", "/Talk", false, false))
        .unwrap();
    let error = client
        .send_attachment("room", "test", b"data".to_vec())
        .await
        .unwrap_err();
    assert_eq!(error.category, ErrorCategory::UnsupportedFeature);
    assert_eq!(server.request_count(), 0);

    client.set_session(unloaded(&server.base_url())).unwrap();
    push_response(
        &queue,
        Response::ocs(r#"{"capabilities":{"spreed":{"config":{"attachments":{"folder":123}}}}}"#),
    );
    let error = client
        .send_attachment("room", "test", b"data".to_vec())
        .await
        .unwrap_err();
    assert_eq!(error.category, ErrorCategory::InvalidRequest);
    assert_eq!(server.request_count(), 1);
    assert!(
        server
            .requests()
            .iter()
            .all(|request| request.method != "MKCOL")
    );

    client
        .set_session(session(&server.base_url(), "alice", "/Talk", true, false))
        .unwrap();
    push_response(&queue, Response::new(405));
    push_response(&queue, Response::new(413));
    let error = client
        .send_attachment("room", "test", b"data".to_vec())
        .await
        .unwrap_err();
    assert!(!error.uploaded());
    assert_eq!(error.category, ErrorCategory::InvalidRequest);
    assert_eq!(error.http_status, Some(413));
    assert!(!error.retryable);
    assert_eq!(server.request_count(), 3);

    push_response(&queue, Response::new(405));
    push_response(&queue, Response::new(507));
    let error = client
        .send_attachment("room", "test", b"data".to_vec())
        .await
        .unwrap_err();
    assert_eq!(error.category, ErrorCategory::ServerError);
    assert_eq!(error.http_status, Some(507));
    assert!(!error.retryable);
    assert_eq!(server.request_count(), 5);

    push_response(&queue, Response::new(405));
    push_response(&queue, Response::new(412));
    push_response(&queue, Response::new(412));
    push_response(&queue, Response::new(412));
    let error = client
        .send_attachment("room", "test.txt", b"data".to_vec())
        .await
        .unwrap_err();
    assert_eq!(error.category, ErrorCategory::InvalidRequest);
    assert_eq!(error.http_status, Some(412));
    assert!(error.message.contains("already exists"));
    assert_eq!(server.request_count(), 9);
    assert!(
        server
            .requests()
            .iter()
            .all(|request| request.method != "POST")
    );

    let (server, queue) = TestServer::queued().await;
    let client = build_client(
        &server,
        session(
            &server.base_url(),
            "SENTINEL_USER",
            "/SENTINEL_FOLDER",
            true,
            false,
        ),
    );
    push_response(&queue, Response::new(405));
    push_response(&queue, Response::new(201));
    push_response(
        &queue,
        Response::ocs_failure(200, 403, "SENTINEL_SERVER_MESSAGE"),
    );
    let error = client
        .send_attachment(
            "SENTINEL_ROOM",
            "SENTINEL_FILE.bin",
            b"SENTINEL_BYTES".to_vec(),
        )
        .await
        .unwrap_err();
    assert!(error.uploaded());
    assert_eq!(error.category, ErrorCategory::ProtocolError);
    assert_eq!(error.ocs_status, Some(403));
    assert!(!error.retryable);
    assert!(error.message.contains("uploaded"));
    let rendered = format!("{error} {error:?} {error:#?}");
    assert!(rendered.contains("ApiError"));
    for sentinel in [
        "SENTINEL_USER",
        "SENTINEL_FOLDER",
        "SENTINEL_ROOM",
        "SENTINEL_FILE",
        "SENTINEL_BYTES",
        "SENTINEL_SERVER_MESSAGE",
    ] {
        assert!(!rendered.contains(sentinel));
    }
    assert_eq!(server.request_count(), 3);
    assert!(
        server
            .requests()
            .iter()
            .all(|request| request.method != "DELETE")
    );
}

#[tokio::test]
async fn settings_cache_policy_change_and_cancelled_put_stop_followups() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, "/Talk", true, false);
    push_response(&queue, Response::ocs("{}"));
    push_response(&queue, Response::new(201));
    push_response(&queue, Response::new(201));
    push_response(&queue, Response::ocs(r#"{"id":"1"}"#));
    client
        .set_user_setting("attachment_folder", "/Chat files")
        .await
        .unwrap();
    client
        .send_attachment("room", "test.txt", b"data".to_vec())
        .await
        .unwrap();
    let requests = server.requests();
    assert_eq!(requests.len(), 4);
    assert_eq!(
        requests[0].target,
        "/ocs/v2.php/apps/spreed/api/v1/settings/user?format=json"
    );
    assert_eq!(
        requests[1].target,
        "/remote.php/dav/files/alice/Chat%20files"
    );
    assert_eq!(
        requests[2].target,
        "/remote.php/dav/files/alice/Chat%20files/test.txt"
    );
    assert_eq!(requests[3].json()["path"], "/Chat files/test.txt");

    for (status, room_changed) in [(201, false), (401, false), (201, true), (401, true)] {
        let (server, queue) = TestServer::queued().await;
        let client = authenticated(&server, "/Talk", true, false);
        let (started_tx, started_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        push_response(&queue, Response::new(405));
        push_reply(
            &queue,
            Reply::Hold {
                response: Response::new(status),
                started: Some(started_tx),
                release: Some(release_rx),
                disconnected: Arc::new(AtomicBool::new(false)),
            },
        );
        push_response(&queue, Response::ocs("{}"));
        let authorized = AtomicBool::new(true);
        let mut future = Box::pin(client.send_attachment_while(
            "room",
            "test.txt",
            b"data".to_vec(),
            || authorized.load(Ordering::Acquire),
        ));
        tokio::select! {
            _ = &mut future => panic!("held PUT completed unexpectedly"),
            started = started_rx => started.expect("hold signal"),
        }
        if room_changed {
            authorized.store(false, Ordering::Release);
        } else {
            client
                .set_user_setting("attachment_folder", "/Other")
                .await
                .unwrap();
        }
        release_tx.send(()).unwrap();
        let error = future.await.unwrap_err();
        assert_eq!(error.uploaded(), status == 201);
        if status == 401 {
            assert_eq!(error.category, ErrorCategory::AuthenticationFailed);
        } else {
            assert_eq!(error.category, ErrorCategory::Cancelled);
            assert!(error.message.contains(if room_changed {
                "Conversation changed"
            } else {
                "Attachment policy changed"
            }));
        }
        assert_eq!(server.request_count(), if room_changed { 2 } else { 3 });
    }
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, "/Talk", true, false);
    let (started_tx, started_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    push_response(&queue, Response::new(405));
    push_reply(
        &queue,
        Reply::Hold {
            response: Response::new(201),
            started: Some(started_tx),
            release: Some(release_rx),
            disconnected: Arc::new(AtomicBool::new(false)),
        },
    );
    let mut future = Box::pin(client.send_attachment("room", "test.txt", b"data".to_vec()));
    tokio::select! {
        _ = &mut future => panic!("held PUT completed unexpectedly"),
        started = started_rx => started.expect("hold signal"),
    }
    client
        .set_session(session(&server.base_url(), "alice", "/Other", true, false))
        .unwrap();
    release_tx.send(()).unwrap();
    let error = future.await.unwrap_err();
    assert!(error.uploaded());
    assert_eq!(error.category, ErrorCategory::Cancelled);
    assert_eq!(server.request_count(), 2);
    assert!(
        server
            .requests()
            .iter()
            .all(|request| request.method != "POST")
    );

    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, "/Talk", true, false);
    let (started_tx, started_rx) = oneshot::channel();
    let disconnected = Arc::new(AtomicBool::new(false));
    push_response(&queue, Response::new(405));
    push_reply(
        &queue,
        Reply::hold(
            Response::new(201),
            Some(started_tx),
            Arc::clone(&disconnected),
        ),
    );
    let mut future = Box::pin(client.send_attachment("room", "test.txt", b"data".to_vec()));
    tokio::select! {
        _ = &mut future => panic!("held PUT completed unexpectedly"),
        started = started_rx => started.expect("hold signal"),
    }
    drop(future);
    tokio::time::timeout(Duration::from_secs(2), async {
        while !disconnected.load(Ordering::SeqCst) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("cancelled PUT connection closes");
    assert_eq!(server.request_count(), 2);
    assert!(
        server
            .requests()
            .iter()
            .all(|request| request.method != "POST")
    );

    let (server, queue) = TestServer::queued().await;
    let client = build_client(&server, unloaded(&server.base_url()));
    push_response(&queue, Response::text(401, "denied"));
    let error = client
        .send_attachment("room", "test.txt", b"data".to_vec())
        .await
        .unwrap_err();
    assert_eq!(error.category, ErrorCategory::AuthenticationFailed);
    assert_eq!(error.http_status, Some(401));
    assert_eq!(server.request_count(), 1);
}

#[tokio::test]
async fn zero_and_exact_16_mib_binary_bodies_are_preserved() {
    let (server, queue) = TestServer::queued().await;
    let client = authenticated(&server, "/Talk", true, false);
    push_response(&queue, Response::new(405));
    push_response(&queue, Response::new(201));
    push_response(&queue, Response::ocs(r#"{"id":"1"}"#));
    client
        .send_attachment("room", "empty.bin", Vec::new())
        .await
        .unwrap();
    assert!(server.requests()[1].body.is_empty());

    let bytes: Vec<u8> = (0..MAX_ATTACHMENT_BYTES)
        .map(|index| (index % 256) as u8)
        .collect();
    let expected = bytes.clone();
    push_response(&queue, Response::new(405));
    push_response(&queue, Response::new(201));
    push_response(&queue, Response::ocs(r#"{"id":"1"}"#));
    client
        .send_attachment("room", "max.bin", bytes)
        .await
        .unwrap();
    let requests = server.requests();
    assert_eq!(requests.len(), 6);
    assert_eq!(requests[4].body.len(), MAX_ATTACHMENT_BYTES);
    assert_eq!(requests[4].body, expected);
    assert_eq!(
        requests[4].header("content-type"),
        Some("application/octet-stream")
    );
    assert_eq!(requests[4].header("if-none-match"), Some("*"));
}
