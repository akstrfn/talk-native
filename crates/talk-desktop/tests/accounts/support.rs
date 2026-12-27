use std::cell::{Cell, OnceCell};
use std::rc::{Rc, Weak};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::http::{Response, read_request, write_response};
use slint::{ComponentHandle, ModelRc, Timer, VecModel};
use talk_api::AccountSession;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, mpsc, oneshot};

use talk_desktop::SavedAccount as UiAccount;
use talk_desktop::accounts::{AccountsCoordinator, ProfileSource};
use talk_desktop::host::NativeNotice;
use talk_desktop::profile::DesktopProfile;
use talk_desktop::{Desktop, Preferences};

#[derive(Clone, Copy)]
pub(super) struct Approval {
    login: &'static str,
    password: &'static str,
    user_id: &'static str,
}

impl Approval {
    pub(super) fn new(login: &'static str, password: &'static str) -> Self {
        Self::with_identity(login, password, login)
    }

    pub(super) fn with_identity(
        login: &'static str,
        password: &'static str,
        user_id: &'static str,
    ) -> Self {
        Self {
            login,
            password,
            user_id,
        }
    }

    fn body(self, base: &str) -> String {
        serde_json::json!({
            "server": base,
            "loginName": self.login,
            "userId": self.user_id,
            "displayName": self.login,
            "appPassword": self.password,
        })
        .to_string()
    }
}

pub(super) enum ServerEvent {
    Poll { status: u16 },
    PollHeld,
    PollDone,
}

#[derive(Default)]
struct ServerState {
    begins: u32,
    polls: u32,
    flow_polls: u32,
    pending_once: bool,
    hold_next_poll: bool,
    approval: Option<Approval>,
    authorization_seen: bool,
}

#[derive(Clone, Copy)]
pub(super) struct ServerSnapshot {
    pub(super) begins: u32,
    pub(super) polls: u32,
    pub(super) authorization_seen: bool,
}

enum ResponsePlan {
    Respond { status: u16, body: String },
    Hold { body: String },
}

pub(super) struct TestServer {
    base: String,
    state: Arc<Mutex<ServerState>>,
    release: Arc<Notify>,
    task: tokio::task::JoinHandle<()>,
}

impl TestServer {
    pub(super) fn start(
        runtime: &tokio::runtime::Handle,
    ) -> (Self, mpsc::UnboundedReceiver<ServerEvent>) {
        let listener = runtime
            .block_on(TcpListener::bind("127.0.0.1:0"))
            .expect("bind loopback listener");
        let addr = listener.local_addr().expect("listener address");
        let base = format!("http://{addr}");
        let state = Arc::new(Mutex::new(ServerState::default()));
        let release = Arc::new(Notify::new());
        let (events, receiver) = mpsc::unbounded_channel();
        let task = runtime.spawn({
            let state = state.clone();
            let release = release.clone();
            let base = base.clone();
            async move {
                loop {
                    let Ok((stream, _)) = listener.accept().await else {
                        break;
                    };
                    let state = state.clone();
                    let release = release.clone();
                    let base = base.clone();
                    let events = events.clone();
                    tokio::spawn(async move {
                        handle_connection(stream, base, state, release, events).await;
                    });
                }
            }
        });
        (
            Self {
                base,
                state,
                release,
                task,
            },
            receiver,
        )
    }

    pub(super) fn base(&self) -> &str {
        &self.base
    }

    pub(super) fn configure(&self, pending_once: bool, approval: Option<Approval>) {
        let mut state = self.state.lock().expect("server state");
        state.pending_once = pending_once;
        state.approval = approval;
    }

    pub(super) fn hold_next_poll(&self) {
        self.state.lock().expect("server state").hold_next_poll = true;
    }

    pub(super) fn release(&self) {
        self.release.notify_one();
    }

    pub(super) fn snapshot(&self) -> ServerSnapshot {
        let state = self.state.lock().expect("server state");
        ServerSnapshot {
            begins: state.begins,
            polls: state.polls,
            authorization_seen: state.authorization_seen,
        }
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn handle_connection(
    mut stream: TcpStream,
    base: String,
    state: Arc<Mutex<ServerState>>,
    release: Arc<Notify>,
    events: mpsc::UnboundedSender<ServerEvent>,
) {
    let Some(request) = read_request(&mut stream).await else {
        return;
    };
    let path = request.target.split('?').next().unwrap();
    let is_poll = path == "/poll";
    let plan = {
        let mut guard = state.lock().expect("server state");
        guard.authorization_seen |= request.header("authorization").is_some();
        match path {
            "/index.php/login/v2" => {
                guard.begins += 1;
                guard.flow_polls = 0;
                let begin = guard.begins;
                ResponsePlan::Respond {
                    status: 200,
                    body: format!(
                        r#"{{"login":"{base}/login/approve?flow={begin}","poll":{{"endpoint":"{base}/poll","token":"poll-token-{begin}"}}}}"#
                    ),
                }
            }
            "/poll" => {
                guard.polls += 1;
                guard.flow_polls += 1;
                if guard.hold_next_poll
                    && let Some(approval) = guard.approval
                {
                    guard.hold_next_poll = false;
                    ResponsePlan::Hold {
                        body: approval.body(&base),
                    }
                } else if guard.pending_once && guard.flow_polls == 1 {
                    ResponsePlan::Respond {
                        status: 404,
                        body: String::new(),
                    }
                } else if let Some(approval) = guard.approval {
                    ResponsePlan::Respond {
                        status: 200,
                        body: approval.body(&base),
                    }
                } else {
                    ResponsePlan::Respond {
                        status: 404,
                        body: String::new(),
                    }
                }
            }
            _ => ResponsePlan::Respond {
                status: 404,
                body: String::new(),
            },
        }
    };
    match plan {
        ResponsePlan::Respond { status, body } => {
            let _ = write_response(&mut stream, &Response::json(status, body)).await;
            if is_poll {
                let _ = events.send(ServerEvent::Poll { status });
            }
        }
        ResponsePlan::Hold { body } => {
            let _ = events.send(ServerEvent::PollHeld);
            release.notified().await;
            let _ = write_response(&mut stream, &Response::json(200, body)).await;
            let _ = events.send(ServerEvent::PollDone);
        }
    }
}

pub(super) struct PublishEvent {
    pub(super) profile: DesktopProfile,
    pub(super) session: Option<AccountSession>,
}

pub(super) struct Channels {
    pub(super) publish_tx: mpsc::UnboundedSender<PublishEvent>,
    publish_rx: mpsc::UnboundedReceiver<PublishEvent>,
    pub(super) finish_tx: mpsc::UnboundedSender<bool>,
    finish_rx: mpsc::UnboundedReceiver<bool>,
    browser_tx: mpsc::UnboundedSender<()>,
    browser_rx: mpsc::UnboundedReceiver<()>,
    pub(super) slot: Rc<OnceCell<Weak<AccountsCoordinator>>>,
}

impl Channels {
    pub(super) fn new() -> Self {
        let (publish_tx, publish_rx) = mpsc::unbounded_channel();
        let (finish_tx, finish_rx) = mpsc::unbounded_channel();
        let (browser_tx, browser_rx) = mpsc::unbounded_channel();
        Self {
            publish_tx,
            publish_rx,
            finish_tx,
            finish_rx,
            browser_tx,
            browser_rx,
            slot: Rc::new(OnceCell::new()),
        }
    }

    pub(super) fn start(
        &self,
        ui: &Desktop,
        runtime: &tokio::runtime::Handle,
        notice: &NativeNotice,
        source: ProfileSource,
        browser: BrowserState,
    ) -> Rc<AccountsCoordinator> {
        let accounts = Rc::new(AccountsCoordinator::start(
            ui,
            runtime.clone(),
            source,
            notice.clone(),
            self.browser(browser),
            publish_callback(self.publish_tx.clone()),
        ));
        self.slot.set(Rc::downgrade(&accounts)).unwrap();
        accounts
    }

    pub(super) fn browser(&self, state: BrowserState) -> impl Fn(&str) -> bool + 'static {
        browser_callback(
            self.browser_tx.clone(),
            state,
            &self.slot,
            self.finish_tx.clone(),
        )
    }

    pub(super) fn finish(&self) -> impl FnOnce(bool) + 'static {
        finish_callback(self.finish_tx.clone())
    }

    pub(super) async fn next_publish(&mut self) -> PublishEvent {
        self.publish_rx.recv().await.expect("publish event")
    }

    pub(super) async fn next_finish(&mut self) -> bool {
        self.finish_rx.recv().await.expect("finish event")
    }

    pub(super) async fn next_browser(&mut self) {
        self.browser_rx.recv().await.expect("browser event");
    }

    pub(super) fn no_publish(&mut self) -> bool {
        self.publish_rx.try_recv().is_err()
    }
}

fn publish_callback(
    tx: mpsc::UnboundedSender<PublishEvent>,
) -> impl Fn(DesktopProfile, Option<AccountSession>) + 'static {
    move |profile, session| {
        let _ = tx.send(PublishEvent { profile, session });
    }
}

pub(super) fn finish_callback(tx: mpsc::UnboundedSender<bool>) -> impl FnOnce(bool) + 'static {
    move |ok| {
        let _ = tx.send(ok);
    }
}

#[derive(Clone)]
pub(super) struct BrowserState {
    pub(super) allow: Rc<Cell<bool>>,
    pub(super) calls: Rc<Cell<usize>>,
    pub(super) finish_on_call: Rc<Cell<bool>>,
}

impl BrowserState {
    pub(super) fn new(allow: bool) -> Self {
        Self {
            allow: Rc::new(Cell::new(allow)),
            calls: Rc::new(Cell::new(0)),
            finish_on_call: Rc::new(Cell::new(false)),
        }
    }
}

fn browser_callback(
    events: mpsc::UnboundedSender<()>,
    state: BrowserState,
    slot: &Rc<OnceCell<Weak<AccountsCoordinator>>>,
    finish_tx: mpsc::UnboundedSender<bool>,
) -> impl Fn(&str) -> bool + 'static {
    let slot = slot.clone();
    move |url: &str| {
        assert!(url.starts_with("http://127.0.0.1:"));
        state.calls.set(state.calls.get() + 1);
        let _ = events.send(());
        if state.finish_on_call.get()
            && let Some(accounts) = slot.get().and_then(Weak::upgrade)
        {
            accounts.finish(finish_callback(finish_tx.clone()));
        }
        state.allow.get()
    }
}

pub(super) async fn wait_server_event(
    receiver: &mut mpsc::UnboundedReceiver<ServerEvent>,
    mut matches: impl FnMut(&ServerEvent) -> bool,
) {
    loop {
        let event = receiver.recv().await.expect("server event");
        if matches(&event) {
            return;
        }
    }
}

pub(super) async fn tick() {
    let (sender, receiver) = oneshot::channel();
    Timer::single_shot(Duration::from_millis(20), move || {
        let _ = sender.send(());
    });
    let _ = receiver.await;
}

pub(super) async fn wait_until(mut condition: impl FnMut() -> bool) {
    for _ in 0..300 {
        if condition() {
            return;
        }
        tick().await;
    }
    panic!("UI condition timed out");
}

pub(super) fn reset_preferences(ui: &Desktop, temporary: bool) {
    let preferences = ui.global::<Preferences>();
    preferences.set_temporary(temporary);
    preferences.set_session_only(false);
    preferences.set_open(true);
    preferences.set_accounts(ModelRc::new(VecModel::from(Vec::<UiAccount>::new())));
    preferences.set_active_id("".into());
    preferences.set_problem("".into());
    preferences.set_rejected(false);
    preferences.set_login_error("".into());
    preferences.set_account_progress("".into());
    preferences.set_server("".into());
}
