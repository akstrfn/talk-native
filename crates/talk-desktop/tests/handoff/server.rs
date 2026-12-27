//! Synthetic loopback service for the desktop account-handoff acceptance test.
//!
//! All endpoints are local `127.0.0.1`, responses are synthetic, and no raw
//! credentials, request headers, or message bodies are logged.

use base64::prelude::{BASE64_STANDARD, Engine as _};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use crate::support::{RecordedRequest, Reply, Response, TestServer, query_value};
use tokio::sync::{mpsc, oneshot};

pub const ROOM_TOKEN: &str = "shared";
pub const ALICE_LOGIN: &str = "alice";
pub const BOB_LOGIN: &str = "bob";
pub const ALICE_USER: &str = "alice-user";
pub const BOB_USER: &str = "bob-user";
pub const ALICE_PASSWORD: &str = "synthetic-alpha-secret";
pub const BOB_PASSWORD: &str = "synthetic-bravo-secret";
pub const ALICE_ROTATED_PASSWORD: &str = "synthetic-alpha-rotated";
pub const ALICE_REJECTED_PASSWORD: &str = "synthetic-alpha-rejected";
pub const BOB_RETURN_PASSWORD: &str = "synthetic-bravo-returned";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Who {
    Alice,
    Bob,
}

impl Who {
    pub fn login(self) -> &'static str {
        match self {
            Self::Alice => ALICE_LOGIN,
            Self::Bob => BOB_LOGIN,
        }
    }

    pub fn user_id(self) -> &'static str {
        match self {
            Self::Alice => ALICE_USER,
            Self::Bob => BOB_USER,
        }
    }

    pub fn display(self) -> &'static str {
        match self {
            Self::Alice => "Alice Alpha",
            Self::Bob => "Bob Bravo",
        }
    }

    pub fn tag(self) -> &'static str {
        match self {
            Self::Alice => "ALPHA",
            Self::Bob => "BRAVO",
        }
    }

    pub fn room_name(self) -> &'static str {
        match self {
            Self::Alice => "Alpha Boundary",
            Self::Bob => "Bravo Boundary",
        }
    }

    pub fn other_name(self) -> &'static str {
        match self {
            Self::Alice => "Other Alpha",
            Self::Bob => "Other Bravo",
        }
    }

    pub fn other_id(self) -> &'static str {
        match self {
            Self::Alice => "other-alpha",
            Self::Bob => "other-bravo",
        }
    }

    pub fn body(self, id: &str) -> String {
        format!("{}-ONLY-{id}", self.tag())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Key {
    Caps(Who),
    Avatar(Who),
    Rooms(Who),
    History(Who),
    Poll(Who),
    Send(Who),
    Read(Who),
    Older(Who),
    LoginStart,
    LoginPoll,
}

#[derive(Debug)]
pub enum Event {
    Held { id: u64, key: Key },
}

enum Script {
    Immediate(Response),
    Hold(Response),
}

struct HeldRequest {
    release: Option<oneshot::Sender<()>>,
    disconnected: Arc<AtomicBool>,
}

struct RequestRecord {
    key: Key,
    who: Option<Who>,
    password: Option<String>,
    text: Option<String>,
}

pub struct Fixture {
    pub state: Arc<ServerState>,
    pub server: TestServer,
    pub events: mpsc::UnboundedReceiver<Event>,
    pub base: String,
}

impl Fixture {
    pub async fn start() -> Self {
        let (events_tx, events) = mpsc::unbounded_channel();
        let mut expected = HashMap::new();
        expected.insert(Who::Alice, ALICE_PASSWORD.to_owned());
        expected.insert(Who::Bob, BOB_PASSWORD.to_owned());
        let state = Arc::new(ServerState {
            base: Mutex::new(String::new()),
            queues: Mutex::new(HashMap::new()),
            requests: Mutex::new(Vec::new()),
            unexpected: Mutex::new(Vec::new()),
            events: events_tx,
            held: Mutex::new(HashMap::new()),
            next_hold: AtomicU64::new(0),
            login_approval: Mutex::new(None),
            expected: Mutex::new(expected),
        });
        let handler = Arc::clone(&state);
        let server = TestServer::start_with(move |request, _| handler.respond(request)).await;
        let base = server.base_url();
        *state.base.lock().expect("base url") = base.clone();
        Self {
            state,
            server,
            events,
            base,
        }
    }
}

pub struct ServerState {
    base: Mutex<String>,
    queues: Mutex<HashMap<Key, VecDeque<Script>>>,
    requests: Mutex<Vec<RequestRecord>>,
    unexpected: Mutex<Vec<String>>,
    events: mpsc::UnboundedSender<Event>,
    held: Mutex<HashMap<u64, HeldRequest>>,
    next_hold: AtomicU64,
    login_approval: Mutex<Option<(Who, String)>>,
    expected: Mutex<HashMap<Who, String>>,
}

impl ServerState {
    pub fn immediate(&self, key: Key, response: Response) {
        self.queues
            .lock()
            .expect("queues")
            .entry(key)
            .or_default()
            .push_back(Script::Immediate(response));
    }

    pub fn hold(&self, key: Key, response: Response) {
        self.queues
            .lock()
            .expect("queues")
            .entry(key)
            .or_default()
            .push_back(Script::Hold(response));
    }

    pub fn set_login_approval(&self, who: Who, password: &str) {
        *self.login_approval.lock().expect("login approval") = Some((who, password.to_owned()));
    }

    pub fn expect_password(&self, who: Who, password: &str) {
        self.expected
            .lock()
            .expect("expected passwords")
            .insert(who, password.to_owned());
    }

    pub fn hold_marker(&self) -> u64 {
        self.next_hold.load(Ordering::SeqCst)
    }

    pub fn release(&self, id: u64) -> bool {
        let Some(held) = self.held.lock().expect("held requests").remove(&id) else {
            return false;
        };
        held.release.is_some_and(|release| release.send(()).is_ok())
    }

    pub fn release_all_holds(&self) {
        let held: Vec<_> = self
            .held
            .lock()
            .expect("held requests")
            .drain()
            .map(|(_, held)| held)
            .collect();
        for held in held {
            if let Some(release) = held.release {
                let _ = release.send(());
            }
        }
    }

    pub fn hold_disconnected(&self, id: u64) -> Option<bool> {
        self.held
            .lock()
            .expect("held requests")
            .get(&id)
            .map(|held| held.disconnected.load(Ordering::SeqCst))
    }

    pub fn unexpected(&self) -> Vec<String> {
        self.unexpected.lock().expect("unexpected").clone()
    }

    pub fn total_requests(&self) -> usize {
        self.requests.lock().expect("requests").len()
    }

    pub fn request_count(&self, key: Key) -> usize {
        self.requests
            .lock()
            .expect("requests")
            .iter()
            .filter(|record| record.key == key)
            .count()
    }

    pub fn send_texts(&self, who: Who) -> Vec<String> {
        self.requests
            .lock()
            .expect("requests")
            .iter()
            .filter(|record| record.key == Key::Send(who))
            .filter_map(|record| record.text.clone())
            .collect()
    }

    pub fn password_uses_after(&self, start: usize, who: Who, password: &str) -> usize {
        self.requests
            .lock()
            .expect("requests")
            .iter()
            .skip(start)
            .filter(|record| record.who == Some(who))
            .filter(|record| record.password.as_deref() == Some(password))
            .count()
    }

    pub fn only_chat_account_after(&self, start: usize, who: Who) -> bool {
        self.requests
            .lock()
            .expect("requests")
            .iter()
            .skip(start)
            .filter(|record| record.who.is_some())
            .all(|record| record.who == Some(who))
    }

    pub fn chat_request_count_after(&self, start: usize) -> usize {
        self.requests
            .lock()
            .expect("requests")
            .iter()
            .skip(start)
            .filter(|record| record.who.is_some())
            .count()
    }

    pub fn chat_keys_after(&self, start: usize) -> Vec<Key> {
        self.requests
            .lock()
            .expect("requests")
            .iter()
            .skip(start)
            .filter(|record| record.who.is_some())
            .map(|record| record.key)
            .collect()
    }

    pub fn latest_password_matches(&self, who: Who, password: &str) -> bool {
        self.requests
            .lock()
            .expect("requests")
            .iter()
            .rev()
            .find(|record| record.who == Some(who))
            .is_some_and(|record| record.password.as_deref() == Some(password))
    }

    fn record(&self, record: RequestRecord) {
        self.requests.lock().expect("requests").push(record);
    }

    fn record_unexpected(&self, label: String) {
        self.unexpected.lock().expect("unexpected").push(label);
    }

    fn respond(&self, request: &RecordedRequest) -> Reply {
        let path = request.target.split('?').next().unwrap_or_default();
        if path == "/index.php/login/v2" {
            self.record(RequestRecord {
                key: Key::LoginStart,
                who: None,
                password: None,
                text: None,
            });
            return Reply::Immediate(login_start_response(&self.base.lock().expect("base")));
        }
        if path == "/poll" {
            self.record(RequestRecord {
                key: Key::LoginPoll,
                who: None,
                password: None,
                text: None,
            });
            return Reply::Immediate(
                self.login_approval
                    .lock()
                    .expect("login approval")
                    .as_ref()
                    .map(|(who, password)| {
                        Response::json(
                            200,
                            approval_json(&self.base.lock().expect("base"), *who, password),
                        )
                    })
                    .unwrap_or_else(|| Response::text(404, "")),
            );
        }

        let Some((login, password)) = basic_credentials(request.header("authorization")) else {
            self.record_unexpected("unauthenticated chat request".to_owned());
            return Reply::Immediate(Response::text(401, ""));
        };
        let who = match login.as_str() {
            ALICE_LOGIN => Who::Alice,
            BOB_LOGIN => Who::Bob,
            _ => {
                self.record_unexpected("unknown synthetic account".to_owned());
                return Reply::Immediate(Response::text(401, ""));
            }
        };
        if self
            .expected
            .lock()
            .expect("expected passwords")
            .get(&who)
            .is_none_or(|expected| expected != &password)
        {
            self.record_unexpected("credential mismatch".to_owned());
            return Reply::Immediate(Response::text(403, ""));
        }
        let Some(key) = route_key(request, path, who) else {
            self.record_unexpected("unexpected route".to_owned());
            return Reply::Immediate(Response::text(599, "unexpected synthetic request"));
        };
        let text = if matches!(key, Key::Send(_)) {
            request
                .json()
                .get("message")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
        } else {
            None
        };
        self.record(RequestRecord {
            key,
            who: Some(who),
            password: Some(password),
            text,
        });
        let script = self
            .queues
            .lock()
            .expect("queues")
            .get_mut(&key)
            .and_then(VecDeque::pop_front)
            .unwrap_or_else(|| default_script(key, who));
        match script {
            Script::Immediate(response) => Reply::Immediate(response),
            Script::Hold(response) => self.make_hold(key, response),
        }
    }

    fn make_hold(&self, key: Key, response: Response) -> Reply {
        let id = self.next_hold.fetch_add(1, Ordering::SeqCst) + 1;
        let (release, release_rx) = oneshot::channel();
        let disconnected = Arc::new(AtomicBool::new(false));
        self.held.lock().expect("held requests").insert(
            id,
            HeldRequest {
                release: Some(release),
                disconnected: Arc::clone(&disconnected),
            },
        );
        let _ = self.events.send(Event::Held { id, key });
        Reply::Hold {
            response,
            started: None,
            release: Some(release_rx),
            disconnected,
        }
    }
}

fn default_script(key: Key, who: Who) -> Script {
    match key {
        Key::Caps(_) => Script::Immediate(caps_response()),
        Key::Avatar(_) if who == Who::Bob => {
            use image::{ExtendedColorType, ImageEncoder, codecs::png::PngEncoder};
            let mut response = Response::new(200).header("Content-Type", "image/png");
            PngEncoder::new(&mut response.body)
                .write_image(&[44, 80, 120, 255], 1, 1, ExtendedColorType::Rgba8)
                .unwrap();
            Script::Immediate(response)
        }
        Key::Avatar(_) => Script::Immediate(Response::new(404)),
        Key::Rooms(_) => Script::Immediate(rooms_response(who)),
        Key::History(_) => Script::Immediate(history_response(who)),
        Key::Poll(_) => Script::Hold(Response::new(304)),
        Key::Read(_) => Script::Immediate(Response::new(204)),
        Key::Older(_) => Script::Immediate(Response::ocs("[]")),
        Key::Send(_) | Key::LoginStart | Key::LoginPoll => {
            Script::Immediate(Response::text(599, "unexpected synthetic request"))
        }
    }
}

fn route_key(request: &RecordedRequest, path: &str, who: Who) -> Option<Key> {
    if request.method == "GET" && path == format!("/index.php/avatar/{}/96", who.user_id()) {
        return Some(Key::Avatar(who));
    }
    if path == "/ocs/v2.php/cloud/capabilities" {
        return Some(Key::Caps(who));
    }
    if path == "/ocs/v2.php/apps/spreed/api/v4/room" {
        return Some(Key::Rooms(who));
    }
    let rest = path
        .strip_prefix("/ocs/v2.php/apps/spreed/api/v1/chat/")
        .unwrap_or("");
    if rest.is_empty() {
        return None;
    }
    if let Some(token) = rest.strip_suffix("/read") {
        return (token == ROOM_TOKEN).then_some(Key::Read(who));
    }
    if rest != ROOM_TOKEN {
        return None;
    }
    if request.method == "POST" {
        return Some(Key::Send(who));
    }
    if query_value(&request.target, "lookIntoFuture") == Some("1") {
        return Some(Key::Poll(who));
    }
    if query_value(&request.target, "limit") == Some("50") {
        return Some(Key::Older(who));
    }
    Some(Key::History(who))
}

fn basic_credentials(header: Option<&str>) -> Option<(String, String)> {
    let encoded = header?.strip_prefix("Basic ")?;
    let decoded = String::from_utf8(BASE64_STANDARD.decode(encoded).ok()?).ok()?;
    let (login, password) = decoded.split_once(':')?;
    Some((login.to_owned(), password.to_owned()))
}

fn message_json(who: Who, id: &str, own: bool, parent: bool) -> String {
    let (actor_id, actor_name) = if own {
        (who.user_id(), who.display())
    } else {
        (who.other_id(), who.other_name())
    };
    let parent_field = if parent {
        format!(
            r#","parent":{{"id":"101","message":"{}","actorType":"users","actorId":"{}","actorDisplayName":"{}","messageType":"comment","isReplyable":true,"timestamp":101,"token":"{ROOM_TOKEN}"}}"#,
            who.body("101"),
            who.other_id(),
            who.other_name()
        )
    } else {
        String::new()
    };
    format!(
        r#"{{"id":"{id}","message":"{}","actorType":"users","actorId":"{actor_id}","actorDisplayName":"{actor_name}","messageType":"comment","isReplyable":true,"timestamp":{id},"token":"{ROOM_TOKEN}"{parent_field}}}"#,
        who.body(id)
    )
}

pub fn caps_response() -> Response {
    Response::ocs(r#"{"capabilities":{"spreed":{"features":["silent-send"]}}}"#)
}

pub fn rooms_response(who: Who) -> Response {
    Response::ocs(&format!(
        r#"[{{"id":"{ROOM_TOKEN}","token":"{ROOM_TOKEN}","displayName":"{}","lastMessagePreview":"{}","roomType":1,"unreadMessages":0,"isSensitive":false,"participantType":"3","permissions":128,"lobbyState":"0","readOnly":0,"lastActivity":102,"isFavorite":false,"notificationLevel":0}}]"#,
        who.room_name(),
        who.body("102")
    ))
}

pub fn history_response(who: Who) -> Response {
    Response::ocs(&format!(
        "[{},{}]",
        message_json(who, "101", false, false),
        message_json(who, "102", true, true)
    ))
    .header("X-Chat-Last-Given", "102")
}

pub fn sent_response(who: Who, id: &str) -> Response {
    Response::ocs(&message_json(who, id, true, false))
}

fn login_start_response(base: &str) -> Response {
    Response::json(
        200,
        format!(
            r#"{{"login":"{base}/login/approve?flow=synthetic","poll":{{"endpoint":"{base}/poll","token":"poll-token-1"}}}}"#
        ),
    )
}

fn approval_json(base: &str, who: Who, password: &str) -> String {
    format!(
        r#"{{"server":"{base}","loginName":"{}","userId":"{}","displayName":"{}","appPassword":"{password}"}}"#,
        who.login(),
        who.user_id(),
        who.display()
    )
}
