//! Ordered changes for the room list and message timeline.
//!
//! The models apply these operations in sequence. Room lists can reorder
//! arbitrarily, while the timeline already knows its insert and remove sites.

use std::collections::HashMap;
use std::fmt;

/// One structural change to an id list. Apply changes in order.
#[derive(Clone, PartialEq, Eq)]
pub enum ListChange {
    Remove { at: usize, count: usize },
    Insert { at: usize, ids: Vec<String> },
    Update { at: usize, id: String },
}

impl fmt::Debug for ListChange {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Remove { at, count } => formatter
                .debug_struct("Remove")
                .field("at", at)
                .field("count", count)
                .finish(),
            Self::Insert { at, ids } => formatter
                .debug_struct("Insert")
                .field("at", at)
                .field("count", &ids.len())
                .finish(),
            Self::Update { at, .. } => formatter.debug_struct("Update").field("at", at).finish(),
        }
    }
}

/// Incremental summary for a lazy UI model. `reset` asks the caller to reload
/// ids from the owner; identical refreshes produce an empty delta.
#[derive(Clone, PartialEq, Eq, Default)]
pub struct ListDelta {
    pub reset: bool,
    pub changes: Vec<ListChange>,
}

impl fmt::Debug for ListDelta {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ListDelta")
            .field("reset", &self.reset)
            .field("changes", &self.changes.len())
            .finish()
    }
}

impl ListDelta {
    // Removed positions are original indices in descending order. Inserts
    // use final indices in ascending order. Group adjacent notifications.
    pub(crate) fn remove(&mut self, index: usize) {
        if let Some(ListChange::Remove { at, count }) = self.changes.last_mut()
            && *at == index + 1
        {
            *at = index;
            *count += 1;
        } else {
            self.changes.push(ListChange::Remove {
                at: index,
                count: 1,
            });
        }
    }

    /// Filter in place. Each removal is relative to the already kept prefix.
    pub(crate) fn retain(ids: &mut Vec<String>, keep: impl Fn(&str) -> bool) -> Self {
        let mut delta = Self::default();
        let mut kept = 0;
        ids.retain(|id| {
            if keep(id) {
                kept += 1;
                return true;
            }
            match delta.changes.last_mut() {
                Some(ListChange::Remove { at, count }) if *at == kept => *count += 1,
                _ => delta
                    .changes
                    .push(ListChange::Remove { at: kept, count: 1 }),
            }
            false
        });
        delta
    }

    pub(crate) fn insert(&mut self, index: usize, id: String) {
        if let Some(ListChange::Insert { at, ids }) = self.changes.last_mut()
            && *at + ids.len() == index
        {
            ids.push(id);
        } else {
            self.changes.push(ListChange::Insert {
                at: index,
                ids: vec![id],
            });
        }
    }

    pub fn is_empty(&self) -> bool {
        !self.reset && self.changes.is_empty()
    }

    pub(crate) fn changed_row(id: &str, at: usize, to: usize) -> Self {
        let mut delta = Self::default();
        if at == to {
            delta.changes.push(ListChange::Update { at, id: id.into() });
        } else {
            delta.remove(at);
            delta.insert(to, id.into());
        }
        delta
    }

    pub(crate) fn reset() -> Self {
        Self {
            reset: true,
            changes: Vec::new(),
        }
    }

    /// Only existing rows can have changed. The changed IDs are sorted by token.
    pub(crate) fn updates(ids: &[String], changed: &[String]) -> Self {
        if changed.is_empty() {
            return Self::default();
        }
        let changes = ids
            .iter()
            .enumerate()
            .filter(|(_, id)| changed.binary_search(id).is_ok())
            .map(|(at, id)| ListChange::Update { at, id: id.clone() })
            .collect();
        Self {
            reset: false,
            changes,
        }
    }

    /// Compare unique IDs. Remove from the end, insert at final positions,
    /// then notify changes to retained rows. Changed IDs are sorted by token.
    pub(crate) fn between(old: &[String], new: &[String], changed: &[String]) -> Self {
        if old == new {
            return Self::updates(new, changed);
        }
        let mut delta = Self::default();
        if old.is_empty() {
            delta.changes.push(ListChange::Insert {
                at: 0,
                ids: new.to_vec(),
            });
            return delta;
        }
        if new.is_empty() {
            delta.changes.push(ListChange::Remove {
                at: 0,
                count: old.len(),
            });
            return delta;
        }

        let (old_kept, new_kept) = retained_rows(old, new);
        for (index, kept) in old_kept.into_iter().enumerate().rev() {
            if !kept {
                delta.remove(index);
            }
        }
        for (index, id) in new.iter().enumerate() {
            if !new_kept[index] {
                delta.insert(index, id.clone());
            }
        }
        for (at, id) in new.iter().enumerate() {
            if new_kept[at] && changed.binary_search(id).is_ok() {
                delta
                    .changes
                    .push(ListChange::Update { at, id: id.clone() });
            }
        }
        delta
    }
}

/// Keep a longest increasing subsequence of old positions in the new list.
/// For each length, store the row ending at the smallest old index.
/// Follow its predecessors to identify the rows that can stay put.
fn retained_rows(old: &[String], new: &[String]) -> (Vec<bool>, Vec<bool>) {
    struct Row {
        old: usize,
        new: usize,
        previous: Option<usize>,
    }

    let positions: HashMap<_, _> = old.iter().enumerate().map(|(i, id)| (id, i)).collect();
    let mut rows: Vec<Row> = Vec::with_capacity(old.len().min(new.len()));
    let mut tails: Vec<usize> = Vec::new();
    for (index, id) in new.iter().enumerate() {
        let Some(&position) = positions.get(id) else {
            continue;
        };
        let length = tails.partition_point(|&i| rows[i].old < position);
        let at = rows.len();
        rows.push(Row {
            old: position,
            new: index,
            previous: tails[..length].last().copied(),
        });
        if length == tails.len() {
            tails.push(at);
        } else {
            tails[length] = at;
        }
    }

    let mut old_kept = vec![false; old.len()];
    let mut new_kept = vec![false; new.len()];
    let mut current = tails.last().copied();
    while let Some(index) = current {
        let row = &rows[index];
        old_kept[row.old] = true;
        new_kept[row.new] = true;
        current = row.previous;
    }
    (old_kept, new_kept)
}
