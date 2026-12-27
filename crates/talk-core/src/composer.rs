//! UI-independent message authoring with UTF-8 byte offsets and no runtime.

use std::borrow::Cow;
use std::fmt;
use std::ops::Range;
use std::sync::Arc;

use crate::rooms::membership;

pub const DRAFT_BUDGET: usize = 4 * 1024 * 1024;
pub const MAX_TEXT_BYTES: usize = i32::MAX as usize;
pub const MAX_MENTION_SUGGESTIONS: usize = 5;

const MIN_DRAFT_COST: usize = 16 * 1024;
const MAX_MENTION_TOKEN_SCALARS: usize = 65; // '@' plus at most 64 query scalars
const MAX_PENDING_SENDS: usize = 64;

/// Bounded memory-only exceptional recovery budget (bytes including account,
/// room and payload text) and entry limit. Pending authored sends reserve
/// their share before acceptance, so a failed send cannot be starved or force
/// an existing recovery entry to be evicted.
pub const RECOVERY_BUDGET: usize = DRAFT_BUDGET;
pub const MAX_RECOVERY_ENTRIES: usize = MAX_PENDING_SENDS;

macro_rules! redacted_debug {
    ($($ty:ty),+ $(,)?) => {$(
        impl std::fmt::Debug for $ty {
            fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str(concat!(stringify!($ty), "(..)"))
            }
        }
    )+};
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Selection {
    pub anchor: usize,
    pub cursor: usize,
}

impl Selection {
    pub const fn collapsed(cursor: usize) -> Self {
        Self {
            anchor: cursor,
            cursor,
        }
    }

    pub fn is_valid_in(self, text: &str) -> bool {
        self.anchor <= text.len()
            && self.cursor <= text.len()
            && text.is_char_boundary(self.anchor)
            && text.is_char_boundary(self.cursor)
    }

    fn range(self) -> Range<usize> {
        self.anchor.min(self.cursor)..self.anchor.max(self.cursor)
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct EditedText {
    pub text: String,
    pub selection: Selection,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EditError {
    NotWritable,
    InactiveRoom,
    InvalidSelection,
    TooLarge,
}

/// Use the same destination when a web address is formatted or displayed.
/// Short addresses need a www prefix and at least a domain and a suffix.
pub fn web_link(text: &str) -> Option<Cow<'_, str>> {
    let url = if text
        .get(..4)
        .is_some_and(|s| s.eq_ignore_ascii_case("www."))
    {
        let host = text[4..].split(['/', '?', '#', ':']).next()?;
        if !host.trim_end_matches('.').contains('.') {
            return None;
        }
        Cow::Owned(format!("https://{text}"))
    } else {
        Cow::Borrowed(text)
    };
    talk_api::server::is_safe_external_http_url(&url).then_some(url)
}

fn checked_text_len(len: usize) -> Result<usize, EditError> {
    (len <= MAX_TEXT_BYTES)
        .then_some(len)
        .ok_or(EditError::TooLarge)
}

/// Replace the selected range with `insertion`; `before` also consumes a prefix
/// (mention completion). `wrap` toggles formatting around the selected text.
pub fn edit_selection(
    text: &str,
    selection: Selection,
    mut insertion: &str,
    wrap: bool,
    before: usize,
) -> Result<EditedText, EditError> {
    if !selection.is_valid_in(text) {
        return Err(EditError::InvalidSelection);
    }
    checked_text_len(text.len())?;
    let mut range = selection.range();
    if wrap && before == 0 && !insertion.is_empty() {
        // A double-click often selects a trailing space. Inside the markers it
        // prevents Markdown from recognising emphasis.
        let selected = &text[range.clone()];
        if !selected.trim().is_empty() {
            range.start += selected.len() - selected.trim_start().len();
            range.end -= selected.len() - selected.trim_end().len();
        }
        let selected = &text[range.clone()];
        let left = &text[..range.start];
        let right = &text[range.end..];
        // Underscores within an identifier are literal. Use asterisks for
        // intraword italics, including when toggling them back off.
        if insertion == "_"
            && (left
                .strip_suffix('*')
                .unwrap_or(left)
                .trim_end_matches('_')
                .ends_with(char::is_alphanumeric)
                || right
                    .strip_prefix('*')
                    .unwrap_or(right)
                    .trim_start_matches('_')
                    .starts_with(char::is_alphanumeric))
        {
            insertion = "*";
        }
        let marker = insertion.len();
        let unwrapped = if left.ends_with(insertion) && right.starts_with(insertion) {
            Some((range.start - marker..range.end + marker, selected))
        } else {
            selected
                .strip_prefix(insertion)
                .and_then(|inside| inside.strip_suffix(insertion))
                .map(|inside| (range.clone(), inside))
        };
        if let Some((outer, inside)) = unwrapped {
            let anchor = outer.start;
            return Ok(EditedText {
                text: [&text[..anchor], inside, &text[outer.end..]].concat(),
                selection: Selection {
                    anchor,
                    cursor: anchor + inside.len(),
                },
            });
        }
    }
    let start = range
        .start
        .checked_sub(before)
        .ok_or(EditError::InvalidSelection)?;
    if !text.is_char_boundary(start) {
        return Err(EditError::InvalidSelection);
    }
    let len = if wrap {
        text.len().saturating_add(insertion.len().saturating_mul(2))
    } else {
        (text.len() - (range.end - start)).saturating_add(insertion.len())
    };
    let shared_space = before > 0 && insertion.ends_with(' ') && text[range.end..].starts_with(' ');
    if len - usize::from(shared_space) > DRAFT_BUDGET {
        return Err(EditError::TooLarge);
    }
    let mut result = String::with_capacity(len);
    result.push_str(&text[..start]);
    result.push_str(insertion);
    let caret = result.len();
    if shared_space {
        result.pop();
    }
    if wrap {
        result.push_str(&text[start..range.end]);
        result.push_str(insertion);
    }
    result.push_str(&text[range.end..]);
    let selection = if wrap {
        Selection {
            anchor: caret,
            cursor: caret + (range.end - start),
        }
    } else {
        Selection::collapsed(caret)
    };
    Ok(EditedText {
        text: result,
        selection,
    })
}

/// Inline `@query` ending at byte `cursor`: at most 64 scalars, no quote.
pub fn mention_query(text: &str, cursor: usize) -> Option<&str> {
    if cursor < 2 || cursor > text.len() || !text.is_char_boundary(cursor) {
        return None;
    }
    let mut count = 0usize;
    let mut start = cursor;
    for (index, ch) in text[..cursor].char_indices().rev() {
        if ch.is_whitespace() {
            break;
        }
        if ch == '"' {
            return None;
        }
        count += 1;
        if count > MAX_MENTION_TOKEN_SCALARS {
            return None;
        }
        start = index;
    }
    if !(2..=MAX_MENTION_TOKEN_SCALARS).contains(&count) || !text[start..cursor].starts_with('@') {
        return None;
    }
    Some(&text[start + 1..cursor])
}

pub fn valid_mention_id(id: &str) -> bool {
    !id.is_empty() && !id.chars().any(|c| matches!(c, '"' | '\r' | '\n' | '\0'))
}

pub fn mention_text(id: &str) -> Option<String> {
    if !valid_mention_id(id) {
        return None;
    }
    if id.chars().any(|c| c == '/' || c.is_whitespace()) {
        Some(format!("@\"{id}\" "))
    } else {
        Some(format!("@{id} "))
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct MentionCandidate {
    pub id: String,
    pub mention_id: Option<String>,
    pub label: Option<String>,
}

#[derive(Clone, PartialEq, Eq)]
pub struct MentionSuggestion {
    pub id: String,
    pub label: String,
}

/// Identity of a mention request; pass it back to `accept_mention_response`.
#[derive(Clone, PartialEq, Eq)]
pub struct MentionRequest {
    pub id: u64,
    pub room: String,
    pub query: String,
}

#[derive(Clone, PartialEq, Eq)]
pub struct Reply {
    pub message_id: String,
}

fn valid_reply_id(id: &str) -> bool {
    !id.is_empty() && !id.chars().any(|c| matches!(c, '\0' | '\r' | '\n'))
}

/// Active or inactive composer state.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Draft {
    pub text: String,
    pub selection: Selection,
    pub reply: Option<Reply>,
    pub silent: bool,
}

/// Stable opaque identity of one exceptional recovery entry.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct RecoveryId(u64);

impl fmt::Debug for RecoveryId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("RecoveryId(..)")
    }
}

/// Origin of an exceptional recovery entry. No reply target, quote label or
/// server-supplied text is retained with it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecoveryKind {
    Draft,
    FailedSend,
    DisplacedDraft,
}

/// Metadata for one bounded recovery entry; payload text stays owned by
/// `Authoring` and is never cloned into panel state.
#[derive(Clone, PartialEq, Eq)]
pub struct RecoveryInfo {
    pub id: RecoveryId,
    pub room: String,
    pub kind: RecoveryKind,
    pub silent: bool,
}

impl fmt::Debug for RecoveryInfo {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("RecoveryInfo(..)")
    }
}

#[derive(Clone)]
struct RecoveryEntry {
    id: RecoveryId,
    key: DraftKey,
    text: Box<str>,
    selection: Selection,
    silent: bool,
    kind: RecoveryKind,
    cost: usize,
}

impl RecoveryEntry {
    fn info(&self) -> RecoveryInfo {
        RecoveryInfo {
            id: self.id,
            room: self.key.room.clone(),
            kind: self.kind,
            silent: self.silent,
        }
    }
}

/// Accounting result for forced room evacuation (revocation/removal).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RecoveryEviction {
    pub recovered: usize,
    pub recovered_bytes: usize,
    pub lost: usize,
    pub lost_bytes: usize,
}

#[derive(Clone, PartialEq, Eq, Hash)]
pub struct DraftKey {
    pub account: String,
    pub room: String,
    membership: Option<Arc<[String; 4]>>,
}

impl DraftKey {
    pub fn new(account: impl Into<String>, room: impl Into<String>) -> Self {
        Self {
            account: account.into(),
            room: room.into(),
            membership: None,
        }
    }

    fn matches(&self, room: &talk_api::Conversation) -> bool {
        room.token == self.room
            && self
                .membership
                .as_deref()
                .is_some_and(|id| *id == membership(room))
    }
}

#[derive(Clone)]
struct DraftEntry {
    key: DraftKey,
    draft: Draft,
    cost: usize,
}

fn key_bytes(key: &DraftKey) -> Option<usize> {
    let base = key.account.len().checked_add(key.room.len())?;
    key.membership
        .iter()
        .flat_map(|id| id.iter())
        .try_fold(base, |cost, part| cost.checked_add(part.len()))
}

fn draft_bytes(key: &DraftKey, draft: &Draft) -> Option<usize> {
    key_bytes(key)?
        .checked_add(draft.text.len())?
        .checked_add(draft.reply.as_ref().map_or(0, |r| r.message_id.len()))
}

fn entry_cost(bytes: usize) -> usize {
    bytes.max(MIN_DRAFT_COST)
}

fn sanitize_selection(text: &str, selection: Selection) -> Selection {
    Selection {
        anchor: text.floor_char_boundary(selection.anchor.min(text.len())),
        cursor: text.floor_char_boundary(selection.cursor.min(text.len())),
    }
}

/// Bounded account/room inactive drafts (16 KiB minimum charge, LRU eviction).
#[derive(Clone, Default)]
pub struct DraftCache {
    entries: Vec<DraftEntry>,
    cost: usize,
}

impl DraftCache {
    pub fn find(&self, key: &DraftKey) -> Option<&Draft> {
        self.entries
            .iter()
            .find(|entry| entry.key == *key)
            .map(|entry| &entry.draft)
    }

    pub fn take(&mut self, key: &DraftKey) -> Option<Draft> {
        self.remove(|k| k == key).map(|entry| entry.draft)
    }

    fn remove(&mut self, matches: impl Fn(&DraftKey) -> bool) -> Option<DraftEntry> {
        let position = self.entries.iter().position(|entry| matches(&entry.key))?;
        let entry = self.entries.remove(position);
        self.cost -= entry.cost;
        Some(entry)
    }

    fn store_entries(
        &mut self,
        key: DraftKey,
        mut draft: Draft,
        evict: bool,
    ) -> Result<Vec<DraftEntry>, Draft> {
        draft.selection = sanitize_selection(&draft.text, draft.selection);
        let Some(bytes) = draft_bytes(&key, &draft) else {
            return Err(draft);
        };
        if bytes > DRAFT_BUDGET {
            return Err(draft);
        }
        if draft.text.is_empty() && draft.reply.is_none() && !draft.silent {
            self.take(&key);
            return Ok(Vec::new());
        }
        let cost = entry_cost(bytes);
        // Active editing reuses spare capacity. Inactive drafts stay within
        // their charged cache size even after deleting a large paste.
        if draft.text.capacity() > cost {
            draft.text.shrink_to_fit();
        }
        let old_cost = self
            .entries
            .iter()
            .find(|entry| entry.key == key)
            .map_or(0, |entry| entry.cost);
        if !evict && self.cost - old_cost + cost > DRAFT_BUDGET {
            return Err(draft);
        }
        self.take(&key);
        let mut evicted = Vec::new();
        if evict {
            while !self.entries.is_empty() && self.cost + cost > DRAFT_BUDGET {
                let removed = self.entries.pop().expect("nonempty");
                self.cost -= removed.cost;
                evicted.push(removed);
            }
        }
        self.entries.insert(0, DraftEntry { key, draft, cost });
        self.cost += cost;
        Ok(evicted)
    }

    fn store(&mut self, key: DraftKey, draft: Draft, evict: bool) -> Result<bool, Draft> {
        self.store_entries(key, draft, evict)
            .map(|evicted| !evicted.is_empty())
    }

    /// Merge failed text into an existing inactive draft without cloning it,
    /// or create the entry when absent and the total budget fits. Existing
    /// newer text and its silent choice are preserved; the failed send's
    /// silent choice applies only when the destination draft had none.
    fn recover_in_place(
        &mut self,
        key: &DraftKey,
        failed_text: &str,
        pending_silent: bool,
    ) -> Result<(), ()> {
        if let Some(position) = self.entries.iter().position(|entry| entry.key == *key) {
            let entry = &mut self.entries[position];
            let bytes = draft_bytes(key, &entry.draft)
                .ok_or(())?
                .checked_add(failed_text.len())
                .and_then(|n| n.checked_add(usize::from(!entry.draft.text.is_empty())))
                .ok_or(())?;
            let new_cost = entry_cost(bytes);
            if new_cost > DRAFT_BUDGET - (self.cost - entry.cost) {
                return Err(());
            }
            let was_default = entry.draft == Draft::default();
            if !DraftCache::recover(key, &mut entry.draft, failed_text) {
                return Err(());
            }
            if was_default {
                entry.draft.silent = pending_silent;
            }
            self.cost = self.cost - entry.cost + new_cost;
            entry.cost = new_cost;
            Ok(())
        } else {
            let mut draft = Draft::default();
            if !DraftCache::recover(key, &mut draft, failed_text) {
                return Err(());
            }
            draft.silent = pending_silent;
            self.put_reserved(key.clone(), draft).map_err(|_| ())
        }
    }

    pub fn put(&mut self, key: DraftKey, draft: Draft) -> bool {
        self.store(key, draft, true).is_ok()
    }

    /// Store only when the total cache budget fits, returning the draft on failure.
    fn put_reserved(&mut self, key: DraftKey, draft: Draft) -> Result<(), Draft> {
        self.store(key, draft, false).map(|_| ())
    }

    /// Merge failed text above newer authored text; selection shifts or ends.
    pub fn recover(key: &DraftKey, draft: &mut Draft, failed_text: &str) -> bool {
        let Some(current_bytes) = draft_bytes(key, draft) else {
            return false;
        };
        let separator = usize::from(!draft.text.is_empty());
        let Some(extra) = failed_text.len().checked_add(separator) else {
            return false;
        };
        if extra > DRAFT_BUDGET || current_bytes > DRAFT_BUDGET - extra {
            return false;
        }
        let selection = if draft.text.is_empty() {
            Selection::collapsed(failed_text.len())
        } else {
            let old = sanitize_selection(&draft.text, draft.selection);
            let shift = failed_text.len() + 1;
            Selection {
                anchor: old.anchor + shift,
                cursor: old.cursor + shift,
            }
        };
        let mut merged = String::with_capacity(draft.text.len() + extra);
        merged.push_str(failed_text);
        if !draft.text.is_empty() {
            merged.push('\n');
            merged.push_str(&draft.text);
        }
        draft.text = merged;
        draft.selection = selection;
        true
    }

    pub fn retain_accounts(&mut self, mut keep: impl FnMut(&str) -> bool) {
        self.entries.retain(|entry| {
            let retained = keep(&entry.key.account);
            if !retained {
                self.cost -= entry.cost;
            }
            retained
        });
    }

    pub fn scrub_replies(&mut self, account: &str, mut authorized: impl FnMut(&str) -> bool) {
        for entry in &mut self.entries {
            if entry.key.account != account || entry.draft.reply.is_none() {
                continue;
            }
            if authorized(&entry.key.room) {
                continue;
            }
            entry.draft.reply = None;
            let bytes = draft_bytes(&entry.key, &entry.draft).unwrap_or(usize::MAX);
            let new_cost = entry_cost(bytes);
            self.cost = self.cost - entry.cost + new_cost;
            entry.cost = new_cost;
        }
    }
}

#[derive(Clone, Default)]
struct MentionState {
    query: Option<String>,
    suggestions: Vec<MentionSuggestion>,
    active_request: Option<u64>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SwitchOutcome {
    pub changed: bool,
    /// Voluntary switch refused because the outgoing active draft exceeds the
    /// 4 MiB cache budget; the room and draft remain intact.
    pub refused_oversized_draft: bool,
    /// Compatibility field; voluntary oversized drafts are refused rather
    /// than dropped. Forced overflow uses `lost_oversized`.
    pub dropped_oversized_draft: bool,
    pub discarded_inactive_drafts: bool,
    pub displaced_drafts: usize,
    pub displaced_bytes: usize,
    pub displaced_recovered: usize,
    pub displaced_lost: usize,
    pub recovered_oversized: bool,
    pub lost_oversized: bool,
    pub lost_oversized_bytes: usize,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SendId(u64);

#[derive(Clone, PartialEq, Eq)]
pub struct SendRequest {
    pub id: SendId,
    pub room: String,
    pub text: String,
    pub reply_to: Option<String>,
    pub silent: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SendError {
    NotWritable,
    Rejected(crate::session::SendRejectReason),
    InactiveRoom,
    PreeditActive,
    EmptyDraft,
    EmptyIdentifier,
    RoomBusy,
    Capacity,
    RecoveryBudget,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RecoveryError {
    Stale,
    TooLarge(UnrecoveredSend),
    PreeditActive,
    CannotRestore,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecoveryTarget {
    Active,
    Inactive,
    Recovery(RecoveryId),
}

#[derive(Clone, PartialEq, Eq)]
pub struct UnrecoveredSend {
    pub id: SendId,
    pub room: String,
    pub text: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionOutcome {
    pub recovered_sends: usize,
    pub unrecovered_sends: Vec<UnrecoveredSend>,
    pub unrestored_active: Option<Draft>,
    /// Payloads stored in the bounded exceptional recovery path because the
    /// ordinary inactive draft cache had no room.
    pub exceptional: usize,
    pub recovery_available: bool,
}

#[derive(Clone)]
struct PendingSend {
    id: SendId,
    key: DraftKey,
    text: Box<str>,
    silent: bool,
    scheduled: bool,
    cost: usize,
}

fn next_id(counter: &mut u64) -> u64 {
    *counter = counter.wrapping_add(1);
    if *counter == 0 {
        *counter = 1;
    }
    *counter
}

/// Authoring state for one account session: one unconfirmed send per room;
/// auth failure restores and scrubs; switching preserves; logout purges.
#[derive(Clone, Default)]
pub struct Authoring {
    account: Option<String>,
    active: Option<DraftKey>,
    draft: Draft,
    focused: bool,
    preedit: bool,
    writable: bool,
    drafts: DraftCache,
    mentions: MentionState,
    next_request_id: u64,
    pending: Vec<PendingSend>,
    next_send_id: u64,
    recovery: Vec<RecoveryEntry>,
    next_recovery_id: u64,
}

impl Authoring {
    pub fn account(&self) -> Option<&str> {
        self.account.as_deref()
    }
    pub fn room(&self) -> Option<&str> {
        self.active.as_ref().map(|key| key.room.as_str())
    }

    pub fn draft(&self) -> &Draft {
        &self.draft
    }

    pub(crate) fn pending_text(&self) -> Option<&str> {
        let key = self.active.as_ref()?;
        self.pending
            .iter()
            .find(|p| &p.key == key && !p.scheduled)
            .map(|p| p.text.as_ref())
    }

    fn clear_composer(&mut self) {
        self.active = None;
        self.draft = Draft::default();
        self.focused = false;
        self.preedit = false;
        self.writable = false;
        self.mentions = MentionState::default();
    }

    fn recovery_cost(key: &DraftKey, text: &str) -> Option<usize> {
        key_bytes(key)?.checked_add(text.len())
    }

    /// Pending writes and saved text share one bounded allowance. At most
    /// 64 entries contribute, so derive usage directly from their charges.
    fn recovery_charge(&self, key: &DraftKey, text: &str) -> Result<usize, SendError> {
        if self.recovery.len() + self.pending.len() >= MAX_RECOVERY_ENTRIES {
            return Err(SendError::Capacity);
        }
        let used = self.recovery_usage().0 + self.pending.iter().map(|p| p.cost).sum::<usize>();
        Self::recovery_cost(key, text)
            .filter(|cost| *cost <= RECOVERY_BUDGET - used)
            .ok_or(SendError::RecoveryBudget)
    }

    /// Stores exceptional text only when reserved pending capacity and bounded
    /// recovery limits fit. On refusal the exact text is returned unchanged.
    fn insert_recovery(
        &mut self,
        key: &DraftKey,
        text: String,
        selection: Selection,
        silent: bool,
        kind: RecoveryKind,
    ) -> Result<RecoveryId, String> {
        if key.account.is_empty() || key.room.is_empty() || text.is_empty() {
            return Err(text);
        }
        let Ok(cost) = self.recovery_charge(key, &text) else {
            return Err(text);
        };
        let id = RecoveryId(next_id(&mut self.next_recovery_id));
        let selection = sanitize_selection(&text, selection);
        self.recovery.push(RecoveryEntry {
            id,
            key: key.clone(),
            text: text.into_boxed_str(),
            selection,
            silent,
            kind,
            cost,
        });
        Ok(id)
    }

    /// Metadata for the exceptional recovery entries of one account scope.
    pub fn recoveries(&self, account: &str) -> Vec<RecoveryInfo> {
        self.recovery
            .iter()
            .filter(|entry| entry.key.account == account)
            .map(RecoveryEntry::info)
            .collect()
    }

    pub fn recovery_info(&self, account: &str, id: RecoveryId) -> Option<RecoveryInfo> {
        self.recovery
            .iter()
            .find(|entry| entry.key.account == account && entry.id == id)
            .map(RecoveryEntry::info)
    }

    /// Borrows one recovery payload for neutral presentation without moving
    /// ownership out of `Authoring`.
    pub fn recovery_text(&self, account: &str, id: RecoveryId) -> Option<&str> {
        self.recovery
            .iter()
            .find(|entry| entry.key.account == account && entry.id == id)
            .map(|entry| entry.text.as_ref())
    }

    pub fn recovery_count(&self, account: &str) -> usize {
        self.recovery
            .iter()
            .filter(|entry| entry.key.account == account)
            .count()
    }

    /// Global accounting `(bytes, entries)` for bounded recovery assertions.
    pub fn recovery_usage(&self) -> (usize, usize) {
        (
            self.recovery.iter().map(|e| e.cost).sum(),
            self.recovery.len(),
        )
    }

    /// Merges one recovered payload into the current active draft without
    /// overwriting newer text, consuming it exactly once. The caller must have
    /// revalidated scope, room and fresh permissions.
    pub fn restore_recovery(
        &mut self,
        account: &str,
        id: RecoveryId,
        target_room: &str,
    ) -> Result<RecoveryTarget, RecoveryError> {
        let key = self
            .active
            .as_ref()
            .filter(|k| k.account == account && k.room == target_room)
            .ok_or(RecoveryError::Stale)?;
        if self.preedit {
            return Err(RecoveryError::PreeditActive);
        }
        let Some(position) = self
            .recovery
            .iter()
            .position(|entry| entry.id == id && entry.key == *key)
        else {
            return Err(RecoveryError::Stale);
        };
        if self.draft == Draft::default() {
            let entry = self.recovery.remove(position);
            self.draft = Draft {
                text: entry.text.into_string(),
                selection: entry.selection,
                reply: None,
                silent: entry.silent,
            };
        } else {
            if !DraftCache::recover(key, &mut self.draft, &self.recovery[position].text) {
                return Err(RecoveryError::CannotRestore);
            }
            self.recovery.remove(position);
        }
        self.sync_mentions();
        Ok(RecoveryTarget::Active)
    }

    pub fn discard_recovery(&mut self, account: &str, id: RecoveryId) -> bool {
        if self.account.as_deref() != Some(account) {
            return false;
        }
        let Some(pos) = self
            .recovery
            .iter()
            .position(|e| e.key.account == account && e.id == id)
        else {
            return false;
        };
        self.recovery.remove(pos);
        true
    }

    /// Only expose the existence of unsent text to its original membership.
    pub(crate) fn draft_rooms<'a>(
        &'a self,
        core: &'a crate::session::Session,
        include_active: bool,
    ) -> impl Iterator<Item = (&'a str, u64)> {
        let current = self
            .active
            .iter()
            .filter(move |_| include_active)
            .map(|key| (key, &self.draft));
        self.drafts
            .entries
            .iter()
            .map(|entry| (&entry.key, &entry.draft))
            .chain(current)
            .filter_map(move |(key, draft)| {
                if Some(key.account.as_str()) != self.account() || draft.text.trim().is_empty() {
                    return None;
                }
                let room = core.rooms().authorized(&key.room)?;
                if !key.matches(room) || room.is_sensitive || room.message_expiration != 0 {
                    return None;
                }
                Some((key.room.as_str(), core.rooms().revision(&key.room)?))
            })
    }

    /// A new session cannot report removals relative to a previous login.
    /// Include those retained drafts when reconciling a complete room list.
    pub(crate) fn inaccessible_drafts<'a>(
        &'a self,
        core: &'a crate::session::Session,
    ) -> impl Iterator<Item = &'a str> {
        self.drafts
            .entries
            .iter()
            .map(|entry| &entry.key)
            .filter(move |key| {
                Some(key.account.as_str()) == self.account()
                    && (!core.accessible(&key.room)
                        || !core.room(&key.room).is_some_and(|r| key.matches(r)))
            })
            .map(|key| key.room.as_str())
    }

    /// Forced evacuation for a revoked/removed room: moves both the active
    /// draft (if it is this room) and its inactive cache entry into the bounded
    /// recovery path without retaining reply quotes/labels. Returns lost
    /// accounting so callers can surface an explicit failure notice.
    pub fn evacuate_room(
        &mut self,
        account: &str,
        room: &str,
        kind: RecoveryKind,
    ) -> RecoveryEviction {
        let mut outcome = RecoveryEviction::default();
        if account.is_empty() || room.is_empty() {
            return outcome;
        }
        let matches = |key: &DraftKey| key.account == account && key.room == room;
        let active = self.active.take_if(|key| matches(key)).map(|key| {
            let draft = std::mem::take(&mut self.draft);
            self.clear_composer();
            (key, draft)
        });
        let cached = self
            .drafts
            .remove(matches)
            .map(|entry| (entry.key, entry.draft));
        for (key, draft) in active
            .into_iter()
            .chain(cached)
            .filter(|(_, d)| !d.text.is_empty())
        {
            let cost = Self::recovery_cost(&key, &draft.text).unwrap_or(usize::MAX);
            if self
                .insert_recovery(&key, draft.text, draft.selection, draft.silent, kind)
                .is_ok()
            {
                outcome.recovered += 1;
                outcome.recovered_bytes = outcome.recovered_bytes.saturating_add(cost);
            } else {
                outcome.lost += 1;
                outcome.lost_bytes = outcome.lost_bytes.saturating_add(cost);
            }
        }
        outcome
    }

    fn finish_session(&mut self, scrub: bool) -> SessionOutcome {
        let Some(account) = self.account.take() else {
            return SessionOutcome::default();
        };
        let mut outcome = SessionOutcome::default();
        // Store the active draft first so a failed send in that room is
        // prepended to it. Defer overflow until pending reservations settle.
        let overflow = self.active.take().and_then(|key| {
            let mut draft = std::mem::take(&mut self.draft);
            if scrub {
                draft.reply = None;
            }
            if draft == Draft::default() {
                return None;
            }
            self.drafts
                .put_reserved(key.clone(), draft)
                .err()
                .map(|draft| (key, draft))
        });
        // Consume one reservation at a time so the remaining sends keep
        // their capacity. The outgoing editor is already in inactive drafts.
        self.pending.reverse();
        while let Some(pending) = self.pending.pop() {
            match self.recover_pending(pending, &[]) {
                Ok(target) => {
                    outcome.recovered_sends += 1;
                    outcome.exceptional +=
                        usize::from(matches!(target, RecoveryTarget::Recovery(_)));
                }
                Err(send) => outcome.unrecovered_sends.push(send),
            }
        }
        if let Some((key, mut draft)) = overflow {
            if draft.text.is_empty() {
                outcome.unrestored_active = Some(draft);
            } else {
                match self.insert_recovery(
                    &key,
                    draft.text,
                    draft.selection,
                    draft.silent,
                    RecoveryKind::Draft,
                ) {
                    Ok(_) => outcome.exceptional += 1,
                    Err(text) => {
                        draft.text = text;
                        outcome.unrestored_active = Some(draft);
                    }
                }
            }
        }
        if scrub {
            self.drafts.scrub_replies(&account, |_| false);
        }
        outcome.recovery_available = self.recovery_count(&account) > 0;
        self.clear_composer();
        outcome
    }

    /// Bind an account, preserving the outgoing session's active and pending text.
    pub fn sign_in(&mut self, account: impl Into<String>) -> SessionOutcome {
        let account = account.into();
        if account.is_empty() {
            return SessionOutcome::default();
        }
        let outcome = self.finish_session(false);
        self.account = Some(account);
        outcome
    }

    /// Unbind before draining a login, retaining its scoped drafts and sends.
    pub fn detach(&mut self) -> SessionOutcome {
        self.finish_session(false)
    }

    /// Authentication loss: restore active/pending text, scrub quotes, cancel work.
    pub fn auth_failed(&mut self) -> SessionOutcome {
        self.finish_session(true)
    }

    /// Confirmed logout: purge the current account's drafts and cancel work.
    pub fn sign_out(&mut self) {
        if let Some(account) = self.account.take() {
            self.drafts.retain_accounts(|id| id != account);
            self.recovery.retain(|entry| entry.key.account != account);
        }
        self.pending.clear();
        self.clear_composer();
    }

    /// True when leaving the current room for `room` would keep the outgoing
    /// active draft within the ordinary cache budget. Oversized voluntary
    /// switches are refused instead of losing text.
    pub fn can_switch_room(&self, room: Option<&str>) -> bool {
        self.room() == room || room.is_some_and(str::is_empty) || self.can_leave()
    }

    pub(crate) fn bound_to(&self, room: &talk_api::Conversation) -> bool {
        self.active.as_ref().is_some_and(|key| key.matches(room))
    }

    pub(crate) fn can_leave(&self) -> bool {
        self.active.as_ref().is_none_or(|key| {
            self.draft == Draft::default()
                || draft_bytes(key, &self.draft).is_some_and(|bytes| bytes <= DRAFT_BUDGET)
        })
    }

    /// Restore text only for the same room and membership within this account.
    pub fn switch_conversation(&mut self, room: &talk_api::Conversation) -> SwitchOutcome {
        self.switch_bound(Some(room), false)
    }

    pub(crate) fn switch_bound(
        &mut self,
        room: Option<&talk_api::Conversation>,
        forced: bool,
    ) -> SwitchOutcome {
        let target = self.account().zip(room).map(|(account, r)| DraftKey {
            account: account.into(),
            room: r.token.clone(),
            membership: Some(Arc::new(membership(r).map(str::to_owned))),
        });
        self.switch_room_inner(target, forced)
    }

    /// Standalone editors can use token-only keys. They never match drafts
    /// bound to a Talk conversation by the application.
    pub fn switch_room(&mut self, room: Option<&str>) -> SwitchOutcome {
        self.switch_room_inner(self.token_key(room), false)
    }

    pub fn switch_room_forced(&mut self, room: Option<&str>) -> SwitchOutcome {
        self.switch_room_inner(self.token_key(room), true)
    }

    fn token_key(&self, room: Option<&str>) -> Option<DraftKey> {
        Some(DraftKey::new(self.account()?, room?))
    }

    fn switch_room_inner(&mut self, target: Option<DraftKey>, forced: bool) -> SwitchOutcome {
        if self.account.is_none()
            || self.active == target
            || target.as_ref().is_some_and(|k| k.room.is_empty())
        {
            return SwitchOutcome::default();
        }
        let mut outcome = SwitchOutcome::default();
        if !forced && !self.can_leave() {
            outcome.refused_oversized_draft = true;
            return outcome;
        }
        let incoming = target.as_ref().and_then(|key| self.drafts.take(key));
        outcome.changed = true;
        if let Some(old_key) = self.active.take() {
            let outgoing = std::mem::take(&mut self.draft);
            match self.drafts.store_entries(old_key.clone(), outgoing, true) {
                Ok(evicted) => {
                    outcome.discarded_inactive_drafts = !evicted.is_empty();
                    for DraftEntry { key, draft, cost } in evicted {
                        outcome.displaced_drafts += 1;
                        outcome.displaced_bytes = outcome.displaced_bytes.saturating_add(cost);
                        if draft.text.is_empty() {
                            continue;
                        }
                        if self
                            .insert_recovery(
                                &key,
                                draft.text,
                                draft.selection,
                                draft.silent,
                                RecoveryKind::DisplacedDraft,
                            )
                            .is_ok()
                        {
                            outcome.displaced_recovered += 1;
                        } else {
                            outcome.displaced_lost += 1;
                        }
                    }
                }
                Err(draft) if forced => {
                    outcome.dropped_oversized_draft = true;
                    if !draft.text.is_empty() {
                        let cost = Self::recovery_cost(&old_key, &draft.text).unwrap_or(usize::MAX);
                        if self
                            .insert_recovery(
                                &old_key,
                                draft.text,
                                draft.selection,
                                draft.silent,
                                RecoveryKind::Draft,
                            )
                            .is_ok()
                        {
                            outcome.recovered_oversized = true;
                        } else {
                            outcome.lost_oversized = true;
                            outcome.lost_oversized_bytes = cost;
                        }
                    }
                }
                Err(draft) => {
                    self.active = Some(old_key);
                    self.draft = draft;
                    if let (Some(draft), Some(key)) = (incoming, target) {
                        let _ = self.drafts.put_reserved(key, draft);
                    }
                    outcome.changed = false;
                    outcome.refused_oversized_draft = true;
                    return outcome;
                }
            }
        }
        self.active = target;
        self.draft = incoming.unwrap_or_default();
        self.preedit = false;
        self.writable = false;
        self.mentions = MentionState::default();
        outcome
    }

    pub fn set_writable(&mut self, writable: bool) {
        if self.writable != writable {
            self.writable = writable;
            self.sync_mentions();
        }
    }

    pub fn set_focus(&mut self, focused: bool) {
        if self.focused != focused {
            self.focused = focused;
            self.sync_mentions();
        }
    }

    pub fn set_preedit(&mut self, active: bool) {
        if self.preedit != active {
            self.preedit = active;
            self.sync_mentions();
        }
    }

    pub fn set_silent(&mut self, silent: bool) {
        self.draft.silent = silent;
    }

    pub fn set_reply(&mut self, reply: Option<Reply>) -> bool {
        if reply.as_ref().is_some_and(|reply| {
            self.active.is_none() || !self.writable || !valid_reply_id(&reply.message_id)
        }) {
            return false;
        }
        self.draft.reply = reply;
        true
    }

    pub fn set_text<'a>(&mut self, text: impl Into<Cow<'a, str>>) {
        let text = text.into();
        let selection = Selection::collapsed(text.len());
        self.set_text_and_selection(text, selection)
            .expect("end of text");
    }

    pub fn set_text_and_selection<'a>(
        &mut self,
        text: impl Into<Cow<'a, str>>,
        selection: Selection,
    ) -> Result<(), EditError> {
        let text = text.into();
        if !selection.is_valid_in(&text) {
            return Err(EditError::InvalidSelection);
        }
        if self.draft.text != text {
            match text {
                Cow::Borrowed(value) => value.clone_into(&mut self.draft.text),
                Cow::Owned(value) => self.draft.text = value,
            }
            // Reuse ordinary typing space, but release large deleted pastes.
            let active = &mut self.draft.text;
            if active.capacity() / 4 > active.len().max(MIN_DRAFT_COST) {
                active.shrink_to_fit();
            }
        } else if self.draft.selection == selection {
            return Ok(());
        }
        self.draft.selection = selection;
        self.sync_mentions();
        Ok(())
    }

    pub fn set_selection(&mut self, selection: Selection) -> Result<(), EditError> {
        if !selection.is_valid_in(&self.draft.text) {
            return Err(EditError::InvalidSelection);
        }
        if self.draft.selection != selection {
            self.draft.selection = selection;
            self.sync_mentions();
        }
        Ok(())
    }

    pub fn replace_selection(
        &mut self,
        insertion: &str,
        wrap: bool,
        before: usize,
    ) -> Result<(), EditError> {
        if !self.writable {
            return Err(EditError::NotWritable);
        }
        if self.active.is_none() {
            return Err(EditError::InactiveRoom);
        }
        let edited = edit_selection(
            &self.draft.text,
            self.draft.selection,
            insertion,
            wrap,
            before,
        )?;
        self.draft.text = edited.text;
        self.draft.selection = edited.selection;
        self.sync_mentions();
        Ok(())
    }

    pub fn insert(&mut self, text: &str) -> Result<(), EditError> {
        self.replace_selection(text, false, 0)
    }

    pub fn wrap_selection(&mut self, marker: &str) -> Result<(), EditError> {
        self.replace_selection(marker, true, 0)
    }

    /// Keep a selected URL as the destination, otherwise use the selection as the label.
    pub(crate) fn insert_link(&mut self) -> Result<(), EditError> {
        let selection = self.draft.selection;
        if !selection.is_valid_in(&self.draft.text) {
            return Err(EditError::InvalidSelection);
        }
        let range = selection.range();
        let selected = &self.draft.text[range.clone()];
        let destination = web_link(selected);
        let select_label = range.is_empty() || destination.is_some();
        let label = if select_label { "text" } else { selected };
        let link = if let Some(url) = destination {
            format!("[text](<{url}>)")
        } else {
            format!("[{label}](https://)")
        };
        let url = range.start + label.len() + 3;
        self.insert(&link)?;
        self.draft.selection = if select_label {
            Selection {
                anchor: range.start + 1,
                cursor: range.start + 5,
            }
        } else {
            Selection {
                anchor: url,
                cursor: url + "https://".len(),
            }
        };
        Ok(())
    }

    /// Focus and insert `@` (with leading space if needed); refusal keeps focus.
    pub fn insert_mention_marker(&mut self) -> Result<(), EditError> {
        if !self.writable {
            return Err(EditError::NotWritable);
        }
        if self.active.is_none() {
            return Err(EditError::InactiveRoom);
        }
        if !self.draft.selection.is_valid_in(&self.draft.text) {
            return Err(EditError::InvalidSelection);
        }
        let low = self.draft.selection.range().start;
        let prefix = &self.draft.text[..low];
        let needs_space = !prefix.is_empty() && !prefix.ends_with(' ') && !prefix.ends_with('\n');
        self.replace_selection(if needs_space { " @" } else { "@" }, false, 0)?;
        if !self.focused {
            self.focused = true;
            self.sync_mentions();
        }
        Ok(())
    }

    fn current_mention_query(&self) -> Option<&str> {
        if !self.writable
            || !self.focused
            || self.preedit
            || self.active.is_none()
            || self.draft.selection.anchor != self.draft.selection.cursor
            || !self.draft.selection.is_valid_in(&self.draft.text)
        {
            return None;
        }
        mention_query(&self.draft.text, self.draft.selection.cursor)
    }

    fn sync_mentions(&mut self) {
        let next = self.current_mention_query();
        if self.mentions.query.as_deref() == next {
            return;
        }
        let next = next.map(str::to_owned);
        self.mentions = MentionState::default();
        self.mentions.query = next;
    }

    pub fn mention_query(&self) -> Option<&str> {
        self.mentions.query.as_deref()
    }

    pub fn mention_suggestions(&self) -> &[MentionSuggestion] {
        &self.mentions.suggestions
    }

    pub fn begin_mention_request(&mut self) -> Option<MentionRequest> {
        let query = self.mentions.query.clone()?;
        if self.current_mention_query() != Some(query.as_str()) {
            return None;
        }
        let room = self.room()?.to_owned();
        let id = next_id(&mut self.next_request_id);
        self.mentions.active_request = Some(id);
        Some(MentionRequest { id, room, query })
    }

    pub fn accept_mention_response<I>(&mut self, request: &MentionRequest, candidates: I) -> bool
    where
        I: IntoIterator<Item = MentionCandidate>,
    {
        if self.mentions.active_request != Some(request.id)
            || self.room() != Some(request.room.as_str())
            || self.mentions.query.as_deref() != Some(request.query.as_str())
            || self.current_mention_query() != Some(request.query.as_str())
        {
            return false;
        }
        self.mentions.active_request = None;
        let mut suggestions: Vec<MentionSuggestion> = Vec::new();
        for candidate in candidates {
            let chosen = candidate
                .mention_id
                .filter(|id| !id.is_empty())
                .unwrap_or(candidate.id);
            if !valid_mention_id(&chosen) || suggestions.iter().any(|s| s.id == chosen) {
                continue;
            }
            let label = candidate
                .label
                .filter(|label| !label.is_empty())
                .unwrap_or_else(|| chosen.clone());
            suggestions.push(MentionSuggestion { id: chosen, label });
            if suggestions.len() == MAX_MENTION_SUGGESTIONS {
                break;
            }
        }
        self.mentions.suggestions = suggestions;
        true
    }

    pub fn clear_mentions(&mut self) {
        self.mentions = MentionState::default();
    }

    pub fn complete_mention(&mut self, index: usize) -> bool {
        self.try_complete_mention(index).is_ok()
    }

    pub(crate) fn try_complete_mention(&mut self, index: usize) -> Result<(), EditError> {
        let mentions = std::mem::take(&mut self.mentions);
        let query = mentions
            .query
            .as_deref()
            .ok_or(EditError::InvalidSelection)?;
        if self.current_mention_query() != Some(query) {
            return Err(EditError::InvalidSelection);
        }
        let text = mentions
            .suggestions
            .get(index)
            .and_then(|suggestion| mention_text(&suggestion.id))
            .ok_or(EditError::InvalidSelection)?;
        let result = self.replace_selection(&text, false, 1 + query.len());
        if result.is_err() {
            self.mentions = mentions;
        }
        result
    }

    /// Scrub unauthorized quoted replies for `account`; returns active cleared.
    pub fn scrub_account_replies(
        &mut self,
        account: &str,
        mut authorized: impl FnMut(&str) -> bool,
    ) -> bool {
        self.drafts.scrub_replies(account, &mut authorized);
        let active = self.account.as_deref() == Some(account)
            && self.draft.reply.is_some()
            && self.room().is_some_and(|room| !authorized(room));
        if active {
            self.draft.reply = None;
        }
        active
    }

    /// Remove drafts for missing accounts; purge active session if removed.
    pub fn retain_accounts(&mut self, mut keep: impl FnMut(&str) -> bool) {
        let active = self.account.as_deref();
        let active_kept = active.is_none_or(&mut keep);
        let mut retain = |account: &str| {
            if Some(account) == active {
                active_kept
            } else {
                keep(account)
            }
        };
        self.drafts.retain_accounts(&mut retain);
        self.recovery.retain(|entry| retain(&entry.key.account));
        if !active_kept {
            self.account = None;
            self.pending.clear();
            self.clear_composer();
        }
    }

    /// Atomically validate and reserve recovery, clearing the composer only on
    /// success. The scheduler should reserve capacity before calling; rejections
    /// leave the draft intact and failures are reported via `send_failed`.
    pub fn begin_send(&mut self) -> Result<SendRequest, SendError> {
        self.reserve_send(false)
    }

    pub(crate) fn reserve_send(&mut self, scheduled: bool) -> Result<SendRequest, SendError> {
        if !self.writable {
            return Err(SendError::NotWritable);
        }
        let Some(key) = self.active.as_ref() else {
            return Err(SendError::InactiveRoom);
        };
        if self.preedit {
            return Err(SendError::PreeditActive);
        }
        if self.draft.text.chars().all(char::is_whitespace) {
            return Err(SendError::EmptyDraft);
        }
        let reply_to = match &self.draft.reply {
            Some(reply) if !valid_reply_id(&reply.message_id) => {
                return Err(SendError::EmptyIdentifier);
            }
            Some(reply) => Some(reply.message_id.clone()),
            None => None,
        };
        if self.pending.iter().any(|p| &p.key == key) {
            return Err(SendError::RoomBusy);
        }
        let cost = self.recovery_charge(key, &self.draft.text)?;
        let key = key.clone();
        let id = SendId(next_id(&mut self.next_send_id));
        let silent = self.draft.silent;
        let text = std::mem::take(&mut self.draft.text);
        let request = SendRequest {
            id,
            room: key.room.clone(),
            text: text.clone(),
            reply_to,
            silent,
        };
        self.draft = Draft::default();
        self.clear_mentions();
        self.pending.push(PendingSend {
            id,
            key,
            text: text.into_boxed_str(),
            silent,
            scheduled,
            cost,
        });
        Ok(request)
    }

    /// Only for a synchronous refusal, before the editor can accept newer input.
    pub(crate) fn undo_send(&mut self, id: SendId, selection: Selection, reply: Option<Reply>) {
        let pending = self.pending.pop().expect("just reserved");
        assert_eq!(pending.id, id);
        self.draft = Draft {
            text: pending.text.into_string(),
            selection,
            reply,
            silent: pending.silent,
        };
        self.sync_mentions();
    }

    fn take_pending(&mut self, id: SendId) -> Option<PendingSend> {
        let index = self.pending.iter().position(|p| p.id == id)?;
        Some(self.pending.remove(index))
    }

    pub fn send_succeeded(&mut self, id: SendId) -> bool {
        self.take_pending(id).is_some()
    }

    /// Recover one failed send exactly once above newer authored text. If the
    /// active merge or inactive reservation fails, the exact original payload
    /// is returned in `TooLarge` once; no draft is overwritten or evicted.
    pub fn send_failed(&mut self, id: SendId) -> Result<RecoveryTarget, RecoveryError> {
        self.recover_failed_send(id, &[])
    }

    /// Keep a revoked room's reserved send separate from a potentially larger newer draft.
    pub fn recover_failed_send(
        &mut self,
        id: SendId,
        revoked: &[String],
    ) -> Result<RecoveryTarget, RecoveryError> {
        let pending = self.take_pending(id).ok_or(RecoveryError::Stale)?;
        if self.account.as_ref() != Some(&pending.key.account) {
            return Err(RecoveryError::Stale);
        }
        self.recover_pending(pending, revoked)
            .map_err(RecoveryError::TooLarge)
    }

    fn recover_pending(
        &mut self,
        pending: PendingSend,
        revoked: &[String],
    ) -> Result<RecoveryTarget, UnrecoveredSend> {
        let PendingSend {
            id,
            key,
            text,
            silent,
            ..
        } = pending;
        let failed_selection = Selection::collapsed(text.len());
        // Never prepend scheduled text to a draft that Enter would send now.
        if !pending.scheduled && !revoked.contains(&key.room) {
            if self.active.as_ref() == Some(&key) {
                let was_default = self.draft == Draft::default();
                if !self.preedit && DraftCache::recover(&key, &mut self.draft, &text) {
                    if was_default {
                        self.draft.silent = silent;
                    }
                    self.sync_mentions();
                    return Ok(RecoveryTarget::Active);
                }
            } else if self.drafts.recover_in_place(&key, &text, silent).is_ok() {
                return Ok(RecoveryTarget::Inactive);
            }
        }
        self.insert_recovery(
            &key,
            text.into_string(),
            failed_selection,
            silent,
            RecoveryKind::FailedSend,
        )
        .map(RecoveryTarget::Recovery)
        .map_err(|text| UnrecoveredSend {
            id,
            room: key.room,
            text,
        })
    }
}

redacted_debug!(
    Authoring,
    Draft,
    DraftCache,
    DraftKey,
    EditedText,
    MentionCandidate,
    MentionRequest,
    MentionSuggestion,
    Reply,
    SendId,
    SendRequest,
    UnrecoveredSend,
);

#[cfg(test)]
#[path = "composer/tests.rs"]
mod tests;
