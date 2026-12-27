mod support;

use std::io::Write;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use support::{Response, TestServer};
use talk_api::{AccountSession, Client, Credentials, Installation};

#[test]
fn ambient_proxy_is_ignored_for_loopback() {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let proxy_addr = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let hits = Arc::new(AtomicUsize::new(0));
    let stop_thread = Arc::clone(&stop);
    let hits_thread = Arc::clone(&hits);
    let thread = std::thread::spawn(move || {
        while !stop_thread.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    hits_thread.fetch_add(1, Ordering::SeqCst);
                    let _ = stream.write_all(
                        b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });

    // Run the child in a fresh test process so ambient proxy variables are set
    // without mutating this process's environment.
    let proxy = format!("http://{proxy_addr}");
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "proxy_child_request", "--ignored", "--nocapture"])
        .env("HTTP_PROXY", &proxy)
        .env("http_proxy", &proxy)
        .env("HTTPS_PROXY", &proxy)
        .env("https_proxy", &proxy)
        .env("ALL_PROXY", &proxy)
        .env("all_proxy", &proxy)
        .env_remove("NO_PROXY")
        .env_remove("no_proxy")
        .output()
        .expect("run proxy child test");
    stop.store(true, Ordering::SeqCst);
    thread.join().unwrap();

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "proxy child test failed: stdout={stdout} stderr={stderr}"
    );
    assert!(
        stdout.contains("1 passed"),
        "proxy child test did not run: stdout={stdout} stderr={stderr}"
    );
    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "loopback request must not use ambient proxy"
    );
}

#[tokio::test]
#[ignore = "run by ambient_proxy_is_ignored_for_loopback with isolated proxy settings"]
async fn proxy_child_request() {
    let server = TestServer::responses(vec![Response::ocs("[]")]).await;
    let base = server.base_url();
    let client = Client::new(Installation::parse(&base).unwrap()).unwrap();
    client
        .set_session(AccountSession::new(
            base,
            Credentials::new("alice", "secret"),
            "Alice",
            "alice",
        ))
        .unwrap();
    let list = tokio::time::timeout(
        Duration::from_secs(3),
        client.fetch_conversations(Default::default()),
    )
    .await
    .expect("client request completed before timeout")
    .unwrap();
    assert!(list.conversations.is_empty());
    assert_eq!(server.request_count(), 1);
}
