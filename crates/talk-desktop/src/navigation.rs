//! Keyboard room navigation.
//!
//! Look up a conversation by token so that reordering a live list cannot
//! change which search result or conversation a key press acts on.

use slint::{ComponentHandle, Model, ModelRc};

use crate::host::NativeNotice;
use crate::{Channel, Desktop};

pub const NO_UNREAD_NOTICE: &str = "No other unread conversations in this list";

/// Visible-row traversal shared with the historical native host. `start_row`
/// is the active visible row, or -1/count when the active row is not visible;
/// navigation always advances before considering a row.
///
/// Plain navigation stops at the ends. Unread-only navigation wraps, never
/// returns the start row and only visits rows accepted by `is_unread`. The
/// predicate is not called for plain navigation. Returns `None` when no row
/// qualifies.
fn adjacent_row(
    visible_count: usize,
    start_row: isize,
    forward: bool,
    unread_only: bool,
    mut is_unread: impl FnMut(usize) -> bool,
) -> Option<usize> {
    let count = isize::try_from(visible_count).ok()?;
    if count <= 0 {
        return None;
    }
    let mut row = start_row;
    for _ in 0..count {
        row += if forward { 1 } else { -1 };
        if row < 0 || row >= count {
            if !unread_only {
                break;
            }
            row = if forward { 0 } else { count - 1 };
        }
        if row == start_row {
            break;
        }
        if !unread_only || is_unread(row as usize) {
            return Some(row as usize);
        }
    }
    None
}

fn room_row(rooms: &ModelRc<Channel>, token: &str) -> isize {
    // Avoid formatting every room's preview just to locate its token.
    let row = match rooms.as_any().downcast_ref::<crate::models::RoomModel>() {
        Some(model) => model.index_of(token),
        None => rooms.iter().position(|room| room.token == token),
    };
    row.map_or(-1, |i| i as isize)
}

fn navigate_rooms(ui: &Desktop, notice: &NativeNotice, forward: bool, unread_only: bool) {
    let rooms = ui.get_rooms();
    let count = rooms.row_count();
    let current = room_row(&rooms, ui.get_active().as_str());
    let start = if current >= 0 {
        current
    } else if forward {
        -1
    } else {
        count as isize
    };
    // Scanning for the next unread chat only needs counts, even when every
    // conversation has a long preview or none are unread.
    let live = rooms.as_any().downcast_ref::<crate::models::RoomModel>();
    let destination = adjacent_row(count, start, forward, unread_only, |row| match live {
        Some(model) => model.unread_at(row),
        None => rooms.row_data(row).is_some_and(|room| room.unread > 0),
    });
    let Some(destination) = destination else {
        if unread_only {
            notice.show(NO_UNREAD_NOTICE);
        }
        return;
    };
    ui.invoke_reveal_room(destination as i32);
    if let Some(room) = rooms.row_data(destination) {
        ui.invoke_select_room(room.token);
    }
}

pub fn install_room_navigation(ui: &Desktop, notice: NativeNotice) {
    ui.on_room_row(|rooms, token| room_row(&rooms, &token) as i32);
    let weak = ui.as_weak();
    ui.on_navigate_room(move |forward, unread_only| {
        if let Some(ui) = weak.upgrade() {
            navigate_rooms(&ui, &notice, forward, unread_only);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nav(
        count: usize,
        start: isize,
        forward: bool,
        unread_only: bool,
        unread: &[usize],
    ) -> Option<usize> {
        adjacent_row(count, start, forward, unread_only, |row| {
            unread.contains(&row)
        })
    }

    #[test]
    fn plain_navigation_stops_at_both_ends() {
        assert_eq!(nav(5, 1, true, false, &[]), Some(2));
        assert_eq!(nav(5, 1, false, false, &[]), Some(0));
        assert_eq!(nav(5, 4, true, false, &[]), None);
        assert_eq!(nav(5, 0, false, false, &[]), None);
        assert_eq!(nav(1, 0, true, false, &[]), None);
        assert_eq!(nav(1, 0, false, false, &[]), None);
        assert_eq!(nav(0, -1, true, false, &[]), None);
        assert_eq!(nav(0, 0, false, false, &[]), None);
    }

    #[test]
    fn unread_navigation_wraps_and_skips_the_start_row() {
        assert_eq!(nav(5, 1, true, true, &[1, 3]), Some(3));
        assert_eq!(nav(5, 1, false, true, &[1, 3]), Some(3));
        assert_eq!(nav(5, 3, true, true, &[1, 3]), Some(1));
        assert_eq!(nav(5, 3, false, true, &[1, 3]), Some(1));
        assert_eq!(nav(1, 0, true, true, &[0]), None);
        assert_eq!(nav(0, -1, true, true, &[]), None);
        assert_eq!(nav(3, 1, true, true, &[]), None);
    }

    #[test]
    fn missing_active_row_starts_from_the_matching_end() {
        assert_eq!(nav(5, -1, true, false, &[]), Some(0));
        assert_eq!(nav(5, 5, false, false, &[]), Some(4));
        assert_eq!(nav(5, -1, true, true, &[1, 3]), Some(1));
        assert_eq!(nav(5, 5, false, true, &[1, 3]), Some(3));
    }
}
