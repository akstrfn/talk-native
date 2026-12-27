#![cfg(target_os = "linux")]

//! Linux native-TLS hostname and trust-chain regression through the public
//! `talk_api::Client` against a disposable numeric-loopback HTTPS fixture.

use std::process::Command;
use std::time::Duration;

use talk_api::{
    AccountSession, ApiError, Client, Credentials, ErrorCategory, FetchConversations, Installation,
};

const FIXTURE_MARKER: &str = "https-fixture: ok";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

#[test]
fn linux_native_tls_trust_enforced() {
    let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/native/https_fixture.py");
    assert!(script.is_file(), "HTTPS fixture script missing");
    let executable = std::env::current_exe().expect("current test executable");
    let mut command = Command::new("python3");
    command.arg(&script).arg(executable);
    command.env_clear();
    for key in ["PATH", "TMPDIR", "LD_LIBRARY_PATH"] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    command.env("LANG", "C.UTF-8").env("LC_ALL", "C.UTF-8");
    let output = command.output().expect("run HTTPS fixture");
    assert!(output.status.success(), "HTTPS fixture failed");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.lines().any(|line| line.trim() == FIXTURE_MARKER),
        "HTTPS fixture did not report success"
    );
}

fn env_port(name: &str) -> u16 {
    let raw = std::env::var(name).unwrap_or_else(|_| panic!("missing {name}"));
    assert!(
        !raw.is_empty() && raw.bytes().all(|byte| byte.is_ascii_digit()),
        "invalid {name}"
    );
    let port: u16 = raw.parse().unwrap_or_else(|_| panic!("invalid {name}"));
    assert!(port != 0, "invalid {name}");
    port
}

fn fixture_client(base_url: &str) -> Client {
    let client = Client::new(Installation::parse(base_url).expect("fixture installation"))
        .expect("fixture client");
    client
        .set_session(AccountSession::new(
            base_url,
            Credentials::new("fixture-user", "fixture-pass"),
            "Fixture User",
            "fixture-user",
        ))
        .expect("fixture session");
    client
}

async fn push_trust(base: &str, trusted: bool) {
    use talk_api::{Capabilities, PushEvent, PushOrigin};
    let client = fixture_client(base);
    let mut caps = Capabilities::default();
    caps.push_websocket_endpoint = Some("/push".into());
    client
        .set_session(
            AccountSession::new(
                base,
                Credentials::new("fixture-user", "fixture-pass"),
                "Fixture User",
                "fixture-user",
            )
            .with_capabilities(caps),
        )
        .unwrap();
    let mut events = Vec::new();
    tokio::time::timeout(
        REQUEST_TIMEOUT,
        client.connect_push(PushOrigin::Account, |e| events.push(e)),
    )
    .await
    .expect("WSS timeout");
    if trusted {
        assert_eq!(events, [PushEvent::Connected, PushEvent::Disconnected])
    } else {
        assert_eq!(events, [PushEvent::Unavailable])
    }
}

async fn rejected_request(base_url: &str) -> ApiError {
    let client = fixture_client(base_url);
    tokio::time::timeout(
        REQUEST_TIMEOUT,
        client.fetch_conversations(FetchConversations::default()),
    )
    .await
    .expect("rejected request timed out")
    .expect_err("TLS trust failure must reject the request")
}

fn assert_rejected_error(error: ApiError) {
    assert_eq!(error.category, ErrorCategory::Network);
    assert_eq!(error.operation, "fetch_conversations");
    assert_eq!(error.http_status, None);
    assert_eq!(error.ocs_status, None);
    let rendered = format!("{error} {error:?}");
    assert!(!rendered.contains("127.0.0.1"));
    assert!(!rendered.contains("fixture"));
}

#[tokio::test]
#[ignore = "run by linux_native_tls_trust_enforced in an isolated child process"]
async fn native_tls_child() {
    let scenario = std::env::var("TALK_HTTPS_SCENARIO").expect("missing TALK_HTTPS_SCENARIO");
    let valid_port = env_port("TALK_HTTPS_VALID_PORT");
    let wrong_port = env_port("TALK_HTTPS_WRONG_SAN_PORT");
    let unknown_port = env_port("TALK_HTTPS_UNKNOWN_CA_PORT");
    let valid_url = format!("https://127.0.0.1:{valid_port}/nextcloud");
    let wrong_url = format!("https://127.0.0.1:{wrong_port}/nextcloud");
    let unknown_url = format!("https://127.0.0.1:{unknown_port}/nextcloud");
    match scenario.as_str() {
        "push-trusted" => {
            push_trust(&valid_url, true).await;
            push_trust(&wrong_url, false).await;
        }
        "push-unknown-ca" => push_trust(&unknown_url, false).await,
        "trusted" => {
            let client = fixture_client(&valid_url);
            let list = tokio::time::timeout(
                REQUEST_TIMEOUT,
                client.fetch_conversations(FetchConversations::default()),
            )
            .await
            .expect("trusted request timed out")
            .expect("trusted HTTPS GET failed");
            assert!(list.conversations.is_empty());
            assert!(!list.not_modified);
            assert_rejected_error(rejected_request(&wrong_url).await);
        }
        "unknown-ca" => {
            assert_rejected_error(rejected_request(&unknown_url).await);
        }
        _ => panic!("unknown HTTPS fixture scenario"),
    }
}
