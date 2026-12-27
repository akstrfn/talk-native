#![allow(dead_code)]

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use std::fmt;
use talk_api::{AccountSession, ApiError, Capabilities, Client, Credentials, Installation};

pub const AUTH: &str = "Basic YWxpY2U6c2VjcmV0";

pub fn session_with_features(server: &TestServer, features: &[&str]) -> AccountSession {
    let mut capabilities = Capabilities::default();
    for feature in features {
        capabilities.insert_feature(*feature);
    }
    AccountSession::new(
        server.base_url(),
        Credentials::new("alice", "secret"),
        "Alice",
        "alice",
    )
    .with_capabilities(capabilities)
}

pub async fn authenticated(server: &TestServer, features: &[&str]) -> Client {
    let client = Client::new(Installation::parse(&server.base_url()).unwrap()).unwrap();
    client
        .set_session(session_with_features(server, features))
        .unwrap();
    client
}

pub fn query_value<'a>(target: &'a str, key: &str) -> Option<&'a str> {
    let (_, query) = target.split_once('?')?;
    query.split('&').find_map(|pair| {
        let (candidate, value) = pair.split_once('=')?;
        (candidate == key).then_some(value)
    })
}

pub fn assert_debug_absent(label: &str, value: &impl fmt::Debug, sentinels: &[&str]) {
    let compact = format!("{value:?}");
    let pretty = format!("{value:#?}");
    for (rendered, style) in [(&compact, "compact"), (&pretty, "pretty")] {
        for sentinel in sentinels {
            assert!(
                !rendered.contains(sentinel),
                "{label} {style} Debug leaked a sentinel"
            );
        }
    }
}

pub fn assert_debug_contains(label: &str, value: &impl fmt::Debug, marker: &str) {
    let compact = format!("{value:?}");
    let pretty = format!("{value:#?}");
    assert!(
        compact.contains(marker),
        "{label} compact Debug lost an expected marker"
    );
    assert!(
        pretty.contains(marker),
        "{label} pretty Debug lost an expected marker"
    );
}

pub fn assert_debug_redacted(
    label: &str,
    value: &impl fmt::Debug,
    sentinels: &[&str],
    type_name: &str,
) {
    assert_debug_contains(label, value, type_name);
    assert_debug_contains(label, value, "<redacted>");
    assert_debug_absent(label, value, sentinels);
}

pub fn assert_error_redacted(label: &str, error: &ApiError, sentinels: &[&str]) {
    let display = error.to_string();
    for sentinel in sentinels {
        assert!(
            !display.contains(sentinel),
            "{label} display output leaked a sentinel"
        );
    }
    assert_debug_absent(label, error, sentinels);
    assert_debug_contains(label, error, "ApiError");
}

#[derive(Debug, Clone)]
pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub declared_length: Option<u64>,
    pub omit_length: bool,
}

impl Response {
    pub fn new(status: u16) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: Vec::new(),
            declared_length: None,
            omit_length: false,
        }
    }

    pub fn json(status: u16, body: impl Into<String>) -> Self {
        let mut response = Self::new(status);
        response
            .headers
            .push(("Content-Type".to_owned(), "application/json".to_owned()));
        response.body = body.into().into_bytes();
        response
    }

    pub fn ocs(data: &str) -> Self {
        Self::json(
            200,
            format!(
                "{{\"ocs\":{{\"meta\":{{\"status\":\"ok\",\"statuscode\":100,\"message\":\"OK\"}},\"data\":{data}}}}}"
            ),
        )
    }

    pub fn ocs_failure(http_status: u16, status_code: i32, message: &str) -> Self {
        Self::json(
            http_status,
            format!(
                "{{\"ocs\":{{\"meta\":{{\"status\":\"failure\",\"statuscode\":{status_code},\"message\":\"{message}\"}},\"data\":[]}}}}"
            ),
        )
    }

    pub fn text(status: u16, body: impl Into<String>) -> Self {
        let mut response = Self::new(status);
        response.body = body.into().into_bytes();
        response
    }

    pub fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    pub fn declared_length(mut self, length: u64) -> Self {
        self.declared_length = Some(length);
        self
    }

    pub fn omit_length(mut self) -> Self {
        self.omit_length = true;
        self
    }
}

pub enum Reply {
    Immediate(Response),
    Hold {
        response: Response,
        started: Option<oneshot::Sender<()>>,
        release: Option<oneshot::Receiver<()>>,
        disconnected: Arc<AtomicBool>,
    },
    HeadThenHold {
        status: u16,
        headers: Vec<(String, String)>,
        declared_length: u64,
        started: Option<oneshot::Sender<()>>,
        disconnected: Arc<AtomicBool>,
    },
    Drop,
}

impl Reply {
    pub fn immediate(response: Response) -> Self {
        Self::Immediate(response)
    }

    pub fn head_then_hold(
        status: u16,
        headers: Vec<(String, String)>,
        declared_length: u64,
        started: Option<oneshot::Sender<()>>,
        disconnected: Arc<AtomicBool>,
    ) -> Self {
        Self::HeadThenHold {
            status,
            headers,
            declared_length,
            started,
            disconnected,
        }
    }

    pub fn hold(
        response: Response,
        started: Option<oneshot::Sender<()>>,
        disconnected: Arc<AtomicBool>,
    ) -> Self {
        Self::Hold {
            response,
            started,
            release: None,
            disconnected,
        }
    }
}

#[derive(Debug, Clone)]
pub struct RecordedRequest {
    pub method: String,
    pub target: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl RecordedRequest {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(header, _)| header.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    pub fn body_text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    pub fn json(&self) -> serde_json::Value {
        serde_json::from_slice(&self.body).expect("request body is JSON")
    }
}

type Responder = Arc<dyn Fn(&RecordedRequest, usize) -> Reply + Send + Sync>;

pub type ReplyQueue = Arc<Mutex<VecDeque<Reply>>>;

pub fn push_response(queue: &ReplyQueue, response: Response) {
    queue.lock().unwrap().push_back(Reply::Immediate(response));
}

pub fn push_reply(queue: &ReplyQueue, reply: Reply) {
    queue.lock().unwrap().push_back(reply);
}

pub struct TestServer {
    pub addr: SocketAddr,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
    task: JoinHandle<()>,
}

impl TestServer {
    pub async fn queued() -> (Self, ReplyQueue) {
        let queue: ReplyQueue = Arc::new(Mutex::new(VecDeque::new()));
        (Self::from_queue(queue.clone()).await, queue)
    }

    pub async fn scripted(replies: Vec<Reply>) -> Self {
        Self::from_queue(Arc::new(Mutex::new(replies.into()))).await
    }

    async fn from_queue(queue: ReplyQueue) -> Self {
        Self::start_with(move |_, _| {
            queue
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Reply::Immediate(Response::new(599)))
        })
        .await
    }

    pub async fn responses(responses: Vec<Response>) -> Self {
        Self::scripted(responses.into_iter().map(Reply::Immediate).collect()).await
    }

    pub async fn start_with<F>(responder: F) -> Self
    where
        F: Fn(&RecordedRequest, usize) -> Reply + Send + Sync + 'static,
    {
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind loopback listener");
        let addr = listener.local_addr().expect("listener address");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let responder: Responder = Arc::new(responder);
        let task_requests = Arc::clone(&requests);
        let task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let requests = Arc::clone(&task_requests);
                let responder = Arc::clone(&responder);
                tokio::spawn(async move {
                    serve_connection(stream, requests, responder).await;
                });
            }
        });
        Self {
            addr,
            requests,
            task,
        }
    }

    pub fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.addr.port())
    }

    pub fn base_url_with_path(&self, path: &str) -> String {
        format!("{}/{}", self.base_url(), path.trim_matches('/'))
    }

    pub fn requests(&self) -> Vec<RecordedRequest> {
        self.requests.lock().unwrap().clone()
    }

    pub fn request_count(&self) -> usize {
        self.requests.lock().unwrap().len()
    }

    pub async fn wait_for_requests(&self, count: usize) {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
        while tokio::time::Instant::now() < deadline {
            if self.request_count() >= count {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        panic!(
            "expected at least {count} requests, got {}",
            self.request_count()
        );
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn serve_connection(
    mut stream: TcpStream,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
    responder: Responder,
) {
    let Some(request) = read_request(&mut stream).await else {
        return;
    };
    let index = {
        let mut recorded = requests.lock().unwrap();
        recorded.push(request.clone());
        recorded.len() - 1
    };
    match responder(&request, index) {
        Reply::Immediate(response) => {
            let _ = write_response(&mut stream, &response).await;
        }
        Reply::Drop => {
            drop(stream);
        }
        Reply::HeadThenHold {
            status,
            headers,
            declared_length,
            started,
            disconnected,
        } => {
            let mut head = format!("HTTP/1.1 {} {}\r\n", status, reason_phrase(status));
            for (name, value) in headers {
                head.push_str(&format!("{name}: {value}\r\n"));
            }
            head.push_str(&format!(
                "Content-Length: {declared_length}\r\nConnection: close\r\n\r\n"
            ));
            if stream.write_all(head.as_bytes()).await.is_ok() {
                if let Some(started) = started {
                    let _ = started.send(());
                }
                let mut buffer = [0u8; 64];
                loop {
                    match stream.read(&mut buffer).await {
                        Ok(0) | Err(_) => {
                            disconnected.store(true, Ordering::SeqCst);
                            break;
                        }
                        Ok(_) => continue,
                    }
                }
            }
        }
        Reply::Hold {
            response,
            started,
            release,
            disconnected,
        } => {
            if let Some(started) = started {
                let _ = started.send(());
            }
            let release = async move {
                match release {
                    Some(receiver) => {
                        let _ = receiver.await;
                    }
                    None => std::future::pending::<()>().await,
                }
            };
            tokio::pin!(release);
            let mut buffer = [0u8; 64];
            loop {
                tokio::select! {
                    _ = &mut release => {
                        let _ = write_response(&mut stream, &response).await;
                        break;
                    }
                    read = stream.read(&mut buffer) => {
                        match read {
                            Ok(0) | Err(_) => {
                                disconnected.store(true, Ordering::SeqCst);
                                break;
                            }
                            Ok(_) => continue,
                        }
                    }
                }
            }
        }
    }
}

pub async fn read_request(stream: &mut TcpStream) -> Option<RecordedRequest> {
    let mut data = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        if let Some(position) = data.windows(4).position(|window| window == b"\r\n\r\n") {
            break position + 4;
        }
        if data.len() > 64 * 1024 {
            return None;
        }
        match stream.read(&mut chunk).await {
            Ok(0) => return None,
            Ok(read) => data.extend_from_slice(&chunk[..read]),
            Err(_) => return None,
        }
    };

    let header_text = String::from_utf8_lossy(&data[..header_end - 4]);
    let mut lines = header_text.split("\r\n");
    let request_line = lines.next()?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next()?.to_owned();
    let target = parts.next()?.to_owned();
    let mut headers = Vec::new();
    for line in lines {
        let (name, value) = line.split_once(':')?;
        headers.push((name.trim().to_ascii_lowercase(), value.trim().to_owned()));
    }
    let content_length = headers
        .iter()
        .find(|(name, _)| name == "content-length")
        .and_then(|(_, value)| value.parse::<usize>().ok())
        .unwrap_or(0);
    // Synthetic fixture allowance for a 20 MiB avatar payload plus multipart framing.
    if content_length > 24 * 1024 * 1024 {
        return None;
    }
    let total = header_end + content_length;
    while data.len() < total {
        match stream.read(&mut chunk).await {
            Ok(0) => return None,
            Ok(read) => data.extend_from_slice(&chunk[..read]),
            Err(_) => return None,
        }
    }
    Some(RecordedRequest {
        method,
        target,
        headers,
        body: data[header_end..total].to_vec(),
    })
}

fn reason_phrase(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        302 => "Found",
        303 => "See Other",
        304 => "Not Modified",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        412 => "Precondition Failed",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        504 => "Gateway Timeout",
        _ => "Response",
    }
}

pub async fn write_response(stream: &mut TcpStream, response: &Response) -> std::io::Result<()> {
    let mut head = format!(
        "HTTP/1.1 {} {}\r\n",
        response.status,
        reason_phrase(response.status)
    );
    let mut has_length = false;
    let mut has_connection = false;
    for (name, value) in &response.headers {
        if name.eq_ignore_ascii_case("content-length") {
            has_length = true;
        }
        if name.eq_ignore_ascii_case("connection") {
            has_connection = true;
        }
        head.push_str(name);
        head.push_str(": ");
        head.push_str(value);
        head.push_str("\r\n");
    }
    let skip_body = response.status == 204 || response.status == 304;
    if !has_length && !skip_body && !response.omit_length {
        let length = response
            .declared_length
            .unwrap_or(response.body.len() as u64);
        head.push_str(&format!("Content-Length: {length}\r\n"));
    }
    if !has_connection {
        head.push_str("Connection: close\r\n");
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes()).await?;
    if !skip_body && !response.body.is_empty() {
        stream.write_all(&response.body).await?;
    }
    stream.shutdown().await
}
