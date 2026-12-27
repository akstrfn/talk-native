//! Reconciles Talk chat history into an ordered, deduplicated timeline.
//!
//! Each batch applies visible rows first, then hidden edit/deletion/reaction
//! events, and finally scrubs replies quoting deleted messages. Message ids
//! compare like decimal integers (length, then lexicographic), matching Talk.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;

use talk_api::{Message, MessageReference, Poll};

pub use crate::list::{ListChange, ListDelta};

/// Compare two message ids in Talk's numeric-string order.
pub fn id_cmp(left: &str, right: &str) -> Ordering {
    left.len().cmp(&right.len()).then_with(|| left.cmp(right))
}

/// True when `left` is numerically older than `right`.
pub fn id_before(left: &str, right: &str) -> bool {
    id_cmp(left, right) == Ordering::Less
}

/// IDs are scoped to the actor type. Older user posts can omit the type.
pub fn authored_by(message: &Message, actor_type: &str, id: &str) -> bool {
    fn kind(value: &str) -> &str {
        if value.is_empty() { "users" } else { value }
    }
    !id.is_empty() && message.author_id == id && kind(&message.actor_type) == kind(actor_type)
}

pub fn own_message(message: &Message, user: &str) -> bool {
    authored_by(message, "users", user)
}

/// File shares and polls may be encoded as events, but the timeline shows
/// them as authored posts with the same actions and receipts as text.
pub fn projected_system_message(message: &Message) -> bool {
    message.system_message
        && message.poll.is_none()
        && (message.deleted || message.file_parameters().next().is_none())
}

/// Result of reconciling one wire batch into a timeline.
#[derive(Clone, PartialEq, Eq, Default)]
pub struct ReconcileReport {
    pub delta: ListDelta,
    /// Visible row ids whose content or quote was updated.
    pub changed: Vec<String>,
    /// Message ids deleted or withdrawn in this batch.
    pub withdrawn: Vec<String>,
    pub first_wire_id: Option<String>,
    pub last_wire_id: Option<String>,
    pub hidden_only: bool,
    /// A live hidden event may invalidate an older page in flight.
    pub invalidates_older: bool,
    /// An overlapping or event-only refresh kept the loaded head.
    pub preserved_head: bool,
}

impl ReconcileReport {
    // Only surviving, previously visible rows can change a quote or menu.
    fn finish(mut self, rows: &[Message], withdrawn: Vec<String>) -> Self {
        self.withdrawn = withdrawn;
        for change in &self.delta.changes {
            if let ListChange::Update { at, id } = change
                && !rows[*at].deleted
            {
                self.changed.push(id.clone());
            }
        }
        self
    }

    fn for_batch(batch: &[Message]) -> Self {
        let (first_wire_id, last_wire_id) = wire_bounds(batch);
        Self {
            first_wire_id,
            last_wire_id,
            hidden_only: !batch.is_empty() && batch.iter().all(is_timeline_event),
            ..Self::default()
        }
    }
}

impl fmt::Debug for ReconcileReport {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ReconcileReport")
            .field("rows_changed", &!self.delta.is_empty())
            .field("changed", &self.changed.len())
            .field("withdrawn", &self.withdrawn.len())
            .field("hidden_only", &self.hidden_only)
            .field("preserved_head", &self.preserved_head)
            .finish()
    }
}

struct PendingEdit {
    text: String,
    text_may_be_truncated: bool,
    file_only_count: usize,
    timestamp: Option<i64>,
    event_id: String,
}

impl PendingEdit {
    fn newer_than(&self, old: &Self) -> bool {
        self.timestamp > old.timestamp
            || self.timestamp == old.timestamp && id_before(&old.event_id, &self.event_id)
    }

    fn apply(self, row: &mut Message) -> bool {
        let edited = self.timestamp.or(row.last_edited_timestamp).or(Some(0));
        if row.text == self.text
            && row.text_may_be_truncated == self.text_may_be_truncated
            && row.last_edited_timestamp == edited
        {
            return false;
        }
        row.text = self.text;
        row.text_may_be_truncated = self.text_may_be_truncated;
        row.last_edited_timestamp = edited;
        true
    }
}

struct ReactionSummary {
    reactions: BTreeMap<String, i32>,
    self_reactions: Vec<String>,
    event_id: String,
}

// Retain full mutations independently of the visible history. A missing edit
// must never let an older body through, even on a later page or warm revisit.
pub(crate) const MAX_PENDING_BYTES: usize = 4 * 1024 * 1024;
pub(crate) const MAX_WITHDRAWALS: usize = 4096;
const MAX_TRACKED_ID_BYTES: usize = 64;

#[derive(Default)]
struct PendingState {
    payload_bytes: usize,
    overflow: bool,
    reactions_limited: bool,
    compacted_through: Option<String>,
    exclude_long_ids: bool,
    deleted: BTreeSet<String>,
    edits: BTreeMap<String, PendingEdit>,
    reactions: BTreeMap<String, ReactionSummary>,
}

impl PendingState {
    fn reserve_payload(&mut self, cost: usize) -> bool {
        if cost > MAX_PENDING_BYTES - self.payload_bytes {
            self.overflow = true;
            return false;
        }
        self.payload_bytes += cost;
        true
    }

    fn suppressed(&self, id: &str) -> bool {
        self.deleted.contains(id)
            || (self.exclude_long_ids && id.len() > MAX_TRACKED_ID_BYTES)
            || self
                .compacted_through
                .as_deref()
                .is_some_and(|floor| !id_before(floor, id))
    }

    fn take_edit(&mut self, id: &str) -> Option<PendingEdit> {
        let (key, edit) = self.edits.remove_entry(id)?;
        self.payload_bytes -= edit_bytes(&key, &edit);
        Some(edit)
    }

    fn take_reactions(&mut self, id: &str) -> Option<ReactionSummary> {
        let (key, summary) = self.reactions.remove_entry(id)?;
        self.payload_bytes -= summary_bytes(&key, &summary);
        Some(summary)
    }

    fn withdraw(&mut self, id: &str, context: &mut EventContext) {
        self.take_edit(id);
        self.take_reactions(id);
        if self.deleted.contains(id) {
            return;
        }
        context.withdraw(id.to_owned());
        if self.suppressed(id) {
            return;
        }
        if id.len() > MAX_TRACKED_ID_BYTES {
            self.overflow = true;
            self.exclude_long_ids = true;
            context.compacted = true;
            return;
        }
        self.deleted.insert(id.to_owned());
        if self.deleted.len() > MAX_WITHDRAWALS {
            // Compact actual exclusions in numeric ID order, never a wire cursor.
            // Newer IDs remain exact. Already displayed rows stay in place.
            let mut ids: Vec<_> = self.deleted.iter().collect();
            let (_, floor, _) =
                ids.select_nth_unstable_by(MAX_WITHDRAWALS / 2, |a, b| id_cmp(a, b));
            let floor = (*floor).clone();
            self.deleted.retain(|id| id_before(&floor, id));
            self.overflow = true;
            self.compacted_through = Some(floor);
            context.compacted = true;
        }
    }
}

/// Ordered visible timeline owned by the session.
#[derive(Default)]
pub struct Timeline {
    // Per selection: an outdated search index cannot supersede observed edits.
    edited: BTreeSet<String>,
    rows: Vec<Message>,
    pending: PendingState,
    // Built on the first mutation affecting quotes. Offsets belong to this
    // active timeline only and are discarded whenever existing rows move.
    replies: Option<HashMap<String, Vec<usize>>>,
}

impl fmt::Debug for Timeline {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Timeline")
            .field("rows", &self.rows.len())
            .finish()
    }
}

impl Timeline {
    pub(crate) fn history_limited(&self) -> bool {
        self.pending.overflow
    }

    pub fn excluded_edits(&self) -> usize {
        self.edited.len()
    }

    fn split_batch(&mut self, batch: Vec<Message>) -> (Vec<Message>, Vec<Message>) {
        let mut events = Vec::new();
        let visible = batch
            .into_iter()
            .filter_map(|message| {
                if is_timeline_event(&message) {
                    if is_edit_event(&message)
                        && let Some(id) = event_target(&message)
                    {
                        self.exclude_edit(id);
                    }
                    events.push(message);
                    return None;
                }
                if message.id.is_empty() {
                    return None;
                }
                if message.last_edited_timestamp.is_some()
                    || self
                        .get(&message.id)
                        .is_some_and(|old| old.text != message.text)
                {
                    self.exclude_edit(&message.id);
                }
                Some(message)
            })
            .collect();
        (visible, events)
    }

    fn exclude_edit(&mut self, id: &str) {
        if id.len() <= MAX_TRACKED_ID_BYTES && self.edited.len() < MAX_EXCLUDED_EDITS {
            self.edited.insert(id.to_owned());
        }
    }

    /// A remote snippet is never authoritative for locally changed or withdrawn rows.
    pub fn allows_snippet(&self, id: &str) -> bool {
        id.len() <= MAX_TRACKED_ID_BYTES
            && self.edited.len() < MAX_EXCLUDED_EDITS
            && !self.edited.contains(id)
            && !self.pending.suppressed(id)
            && !self.pending.edits.contains_key(id)
            && !self
                .get(id)
                .is_some_and(|m| m.deleted || m.last_edited_timestamp.is_some())
    }

    pub fn context_rows(&self, page: Vec<Message>) -> Vec<Message> {
        let mut context = Self::default();
        context.replace_recent(page);
        context.rows.retain_mut(|msg| {
            if msg.deleted || !self.allows_snippet(&msg.id) {
                return false;
            }
            if msg
                .parent
                .as_ref()
                .is_some_and(|p| !self.allows_snippet(&p.id))
            {
                msg.parent = None;
            }
            true
        });
        context.rows
    }

    pub(crate) fn update_poll(&mut self, id: &str, poll: talk_api::Poll) -> Option<usize> {
        let index = self.row_index(id)?;
        let row = &mut self.rows[index];
        let current = row.poll.as_deref_mut()?;
        if row.deleted
            || poll.id.is_empty()
            || current.id != poll.id
            || !poll.has_settings
            || poll.draft
            || !(0..=1).contains(&poll.status)
            || !(0..=1).contains(&poll.result_mode)
            || poll.max_votes < 0
            || poll.question.is_empty()
            || poll.options.len() < 2
            || poll.options.iter().any(String::is_empty)
            || (current.status == 1 && poll.status != 1)
            || *current == poll
        {
            return None;
        }
        *current = poll;
        Some(index)
    }

    pub(crate) fn into_rows(self) -> Vec<Message> {
        self.rows
    }

    pub fn rows(&self) -> &[Message] {
        &self.rows
    }

    pub fn len(&self) -> usize {
        self.rows.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    pub fn get(&self, id: &str) -> Option<&Message> {
        self.row_index(id).map(|index| &self.rows[index])
    }

    pub fn row_index(&self, id: &str) -> Option<usize> {
        find_row(&self.rows, id)
    }

    pub fn first_id(&self) -> Option<&str> {
        self.rows.first().map(|row| row.id.as_str())
    }

    pub fn last_id(&self) -> Option<&str> {
        self.rows.last().map(|row| row.id.as_str())
    }

    /// Last row used for sidebar summaries; a deleted tombstone clears it.
    pub fn tail_for_summary(&self) -> Option<&Message> {
        self.rows.last().filter(|row| !row.deleted)
    }

    /// Keep hidden mutations with the tail, but discard search exclusions
    /// that belong only to the outgoing selection.
    pub(crate) fn cache_tail(&mut self, limit: usize) {
        self.edited.clear();
        self.replies = None;
        if self.rows.len() > limit {
            self.rows = self.rows.split_off(self.rows.len() - limit);
        } else {
            self.rows.shrink_to_fit();
        }
    }

    pub(crate) fn cache_bytes(&self) -> usize {
        self.rows.iter().map(message_bytes).sum::<usize>() + pending_bytes(&self.pending)
    }

    /// Replace the timeline with an authoritative recent history snapshot.
    /// When the recent batch verifiably overlaps the loaded tail and older
    /// rows are loaded, the older head and pagination anchor are preserved.
    pub(crate) fn replace_recent(&mut self, batch: Vec<Message>) -> ReconcileReport {
        let mut report = ReconcileReport::for_batch(&batch);
        let (visible, events) = self.split_batch(batch);
        // Events describe mutations, not a replacement range. A genuinely
        // empty history still clears the timeline below.
        if report.hidden_only {
            report.preserved_head = !self.rows.is_empty();
            return self.merge(visible, events, EventContext::default(), report, None);
        }
        let first = visible
            .iter()
            .map(|row| row.id.as_str())
            .min_by(|a, b| id_cmp(a, b));
        let cut = first.map_or(0, |id| {
            self.rows.partition_point(|row| id_before(&row.id, id))
        });
        report.preserved_head =
            cut > 0 && visible.iter().any(|row| self.row_index(&row.id).is_some());
        let keep = if report.preserved_head { cut } else { 0 };
        let page = dedupe_visible(visible, self, false);
        if events.is_empty() && self.rows[keep..] == page {
            return report;
        }
        let replaced = if keep > 0 {
            self.rows.split_off(keep)
        } else {
            std::mem::take(&mut self.rows)
        };
        self.merge(
            page,
            events,
            EventContext::default(),
            report,
            Some(&replaced),
        )
    }

    pub(crate) fn apply_incremental(&mut self, batch: Vec<Message>) -> ReconcileReport {
        let report = ReconcileReport::for_batch(&batch);
        let (visible, events) = self.split_batch(batch);
        let page = dedupe_visible(visible, self, false);
        if events.is_empty() && self.rows.ends_with(&page) {
            return report;
        }
        self.merge(page, events, EventContext::default(), report, None)
    }

    /// Events on an older page may affect its own rows and quotes, but must
    /// never delete, edit or react to a newer live row.
    pub(crate) fn apply_older(&mut self, batch: Vec<Message>) -> ReconcileReport {
        let report = ReconcileReport::for_batch(&batch);
        let (visible, events) = self.split_batch(batch);
        let mut context = EventContext::default();
        let mut page = dedupe_visible(visible, self, true);
        for event in events {
            // Once a newer summary was lost, older events cannot safely
            // reconstruct reactions, even when their target is on this page.
            if self.pending.reactions_limited && is_reaction_event(&event) {
                continue;
            }
            if event_target(&event).is_some_and(|id| self.row_index(id).is_none()) {
                apply_event(&mut page, &mut self.pending, event, &mut context);
            }
        }
        for row in &mut page {
            if self.pending.reactions_limited {
                row.reactions.clear();
                row.reactions_self.clear();
            }
            if row.deleted {
                context.withdraw(row.id.clone());
            }
        }
        self.merge(page, Vec::new(), context, report, None)
    }

    /// Acknowledgements never overwrite live rows or advance wire cursors.
    pub(crate) fn append_ack(&mut self, mut message: Message) -> ReconcileReport {
        if message.id.is_empty()
            || is_timeline_event(&message)
            || self.row_index(&message.id).is_some()
            || self.pending.suppressed(&message.id)
        {
            return ReconcileReport::default();
        }
        normalize_message(&mut message);
        let report = ReconcileReport {
            first_wire_id: Some(message.id.clone()),
            ..Default::default()
        };
        let mut report = self.merge(
            vec![message],
            Vec::new(),
            EventContext::default(),
            report,
            None,
        );
        report.last_wire_id = self.last_id().map(ToOwned::to_owned);
        report
    }

    /// Rows stay sorted by immutable ID. Only a delete event can remove a
    /// live row, so capture those positions before inserting the sorted page.
    fn merge(
        &mut self,
        page: Vec<Message>,
        events: Vec<Message>,
        mut context: EventContext,
        mut report: ReconcileReport,
        replaced: Option<&[Message]>,
    ) -> ReconcileReport {
        let head = self.rows.len();
        let mut removed: BTreeSet<_> = events
            .iter()
            .filter(|e| is_delete_event(e))
            .filter_map(|e| self.row_index(event_target(e)?))
            .collect();
        let append_only = page
            .first()
            .zip(self.rows.last())
            .is_none_or(|(first, last)| id_before(&last.id, &first.id));
        let stable = append_only && removed.is_empty();
        if !stable || replaced.is_some() {
            self.replies = None;
        }
        let prepend = page
            .last()
            .zip(self.rows.first())
            .is_some_and(|(last, first)| id_before(&last.id, &first.id));
        let insertion = if append_only {
            Some(head)
        } else {
            prepend.then_some(0)
        };
        let no_events = events.is_empty();
        let (added, existing) = self.insert_page(page, insertion, &mut context);
        report.invalidates_older = replaced.is_none()
            && events.iter().any(|event| {
                is_delete_event(event)
                    || event_target(event).is_none_or(|id| self.row_index(id).is_none())
            });
        for event in events {
            apply_event(&mut self.rows, &mut self.pending, event, &mut context);
        }
        for ids in [&added, &existing] {
            apply_pending_to_loaded(&mut self.rows, &mut self.pending, ids, &mut context);
        }
        // Plain older rows cannot change existing quotes. An edit or
        // withdrawal, including one applied from pending state, still can.
        if context.compacted {
            // The new cutoff also covers parents absent from this batch.
            self.replies = None;
            self.reconcile_quotes(0, &mut context);
        } else if prepend && no_events && context.changed.is_empty() && context.withdrawn.is_empty()
        {
            for index in 0..added.len() {
                reconcile_quote(&mut self.rows, index, &self.pending, &mut context);
            }
        } else {
            self.reconcile_quotes(if stable { head } else { 0 }, &mut context);
        }

        // An authoritative refresh replaces a sorted suffix. Only this
        // suffix needs comparison, after pending edits and quotes settle.
        let replaced = replaced.unwrap_or_default();
        // A disjoint page with no other changes already has its final
        // position and ordered IDs. Deliver the entire run in one move.
        if let Some(at) = insertion
            && no_events
            && replaced.is_empty()
            && context.changed.is_empty()
        {
            if !added.is_empty() {
                report
                    .delta
                    .changes
                    .push(ListChange::Insert { at, ids: added });
            }
            return report.finish(&self.rows, context.withdrawn);
        }
        for (index, old) in replaced.iter().enumerate() {
            match self.get(&old.id) {
                None => {
                    removed.insert(head + index);
                }
                Some(row) if row == old => {
                    context.changed.remove(&old.id);
                }
                Some(_) => {
                    context.changed.insert(old.id.clone());
                }
            }
        }
        for index in removed.into_iter().rev() {
            report.delta.remove(index);
        }
        for id in added {
            if find_row(replaced, &id).is_some() {
                continue;
            }
            context.changed.remove(&id);
            if let Some(index) = self.row_index(&id) {
                report.delta.insert(index, id);
            }
        }
        let mut changed: Vec<_> = context.changed.into_iter().collect();
        changed.sort_by(|a, b| id_cmp(a, b));
        for id in changed {
            if let Some(at) = self.row_index(&id) {
                report.delta.changes.push(ListChange::Update { at, id });
            }
        }
        report.finish(&self.rows, context.withdrawn)
    }

    /// Append recent rows or prepend an older page in one move. Mixed
    /// pages can also replace existing rows by ID.
    fn insert_page(
        &mut self,
        page: Vec<Message>,
        insertion: Option<usize>,
        context: &mut EventContext,
    ) -> (Vec<String>, Vec<String>) {
        for row in &page {
            if row.deleted {
                self.pending.withdraw(&row.id, context);
            } else if insertion.is_some() && row.last_edited_timestamp.is_some() {
                // A loaded reply can quote a newly arrived parent.
                context.changed.insert(row.id.clone());
            }
        }
        let mut added = Vec::with_capacity(page.len());
        let mut existing = Vec::new();
        if let Some(at) = insertion {
            added.extend(page.iter().map(|m| m.id.clone()));
            if self.rows.is_empty() {
                self.rows = page;
                self.rows.shrink_to_fit();
            } else {
                self.rows.splice(at..at, page);
            }
        } else {
            for row in page {
                match self.rows.binary_search_by(|m| id_cmp(&m.id, &row.id)) {
                    Ok(at) => {
                        existing.push(row.id.clone());
                        if self.rows[at] != row {
                            context.changed.insert(row.id.clone());
                            self.rows[at] = row;
                        }
                    }
                    Err(at) => {
                        added.push(row.id.clone());
                        self.rows.insert(at, row);
                    }
                }
            }
        }
        (added, existing)
    }

    /// The prefix kept its offsets and quote identities. Only revisit its
    /// replies to changed parents. Always resolve the incoming rows.
    fn reconcile_quotes(&mut self, start: usize, context: &mut EventContext) {
        let mut affected = Vec::new();
        if start > 0 && (!context.changed.is_empty() || !context.withdrawn.is_empty()) {
            let replies = self.replies.get_or_insert_with(|| {
                let mut index = HashMap::new();
                index_replies(&mut index, &self.rows[..start], 0);
                index
            });
            for id in context.changed.iter().chain(&context.withdrawn) {
                if let Some(indices) = replies.get(id) {
                    affected.extend_from_slice(indices);
                }
            }
        }
        for index in affected.into_iter().chain(start..self.rows.len()) {
            reconcile_quote(&mut self.rows, index, &self.pending, context);
        }
        if let Some(replies) = &mut self.replies {
            index_replies(replies, &self.rows[start..], start);
        }
    }
}

fn index_replies(index: &mut HashMap<String, Vec<usize>>, rows: &[Message], base: usize) {
    for (offset, row) in rows.iter().enumerate() {
        if let Some(parent) = &row.parent {
            index
                .entry(parent.id.clone())
                .or_default()
                .push(base + offset);
        }
    }
}

#[derive(Default)]
struct EventContext {
    compacted: bool,
    changed: BTreeSet<String>,
    withdrawn: Vec<String>,
}

impl EventContext {
    fn withdraw(&mut self, id: String) {
        if !self.withdrawn.contains(&id) {
            self.withdrawn.push(id);
        }
    }
}

pub fn is_edit_event(message: &Message) -> bool {
    message.system_message_type == "message_edited"
}

pub fn is_delete_event(message: &Message) -> bool {
    message.system_message_type == "message_deleted"
}

pub fn is_reaction_event(message: &Message) -> bool {
    matches!(
        message.system_message_type.as_str(),
        "reaction" | "reaction_deleted" | "reaction_revoked"
    )
}

pub fn is_timeline_event(message: &Message) -> bool {
    is_edit_event(message) || is_delete_event(message) || is_reaction_event(message)
}

fn event_target(message: &Message) -> Option<&str> {
    message
        .parent
        .as_ref()
        .map(|parent| parent.id.as_str())
        .filter(|id| !id.is_empty())
}

// At capacity, use loaded rows only rather than forget a previously changed id.
const MAX_EXCLUDED_EDITS: usize = 4096;

fn wire_bounds(batch: &[Message]) -> (Option<String>, Option<String>) {
    let mut first: Option<&str> = None;
    let mut last: Option<&str> = None;
    for message in batch {
        if message.id.is_empty() {
            continue;
        }
        if first.is_none_or(|id| id_before(&message.id, id)) {
            first = Some(message.id.as_str());
        }
        if last.is_none_or(|id| id_before(id, &message.id)) {
            last = Some(message.id.as_str());
        }
    }
    (first.map(ToOwned::to_owned), last.map(ToOwned::to_owned))
}

pub fn file_summary(count: usize) -> Option<&'static str> {
    match count {
        0 => None,
        1 => Some("Shared a file"),
        _ => Some("Shared files"),
    }
}

pub fn reference_file_summary(reference: &MessageReference) -> Option<&'static str> {
    // Older servers omit the parameters from a file_shared summary.
    file_summary(reference.file_only_count).or_else(|| {
        (reference.system_message_type == "file_shared" && reference.text == "{file}")
            .then_some("Shared a file")
    })
}

fn normalize_message(message: &mut Message) {
    if message.deleted {
        message.parent = None;
        message.text = String::new();
        message.text_may_be_truncated = false;
        message.message_parameters = Vec::new();
        message.poll = None;
        message.reactions.clear();
        message.reactions_self = Vec::new();
        return;
    }
    if !message.text.is_empty() && message.file_only_count() > 0 {
        message.text = String::new();
    }
    if message.parent.as_ref().is_some_and(|parent| parent.deleted) {
        message.parent = None;
    } else if let Some(parent) = message.parent.as_mut()
        && let Some(summary) = reference_file_summary(parent)
    {
        parent.text = summary.to_owned();
    }
}

fn find_row(rows: &[Message], id: &str) -> Option<usize> {
    // Older pages and new polls normally fall outside the loaded range.
    if id_before(id, &rows.first()?.id) || id_before(&rows.last()?.id, id) {
        return None;
    }
    rows.binary_search_by(|row| id_cmp(&row.id, id)).ok()
}

fn dedupe_visible(mut messages: Vec<Message>, timeline: &Timeline, older: bool) -> Vec<Message> {
    messages.retain(|m| {
        if older && timeline.get(&m.id).is_some() {
            return false;
        }
        // Compaction can cover unrelated, already loaded rows. A withdrawal
        // always removes or tombstones its target, so live rows are safe.
        m.deleted
            || !timeline.pending.suppressed(&m.id)
            || timeline.get(&m.id).is_some_and(|row| !row.deleted)
    });
    // Stable sort keeps the last wire value for a duplicate ID. A tombstone
    // always wins over a visible version, regardless of wire order.
    if !messages.is_sorted_by(|a, b| id_before(&a.id, &b.id)) {
        messages.reverse();
        messages.sort_by(|a, b| id_cmp(&a.id, &b.id).then(b.deleted.cmp(&a.deleted)));
        messages.dedup_by(|a, b| a.id == b.id);
    }
    for row in &mut messages {
        normalize_message(row);
    }
    messages
}

fn apply_pending_to_loaded(
    rows: &mut [Message],
    pending: &mut PendingState,
    loaded_ids: &[String],
    context: &mut EventContext,
) {
    if pending.edits.is_empty() && pending.reactions.is_empty() {
        return;
    }
    for id in loaded_ids {
        let Some(index) = find_row(rows, id) else {
            continue;
        };
        if rows[index].deleted {
            pending.take_edit(id);
            pending.take_reactions(id);
            continue;
        }
        let row = &mut rows[index];
        if let Some(edit) = pending.take_edit(id)
            && row.last_edited_timestamp <= edit.timestamp
            && edit.apply(row)
        {
            context.changed.insert(id.clone());
        }
        if let Some(reaction) = pending.take_reactions(id) {
            apply_reactions(row, reaction, &mut context.changed);
        }
    }
}

fn reconcile_quote(
    rows: &mut [Message],
    index: usize,
    pending: &PendingState,
    context: &mut EventContext,
) {
    let row = &rows[index];
    let Some(parent) = row.parent.as_ref().filter(|_| !row.deleted) else {
        return;
    };
    if pending.suppressed(&parent.id) {
        rows[index].parent = None;
    } else {
        let (text, truncated, files) = if let Some(edit) = pending.edits.get(&parent.id) {
            (&edit.text, edit.text_may_be_truncated, edit.file_only_count)
        } else {
            let Some(source) = find_row(rows, &parent.id) else {
                return;
            };
            let original = &rows[source];
            if source == index || original.deleted || original.last_edited_timestamp.is_none() {
                return;
            }
            (
                &original.text,
                original.text_may_be_truncated,
                original.file_only_count(),
            )
        };
        let text = file_summary(files).unwrap_or(text);
        if parent.text == text
            && parent.text_may_be_truncated == truncated
            && parent.file_only_count == files
        {
            return;
        }
        let text = text.to_owned();
        let parent = rows[index].parent.as_mut().expect("checked above");
        parent.text = text;
        parent.file_only_count = files;
        parent.text_may_be_truncated = truncated;
    }
    context.changed.insert(rows[index].id.clone());
}

fn apply_reactions(row: &mut Message, summary: ReactionSummary, changed: &mut BTreeSet<String>) {
    if !row.deleted
        && (row.reactions != summary.reactions || row.reactions_self != summary.self_reactions)
    {
        row.reactions = summary.reactions;
        row.reactions_self = summary.self_reactions;
        changed.insert(row.id.clone());
    }
}

fn apply_event(
    rows: &mut Vec<Message>,
    pending: &mut PendingState,
    mut event: Message,
    context: &mut EventContext,
) {
    let Some(parent) = event.parent.take().filter(|p| !p.id.is_empty()) else {
        return;
    };
    let target = parent.id;
    let loaded = find_row(rows, &target);
    if is_delete_event(&event) {
        if let Some(index) = loaded {
            rows.remove(index);
        }
        pending.withdraw(&target, context);
        return;
    }
    if loaded.is_none() && pending.suppressed(&target) {
        if is_edit_event(&event) {
            context.withdraw(target);
        }
        return;
    }
    if is_edit_event(&event) {
        if parent.deleted || (parent.text.is_empty() && parent.file_only_count == 0) {
            return;
        }
        // Parameter expansion can leave a short edit in a large buffer.
        // The warm cache charges for the retained text and reactions.
        let mut text = parent.text;
        if parent.file_only_count > 0 {
            text.clear();
        }
        text.shrink_to_fit();
        let edit = PendingEdit {
            text,
            text_may_be_truncated: parent.text_may_be_truncated,
            file_only_count: parent.file_only_count,
            timestamp: event.timestamp.or(parent.timestamp),
            event_id: event.id,
        };
        if pending
            .edits
            .get(&target)
            .is_some_and(|old| !edit.newer_than(old))
        {
            return;
        }
        pending.take_edit(&target);
        if let Some(index) = loaded {
            let row = &mut rows[index];
            if !row.deleted && row.last_edited_timestamp <= event.timestamp && edit.apply(row) {
                context.changed.insert(target);
            }
        } else if pending.reserve_payload(edit_bytes(&target, &edit)) {
            context.changed.insert(target.clone());
            pending.edits.insert(target, edit);
        } else {
            pending.withdraw(&target, context);
        }
    } else if is_reaction_event(&event) {
        let Some(mut reactions) = parent.reactions else {
            return;
        };
        if pending
            .reactions
            .get(&target)
            .is_some_and(|old| !id_before(&old.event_id, &event.id))
        {
            return;
        }
        reactions.retain(|_, count| *count > 0);
        let mut self_reactions = parent.reactions_self;
        self_reactions.retain(|emoji| reactions.contains_key(emoji));
        self_reactions.shrink_to_fit();
        let summary = ReactionSummary {
            reactions,
            self_reactions,
            event_id: event.id,
        };
        pending.take_reactions(&target);
        if let Some(index) = loaded {
            apply_reactions(&mut rows[index], summary, &mut context.changed);
        } else if pending.reserve_payload(summary_bytes(&target, &summary)) {
            pending.reactions.insert(target, summary);
        } else {
            pending.reactions_limited = true;
        }
    }
}

// Charge retained allocations, including unused capacity after filtering or
// text expansion. Tree nodes and individual allocations use estimated overhead.
fn list_bytes<T>(items: &Vec<T>, nested: impl Fn(&T) -> usize) -> usize {
    items.capacity() * size_of::<T>() + items.iter().map(nested).sum::<usize>()
}

fn strings_bytes(items: &Vec<String>) -> usize {
    list_bytes(items, |value| value.capacity() + 16)
}

fn reactions_bytes(reactions: &BTreeMap<String, i32>) -> usize {
    reactions.len() * (size_of::<(String, i32)>() + 48)
        + reactions.keys().map(String::capacity).sum::<usize>()
}

fn reference_cost(reference: &MessageReference) -> usize {
    size_of_val(reference)
        + reference.id.capacity()
        + reference.conversation_token.capacity()
        + reference.actor_type.capacity()
        + reference.author_id.capacity()
        + reference.author_display_name.capacity()
        + reference.text.capacity()
        + reference.system_message_type.capacity()
        + reference.message_type.capacity()
        + reference.reference_id.capacity()
        + reference.reactions.as_ref().map_or(0, reactions_bytes)
        + strings_bytes(&reference.reactions_self)
}

fn poll_cost(poll: &Poll) -> usize {
    size_of_val(poll)
        + poll.id.capacity()
        + poll.conversation_token.capacity()
        + poll.question.capacity()
        + poll.actor_type.capacity()
        + poll.actor_id.capacity()
        + poll.actor_display_name.capacity()
        + poll.thread_id.capacity()
        + strings_bytes(&poll.options)
        + poll.votes.len() * (size_of::<(i32, i32)>() + 48)
        + poll.voted_self.capacity() * size_of::<i32>()
        + list_bytes(&poll.details, |detail| {
            detail.actor_type.capacity()
                + detail.actor_id.capacity()
                + detail.actor_display_name.capacity()
        })
}

/// Accounted payload cost for one row, including nested parameters, quotes,
/// reactions and poll data. Used for the bounded inactive-room cache.
pub(crate) fn message_bytes(message: &Message) -> usize {
    size_of_val(message)
        + message.id.capacity()
        + message.conversation_token.capacity()
        + message.actor_type.capacity()
        + message.author_id.capacity()
        + message.author_display_name.capacity()
        + message.text.capacity()
        + message.system_message_type.capacity()
        + message.message_type.capacity()
        + message.reference_id.capacity()
        + list_bytes(&message.message_parameters, |p| {
            p.name.capacity()
                + p.parameter_type.capacity()
                + p.id.capacity()
                + p.label.capacity()
                + p.text.capacity()
                + p.link.capacity()
                + p.mimetype.capacity()
                + p.video_path.as_ref().map_or(0, String::capacity)
        })
        + reactions_bytes(&message.reactions)
        + strings_bytes(&message.reactions_self)
        + message.parent.as_deref().map_or(0, reference_cost)
        + message.poll.as_deref().map_or(0, poll_cost)
}

fn edit_bytes(id: &String, edit: &PendingEdit) -> usize {
    size_of::<(String, PendingEdit)>()
        + 32
        + id.capacity()
        + edit.text.capacity()
        + edit.event_id.capacity()
}

fn summary_bytes(id: &String, summary: &ReactionSummary) -> usize {
    size_of::<(String, ReactionSummary)>()
        + 32
        + id.capacity()
        + summary.event_id.capacity()
        + reactions_bytes(&summary.reactions)
        + strings_bytes(&summary.self_reactions)
}

fn pending_bytes(pending: &PendingState) -> usize {
    pending.deleted.len() * (size_of::<String>() + 32)
        + pending.deleted.iter().map(String::capacity).sum::<usize>()
        + pending
            .compacted_through
            .as_ref()
            .map_or(0, String::capacity)
        + pending.payload_bytes
}
