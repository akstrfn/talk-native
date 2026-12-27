//! Bounded inactive-room LRU cache.

use std::collections::VecDeque;

use super::{Failure, SelectionId, Session, Update, has_expiring_rows, same_room};
use crate::timeline::{Timeline, message_bytes};
use talk_api::MessagePage;

pub(crate) const MAX_PRELOADS: usize = 2;
pub const MAX_CACHED_ROOMS: usize = 20;
pub const MAX_CACHED_ROWS: usize = 100;
pub const MAX_CACHE_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CacheStats {
    pub rooms: usize,
    pub rows: usize,
    pub bytes: usize,
}

/// The timeline and its wire cursors move together between session and cache.
#[derive(Default)]
pub(super) struct RoomHistory {
    pub timeline: Timeline,
    pub forward_cursor: String,
    pub older_cursor: String,
}

impl RoomHistory {
    fn retain_tail(&mut self, limit: usize) {
        let trimmed = self.timeline.len() > limit;
        self.timeline.cache_tail(limit);
        if trimmed && let Some(id) = self.timeline.first_id() {
            id.clone_into(&mut self.older_cursor);
        }
    }
}

struct Entry {
    token: String,
    history: RoomHistory,
    cost: usize,
}

/// Selecting a room removes it from the queue. Leaving it puts it at the
/// back, so the oldest of at most 20 inactive rooms is always at the front.
#[derive(Default)]
pub(super) struct WarmCache {
    entries: VecDeque<Entry>,
}

impl WarmCache {
    pub fn remember(&mut self, token: String, mut history: RoomHistory) {
        self.remove(&token);
        if history.timeline.history_limited() {
            return;
        }
        history.retain_tail(MAX_CACHED_ROWS);
        let cost = history.timeline.cache_bytes();
        self.entries.push_back(Entry {
            token,
            history,
            cost,
        });
        if self.entries.len() > MAX_CACHED_ROOMS {
            self.entries.pop_front();
        }
        let mut excess = self.bytes().saturating_sub(MAX_CACHE_BYTES);
        while excess > 0 {
            let Some(oldest) = self.entries.front_mut() else {
                break;
            };
            if oldest.cost > excess {
                // Drop the prefix in one move, keeping the remaining wire anchor.
                let mut keep = oldest.history.timeline.len();
                for row in oldest.history.timeline.rows() {
                    let bytes = message_bytes(row);
                    oldest.cost -= bytes;
                    excess = excess.saturating_sub(bytes);
                    keep -= 1;
                    if excess == 0 {
                        break;
                    }
                }
                if keep > 0 {
                    oldest.history.retain_tail(keep);
                    break;
                }
            }
            // Evict any remaining hidden mutation state with the last row.
            excess = excess.saturating_sub(oldest.cost);
            self.entries.pop_front();
        }
    }

    fn bytes(&self) -> usize {
        self.entries.iter().map(|e| e.cost).sum()
    }

    pub fn history(&self, token: &str) -> Option<&RoomHistory> {
        self.entries
            .iter()
            .find(|e| e.token == token)
            .map(|e| &e.history)
    }

    pub fn take(&mut self, token: &str) -> Option<RoomHistory> {
        let index = self.entries.iter().position(|entry| entry.token == token)?;
        self.entries.remove(index).map(|entry| entry.history)
    }

    pub fn remove(&mut self, token: &str) {
        self.take(token);
    }

    pub fn stats(&self) -> CacheStats {
        CacheStats {
            rooms: self.entries.len(),
            rows: self.entries.iter().map(|e| e.history.timeline.len()).sum(),
            bytes: self.bytes(),
        }
    }
}

/// A one-shot startup read belongs to the original selection and room policy.
#[derive(Clone, PartialEq, Eq)]
pub struct Preload {
    pub(crate) selection: SelectionId,
    pub(crate) room: String,
    pub(crate) revision: u64,
}

impl Session {
    pub(crate) fn preload_targets(&self) -> impl Iterator<Item = Preload> {
        self.rooms
            .tokens()
            .filter_map(|token| {
                let room = self.rooms.authorized(token)?;
                if token == self.active_token || room.is_archived || !self.room_cacheable(token) {
                    return None;
                }
                room.last_message.as_ref()?;
                Some(Preload {
                    selection: self.selection?,
                    room: token.to_owned(),
                    revision: self.rooms.revision(token)?,
                })
            })
            .take(MAX_PRELOADS)
    }

    /// Cache fills never change the active timeline or produce alerts.
    /// Lost access follows the same revocation path as foreground history.
    pub(crate) fn finish_preload(
        &mut self,
        target: Preload,
        result: Result<MessagePage, Failure>,
    ) -> Option<Update> {
        let token = target.room;
        if self.selection != Some(target.selection)
            || self.rooms.revision(&token) != Some(target.revision)
        {
            return None;
        }
        let page = match result {
            Err(error) if error.is_access_lost() => return Some(self.revoke_room(&token, error)),
            Ok(page) => page,
            _ => return None,
        };
        if page.not_modified || self.capabilities.is_none() || !self.room_cacheable(&token) {
            return None;
        }
        let room = self.rooms.authorized(&token)?;
        if room.is_archived {
            return None;
        }
        let tail = room.last_message.as_ref()?;
        let messages = same_room(&token, page.messages);
        if has_expiring_rows(&messages) {
            return None;
        }
        let mut history = RoomHistory::default();
        let report = history.timeline.replace_recent(messages);
        if history.timeline.last_id()? != tail.id {
            return None;
        }
        history.forward_cursor = report.last_wire_id.unwrap_or_default();
        history.older_cursor = page
            .last_given_message_id
            .or(report.first_wire_id)
            .unwrap_or_default();
        self.warm.remember(token, history);
        None
    }
}
