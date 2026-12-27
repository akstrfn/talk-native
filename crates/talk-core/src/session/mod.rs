//! Pure live-session state machine. One owner per authentication generation.
//!
//! No transport is executed here: commands return typed [`Effect`]s built from
//! `talk-api` request types and keep a token/selection/request identity. Text
//! recovery stays in `composer::Authoring`; this session settles composer send
//! ids and exposes outcomes for the coordinator.

use std::collections::BTreeMap;
use std::fmt;

use talk_api::{
    ApiError, Capabilities, Conversation, ConversationList, ErrorCategory, FetchConversations,
    FetchMessages, Message, MessagePage, SendMessage,
};

use crate::composer::{SendId, SendRequest};
use crate::rooms::{LiveRoom, RoomFilter, RoomStore, lobby_blocked};
use crate::timeline::{ListDelta, Timeline, id_before};

pub mod cache;
use cache::{RoomHistory, WarmCache};

#[cfg(test)]
mod tests;

#[derive(Clone, PartialEq, Eq)]
pub struct AccountIdentity {
    pub profile_id: String,
    pub generation: u64,
    pub user_id: String,
}

impl fmt::Debug for AccountIdentity {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AccountIdentity")
            .field("profile_id", &"<redacted>")
            .field("generation", &self.generation)
            .field("user_id", &"<redacted>")
            .finish()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SelectionId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct RequestId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestKind {
    Rooms,
    History,
    Older,
    Poll,
    Send,
}

#[derive(Clone, PartialEq, Eq)]
pub struct RequestHandle {
    pub generation: u64,
    pub request: RequestId,
    pub kind: RequestKind,
    pub selection: Option<SelectionId>,
    pub room: Option<String>,
}

impl fmt::Debug for RequestHandle {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RequestHandle")
            .field("generation", &self.generation)
            .field("request", &self.request)
            .field("kind", &self.kind)
            .field("selection", &self.selection)
            .field("room", &self.room.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

#[derive(Clone, PartialEq, Eq)]
pub enum Effect {
    Rooms {
        handle: RequestHandle,
        request: FetchConversations,
    },
    History {
        handle: RequestHandle,
        request: FetchMessages,
    },
    Older {
        handle: RequestHandle,
        request: FetchMessages,
    },
    Poll {
        handle: RequestHandle,
        request: FetchMessages,
    },
    Send {
        handle: RequestHandle,
        request: SendMessage,
        send_at: Option<i64>,
    },
}

impl fmt::Debug for Effect {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (kind, handle) = match self {
            Self::Rooms { handle, .. } => ("Rooms", handle),
            Self::History { handle, .. } => ("History", handle),
            Self::Older { handle, .. } => ("Older", handle),
            Self::Poll { handle, .. } => ("Poll", handle),
            Self::Send { handle, .. } => ("Send", handle),
        };
        formatter.debug_tuple(kind).field(handle).finish()
    }
}

impl Effect {
    pub fn handle(&self) -> &RequestHandle {
        match self {
            Self::Rooms { handle, .. }
            | Self::History { handle, .. }
            | Self::Older { handle, .. }
            | Self::Poll { handle, .. }
            | Self::Send { handle, .. } => handle,
        }
    }
}

/// Minimal failure view so deterministic tests can inject HTTP/category
/// failures without duplicating `ApiError` fields; real callers pass `ApiError`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    Api(ApiError),
    Http(u16),
    Category(ErrorCategory),
}

impl From<ApiError> for Failure {
    fn from(error: ApiError) -> Self {
        Self::Api(error)
    }
}

impl Failure {
    /// Both the HTTP response and the enclosed OCS response can signal failure.
    pub(crate) fn has_status(&self, status: u16) -> bool {
        match self {
            Self::Api(e) => {
                e.http_status == Some(status) || e.ocs_status == Some(i32::from(status))
            }
            Self::Http(code) => *code == status,
            Self::Category(_) => false,
        }
    }

    fn has_category(&self, category: ErrorCategory) -> bool {
        match self {
            Self::Api(e) => e.category == category,
            Self::Category(value) => *value == category,
            Self::Http(_) => false,
        }
    }

    pub fn is_auth(&self) -> bool {
        self.has_status(401) || self.has_category(ErrorCategory::AuthenticationFailed)
    }

    pub fn is_not_found(&self) -> bool {
        self.has_status(404)
    }

    pub(crate) fn is_forbidden(&self) -> bool {
        self.has_status(403) || self.has_category(ErrorCategory::AuthorizationFailed)
    }

    fn is_access_lost(&self) -> bool {
        self.is_forbidden() || self.is_send_access_lost()
    }

    /// A send can be forbidden while the room remains readable.
    fn is_send_access_lost(&self) -> bool {
        self.is_not_found() || self.has_status(412)
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct Selection {
    pub room: String,
    pub selection: SelectionId,
    pub warm: bool,
    pub rows: ListDelta,
    pub effect: Option<Effect>,
}

impl fmt::Debug for Selection {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Selection")
            .field("room", &"<redacted>")
            .field("selection", &self.selection)
            .field("warm", &self.warm)
            .field("rows", &self.rows)
            .field("effect", &self.effect)
            .finish()
    }
}

// Outcomes stay on the stack for the desktop event thread.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SelectOutcome {
    Selected(Selection),
    AlreadyActive,
    Unavailable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendRejectReason {
    Closed,
    UnknownCapabilities,
    NotAccessible,
    NotReady,
    ReadOnly,
    Forbidden,
    EmptyText,
    WrongRoom,
    InFlight,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SendRejected {
    pub id: SendId,
    pub reason: SendRejectReason,
}

#[derive(Clone, PartialEq, Eq)]
pub struct SendStarted {
    pub effect: Effect,
    pub follow_ups: Vec<Effect>,
}

impl SendStarted {
    pub fn handle(&self) -> &RequestHandle {
        self.effect.handle()
    }
}

impl fmt::Debug for SendStarted {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SendStarted")
            .field("effect", &self.effect)
            .field("follow_ups", &self.follow_ups.len())
            .finish()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendOutcome {
    Succeeded,
    Scheduled,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SendSettlement {
    pub id: SendId,
    pub outcome: SendOutcome,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AckOutcome {
    Applied,
    Superseded,
}

#[derive(Clone, PartialEq, Eq, Default)]
pub struct Update {
    /// This selection first reached the hidden mutation budget.
    pub history_limited: bool,
    /// An accepted full room list, including when its visible delta is empty.
    pub full_room_list: bool,
    pub rooms: ListDelta,
    pub rows: ListDelta,
    /// Visible row ids whose content or quote changed.
    pub changed: Vec<String>,
    /// Deleted or withdrawn message ids.
    pub withdrawn: Vec<String>,
    /// Rooms removed or losing access (revoked/lobby); scrub replies for these.
    pub lost_rooms: Vec<String>,
    /// Composer send settlements to apply in order.
    pub settled_sends: Vec<SendSettlement>,
    pub error: Option<Failure>,
    pub account_rejected: bool,
    pub ack: Option<AckOutcome>,
    pub cursor_advanced: bool,
    pub(crate) effects: Vec<Effect>,
}

impl fmt::Debug for Update {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Update")
            .field("rooms", &self.rooms)
            .field("rows", &self.rows)
            .field("changed", &self.changed.len())
            .field("withdrawn", &self.withdrawn.len())
            .field("lost_rooms", &self.lost_rooms.len())
            .field("settled_sends", &self.settled_sends)
            .field("error", &self.error)
            .field("account_rejected", &self.account_rejected)
            .field("ack", &self.ack)
            .field("cursor_advanced", &self.cursor_advanced)
            .field("effects", &self.effects.len())
            .finish()
    }
}

// Outcomes stay on the stack for the desktop event thread.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Completion {
    Stale,
    Applied(Update),
}

#[derive(Clone, Copy)]
struct PageRequest {
    id: RequestId,
    kind: RequestKind,
    invalidated: bool,
}

impl PageRequest {
    fn new(handle: &RequestHandle) -> Self {
        Self {
            id: handle.request,
            kind: handle.kind,
            invalidated: false,
        }
    }
}

struct PendingSend {
    request: RequestId,
    selection: SelectionId,
    send_id: SendId,
    follow_up: Option<RequestId>,
}

impl PendingSend {
    fn settlement(&self, outcome: SendOutcome) -> SendSettlement {
        SendSettlement {
            id: self.send_id,
            outcome,
        }
    }

    fn failed(&self, error: Option<Failure>) -> Update {
        Update {
            settled_sends: vec![self.settlement(SendOutcome::Failed)],
            error,
            ..Update::default()
        }
    }
}

#[derive(PartialEq, Eq)]
enum HistoryState {
    Cold,
    Warm,
    Fresh,
}

pub struct Session {
    account: AccountIdentity,
    closed: bool,
    rejected: bool,
    next_selection: u64,
    next_request: u64,
    rooms: RoomStore,
    in_flight_summary: BTreeMap<String, LiveRoom>,
    capabilities: Option<Box<Capabilities>>,
    active_token: String,
    selection: Option<SelectionId>,
    history: RoomHistory,
    history_state: HistoryState,
    tail_request: Option<PageRequest>,
    older_request: Option<PageRequest>,
    rooms_request: Option<RequestId>,
    pending_sends: BTreeMap<String, PendingSend>,
    warm: WarmCache,
}

impl fmt::Debug for Session {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Session")
            .field("account", &self.account)
            .field("closed", &self.closed)
            .field("rejected", &self.rejected)
            .field("active", &(!self.active_token.is_empty()))
            .field("selection", &self.selection)
            .field("rows", &self.history.timeline.len())
            .field("rooms", &self.rooms.len())
            .field("pending_sends", &self.pending_sends.len())
            .field("cache", &self.warm.stats())
            .finish()
    }
}

impl Session {
    pub fn new(account: AccountIdentity) -> Self {
        Self {
            account,
            closed: false,
            rejected: false,
            next_selection: 0,
            next_request: 0,
            rooms: RoomStore::new(),
            in_flight_summary: BTreeMap::new(),
            capabilities: None,
            active_token: String::new(),
            selection: None,
            history: RoomHistory::default(),
            history_state: HistoryState::Cold,
            tail_request: None,
            older_request: None,
            rooms_request: None,
            pending_sends: BTreeMap::new(),
            warm: WarmCache::default(),
        }
    }

    pub fn account(&self) -> &AccountIdentity {
        &self.account
    }

    pub fn is_closed(&self) -> bool {
        self.closed
    }

    pub fn is_rejected(&self) -> bool {
        self.rejected
    }

    pub fn set_capabilities(&mut self, capabilities: impl Into<Box<Capabilities>>) {
        self.capabilities = Some(capabilities.into());
    }

    /// Invalidate cached capabilities until an explicit refresh succeeds.
    /// History, identity, rows and in-flight sends stay intact; writes, read
    /// markers and common-read requests fail closed while capabilities are
    /// absent.
    pub fn clear_capabilities(&mut self) {
        self.capabilities = None;
    }

    pub fn capabilities(&self) -> Option<&Capabilities> {
        self.capabilities.as_deref()
    }

    pub fn supports(&self, feature: &str) -> bool {
        self.capabilities
            .as_ref()
            .is_some_and(|capabilities| capabilities.supports(feature))
    }

    pub fn rooms(&self) -> &RoomStore {
        &self.rooms
    }

    /// An empty first response is different from having no response yet.
    pub fn has_room_list(&self) -> bool {
        self.rooms.version() != 0
    }

    pub fn loading_rooms(&self) -> bool {
        self.rooms_request.is_some()
    }

    pub fn sort_rooms(&mut self, alphabetical: bool) -> ListDelta {
        if self.closed {
            return ListDelta::default();
        }
        self.rooms.sort(alphabetical)
    }

    /// Compute one visible-list delta even when the query and filter both change.
    pub fn set_room_filter(&mut self, filter: RoomFilter, search: impl Into<String>) -> Update {
        if self.closed {
            return Update::default();
        }
        Update {
            rooms: self.rooms.set_filter(filter, search.into()),
            ..Update::default()
        }
    }

    pub fn room(&self, token: &str) -> Option<&Conversation> {
        self.rooms.room(token)
    }

    pub fn active_room(&self) -> Option<&str> {
        (!self.active_token.is_empty()).then_some(self.active_token.as_str())
    }

    pub fn active_conversation(&self) -> Option<&Conversation> {
        self.room(self.active_room()?)
    }

    /// The active conversation is actionable only after history revalidation.
    pub fn ready_conversation(&self) -> Option<&Conversation> {
        self.fresh_loaded()
            .then(|| self.rooms.authorized(&self.active_token))?
    }

    pub fn selection(&self) -> Option<SelectionId> {
        self.selection
    }

    pub fn fresh_loaded(&self) -> bool {
        self.history_state == HistoryState::Fresh
    }

    /// A retained timeline is displayable while access is being rechecked.
    pub fn cached_history(&self) -> bool {
        self.history_state == HistoryState::Warm
    }

    /// A snapshot already on its way can still contain the old tally.
    /// A forward poll cannot replace the existing ballot row.
    pub(crate) fn ballot_written(&mut self) {
        if let Some(request) = &mut self.tail_request
            && request.kind == RequestKind::History
        {
            request.invalidated = true;
        }
    }

    pub fn update_poll(&mut self, id: &str, poll: talk_api::Poll) -> Option<usize> {
        if !self.fresh_loaded()
            || (!poll.conversation_token.is_empty() && poll.conversation_token != self.active_token)
        {
            return None;
        }
        self.history.timeline.update_poll(id, poll)
    }

    /// Apply a confirmed mutation to a loaded row (including a paginated
    /// head) without treating the response as forward wire progress.
    pub fn patch_message(&mut self, message: Message) -> Option<Update> {
        if !self.fresh_loaded()
            || self.message(&message.id).is_none()
            || (!message.conversation_token.is_empty()
                && message.conversation_token != self.active_token)
        {
            return None;
        }
        let report = self.history.timeline.apply_incremental(vec![message]);
        if let Some(older) = &mut self.older_request {
            older.invalidated |= !report.withdrawn.is_empty();
        }
        Some(Update {
            rows: report.delta,
            changed: report.changed,
            withdrawn: report.withdrawn,
            rooms: self.summarize_active(false, None),
            ..Default::default()
        })
    }

    pub fn timeline(&self) -> &Timeline {
        &self.history.timeline
    }

    pub fn message(&self, id: &str) -> Option<&Message> {
        self.history.timeline.get(id).filter(|row| !row.deleted)
    }

    pub fn forward_cursor(&self) -> &str {
        &self.history.forward_cursor
    }

    pub fn older_cursor(&self) -> &str {
        &self.history.older_cursor
    }

    pub fn has_older(&self) -> bool {
        self.fresh_loaded() && !matches!(self.older_cursor(), "" | "0")
    }

    pub fn loading_older(&self) -> bool {
        self.older_request.is_some()
    }

    fn loading_history(&self) -> bool {
        self.tail_request
            .is_some_and(|r| r.kind == RequestKind::History)
    }

    pub fn last_common_read_message_id(&self) -> &str {
        self.rooms
            .room(&self.active_token)
            .map_or("", |room| room.last_common_read_message_id.as_str())
    }

    pub(crate) fn room_timeline(&self, room: &str) -> Option<&Timeline> {
        if self.active_room() == Some(room) {
            Some(self.timeline())
        } else {
            self.warm.history(room).map(|h| &h.timeline)
        }
    }

    pub fn cache_stats(&self) -> cache::CacheStats {
        self.warm.stats()
    }

    pub fn accessible(&self, token: &str) -> bool {
        self.rooms.authorized(token).is_some()
    }

    pub fn can_send(&self) -> bool {
        self.send_gate().is_ok()
    }

    pub fn writable(&self) -> bool {
        self.can_send()
    }

    /// A voluntary selection cannot evict an oversized committed draft.
    pub fn select_with_draft(
        &mut self,
        token: &str,
        authoring: &mut crate::composer::Authoring,
    ) -> Option<(SelectOutcome, crate::composer::SwitchOutcome)> {
        authoring.account()?;
        let switching = !self.room(token).is_some_and(|r| authoring.bound_to(r));
        if switching && !authoring.can_leave() {
            return None;
        }
        let outcome = self.select(token);
        let draft = if switching && !matches!(outcome, SelectOutcome::Unavailable) {
            authoring.switch_conversation(self.active_conversation()?)
        } else {
            Default::default()
        };
        authoring.set_writable(
            self.writable()
                && self
                    .active_conversation()
                    .is_some_and(|r| authoring.bound_to(r)),
        );
        Some((outcome, draft))
    }

    pub(crate) fn receipt_room(&self, token: &str) -> Option<&Conversation> {
        let chat = &self.capabilities.as_ref()?.chat;
        if !chat.has_read_privacy || chat.read_privacy {
            return None;
        }
        self.rooms
            .authorized(token)
            .filter(|room| room.room_type == 1)
    }

    fn write_receipt<'a>(&self, token: &str, common: Option<&'a str>) -> Option<&'a str> {
        common.filter(|_| self.supports("chat-read-status") && self.receipt_room(token).is_some())
    }

    pub(crate) fn confirm_read(
        &mut self,
        token: &str,
        through: &str,
        common: Option<&str>,
    ) -> ListDelta {
        let Some(through) = talk_api::parse_object_id(through) else {
            return ListDelta::default();
        };
        if self.rooms_request.is_some() {
            self.in_flight_summary
                .entry(token.to_owned())
                .or_default()
                .read_through = Some(through);
        }
        let common = self.write_receipt(token, common);
        self.rooms.confirm_read(token, through, common)
    }

    pub(crate) fn needs_unread_refresh(&self, token: &str) -> bool {
        // An older request may still deliver a badge after a read succeeds.
        self.rooms_request.is_some()
            || self
                .room(token)
                .is_some_and(|room| room.unread_message_count > 0 || room.has_unread_mention)
    }

    pub fn begin_rooms_refresh(&mut self) -> Option<Effect> {
        if self.closed || self.rejected || self.rooms_request.is_some() {
            return None;
        }
        self.in_flight_summary.clear();
        let handle = self.issue_request(RequestKind::Rooms, None, None);
        self.rooms_request = Some(handle.request);
        let mut request = FetchConversations::default();
        request.include_status = true;
        Some(Effect::Rooms { handle, request })
    }

    pub fn select(&mut self, token: &str) -> SelectOutcome {
        if self.closed || self.rejected || token.is_empty() {
            return SelectOutcome::Unavailable;
        }
        let Some(room) = self.rooms.room(token) else {
            return SelectOutcome::Unavailable;
        };
        if lobby_blocked(room) {
            return SelectOutcome::Unavailable;
        }
        if self.active_token == token && self.selection.is_some() {
            return SelectOutcome::AlreadyActive;
        }
        // Take the incoming warm tail before remembering the outgoing room so
        // pressure eviction cannot discard the room being selected.
        let incoming = self.warm.take(token).filter(|_| self.accessible(token));
        if self.can_remember_active() {
            self.warm.remember(
                std::mem::take(&mut self.active_token),
                std::mem::take(&mut self.history),
            );
        }
        let warm = incoming.is_some();
        self.history = incoming.unwrap_or_default();
        self.history_state = if warm {
            HistoryState::Warm
        } else {
            HistoryState::Cold
        };
        self.tail_request = None;
        self.older_request = None;
        self.next_selection += 1;
        let selection = SelectionId(self.next_selection);
        self.active_token = token.to_owned();
        self.selection = Some(selection);
        let effect = self.issue_history();
        SelectOutcome::Selected(Selection {
            room: token.to_owned(),
            selection,
            warm,
            rows: ListDelta::reset(),
            effect,
        })
    }

    /// An authenticated invalidation or confirmed edit supersedes any
    /// pre-write tail snapshot. The driver cancels it on replacement; a
    /// completed 401 still takes precedence over stale request filtering.
    pub fn invalidate_tail(&mut self) -> Option<Effect> {
        if !self.fresh_loaded()
            || self.active_token.is_empty()
            || !self.accessible(&self.active_token)
        {
            return None;
        }
        self.tail_request = None;
        self.request_history()
    }

    pub fn request_history(&mut self) -> Option<Effect> {
        if self.closed
            || self.rejected
            || self.active_token.is_empty()
            || self.selection.is_none()
            || self.tail_request.is_some()
        {
            return None;
        }
        if !self.fresh_loaded() {
            return self.issue_history();
        }
        let ahead = self
            .history
            .timeline
            .last_id()
            .is_some_and(|last| id_before(&self.history.forward_cursor, last));
        if self.older_request.is_some() || self.has_pending_send(&self.active_token) || ahead {
            return self.request_poll();
        }
        self.issue_history()
    }

    pub fn request_poll(&mut self) -> Option<Effect> {
        if self.closed
            || self.rejected
            || self.active_token.is_empty()
            || self.selection.is_none()
            || !self.fresh_loaded()
            || self.tail_request.is_some()
        {
            return None;
        }
        let mut request = message_request(true, 100, false);
        request.last_known_message_id =
            (!self.history.forward_cursor.is_empty()).then(|| self.history.forward_cursor.clone());
        request.timeout_seconds = Some(25);
        request.last_common_read_message_id = self.common_read_request();
        let handle = self.issue_request(
            RequestKind::Poll,
            self.selection,
            Some(self.active_token.clone()),
        );
        self.tail_request = Some(PageRequest::new(&handle));
        Some(Effect::Poll { handle, request })
    }

    pub fn request_older(&mut self) -> Option<Effect> {
        if self.closed
            || self.rejected
            || self.active_token.is_empty()
            || self.selection.is_none()
            || !self.has_older()
            || self.loading_older()
            || self.loading_history()
        {
            return None;
        }
        let mut request = message_request(false, 50, true);
        request.last_known_message_id = Some(self.history.older_cursor.clone());
        request.last_common_read_message_id = self.common_read_request();
        let handle = self.issue_request(
            RequestKind::Older,
            self.selection,
            Some(self.active_token.clone()),
        );
        self.older_request = Some(PageRequest::new(&handle));
        Some(Effect::Older { handle, request })
    }

    pub fn send(&mut self, request: SendRequest) -> Result<SendStarted, SendRejected> {
        self.send_at(request, None)
    }

    pub fn can_schedule(&self) -> bool {
        self.writable()
            && self.supports("scheduled-messages")
            && self.ready_conversation().is_some_and(|room| {
                matches!(
                    room.participant_type.as_str(),
                    "1" | "2" | "3" | "owner" | "moderator" | "user"
                )
            })
    }

    pub(crate) fn send_at(
        &mut self,
        request: SendRequest,
        send_at: Option<i64>,
    ) -> Result<SendStarted, SendRejected> {
        let SendRequest {
            id,
            room,
            text,
            reply_to,
            silent,
        } = request;
        if let Err(reason) = self.send_gate() {
            return Err(SendRejected { id, reason });
        }
        if send_at.is_some() && !self.can_schedule() {
            return Err(SendRejected {
                id,
                reason: SendRejectReason::Forbidden,
            });
        }
        if room != self.active_token {
            return Err(SendRejected {
                id,
                reason: SendRejectReason::WrongRoom,
            });
        }
        if text.is_empty() {
            return Err(SendRejected {
                id,
                reason: SendRejectReason::EmptyText,
            });
        }
        if self.has_pending_send(&room) {
            return Err(SendRejected {
                id,
                reason: SendRejectReason::InFlight,
            });
        }
        let preempted = self.fresh_loaded() && self.loading_history();
        if preempted {
            self.tail_request = None;
        }
        let mut message = SendMessage::new(text);
        if let Some(reply_to) = reply_to {
            message = message.reply_to(reply_to);
        }
        message = message.silent(silent);
        let selection = self.selection.expect("send gate checked selection");
        let handle = self.issue_request(RequestKind::Send, Some(selection), Some(room.clone()));
        let poll = if preempted { self.request_poll() } else { None };
        self.pending_sends.insert(
            room,
            PendingSend {
                request: handle.request,
                selection,
                send_id: id,
                follow_up: poll.as_ref().map(|p| p.handle().request),
            },
        );
        Ok(SendStarted {
            effect: Effect::Send {
                handle,
                request: message,
                send_at,
            },
            follow_ups: poll.into_iter().collect(),
        })
    }

    /// Host scheduler could not enqueue an accepted send effect.
    pub fn abandon_send(&mut self, handle: &RequestHandle) -> Completion {
        let Some((_, pending)) = self.take_send(handle) else {
            return Completion::Stale;
        };
        if let Some(follow_up) = pending.follow_up
            && self
                .tail_request
                .is_some_and(|r| r.kind == RequestKind::Poll && r.id == follow_up)
        {
            self.tail_request = None;
        }
        Completion::Applied(pending.failed(None))
    }

    pub fn finish_rooms<E: Into<Failure>>(
        &mut self,
        handle: &RequestHandle,
        result: Result<ConversationList, E>,
    ) -> Completion {
        if !self.valid_generation(handle) {
            return Completion::Stale;
        }
        let result = result.map_err(Into::into);
        if result.as_ref().is_err_and(Failure::is_auth) {
            return Completion::Applied(self.reject_account(result.err()));
        }
        if !self.is_current_rooms(handle) {
            return Completion::Stale;
        }
        self.rooms_request = None;
        let in_flight = std::mem::take(&mut self.in_flight_summary);
        Completion::Applied(match result {
            Ok(list) if list.not_modified => Update::default(),
            Ok(list) => self.apply_rooms(list.conversations, in_flight),
            Err(error) => Update {
                error: Some(error),
                ..Update::default()
            },
        })
    }

    /// The issuing handle identifies the page lane as well as its selection.
    pub fn finish_page<E: Into<Failure>>(
        &mut self,
        handle: &RequestHandle,
        result: Result<MessagePage, E>,
    ) -> Completion {
        if !self.valid_generation(handle) {
            return Completion::Stale;
        }
        let kind = handle.kind;
        let result = result.map_err(Into::into);
        // An expired login invalidates even a superseded request in this generation.
        if result.as_ref().is_err_and(Failure::is_auth) {
            return Completion::Applied(self.reject_account(result.err()));
        }
        if handle.selection != self.selection
            || handle.room.as_deref() != Some(&self.active_token)
            || self.active_token.is_empty()
        {
            return Completion::Stale;
        }
        let pending = match kind {
            RequestKind::Older => &mut self.older_request,
            RequestKind::History | RequestKind::Poll => &mut self.tail_request,
            _ => return Completion::Stale,
        };
        let Some(request) = pending.take_if(|r| r.id == handle.request && r.kind == kind) else {
            return Completion::Stale;
        };
        let mut page = match result {
            Ok(page) => page,
            Err(error) if error.is_access_lost() => {
                return Completion::Applied(
                    self.revoke_room(handle.room.as_deref().expect("validated room"), error),
                );
            }
            Err(error) => {
                return Completion::Applied(Update {
                    error: Some(error),
                    ..Update::default()
                });
            }
        };
        // A nonempty reply containing only another room's data is not an
        // empty history or the end of pagination. Do not trust its headers
        // or mark a cold or revoked room fresh.
        if !request.invalidated && !page.not_modified && !page.messages.is_empty() {
            page.messages = same_room(&self.active_token, page.messages);
            if page.messages.is_empty() {
                return Completion::Applied(Update {
                    error: Some(Failure::Category(ErrorCategory::ProtocolError)),
                    ..Update::default()
                });
            }
        }
        let mut update = self.apply_page(kind, page, request.invalidated);
        if kind == RequestKind::History {
            self.rooms
                .set_revoked(&self.active_token, false, &mut update.rooms);
        }
        Completion::Applied(update)
    }

    fn apply_page(&mut self, kind: RequestKind, page: MessagePage, invalidated: bool) -> Update {
        if kind == RequestKind::History {
            self.history_state = HistoryState::Fresh;
        }
        if invalidated && !page.not_modified {
            // Reissue just the stale read. Access and authentication
            // failures have already been handled by finish_page.
            let retry = if kind == RequestKind::History {
                self.request_history()
            } else {
                self.request_older()
            };
            return Update {
                effects: retry.into_iter().collect(),
                ..Update::default()
            };
        }
        let common = page.last_common_read_message_id.as_deref();
        let last = page.last_given_message_id.filter(|id| !id.is_empty());
        let mut update = Update::default();
        let messages = page.messages;
        if page.not_modified || (kind == RequestKind::Poll && messages.is_empty()) {
            if kind == RequestKind::Older && !invalidated {
                self.history.older_cursor.clear();
            }
            if !page.not_modified {
                update.cursor_advanced = last.as_deref().is_some_and(|id| self.advance_forward(id));
            }
            if let Some(id) = common {
                update.rooms = self.rooms.update_common_read(&self.active_token, id);
            }
            return update;
        }
        let limited = self.timeline().history_limited();
        let report = match kind {
            RequestKind::History => {
                let beginning = self
                    .history
                    .timeline
                    .first_id()
                    .filter(|_| !self.has_older())
                    .map(str::to_owned);
                let mut report = self.history.timeline.replace_recent(messages);
                let forward = report.last_wire_id.take().unwrap_or_default();
                if report.hidden_only && !self.history.forward_cursor.is_empty() {
                    // Filtering can shorten a full page. Only advance across
                    // an overlap. Otherwise let the next poll fill the gap.
                    let overlaps = report
                        .first_wire_id
                        .as_deref()
                        .is_some_and(|first| !id_before(&self.history.forward_cursor, first));
                    update.cursor_advanced = overlaps && self.advance_forward(&forward);
                } else {
                    update.cursor_advanced = self.history.forward_cursor != forward;
                    self.history.forward_cursor = forward;
                    // A short chat can fit entirely in the refresh, without
                    // keeping a separate prefix from the previous page.
                    let same_start = beginning
                        .as_deref()
                        .is_some_and(|id| self.timeline().first_id() == Some(id));
                    if !report.preserved_head && !same_start {
                        self.history.older_cursor =
                            last.or(report.first_wire_id.take()).unwrap_or_default();
                    }
                }
                update.rooms = self.summarize_active(!report.hidden_only, common);
                report
            }
            RequestKind::Older => {
                let mut report = self.history.timeline.apply_older(messages);
                // Hidden events can advance the wire cursor without adding
                // a row. Never issue the same backwards page twice.
                let earlier = |id: &String| id_before(id, &self.history.older_cursor);
                self.history.older_cursor = last
                    .filter(earlier)
                    .or_else(|| report.first_wire_id.take().filter(earlier))
                    .unwrap_or_default();
                if let Some(id) = common {
                    update.rooms = self.rooms.update_common_read(&self.active_token, id);
                }
                report
            }
            RequestKind::Poll => {
                let report = self.history.timeline.apply_incremental(messages);
                if let Some(older) = &mut self.older_request {
                    older.invalidated |= report.invalidates_older;
                }
                update.cursor_advanced = last
                    .as_deref()
                    .or(report.last_wire_id.as_deref())
                    .is_some_and(|id| self.advance_forward(id));
                update.rooms = self.summarize_active(false, common);
                report
            }
            _ => unreachable!("only page requests are admitted"),
        };
        update.history_limited = !limited && self.timeline().history_limited();
        update.rows = report.delta;
        update.changed = report.changed;
        update.withdrawn = report.withdrawn;
        update
    }

    pub(crate) fn finish_schedule(&mut self, handle: &RequestHandle) -> Completion {
        let Some((_, pending)) = self.take_send(handle) else {
            return Completion::Stale;
        };
        Completion::Applied(Update {
            settled_sends: vec![pending.settlement(SendOutcome::Scheduled)],
            ..Update::default()
        })
    }

    pub fn finish_send<E: Into<Failure>>(
        &mut self,
        handle: &RequestHandle,
        result: Result<Message, E>,
    ) -> Completion {
        self.finish_send_with_receipt(handle, result.map_err(Into::into), None)
    }

    pub(crate) fn finish_send_with_receipt(
        &mut self,
        handle: &RequestHandle,
        result: Result<Message, Failure>,
        common: Option<&str>,
    ) -> Completion {
        if self.valid_generation(handle) && result.as_ref().is_err_and(Failure::is_auth) {
            return Completion::Applied(self.reject_account(result.err()));
        }
        let Some((room, pending)) = self.take_send(handle) else {
            return Completion::Stale;
        };
        let ack = match result {
            Err(error) if error.is_send_access_lost() => {
                let mut update = self.revoke_room(&room, error);
                update
                    .settled_sends
                    .push(pending.settlement(SendOutcome::Failed));
                return Completion::Applied(update);
            }
            Err(error) => return Completion::Applied(pending.failed(Some(error))),
            Ok(ack) => ack,
        };
        if talk_api::parse_object_id(&ack.id).is_none()
            || (!ack.conversation_token.is_empty() && ack.conversation_token != room)
            || ack.parent.as_ref().is_some_and(|parent| {
                !parent.conversation_token.is_empty() && parent.conversation_token != room
            })
        {
            return Completion::Applied(pending.failed(None));
        }
        // A valid acknowledgement always settles the send. Only its original
        // fresh view may display it. A wire cursor can pass an unseen message
        // on a page of hidden events. append_ack guards duplicates and deletes.
        let mut update = Update {
            settled_sends: vec![pending.settlement(SendOutcome::Succeeded)],
            ack: Some(AckOutcome::Superseded),
            ..Update::default()
        };
        if self.active_token != room
            || self.selection != Some(pending.selection)
            || !self.fresh_loaded()
            || !self.accessible(&room)
        {
            return Completion::Applied(update);
        }
        let common = self.write_receipt(&room, common);
        if self.history.timeline.row_index(&ack.id).is_none() {
            let report = self.history.timeline.append_ack(ack);
            if !report.delta.is_empty() {
                update.ack = Some(AckOutcome::Applied);
            }
            update.rooms = self.summarize_active(false, common);
            update.rows = report.delta;
            update.changed = report.changed;
            update.withdrawn = report.withdrawn;
        } else if let Some(id) = common {
            // A poll may have delivered the row before the POST completed.
            update.rooms = self.rooms.update_common_read(&room, id);
        }
        Completion::Applied(update)
    }

    /// Explicit logout or local account boundary: drop all state, cached
    /// bodies, permissions, pending sends (without settlement or restoration)
    /// and close the generation to late callbacks.
    pub fn invalidate(&mut self) -> Update {
        self.reset_state();
        self.closed = true;
        self.rejected = false;
        Update {
            rooms: ListDelta::reset(),
            rows: ListDelta::reset(),
            ..Update::default()
        }
    }

    /// Host shutdown: stop accepting callbacks and drop volatile state without
    /// settling sends or publishing deltas.
    pub fn close(&mut self) {
        self.reset_state();
        self.closed = true;
    }

    fn send_gate(&self) -> Result<(), SendRejectReason> {
        if self.closed || self.rejected {
            return Err(SendRejectReason::Closed);
        }
        if self.capabilities.is_none() {
            return Err(SendRejectReason::UnknownCapabilities);
        }
        if !self.active_accessible() {
            return Err(SendRejectReason::NotAccessible);
        }
        if !self.fresh_loaded() {
            return Err(SendRejectReason::NotReady);
        }
        let Some(room) = self.rooms.room(&self.active_token) else {
            return Err(SendRejectReason::NotAccessible);
        };
        if room.read_only_state != 0 {
            return Err(SendRejectReason::ReadOnly);
        }
        if self.supports("chat-permission") && (room.permissions & 128) == 0 {
            return Err(SendRejectReason::Forbidden);
        }
        Ok(())
    }

    fn reset_state(&mut self) {
        self.rooms = RoomStore::new();
        self.in_flight_summary.clear();
        self.capabilities = None;
        self.clear_active();
        self.rooms_request = None;
        self.pending_sends.clear();
        self.warm = WarmCache::default();
    }

    fn reject_account(&mut self, error: Option<Failure>) -> Update {
        self.reset_state();
        self.closed = true;
        self.rejected = true;
        Update {
            rooms: ListDelta::reset(),
            rows: ListDelta::reset(),
            error,
            account_rejected: true,
            ..Update::default()
        }
    }

    fn revoke_room(&mut self, token: &str, failure: Failure) -> Update {
        let mut update = Update {
            error: Some(failure),
            ..Update::default()
        };
        if token.is_empty() {
            return update;
        }
        update.rooms = self.rooms.update_live(token, Some(None), None);
        self.rooms.set_revoked(token, true, &mut update.rooms);
        let active_lost = self.lose_room(token, &mut update);
        if active_lost {
            self.clear_active();
            update.rows = ListDelta::reset();
        }
        update
    }

    fn lose_room(&mut self, token: &str, update: &mut Update) -> bool {
        self.warm.remove(token);
        self.in_flight_summary.remove(token);
        if let Some(pending) = self.pending_sends.remove(token) {
            update
                .settled_sends
                .push(pending.settlement(SendOutcome::Failed));
        }
        update.lost_rooms.push(token.to_owned());
        self.active_token == token
    }

    fn clear_active(&mut self) {
        self.active_token.clear();
        self.selection = None;
        self.history = RoomHistory::default();
        self.history_state = HistoryState::Cold;
        self.tail_request = None;
        self.older_request = None;
    }

    pub(crate) fn has_pending_send(&self, token: &str) -> bool {
        self.pending_sends.contains_key(token)
    }

    fn apply_rooms(
        &mut self,
        incoming: Vec<Conversation>,
        in_flight: BTreeMap<String, LiveRoom>,
    ) -> Update {
        let report = self.rooms.replace(incoming, &in_flight);
        let mut update = Update {
            full_room_list: true,
            rooms: report.delta,
            ..Update::default()
        };
        let mut active_lost = false;
        for token in &report.lost {
            active_lost |= self.lose_room(token, &mut update);
        }
        for token in &report.changed {
            let cacheable = self.room_cacheable(token);
            if !cacheable {
                self.warm.remove(token);
            }
            if self.history_state == HistoryState::Warm
                && self.active_token == *token
                && self.accessible(token)
                && (!cacheable || has_expiring_rows(self.history.timeline.rows()))
            {
                self.history = RoomHistory::default();
                self.history_state = HistoryState::Cold;
                update.rows = ListDelta::reset();
                if let Some(effect) = self.issue_history() {
                    update.effects.push(effect);
                }
            }
        }
        if active_lost {
            self.clear_active();
            update.rows = ListDelta::reset();
        }
        update
    }

    fn issue_history(&mut self) -> Option<Effect> {
        if self.closed
            || self.rejected
            || self.active_token.is_empty()
            || self.selection.is_none()
            || self.tail_request.is_some()
            || self.older_request.is_some()
        {
            return None;
        }
        let mut request = message_request(false, 100, false);
        request.last_common_read_message_id = self.common_read_request();
        let handle = self.issue_request(
            RequestKind::History,
            self.selection,
            Some(self.active_token.clone()),
        );
        self.tail_request = Some(PageRequest::new(&handle));
        Some(Effect::History { handle, request })
    }

    fn common_read_request(&self) -> Option<String> {
        let caps = self.capabilities.as_ref()?;
        if !caps.supports("chat-read-status") || caps.chat.read_privacy {
            return None;
        }
        let room = self.rooms.room(&self.active_token)?;
        (!room.last_common_read_message_id.is_empty())
            .then(|| room.last_common_read_message_id.clone())
    }

    fn advance_forward(&mut self, candidate: &str) -> bool {
        if candidate.is_empty()
            || (!self.history.forward_cursor.is_empty()
                && !id_before(&self.history.forward_cursor, candidate))
        {
            return false;
        }
        candidate.clone_into(&mut self.history.forward_cursor);
        true
    }

    fn summarize_active(&mut self, authoritative: bool, common: Option<&str>) -> ListDelta {
        let token = &self.active_token;
        let Some(room) = self.rooms.room(token).filter(|_| !token.is_empty()) else {
            return ListDelta::default();
        };
        let watermark = self
            .history
            .timeline
            .last_id()
            .filter(|id| id_before(&self.history.forward_cursor, id))
            .unwrap_or(&self.history.forward_cursor);
        let room_last = room
            .last_message
            .as_ref()
            .map_or("", |last| last.id.as_str());
        let update_summary =
            authoritative || room_last.is_empty() || !id_before(watermark, room_last);
        if update_summary && self.rooms_request.is_some() {
            let entry = self
                .in_flight_summary
                .entry(token.clone())
                .or_default()
                .summary
                .get_or_insert_default();
            if id_before(entry, watermark) {
                watermark.clone_into(entry);
            }
        }
        let summary = update_summary.then(|| self.history.timeline.tail_for_summary());
        self.rooms.update_live(token, summary, common)
    }

    fn issue_request(
        &mut self,
        kind: RequestKind,
        selection: Option<SelectionId>,
        room: Option<String>,
    ) -> RequestHandle {
        self.next_request += 1;
        RequestHandle {
            generation: self.account.generation,
            request: RequestId(self.next_request),
            kind,
            selection,
            room,
        }
    }

    fn valid_generation(&self, handle: &RequestHandle) -> bool {
        !self.closed && handle.generation == self.account.generation
    }

    fn is_current_rooms(&self, handle: &RequestHandle) -> bool {
        self.rooms_request == Some(handle.request)
            && handle.kind == RequestKind::Rooms
            && handle.selection.is_none()
            && handle.room.is_none()
    }

    fn take_send(&mut self, handle: &RequestHandle) -> Option<(String, PendingSend)> {
        let room = handle.room.as_deref()?;
        let pending = self.pending_sends.get(room)?;
        if !self.valid_generation(handle)
            || handle.kind != RequestKind::Send
            || pending.request != handle.request
            || Some(pending.selection) != handle.selection
        {
            return None;
        }
        self.pending_sends.remove_entry(room)
    }

    fn active_accessible(&self) -> bool {
        !self.active_token.is_empty()
            && self.selection.is_some()
            && self.accessible(&self.active_token)
    }

    fn can_remember_active(&self) -> bool {
        !self.active_token.is_empty()
            && self.history_state != HistoryState::Cold
            && self.room_cacheable(&self.active_token)
            && !has_expiring_rows(self.history.timeline.rows())
    }

    fn room_cacheable(&self, token: &str) -> bool {
        self.rooms
            .authorized(token)
            .is_some_and(|room| !room.is_sensitive && room.message_expiration == 0)
    }
}

fn message_request(look_into_future: bool, limit: u32, no_status_update: bool) -> FetchMessages {
    let mut request = FetchMessages::default();
    request.limit = limit;
    request.look_into_future = look_into_future;
    request.no_status_update = no_status_update;
    request
}

fn same_room(token: &str, mut messages: Vec<Message>) -> Vec<Message> {
    messages.retain(|message| {
        (message.conversation_token.is_empty() || message.conversation_token == token)
            && message.parent.as_ref().is_none_or(|parent| {
                parent.conversation_token.is_empty() || parent.conversation_token == token
            })
    });
    messages
}

fn has_expiring_rows(rows: &[Message]) -> bool {
    rows.iter()
        .any(|row| row.expiration_timestamp.is_some_and(|stamp| stamp != 0))
}
