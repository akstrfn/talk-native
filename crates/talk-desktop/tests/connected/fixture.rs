//! Synthetic Nextcloud Talk loopback fixture for the connected B2 scenario.
//!
//! Routes are bound to one numeric loopback listener started on the host-owned
//! runtime. Login Flow v2, capabilities, rooms, history, send and long poll
//! responses use fixed synthetic identities only. Held responses make the test
//! deterministic through oneshot latches; no wall-clock sleeps decide pass or
//! fail. Request bodies and credentials are never included in panic messages.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use image::{ExtendedColorType, ImageEncoder, codecs::png::PngEncoder};
use serde_json::{Value, json};
use tokio::runtime::Handle;
use tokio::sync::{mpsc, oneshot};

use super::support::{RecordedRequest, Reply, Response, TestServer};

pub const LOGIN_NAME: &str = "alice";
pub const DISPLAY_NAME: &str = "Alice";
pub const USER_ID: &str = "alice";
pub const APP_PASSWORD: &str = "synthetic-app-password";
pub const FLOW_TOKEN: &str = "synthetic-flow-token";

pub const ROOM_FAVOURITE: &str = "room-a";
pub const ROOM_B: &str = "room-b";
pub const ROOM_C: &str = "room-c";

pub const REPLY_TARGET: &str = "102";
pub const REPLY_TEXT: &str = "Reply ✓ 你好";
pub const INCOMING_TEXT: &str = "Incoming poll ✓";
pub const DRAFT_UTF8: &str = "Résumé — 你好 👋";

pub const ALPHA_SHORT: &str = "Alpha 101 short";
pub const ALPHA_LONG: &str = "Alpha 102 long line one.\nLine two wraps across several rendered lines because this synthetic paragraph is deliberately longer than the narrow message column.\nLine three keeps the block tall.\nLine four stays visible.\nLine five adds height.\nLine six adds more height.\nLine seven keeps the row tall.\nLine eight stays in view.\nLine nine extends the paragraph.\nLine ten makes this variable-height row clearly taller than its neighbours.";
pub const ALPHA_MEDIUM: &str = "Alpha 103 medium\nsecond line\nthird line\nfourth line";
pub const ALPHA_LAST: &str = "Alpha 105 tall\nline two\nline three\nline four\nline five\nline six\nline seven\nline eight\nline nine";
pub const BETA_101: &str = "Beta 101 coincident id";
pub const BETA_102: &str = "Beta 102 different room text\nsecond line\nthird line\nfourth line\nfifth line\nsixth line\nseventh line";
pub const BETA_103: &str = "Beta 103 other";
pub const INCOMING_BODY: &str = INCOMING_TEXT;

const ROUTE_LOGIN_START: &str = "/index.php/login/v2";
const ROUTE_LOGIN_POLL: &str = "/poll";
const ROUTE_CAPABILITIES: &str = "/ocs/v2.php/cloud/capabilities";
const ROUTE_ROOMS: &str = "/ocs/v2.php/apps/spreed/api/v4/room";
const ROUTE_CHAT_PREFIX: &str = "/ocs/v2.php/apps/spreed/api/v1/chat/";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PollStarted {
    pub room: &'static str,
    pub index: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FixtureEvent {
    LoginStart,
    LoginPoll,
    Capabilities,
    Rooms,
    HistoryA,
    HistoryB,
    Send,
    ReadMarker,
    Directory,
    Invite,
    Direct,
}

/// One held long poll retained by the fixture. The private release sender is
/// kept alive with the record so dropping the response future cannot complete
/// the hold by accident; the connection must actually be cancelled/closed.
pub struct HeldPollRecord {
    pub room: &'static str,
    pub index: u32,
    disconnected: Arc<AtomicBool>,
    _release_sender: Mutex<Option<oneshot::Sender<()>>>,
}

impl HeldPollRecord {
    fn new(
        room: &'static str,
        index: u32,
        disconnected: Arc<AtomicBool>,
        release_sender: Option<oneshot::Sender<()>>,
    ) -> Self {
        Self {
            room,
            index,
            disconnected,
            _release_sender: Mutex::new(release_sender),
        }
    }

    pub fn is_disconnected(&self) -> bool {
        self.disconnected.load(Ordering::SeqCst)
    }
}

pub struct FixtureLatches {
    pub initial_poll_started: oneshot::Receiver<()>,
    pub initial_poll_release: Option<oneshot::Sender<()>>,
    pub return_history_started: oneshot::Receiver<()>,
    pub return_history_release: Option<oneshot::Sender<()>>,
    pub poll_events: mpsc::UnboundedReceiver<PollStarted>,
    pub events: mpsc::UnboundedReceiver<FixtureEvent>,
}

type HeldSearch = (oneshot::Sender<Arc<AtomicBool>>, oneshot::Receiver<()>);

struct Routes {
    base: OnceLock<String>,
    held_poll_count_by_room: [AtomicU32; 3],
    held_records: Mutex<Vec<Arc<HeldPollRecord>>>,
    history_a_count: AtomicUsize,
    history_b_count: AtomicUsize,
    preview_attempts: AtomicUsize,
    large_failed: AtomicBool,
    send_count: AtomicUsize,
    initial_poll_started: Mutex<Option<oneshot::Sender<()>>>,
    initial_poll_release: Mutex<Option<oneshot::Receiver<()>>>,
    held_search: Mutex<Option<HeldSearch>>,
    return_history_started: Mutex<Option<oneshot::Sender<()>>>,
    return_history_release: Mutex<Option<oneshot::Receiver<()>>>,
    poll_events: mpsc::UnboundedSender<PollStarted>,
    events: mpsc::UnboundedSender<FixtureEvent>,
}

pub struct ConnectedFixture {
    server: TestServer,
    routes: Arc<Routes>,
}

impl ConnectedFixture {
    /// Starts the loopback listener on the host-supplied runtime. The runtime
    /// handle is only used to bind and spawn this synthetic fixture; no host
    /// profile, service or external address is touched.
    pub fn start(runtime: &Handle) -> (Arc<Self>, FixtureLatches) {
        let (initial_poll_started_tx, initial_poll_started) = oneshot::channel();
        let (initial_poll_release, initial_poll_release_rx) = oneshot::channel();
        let (return_history_started_tx, return_history_started) = oneshot::channel();
        let (return_history_release, return_history_release_rx) = oneshot::channel();
        let (poll_events_tx, poll_events) = mpsc::unbounded_channel();
        let (events_tx, events) = mpsc::unbounded_channel();

        let routes = Arc::new(Routes {
            base: OnceLock::new(),
            held_poll_count_by_room: [AtomicU32::new(0), AtomicU32::new(0), AtomicU32::new(0)],
            held_records: Mutex::new(Vec::new()),
            history_a_count: AtomicUsize::new(0),
            history_b_count: AtomicUsize::new(0),
            preview_attempts: AtomicUsize::new(0),
            large_failed: AtomicBool::new(false),
            send_count: AtomicUsize::new(0),
            initial_poll_started: Mutex::new(Some(initial_poll_started_tx)),
            initial_poll_release: Mutex::new(Some(initial_poll_release_rx)),
            held_search: Mutex::default(),
            return_history_started: Mutex::new(Some(return_history_started_tx)),
            return_history_release: Mutex::new(Some(return_history_release_rx)),
            poll_events: poll_events_tx,
            events: events_tx,
        });

        let route_routes = Arc::clone(&routes);
        let server = runtime.block_on(async move {
            TestServer::start_with(move |request, _index| route_routes.route(request)).await
        });
        let base = server.base_url();
        let _ = routes.base.set(base);

        let latches = FixtureLatches {
            initial_poll_started,
            initial_poll_release: Some(initial_poll_release),
            return_history_started,
            return_history_release: Some(return_history_release),
            poll_events,
            events,
        };
        (Arc::new(Self { server, routes }), latches)
    }

    pub fn base_url(&self) -> String {
        self.server.base_url()
    }

    pub fn requests(&self) -> Vec<RecordedRequest> {
        self.server.requests()
    }

    pub fn hold_next_search(&self) -> (oneshot::Receiver<Arc<AtomicBool>>, oneshot::Sender<()>) {
        let (start, started) = oneshot::channel();
        let (release, wait) = oneshot::channel();
        *self.routes.held_search.lock().unwrap() = Some((start, wait));
        (started, release)
    }

    pub fn request_count(&self) -> usize {
        self.server.request_count()
    }

    pub fn held_polls_for(&self, room: &str) -> u32 {
        let index = match room {
            ROOM_FAVOURITE => 0,
            ROOM_B => 1,
            ROOM_C => 2,
            _ => return 0,
        };
        self.routes.held_poll_count_by_room[index].load(Ordering::SeqCst)
    }

    pub fn send_requests(&self) -> usize {
        self.routes.send_count.load(Ordering::SeqCst)
    }

    pub fn held_poll(&self, room: &str, index: u32) -> Option<Arc<HeldPollRecord>> {
        let records = self.routes.held_records.lock().expect("held poll records");
        records
            .iter()
            .find(|record| record.room == room && record.index == index)
            .cloned()
    }

    /// Wait up to `timeout` for the server to observe the client closing this
    /// exact held response. Uses yields, not sleeps; the caller retains the
    /// record (and its release sender) for the duration.
    pub fn wait_for_disconnect(&self, record: &HeldPollRecord, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if record.is_disconnected() {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::yield_now();
        }
    }
}

pub const ROOM_COLOR: [u8; 4] = [245, 50, 192, 255];
pub const BOB_COLOR: [u8; 4] = [20, 140, 123, 255];
pub const CAROL_COLOR: [u8; 4] = [190, 43, 74, 255];
pub const SHARED_COLOR: [u8; 4] = [140, 27, 247, 255];
pub const FILE_COLOR: [u8; 4] = [250, 192, 37, 255];

fn picture(color: [u8; 4]) -> Reply {
    let mut response = Response::new(200).header("Content-Type", "image/png");
    PngEncoder::new(&mut response.body)
        .write_image(&color.repeat(64), 8, 8, ExtendedColorType::Rgba8)
        .unwrap();
    Reply::immediate(response)
}

impl Routes {
    fn base(&self) -> &str {
        self.base.get().expect("fixture base URL initialized")
    }

    fn emit(&self, event: FixtureEvent) {
        let _ = self.events.send(event);
    }

    fn route(&self, request: &RecordedRequest) -> Reply {
        let path = path_of(&request.target);
        match (request.method.as_str(), path) {
            ("POST", ROUTE_LOGIN_START) => {
                self.emit(FixtureEvent::LoginStart);
                Reply::immediate(login_start_response(self.base()))
            }
            ("POST", ROUTE_LOGIN_POLL) => {
                self.emit(FixtureEvent::LoginPoll);
                Reply::immediate(login_poll_response(self.base()))
            }
            ("GET", ROUTE_CAPABILITIES) => {
                self.emit(FixtureEvent::Capabilities);
                Reply::immediate(capabilities_response())
            }
            ("GET", "/ocs/v2.php/search/providers/talk-message/search")
                if query_value(&request.target, "term") == Some("neighbours") =>
            {
                let hit = |id| {
                    json!({"title":"Bob", "subline":"Our neighbours",
                    "attributes":{"conversation":ROOM_FAVOURITE,"messageId":id}})
                };
                let response =
                    Response::ocs(&json!({"entries":[hit(102),hit(84),hit(84)]}).to_string());
                if let Some((started, release)) = self.held_search.lock().unwrap().take() {
                    let disconnected = Arc::default();
                    let _ = started.send(Arc::clone(&disconnected));
                    return Reply::Hold {
                        response,
                        started: None,
                        release: Some(release),
                        disconnected,
                    };
                }
                Reply::immediate(response)
            }
            ("GET", "/ocs/v2.php/apps/spreed/api/v1/room/room-a/avatar") => picture(ROOM_COLOR),
            ("GET", "/index.php/avatar/bob/96") => picture(BOB_COLOR),
            ("GET", "/index.php/avatar/carol/96") => picture(CAROL_COLOR),
            ("GET", "/index.php/core/preview")
                if matches!(
                    query_value(&request.target, "fileId"),
                    Some("73" | "74" | "76" | "77" | "125")
                ) && query_value(&request.target, "x") == Some("2048")
                    && query_value(&request.target, "y") == Some("2048") =>
            {
                if query_value(&request.target, "fileId") == Some("76")
                    && !self.large_failed.swap(true, Ordering::Relaxed)
                {
                    return Reply::immediate(Response::new(503));
                }
                let color = if query_value(&request.target, "fileId") == Some("73") {
                    FILE_COLOR
                } else {
                    SHARED_COLOR
                };
                let mut response = Response::new(200).header("Content-Type", "image/png");
                PngEncoder::new(&mut response.body)
                    .write_image(
                        &color.repeat(1200 * 600),
                        1200,
                        600,
                        ExtendedColorType::Rgba8,
                    )
                    .unwrap();
                Reply::immediate(response)
            }
            ("GET", "/index.php/core/preview")
                if query_value(&request.target, "fileId") == Some("73") =>
            {
                if self.preview_attempts.fetch_add(1, Ordering::Relaxed) == 0 {
                    Reply::immediate(Response::new(503))
                } else {
                    picture(FILE_COLOR)
                }
            }
            ("GET", "/index.php/core/preview")
                if matches!(
                    query_value(&request.target, "fileId"),
                    Some("74" | "76" | "77" | "125")
                ) =>
            {
                picture(SHARED_COLOR)
            }
            ("POST", "/ocs/v2.php/apps/spreed/api/v1/chat/room-b/schedule") => {
                let body: Value = serde_json::from_slice(&request.body).unwrap();
                Reply::immediate(Response::ocs(&json!({
                    "id":"333", "actorId": USER_ID, "sendAt":body["sendAt"], "silent":body["silent"]
                }).to_string()))
            }
            ("GET", "/ocs/v2.php/apps/spreed/api/v1/chat/subscribed-threads")
            | ("GET", "/ocs/v2.php/apps/spreed/api/v1/chat/room-b/threads/recent") => {
                let row = |room, title| {
                    json!({"thread": {
                        "roomToken":room, "id":80, "title":title, "numReplies":2
                    }})
                };
                Reply::immediate(Response::ocs(
                    &json!([
                        row(ROOM_FAVOURITE, "Discussion A"),
                        row(ROOM_B, "Discussion B"),
                        row("missing", "Hidden thread")
                    ])
                    .to_string(),
                ))
            }
            ("GET", "/ocs/v2.php/apps/spreed/api/v1/chat/room-a")
                if query_value(&request.target, "threadId") == Some("80") =>
            {
                assert_eq!(query_value(&request.target, "noStatusUpdate"), Some("1"));
                let mut reply = alpha_message("81", "Thread reply");
                reply["threadId"] = json!(80);
                let mut unrelated = alpha_message("82", "Wrong thread");
                unrelated["threadId"] = json!(79);
                Reply::immediate(Response::ocs(
                    &json!([
                        alpha_message("80", "Subject"),
                        reply,
                        unrelated,
                        beta_message("80", "Wrong room")
                    ])
                    .to_string(),
                ))
            }
            ("GET", "/ocs/v2.php/apps/spreed/api/v1/chat/room-a/share/overview") => {
                Reply::immediate(Response::ocs("{}"))
            }
            ("GET", "/ocs/v2.php/apps/spreed/api/v1/chat/room-b/share/overview") => {
                assert_eq!(query_value(&request.target, "limit"), Some("4"));
                Reply::immediate(Response::ocs(&json!({
                    "file": [beta_file("87", "100", "100.pdf", "application/pdf"), alpha_message("1", "Wrong room")],
                    "media": [beta_file("103", "73", "photo.png", "image/png")],
                    "audio": [beta_file("60", "90", "sample.ogg", "audio/ogg")]
                }).to_string()))
            }
            ("GET", "/ocs/v2.php/apps/spreed/api/v1/chat/room-b/share")
                if query_value(&request.target, "objectType") == Some("audio") =>
            {
                Reply::immediate(Response::ocs(
                    &json!({
                        "60": beta_file("60", "90", "sample.ogg", "audio/ogg")
                    })
                    .to_string(),
                ))
            }
            ("GET", "/ocs/v2.php/apps/spreed/api/v1/chat/room-b/share")
                if query_value(&request.target, "objectType") == Some("file") =>
            {
                if query_value(&request.target, "lastKnownMessageId") == Some("87") {
                    return Reply::immediate(Response::ocs(
                        &json!({
                            "52": beta_file("52", "99", "minutes.pdf", "application/pdf")
                        })
                        .to_string(),
                    ));
                }
                let mut album = beta_message("87", "Album");
                for id in 100..125 {
                    album["messageParameters"][format!("file{id}")] = json!({
                        "type": "file", "id": id, "name": format!("{id}.pdf"), "mimetype": "application/pdf"
                    });
                }
                album["messageParameters"]["file125"] = json!({
                    "type": "file", "id": 125, "name": "last.png", "mimetype": "image/png"
                });
                Reply::immediate(
                    Response::ocs(&json!({"87": album}).to_string())
                        .header("X-Chat-Last-Given", "87"),
                )
            }
            ("GET", "/ocs/v2.php/apps/spreed/api/v1/chat/room-b/share")
                if query_value(&request.target, "objectType") == Some("media") =>
            {
                let mut photo = beta_file("99", "74", "older.png", "image/png");
                if query_value(&request.target, "lastKnownMessageId") == Some("98") {
                    photo["id"] = json!(88);
                    photo["messageParameters"]["file1"]["name"] = json!("earlier.png");
                    photo["messageParameters"]["file1"]["id"] = json!("76");
                    let mut deleted = photo.clone();
                    deleted["id"] = json!(98);
                    return Reply::immediate(
                        Response::ocs(&json!({"98":deleted,"88":photo}).to_string())
                            .header("X-Chat-Last-Given", "98"),
                    );
                }
                let mut withdrawn = photo.clone();
                withdrawn["id"] = json!(98);
                withdrawn["messageParameters"]["file1"]["id"] = json!("75");
                photo["message"] = json!("{file1} {file2}");
                photo["messageParameters"]["file2"] = json!({
                    "type": "file", "id": "77", "name": "second.png", "mimetype": "image/png"
                });
                // Ambiguous IDs on the same row must not hide a different, valid photo.
                for key in ["file3", "file4"] {
                    photo["messageParameters"][key] = json!({
                        "type": "file", "id": "78", "name": "ambiguous.png", "mimetype": "image/png"
                    });
                }
                let mut stale = beta_message("101", "{file}");
                stale["messageParameters"] = json!({
                    "file": {"type": "file", "id": "79", "name": "removed.pdf", "mimetype": "application/pdf"}
                });
                let mut tombstone = beta_message("98", "");
                tombstone["deleted"] = json!(true);
                Reply::immediate(
                    Response::ocs(&json!([withdrawn, tombstone, stale, photo]).to_string())
                        .header("X-Chat-Last-Given", "98"),
                )
            }
            ("GET", "/ocs/v2.php/core/autocomplete/get") => {
                self.emit(FixtureEvent::Directory);
                Reply::immediate(Response::ocs(
                    r#"[{"label":"Ana Bell","source":"users","id":"u.51"},{"label":"Ana Bell","source":"users","id":"u.63"}]"#,
                ))
            }
            ("GET", "/ocs/v2.php/apps/spreed/api/v4/room/room-a/participants") => {
                Reply::immediate(Response::ocs(
                    r#"[{"attendeeId":17,"actorType":"users","actorId":"bob","displayName":"Bob","participantType":3,"status":"online"}]"#,
                ))
            }
            ("POST", "/ocs/v2.php/apps/spreed/api/v4/room/room-b/participants") => {
                self.emit(FixtureEvent::Invite);
                Reply::immediate(Response::ocs("{}"))
            }
            ("POST", ROUTE_ROOMS) => {
                self.emit(FixtureEvent::Direct);
                Reply::immediate(Response::ocs(
                    &room_value(ROOM_FAVOURITE, "Alpha", 1700000100, true, "105").to_string(),
                ))
            }
            ("GET", ROUTE_ROOMS) => {
                self.emit(FixtureEvent::Rooms);
                Reply::immediate(rooms_response())
            }
            ("GET", path) if path.starts_with(ROUTE_ROOMS) => {
                // Room detail is an optional supporting call; answer with the
                // same synthetic snapshot for a known token.
                let token = path.trim_start_matches(ROUTE_ROOMS).trim_start_matches('/');
                match token {
                    ROOM_FAVOURITE => Reply::immediate(Response::ocs(
                        &room_value(ROOM_FAVOURITE, "Alpha", 1700000100, true, "105").to_string(),
                    )),
                    ROOM_B => Reply::immediate(Response::ocs(
                        &room_value(ROOM_B, "Beta", 1700000200, false, "103").to_string(),
                    )),
                    ROOM_C => Reply::immediate(Response::ocs(
                        &room_value(ROOM_C, "Gamma", 1700000300, false, "0").to_string(),
                    )),
                    _ => Reply::immediate(Response::new(404)),
                }
            }
            ("GET", "/ocs/v2.php/apps/spreed/api/v1/chat/room-a/84/context") => {
                let original = message_object(
                    ROOM_FAVOURITE,
                    "83",
                    1_699_989_900,
                    "alice",
                    "Alice",
                    "Who is moving in?",
                    None,
                );
                let older = message_object(
                    ROOM_FAVOURITE,
                    "84",
                    1_699_990_000,
                    "bob",
                    "Bob",
                    "Our neighbours https://example.test/older",
                    Some(("83", "Alice", "Who is moving in?")),
                );
                Reply::immediate(Response::ocs(&json!([original, older]).to_string()))
            }
            ("GET", path) if path.starts_with(ROUTE_CHAT_PREFIX) => {
                let token = path.trim_start_matches(ROUTE_CHAT_PREFIX);
                let looking_into_future =
                    query_value(&request.target, "lookIntoFuture") == Some("1");
                match token {
                    ROOM_FAVOURITE => {
                        if looking_into_future {
                            self.hold_poll(ROOM_FAVOURITE, self.initial_poll_response())
                        } else {
                            self.emit(FixtureEvent::HistoryA);
                            self.history_a()
                        }
                    }
                    ROOM_B => {
                        if !looking_into_future
                            && query_value(&request.target, "lastKnownMessageId") == Some("99")
                        {
                            return Reply::immediate(Response::new(304));
                        }
                        if !looking_into_future
                            && query_value(&request.target, "lastKnownMessageId") == Some("103")
                        {
                            return Reply::immediate(
                                Response::ocs(
                                    &json!([beta_message("99", "Older text")]).to_string(),
                                )
                                .header("X-Chat-Last-Given", "99"),
                            );
                        }
                        if looking_into_future {
                            self.hold_poll(ROOM_B, Response::new(304))
                        } else {
                            if query_value(&request.target, "noStatusUpdate") == Some("1") {
                                return Reply::immediate(beta_history_response());
                            }
                            self.emit(FixtureEvent::HistoryB);
                            self.history_b()
                        }
                    }
                    ROOM_C => {
                        if looking_into_future {
                            self.hold_poll(ROOM_C, Response::new(304))
                        } else {
                            Reply::immediate(empty_page_response("0"))
                        }
                    }
                    _ => Reply::immediate(Response::new(404)),
                }
            }
            ("POST", path) if path == format!("{ROUTE_CHAT_PREFIX}{ROOM_FAVOURITE}") => {
                self.emit(FixtureEvent::Send);
                self.send_reply(request)
            }
            ("POST", path) if path == format!("{ROUTE_CHAT_PREFIX}{ROOM_FAVOURITE}/read") => {
                // A write marker is never expected in this scenario. Return a
                // valid empty success so any buggy request is recorded and
                // asserted against rather than causing a hang.
                self.emit(FixtureEvent::ReadMarker);
                Reply::immediate(Response::new(204))
            }
            _ => Reply::immediate(Response::new(404)),
        }
    }

    fn history_a(&self) -> Reply {
        let count = self.history_a_count.fetch_add(1, Ordering::SeqCst);
        if count == 0 {
            return Reply::immediate(alpha_initial_history_response());
        }
        if count == 1 {
            let started = self
                .return_history_started
                .lock()
                .expect("return history started latch")
                .take();
            let release = self
                .return_history_release
                .lock()
                .expect("return history release latch")
                .take();
            return Reply::Hold {
                response: alpha_return_history_response(),
                started,
                release,
                disconnected: Arc::new(AtomicBool::new(false)),
            };
        }
        Reply::immediate(
            Response::new(304)
                .header("X-Chat-Last-Given", "107")
                .header("X-Chat-Last-Common-Read", "104"),
        )
    }

    fn history_b(&self) -> Reply {
        let count = self.history_b_count.fetch_add(1, Ordering::SeqCst);
        if count == 0 {
            return Reply::immediate(beta_history_response());
        }
        Reply::immediate(
            Response::new(304)
                .header("X-Chat-Last-Given", "103")
                .header("X-Chat-Last-Common-Read", "0"),
        )
    }

    fn hold_poll(&self, room: &'static str, response: Response) -> Reply {
        let slot = match room {
            ROOM_FAVOURITE => 0,
            ROOM_B => 1,
            _ => 2,
        };
        let index = self.held_poll_count_by_room[slot].fetch_add(1, Ordering::SeqCst) + 1;
        let (started, release, keep_alive) = if room == ROOM_FAVOURITE && index == 1 {
            let started = self
                .initial_poll_started
                .lock()
                .expect("initial poll started latch")
                .take();
            let release = self
                .initial_poll_release
                .lock()
                .expect("initial poll release latch")
                .take();
            (started, release, None)
        } else {
            // Keep the sender alive until the client disconnects.
            let (sender, receiver) = oneshot::channel();
            (None, Some(receiver), Some(sender))
        };
        let disconnected = Arc::new(AtomicBool::new(false));
        let record = HeldPollRecord::new(room, index, Arc::clone(&disconnected), keep_alive);
        self.held_records
            .lock()
            .expect("held poll records")
            .push(Arc::new(record));
        // The receiver immediately looks up this exact record.
        let _ = self.poll_events.send(PollStarted { room, index });
        Reply::Hold {
            response,
            started,
            release,
            disconnected,
        }
    }

    fn initial_poll_response(&self) -> Response {
        // The first long poll echoes the already-acknowledged reply (106) and
        // adds one incoming message (107). Both must be reconciled once.
        Response::ocs(&json!([reply_ack_message(REPLY_TEXT), incoming_message(),]).to_string())
            .header("X-Chat-Last-Given", "107")
            .header("X-Chat-Last-Common-Read", "104")
    }

    fn send_reply(&self, request: &RecordedRequest) -> Reply {
        let count = self.send_count.fetch_add(1, Ordering::SeqCst);
        if count != 0 {
            return Reply::immediate(Response::ocs_failure(
                409,
                409,
                "Synthetic fixture accepts one write",
            ));
        }
        let Ok(body) = serde_json::from_slice::<Value>(&request.body) else {
            return Reply::immediate(Response::new(400));
        };
        let Some(text) = body.get("message").and_then(Value::as_str) else {
            return Reply::immediate(Response::new(400));
        };
        let reply_to = body.get("replyTo").and_then(Value::as_str);
        if reply_to.is_some_and(|id| id != REPLY_TARGET) {
            return Reply::immediate(Response::new(400));
        }
        Reply::immediate(Response::ocs(&reply_ack_message(text).to_string()))
    }
}

fn path_of(target: &str) -> &str {
    target.split('?').next().unwrap_or(target)
}

pub fn request_path(target: &str) -> &str {
    path_of(target)
}

pub use super::support::query_value;

fn login_start_response(base: &str) -> Response {
    Response::json(
        200,
        json!({
            "login": format!("{base}/login/flow/1"),
            "poll": {
                "endpoint": format!("{base}/poll"),
                "token": FLOW_TOKEN,
            }
        })
        .to_string(),
    )
}

fn login_poll_response(base: &str) -> Response {
    Response::json(
        200,
        json!({
            "server": base,
            "loginName": LOGIN_NAME,
            "userId": USER_ID,
            "displayName": DISPLAY_NAME,
            "appPassword": APP_PASSWORD,
        })
        .to_string(),
    )
}

fn capabilities_response() -> Response {
    Response::ocs(
        &json!({
            "capabilities": {
                "spreed": {
                    "features": [
                        "chat-v2",
                        "conversation-v4",
                        "avatar",
                        "chat-permission",
                        "chat-read-marker",
                        "chat-read-status",
                        "favorites",
                        "chat-reference-id",
                        "rich-object-list-media",
                        "silent-send",
                        "scheduled-messages",
                        "threads",
                    ],
                    "config": {
                        "conversations": {"can-create": true},
                        "chat": {
                            "max-length": 4096,
                            "read-privacy": 0,
                            "typing-privacy": true,
                        }
                    }
                }
            }
        })
        .to_string(),
    )
}

fn room_value(
    token: &str,
    display_name: &str,
    activity: i64,
    favourite: bool,
    last_message_id: &str,
) -> Value {
    let last = if last_message_id == "0" {
        None
    } else {
        Some(message_object(
            token,
            last_message_id,
            activity,
            "bob",
            "Bob",
            if token == ROOM_B {
                BETA_103
            } else {
                ALPHA_LAST
            },
            None,
        ))
    };
    let mut room = json!({
        "id": token,
        "token": token,
        "displayName": display_name,
        "description": "Synthetic room",
        "unreadMessages": 0,
        "unreadMention": false,
        "lastActivity": activity,
        "hasCall": false,
        "isFavorite": favourite,
        "isArchived": false,
        "isSensitive": false,
        "notificationLevel": 0,
        "readOnly": 0,
        "listableScope": 3,
        "canLeaveConversation": true,
        "isPublic": false,
        "participantType": "3",
        "permissions": 128,
        "lobbyState": "0",
        "messageExpiration": 0,
        "lastReadMessage": last_message_id,
        "lastCommonReadMessage": if token == ROOM_FAVOURITE { "104" } else { "0" },
        "canStartCall": false,
    });
    if token == ROOM_B {
        room["type"] = json!(2);
        room["participantType"] = json!("2");
    }
    if favourite {
        room["type"] = json!(1);
        room["status"] = json!("online");
        room["statusMessage"] = json!("At the desk");
    }
    if let Some(last) = last {
        room["lastMessage"] = last;
    }
    room
}

fn rooms_response() -> Response {
    // Deliberately unsorted server order: the generated UI must put the only
    // favourite first even though room-c has the latest activity.
    Response::ocs(
        &json!([
            room_value(ROOM_B, "Beta", 1700000200, false, "103"),
            room_value(ROOM_C, "Gamma", 1700000300, false, "0"),
            room_value(ROOM_FAVOURITE, "Alpha", 1700000100, true, "105"),
        ])
        .to_string(),
    )
}

fn message_object(
    token: &str,
    id: &str,
    timestamp: i64,
    actor_id: &str,
    actor_name: &str,
    text: &str,
    parent: Option<(&str, &str, &str)>,
) -> Value {
    let mut object = json!({
        "id": id,
        "timestamp": timestamp,
        "actorType": "users",
        "actorId": actor_id,
        "actorDisplayName": actor_name,
        "message": text,
        "messageType": "comment",
        "isReplyable": true,
        "token": token,
        "conversationToken": token,
    });
    if let Some((parent_id, parent_author, parent_text)) = parent {
        object["parent"] = json!({
            "id": parent_id,
            "timestamp": 1700000102,
            "actorType": "users",
            "actorId": "bob",
            "actorDisplayName": parent_author,
            "message": parent_text,
            "messageType": "comment",
            "isReplyable": true,
            "token": token,
            "conversationToken": token,
        });
    }
    object
}

fn alpha_message(id: &str, text: &str) -> Value {
    let timestamp = id.parse::<i64>().unwrap_or(1700000100);
    // Keep an author avatar visible at the tail with taller platform
    // fonts. The first group's header may scroll entirely out of view.
    let timestamp = if id == "105" {
        timestamp + 360
    } else {
        timestamp
    };
    message_object(ROOM_FAVOURITE, id, timestamp, "bob", "Bob", text, None)
}

fn beta_message(id: &str, text: &str) -> Value {
    let timestamp = id.parse::<i64>().unwrap_or(1700000100);
    // Three separate visible message groups from one author.
    message_object(ROOM_B, id, timestamp * 360, "carol", "Carol", text, None)
}

fn beta_file(id: &str, file: &str, name: &str, mime: &str) -> Value {
    let mut row = beta_message(id, "{file1}");
    row["messageParameters"] = json!({"file1": {
        "type": "file", "id": file, "name": name, "mimetype": mime
    }});
    row
}

fn reply_ack_message(text: &str) -> Value {
    message_object(
        ROOM_FAVOURITE,
        "106",
        1700000106,
        USER_ID,
        DISPLAY_NAME,
        text,
        Some((REPLY_TARGET, "Bob", ALPHA_LONG)),
    )
}

fn incoming_message() -> Value {
    message_object(
        ROOM_FAVOURITE,
        "107",
        1700000107,
        "bob",
        "Bob",
        INCOMING_BODY,
        None,
    )
}

fn alpha_initial_history_response() -> Response {
    let messages = vec![
        alpha_message("101", ALPHA_SHORT),
        alpha_message("102", ALPHA_LONG),
        alpha_message("103", ALPHA_MEDIUM),
        alpha_message("104", "Alpha 104 short"),
        alpha_message("105", ALPHA_LAST),
    ];
    Response::ocs(&json!(messages).to_string())
        .header("X-Chat-Last-Given", "105")
        .header("X-Chat-Last-Common-Read", "104")
}

fn alpha_return_history_response() -> Response {
    // Identical to the warm tail after the reply acknowledgement and poll
    // batch: the authoritative refresh must therefore publish no changes.
    let messages = vec![
        alpha_message("101", ALPHA_SHORT),
        alpha_message("102", ALPHA_LONG),
        alpha_message("103", ALPHA_MEDIUM),
        alpha_message("104", "Alpha 104 short"),
        alpha_message("105", ALPHA_LAST),
        reply_ack_message(REPLY_TEXT),
        incoming_message(),
    ];
    Response::ocs(&json!(messages).to_string())
        .header("X-Chat-Last-Given", "107")
        .header("X-Chat-Last-Common-Read", "104")
}

fn beta_history_response() -> Response {
    let mut photo = beta_message("103", BETA_103);
    photo["messageParameters"] = json!({"file1": {
        "type": "file", "id": "73", "name": "photo.png", "mimetype": "image/png",
        "link": "https://example.invalid/never-open"
    }});
    let messages = vec![
        beta_message("101", BETA_101),
        beta_message("102", BETA_102),
        photo,
    ];
    Response::ocs(&json!(messages).to_string())
        .header("X-Chat-Last-Given", "103")
        .header("X-Chat-Last-Common-Read", "0")
}

fn empty_page_response(last_given: &str) -> Response {
    Response::ocs("[]")
        .header("X-Chat-Last-Given", last_given)
        .header("X-Chat-Last-Common-Read", "0")
}
