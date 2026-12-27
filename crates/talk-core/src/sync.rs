//! Read markers, push coalescing, timers and activity.
//!
//! These are plain synchronous decisions with injected monotonic time. They
//! never sleep, schedule timers, perform HTTP writes or own a second room or
//! history model. The host runs timers. [`crate::Application`] dispatches
//! requests and [`Session`] owns their state. Late receipts are rejected using the
//! generation/id identity carried by [`MarkerHandle`].

use std::collections::BTreeMap;
use std::fmt;
use std::time::{Duration, Instant};

use crate::session::{SelectionId, Session};
use crate::timeline::{id_before, is_timeline_event, own_message, projected_system_message};
use talk_api::{NotificationLevel, parse_object_id};

/// Stable delay before an automatic read marker.
pub const READ_DELAY: Duration = Duration::from_secs(1);
/// Failure backoff before another automatic marker attempt.
pub const READ_RETRY: Duration = Duration::from_secs(30);
/// Coalescing window for push invalidations.
pub const PUSH_DELAY: Duration = Duration::from_millis(100);
/// Full sidebar reconciliation period.
pub const SIDEBAR_REFRESH: Duration = Duration::from_secs(45);
/// Independent sidebar throttling backoff.
pub const SIDEBAR_BACKOFF: Duration = Duration::from_secs(30);
/// Regular chat poll period.
pub const POLL_REGULAR: Duration = Duration::from_secs(1);
/// Chat poll period with push connected or after a 429 chat response.
pub const POLL_SLOW: Duration = Duration::from_secs(30);
/// Host check period for local input activity.
pub const ACTIVITY_CHECK: Duration = Duration::from_secs(30);
/// Local input becomes idle after five minutes.
pub const IDLE_AFTER: Duration = Duration::from_secs(5 * 60);
/// Local input becomes away after fifteen minutes.
pub const AWAY_AFTER: Duration = Duration::from_secs(15 * 60);

fn valid_marker_id(id: &str) -> bool {
    parse_object_id(id).is_some()
}

fn newer(marked: &str, id: &str) -> bool {
    valid_marker_id(id) && (marked.is_empty() || id_before(marked, id))
}

/// Explicit room read target. The room summary id is authoritative even when
/// its reference is deleted; only a freshly loaded active tail may advance it.
fn explicit_read_target(summary: Option<&str>, fresh_tail: Option<&str>) -> Option<String> {
    let mut target = String::new();
    for candidate in [summary.unwrap_or(""), fresh_tail.unwrap_or("")] {
        if valid_marker_id(candidate) && newer(&target, candidate) {
            target = candidate.to_owned();
        }
    }
    (!target.is_empty()).then_some(target)
}

/// Small view flags supplied by the presenter; core has no UI dependency.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ReadingView {
    pub window_visible: bool,
    pub focused: bool,
    pub chat_visible: bool,
    pub at_bottom: bool,
    pub modal: bool,
    pub preferences: bool,
    pub context: bool,
}

impl ReadingView {
    /// A visible, focused chat pane pinned to the bottom with no overlay.
    pub fn ready() -> Self {
        Self {
            window_visible: true,
            focused: true,
            chat_visible: true,
            at_bottom: true,
            ..Self::default()
        }
    }

    pub fn readable(&self) -> bool {
        self.window_visible
            && self.focused
            && self.chat_visible
            && self.at_bottom
            && !self.modal
            && !self.preferences
            && !self.context
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ManualKind {
    Read,
    Unread,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MarkerKind {
    AutoRead,
    ManualRead,
    ManualUnread,
}

/// Identity and wire data for one read/unread marker operation.
///
/// The four public fields identify a write for the network driver. `id` is unique
/// for the lifetime of [`ReadMarkers`], so a late duplicate message id after a
/// new selection or unread reset cannot settle a newer operation.
#[derive(Clone, PartialEq, Eq)]
pub struct MarkerHandle {
    pub generation: u64,
    pub id: u64,
    pub room: String,
    pub message_id: String,
    kind: MarkerKind,
}

impl MarkerHandle {
    pub fn kind(&self) -> MarkerKind {
        self.kind
    }
}

impl fmt::Debug for MarkerHandle {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("MarkerHandle")
            .field("generation", &self.generation)
            .field("id", &self.id)
            .field("room", &"<redacted>")
            .field("message_id", &"<redacted>")
            .field("kind", &self.kind)
            .finish()
    }
}

/// Opaque identity for one stable interval. Cancelling and rearming
/// the same message always yields a different token.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReadTimer {
    generation: u64,
    id: u64,
    deadline: Instant,
}

impl ReadTimer {
    pub fn delay(self, now: Instant) -> Duration {
        self.deadline.saturating_duration_since(now)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FireOutcome {
    /// Stop the timer: gates failed, identity is stale or nothing is pending.
    Cancelled,
    /// The readable tail changed or this timer fired early.
    Reschedule(ReadTimer),
    /// Dispatch the matching server write and settle it with [`ReadMarkers::finish_read`].
    Issue(MarkerHandle),
}

#[derive(Default)]
struct RoomMarker {
    marked: String,
    pending: Option<MarkerHandle>,
    retry_at: Option<Instant>,
    /// Room watermark consumed by a successful manual unread. Old snapshots at
    /// or below this id are stale until a newer ack or explicit read arrives.
    stale_read: String,
}

impl RoomMarker {
    /// Explicit marker confirmation: monotonic and clears a consumed unread
    /// watermark once it reaches or passes it.
    fn observe(&mut self, id: &str) {
        if !valid_marker_id(id) {
            return;
        }
        if !self.stale_read.is_empty() && !id_before(id, &self.stale_read) {
            self.stale_read.clear();
        }
        if newer(&self.marked, id) {
            self.marked = id.to_owned();
        }
    }

    /// Room snapshot observation: ignore the stale pre-unread watermark until
    /// a genuinely newer server acknowledgement appears.
    fn observe_snapshot(&mut self, id: &str) {
        if !valid_marker_id(id) {
            return;
        }
        if !self.stale_read.is_empty() {
            if id == self.stale_read || id_before(id, &self.stale_read) {
                return;
            }
            self.stale_read.clear();
        }
        if newer(&self.marked, id) {
            self.marked = id.to_owned();
        }
    }

    /// Consume the current read watermark. Keep the highest valid consumed or
    /// confirmed id so an older snapshot cannot revive after repeated unreads.
    fn reset_unread(&mut self, snapshot: &str) {
        let mut through = String::new();
        for candidate in [self.marked.as_str(), self.stale_read.as_str(), snapshot] {
            if valid_marker_id(candidate) && newer(&through, candidate) {
                through = candidate.to_owned();
            }
        }
        self.marked.clear();
        self.pending = None;
        self.retry_at = None;
        self.stale_read = through;
    }

    fn eligible(&self, id: &str) -> bool {
        self.pending.is_none() && newer(&self.marked, id)
    }

    fn delay(&self, now: Instant) -> Duration {
        self.retry_at.map_or(READ_DELAY, |retry| {
            retry.saturating_duration_since(now).max(READ_DELAY)
        })
    }
}

struct ManualMarker {
    handle: MarkerHandle,
    // Explicit intent to read again supersedes an in-flight manual unread.
    reselected: bool,
}

/// Automatic and manual read-marker state for one login generation.
///
/// Every method takes the shared immutable [`Session`] so account, room,
/// selection, cursor and capability checks use the single owner's state.
#[derive(Default)]
pub struct ReadMarkers {
    generation: Option<u64>,
    next_id: u64,
    rooms: BTreeMap<String, RoomMarker>,
    armed: bool,
    scheduled: Option<(String, ReadTimer)>,
    seen_selection: Option<SelectionId>,
    read_at_open: Option<String>,
    manual: Option<ManualMarker>,
}

impl ReadMarkers {
    pub fn new() -> Self {
        Self::default()
    }

    fn next_op_id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    fn purge_all(&mut self) {
        self.rooms.clear();
        self.armed = false;
        self.scheduled = None;
        self.seen_selection = None;
        self.read_at_open = None;
        self.manual = None;
    }

    /// Drop all marker state at an explicit account boundary. Operation ids
    /// stay monotonic so pre-boundary receipts can never match new work.
    pub fn clear(&mut self) {
        self.purge_all();
        self.generation = None;
    }

    /// Purge removed rooms/accounts and observe the active room's confirmed
    /// read marker. Selection changes also clear explicit arming. Call this on
    /// room-list updates; hot paths use the non-scanning refresh below.
    pub fn sync(&mut self, session: &Session) {
        if self.refresh(session) {
            self.rooms.retain(|room, _| session.accessible(room));
        }
    }

    /// Fast reconciliation for timer/focus paths: generation, selection,
    /// active-room observation and O(1) removal checks for the manual op.
    fn refresh(&mut self, session: &Session) -> bool {
        let generation = session.account().generation;
        if session.is_closed() || session.is_rejected() {
            self.purge_all();
            self.generation = Some(generation);
            return false;
        }
        if self.generation != Some(generation) {
            self.purge_all();
            self.generation = Some(generation);
        }
        if let Some(manual) = self.manual.take_if(|m| !session.accessible(&m.handle.room)) {
            self.rooms.remove(&manual.handle.room);
        }
        // An explicitly reopened selection may still be awaiting cold history.
        // Preserve the intent across that request without authorizing a read.
        let changed = self.seen_selection != session.selection();
        if changed {
            self.armed = false;
            self.scheduled = None;
            self.read_at_open = None;
            self.seen_selection = session.selection();
        }
        if let Some(room) = session.active_room() {
            let last_read = session
                .room(room)
                .map_or("", |value| value.last_read_message_id.as_str());
            let marker = match self.rooms.get_mut(room) {
                Some(marker) => marker,
                None => self.rooms.entry(room.to_owned()).or_default(),
            };
            marker.observe_snapshot(last_read);
            if changed && !marker.marked.is_empty() {
                self.read_at_open = Some(marker.marked.clone());
            }
        }
        true
    }

    /// Explicit selection/reselect or send arms automatic reads for the
    /// current selection. Startup/auto-selection must not call this.
    pub fn arm(&mut self, session: &Session) {
        self.refresh(session);
        let Some(room) = session.active_room() else {
            return;
        };
        if let Some(manual) = &mut self.manual
            && manual.handle.room == room
        {
            manual.reselected = true;
        }
        self.armed = true;
    }

    /// Stable unread boundary for the open selection. Same-selection marker
    /// acknowledgements and room snapshot updates never move it.
    pub fn read_at_open(&mut self, session: &Session) -> Option<&str> {
        self.refresh(session);
        self.read_at_open.as_deref()
    }

    fn readable_tail<'a>(
        &self,
        session: &'a Session,
        view: ReadingView,
        now: Instant,
    ) -> Option<(&'a str, Duration)> {
        if !self.armed
            || !view.readable()
            || !session.fresh_loaded()
            || !session.supports("chat-read-marker")
        {
            return None;
        }
        let room = session
            .active_room()
            .filter(|room| session.accessible(room))?;
        if self
            .manual
            .as_ref()
            .is_some_and(|manual| manual.handle.room == room)
        {
            return None;
        }
        let tail = session.timeline().last_id()?;
        let cursor = session.forward_cursor();
        let marker = self.rooms.get(room)?;
        if !marker.eligible(tail) || !valid_marker_id(cursor) || id_before(cursor, tail) {
            return None;
        }
        Some((tail, marker.delay(now)))
    }

    pub fn timer(&self) -> Option<ReadTimer> {
        self.scheduled.as_ref().map(|(_, timer)| *timer)
    }

    pub(crate) fn cancel_timer(&mut self) {
        self.scheduled = None;
    }

    /// Keep the original deadline while this tail remains readable. A
    /// change of selection, eligibility or message starts a new interval.
    pub fn schedule(
        &mut self,
        session: &Session,
        view: ReadingView,
        now: Instant,
    ) -> Option<ReadTimer> {
        self.refresh(session);
        let Some((tail, delay)) = self.readable_tail(session, view, now) else {
            self.cancel_timer();
            return None;
        };
        if let Some((id, timer)) = &self.scheduled
            && id == tail
        {
            return Some(*timer);
        }
        let timer = ReadTimer {
            generation: session.account().generation,
            id: self.next_op_id(),
            deadline: now + delay,
        };
        self.scheduled = Some((tail.to_owned(), timer));
        Some(timer)
    }

    /// Reject obsolete callbacks before they can disturb a replacement.
    pub fn fire(
        &mut self,
        session: &Session,
        view: ReadingView,
        timer: &ReadTimer,
        now: Instant,
    ) -> FireOutcome {
        if self.timer().as_ref() != Some(timer) {
            return FireOutcome::Cancelled;
        }
        let Some(next) = self.schedule(session, view, now) else {
            return FireOutcome::Cancelled;
        };
        if next != *timer || now < next.deadline {
            return FireOutcome::Reschedule(next);
        }
        let (message_id, _) = self.scheduled.take().expect("checked above");
        let room = session.active_room().expect("readable tail");
        let handle = MarkerHandle {
            generation: next.generation,
            id: self.next_op_id(),
            room: room.to_owned(),
            message_id,
            kind: MarkerKind::AutoRead,
        };
        self.rooms.get_mut(room).expect("readable marker").pending = Some(handle.clone());
        FireOutcome::Issue(handle)
    }

    /// Settle an automatic read marker. Failure starts a 30-second retry;
    /// success confirms the marker monotonically even when the room is now
    /// inactive, without marking newer rows read. Stale identities are false.
    pub fn finish_read(
        &mut self,
        session: &Session,
        handle: &MarkerHandle,
        success: bool,
        now: Instant,
    ) -> bool {
        self.refresh(session);
        if handle.kind != MarkerKind::AutoRead
            || handle.generation != session.account().generation
            || self.generation != Some(handle.generation)
        {
            return false;
        }
        if !session.accessible(&handle.room) {
            self.rooms.remove(&handle.room);
            return false;
        }
        let Some(marker) = self.rooms.get_mut(&handle.room) else {
            return false;
        };
        if marker.pending.as_ref() != Some(handle) {
            return false;
        }
        marker.pending = None;
        if success {
            marker.observe(&handle.message_id);
            marker.retry_at = None;
        } else {
            marker.retry_at = Some(now + READ_RETRY);
        }
        true
    }

    /// Begin an explicit manual read/unread for `room`. Refused while an
    /// automatic read or another manual marker operation is in flight.
    pub fn begin_manual(
        &mut self,
        session: &Session,
        room: &str,
        kind: ManualKind,
        context: bool,
    ) -> Option<MarkerHandle> {
        self.refresh(session);
        if session.is_closed() || session.is_rejected() || self.manual.is_some() {
            return None;
        }
        if self
            .rooms
            .get(room)
            .is_some_and(|marker| marker.pending.is_some())
        {
            return None;
        }
        if !session.accessible(room) {
            return None;
        }
        let conversation = session.room(room)?;
        let message_id = match kind {
            ManualKind::Read => {
                if !session.supports("chat-read-marker") {
                    return None;
                }
                // The summary id is authoritative even if its reference was
                // deleted; only a freshly loaded active tail may advance it.
                let fresh_tail =
                    (session.active_room() == Some(room) && !context && session.fresh_loaded())
                        .then(|| session.timeline().last_id())
                        .flatten();
                explicit_read_target(
                    conversation
                        .last_message
                        .as_ref()
                        .map(|last| last.id.as_str()),
                    fresh_tail,
                )?
            }
            ManualKind::Unread => {
                if !session.supports("chat-unread") {
                    return None;
                }
                String::new()
            }
        };
        let kind = match kind {
            ManualKind::Read => MarkerKind::ManualRead,
            ManualKind::Unread => MarkerKind::ManualUnread,
        };
        let id = self.next_op_id();
        let handle = MarkerHandle {
            generation: session.account().generation,
            id,
            room: room.to_owned(),
            message_id,
            kind,
        };
        if session.active_room() == Some(room) {
            self.cancel_timer();
        }
        self.manual = Some(ManualMarker {
            handle: handle.clone(),
            reselected: false,
        });
        Some(handle)
    }

    /// Settle a manual marker operation. A successful unread resets the
    /// watermark and suppresses automatic reads until a newer explicit
    /// selection/send; a manual read success only observes its target.
    pub fn finish_manual(
        &mut self,
        session: &Session,
        handle: &MarkerHandle,
        success: bool,
    ) -> bool {
        self.refresh(session);
        let Some(manual) = self.manual.take_if(|m| m.handle == *handle) else {
            return false;
        };
        if !success {
            return true;
        }
        let marker = self.rooms.entry(manual.handle.room).or_default();
        match handle.kind {
            MarkerKind::ManualRead => marker.observe(&handle.message_id),
            MarkerKind::ManualUnread => {
                let snapshot = session
                    .room(&handle.room)
                    .map_or("", |room| room.last_read_message_id.as_str());
                marker.reset_unread(snapshot);
                if !manual.reselected && session.active_room() == Some(&handle.room) {
                    self.armed = false;
                    self.cancel_timer();
                }
            }
            MarkerKind::AutoRead => unreachable!("only manual handles are stored here"),
        }
        true
    }
}

impl fmt::Debug for ReadMarkers {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let pending = self
            .rooms
            .values()
            .filter(|marker| marker.pending.is_some())
            .count();
        formatter
            .debug_struct("ReadMarkers")
            .field("generation", &self.generation)
            .field("rooms", &self.rooms.len())
            .field("pending", &pending)
            .field("armed", &self.armed)
            .field("manual", &self.manual.is_some())
            .finish()
    }
}

/// Full sidebar reconciliation policy: 45 s periodic refresh, coalesced
/// pending work and an independent 30 s 429 backoff.
#[derive(Debug, Clone)]
pub struct SidebarRefresh {
    pending: bool,
    backoff_until: Option<Instant>,
    next_periodic: Instant,
}

impl SidebarRefresh {
    pub fn new(now: Instant) -> Self {
        Self {
            pending: false,
            backoff_until: None,
            next_periodic: now + SIDEBAR_REFRESH,
        }
    }

    pub fn reset(&mut self, now: Instant) {
        *self = Self::new(now);
    }

    pub fn pending(&self) -> bool {
        self.pending
    }

    pub fn backoff_until(&self) -> Option<Instant> {
        self.backoff_until
    }

    pub fn backing_off(&self, now: Instant) -> bool {
        self.backoff_until.is_some_and(|until| now < until)
    }

    /// One host timer services both the periodic deadline and any retry.
    pub fn delay(&self, now: Instant) -> Duration {
        let next = self
            .backoff_until
            .map_or(self.next_periodic, |retry| retry.min(self.next_periodic));
        next.saturating_duration_since(now)
    }

    pub fn tick(&mut self, now: Instant) -> bool {
        (now >= self.next_periodic || self.backoff_until.is_some()) && self.request(now)
    }

    /// Any request consumes deadlines that have already passed, including
    /// a manual refresh racing the periodic timer or a retry.
    pub fn request(&mut self, now: Instant) -> bool {
        if now >= self.next_periodic {
            self.next_periodic = now + SIDEBAR_REFRESH;
        }
        if self.backing_off(now) {
            return false;
        }
        self.backoff_until = None;
        self.pending = true;
        true
    }

    /// Host called `Session::begin_rooms_refresh()`; accepted when it started
    /// an effect. A busy session leaves the pending flag coalesced.
    pub fn started(&mut self, accepted: bool) {
        if accepted {
            self.pending = false;
        }
    }

    /// Sidebar request completed; true means a pending refresh should be
    /// started now (unless backing off).
    pub fn completed(&mut self, now: Instant) -> bool {
        self.pending && !self.backing_off(now)
    }

    /// A sidebar/room operation got 429: drop pending work and start the
    /// independent 30 s backoff.
    pub fn throttle(&mut self, now: Instant) {
        self.pending = false;
        self.backoff_until = Some(now + SIDEBAR_BACKOFF);
    }
}

/// Chat fallback polling policy. The host owns the repeated timer; the
/// interval is 1 s normally and 30 s with push connected or after a chat 429.
#[derive(Debug, Default, Clone)]
pub struct PollSchedule {
    push_connected: bool,
    push_pending: bool,
    throttled: bool,
    invalidated: Option<SelectionId>,
}

impl PollSchedule {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reset(&mut self) {
        *self = Self::default();
    }

    pub fn interval(&self) -> Duration {
        if self.push_connected || self.throttled {
            POLL_SLOW
        } else {
            POLL_REGULAR
        }
    }

    pub fn push_connected(&self) -> bool {
        self.push_connected
    }

    /// Returns true when the connection state changed.
    pub fn set_push_connected(&mut self, connected: bool) -> bool {
        let changed = self.push_connected != connected;
        self.push_connected = connected;
        changed
    }

    pub fn throttled(&self) -> bool {
        self.throttled
    }

    /// Returns true when the throttled state changed, avoiding timer churn on
    /// repeated 429 responses or repeated recovery events.
    pub fn set_throttled(&mut self, throttled: bool) -> bool {
        let changed = self.throttled != throttled;
        self.throttled = throttled;
        changed
    }

    pub fn throttle(&mut self) -> bool {
        self.set_throttled(true)
    }

    pub fn clear_throttle(&mut self) -> bool {
        self.set_throttled(false)
    }

    /// Sidebar refresh is unconditional. A targeted tail hint belongs to
    /// the selection that observed it, never a later visit to the same room.
    /// Only the first hint in a burst asks the host to arm a timer.
    #[must_use]
    pub fn invalidate(&mut self, session: &Session, token: Option<&str>) -> bool {
        if token.is_none() || token == session.active_room() {
            self.invalidated = session.selection();
        }
        !std::mem::replace(&mut self.push_pending, true)
    }

    pub fn push_due(&mut self) -> bool {
        std::mem::take(&mut self.push_pending)
    }

    pub fn take_reload(
        &mut self,
        session: &mut Session,
        in_context: bool,
    ) -> Option<crate::session::Effect> {
        if self.push_pending
            || in_context
            || self.invalidated.is_none()
            || self.invalidated != session.selection()
            || !session.fresh_loaded()
        {
            return None;
        }
        let effect = session.request_history()?;
        self.clear_reload();
        Some(effect)
    }

    pub fn clear_reload(&mut self) {
        self.invalidated = None;
    }

    pub fn after_update(
        session: &Session,
        origin: Option<crate::session::RequestKind>,
        update: &crate::session::Update,
        changed_room: bool,
        regular_running: bool,
    ) -> PollAction {
        use crate::session::RequestKind::{History, Poll};
        if changed_room {
            return PollAction::Stop;
        }
        if !matches!(origin, Some(History | Poll)) {
            return PollAction::Keep;
        }
        if update.error.is_some() {
            // Denial/removal clears the selection. An explicit cold reopen
            // still has a selection while waiting for authorized history.
            return if session.selection().is_some() {
                PollAction::Retry
            } else {
                PollAction::Stop
            };
        }
        if origin == Some(History)
            && regular_running
            && update.rows.is_empty()
            && update.rooms.is_empty()
            && update.changed.is_empty()
            && update.withdrawn.is_empty()
            && update.effects.is_empty()
        {
            PollAction::Keep
        } else {
            PollAction::Schedule
        }
    }
}

pub enum PollAction {
    Keep,
    Stop,
    Retry,
    Schedule,
}

/// Window visibility is a host decision. Message eligibility belongs to the login.
#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub enum AlertMode {
    #[default]
    Disabled,
    Looking,
    Away,
}

#[derive(Default)]
pub(crate) struct Alerts {
    recent: std::collections::VecDeque<(String, String)>,
}

impl Alerts {
    fn summary(room: &talk_api::Conversation) -> Option<&talk_api::MessageReference> {
        room.last_message.as_ref().filter(|m| {
            room.last_message_notifies
                && room.unread_message_count > 0
                && m.conversation_token == room.token
                && m.message_type == "comment"
                && !m.deleted
                && !m.system_message
                && !m.author_id.is_empty()
                && id_before(&room.last_read_message_id, &m.id)
        })
    }

    fn eligible(m: &talk_api::Message) -> bool {
        !m.deleted
            && !m.silent
            && !m.system_message
            && !is_timeline_event(m)
            && !m.author_id.is_empty()
    }

    /// Compare with the pre-delivery cursor, but keep only identities until
    /// the request and its resulting rows have both been validated.
    pub(crate) fn candidates(
        core: &Session,
        delivery: &crate::driver::Delivery,
        mode: AlertMode,
    ) -> Vec<(String, String)> {
        if mode == AlertMode::Disabled {
            return Vec::new();
        }
        use crate::{driver::Payload, session::RequestKind};
        match &delivery.result {
            Ok(Payload::Rooms(list)) => list
                .conversations
                .iter()
                .filter_map(|room| {
                    let token = &room.token;
                    let old = core.room(token)?;
                    let last = Self::summary(room)?;
                    let prior = old.last_message.as_ref().map_or("", |m| m.id.as_str());
                    (core.active_room() != Some(token)
                        && core.accessible(token)
                        && id_before(prior, &last.id))
                    .then(|| (token.clone(), last.id.clone()))
                })
                .take(256)
                .collect(),
            Ok(Payload::Page(page))
                if matches!(
                    delivery.handle().kind,
                    RequestKind::History | RequestKind::Poll
                ) && core.fresh_loaded()
                    && !page.not_modified =>
            {
                page.messages
                    .iter()
                    .filter_map(|m| {
                        let t = core.active_room()?;
                        ((m.conversation_token.is_empty() || m.conversation_token == t)
                            && Self::eligible(m)
                            && id_before(core.forward_cursor(), &m.id)
                            && core.message(&m.id).is_none())
                        .then(|| (t.to_owned(), m.id.clone()))
                    })
                    .take(256)
                    .collect()
            }
            _ => Vec::new(),
        }
    }

    pub(crate) fn filter(
        &mut self,
        core: &Session,
        candidates: &mut Vec<(String, String)>,
        mode: AlertMode,
    ) {
        candidates.retain(|(room, id)| self.accept(core, room, id, mode == AlertMode::Looking));
        // Record even the candidates over the display limit to prevent replay.
        candidates.truncate(8);
    }

    /// Called only after matching the delivery. Record even suppressed alerts
    /// so focus or notification preference changes cannot replay them.
    fn accept(&mut self, core: &Session, token: &str, id: &str, looking: bool) -> bool {
        let Some(room) = core.room(token) else {
            return false;
        };
        if !core.accessible(token) {
            return false;
        }
        let active = core.active_room() == Some(token);
        let (author, params) = if active {
            let Some(m) = core.message(id).filter(|m| Self::eligible(m)) else {
                return false;
            };
            (&m.author_id, &m.message_parameters)
        } else {
            let Some(m) = Self::summary(room).filter(|m| m.id == id) else {
                return false;
            };
            (&m.author_id, &room.last_message_parameters)
        };
        let user = &core.account().user_id;
        if author == user {
            return false;
        }
        if self.recent.iter().any(|(t, k)| t == token && k == id) {
            return false;
        }
        if self.recent.len() == 256 {
            self.recent.pop_front();
        }
        self.recent.push_back((token.into(), id.into()));
        if active && looking || room.notification_level == NotificationLevel::Never {
            return false;
        }
        let mentions = room.notification_level == NotificationLevel::Mention
            || (room.notification_level == NotificationLevel::Default && room.room_type != 1);
        !mentions
            || params.iter().any(|p| {
                (p.parameter_type == "user" && p.id == *user)
                    || (p.parameter_type == "call" && p.id == token)
            })
    }
}

/// Local input activity dot, not server presence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActivityState {
    Active,
    Idle,
    Away,
}

#[derive(Debug, Clone)]
pub struct InputActivity {
    last_input: Instant,
    state: ActivityState,
}

impl InputActivity {
    pub fn new(now: Instant) -> Self {
        Self {
            last_input: now,
            state: ActivityState::Active,
        }
    }

    pub fn state(&self) -> ActivityState {
        self.state
    }

    /// Record local input; returns true when the visible state changed.
    pub fn input(&mut self, now: Instant) -> bool {
        self.last_input = now;
        let changed = self.state != ActivityState::Active;
        self.state = ActivityState::Active;
        changed
    }

    /// Host 30 s check; thresholds are elapsed since last input.
    pub fn check(&mut self, now: Instant) -> bool {
        let elapsed = now.saturating_duration_since(self.last_input);
        let next = if elapsed >= AWAY_AFTER {
            ActivityState::Away
        } else if elapsed >= IDLE_AFTER {
            ActivityState::Idle
        } else {
            ActivityState::Active
        };
        let changed = self.state != next;
        self.state = next;
        changed
    }
}

/// Whether a canonical message ID is covered by the visible read receipt.
/// Only apply this to the current user's messages in the same timeline.
pub fn seen_through(id: &str, seen: &str) -> bool {
    valid_marker_id(id) && valid_marker_id(seen) && !id_before(seen, id)
}

/// The "seen by" indicator: newest acknowledged own message in a direct room, only
/// with advertised, enabled read receipts and a known common-read marker that
/// has reached it. Never inferred from a local send acknowledgement.
pub fn seen_id(session: &Session, saving_setting: bool) -> Option<&str> {
    if saving_setting || session.is_closed() || session.is_rejected() {
        return None;
    }
    let user = session.account().user_id.as_str();
    if user.is_empty() {
        return None;
    }
    let room = session.receipt_room(session.active_room()?)?;
    let common = &room.last_common_read_message_id;
    parse_object_id(common)?;
    // Skip the unread suffix in a long conversation. When caught up, start
    // directly at the tail without searching for a boundary.
    let mut rows = session.timeline().rows();
    if rows.last().is_some_and(|row| id_before(common, &row.id)) {
        rows = &rows[..rows.partition_point(|row| !id_before(common, &row.id))];
    }
    let own = rows.iter().rev().find(|row| {
        own_message(row, user)
            && !row.deleted
            && !projected_system_message(row)
            && valid_marker_id(&row.id)
    })?;
    Some(own.id.as_str())
}

#[cfg(test)]
mod tests;
