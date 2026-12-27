//! Application state on one owner thread. The host supplies an async runtime
//! and a local completion scheduler. Each login has a fresh client and timeline.
use crate::{
    composer::Authoring,
    driver::{DriverEvent, NetworkDriver, Refusal, Schedule},
    session::{AccountIdentity, SelectOutcome, SelectionId, Session},
    sync::{InputActivity, PollSchedule, ReadMarkers, SidebarRefresh},
};
use std::{
    cell::RefCell,
    rc::Rc,
    sync::atomic::{AtomicU64, Ordering::Relaxed},
    time::Instant,
};
use talk_api::{AccountSession, Message};

pub mod calls;
mod changes;
mod editor;
pub mod operations;
mod pictures;
pub use pictures::Picture;
mod scheduling;
mod sign_in;
#[cfg(feature = "test-support")]
mod testing;
pub use crate::timeline::{own_message, projected_system_message};
pub use changes::{AccountChange, Changes, Notice};
pub use editor::{DraftEdit, EditorInput};
pub use scheduling::{PollTimer, ReadFailure, TimerAction};
pub use sign_in::{SignIn, SignInError, SignInOptions};

type SessionRef = Rc<RefCell<Session>>;

/// Shared live rows for lazy views. Drop the borrow before delivering input or
/// a completion to the application. Cloning the handle never copies a session.
#[derive(Clone)]
pub struct SessionView(SessionRef);

impl SessionView {
    pub fn borrow(&self) -> std::cell::Ref<'_, Session> {
        self.0.borrow()
    }
}

// Delayed results can outlive an Application or cross frontend instances.
// The counter conveys identity only. All session state remains owner-local.
static NEXT_LOGIN: AtomicU64 = AtomicU64::new(1);

/// Collision-free scope from stable profile, normalized installation and
/// login identity. Components are byte-length prefixed.
pub fn encode_scope(profile: &str, server: &str, identity: &str) -> String {
    let mut encoded = String::new();
    for part in [profile, server, identity] {
        encoded.push_str(&part.len().to_string());
        encoded.push(':');
        encoded.push_str(part);
    }
    encoded
}

/// A launch waiting for the previous driver's asynchronous drain.
pub struct PendingLaunch {
    pub profile_id: String,
    pub account: AccountSession,
}

impl PendingLaunch {
    pub fn scope(&self) -> String {
        let server = self.account.server_url();
        encode_scope(
            &self.profile_id,
            server.strip_suffix('/').unwrap_or(server),
            self.account.user_id(),
        )
    }
}

pub fn replyable(message: &Message) -> bool {
    message.is_replyable && !message.deleted && !projected_system_message(message)
}

/// Whether the row itself can be edited. Dispatch also checks room permissions
/// and whether the server cursor has reached the message.
pub fn editable(message: &Message, user: &str) -> bool {
    own_message(message, user)
        && !message.deleted
        && !message.system_message
        && !message.text_may_be_truncated
        && message.poll.is_none()
        && message.file_parameters().next().is_none()
}

/// What an armed chat poll timer should do when it fires.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PollWakeKind {
    /// Regular 1 s / 30 s live poll, only while the selection is fresh.
    Poll,
    /// Bounded 30 s retry after a history/poll failure or scheduling refusal.
    Retry,
}

/// Identity of the single live chat poll/retry timer, scoped to the current
/// generation and selection so late callbacks from another room are inert.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PollWake {
    generation: u64,
    sequence: u64,
    pub selection: SelectionId,
    pub kind: PollWakeKind,
}

#[derive(Default)]
struct PushListener {
    last: u64,
    restart: bool,
}

/// Live state for a single authenticated login generation.
pub struct Login {
    call: Option<calls::Active>,
    inbox: calls::Inbox,
    pub generation: u64,
    pub(crate) scope: String,
    pub(crate) session: SessionRef,
    pub(crate) driver: NetworkDriver,
    target: Option<(SelectionId, String)>,
    pub ready: bool,
    markers: ReadMarkers,
    sidebar: SidebarRefresh,
    poll: PollSchedule,
    pub(crate) poll_wake: Option<PollWake>,
    next_poll: u64,
    activity: InputActivity,
    navigation: u64,
    created: Option<String>,
    needs_auto_select: bool,
    preload_pending: bool,
    settings: changes::Settings,
    alerts: crate::sync::Alerts,
    push: Option<PushListener>,
    push_retry_at: Option<Instant>,
}

impl Login {
    pub fn session(&self) -> std::cell::Ref<'_, Session> {
        self.session.borrow()
    }

    pub fn view(&self) -> SessionView {
        SessionView(self.session.clone())
    }

    pub fn presence(&self) -> crate::sync::ActivityState {
        self.activity.state()
    }

    pub fn settings_pending(&self) -> bool {
        self.settings != changes::Settings::Idle
    }

    pub fn room_retry_pending(&self) -> bool {
        self.sidebar.backoff_until().is_some()
    }

    pub fn push_connected(&self) -> bool {
        self.poll.push_connected()
    }

    pub fn push_received(&self) -> bool {
        self.push.as_ref().is_some_and(|p| p.last != 0)
    }

    pub fn poll_interval(&self) -> std::time::Duration {
        self.poll.interval()
    }

    /// Dispatch to receipt on the owner thread, including network and scheduling.
    pub fn last_post(&self) -> Option<(std::time::Duration, bool)> {
        self.driver.last_post()
    }

    pub fn conversation_url(&self, token: &str) -> Option<String> {
        if !self.session().accessible(token) {
            return None;
        }
        self.driver.conversation_url(token)
    }

    pub fn file_url(&self, id: u64) -> Option<String> {
        self.driver.file_url(id)
    }

    pub fn cancel_transfer(&self) -> bool {
        let session = self.session();
        let Some(token) = session.active_room() else {
            return false;
        };
        self.driver.cancel_transfer(token);
        true
    }

    fn new(
        session: SessionRef,
        scope: String,
        driver: NetworkDriver,
        now: std::time::Instant,
    ) -> Self {
        let generation = session.borrow().account().generation;
        let target = editor::binding(&scope, &session.borrow());
        Self {
            generation,
            target,
            scope,
            session,
            driver,
            ready: false,
            markers: ReadMarkers::new(),
            sidebar: SidebarRefresh::new(now),
            poll: PollSchedule::new(),
            poll_wake: None,
            next_poll: 0,
            call: None,
            inbox: Default::default(),
            activity: InputActivity::new(now),
            navigation: 0,
            needs_auto_select: false,
            preload_pending: true,
            created: None,
            settings: changes::Settings::Idle,
            alerts: Default::default(),
            push: None,
            push_retry_at: None,
        }
    }
}

/// Only retirement remains possible after detaching. The host calls
/// [`retire`](Self::retire) after releasing the application borrow because
/// the driver can acknowledge synchronously.
#[must_use = "retire the detached driver so the next login can start"]
pub struct DetachedLogin(NetworkDriver);

impl DetachedLogin {
    pub fn retire(self) {
        self.0.retire();
    }
}

#[derive(Default)]
pub struct Application {
    pub(crate) login: Option<Login>,
    pending: Option<PendingLaunch>,
    retiring: Option<NetworkDriver>,
    pub(crate) authoring: Authoring,
}

impl Application {
    pub fn login(&self) -> Option<&Login> {
        self.login.as_ref()
    }

    /// Stop pending launches. The host can finish once the returned login and
    /// any previously detached login have drained.
    pub fn shutdown(&mut self) -> (Option<DetachedLogin>, bool) {
        self.pending = None;
        let (login, _) = self.disconnect(false);
        (login, self.retiring.is_some())
    }

    fn current_login(&mut self, generation: u64) -> Option<&mut Login> {
        self.login.as_mut().filter(|l| l.generation == generation)
    }

    pub fn current(&self, generation: u64) -> bool {
        self.login
            .as_ref()
            .is_some_and(|l| l.generation == generation)
    }

    /// Invalidate state first. The host must retire the returned login outside
    /// any borrow, since a refused drain callback can run synchronously.
    pub fn disconnect(
        &mut self,
        rejected: bool,
    ) -> (Option<DetachedLogin>, crate::composer::SessionOutcome) {
        let outcome = if rejected {
            self.authoring.auth_failed()
        } else {
            self.authoring.detach()
        };
        (self.detach(), outcome)
    }

    /// Only the newest committed account may start after the previous one drains.
    pub fn replace(
        &mut self,
        next: Option<PendingLaunch>,
        keep: impl FnMut(&str) -> bool,
    ) -> (Option<DetachedLogin>, crate::composer::SessionOutcome) {
        self.authoring.retain_accounts(keep);
        self.pending = next;
        self.disconnect(false)
    }

    pub fn take_pending(&mut self) -> Option<PendingLaunch> {
        self.pending
            .take_if(|_| self.login.is_none() && self.retiring.is_none())
    }

    fn drained(&mut self, generation: u64) -> bool {
        self.retiring
            .take_if(|r| r.generation() == generation)
            .is_some()
    }

    fn detach(&mut self) -> Option<DetachedLogin> {
        let login = self.login.take()?;
        login.session.borrow_mut().close();
        self.retiring = Some(login.driver.clone());
        Some(DetachedLogin(login.driver))
    }

    /// The caller validates the selected profile against its saved credentials.
    pub fn connect(
        &mut self,
        launch: PendingLaunch,
        runtime: tokio::runtime::Handle,
        schedule: Schedule,
        callback: Rc<dyn Fn(DriverEvent)>,
        now: Instant,
    ) -> Result<&Login, Refusal> {
        if self.login.is_some() || self.retiring.is_some() {
            return Err(Refusal::AlreadyConnected);
        }
        let scope = launch.scope();
        let PendingLaunch {
            profile_id,
            account,
        } = launch;
        if profile_id.is_empty() || account.user_id().is_empty() || account.login_name().is_empty()
        {
            return Err(Refusal::InvalidIdentity);
        }
        let generation = NEXT_LOGIN
            .try_update(Relaxed, Relaxed, |id| id.checked_add(1))
            .map_err(|_| Refusal::Capacity)?;
        let session = Rc::new(RefCell::new(Session::new(AccountIdentity {
            profile_id,
            generation,
            user_id: account.user_id().to_owned(),
        })));
        let driver = NetworkDriver::new(runtime, schedule, generation, callback);
        driver.connect(account)?;
        self.authoring.sign_in(scope.clone());
        Ok(self.login.insert(Login::new(session, scope, driver, now)))
    }

    pub fn sort_rooms(&self, alphabetical: bool) -> Option<crate::timeline::ListDelta> {
        Some(self.login()?.session.borrow_mut().sort_rooms(alphabetical))
    }

    /// A filter can reveal the first eligible room after a hidden initial list.
    pub fn filter_rooms(
        &mut self,
        filter: crate::rooms::RoomFilter,
        query: String,
    ) -> Option<(crate::timeline::ListDelta, Option<String>)> {
        let login = self.login.as_ref()?;
        let mut core = login.session.borrow_mut();
        let delta = core.set_room_filter(filter, query).rooms;
        if delta.is_empty() {
            return None;
        }
        Some((delta, login.auto_selection(&core)))
    }

    /// The caller commits the outgoing editor before changing selection.
    pub fn select_room(&mut self, token: &str, explicit: bool) -> Option<RoomSelection> {
        let login = self.login.as_mut()?;
        if explicit {
            login.navigate();
            login.needs_auto_select = false;
        }
        let retry = login.retry_active();
        let mut core = login.session.borrow_mut();
        let old = core.selection();
        let previous = core.active_room().map(str::to_owned);
        let (outcome, switch) = core.select_with_draft(token, &mut self.authoring)?;
        let (changed, warm, effect) = match outcome {
            SelectOutcome::Unavailable => return Some(RoomSelection::default()),
            SelectOutcome::AlreadyActive => {
                let effect = if !core.fresh_loaded() && !retry {
                    core.request_history()
                } else {
                    None
                };
                (false, false, effect)
            }
            SelectOutcome::Selected(selection) => {
                login.target = editor::binding(&login.scope, &core);
                login.needs_auto_select = false;
                login.poll.clear_reload();
                login.poll_wake = None;
                login.markers.cancel_timer();
                if let Some(room) = previous {
                    login.driver.cancel_actions(&room);
                }
                if let Some(id) = old {
                    login.preload_pending = false;
                    login.driver.cancel_selection(id);
                }
                (
                    true,
                    selection.warm,
                    selection.effect.or_else(|| core.request_history()),
                )
            }
        };
        if explicit {
            login.markers.arm(&core);
        }
        let read_at_open = login
            .markers
            .read_at_open(&core)
            .unwrap_or_default()
            .to_owned();
        drop(core);
        let refused = effect.and_then(|e| login.dispatch_read(e));
        Some(RoomSelection {
            changed,
            warm,
            switch,
            read_at_open,
            refused,
        })
    }
}

/// Keep only the message identity. Resolve the preview from the live row.
fn sync_authoring(authoring: &mut Authoring, core: &Session) -> bool {
    let current = core
        .active_conversation()
        .is_some_and(|room| authoring.bound_to(room) && core.accessible(&room.token));
    authoring.set_writable(current && core.writable());
    if let Some(reply) = &authoring.draft().reply
        && (!current
            || (core.fresh_loaded() && !core.message(&reply.message_id).is_some_and(replyable)))
    {
        return authoring.set_reply(None);
    }
    false
}

#[derive(Default)]
pub struct RoomSelection {
    pub changed: bool,
    pub warm: bool,
    pub switch: crate::composer::SwitchOutcome,
    pub read_at_open: String,
    pub refused: Option<ReadFailure>,
}

/// A newly created room carries user intent. An initial selection does not arm reads.
pub struct RoomToOpen {
    pub token: String,
    pub explicit: bool,
}

impl Login {
    fn navigate(&mut self) -> u64 {
        self.created = None;
        self.navigation = self.navigation.wrapping_add(1);
        self.navigation
    }

    fn auto_selection(&self, core: &Session) -> Option<String> {
        if !self.ready || !self.needs_auto_select || core.active_room().is_some() {
            return None;
        }
        core.rooms()
            .visible_tokens()
            .iter()
            .find(|t| core.accessible(t))
            .cloned()
    }
}
