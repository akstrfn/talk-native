use std::collections::BTreeMap;

pub use crate::support::{AUTH, authenticated, session_with_features};
use talk_api::{ConfigureBreakoutRooms, UpdateBreakoutRoomAttendees};

pub fn attendee_map(entries: &[(&str, i32)]) -> BTreeMap<String, i32> {
    entries
        .iter()
        .map(|(key, value)| ((*key).to_owned(), *value))
        .collect()
}

pub fn configure_request(
    mode: i32,
    amount: i32,
    entries: &[(&str, i32)],
) -> ConfigureBreakoutRooms {
    let mut request = ConfigureBreakoutRooms::default();
    request.mode = mode;
    request.amount = amount;
    request.attendee_map = attendee_map(entries);
    request
}

pub fn update_attendees_request(entries: &[(&str, i32)]) -> UpdateBreakoutRoomAttendees {
    let mut request = UpdateBreakoutRoomAttendees::default();
    request.attendee_map = attendee_map(entries);
    request
}
