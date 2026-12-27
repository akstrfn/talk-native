//! Authoritative room list reconciliation, sorting, filtering and search.

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::fmt;
use std::sync::OnceLock;

use talk_api::{Conversation, Message, MessageReference, is_common_read_position, parse_object_id};

use crate::list::ListDelta;
use crate::timeline::{file_summary, id_before, reference_file_summary};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RoomFilter {
    #[default]
    All,
    Unread,
    Mentions,
    Favourites,
    Archived,
}

#[derive(Default)]
pub(crate) struct RoomReport {
    pub delta: ListDelta,
    pub lost: Vec<String>,
    pub changed: Vec<String>,
}

/// Changes confirmed after the current room-list request started.
#[derive(Default)]
pub(crate) struct LiveRoom {
    pub summary: Option<String>,
    pub read_through: Option<u64>,
}

struct Entry {
    room: Conversation,
    revoked: bool,
    revision: u64,
    snapshot: u64,
    search_text: OnceLock<String>,
}

impl Entry {
    fn new(room: &mut Conversation, revision: u64) -> Self {
        normalize_conversation_preview(room, lobby_blocked(room));
        Self {
            room: std::mem::take(room),
            revoked: false,
            revision,
            snapshot: revision,
            search_text: OnceLock::new(),
        }
    }

    /// Return whether the incoming row still differs after reconciling access
    /// and newer local activity. The caller compares sort keys before swapping.
    fn prepare_update(
        &mut self,
        next: &mut Conversation,
        live: Option<&LiveRoom>,
        report: &mut RoomReport,
    ) -> bool {
        let prior = &self.room;
        if live.is_none() && prior == next {
            return false;
        }
        let replaced = membership(prior) != membership(next);
        let blocked = lobby_blocked(next);
        if replaced || blocked && !lobby_blocked(prior) {
            report.lost.push(next.token.clone());
        }
        if self.revoked && !replaced {
            next.last_activity = prior.last_activity;
        }
        self.revoked |= replaced;
        if !self.revoked && !blocked {
            merge_live(prior, next, live);
        }
        normalize_conversation_preview(next, self.revoked || blocked);
        if prior == next {
            return false;
        }
        if replaced || !same_action_context(prior, next) {
            self.revision = self.snapshot;
        }
        report.changed.push(next.token.clone());
        true
    }

    fn matches_search(&self, upper: &str) -> bool {
        upper.is_empty()
            || self
                .search_text
                .get_or_init(|| {
                    format!("{} {}", self.room.display_name, self.room.description).to_uppercase()
                })
                .contains(upper)
    }
}

/// Sorted rooms with a filtered/search visible token order.
#[derive(Default)]
pub struct RoomStore {
    // Keep tree nodes compact. Each conversation alone is about 1 KiB.
    rooms: BTreeMap<String, Box<Entry>>,
    revision: u64,
    visible: Vec<String>,
    unread: i64,
    filter: RoomFilter,
    alphabetical: bool,
    search: String,
    search_upper: String,
}

impl fmt::Debug for RoomStore {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RoomStore")
            .field("rooms", &self.rooms.len())
            .field("visible", &self.visible.len())
            .field("filter", &self.filter)
            .finish()
    }
}

impl RoomStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn visible_tokens(&self) -> &[String] {
        &self.visible
    }

    pub fn len(&self) -> usize {
        self.visible.len()
    }

    pub fn is_empty(&self) -> bool {
        self.visible.is_empty()
    }

    pub fn room_at(&self, index: usize) -> Option<&Conversation> {
        self.room(self.visible.get(index)?)
    }

    pub fn room(&self, token: &str) -> Option<&Conversation> {
        self.rooms.get(token).map(|entry| &entry.room)
    }

    fn accessible(&self, token: &str) -> Option<&Entry> {
        self.rooms
            .get(token)
            .map(Box::as_ref)
            .filter(|entry| !entry.revoked && !lobby_blocked(&entry.room))
    }

    pub(crate) fn authorized(&self, token: &str) -> Option<&Conversation> {
        self.accessible(token).map(|entry| &entry.room)
    }

    pub(crate) fn version(&self) -> u64 {
        self.revision
    }

    pub fn revision(&self, token: &str) -> Option<u64> {
        self.accessible(token).map(|entry| entry.revision)
    }

    /// Permissions and avatars can change even if the room summary is empty.
    pub(crate) fn set_revoked(&mut self, token: &str, revoked: bool, delta: &mut ListDelta) {
        let Some(entry) = self.rooms.get_mut(token) else {
            return;
        };
        if entry.revoked == revoked {
            return;
        }
        self.revision += 1;
        entry.revision = self.revision;
        entry.revoked = revoked;
        if revoked {
            entry.room.last_common_read_message_id.clear();
        }
        if delta.is_empty() {
            *delta = self.update_visible_row(token, Ordering::Equal);
        }
    }

    /// Home is independent of the rail's search and filters.
    pub fn dashboard(&self) -> Vec<&Conversation> {
        self.dashboard_including(|_| false)
    }

    /// Include local drafts in the same access checks and ordering.
    pub fn dashboard_including(&self, has_draft: impl Fn(&str) -> bool) -> Vec<&Conversation> {
        let mut rooms: Vec<_> = self
            .rooms
            .values()
            .filter(|entry| !entry.revoked && !lobby_blocked(&entry.room))
            .map(|entry| &entry.room)
            .filter(|room| {
                !room.is_archived
                    && (room.has_unread_mention
                        || room.has_active_call
                        || room.unread_message_count > 0
                        || has_draft(&room.token))
            })
            .collect();
        rooms.sort_by_key(|room| {
            std::cmp::Reverse((
                room.has_unread_mention,
                room.has_active_call,
                room.last_activity,
            ))
        });
        rooms
    }

    pub(crate) fn sort(&mut self, alphabetical: bool) -> ListDelta {
        if self.alphabetical == alphabetical {
            return ListDelta::default();
        }
        self.alphabetical = alphabetical;
        self.refresh_visible(&[])
    }

    pub fn filter(&self) -> RoomFilter {
        self.filter
    }

    pub fn search(&self) -> &str {
        &self.search
    }

    pub fn unread_total(&self) -> i32 {
        self.unread.min(i64::from(i32::MAX)) as i32
    }

    pub fn tokens(&self) -> impl Iterator<Item = &str> {
        self.visible.iter().map(String::as_str)
    }

    /// Reconcile the final occurrence of each token. Full lists supply
    /// authoritative counts, membership details and filter eligibility.
    pub(crate) fn replace(
        &mut self,
        mut incoming: Vec<Conversation>,
        in_flight: &BTreeMap<String, LiveRoom>,
    ) -> RoomReport {
        self.revision += 1;
        let mut report = RoomReport::default();
        let mut unread = 0i64;
        let mut remaining = self.rooms.len();
        let mut rebuild = false;
        let mut movement = Ordering::Equal;
        // Walk backwards so the final occurrence wins. Reuse unchanged entries
        // instead of building and dropping a second complete map on every poll.
        for room in incoming.iter_mut().rev().filter(|r| !r.token.is_empty()) {
            // Invalid positions must never outrank a later valid receipt in
            // the numeric-string ordering. Zero is Talk's initial position.
            if !is_common_read_position(&room.last_common_read_message_id) {
                room.last_common_read_message_id.clear();
            }
            let Some(entry) = self.rooms.get_mut(&room.token) else {
                rebuild = true;
                unread += i64::from(room.unread_message_count.max(0));
                self.rooms.insert(
                    room.token.clone(),
                    Box::new(Entry::new(room, self.revision)),
                );
                continue;
            };
            if entry.snapshot == self.revision {
                continue;
            }
            entry.snapshot = self.revision;
            remaining -= 1;
            let changed = entry.prepare_update(room, in_flight.get(&room.token), &mut report);
            unread += i64::from(room.unread_message_count.max(0));
            if !changed {
                continue;
            }
            let prior = &entry.room;
            let renamed = prior.display_name != room.display_name;
            if renamed || prior.description != room.description {
                entry.search_text.take();
                rebuild |= !self.search_upper.is_empty() || self.alphabetical && renamed;
            }
            rebuild |= self.filter.accepts(prior) != self.filter.accepts(room);
            if !self.alphabetical && movement.is_eq() {
                movement = room_order(prior, room);
            }
            std::mem::swap(&mut entry.room, room);
        }
        report.lost.sort_unstable();
        if remaining != 0 {
            rebuild = true;
            let removed = self
                .rooms
                .extract_if(.., |_, entry| entry.snapshot != self.revision)
                .map(|(token, _)| token);
            report.lost.splice(..0, removed);
        }
        self.unread = unread;
        report.changed.sort_unstable();
        if !rebuild && let [token] = report.changed.as_slice() {
            report.delta = self.update_visible_row(token, movement);
        } else if rebuild || !movement.is_eq() {
            report.delta = self.refresh_visible(&report.changed);
        } else if !report.changed.is_empty() {
            report.delta = ListDelta::updates(&self.visible, &report.changed);
        }
        report
    }

    pub(crate) fn set_filter(&mut self, filter: RoomFilter, search: String) -> ListDelta {
        if self.filter == filter && self.search == search {
            return ListDelta::default();
        }
        let upper = search.trim().to_uppercase();
        self.search = search;
        // Extending a search can only hide rows. Preserve the existing sort
        // and emit just the runs that disappear, without a full sequence diff.
        if self.filter == filter && upper.starts_with(&self.search_upper) {
            if upper == self.search_upper {
                return ListDelta::default();
            }
            self.search_upper = upper;
            return ListDelta::retain(&mut self.visible, |id| {
                self.rooms[id].matches_search(&self.search_upper)
            });
        }
        // Backspacing through a term already matching every room cannot add rows.
        if self.filter == filter
            && self.visible.len() == self.rooms.len()
            && self.search_upper.starts_with(&upper)
        {
            self.search_upper = upper;
            return ListDelta::default();
        }
        self.filter = filter;
        self.search_upper = upper;
        self.refresh_visible(&[])
    }

    /// Apply an acknowledged read immediately, but never clear a newer or
    /// unknown summary. The next server snapshot still owns the exact count.
    pub(crate) fn confirm_read(
        &mut self,
        token: &str,
        through: u64,
        common: Option<&str>,
    ) -> ListDelta {
        let Some(entry) = self.rooms.get_mut(token) else {
            return ListDelta::default();
        };
        let room = &mut entry.room;
        let receipt_changed = advance_common_read(room, common);
        if room
            .last_message
            .as_ref()
            .and_then(|m| parse_object_id(&m.id))
            .is_none_or(|id| id > through)
            || (room.unread_message_count <= 0 && !room.has_unread_mention)
        {
            if receipt_changed {
                return self.update_visible_row(token, Ordering::Equal);
            }
            return ListDelta::default();
        }
        self.unread -= i64::from(room.unread_message_count.max(0));
        room.unread_message_count = 0;
        room.has_unread_mention = false;
        if matches!(self.filter, RoomFilter::Unread | RoomFilter::Mentions) {
            return ListDelta::retain(&mut self.visible, |id| id != token);
        }
        self.update_visible_row(token, Ordering::Equal)
    }

    pub(crate) fn update_common_read(&mut self, token: &str, common_read: &str) -> ListDelta {
        self.update_live(token, None, Some(common_read))
    }

    pub(crate) fn update_live(
        &mut self,
        token: &str,
        summary: Option<Option<&Message>>,
        common_read: Option<&str>,
    ) -> ListDelta {
        let Some(entry) = self.rooms.get_mut(token) else {
            return ListDelta::default();
        };
        let room = &mut entry.room;
        let old_activity = room.last_activity;
        let mut changed = advance_common_read(room, common_read);
        if let Some(summary) = summary {
            changed |= apply_summary(room, summary);
        }
        if !changed {
            return ListDelta::default();
        }
        let movement = room.last_activity.cmp(&old_activity);
        self.update_visible_row(token, movement)
    }

    // Only one room changed and visibility is unchanged. Both sides of its
    // old position remain sorted, even when it crosses the favourites boundary.
    fn update_visible_row(&mut self, token: &str, movement: Ordering) -> ListDelta {
        let Some(at) = self.visible.iter().position(|id| id == token) else {
            return ListDelta::default();
        };
        if self.alphabetical || movement.is_eq() {
            return ListDelta::changed_row(token, at, at);
        }
        let room = &self.rooms[token].room;
        let before = |id: &String| room_order(&self.rooms[id].room, room).is_lt();
        let to = if movement.is_gt() {
            self.visible[..at].partition_point(before)
        } else {
            at + self.visible[at + 1..].partition_point(before)
        };
        if at != to {
            let id = self.visible.remove(at);
            self.visible.insert(to, id);
        }
        ListDelta::changed_row(token, at, to)
    }

    fn refresh_visible(&mut self, changed: &[String]) -> ListDelta {
        let mut rooms: Vec<_> = self
            .rooms
            .values()
            .filter(|entry| {
                self.filter.accepts(&entry.room) && entry.matches_search(&self.search_upper)
            })
            .map(|entry| &entry.room)
            .collect();
        if self.alphabetical {
            // Stable ties retain the map's token order.
            rooms.sort_by_cached_key(|room| room.display_name.to_lowercase());
        } else {
            // Token is the final tie-breaker, so every pair is ordered.
            rooms.sort_unstable_by(|left, right| room_order(left, right));
        }
        let next: Vec<_> = rooms.into_iter().map(|room| room.token.clone()).collect();
        let delta = ListDelta::between(&self.visible, &next, changed);
        self.visible = next;
        delta
    }
}

impl RoomFilter {
    fn accepts(self, room: &Conversation) -> bool {
        if room.is_archived != (self == Self::Archived) {
            return false;
        }
        match self {
            Self::Unread => room.unread_message_count > 0,
            Self::Mentions => room.has_unread_mention,
            Self::Favourites => room.is_favorite,
            Self::Archived | Self::All => true,
        }
    }
}

// Only changes that affect the meaning or availability of a room action
// invalidate an open confirmation. New previews and receipts are harmless.
fn same_action_context(a: &Conversation, b: &Conversation) -> bool {
    a.participant_type == b.participant_type
        && a.permissions == b.permissions
        && a.read_only_state == b.read_only_state
        && a.display_name == b.display_name
        && a.name == b.name
        && a.room_type == b.room_type
        && a.object_type == b.object_type
        && a.is_public == b.is_public
        && a.has_password == b.has_password
        && a.description == b.description
        && a.lobby_state == b.lobby_state
        && a.message_expiration == b.message_expiration
        && a.listable_scope == b.listable_scope
        && a.can_delete_conversation == b.can_delete_conversation
        && a.can_leave_conversation == b.can_leave_conversation
        && a.is_sensitive == b.is_sensitive
}

fn advance_common_read(room: &mut Conversation, candidate: Option<&str>) -> bool {
    let Some(id) = candidate else { return false };
    if !id_before(&room.last_common_read_message_id, id) || !is_common_read_position(id) {
        return false;
    }
    id.clone_into(&mut room.last_common_read_message_id);
    true
}

fn merge_live(old: &Conversation, new: &mut Conversation, live: Option<&LiveRoom>) {
    let last = new
        .last_message
        .as_ref()
        .map_or("", |last| last.id.as_str());
    // The count belongs to the incoming summary. A newer local preview
    // below must not inherit that old badge.
    if let Some(through) = live.and_then(|l| l.read_through)
        && parse_object_id(last).is_some_and(|id| id <= through)
    {
        new.unread_message_count = 0;
        new.has_unread_mention = false;
    }
    if live
        .and_then(|l| l.summary.as_deref())
        .is_some_and(|watermark| !id_before(watermark, last))
    {
        new.last_message_preview
            .clone_from(&old.last_message_preview);
        new.last_message.clone_from(&old.last_message);
        new.last_activity = old.last_activity;
        new.last_message_notifies = old.last_message_notifies;
        new.last_message_parameters
            .clone_from(&old.last_message_parameters);
    }
    if id_before(
        &new.last_common_read_message_id,
        &old.last_common_read_message_id,
    ) {
        new.last_common_read_message_id
            .clone_from(&old.last_common_read_message_id);
    }
}

/// Membership identifiers can change even when a server reuses the room token.
pub(crate) fn membership(room: &Conversation) -> [&str; 4] {
    [
        &room.id,
        &room.attendee_id,
        &room.actor_type,
        &room.actor_id,
    ]
}

/// Parse Talk's participantType string the same way the reference does
/// (trimmed integer or case-insensitive role name).
pub(crate) fn participant_type(value: &str) -> i32 {
    let trimmed = value.trim();
    if let Ok(value) = trimmed.parse::<i32>() {
        return value;
    }
    match trimmed.to_ascii_lowercase().as_str() {
        "owner" => 1,
        "moderator" => 2,
        "user" => 3,
        "guest" => 4,
        "user_self_joined" | "public_link_user" | "user_following_public_link" => 5,
        "guest_moderator" => 6,
        _ => 0,
    }
}

/// Moderators may still access a lobby; users and guests must wait.
pub(crate) fn lobby_blocked(room: &Conversation) -> bool {
    room.lobby_state == "1" && !matches!(participant_type(&room.participant_type), 1 | 2 | 6)
}

fn room_order(left: &Conversation, right: &Conversation) -> Ordering {
    right
        .is_favorite
        .cmp(&left.is_favorite)
        .then_with(|| {
            right
                .last_activity
                .unwrap_or(i64::MIN)
                .cmp(&left.last_activity.unwrap_or(i64::MIN))
        })
        .then_with(|| left.token.cmp(&right.token))
}

fn clear_summary(room: &mut Conversation) -> bool {
    let changed = !room.last_message_preview.is_empty()
        || room.last_message.is_some()
        || room.last_message_notifies
        || !room.last_message_parameters.is_empty();
    room.last_message_preview.clear();
    room.last_message = None;
    room.last_message_notifies = false;
    room.last_message_parameters.clear();
    changed
}

fn apply_summary(room: &mut Conversation, message: Option<&Message>) -> bool {
    let Some(message) = message.filter(|message| !message.deleted) else {
        return clear_summary(room);
    };
    let reference = summary_reference(message);
    let activity = message.timestamp;
    let changed = room.last_message_preview != reference.text
        || room.last_message.as_ref() != Some(&reference)
        || (activity.is_some() && room.last_activity != activity)
        || room.last_message_notifies
        || room.last_message_parameters != message.message_parameters;
    if !changed {
        return false;
    }
    room.last_message_preview.clone_from(&reference.text);
    room.last_message = Some(reference);
    if activity.is_some() {
        room.last_activity = activity;
    }
    room.last_message_notifies = false;
    room.last_message_parameters
        .clone_from(&message.message_parameters);
    true
}

fn summary_reference(message: &Message) -> MessageReference {
    let mut reference = MessageReference::default();
    reference.id = message.id.clone();
    reference.conversation_token = message.conversation_token.clone();
    reference.timestamp = message.timestamp;
    reference.actor_type = message.actor_type.clone();
    reference.author_id = message.author_id.clone();
    reference.author_display_name = message.author_display_name.clone();
    reference.file_only_count = message.file_only_count();
    reference.text = file_summary(reference.file_only_count)
        .unwrap_or(&message.text)
        .to_owned();
    reference.system_message = message.system_message;
    reference.system_message_type = message.system_message_type.clone();
    reference.message_type = message.message_type.clone();
    reference.deleted = message.deleted;
    reference.is_replyable = message.is_replyable;
    reference.reference_id = message.reference_id.clone();
    reference.text_may_be_truncated = message.text_may_be_truncated;
    reference
}

fn normalize_conversation_preview(room: &mut Conversation, restricted: bool) {
    if restricted {
        clear_summary(room);
        room.last_common_read_message_id.clear();
        return;
    }
    if room.last_message.as_ref().is_some_and(|last| last.deleted) {
        let retained = room.last_message.as_ref().and_then(|last| {
            let same_room =
                last.conversation_token.is_empty() || last.conversation_token == room.token;
            same_room.then(|| parse_object_id(&last.id)).flatten()
        });
        if let Some(id) = retained {
            let mut tombstone = MessageReference::default();
            tombstone.id = id.to_string();
            tombstone.deleted = true;
            room.last_message = Some(tombstone);
            room.last_message_preview.clear();
            room.last_message_parameters.clear();
            room.last_message_notifies = false;
        } else {
            clear_summary(room);
        }
        return;
    }
    if let Some(last) = room.last_message.as_mut()
        && let Some(summary) = reference_file_summary(last)
    {
        last.text = summary.to_owned();
        room.last_message_preview = summary.to_owned();
    }
}
