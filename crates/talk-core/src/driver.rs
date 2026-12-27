//! Owner-thread network driver for one authenticated login generation.
//!
//! The driver owns only transport scheduling: one [`tokio::runtime::Handle`],
//! one freshly constructed [`Client`] per login and bounded live task slots.
//! Domain state stays in the caller's single `Rc<RefCell<Session>>`; accepted
//! [`Effect`]s and driver operations deliver typed [`DriverEvent`]s on the
//! owner thread with no borrow held. Replacing an account retires this driver
//! and installs a new one after [`DriverEvent::Drained`].

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::rc::{Rc, Weak};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use crate::session::cache::{MAX_PRELOADS, Preload};
use crate::session::{
    Completion, Effect, Failure, RequestHandle, RequestId, RequestKind, SelectionId, Session,
};
use crate::sync::{MarkerHandle, MarkerKind};
use talk_api::{
    AccountSession, Capabilities, ChatWrite, Client, ConversationList, ErrorCategory, Installation,
    Message, MessagePage,
};
use tokio::runtime::Handle;
use tokio::sync::{Notify, oneshot, watch};
use tokio::task::{AbortHandle, JoinHandle};

/// Disjoint quotas keep a screen of media from delaying messages or history.
pub const MAX_LIVE_TASKS: usize =
    MAX_BACKGROUND_TASKS + MAX_WRITE_TASKS + MAX_ROOM_CHANGE_TASKS + MAX_PICTURES + MAX_PRELOADS;
const MAX_PICTURES: usize = 3;
/// Slots available to capabilities, long polls and older pages.
pub const MAX_BACKGROUND_TASKS: usize = 2;
/// Slots reserved for interactive writes (send and read markers).
pub const MAX_WRITE_TASKS: usize = 3;
/// Slots reserved for room refresh and room selection history.
pub const MAX_ROOM_CHANGE_TASKS: usize = 4;

/// Typed result for one accepted [`Effect`], carrying its core handle.
///
/// [`Delivery::apply`] delegates to the matching `Session::finish_*` method
/// after the presenter has released its mutable session borrow.
#[derive(Clone, PartialEq, Eq)]
pub struct Delivery {
    pub handle: RequestHandle,
    pub result: Result<Payload, Failure>,
}

#[derive(Clone, PartialEq, Eq)]
pub enum Payload {
    Rooms(ConversationList),
    Page(MessagePage),
    Send(Box<ChatWrite<Message>>),
    Scheduled,
}

impl Delivery {
    pub fn handle(&self) -> &RequestHandle {
        &self.handle
    }

    pub fn apply(self, session: &mut Session) -> Completion {
        let handle = &self.handle;
        match (handle.kind, self.result) {
            (RequestKind::Rooms, Ok(Payload::Rooms(list))) => {
                session.finish_rooms(handle, Ok::<_, Failure>(list))
            }
            (RequestKind::Rooms, Err(e)) => session.finish_rooms(handle, Err(e)),
            (RequestKind::Send, Ok(Payload::Scheduled)) => session.finish_schedule(handle),
            (RequestKind::Send, Ok(Payload::Send(sent))) => session.finish_send_with_receipt(
                handle,
                Ok(sent.value),
                sent.last_common_read_message_id.as_deref(),
            ),
            (RequestKind::Send, Err(e)) => session.finish_send(handle, Err(e)),
            (_, Ok(Payload::Page(page))) => session.finish_page(handle, Ok::<_, Failure>(page)),
            (_, Err(e)) => session.finish_page(handle, Err(e)),
            _ => Completion::Stale,
        }
    }
}

impl fmt::Debug for Delivery {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Delivery")
            .field("handle", &self.handle)
            .field("ok", &self.result.is_ok())
            .finish()
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum PushConnection {
    #[default]
    Unavailable,
    Online,
    Disconnected,
}

/// Latest socket health and the most recent invalidation. The sequence
/// distinguishes a single targeted hint from a coalesced burst.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct PushStatus {
    pub(crate) connection: PushConnection,
    pub(crate) serial: u64,
    pub(crate) room: Option<String>,
}

impl PushStatus {
    fn record(&mut self, event: talk_api::PushEvent) {
        use talk_api::PushEvent::*;
        match event {
            Connected => self.connection = PushConnection::Online,
            Unavailable => self.connection = PushConnection::Unavailable,
            // Only authenticated sockets emit Disconnected. The watch
            // receiver may never see a short-lived Connected state.
            Disconnected => self.connection = PushConnection::Disconnected,
            other => {
                self.serial = self.serial.wrapping_add(1);
                self.room = match other {
                    ConversationChanged { token } | MessageChanged { token } => Some(token),
                    _ => None,
                };
            }
        }
    }
}

/// Event delivered to the driver's owner-thread callback.
#[derive(Clone, PartialEq, Eq)]
pub enum DriverEvent {
    AuthenticationLost {
        generation: u64,
    },
    /// Client construction on the runtime finished.
    Ready {
        generation: u64,
        result: Result<(), Failure>,
    },
    /// Result for an accepted [`Effect`].
    Delivery(Delivery),
    Preloaded {
        generation: u64,
        target: Preload,
        result: Result<MessagePage, Failure>,
    },
    /// Explicit capability bootstrap or refresh result.
    Capabilities {
        generation: u64,
        result: Result<Box<Capabilities>, Failure>,
    },
    /// A settings write finished. Read permissions again before unblocking writes.
    Setting {
        generation: u64,
        result: Result<(), Failure>,
    },
    /// Explicit read-marker completion.
    ReadMarker {
        handle: MarkerHandle,
        result: Result<ChatWrite<()>, Failure>,
    },
    /// None means the listener has joined and can be replaced.
    Push {
        generation: u64,
        status: Option<PushStatus>,
    },
    /// All retired work finished and the callback has been released.
    Drained {
        generation: u64,
    },
}

impl DriverEvent {
    /// Push changes only timers. Polls and marker replies may still cause
    /// the desktop to leave a context view and restore its editor.
    pub fn preserves_editor(&self, in_context: bool) -> bool {
        match self {
            Self::Push { .. } | Self::Drained { .. } => true,
            Self::Preloaded { result, .. } => result.is_ok(),
            Self::Delivery(d) => {
                !in_context && d.handle.kind == RequestKind::Poll && d.result.is_ok()
            }
            Self::ReadMarker { result, .. } => {
                !in_context && !result.as_ref().is_err_and(Failure::is_auth)
            }
            _ => false,
        }
    }

    pub fn generation(&self) -> u64 {
        match self {
            Self::AuthenticationLost { generation }
            | Self::Ready { generation, .. }
            | Self::Preloaded { generation, .. }
            | Self::Push { generation, .. }
            | Self::Setting { generation, .. }
            | Self::Capabilities { generation, .. }
            | Self::Drained { generation } => *generation,
            Self::Delivery(delivery) => delivery.handle.generation,
            Self::ReadMarker { handle, .. } => handle.generation,
        }
    }
}

impl fmt::Debug for DriverEvent {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (name, ok) = match self {
            Self::AuthenticationLost { .. } => ("AuthenticationLost", false),
            Self::Ready { result, .. } => ("Ready", result.is_ok()),
            Self::Preloaded { result, .. } => ("Preloaded", result.is_ok()),
            Self::Capabilities { result, .. } => ("Capabilities", result.is_ok()),
            Self::Setting { result, .. } => ("Setting", result.is_ok()),
            Self::ReadMarker { result, .. } => ("ReadMarker", result.is_ok()),
            Self::Delivery(delivery) => return delivery.fmt(formatter),
            Self::Push { status, .. } => (
                "Push",
                status
                    .as_ref()
                    .is_some_and(|s| s.connection == PushConnection::Online),
            ),
            Self::Drained { .. } => ("Drained", true),
        };
        formatter
            .debug_struct(name)
            .field("generation", &self.generation())
            .field("ok", &ok)
            .finish()
    }
}

/// Why a driver operation was refused without starting IO.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    InvalidIdentity,
    /// The client is still being built or login failed.
    NotReady,
    /// The driver was shut down.
    Closed,
    /// The driver was retired and is draining or drained.
    Retired,
    /// `connect` already started this driver's single login.
    AlreadyConnected,
    /// The effect handle belongs to another account generation.
    ForeignGeneration,
    /// The handle kind does not match the effect variant.
    InvalidHandle,
    /// The effect belongs to a superseded room selection.
    StaleSelection,
    /// The effect request was already issued or superseded.
    StaleHandle,
    /// This request handle or capability bootstrap is already live or settled.
    Duplicate,
    /// The bounded class quota is full.
    Capacity,
    /// The reservation is no longer valid or belongs to another driver.
    InvalidReservation,
    /// The operation needs non-empty identifiers.
    InvalidRequest,
    /// The application event loop could not schedule the delivery waiter.
    SchedulerUnavailable,
}

/// The session only needs the issuing handle to settle a refusal. The
/// authoring state already owns the text for any unconfirmed send.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct DispatchRejected {
    pub reason: Refusal,
    pub handle: RequestHandle,
}

impl DispatchRejected {
    pub(crate) fn settle(&self, session: &mut Session) -> Completion {
        // A replay, malformed or foreign handle cannot own a live operation.
        match self.reason {
            Refusal::Duplicate
            | Refusal::InvalidHandle
            | Refusal::StaleSelection
            | Refusal::StaleHandle
            | Refusal::ForeignGeneration => Completion::Stale,
            _ if self.handle.kind == RequestKind::Send => session.abandon_send(&self.handle),
            _ => Delivery {
                handle: self.handle.clone(),
                result: Err(Failure::Category(ErrorCategory::Cancelled)),
            }
            .apply(session),
        }
    }
}

/// One non-cloneable permit per reserved write. Weak references count live
/// permits and drop automatically, including on early return.
#[derive(Debug)]
pub(crate) struct SendReservation(Weak<()>);

#[derive(Clone, Copy, PartialEq, Eq)]
enum TaskClass {
    Lifecycle,
    Background,
    Write,
    RoomChange,
    Preload,
    Picture,
}

#[derive(Clone)]
pub enum Action {
    Notification,
    Lookup,
    Read,
    Write,
    Message(String),
    Ballot(String),
    Transfer(Arc<AtomicBool>),
    FileRead(Arc<AtomicBool>),
}

#[derive(Clone)]
enum TaskMeta {
    Call(watch::Sender<bool>),
    Push(watch::Receiver<PushStatus>),
    Picture(String, Option<SelectionId>, Arc<Notify>),
    Action(Option<String>, Action),
    Login,
    Request(RequestHandle),
    Preload(Preload),
    Capabilities,
    Setting,
    ReadMarker(MarkerHandle),
}

impl TaskMeta {
    fn class(&self) -> TaskClass {
        match self {
            Self::Call(_) | Self::Login | Self::Push(_) => TaskClass::Lifecycle,
            Self::Capabilities => TaskClass::Background,
            Self::Picture(..) => TaskClass::Picture,
            Self::Preload(_) => TaskClass::Preload,
            Self::Action(_, Action::Ballot(_)) => TaskClass::RoomChange,
            Self::ReadMarker(_) | Self::Action(..) | Self::Setting => TaskClass::Write,
            Self::Request(h) => match h.kind {
                RequestKind::Send => TaskClass::Write,
                RequestKind::Rooms | RequestKind::History => TaskClass::RoomChange,
                RequestKind::Older | RequestKind::Poll => TaskClass::Background,
            },
        }
    }
    fn handle(&self) -> Option<&RequestHandle> {
        if let Self::Request(handle) = self {
            Some(handle)
        } else {
            None
        }
    }
    fn room(&self) -> Option<&str> {
        match self {
            Self::Request(h) => h.room.as_deref(),
            Self::Action(room, _) => room.as_deref(),
            Self::Preload(target) => Some(&target.room),
            Self::Picture(room, ..) => Some(room),
            Self::ReadMarker(h) => Some(&h.room),
            _ => None,
        }
    }
    fn read_selection(&self) -> Option<SelectionId> {
        match self {
            Self::Preload(target) => Some(target.selection),
            Self::Picture(_, selection, _) => *selection,
            Self::Request(h)
                if matches!(
                    h.kind,
                    RequestKind::History | RequestKind::Older | RequestKind::Poll
                ) =>
            {
                h.selection
            }
            _ => None,
        }
    }
}

struct Slot {
    meta: TaskMeta,
    abort: AbortHandle,
    cancellation_requested: bool,
}

impl Slot {
    fn cancel(&mut self) {
        self.cancellation_requested = true;
        match &self.meta {
            TaskMeta::Call(stop) => {
                stop.send_replace(true);
                return;
            }
            // Cancel network IO, but keep the slot until a running decode joins.
            TaskMeta::Picture(_, _, cancel) => return cancel.notify_one(),
            // Keep the join alive until the blocking read actually returns.
            TaskMeta::Action(_, Action::FileRead(stop)) => {
                return stop.store(true, Ordering::Release);
            }
            // Also stop follow-up requests inside an already running network task.
            TaskMeta::Action(_, Action::Transfer(stop)) => stop.store(true, Ordering::Release),
            _ => {}
        }
        self.abort.abort();
    }
}

#[derive(Default)]
struct State {
    callback: Option<Rc<dyn Fn(DriverEvent)>>,
    login_started: bool,
    client: Option<Client>,
    slots: BTreeMap<u64, Slot>,
    ballots: std::collections::VecDeque<BallotRetry>,
    pictures: std::collections::VecDeque<PictureJob>,
    permits: Rc<()>,
    next_task: u64,
    retired: bool,
    shutdown: bool,
    latest_selection: Option<SelectionId>,
    latest_tail_request: Option<RequestId>,
    latest_older_request: Option<RequestId>,
    // Session request ids are monotonic per login and the presenter dispatches
    // sends synchronously in creation order, so one accepted-send high-water
    // mark rejects equal/older handles before wire without growing per send.
    latest_send_request: Option<RequestId>,
    last_post: Option<(std::time::Duration, bool)>,
    // One ReadMarkers instance issues monotonic ids in synchronous creation
    // order; one accepted-marker high-water rejects stale/replayed/mutated
    // same-id handles before and after delivery without growing state.
    latest_marker_id: u64,
}

/// Keep this handle while displaying the picture. Dropping it cancels
/// pending network IO without abandoning an in-progress blocking decode.
#[must_use]
pub struct PictureRequest(Arc<Notify>);

impl Drop for PictureRequest {
    fn drop(&mut self) {
        self.0.notify_one();
    }
}

struct PictureJob {
    owner: std::sync::Weak<Notify>,
    start: Box<dyn FnOnce(&NetworkDriver)>,
}

struct BallotRetry {
    room: String,
    key: String,
    run: Box<dyn FnOnce()>,
}

/// Schedule a local completion on the owner thread, returning false on refusal.
/// On acceptance the host must retain and drive the task to completion.
/// Scheduling must neither poll it inline nor reenter the driver.
pub type Schedule = fn(std::pin::Pin<Box<dyn Future<Output = ()>>>) -> bool;

struct Inner {
    schedule: Schedule,
    runtime: Handle,
    generation: u64,
    state: RefCell<State>,
}

/// Cloneable handle to one login generation's owner-thread network driver.
#[derive(Clone)]
pub struct NetworkDriver {
    inner: Rc<Inner>,
}

impl fmt::Debug for NetworkDriver {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("NetworkDriver")
            .field("generation", &self.inner.generation)
            .finish()
    }
}

impl NetworkDriver {
    pub(crate) fn last_post(&self) -> Option<(std::time::Duration, bool)> {
        self.inner.state.borrow().last_post
    }

    /// Creates a driver for one account generation on the owner thread.
    pub fn new(
        runtime: Handle,
        schedule: Schedule,
        generation: u64,
        callback: Rc<dyn Fn(DriverEvent)>,
    ) -> Self {
        Self {
            inner: Rc::new(Inner {
                schedule,
                runtime,
                generation,
                state: RefCell::new(State {
                    callback: Some(callback),
                    ..State::default()
                }),
            }),
        }
    }

    pub(crate) fn client(&self) -> Option<Client> {
        self.inner.state.borrow().client.clone()
    }

    pub fn conversation_url(&self, token: &str) -> Option<String> {
        self.client()?.conversation_url(token)
    }

    pub fn file_url(&self, id: u64) -> Option<String> {
        Some(format!(
            "{}/index.php/f/{id}",
            self.client()?.installation().as_str()
        ))
    }

    pub(crate) fn push(&self) -> Result<(), Refusal> {
        use talk_api::PushOrigin;
        let client = self.client().ok_or(Refusal::NotReady)?;
        if self
            .inner
            .state
            .borrow()
            .slots
            .values()
            .any(|slot| matches!(slot.meta, TaskMeta::Push(_)))
        {
            return Err(Refusal::Duplicate);
        }
        let (events, rx) = watch::channel(PushStatus::default());
        self.launch(
            TaskMeta::Push(rx),
            async move {
                client
                    .connect_push(PushOrigin::Account, |event| {
                        events.send_modify(|status| status.record(event))
                    })
                    .await;
                Ok(())
            },
            |inner, _| {
                inner.emit(DriverEvent::Push {
                    generation: inner.generation,
                    status: None,
                })
            },
        )
    }

    /// One cancellable detail read, leaving the other room slots for navigation.
    /// Queue only identities and weak callbacks, never message or poll bodies.
    pub fn defer_ballot(&self, room: &str, key: &str, retry: impl FnOnce() + 'static) -> bool {
        let mut state = self.inner.state.borrow_mut();
        if ballot_ready(&state) && !row_busy(&state, Some(room), key) {
            return false;
        }
        if state.slots.values().any(|slot| {
            !slot.cancellation_requested
                && matches!(&slot.meta, TaskMeta::Action(Some(r), Action::Ballot(k)) if r == room && k == key)
        }) || state.ballots.iter().any(|b| b.room == room && b.key == key)
        {
            return true;
        }
        if state.ballots.len() >= 32 {
            state.ballots.pop_front();
        }
        state.ballots.push_back(BallotRetry {
            room: room.into(),
            key: key.into(),
            run: Box::new(retry),
        });
        true
    }

    /// Only prepare requests when a slot opens. Scrolled-out rows can drop
    /// their interest without leaving network work or decoded images behind.
    pub(crate) fn picture<
        T: Send + 'static,
        F: Future<Output = Result<Vec<u8>, Failure>> + Send + 'static,
    >(
        &self,
        room: String,
        selection: Option<SelectionId>,
        prepare: impl FnOnce(Client) -> Option<F> + 'static,
        decode: impl FnOnce(Vec<u8>) -> Option<T> + Send + 'static,
        done: impl Fn(Result<Option<T>, Failure>) + 'static,
    ) -> PictureRequest {
        let request = PictureRequest(Arc::default());
        let mut state = self.inner.state.borrow_mut();
        let defer = !has_capacity(&state, TaskClass::Picture);
        if defer {
            state.pictures.retain(|job| job.owner.strong_count() > 0);
            if state.pictures.len() >= 64 {
                drop(state);
                done(Ok(None));
                return request;
            }
        }
        let owner = Arc::downgrade(&request.0);
        let start = move |driver: &NetworkDriver| {
            let Some(cancel) = owner.upgrade() else {
                return;
            };
            let Some(fetch) = driver.client().and_then(prepare) else {
                return done(Ok(None));
            };
            let meta = TaskMeta::Picture(room, selection, cancel.clone());
            let work = async move {
                let bytes = tokio::select! {
                    biased;
                    result = fetch => result?,
                    _ = cancel.notified() => return Ok(None),
                };
                Ok(tokio::task::spawn_blocking(move || decode(bytes))
                    .await
                    .ok()
                    .flatten())
            };
            let done = Rc::new(done);
            let finish = done.clone();
            if driver
                .launch(meta, work, move |_, result| finish(result))
                .is_err()
            {
                done(Ok(None));
            }
        };
        if defer {
            state.pictures.push_back(PictureJob {
                owner: Arc::downgrade(&request.0),
                start: Box::new(start),
            });
        } else {
            drop(state);
            start(self);
        }
        request
    }

    /// Menu and editor work shares write admission, room cancellation and
    /// login drain with chat. Only the result crosses the UI thread boundary.
    pub(crate) fn action<T, F>(
        &self,
        room: Option<String>,
        action: Action,
        work: F,
        done: impl FnOnce(Result<T, Failure>) + 'static,
    ) -> Result<(), Refusal>
    where
        T: Send + 'static,
        F: Future<Output = Result<T, Failure>> + Send + 'static,
    {
        if !self.is_ready() {
            return Err(Refusal::NotReady);
        }
        // The account directory has one active search, independent of any room.
        if room.is_none() && matches!(action, Action::Lookup) {
            cancel_pending(&self.inner, |meta| {
                matches!(meta, TaskMeta::Action(None, Action::Lookup))
            });
        }
        // Operations can be prepared together. Recheck admission here, including
        // reads that could invalidate the preimage of a pending vote or close.
        let state = self.inner.state.borrow();
        if let Action::Message(key) | Action::Ballot(key) = &action
            && row_busy(&state, room.as_deref(), key)
        {
            return Err(Refusal::Capacity);
        }
        let meta = TaskMeta::Action(room, action);
        let available = match &meta {
            TaskMeta::Action(_, Action::Ballot(_)) => ballot_ready(&state),
            _ => has_capacity(&state, meta.class()),
        };
        drop(state);
        if !available {
            return Err(Refusal::Capacity);
        }
        let notification = matches!(meta, TaskMeta::Action(None, Action::Notification));
        self.launch(meta, work, move |inner, result| {
            if notification && result.as_ref().is_err_and(Failure::is_auth) {
                inner.emit(DriverEvent::AuthenticationLost {
                    generation: inner.generation,
                });
            } else {
                done(result)
            }
        })
    }

    pub fn generation(&self) -> u64 {
        self.inner.generation
    }

    pub fn is_ready(&self) -> bool {
        self.inner.state.borrow().client.is_some()
    }

    pub fn is_retired(&self) -> bool {
        self.inner.state.borrow().retired
    }

    /// True once retirement or shutdown has no live task joins or
    /// reservations left. Drained callback delivery is reported separately by
    /// [`DriverEvent::Drained`] and may be scheduled after this becomes true.
    pub fn is_drained(&self) -> bool {
        let state = self.inner.state.borrow();
        state.slots.is_empty() && (state.retired || state.shutdown)
    }

    /// Starts building this driver's single client and binding its login.
    ///
    /// Construction and `set_session` run on the supplied runtime, never on
    /// the owner thread. Completion arrives as [`DriverEvent::Ready`].
    pub fn connect(&self, account: AccountSession) -> Result<(), Refusal> {
        {
            let state = self.inner.state.borrow();
            state.ensure_active()?;
            if state.login_started {
                return Err(Refusal::AlreadyConnected);
            }
        }
        self.launch(
            TaskMeta::Login,
            async move { build_client(account) },
            |inner, result| {
                let result = result.map(|client| inner.state.borrow_mut().client = Some(client));
                inner.emit(DriverEvent::Ready {
                    generation: inner.generation,
                    result,
                });
            },
        )?;
        self.inner.state.borrow_mut().login_started = true;
        Ok(())
    }

    pub(crate) fn preload(&self, target: Preload) -> Result<(), Refusal> {
        let client = self.inner.state.borrow().client_for(TaskClass::Preload)?;
        let room = target.room.clone();
        self.launch(
            TaskMeta::Preload(target.clone()),
            async move {
                let mut request = talk_api::FetchMessages::default();
                request.limit = 15;
                request.no_status_update = true;
                Ok(client.fetch_message_page(&room, request).await?)
            },
            move |inner, result| {
                inner.emit(DriverEvent::Preloaded {
                    generation: inner.generation,
                    target,
                    result,
                })
            },
        )
    }

    /// Starts one explicit capabilities bootstrap or refresh request.
    pub(crate) fn fetch_capabilities(&self) -> Result<(), Refusal> {
        let client = self.settings_client(TaskClass::Background)?;
        self.launch(
            TaskMeta::Capabilities,
            async move { Ok(Box::new(client.refresh_capabilities().await?)) },
            |inner, result| {
                inner.emit(DriverEvent::Capabilities {
                    generation: inner.generation,
                    result,
                })
            },
        )
    }

    // A settings write and a capabilities read must not race each other.
    fn settings_client(&self, class: TaskClass) -> Result<Client, Refusal> {
        let state = self.inner.state.borrow();
        if state
            .slots
            .values()
            .any(|slot| matches!(slot.meta, TaskMeta::Capabilities | TaskMeta::Setting))
        {
            return Err(Refusal::Duplicate);
        }
        state.client_for(class)
    }

    pub(crate) fn save_setting(&self, key: &'static str, value: String) -> Result<(), Refusal> {
        let client = self.settings_client(TaskClass::Write)?;
        self.launch(
            TaskMeta::Setting,
            async move { Ok(client.set_user_setting(key, &value).await?) },
            |inner, result| {
                inner.emit(DriverEvent::Setting {
                    generation: inner.generation,
                    result,
                })
            },
        )
    }

    /// The private marker kind fixes the wire operation. Claim its ID before
    /// checking capacity so even a refused write cannot be replayed.
    pub(crate) fn mark(&self, handle: &MarkerHandle) -> Result<(), Refusal> {
        if handle.generation != self.inner.generation {
            return Err(Refusal::ForeignGeneration);
        }
        if handle.id == 0 {
            return Err(Refusal::InvalidHandle);
        }
        let unread = handle.kind() == MarkerKind::ManualUnread;
        let valid = if unread {
            handle.message_id.is_empty()
        } else {
            talk_api::parse_object_id(&handle.message_id).is_some()
        };
        if !valid || !valid_marker_room(&handle.room) {
            return Err(Refusal::InvalidRequest);
        }
        let mut state = self.inner.state.borrow_mut();
        if handle.id <= state.latest_marker_id {
            return Err(Refusal::Duplicate);
        }
        state.latest_marker_id = handle.id;
        let client = state.client_for(TaskClass::Write)?;
        drop(state);
        let marker = handle.clone();
        let handle = handle.clone();
        self.launch(
            TaskMeta::ReadMarker(handle.clone()),
            async move {
                if unread {
                    client
                        .mark_conversation_unread(&marker.room)
                        .await
                        .map(|()| ChatWrite::default())
                } else {
                    client
                        .set_read_marker_with_receipt(&marker.room, &marker.message_id)
                        .await
                }
                .map_err(Failure::from)
            },
            move |inner, result| inner.emit(DriverEvent::ReadMarker { handle, result }),
        )
    }

    /// Check capacity before clearing an editor. The permit is consumed on
    /// dispatch or released on any earlier failure.
    pub(crate) fn try_reserve_send(&self) -> Option<SendReservation> {
        let state = self.inner.state.borrow();
        state.client.as_ref()?;
        has_capacity(&state, TaskClass::Write)
            .then(|| SendReservation(Rc::downgrade(&state.permits)))
    }

    pub(crate) fn dispatch(&self, effect: Effect) -> Result<(), DispatchRejected> {
        self.submit_effect(effect, None)
    }

    pub(crate) fn dispatch_reserved(
        &self,
        effect: Effect,
        reservation: SendReservation,
    ) -> Result<(), DispatchRejected> {
        self.submit_effect(effect, Some(&reservation))
    }

    /// Cancels genuinely pending read IO (history, older and poll) for one
    /// selection. Pending sends are intentionally never affected.
    pub(crate) fn cancel_selection(&self, selection: SelectionId) {
        cancel_pending(&self.inner, |meta| meta.read_selection() == Some(selection));
    }

    pub(crate) fn cancel_actions(&self, room: &str) {
        self.inner
            .state
            .borrow_mut()
            .ballots
            .retain(|b| b.room != room);
        cancel_pending(
            &self.inner,
            |meta| matches!(meta,TaskMeta::Action(Some(token), Action::Ballot(_) | Action::Read | Action::Lookup | Action::Transfer(_) | Action::FileRead(_)) if token==room),
        );
    }

    pub fn cancel_transfer(&self, room: &str) {
        cancel_pending(
            &self.inner,
            |meta| matches!(meta,TaskMeta::Action(Some(token),Action::Transfer(_) | Action::FileRead(_)) if token==room),
        );
    }

    /// Cancels genuinely pending IO for one lost/revoked room, including sends.
    ///
    /// A task that has already produced a result still delivers it; completed
    /// same-generation 401s are therefore never hidden by room cancellation.
    pub(crate) fn cancel_room(&self, room: &str) {
        self.inner
            .state
            .borrow_mut()
            .ballots
            .retain(|b| b.room != room);
        cancel_pending(&self.inner, |meta| meta.room() == Some(room));
    }

    /// Retires this login generation, waits asynchronously for actual task
    /// completion and then emits [`DriverEvent::Drained`] once.
    pub fn retire(&self) {
        let (client, schedule) = {
            let mut state = self.inner.state.borrow_mut();
            if state.shutdown || state.retired {
                return;
            }
            state.retired = true;
            let client = state.stop();
            (client, state.slots.is_empty())
        };
        if let Some(client) = client {
            client.clear_session();
        }
        if schedule {
            schedule_drain_check(&self.inner);
        }
    }

    /// Shuts down without awaiting work and suppresses every callback.
    pub fn shutdown(&self) {
        let client = {
            let mut state = self.inner.state.borrow_mut();
            if state.shutdown {
                return;
            }
            state.shutdown = true;
            state.callback = None;
            state.stop()
        };
        if let Some(client) = client {
            client.clear_session();
        }
    }

    fn admit(
        &self,
        effect: &Effect,
        reservation: Option<&SendReservation>,
    ) -> Result<(TaskMeta, Client), Refusal> {
        let mut state = self.inner.state.borrow_mut();
        state.ensure_active()?;
        if effect.handle().generation != self.inner.generation {
            return Err(Refusal::ForeignGeneration);
        }
        let client = state.client.clone().ok_or(Refusal::NotReady)?;

        // Classify replays before validating reservations. Only a genuinely
        // new send may be abandoned after a reservation refusal.
        let meta = validate_effect_identity(&state, effect)?;
        if let Some(reservation) = reservation {
            if !reservation.0.ptr_eq(&Rc::downgrade(&state.permits)) {
                if effect.handle().kind == RequestKind::Send {
                    claim_effect_identity(&mut state, effect.handle());
                }
                return Err(Refusal::InvalidReservation);
            }
            if effect.handle().kind != RequestKind::Send {
                return Err(Refusal::InvalidHandle);
            }
        }
        claim_effect_identity(&mut state, effect.handle());
        if reservation.is_none() && !has_capacity(&state, meta.class()) {
            return Err(Refusal::Capacity);
        }
        Ok((meta, client))
    }

    fn submit_effect(
        &self,
        effect: Effect,
        reservation: Option<&SendReservation>,
    ) -> Result<(), DispatchRejected> {
        let handle = effect.handle().clone();
        let (meta, client) = match self.admit(&effect, reservation) {
            Ok(admitted) => admitted,
            Err(reason) => {
                if reason == Refusal::Capacity
                    && matches!(
                        handle.kind,
                        RequestKind::History | RequestKind::Poll | RequestKind::Older
                    )
                    && let Some(selection) = handle.selection
                {
                    cancel_older_selection_reads(&self.inner, selection);
                }
                return Err(DispatchRejected { reason, handle });
            }
        };
        let future = async move {
            Ok(match effect {
                Effect::Rooms { request, .. } => {
                    Payload::Rooms(client.fetch_conversations(request).await?)
                }
                Effect::History { handle, request }
                | Effect::Poll { handle, request }
                | Effect::Older { handle, request } => Payload::Page(
                    client
                        .fetch_message_page(
                            handle.room.as_deref().expect("validated room"),
                            request,
                        )
                        .await?,
                ),
                Effect::Send {
                    handle,
                    request,
                    send_at,
                } => {
                    let room = handle.room.as_deref().expect("validated room");
                    if let Some(time) = send_at {
                        client.schedule_message(room, request, time).await?;
                        Payload::Scheduled
                    } else {
                        Payload::Send(Box::new(
                            client.send_message_with_receipt(room, request).await?,
                        ))
                    }
                }
            })
        };
        // launch reserves the owner-thread listener before starting IO.
        let delivery = handle.clone();
        let start = (handle.kind == RequestKind::Send).then(std::time::Instant::now);
        self.launch(meta, future, move |inner, result| {
            if let Some(start) = start {
                inner.state.borrow_mut().last_post = Some((start.elapsed(), result.is_ok()));
            }
            inner.emit(DriverEvent::Delivery(Delivery {
                handle: delivery,
                result,
            }))
        })
        .map_err(|reason| DispatchRejected {
            reason,
            handle: handle.clone(),
        })?;
        cancel_obsolete(&self.inner, &handle);
        Ok(())
    }

    /// Schedule the join first. A refusal starts no IO. A completed response
    /// (particularly a current-login 401) survives cancellation.
    pub(crate) fn call(
        &self,
        stop: watch::Sender<bool>,
        work: impl Future<Output = bool> + Send + 'static,
    ) -> Result<(), Refusal> {
        if self
            .inner
            .state
            .borrow()
            .slots
            .values()
            .any(|s| matches!(s.meta, TaskMeta::Call(_)))
        {
            return Err(Refusal::Capacity);
        }
        self.launch(
            TaskMeta::Call(stop),
            async move { Ok(work.await) },
            |inner, outcome| {
                if matches!(outcome, Ok(true)) {
                    inner.emit(DriverEvent::AuthenticationLost {
                        generation: inner.generation,
                    });
                }
            },
        )
    }

    fn launch<T: Send + 'static>(
        &self,
        meta: TaskMeta,
        future: impl Future<Output = Result<T, Failure>> + Send + 'static,
        done: impl FnOnce(&Inner, Result<T, Failure>) + 'static,
    ) -> Result<(), Refusal> {
        let inner = &self.inner;
        let id = {
            let mut state = inner.state.borrow_mut();
            state.next_task = state.next_task.wrapping_add(1).max(1);
            state.next_task
        };
        let (tx, rx) = oneshot::channel::<JoinHandle<Result<T, Failure>>>();
        let weak = Rc::downgrade(inner);
        let push = match &meta {
            TaskMeta::Push(updates) => Some(updates.clone()),
            _ => None,
        };
        let scheduled = (inner.schedule)(Box::pin(async move {
            let Ok(handle) = rx.await else { return };
            // The socket task owns the only sender. Its last buffered hint
            // precedes the join, even when both become ready in one turn.
            if let Some(mut updates) = push {
                while updates.changed().await.is_ok() {
                    let Some(inner) = weak.upgrade() else { return };
                    if inner.state.borrow().retired {
                        break;
                    }
                    let status = updates.borrow_and_update().clone();
                    inner.emit(DriverEvent::Push {
                        generation: inner.generation,
                        status: Some(status),
                    });
                }
            }
            let outcome = handle.await;
            let Some(inner) = weak.upgrade() else { return };
            let Some(slot) = inner.state.borrow_mut().slots.remove(&id) else {
                return;
            };
            if inner.state.borrow().retired {
                drop(done);
                inner.finish_drain_check();
                return;
            }
            if inner.state.borrow().shutdown {
                return;
            }
            match outcome {
                Ok(Ok(_))
                    if slot.cancellation_requested
                        && matches!(slot.meta, TaskMeta::Action(_, Action::FileRead(_))) =>
                {
                    done(&inner, Err(Failure::Category(ErrorCategory::Cancelled)))
                }
                Ok(result) => done(&inner, result),
                // A cancelled transfer still settles the attachment indicator.
                Err(error)
                    if error.is_cancelled()
                        && slot.cancellation_requested
                        && !matches!(slot.meta, TaskMeta::Action(_, Action::Transfer(_))) => {}
                Err(error) => done(
                    &inner,
                    Err(Failure::Category(if error.is_cancelled() {
                        ErrorCategory::Cancelled
                    } else {
                        ErrorCategory::TransportUnavailable
                    })),
                ),
            }
            if matches!(slot.meta, TaskMeta::Picture(..)) {
                let driver = NetworkDriver { inner };
                loop {
                    let job = {
                        let mut state = driver.inner.state.borrow_mut();
                        if !has_capacity(&state, TaskClass::Picture) {
                            break;
                        }
                        state.pictures.pop_front()
                    };
                    let Some(job) = job else { break };
                    (job.start)(&driver);
                }
                return;
            }
            loop {
                let retry = {
                    let mut state = inner.state.borrow_mut();
                    if !ballot_ready(&state) {
                        break;
                    }
                    let Some(index) = state
                        .ballots
                        .iter()
                        .position(|b| !row_busy(&state, Some(&b.room), &b.key))
                    else {
                        break;
                    };
                    state.ballots.remove(index)
                };
                let Some(retry) = retry else { break };
                (retry.run)();
            }
        }));
        if !scheduled || tx.is_closed() {
            return Err(Refusal::SchedulerUnavailable);
        }
        let task = inner.runtime.spawn(future);
        let abort = task.abort_handle();
        if let Err(task) = tx.send(task) {
            task.abort();
            return Err(Refusal::SchedulerUnavailable);
        }
        inner.state.borrow_mut().slots.insert(
            id,
            Slot {
                meta,
                abort,
                cancellation_requested: false,
            },
        );
        Ok(())
    }
}

impl State {
    fn ensure_active(&self) -> Result<(), Refusal> {
        if self.shutdown {
            return Err(Refusal::Closed);
        }
        if self.retired {
            return Err(Refusal::Retired);
        }
        Ok(())
    }

    fn client_for(&self, class: TaskClass) -> Result<Client, Refusal> {
        self.ensure_active()?;
        let client = self.client.as_ref().ok_or(Refusal::NotReady)?;
        has_capacity(self, class)
            .then(|| client.clone())
            .ok_or(Refusal::Capacity)
    }

    fn stop(&mut self) -> Option<Client> {
        self.ballots.clear();
        self.pictures.clear();
        self.permits = Rc::default();
        for slot in self.slots.values_mut() {
            slot.cancel();
        }
        self.client.take()
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        if let Some(client) = self.state.get_mut().stop() {
            client.clear_session();
        }
    }
}

impl Inner {
    fn emit(&self, event: DriverEvent) {
        let callback = self.state.borrow().callback.clone();
        if let Some(callback) = callback {
            callback(event);
        }
    }

    fn finish_drain_check(&self) {
        let callback = {
            let mut state = self.state.borrow_mut();
            if state.shutdown || !state.retired || !state.slots.is_empty() {
                return;
            }
            state.callback.take()
        };
        if let Some(callback) = callback {
            callback(DriverEvent::Drained {
                generation: self.generation,
            });
        }
    }
}

fn valid_marker_room(room: &str) -> bool {
    !room.is_empty()
        && room.len() <= 255
        && room != "."
        && room != ".."
        && !room.bytes().any(|byte| byte < 0x20 || byte == 0x7f)
}

fn build_client(account: AccountSession) -> Result<Client, Failure> {
    let installation = Installation::parse(account.server_url()).map_err(Failure::from)?;
    let client = Client::new(installation).map_err(Failure::from)?;
    client.set_session(account).map_err(Failure::from)?;
    Ok(client)
}

fn matches_kind(effect: &Effect) -> bool {
    let expected = match effect {
        Effect::Rooms { .. } => RequestKind::Rooms,
        Effect::History { .. } => RequestKind::History,
        Effect::Older { .. } => RequestKind::Older,
        Effect::Poll { .. } => RequestKind::Poll,
        Effect::Send { .. } => RequestKind::Send,
    };
    effect.handle().kind == expected
}

fn validate_effect_identity(state: &State, effect: &Effect) -> Result<TaskMeta, Refusal> {
    let handle = effect.handle();
    if !matches_kind(effect) {
        return Err(Refusal::InvalidHandle);
    }
    if handle.kind != RequestKind::Rooms
        && (handle.room.as_deref().is_none_or(str::is_empty) || handle.selection.is_none())
    {
        return Err(Refusal::InvalidHandle);
    }
    if matches!(
        handle.kind,
        RequestKind::History | RequestKind::Poll | RequestKind::Older
    ) {
        if handle.selection < state.latest_selection {
            return Err(Refusal::StaleSelection);
        }
        let latest = if handle.kind == RequestKind::Older {
            state.latest_older_request
        } else {
            state.latest_tail_request
        };
        if latest.is_some_and(|id| handle.request <= id) {
            return Err(Refusal::StaleHandle);
        }
    }
    if state.slots.values().any(|slot| {
        slot.meta.handle().is_some_and(|active| {
            active.generation == handle.generation
                && active.request == handle.request
                && active.kind == handle.kind
        })
    }) {
        return Err(Refusal::Duplicate);
    }
    if effect.handle().kind == RequestKind::Send
        && state
            .latest_send_request
            .is_some_and(|latest| handle.request <= latest)
    {
        return Err(Refusal::Duplicate);
    }
    Ok(TaskMeta::Request(handle.clone()))
}

// Validation already establishes strict monotonicity in each lane.
fn claim_effect_identity(state: &mut State, handle: &RequestHandle) {
    match handle.kind {
        RequestKind::History | RequestKind::Poll => {
            state.latest_selection = handle.selection;
            state.latest_tail_request = Some(handle.request);
        }
        RequestKind::Older => {
            state.latest_selection = handle.selection;
            state.latest_older_request = Some(handle.request);
        }
        RequestKind::Send => state.latest_send_request = Some(handle.request),
        RequestKind::Rooms => {}
    }
}

fn cancel_pending(inner: &Rc<Inner>, matching: impl Fn(&TaskMeta) -> bool) {
    let mut state = inner.state.borrow_mut();
    if !state.shutdown {
        for slot in state.slots.values_mut().filter(|s| matching(&s.meta)) {
            slot.cancel();
        }
    }
}

fn cancel_older_selection_reads(inner: &Rc<Inner>, new_selection: SelectionId) {
    cancel_pending(inner, |meta| {
        meta.read_selection()
            .is_some_and(|selection| selection < new_selection)
    });
}

fn cancel_obsolete(inner: &Rc<Inner>, new: &RequestHandle) {
    use RequestKind::*;
    cancel_pending(inner, |meta| {
        if matches!(new.kind, History | Poll | Older)
            && meta
                .read_selection()
                .is_some_and(|id| Some(id) < new.selection)
        {
            return true;
        }
        let Some(old) = meta.handle() else {
            return false;
        };
        if old.request == new.request {
            return false;
        }
        match (new.kind, old.kind) {
            (History | Poll, History | Poll) | (Older, Older) => true,
            (Send, History) => old.selection == new.selection && old.room == new.room,
            _ => false,
        }
    });
}

fn row_busy(state: &State, room: Option<&str>, key: &str) -> bool {
    state.slots.values().any(|slot| matches!(&slot.meta,
        TaskMeta::Action(r, Action::Message(k) | Action::Ballot(k)) if r.as_deref() == room && k == key))
}

fn ballot_ready(state: &State) -> bool {
    !state.shutdown
        && !state.retired
        && has_capacity(state, TaskClass::RoomChange)
        && !state
            .slots
            .values()
            .any(|slot| matches!(slot.meta, TaskMeta::Action(_, Action::Ballot(_))))
}

fn has_capacity(state: &State, class: TaskClass) -> bool {
    let limit = match class {
        TaskClass::Lifecycle => return true,
        TaskClass::Background => MAX_BACKGROUND_TASKS,
        TaskClass::Write => MAX_WRITE_TASKS,
        TaskClass::RoomChange => MAX_ROOM_CHANGE_TASKS,
        TaskClass::Preload => MAX_PRELOADS,
        TaskClass::Picture => MAX_PICTURES,
    };
    let reserved = if class == TaskClass::Write {
        Rc::weak_count(&state.permits)
    } else {
        0
    };
    state
        .slots
        .values()
        .filter(|slot| slot.meta.class() == class)
        .count()
        + reserved
        < limit
}

fn schedule_drain_check(inner: &Rc<Inner>) {
    let weak = Rc::downgrade(inner);
    if !(inner.schedule)(Box::pin(async move {
        if let Some(inner) = weak.upgrade() {
            inner.finish_drain_check();
        }
    })) {
        // No borrow is held here and slots are empty; deliver Drained
        // explicitly rather than losing it when host scheduling is gone.
        inner.finish_drain_check();
    }
}

#[cfg(test)]
impl NetworkDriver {
    pub fn finished_tasks_for_test(&self) -> usize {
        self.inner
            .state
            .borrow()
            .slots
            .values()
            .filter(|slot| slot.abort.is_finished())
            .count()
    }

    pub fn live_tasks_for_test(&self) -> usize {
        self.inner.state.borrow().slots.len()
    }
}

#[cfg(test)]
mod tests;
