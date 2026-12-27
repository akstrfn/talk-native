//! Room, participant and membership operations for the typed Talk client.

use std::collections::BTreeMap;
use std::fmt;

use reqwest::Method;
use serde::Serialize;
use serde_json::Value;

use super::ocs::{encode_json, format_query};
use super::{Client, bool_flag, validate_identifier};
use crate::error::ApiError;
use crate::model::{
    AddParticipantResult, Conversation, JoinConversationResult, NotificationLevel, Participant,
    UserSuggestion,
};
use crate::parse;
use crate::server::percent_encode;

/// Request parameters for `create_conversation`.
///
/// `Debug` redacts room names, invitations, descriptions, object identifiers
/// and passwords.
#[derive(Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct CreateConversation {
    pub room_type: i32,
    pub invite: String,
    pub room_name: String,
    pub source: String,
    pub object_type: String,
    pub object_id: String,
    pub password: String,
    pub read_only: Option<i32>,
    pub listable: Option<i32>,
    pub message_expiration: Option<i32>,
    pub permissions: Option<i32>,
    pub recording_consent: Option<i32>,
    pub mention_permissions: Option<i32>,
    pub description: String,
}

impl fmt::Debug for CreateConversation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CreateConversation")
            .field("room_type", &self.room_type)
            .field("invite", &"<redacted>")
            .field("room_name", &"<redacted>")
            .field("source", &"<redacted>")
            .field("object_type", &"<redacted>")
            .field("object_id", &"<redacted>")
            .field("password", &"<redacted>")
            .field("read_only", &self.read_only)
            .field("listable", &self.listable)
            .field("message_expiration", &self.message_expiration)
            .field("permissions", &self.permissions)
            .field("recording_consent", &self.recording_consent)
            .field("mention_permissions", &self.mention_permissions)
            .field("description", &"<redacted>")
            .finish()
    }
}

/// Request parameters for `fetch_participants` and breakout participants.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct FetchParticipants {
    pub include_status: bool,
}

/// Request parameters for `add_participant`.
///
/// `Debug` redacts the participant identity and source.
#[derive(Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct AddParticipant {
    pub participant: String,
    pub source: String,
}

impl fmt::Debug for AddParticipant {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AddParticipant")
            .field("participant", &"<redacted>")
            .field("source", &"<redacted>")
            .finish()
    }
}

/// Request parameters for `join_conversation`.
///
/// `Debug` redacts the room password.
#[derive(Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct JoinConversation {
    pub password: String,
    pub force: bool,
}

impl fmt::Debug for JoinConversation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("JoinConversation")
            .field("password", &"<redacted>")
            .field("force", &self.force)
            .finish()
    }
}

/// Request parameters for `set_attendee_permissions`.
///
/// `Debug` redacts the attendee id and permission method text.
#[derive(Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct UpdateAttendeePermissions {
    pub attendee_id: String,
    pub method: String,
    pub permissions: i32,
}

impl fmt::Debug for UpdateAttendeePermissions {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("UpdateAttendeePermissions")
            .field("attendee_id", &"<redacted>")
            .field("method", &"<redacted>")
            .field("permissions", &self.permissions)
            .finish()
    }
}

/// Request parameters for `set_all_attendee_permissions`.
///
/// `Debug` redacts the permission method text.
#[derive(Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct UpdateAllAttendeePermissions {
    pub method: String,
    pub permissions: i32,
}

impl fmt::Debug for UpdateAllAttendeePermissions {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("UpdateAllAttendeePermissions")
            .field("method", &"<redacted>")
            .field("permissions", &self.permissions)
            .finish()
    }
}

#[derive(Serialize)]
struct UserSettingBody<'a> {
    key: &'a str,
    value: UserSettingValue<'a>,
}

#[derive(Serialize)]
#[serde(untagged)]
enum UserSettingValue<'a> {
    Int(i32),
    Text(&'a str),
}

#[derive(Serialize)]
struct CreateConversationBody<'a> {
    #[serde(rename = "roomType")]
    room_type: i32,
    #[serde(rename = "invite", skip_serializing_if = "Option::is_none")]
    invite: Option<&'a str>,
    #[serde(rename = "roomName", skip_serializing_if = "Option::is_none")]
    room_name: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    source: Option<&'a str>,
    #[serde(rename = "objectType", skip_serializing_if = "Option::is_none")]
    object_type: Option<&'a str>,
    #[serde(rename = "objectId", skip_serializing_if = "Option::is_none")]
    object_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    password: Option<&'a str>,
    #[serde(rename = "readOnly", skip_serializing_if = "Option::is_none")]
    read_only: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    listable: Option<i32>,
    #[serde(rename = "messageExpiration", skip_serializing_if = "Option::is_none")]
    message_expiration: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    permissions: Option<i32>,
    #[serde(rename = "recordingConsent", skip_serializing_if = "Option::is_none")]
    recording_consent: Option<i32>,
    #[serde(rename = "mentionPermissions", skip_serializing_if = "Option::is_none")]
    mention_permissions: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<&'a str>,
}

#[derive(Serialize)]
struct AddParticipantBody<'a> {
    #[serde(rename = "newParticipant")]
    participant: &'a str,
    #[serde(rename = "source", skip_serializing_if = "Option::is_none")]
    source: Option<&'a str>,
}

#[derive(Serialize)]
struct JoinConversationBody<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    password: Option<&'a str>,
    force: bool,
}

#[derive(Serialize)]
struct RoomNameBody<'a> {
    #[serde(rename = "roomName")]
    room_name: &'a str,
}

#[derive(Serialize)]
struct ModeratorBody {
    #[serde(rename = "attendeeId")]
    attendee_id: i64,
}

#[derive(Serialize)]
struct StateBody {
    state: i32,
}

#[derive(Serialize)]
struct LevelBody {
    level: i32,
}

#[derive(Serialize)]
struct DescriptionBody<'a> {
    description: &'a str,
}

#[derive(Serialize)]
struct MentionPermissionsBody {
    #[serde(rename = "mentionPermissions")]
    mention_permissions: i32,
}

#[derive(Serialize)]
struct PasswordBody<'a> {
    password: &'a str,
}

#[derive(Serialize)]
struct LobbyBody {
    state: i32,
    timer: Option<()>,
}

#[derive(Serialize)]
struct SecondsBody {
    seconds: i32,
}

#[derive(Serialize)]
struct RecordingConsentBody {
    #[serde(rename = "recordingConsent")]
    recording_consent: i32,
}

#[derive(Serialize)]
struct PermissionsBody {
    permissions: i32,
}

#[derive(Serialize)]
struct AttendeePermissionsBody<'a> {
    #[serde(rename = "attendeeId")]
    attendee_id: &'a str,
    method: &'a str,
    permissions: i32,
}

#[derive(Serialize)]
struct AllAttendeePermissionsBody<'a> {
    method: &'a str,
    permissions: i32,
}

#[derive(Serialize)]
struct ScopeBody {
    scope: i32,
}

pub(super) fn room_path(token: &str, suffix: &str) -> String {
    super::ocs::token_path("v4/room", token, suffix)
}

fn nonempty(value: &str) -> Option<&str> {
    (!value.is_empty()).then_some(value)
}

fn trim_ascii(value: &str) -> &str {
    value.trim_matches(|ch: char| matches!(ch, '\u{9}'..='\u{d}' | ' '))
}

fn positive_attendee_id(value: &str) -> Option<i64> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    value.parse::<i64>().ok().filter(|id| *id > 0)
}

fn include_status_query(include_status: bool) -> BTreeMap<String, String> {
    let mut query = format_query();
    query.insert("includeStatus".to_owned(), bool_flag(include_status));
    query
}

impl Client {
    /// Updates one supported Talk user setting and the same-session cache.
    ///
    /// Supported keys are `read_status_privacy` (`"0"`/`"1"`), `typing_privacy`
    /// (`"0"`/`"1"`) and `attachment_folder` (an absolute valid folder path).
    pub async fn set_user_setting(&self, key: &str, value: &str) -> Result<(), ApiError> {
        let operation = "set_user_setting";
        let folder = key == "attachment_folder";
        let privacy = matches!(key, "read_status_privacy" | "typing_privacy");
        let valid = if folder {
            parse::valid_attachment_folder(value)
        } else {
            privacy && matches!(value, "0" | "1")
        };
        if !valid {
            return Err(ApiError::invalid_request(
                operation,
                "Invalid Talk user setting",
            ));
        }
        let auth = self.session_auth(operation)?;
        let setting_value = if folder {
            UserSettingValue::Text(value)
        } else {
            UserSettingValue::Int(if value == "1" { 1 } else { 0 })
        };
        let body = encode_json(
            operation,
            &UserSettingBody {
                key,
                value: setting_value,
            },
        )?;
        self.ocs_void(
            operation,
            &auth,
            Method::POST,
            "ocs/v2.php/apps/spreed/api/v1/settings/user",
            Some(body),
            false,
        )
        .await?;

        let mut state = self.lock_state();
        if state.session.is_some() && state.generation == auth.generation {
            let chat = &mut state.capabilities.chat;
            if folder {
                chat.attachments_folder = value.to_owned();
            } else if key == "read_status_privacy" {
                chat.read_privacy = value == "1";
            } else if key == "typing_privacy" {
                chat.typing_privacy = value == "1";
            }
        }
        Ok(())
    }

    /// Lists breakout rooms for the parent conversation.
    pub async fn fetch_breakout_rooms(&self, token: &str) -> Result<Vec<Conversation>, ApiError> {
        let operation = "fetch_breakout_rooms";
        parse::validate_conversation_token(operation, token)?;
        let auth = self.session_auth(operation)?;
        self.ensure_feature(operation, &auth, "breakout-rooms-v1")
            .await?;
        let path = room_path(token, "/breakout-rooms");
        let (_, data) = self
            .ocs_get_payload(operation, &auth, &path, format_query())
            .await?;
        match data {
            None => Ok(Vec::new()),
            Some(value) => parse::parse_breakout_rooms_data(operation, &value),
        }
    }

    /// Search local users only. Never reinterpret guest, group or remote IDs.
    pub async fn search_users(&self, search: &str) -> Result<Vec<UserSuggestion>, ApiError> {
        const LIMIT: usize = 12;
        let op = "search_users";
        let search = search.trim();
        validate_identifier(op, "Search term", search)?;
        let auth = self.session_auth(op)?;
        let mut query = format_query();
        query.insert("search".into(), search.to_owned());
        query.insert("shareTypes[]".into(), "0".into());
        query.insert("limit".into(), LIMIT.to_string());
        let (_, data) = self
            .ocs_get_payload(op, &auth, "ocs/v2.php/core/autocomplete/get", query)
            .await?;
        let results = data
            .as_ref()
            .and_then(Value::as_array)
            .ok_or_else(|| ApiError::parse(op, "Expected directory results"))?;
        let mut people = Vec::<UserSuggestion>::new();
        for entry in results {
            let Some(id) = entry["id"].as_str() else {
                continue;
            };
            if entry["source"] != "users"
                || id.trim() != id
                || validate_identifier(op, "User", id).is_err()
                || people.iter().any(|u| u.id == id)
            {
                continue;
            }
            let label = entry["label"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(id);
            people.push(UserSuggestion {
                id: id.into(),
                label: label.to_owned(),
            });
            if people.len() == LIMIT {
                break;
            }
        }
        Ok(people)
    }

    /// Creates a conversation and returns the server snapshot.
    pub async fn create_conversation(
        &self,
        request: CreateConversation,
    ) -> Result<Conversation, ApiError> {
        let operation = "create_conversation";
        if request.room_type <= 0 {
            return Err(ApiError::invalid_request(
                operation,
                "Room type is required",
            ));
        }
        let auth = self.session_auth(operation)?;
        let body = encode_json(
            operation,
            &CreateConversationBody {
                room_type: request.room_type,
                invite: nonempty(&request.invite),
                room_name: nonempty(&request.room_name),
                source: nonempty(&request.source),
                object_type: nonempty(&request.object_type),
                object_id: nonempty(&request.object_id),
                password: nonempty(&request.password),
                read_only: request.read_only,
                listable: request.listable,
                message_expiration: request.message_expiration,
                permissions: request.permissions,
                recording_consent: request.recording_consent,
                mention_permissions: request.mention_permissions,
                description: nonempty(&request.description),
            },
        )?;
        let data = self
            .ocs_write_payload(
                operation,
                &auth,
                Method::POST,
                "ocs/v2.php/apps/spreed/api/v4/room",
                format_query(),
                Some(body),
            )
            .await?;
        let Some(Value::Object(object)) = data else {
            return Err(ApiError::parse(operation, "Expected conversation object"));
        };
        parse::parse_conversation(operation, &object)
    }

    /// Lists conversation participants, optionally including status fields.
    pub async fn fetch_participants(
        &self,
        token: &str,
        request: FetchParticipants,
    ) -> Result<Vec<Participant>, ApiError> {
        let operation = "fetch_participants";
        parse::validate_conversation_token(operation, token)?;
        let auth = self.session_auth(operation)?;
        let path = room_path(token, "/participants");
        let (_, data) = self
            .ocs_get_payload(
                operation,
                &auth,
                &path,
                include_status_query(request.include_status),
            )
            .await?;
        Ok(match data {
            None => Vec::new(),
            Some(value) => parse::parse_participants_data(&value),
        })
    }

    /// Lists participants of a breakout room.
    pub async fn fetch_breakout_room_participants(
        &self,
        token: &str,
        request: FetchParticipants,
    ) -> Result<Vec<Participant>, ApiError> {
        let operation = "fetch_breakout_room_participants";
        parse::validate_conversation_token(operation, token)?;
        let auth = self.session_auth(operation)?;
        self.ensure_feature(operation, &auth, "breakout-rooms-v1")
            .await?;
        let path = room_path(token, "/breakout-rooms/participants");
        let (_, data) = self
            .ocs_get_payload(
                operation,
                &auth,
                &path,
                include_status_query(request.include_status),
            )
            .await?;
        match data {
            None => Ok(Vec::new()),
            Some(value) => parse::parse_breakout_room_participants_data(operation, &value),
        }
    }

    /// Adds one participant; the returned conversation type is advisory.
    pub async fn add_participant(
        &self,
        token: &str,
        request: AddParticipant,
    ) -> Result<AddParticipantResult, ApiError> {
        let operation = "add_participant";
        parse::validate_conversation_token(operation, token)?;
        if request.participant.is_empty() {
            return Err(ApiError::invalid_request(
                operation,
                "Conversation token and participant are required",
            ));
        }
        let auth = self.session_auth(operation)?;
        let body = encode_json(
            operation,
            &AddParticipantBody {
                participant: &request.participant,
                source: nonempty(&request.source),
            },
        )?;
        let path = room_path(token, "/participants");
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
        Ok(parse::parse_add_participant_result(data.as_ref()))
    }

    /// Renames a conversation after trimming surrounding ASCII whitespace.
    pub async fn rename_conversation(&self, token: &str, name: &str) -> Result<(), ApiError> {
        let operation = "rename_conversation";
        parse::validate_conversation_token(operation, token)?;
        let name = trim_ascii(name);
        if name.is_empty() {
            return Err(ApiError::invalid_request(
                operation,
                "Conversation token and name are required",
            ));
        }
        let auth = self.session_auth(operation)?;
        let body = encode_json(operation, &RoomNameBody { room_name: name })?;
        let path = room_path(token, "");
        self.ocs_void(operation, &auth, Method::PUT, &path, Some(body), false)
            .await
    }

    /// Deletes a conversation. A missing conversation is an error.
    pub async fn delete_conversation(&self, token: &str) -> Result<(), ApiError> {
        let operation = "delete_conversation";
        parse::validate_conversation_token(operation, token)?;
        let auth = self.session_auth(operation)?;
        let path = room_path(token, "");
        self.ocs_void(operation, &auth, Method::DELETE, &path, None, false)
            .await
    }

    /// Promotes or demotes a participant using its numeric attendee id.
    pub async fn set_participant_moderator(
        &self,
        token: &str,
        attendee_id: &str,
        moderator: bool,
    ) -> Result<(), ApiError> {
        let operation = "set_participant_moderator";
        parse::validate_conversation_token(operation, token)?;
        let Some(id) = positive_attendee_id(attendee_id) else {
            return Err(ApiError::invalid_request(
                operation,
                "Conversation token and attendee id are required",
            ));
        };
        let auth = self.session_auth(operation)?;
        let path = room_path(token, "/moderators");
        if moderator {
            let body = encode_json(operation, &ModeratorBody { attendee_id: id })?;
            self.ocs_void(operation, &auth, Method::POST, &path, Some(body), false)
                .await
        } else {
            let mut query = format_query();
            query.insert("attendeeId".to_owned(), attendee_id.to_owned());
            self.ocs_void_query(operation, &auth, Method::DELETE, &path, query, None)
                .await
        }
    }

    /// Removes (or bans) a participant by attendee id.
    pub async fn remove_participant(&self, token: &str, attendee_id: &str) -> Result<(), ApiError> {
        let operation = "remove_participant";
        parse::validate_conversation_token(operation, token)?;
        validate_identifier(operation, "Attendee id", attendee_id)?;
        let auth = self.session_auth(operation)?;
        let path = room_path(token, "/attendees");
        let mut query = format_query();
        query.insert("attendeeId".to_owned(), attendee_id.to_owned());
        self.ocs_void_query(operation, &auth, Method::DELETE, &path, query, None)
            .await
    }

    /// Joins a conversation, returning either the conversation or a 409
    /// active-session conflict that the caller may resolve with `force`.
    pub async fn join_conversation(
        &self,
        token: &str,
        request: JoinConversation,
    ) -> Result<JoinConversationResult, ApiError> {
        let operation = "join_conversation";
        parse::validate_conversation_token(operation, token)?;
        let auth = self.session_auth(operation)?;
        let body = encode_json(
            operation,
            &JoinConversationBody {
                password: nonempty(&request.password),
                force: request.force,
            },
        )?;
        let path = room_path(token, "/participants/active");
        let raw = self
            .ocs_execute_conflict(operation, &auth, &path, body)
            .await?;
        if raw.status == 409 {
            let payload = parse::extract_conflict_ocs_payload(operation, raw.status, &raw.body)?;
            let Some(Value::Object(object)) = payload.data else {
                return Err(ApiError::parse(
                    operation,
                    "Expected active session conflict object",
                ));
            };
            return Ok(JoinConversationResult {
                conversation: None,
                conflict: Some(parse::parse_active_session_conflict(&object)),
            });
        }
        Ok(JoinConversationResult {
            conversation: Some(raw.into_conversation(operation, token)?),
            conflict: None,
        })
    }

    /// Leaves the current call session; a missing session (404) is success.
    pub async fn leave_active_conversation(&self, token: &str) -> Result<(), ApiError> {
        let operation = "leave_active_conversation";
        parse::validate_conversation_token(operation, token)?;
        let auth = self.session_auth(operation)?;
        let path = room_path(token, "/participants/active");
        self.ocs_void(operation, &auth, Method::DELETE, &path, None, true)
            .await
    }

    /// Sets the current participant's presence state: `0` inactive, `1` active.
    ///
    /// The server only accepts Session::STATE_INACTIVE (0) and STATE_ACTIVE
    /// (1), so other values are rejected locally without IO.
    pub async fn set_session_state(&self, token: &str, state: i32) -> Result<(), ApiError> {
        let operation = "set_session_state";
        parse::validate_conversation_token(operation, token)?;
        if !(0..=1).contains(&state) {
            return Err(ApiError::invalid_request(
                operation,
                "Session state must be 0 (inactive) or 1 (active)",
            ));
        }
        let auth = self.session_auth(operation)?;
        let body = encode_json(operation, &StateBody { state })?;
        let path = room_path(token, "/participants/state");
        self.ocs_void(operation, &auth, Method::PUT, &path, Some(body), false)
            .await
    }

    /// Sets the conversation notification level (requires `notification-levels`).
    pub async fn set_notification_level(
        &self,
        token: &str,
        level: NotificationLevel,
    ) -> Result<(), ApiError> {
        let operation = "set_notification_level";
        parse::validate_conversation_token(operation, token)?;
        let auth = self.session_auth(operation)?;
        self.ensure_feature(operation, &auth, "notification-levels")
            .await?;
        let body = encode_json(
            operation,
            &LevelBody {
                level: level.as_i32(),
            },
        )?;
        let path = room_path(token, "/notify");
        self.ocs_void(operation, &auth, Method::POST, &path, Some(body), false)
            .await
    }

    /// Sets the call notification level.
    pub async fn set_call_notification_level(
        &self,
        token: &str,
        level: NotificationLevel,
    ) -> Result<(), ApiError> {
        let operation = "set_call_notification_level";
        parse::validate_conversation_token(operation, token)?;
        let auth = self.session_auth(operation)?;
        let body = encode_json(
            operation,
            &LevelBody {
                level: level.as_i32(),
            },
        )?;
        let path = room_path(token, "/notify-calls");
        self.ocs_void(operation, &auth, Method::POST, &path, Some(body), false)
            .await
    }

    /// Sets or clears the conversation description (requires `room-description`).
    pub async fn set_conversation_description(
        &self,
        token: &str,
        description: &str,
    ) -> Result<(), ApiError> {
        let operation = "set_conversation_description";
        parse::validate_conversation_token(operation, token)?;
        let auth = self.session_auth(operation)?;
        self.ensure_feature(operation, &auth, "room-description")
            .await?;
        let body = encode_json(operation, &DescriptionBody { description })?;
        let path = room_path(token, "/description");
        self.ocs_void(operation, &auth, Method::PUT, &path, Some(body), false)
            .await
    }

    /// Sets who may mention others in the conversation.
    pub async fn set_conversation_mention_permissions(
        &self,
        token: &str,
        mention_permissions: i32,
    ) -> Result<(), ApiError> {
        let operation = "set_conversation_mention_permissions";
        parse::validate_conversation_token(operation, token)?;
        let auth = self.session_auth(operation)?;
        let body = encode_json(
            operation,
            &MentionPermissionsBody {
                mention_permissions,
            },
        )?;
        let path = room_path(token, "/mention-permissions");
        self.ocs_void(operation, &auth, Method::PUT, &path, Some(body), false)
            .await
    }

    /// Sets or clears (empty string) the conversation password.
    pub async fn set_conversation_password(
        &self,
        token: &str,
        password: &str,
    ) -> Result<(), ApiError> {
        let operation = "set_conversation_password";
        parse::validate_conversation_token(operation, token)?;
        let auth = self.session_auth(operation)?;
        let body = encode_json(operation, &PasswordBody { password })?;
        let path = room_path(token, "/password");
        self.ocs_void(operation, &auth, Method::PUT, &path, Some(body), false)
            .await
    }

    /// Enables or disables the webinar lobby (requires `webinary-lobby`).
    pub async fn set_conversation_lobby(&self, token: &str, enabled: bool) -> Result<(), ApiError> {
        let operation = "set_conversation_lobby";
        parse::validate_conversation_token(operation, token)?;
        let auth = self.session_auth(operation)?;
        self.ensure_feature(operation, &auth, "webinary-lobby")
            .await?;
        let body = encode_json(
            operation,
            &LobbyBody {
                state: if enabled { 1 } else { 0 },
                timer: None,
            },
        )?;
        let path = room_path(token, "/webinar/lobby");
        self.ocs_void(operation, &auth, Method::PUT, &path, Some(body), false)
            .await
    }

    /// Sets the message expiration timer in seconds.
    pub async fn set_message_expiration(&self, token: &str, seconds: i32) -> Result<(), ApiError> {
        let operation = "set_message_expiration";
        parse::validate_conversation_token(operation, token)?;
        let auth = self.session_auth(operation)?;
        let body = encode_json(operation, &SecondsBody { seconds })?;
        let path = room_path(token, "/message-expiration");
        self.ocs_void(operation, &auth, Method::POST, &path, Some(body), false)
            .await
    }

    /// Sets the recording consent flag for the conversation.
    pub async fn set_conversation_recording_consent(
        &self,
        token: &str,
        recording_consent: i32,
    ) -> Result<(), ApiError> {
        let operation = "set_conversation_recording_consent";
        parse::validate_conversation_token(operation, token)?;
        let auth = self.session_auth(operation)?;
        let body = encode_json(operation, &RecordingConsentBody { recording_consent })?;
        let path = room_path(token, "/recording-consent");
        self.ocs_void(operation, &auth, Method::PUT, &path, Some(body), false)
            .await
    }

    /// Sets permissions for a permission mode (`default`, `call`, `custom`).
    pub async fn set_conversation_permissions(
        &self,
        token: &str,
        mode: &str,
        permissions: i32,
    ) -> Result<(), ApiError> {
        let operation = "set_conversation_permissions";
        parse::validate_conversation_token(operation, token)?;
        validate_identifier(operation, "Permission mode", mode)?;
        let auth = self.session_auth(operation)?;
        let body = encode_json(operation, &PermissionsBody { permissions })?;
        let path = room_path(token, &format!("/permissions/{}", percent_encode(mode)));
        self.ocs_void(operation, &auth, Method::PUT, &path, Some(body), false)
            .await
    }

    /// Sets permissions for one attendee.
    pub async fn set_attendee_permissions(
        &self,
        token: &str,
        request: UpdateAttendeePermissions,
    ) -> Result<(), ApiError> {
        let operation = "set_attendee_permissions";
        parse::validate_conversation_token(operation, token)?;
        validate_identifier(operation, "Attendee id", &request.attendee_id)?;
        if request.method.is_empty() {
            return Err(ApiError::invalid_request(
                operation,
                "Conversation token, attendee id, and method are required",
            ));
        }
        let auth = self.session_auth(operation)?;
        let body = encode_json(
            operation,
            &AttendeePermissionsBody {
                attendee_id: &request.attendee_id,
                method: &request.method,
                permissions: request.permissions,
            },
        )?;
        let path = room_path(token, "/attendees/permissions");
        self.ocs_void(operation, &auth, Method::PUT, &path, Some(body), false)
            .await
    }

    /// Sets permissions for all attendees.
    pub async fn set_all_attendee_permissions(
        &self,
        token: &str,
        request: UpdateAllAttendeePermissions,
    ) -> Result<(), ApiError> {
        let operation = "set_all_attendee_permissions";
        parse::validate_conversation_token(operation, token)?;
        if request.method.is_empty() {
            return Err(ApiError::invalid_request(
                operation,
                "Conversation token and method are required",
            ));
        }
        let auth = self.session_auth(operation)?;
        let body = encode_json(
            operation,
            &AllAttendeePermissionsBody {
                method: &request.method,
                permissions: request.permissions,
            },
        )?;
        let path = room_path(token, "/attendees/permissions/all");
        self.ocs_void(operation, &auth, Method::PUT, &path, Some(body), false)
            .await
    }

    /// Makes a conversation public or private, optionally setting its password.
    ///
    /// Merges the reference overloads: `enabled == false` always sends DELETE
    /// with `{}` (ignoring any password), while an empty or absent password on
    /// POST also sends `{}`.
    pub async fn set_conversation_public(
        &self,
        token: &str,
        enabled: bool,
        password: Option<&str>,
    ) -> Result<(), ApiError> {
        let operation = "set_conversation_public";
        parse::validate_conversation_token(operation, token)?;
        let auth = self.session_auth(operation)?;
        let password = password.filter(|value| !value.is_empty());
        let body = if enabled {
            match password {
                Some(password) => encode_json(operation, &PasswordBody { password })?,
                None => b"{}".to_vec(),
            }
        } else {
            b"{}".to_vec()
        };
        let path = room_path(token, "/public");
        self.ocs_void(
            operation,
            &auth,
            if enabled {
                Method::POST
            } else {
                Method::DELETE
            },
            &path,
            Some(body),
            false,
        )
        .await
    }

    /// Sets the read-only state (requires `read-only-rooms`).
    pub async fn set_conversation_read_only(
        &self,
        token: &str,
        state: i32,
    ) -> Result<(), ApiError> {
        let operation = "set_conversation_read_only";
        parse::validate_conversation_token(operation, token)?;
        let auth = self.session_auth(operation)?;
        self.ensure_feature(operation, &auth, "read-only-rooms")
            .await?;
        let body = encode_json(operation, &StateBody { state })?;
        let path = room_path(token, "/read-only");
        self.ocs_void(operation, &auth, Method::PUT, &path, Some(body), false)
            .await
    }

    /// Sets the listable scope (requires `listable-rooms`).
    pub async fn set_conversation_listable_scope(
        &self,
        token: &str,
        scope: i32,
    ) -> Result<(), ApiError> {
        let operation = "set_conversation_listable_scope";
        parse::validate_conversation_token(operation, token)?;
        let auth = self.session_auth(operation)?;
        self.ensure_feature(operation, &auth, "listable-rooms")
            .await?;
        let body = encode_json(operation, &ScopeBody { scope })?;
        let path = room_path(token, "/listable");
        self.ocs_void(operation, &auth, Method::PUT, &path, Some(body), false)
            .await
    }

    /// Archives or unarchives a conversation (requires `archived-conversations-v2`).
    pub async fn archive_conversation(&self, token: &str, archived: bool) -> Result<(), ApiError> {
        let operation = "archive_conversation";
        parse::validate_conversation_token(operation, token)?;
        let auth = self.session_auth(operation)?;
        self.ensure_feature(operation, &auth, "archived-conversations-v2")
            .await?;
        let path = room_path(token, "/archive");
        self.ocs_void(
            operation,
            &auth,
            if archived {
                Method::POST
            } else {
                Method::DELETE
            },
            &path,
            Some(b"{}".to_vec()),
            false,
        )
        .await
    }

    /// Leaves a conversation; an already-left membership (404) is success.
    pub async fn leave_conversation(&self, token: &str) -> Result<(), ApiError> {
        let operation = "leave_conversation";
        parse::validate_conversation_token(operation, token)?;
        let auth = self.session_auth(operation)?;
        let path = room_path(token, "/participants/self");
        self.ocs_void(operation, &auth, Method::DELETE, &path, None, true)
            .await
    }
}
