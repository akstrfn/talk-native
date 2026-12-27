//! Breakout room operations for the typed Talk client.

use std::collections::BTreeMap;
use std::fmt;

use reqwest::Method;
use serde::Serialize;
use serde_json::Value;

use super::Client;
use super::ocs::{encode_json, format_query};
use crate::error::ApiError;
use crate::model::Conversation;
use crate::parse;

/// Request parameters for `configure_breakout_rooms`.
///
/// `Debug` redacts attendee identities.
#[derive(Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct ConfigureBreakoutRooms {
    pub mode: i32,
    pub amount: i32,
    pub attendee_map: BTreeMap<String, i32>,
}

impl fmt::Debug for ConfigureBreakoutRooms {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ConfigureBreakoutRooms")
            .field("mode", &self.mode)
            .field("amount", &self.amount)
            .field("attendee_map", &"<redacted>")
            .finish()
    }
}

/// Request parameters for `update_breakout_room_attendees`.
///
/// `Debug` redacts attendee identities.
#[derive(Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct UpdateBreakoutRoomAttendees {
    pub attendee_map: BTreeMap<String, i32>,
}

impl fmt::Debug for UpdateBreakoutRoomAttendees {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("UpdateBreakoutRoomAttendees")
            .field("attendee_map", &"<redacted>")
            .finish()
    }
}

#[derive(Serialize)]
struct ConfigureBreakoutRoomsBody<'a> {
    mode: i32,
    amount: i32,
    #[serde(rename = "attendeeMap", skip_serializing_if = "Option::is_none")]
    attendee_map: Option<&'a str>,
}

#[derive(Serialize)]
struct BroadcastBody<'a> {
    message: &'a str,
}

#[derive(Serialize)]
struct UpdateBreakoutRoomAttendeesBody<'a> {
    #[serde(rename = "attendeeMap")]
    attendee_map: &'a str,
}

#[derive(Serialize)]
struct SwitchBreakoutRoomBody<'a> {
    target: &'a str,
}

fn breakout_path(token: &str, suffix: &str) -> String {
    super::ocs::token_path("v1/breakout-rooms", token, suffix)
}

fn encode_attendee_map(
    operation: &'static str,
    attendee_map: &BTreeMap<String, i32>,
) -> Result<String, ApiError> {
    serde_json::to_string(attendee_map)
        .map_err(|_| ApiError::parse(operation, "Failed to encode attendee map"))
}

fn breakout_list_from_data(
    operation: &'static str,
    data: Option<Value>,
) -> Result<Vec<Conversation>, ApiError> {
    let Some(value) = data else {
        return Ok(Vec::new());
    };
    parse::parse_breakout_room_list_results(operation, &value)
}

fn breakout_room_from_data(
    operation: &'static str,
    data: Option<Value>,
    expected_token: &str,
) -> Result<Conversation, ApiError> {
    let Some(Value::Object(object)) = data else {
        return Err(ApiError::parse(operation, "Expected conversation object"));
    };
    let conversation = parse::parse_breakout_room_result(operation, &object)?;
    if conversation.token != expected_token {
        return Err(ApiError::parse(
            operation,
            "Conversation token does not match request",
        ));
    }
    Ok(conversation)
}

impl Client {
    /// Configures breakout rooms for the parent conversation, gated by
    /// `breakout-rooms-v1`.
    ///
    /// `attendee_map` is serialized as a JSON-encoded string in `attendeeMap`
    /// (sorted by attendee key) and omitted when empty.
    pub async fn configure_breakout_rooms(
        &self,
        token: &str,
        request: ConfigureBreakoutRooms,
    ) -> Result<Vec<Conversation>, ApiError> {
        let operation = "configure_breakout_rooms";
        parse::validate_conversation_token(operation, token)?;
        if request.mode <= 0 || request.amount <= 0 {
            return Err(ApiError::invalid_request(
                operation,
                "Conversation token, mode, and amount are required",
            ));
        }
        let auth = self.session_auth(operation)?;
        self.ensure_feature(operation, &auth, "breakout-rooms-v1")
            .await?;
        let attendee_map = if request.attendee_map.is_empty() {
            None
        } else {
            Some(encode_attendee_map(operation, &request.attendee_map)?)
        };
        let body = encode_json(
            operation,
            &ConfigureBreakoutRoomsBody {
                mode: request.mode,
                amount: request.amount,
                attendee_map: attendee_map.as_deref(),
            },
        )?;
        let path = breakout_path(token, "");
        let data = self
            .ocs_write_payload(
                operation,
                &auth,
                Method::POST,
                &path,
                format_query(),
                Some(body),
            )
            .await?;
        breakout_list_from_data(operation, data)
    }

    /// Removes the breakout rooms and returns the parent conversation.
    pub async fn remove_breakout_rooms(&self, token: &str) -> Result<Conversation, ApiError> {
        let operation = "remove_breakout_rooms";
        parse::validate_conversation_token(operation, token)?;
        let auth = self.session_auth(operation)?;
        self.ensure_feature(operation, &auth, "breakout-rooms-v1")
            .await?;
        let path = breakout_path(token, "");
        let data = self
            .ocs_write_payload(
                operation,
                &auth,
                Method::DELETE,
                &path,
                format_query(),
                None,
            )
            .await?;
        breakout_room_from_data(operation, data, token)
    }

    /// Broadcasts a message to breakout rooms.
    pub async fn broadcast_breakout_rooms_message(
        &self,
        token: &str,
        message: &str,
    ) -> Result<Vec<Conversation>, ApiError> {
        let operation = "broadcast_breakout_rooms_message";
        parse::validate_conversation_token(operation, token)?;
        if message.is_empty() {
            return Err(ApiError::invalid_request(
                operation,
                "Conversation token and message are required",
            ));
        }
        let auth = self.session_auth(operation)?;
        self.ensure_feature(operation, &auth, "breakout-rooms-v1")
            .await?;
        let body = encode_json(operation, &BroadcastBody { message })?;
        let path = breakout_path(token, "/broadcast");
        let data = self
            .ocs_write_payload(
                operation,
                &auth,
                Method::POST,
                &path,
                format_query(),
                Some(body),
            )
            .await?;
        breakout_list_from_data(operation, data)
    }

    /// Moves attendees between breakout rooms.
    pub async fn update_breakout_room_attendees(
        &self,
        token: &str,
        request: UpdateBreakoutRoomAttendees,
    ) -> Result<Vec<Conversation>, ApiError> {
        let operation = "update_breakout_room_attendees";
        parse::validate_conversation_token(operation, token)?;
        if request.attendee_map.is_empty() {
            return Err(ApiError::invalid_request(
                operation,
                "Conversation token and attendee map are required",
            ));
        }
        let auth = self.session_auth(operation)?;
        self.ensure_feature(operation, &auth, "breakout-rooms-v1")
            .await?;
        let attendee_map = encode_attendee_map(operation, &request.attendee_map)?;
        let body = encode_json(
            operation,
            &UpdateBreakoutRoomAttendeesBody {
                attendee_map: &attendee_map,
            },
        )?;
        let path = breakout_path(token, "/attendees");
        let data = self
            .ocs_write_payload(
                operation,
                &auth,
                Method::POST,
                &path,
                format_query(),
                Some(body),
            )
            .await?;
        breakout_list_from_data(operation, data)
    }

    /// Requests moderator assistance in a breakout room.
    pub async fn request_breakout_room_assistance(
        &self,
        token: &str,
    ) -> Result<Conversation, ApiError> {
        let operation = "request_breakout_room_assistance";
        parse::validate_conversation_token(operation, token)?;
        let auth = self.session_auth(operation)?;
        self.ensure_feature(operation, &auth, "breakout-rooms-v1")
            .await?;
        let path = breakout_path(token, "/request-assistance");
        let data = self
            .ocs_write_payload(operation, &auth, Method::POST, &path, format_query(), None)
            .await?;
        breakout_room_from_data(operation, data, token)
    }

    /// Resets moderator assistance in a breakout room.
    pub async fn reset_breakout_room_assistance(
        &self,
        token: &str,
    ) -> Result<Conversation, ApiError> {
        let operation = "reset_breakout_room_assistance";
        parse::validate_conversation_token(operation, token)?;
        let auth = self.session_auth(operation)?;
        self.ensure_feature(operation, &auth, "breakout-rooms-v1")
            .await?;
        let path = breakout_path(token, "/request-assistance");
        let data = self
            .ocs_write_payload(
                operation,
                &auth,
                Method::DELETE,
                &path,
                format_query(),
                None,
            )
            .await?;
        breakout_room_from_data(operation, data, token)
    }

    /// Starts breakout rooms.
    pub async fn start_breakout_rooms(&self, token: &str) -> Result<Vec<Conversation>, ApiError> {
        let operation = "start_breakout_rooms";
        parse::validate_conversation_token(operation, token)?;
        let auth = self.session_auth(operation)?;
        self.ensure_feature(operation, &auth, "breakout-rooms-v1")
            .await?;
        let path = breakout_path(token, "/rooms");
        let data = self
            .ocs_write_payload(operation, &auth, Method::POST, &path, format_query(), None)
            .await?;
        breakout_list_from_data(operation, data)
    }

    /// Stops breakout rooms.
    pub async fn stop_breakout_rooms(&self, token: &str) -> Result<Vec<Conversation>, ApiError> {
        let operation = "stop_breakout_rooms";
        parse::validate_conversation_token(operation, token)?;
        let auth = self.session_auth(operation)?;
        self.ensure_feature(operation, &auth, "breakout-rooms-v1")
            .await?;
        let path = breakout_path(token, "/rooms");
        let data = self
            .ocs_write_payload(
                operation,
                &auth,
                Method::DELETE,
                &path,
                format_query(),
                None,
            )
            .await?;
        breakout_list_from_data(operation, data)
    }

    /// Switches the current participant into `target`, returning that target
    /// room (not the parent conversation).
    pub async fn switch_breakout_room(
        &self,
        token: &str,
        target: &str,
    ) -> Result<Conversation, ApiError> {
        let operation = "switch_breakout_room";
        parse::validate_conversation_token(operation, token)?;
        parse::validate_path_segment(operation, "Target", target)?;
        let auth = self.session_auth(operation)?;
        self.ensure_feature(operation, &auth, "breakout-rooms-v1")
            .await?;
        let body = encode_json(operation, &SwitchBreakoutRoomBody { target })?;
        let path = breakout_path(token, "/switch");
        let data = self
            .ocs_write_payload(
                operation,
                &auth,
                Method::POST,
                &path,
                format_query(),
                Some(body),
            )
            .await?;
        breakout_room_from_data(operation, data, target)
    }
}
