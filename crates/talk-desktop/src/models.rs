//! Lazy Slint list models backed by one live `Session`.
//!
//! The core mutates its session before publishing a delta. Models read the
//! same session and cache only row IDs for Slint notifications. Each row
//! value is projected from the session on demand in `row_data`.

use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashSet};
use std::rc::Rc;

use slint::{Model, ModelNotify, ModelRc, ModelTracker, SharedString, VecModel};
use talk_api::{Conversation, Message, NotificationLevel, Poll};
use talk_core::application::{SessionView, editable, own_message};
use talk_core::session::{SelectionId, Session, Update};
use talk_core::timeline::{
    ListChange, ListDelta, Timeline, authored_by, file_summary, id_cmp, reference_file_summary,
};

use crate::generated::desktop::MessageGroup;
use crate::{Channel, Desktop, Detail, Post};

pub mod text;

#[cfg(test)]
mod tests;

fn row_ids(session: &Session) -> impl ExactSizeIterator<Item = &String> + Clone {
    session.timeline().rows().iter().map(|row| &row.id)
}

fn model_details(details: Vec<Detail>) -> ModelRc<Detail> {
    if details.is_empty() {
        ModelRc::default()
    } else {
        ModelRc::new(VecModel::from(details))
    }
}

fn replace_ids<'a>(
    ids: &RefCell<Vec<String>>,
    next: impl ExactSizeIterator<Item = &'a String> + Clone,
) -> bool {
    let mut current = ids.borrow_mut();
    if current.len() == next.len() && current.iter().eq(next.clone()) {
        return false;
    }
    *current = next.cloned().collect();
    true
}

/// Move incoming IDs into the model. End each borrow before notifying
/// listeners, which may read the model midway through a multi-step delta.
/// Return false on a mismatch so the caller reloads the authoritative list.
fn apply_changes(
    ids: &RefCell<Vec<String>>,
    notify: &ModelNotify,
    delta: ListDelta,
    adjacent: bool,
) -> bool {
    for change in delta.changes {
        let next = match change {
            ListChange::Remove { at, count } => {
                if count == 0 {
                    continue;
                }
                {
                    let mut current = ids.borrow_mut();
                    if count > current.len().saturating_sub(at) {
                        return false;
                    }
                    current.drain(at..at + count);
                }
                notify.row_removed(at, count);
                at
            }
            ListChange::Insert { at, ids: inserted } => {
                let count = inserted.len();
                if count == 0 {
                    continue;
                }
                {
                    let mut current = ids.borrow_mut();
                    if at > current.len() {
                        return false;
                    }
                    if current.is_empty() {
                        *current = inserted;
                    } else {
                        current.splice(at..at, inserted);
                    }
                }
                notify.row_added(at, count);
                at + count
            }
            ListChange::Update { at, id } => {
                if ids.borrow().get(at) != Some(&id) {
                    return false;
                }
                notify.row_changed(at);
                at + 1
            }
        };
        if adjacent && next < ids.borrow().len() {
            notify.row_changed(next);
        }
    }
    true
}

pub(crate) fn peer_status(room: &Conversation) -> &'static str {
    if room.room_type == 1 {
        presence_label(&room.status)
    } else {
        ""
    }
}

fn presence_label(status: &str) -> &'static str {
    match status {
        "online" => "Online",
        "away" => "Away",
        "busy" => "Busy",
        "dnd" => "Do not disturb",
        "offline" => "Offline",
        _ => "",
    }
}

pub(crate) fn status_text(status: &str, icon: &str, message: &str) -> String {
    let label = presence_label(status);
    if icon.is_empty() && message.is_empty() {
        return label.to_owned();
    }
    let note = text::simplified(&format!("{icon} {message}"));
    match (label, note.as_str()) {
        ("", _) => note,
        (_, "") => label.to_owned(),
        _ => format!("{label} · {note}"),
    }
}

pub(crate) fn room_subtitle(room: &Conversation, now: i64) -> SharedString {
    if room.room_type == 1 {
        let subtitle = if room.status_clear_at.is_none_or(|end| end > now) {
            status_text(&room.status, &room.status_icon, &room.status_message)
        } else {
            peer_status(room).to_owned()
        };
        if !subtitle.is_empty() {
            return subtitle.into();
        }
    }
    text::simplified(&room.description).into()
}

pub(crate) fn avatar_key(session: &Session, room: &Conversation) -> SharedString {
    session
        .rooms()
        .revision(&room.token)
        .map(|rev| format!("{rev}:{}:{}", room.is_custom_avatar, room.avatar_version).into())
        .unwrap_or_default()
}

fn channel_row(session: &Session, room: &Conversation, now: i64) -> Channel {
    Channel {
        token: room.token.as_str().into(),
        status: if session.accessible(&room.token) {
            peer_status(room).into()
        } else {
            SharedString::default()
        },
        avatar_version: avatar_key(session, room),
        title: room.display_name.as_str().into(),
        initials: text::initials(&room.display_name).into(),
        preview: if room.is_sensitive {
            SharedString::default()
        } else {
            text::preview(&room.last_message_preview).into()
        },
        stamp: text::stamp(room.last_activity, now).into(),
        draft: false,
        unread: room.unread_message_count,
        favourite: room.is_favorite,
        mention: room.has_unread_mention,
        in_call: room.has_active_call,
        muted: room.notification_level == NotificationLevel::Never,
    }
}

pub(crate) use talk_core::application::{projected_system_message, replyable};

/// Display body used for rendering and for edit-target validation.
pub fn message_body(message: &Message) -> String {
    display_body(message).into_owned()
}

pub(crate) fn display_body(message: &Message) -> Cow<'_, str> {
    let body = copy_body(message);
    if message.last_edited_timestamp.is_some() {
        format!("{body} (edited)").into()
    } else {
        body.into()
    }
}

pub(crate) fn copy_body(message: &Message) -> &str {
    let poll = message
        .poll
        .as_ref()
        .filter(|poll| !poll.id.is_empty() && !poll.question.is_empty());
    if message.deleted {
        "Message deleted"
    } else if let Some(poll) = poll {
        &poll.question
    } else if message.text.is_empty() || message.file_only_count() > 0 {
        ""
    } else {
        &message.text
    }
}

/// Text-only views and notifications have no attachment cards.
pub(crate) fn message_summary(message: &Message) -> String {
    file_summary(message.file_only_count()).map_or_else(|| message_body(message), str::to_owned)
}

pub(crate) fn attachment_label(label: &str) -> &str {
    if label.trim().is_empty() {
        "Attachment"
    } else {
        label
    }
}

fn search_match<'a>(message: &'a Message, term: &str) -> Option<&'a str> {
    if message.deleted {
        return None;
    }
    std::iter::once(copy_body(message))
        .chain(message.file_parameters().map(|file| file.label.as_str()))
        .find(|label| label.contains(term) || label.to_lowercase().contains(term))
}

pub(crate) fn loaded_matches<'a>(
    timeline: &'a Timeline,
    term: &'a str,
) -> impl Iterator<Item = (&'a Message, &'a str)> {
    timeline
        .rows()
        .iter()
        .rev()
        .filter_map(move |msg| search_match(msg, term).map(|label| (msg, label)))
}

/// A provider hit might have arrived in chat since the initial local search.
/// Prefer the live message (including renamed files) to its indexed snippet.
pub(crate) fn additional_matches<'a>(
    timeline: &'a Timeline,
    hits: &'a [Message],
    term: &'a str,
    mut displayed: HashSet<String>,
) -> impl Iterator<Item = (&'a Message, &'a str)> {
    hits.iter().filter_map(move |hit| {
        if hit.deleted || displayed.contains(&hit.id) {
            return None;
        }
        let row = match timeline.get(&hit.id) {
            Some(msg) => (msg, search_match(msg, term)?),
            None if timeline.allows_snippet(&hit.id) => (hit, hit.text.as_str()),
            None => return None,
        };
        displayed.insert(hit.id.clone());
        Some(row)
    })
}

fn reaction_summary(message: &Message) -> (&BTreeMap<String, i32>, &[String]) {
    let is_reaction = matches!(
        message.system_message_type.as_str(),
        "reaction" | "reaction_deleted" | "reaction_revoked"
    );
    if is_reaction
        && let Some(parent) = message.parent.as_ref()
        && let Some(reactions) = parent.reactions.as_ref()
    {
        return (reactions, parent.reactions_self.as_slice());
    }
    (&message.reactions, message.reactions_self.as_slice())
}

fn reaction_details(message: &Message) -> Vec<Detail> {
    let (counts, own) = reaction_summary(message);
    let total = counts.values().filter(|count| **count > 0).count();
    let mut details = Vec::with_capacity(total.min(4));
    for (emoji, count) in counts {
        if *count <= 0 {
            continue;
        }
        if details.len() == 3 && total > 4 {
            details.push(Detail {
                kind: "more".into(),
                key: SharedString::default(),
                title: format!("+{}", total - 3).into(),
                hint: SharedString::default(),
                selected: false,
            });
            break;
        }
        details.push(Detail {
            kind: "reaction".into(),
            key: emoji.as_str().into(),
            title: format!("{emoji} {count}").into(),
            hint: SharedString::default(),
            selected: own.iter().any(|candidate| candidate == emoji),
        });
    }
    details
}

fn projected_quote(message: &Message) -> Option<(SharedString, SharedString)> {
    let parent = message.parent.as_ref()?;
    if message.deleted || parent.deleted {
        return None;
    }
    let parent_text = reference_file_summary(parent).unwrap_or(&parent.text);
    if parent_text.is_empty() {
        return None;
    }
    let label = format!(
        "{}: {}",
        parent.author_display_name,
        text::preview(parent_text)
    );
    Some((label.into(), parent.id.as_str().into()))
}

fn poll_status(poll: &Poll) -> &'static str {
    if poll.draft {
        "draft"
    } else if poll.status == 0 {
        "open"
    } else if poll.status == 1 {
        "closed"
    } else {
        ""
    }
}

fn poll_cards(details: &mut Vec<Detail>, poll: &Poll) {
    let status = poll_status(poll);
    let closed = status == "closed";
    let hidden = !closed && poll.result_mode == 1;
    let title = if closed {
        "Closed"
    } else if status == "draft" {
        "Draft"
    } else if poll.max_votes == 1 {
        "Single answer"
    } else {
        "Multiple answers"
    };
    let hint = if poll.options.is_empty() {
        "Load poll".to_owned()
    } else if hidden {
        "Results hidden".to_owned()
    } else if poll.num_voters == 1 {
        "1 voter".to_owned()
    } else {
        format!("{} voters", poll.num_voters)
    };
    details.push(Detail {
        kind: "poll".into(),
        key: poll.id.as_str().into(),
        title: title.into(),
        hint: hint.into(),
        selected: false,
    });
    for (index, text) in poll.options.iter().enumerate() {
        let id = index as i32;
        let votes = poll.votes.get(&id).copied().unwrap_or(0);
        let hint = if hidden {
            String::new()
        } else if votes == 1 {
            "1 vote".to_owned()
        } else {
            format!("{votes} votes")
        };
        details.push(Detail {
            kind: "option".into(),
            key: id.to_string().into(),
            title: text.as_str().into(),
            hint: hint.into(),
            selected: poll.voted_self.contains(&id),
        });
    }
}

fn card_details(message: &Message) -> ModelRc<Detail> {
    if message.deleted {
        return ModelRc::default();
    }
    let poll = message.poll.as_ref().filter(|poll| !poll.id.is_empty());
    if poll.is_none() && message.file_parameters().next().is_none() {
        return ModelRc::default();
    }
    let mut details = Vec::new();
    for parameter in message.file_parameters() {
        let mut hint = parameter.mimetype.clone();
        if let Some(size) = parameter.size.filter(|size| *size >= 0) {
            if !hint.is_empty() {
                hint.push_str(" · ");
            }
            hint.push_str(&text::size_label(size));
        }
        let preview = parameter.is_image() && !parameter.id.is_empty();
        let video =
            cfg!(native_media) && parameter.video_path.is_some() && !parameter.id.is_empty();
        details.push(Detail {
            kind: if video {
                "video"
            } else if preview {
                "preview"
            } else {
                "file"
            }
            .into(),
            key: parameter.id.as_str().into(),
            title: attachment_label(&parameter.label).into(),
            hint: hint.into(),
            selected: false,
        });
    }
    if let Some(poll) = poll {
        poll_cards(&mut details, poll);
    }
    model_details(details)
}

fn message_group(
    previous: Option<&Message>,
    actor_type: &str,
    author: &str,
    timestamp: Option<i64>,
    date: Option<chrono::NaiveDate>,
) -> MessageGroup {
    let Some(previous) = previous else {
        return MessageGroup::NewDay;
    };
    if text::local_date(previous.timestamp) != date {
        return MessageGroup::NewDay;
    }
    let long_gap = matches!((previous.timestamp, timestamp),
        (Some(last), Some(now)) if now.saturating_sub(last) > 5 * 60);
    if !authored_by(previous, actor_type, author) || projected_system_message(previous) || long_gap
    {
        MessageGroup::Separate
    } else {
        MessageGroup::Continued
    }
}

pub(crate) fn sending_group(session: &Session, now: i64) -> MessageGroup {
    message_group(
        session.timeline().rows().last(),
        "users",
        &session.account().user_id,
        Some(now),
        text::local_date(Some(now)),
    )
}

pub(crate) fn post_row(
    index: usize,
    message: &Message,
    previous: Option<&Message>,
    divider_after: &str,
    user_id: &str,
    now: i64,
) -> Post {
    let deleted = message.deleted;
    let system = projected_system_message(message);
    let poll = message.poll.as_ref();
    let poll_active = !deleted && poll.is_some_and(|poll| !poll.id.is_empty());
    let (date, stamp) = text::message_time(message.timestamp);
    let group = message_group(
        if index == 0 { None } else { previous },
        &message.actor_type,
        &message.author_id,
        message.timestamp,
        date,
    );
    let unread = !divider_after.is_empty()
        && index > 0
        && previous.is_some_and(|row| row.id == divider_after);
    let grouped = !system && !unread && group == MessageGroup::Continued;
    let day = if group == MessageGroup::NewDay {
        match (date, text::local_date(Some(now))) {
            (Some(date), Some(today)) => text::day_label(date, today),
            _ => String::new(),
        }
    } else {
        String::new()
    };
    let pending_poll = match poll {
        Some(poll) if poll_active && poll.options.is_empty() => poll.id.clone(),
        _ => String::new(),
    };
    let reactions = if deleted {
        ModelRc::default()
    } else {
        model_details(reaction_details(message))
    };
    let cards = card_details(message);
    let (quote, quote_key) = projected_quote(message).unwrap_or_default();
    Post {
        key: message.id.as_str().into(),
        author: message.author_display_name.as_str().into(),
        initials: text::initials(&message.author_display_name).into(),
        body: display_body(message).as_ref().into(),
        stamp: stamp.into(),
        quote,
        quote_key,
        reactions,
        cards,
        pending_poll: pending_poll.into(),
        day: day.into(),
        own: own_message(message, user_id),
        system,
        grouped,
        unread,
        actionable: !system && !deleted,
        replyable: replyable(message),
        editable: editable(message, user_id),
    }
}

/// Lazy room rows. The draft markers contain only tokens and access revisions.
pub struct RoomModel {
    session: SessionView,
    ids: RefCell<Vec<String>>,
    drafts: RefCell<BTreeMap<String, u64>>,
    notify: ModelNotify,
}

impl RoomModel {
    pub(crate) fn index_of(&self, token: &str) -> Option<usize> {
        self.ids.borrow().iter().position(|id| id == token)
    }

    pub(crate) fn unread_at(&self, row: usize) -> bool {
        let ids = self.ids.borrow();
        let session = self.session.borrow();
        ids.get(row)
            .and_then(|id| session.room(id))
            .is_some_and(|room| room.unread_message_count > 0)
    }

    /// Create a room model whose cached ids start from the session snapshot.
    pub fn new(session: SessionView) -> Rc<Self> {
        let ids = session.borrow().rooms().visible_tokens().to_vec();
        Self::from_ids(session, ids, BTreeMap::new())
    }

    pub(crate) fn dashboard(
        session: SessionView,
        drafts: BTreeMap<String, u64>,
    ) -> ModelRc<Channel> {
        let ids = session
            .borrow()
            .rooms()
            .dashboard_including(|token| drafts.contains_key(token))
            .into_iter()
            .map(|r| r.token.clone())
            .collect();
        Self::from_ids(session, ids, drafts).into()
    }

    fn from_ids(session: SessionView, ids: Vec<String>, drafts: BTreeMap<String, u64>) -> Rc<Self> {
        Rc::new(Self {
            session,
            ids: RefCell::new(ids),
            drafts: RefCell::new(drafts),
            notify: ModelNotify::default(),
        })
    }

    fn reload(&self) {
        let changed = replace_ids(
            &self.ids,
            self.session.borrow().rooms().visible_tokens().iter(),
        );
        if changed || !self.ids.borrow().is_empty() {
            self.notify.reset();
        }
    }

    /// Apply a room `ListDelta` in order. Reset reloads visible tokens from
    /// the session; any nonempty list produces a reset so changed room content
    /// with coincident tokens cannot stay stale, while empty transitions stay
    /// silent.
    pub fn apply(&self, delta: ListDelta) {
        if delta.reset || !apply_changes(&self.ids, &self.notify, delta, false) {
            self.reload();
        }
    }

    /// Drop cached tokens and notify a reset only when the model was nonempty.
    pub fn clear(&self) {
        self.drafts.borrow_mut().clear();
        if !self.ids.take().is_empty() {
            self.notify.reset();
        }
    }
}

impl Model for RoomModel {
    type Data = Channel;

    fn row_count(&self) -> usize {
        self.ids.borrow().len()
    }

    fn row_data(&self, row: usize) -> Option<Channel> {
        let ids = self.ids.borrow();
        let token = ids.get(row)?;
        let session = self.session.borrow();
        let Some(room) = session.rooms().room(token) else {
            return Some(Channel::default());
        };
        let mut channel = channel_row(&session, room, text::now_timestamp());
        channel.draft = self
            .drafts
            .borrow()
            .get(token)
            .is_some_and(|&rev| session.rooms().revision(token) == Some(rev));
        Some(channel)
    }

    fn model_tracker(&self) -> &dyn ModelTracker {
        &self.notify
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// Lazy, live message list model. Caches visible row ids and the read-at-open
/// boundary only; row data is projected from the session on demand.
pub struct MessageModel {
    session: SessionView,
    ids: RefCell<Vec<String>>,
    read_at_open: RefCell<String>,
    divider_after: RefCell<String>,
    selection: Cell<Option<SelectionId>>,
    notify: ModelNotify,
}

impl MessageModel {
    /// Create a message model whose cached ids start from the session snapshot.
    pub fn new(session: SessionView) -> Rc<Self> {
        let (ids, selection) = {
            let session = session.borrow();
            (row_ids(&session).cloned().collect(), session.selection())
        };
        Rc::new(Self {
            session,
            ids: RefCell::new(ids),
            read_at_open: RefCell::new(String::new()),
            divider_after: RefCell::new(String::new()),
            selection: Cell::new(selection),
            notify: ModelNotify::default(),
        })
    }

    fn reload(&self, marker: Option<String>) {
        let (ids_changed, next_selection) = {
            let session = self.session.borrow();
            (
                replace_ids(&self.ids, row_ids(&session)),
                session.selection(),
            )
        };
        let has_rows = ids_changed || !self.ids.borrow().is_empty();
        let changed = self.selection.replace(next_selection) != next_selection;
        let reset = ids_changed || changed || marker.is_none();
        if let Some(marker) = marker {
            *self.read_at_open.borrow_mut() = marker;
        } else if changed {
            self.read_at_open.borrow_mut().clear();
        }
        self.update_divider(!reset);
        if reset && has_rows {
            self.notify.reset();
        }
    }

    /// Apply a row `ListDelta` in order. Reset reloads ids and selection from
    /// the session; any nonempty timeline produces a reset so coincident ids
    /// or changed content cannot keep stale rows, while empty transitions stay
    /// silent. Adjacent rows are invalidated after inserts, removals and
    /// updates because their day, grouping or unread boundary depends on the
    /// preceding row.
    pub fn apply(&self, delta: ListDelta) {
        if !delta.reset && !delta.changes.is_empty() {
            self.update_divider(true);
        }
        if delta.reset || !apply_changes(&self.ids, &self.notify, delta, true) {
            self.reload(None);
        }
    }

    pub(crate) fn changed_row(&self, index: usize) {
        self.notify.row_changed(index);
    }

    /// Replace the selection and marker before publishing either to Slint.
    pub fn reload_with_marker(&self, id: impl Into<String>) {
        self.reload(Some(id.into()));
    }

    /// Keep the read position stable. Our own posts can extend the group
    /// before the divider, even when they arrive in a later poll.
    pub fn set_read_at_open(&self, id: impl Into<String>) {
        *self.read_at_open.borrow_mut() = id.into();
        self.update_divider(true);
    }

    fn update_divider(&self, notify: bool) {
        let rows = {
            let session = self.session.borrow();
            let timeline = session.timeline();
            let read = self.read_at_open.borrow();
            let after = timeline
                .row_index(&read)
                .and_then(|i| {
                    timeline.rows()[i + 1..]
                        .iter()
                        .take_while(|row| own_message(row, &session.account().user_id))
                        .last()
                })
                .map_or(read.as_str(), |m| m.id.as_str());
            let mut previous = self.divider_after.borrow_mut();
            if *previous == after {
                return;
            }
            let old = std::mem::replace(&mut *previous, after.to_owned());
            if !notify {
                return;
            }
            // The delta already refreshes new rows and changed neighbours.
            let ids = self.ids.borrow();
            [old.as_str(), after].map(|id| {
                let i = ids.binary_search_by(|key| id_cmp(key, id)).ok()?;
                let j = timeline.row_index(id)?;
                (*ids.get(i + 1)? == timeline.rows().get(j + 1)?.id).then_some(i + 1)
            })
        };
        for row in rows.into_iter().flatten() {
            self.notify.row_changed(row);
        }
    }

    /// Drop cached ids, selection and marker; notify a reset if nonempty.
    pub fn clear(&self) {
        let had_rows = !self.ids.take().is_empty();
        *self.read_at_open.borrow_mut() = String::new();
        *self.divider_after.borrow_mut() = String::new();
        self.selection.set(None);
        if had_rows {
            self.notify.reset();
        }
    }
}

impl Model for MessageModel {
    type Data = Post;

    fn row_count(&self) -> usize {
        self.ids.borrow().len()
    }

    fn row_data(&self, row: usize) -> Option<Post> {
        let ids = self.ids.borrow();
        let id = ids.get(row)?;
        let previous_id = row.checked_sub(1).and_then(|index| ids.get(index));
        let divider_after = self.divider_after.borrow();
        let session = self.session.borrow();
        let timeline = session.timeline();
        // A listener can read midway through a multi-step delta. Only use
        // the direct index when it still denotes the requested message.
        let lookup = |index: usize, key: &str| {
            timeline
                .rows()
                .get(index)
                .filter(|message| message.id == key)
                .or_else(|| timeline.get(key))
        };
        let Some(message) = lookup(row, id) else {
            return Some(Post::default());
        };
        let previous = match previous_id {
            Some(previous_id) => match lookup(row - 1, previous_id) {
                Some(previous) => Some(previous),
                None => return Some(Post::default()),
            },
            None => None,
        };
        Some(post_row(
            row,
            message,
            previous,
            divider_after.as_str(),
            &session.account().user_id,
            text::now_timestamp(),
        ))
    }

    fn model_tracker(&self) -> &dyn ModelTracker {
        &self.notify
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// Owns the two live list models for one session generation.
pub struct Models {
    rooms: Rc<RoomModel>,
    messages: Rc<MessageModel>,
}

impl Models {
    /// Create both models backed by the same live session owner.
    pub fn new(session: impl Into<SessionView>) -> Self {
        let session = session.into();
        let rooms = RoomModel::new(session.clone());
        let messages = MessageModel::new(session);
        Self { rooms, messages }
    }

    /// Live Slint handle for the room list.
    pub fn room_handle(&self) -> ModelRc<Channel> {
        ModelRc::from(self.rooms.clone())
    }

    pub(crate) fn set_drafts(&self, drafts: BTreeMap<String, u64>) {
        let previous = self.rooms.drafts.replace(drafts);
        let changed: Vec<_> = {
            let current = self.rooms.drafts.borrow();
            if previous == *current {
                return;
            }
            self.rooms
                .ids
                .borrow()
                .iter()
                .enumerate()
                .filter_map(|(i, token)| (previous.get(token) != current.get(token)).then_some(i))
                .collect()
        };
        for i in changed {
            self.rooms.notify.row_changed(i);
        }
    }

    /// Before publishing a live delta, the model still knows the previous
    /// tail. Keep the first incoming post below the reader until it is lost
    /// or the reader catches up.
    pub(crate) fn first_incoming(&self, first: &str) -> SharedString {
        let session = self.messages.session.borrow();
        let rows = session.timeline().rows();
        let start = if first.is_empty() {
            let ids = self.messages.ids.borrow();
            let Some(tail) = ids.last() else {
                return SharedString::new();
            };
            rows.partition_point(|row| id_cmp(&row.id, tail).is_le())
        } else {
            rows.partition_point(|row| id_cmp(&row.id, first).is_lt())
        };
        rows[start..]
            .iter()
            .find(|row| {
                !row.deleted
                    && !own_message(row, &session.account().user_id)
                    && !projected_system_message(row)
            })
            .map_or_else(SharedString::new, |row| row.id.as_str().into())
    }

    pub(crate) fn changed_row(&self, index: usize) {
        self.messages.changed_row(index);
    }

    /// Live Slint handle for the message list.
    pub fn message_handle(&self) -> ModelRc<Post> {
        ModelRc::from(self.messages.clone())
    }

    /// Attach the live model handles to the generated Desktop properties.
    pub fn attach(&self, desktop: &Desktop) {
        desktop.on_seen_through(|id, seen| talk_core::sync::seen_through(&id, &seen));
        // Only visible delegates need Markdown. Key lookups and offscreen
        // search context rows can use the original body without parsing it.
        desktop.on_render_body(|body| text::rich_text(&body));
        desktop.set_rooms(self.room_handle());
        desktop.set_messages(self.message_handle());
    }

    /// Detach the UI from both models and clear cached row identities.
    pub fn detach(&self, desktop: &Desktop) {
        desktop.set_rooms(ModelRc::default());
        desktop.set_messages(ModelRc::default());
        self.clear();
    }

    /// Apply a core room delta in order.
    pub fn apply_rooms(&self, delta: ListDelta) {
        self.rooms.apply(delta);
    }

    /// Apply a core row delta in order.
    pub fn apply_rows(&self, delta: ListDelta) {
        self.messages.apply(delta);
    }

    /// Apply both deltas when the caller must keep the original update.
    /// Live updates transfer the two lists directly.
    pub fn apply_update(&self, update: &Update) {
        self.apply_rooms(update.rooms.clone());
        self.apply_rows(update.rows.clone());
    }

    /// Atomically reload rows/selection and set the unread marker, for room
    /// selection transitions where the previous room's marker must never leak.
    pub fn reload_rows(&self, id: impl Into<String>) {
        self.messages.reload_with_marker(id);
    }

    /// Change the stable unread boundary shown by the message model.
    pub fn set_read_at_open(&self, id: impl Into<String>) {
        self.messages.set_read_at_open(id);
    }

    /// Retire the opening divider when caught up. If more messages arrived
    /// during the request, move it only as far as the acknowledged message.
    pub(crate) fn confirm_read(&self, through: &str) {
        let next = {
            let current = self.messages.read_at_open.borrow();
            if current.is_empty() || id_cmp(&current, through).is_ge() {
                return;
            }
            let session = self.messages.session.borrow();
            let rows = session.timeline().rows();
            let after = rows.partition_point(|row| id_cmp(&row.id, through).is_le());
            if after == 0 || after == rows.len() {
                String::new()
            } else {
                rows[after - 1].id.clone()
            }
        };
        self.set_read_at_open(next);
    }

    /// Clear both models without mutating the session.
    pub fn clear(&self) {
        self.rooms.clear();
        self.messages.clear();
    }
}
