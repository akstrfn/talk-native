//! Strict, bounded wire parsing for OCS envelopes, capabilities, conversations
//! and chat messages.
//!
//! The parser mirrors the behavioural reference's legacy payload variants while
//! refusing to trust oversized or cross-conversation values.

pub(crate) mod snapshot;

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value};

use crate::capabilities::{
    CallCapabilities, Capabilities, ChatCapabilities, ConversationCapabilities,
    FederationCapabilities, PermissionCapabilities, SignalingCapabilities,
};
use crate::error::ApiError;
use crate::model::{
    ActiveSessionConflict, AddParticipantResult, Conversation, MentionSuggestion, Message,
    MessageParameter, MessageReactionActor, MessageReference, NotificationLevel, Participant, Poll,
    PollVoteDetail, UnixTimestamp,
};

pub(crate) const MAX_RENDERABLE_TEXT: usize = 16 * 1024;
const MAX_SCALAR_LENGTH: usize = 256;
pub(crate) const MAX_CONVERSATION_TOKEN_BYTES: usize = 255;
const MAX_JSON_DEPTH: usize = 6;

pub(crate) struct OcsPayload {
    pub data: Option<Value>,
}

pub(crate) fn parse_json_body(operation: &'static str, body: &[u8]) -> Result<Value, ApiError> {
    if body.is_empty() {
        return Ok(Value::Object(Map::new()));
    }
    serde_json::from_slice::<Value>(body)
        .map_err(|_| ApiError::parse(operation, "Failed to parse JSON response"))
}

pub(crate) fn extract_ocs_payload(
    operation: &'static str,
    http_status: u16,
    body: &[u8],
) -> Result<OcsPayload, ApiError> {
    parse_ocs_payload(operation, http_status, body, false)
}

/// Real Nextcloud OCS v2 renders a `DataResponse(..., 409)` with
/// `meta.status = "failure"` and `meta.statuscode = 409`. Only the join conflict
/// parser opts into that exact status-code pair, on HTTP 409 only.
pub(crate) fn extract_conflict_ocs_payload(
    operation: &'static str,
    http_status: u16,
    body: &[u8],
) -> Result<OcsPayload, ApiError> {
    parse_ocs_payload(operation, http_status, body, true)
}

fn parse_ocs_payload(
    operation: &'static str,
    http_status: u16,
    body: &[u8],
    allow_failure_409_conflict: bool,
) -> Result<OcsPayload, ApiError> {
    let value = parse_json_body(operation, body)?;
    let Value::Object(mut root) = value else {
        return Err(ApiError::parse(operation, "Expected JSON object response"));
    };
    let Some(Value::Object(mut ocs)) = root.remove("ocs") else {
        return Err(ApiError::parse(operation, "Missing OCS envelope"));
    };
    validate_meta(
        operation,
        http_status,
        ocs.get("meta"),
        allow_failure_409_conflict,
    )?;
    Ok(OcsPayload {
        data: ocs.remove("data"),
    })
}

fn validate_meta(
    operation: &'static str,
    http_status: u16,
    meta: Option<&Value>,
    allow_failure_409_conflict: bool,
) -> Result<(), ApiError> {
    let Some(Value::Object(meta)) = meta else {
        return Err(ApiError::parse(operation, "Missing OCS meta object"));
    };

    let status = match meta.get("status") {
        None => String::new(),
        Some(Value::String(value)) => bounded_trimmed_string(value),
        Some(_) => return Err(ApiError::protocol(operation, "Invalid OCS meta status")),
    };
    let status_code = match meta.get("statuscode") {
        None => 0,
        Some(value) => checked_i32(value)
            .ok_or_else(|| ApiError::protocol(operation, "Invalid OCS status code"))?,
    };
    let status_ok = status.is_empty() || status == "ok" || status == "OK";
    let status_code_ok =
        status_code == 0 || status_code == 100 || (200..300).contains(&status_code);
    let exact_conflict_409 = allow_failure_409_conflict
        && http_status == 409
        && status == "failure"
        && status_code == 409;
    if (!status_ok || !status_code_ok) && !exact_conflict_409 {
        return Err(ApiError::ocs(operation, http_status, status_code));
    }

    Ok(())
}

pub(crate) fn valid_path_segment(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_CONVERSATION_TOKEN_BYTES
        && value != "."
        && value != ".."
        && value.trim() == value
        && !value.chars().any(char::is_control)
}

pub(crate) fn validate_path_segment(
    operation: &'static str,
    label: &'static str,
    value: &str,
) -> Result<(), ApiError> {
    if !valid_path_segment(value) {
        return Err(ApiError::invalid_request(
            operation,
            format!("{label} is invalid"),
        ));
    }
    Ok(())
}

pub(crate) fn valid_conversation_token(token: &str) -> bool {
    valid_path_segment(token)
}

pub(crate) fn validate_conversation_token(
    operation: &'static str,
    token: &str,
) -> Result<(), ApiError> {
    validate_path_segment(operation, "Conversation token", token)
}

pub(crate) const MAX_ATTACHMENT_SEGMENT_BYTES: usize = 255;
pub(crate) const MAX_ATTACHMENT_FOLDER_DEPTH: usize = 16;

/// Validate a single raw DAV upload name without trimming or renaming it.
pub fn valid_attachment_segment(segment: &str) -> bool {
    let bytes = segment.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= MAX_ATTACHMENT_SEGMENT_BYTES
        && segment != "."
        && segment != ".."
        && bytes.first() != Some(&b' ')
        && bytes.last() != Some(&b' ')
        && !segment.contains(['/', '\\'])
        && !bytes.iter().any(|byte| *byte < 32 || *byte == 127)
}

/// Reference `folderSegments`: empty or `/` defaults to Talk, optional leading
/// and trailing slash, and every segment is validated without trimming.
pub(crate) fn attachment_folder_segments(folder: &str, max_depth: usize) -> Option<Vec<String>> {
    let mut folder = folder;
    if folder.is_empty() || folder == "/" {
        folder = "Talk";
    }
    if let Some(stripped) = folder.strip_prefix('/') {
        folder = stripped;
    }
    if let Some(stripped) = folder.strip_suffix('/') {
        folder = stripped;
    }
    let mut parts = Vec::new();
    loop {
        let (segment, rest) = match folder.split_once('/') {
            Some((segment, rest)) => (segment, Some(rest)),
            None => (folder, None),
        };
        if parts.len() >= max_depth || !valid_attachment_segment(segment) {
            return None;
        }
        parts.push(segment.to_owned());
        match rest {
            Some(rest) => folder = rest,
            None => return Some(parts),
        }
    }
}

/// Settings require an absolute, non-root attachment folder.
pub(crate) fn valid_attachment_folder(folder: &str) -> bool {
    folder.starts_with('/')
        && folder.len() > 1
        && attachment_folder_segments(folder, MAX_ATTACHMENT_FOLDER_DEPTH).is_some()
}

fn attachment_bool_field(object: &Map<String, Value>, key: &str, default: bool) -> Option<bool> {
    object.get(key).map_or(Some(default), parse_bool)
}

fn push_endpoint(value: &Value) -> Option<String> {
    let mut found: Option<&str> = None;
    for object in std::iter::once(value).chain(value.get("endpoints")) {
        let fields = object.as_object()?;
        for key in ["websocket", "websocket_url", "ws", "wss"] {
            if let Some(raw) = fields.get(key) {
                let endpoint = raw.as_str()?;
                if endpoint.is_empty()
                    || endpoint.len() > 4096
                    || found.is_some_and(|p| p != endpoint)
                {
                    return None;
                }
                found = Some(endpoint);
            }
        }
    }
    found.map(str::to_owned)
}

pub(crate) fn parse_capabilities_payload(data: Option<Value>) -> Capabilities {
    let mut capabilities = Capabilities::default();
    let Some(value) = data else {
        return capabilities;
    };
    let Some(data) = value.as_object() else {
        return capabilities;
    };
    let Some(caps) = data.get("capabilities").and_then(Value::as_object) else {
        return capabilities;
    };

    if let Some(spreed) = caps.get("spreed").and_then(Value::as_object) {
        if let Some(features) = spreed.get("features").and_then(Value::as_array) {
            for feature in features {
                if let Some(text) = feature.as_str() {
                    let text = text.trim();
                    if !text.is_empty() {
                        capabilities.features.insert(text.to_owned());
                    }
                }
            }
        }

        if let Some(config) = spreed.get("config").and_then(Value::as_object) {
            let mut attachments_policy_invalid = false;
            let legacy_folder = match config.get("chat").and_then(Value::as_object) {
                Some(chat) => {
                    capabilities.chat = ChatCapabilities {
                        max_message_length: optional_int(chat, "max-length"),
                        attachments_folder: String::new(),
                        has_read_privacy: chat.contains_key("read-privacy"),
                        has_typing_privacy: chat.contains_key("typing-privacy"),
                        read_privacy: bool_value(chat, &["read-privacy"], true),
                        typing_privacy: bool_value(chat, &["typing-privacy"], true),
                        has_translation_providers: bool_value(
                            chat,
                            &["has-translation-providers"],
                            false,
                        ),
                        has_translation_task_providers: bool_value(
                            chat,
                            &["has-translation-task-processing-providers"],
                            false,
                        ),
                        summary_threshold: optional_int(chat, "summary-threshold"),
                        style: string_value_keys(chat, &["style"]),
                        matterbridge_enabled: bool_value(chat, &["matterbridge-enabled"], false),
                        attachments_allowed: true,
                        attachment_subfolders: false,
                        attachments_policy_invalid: false,
                        reference_id_enabled: false,
                    };
                    chat.get("attachments-folder")
                }
                None => None,
            };
            // Modern config.attachments takes precedence over the legacy
            // chat.attachments-folder. Present but malformed attachment policy
            // fields fail closed rather than defaulting to Talk.
            let folder = match config.get("attachments") {
                Some(Value::Object(attachments)) => {
                    match attachment_bool_field(attachments, "allowed", true) {
                        Some(value) => capabilities.chat.attachments_allowed = value,
                        None => attachments_policy_invalid = true,
                    }
                    match attachment_bool_field(attachments, "conversation-subfolders", false) {
                        Some(value) => capabilities.chat.attachment_subfolders = value,
                        None => attachments_policy_invalid = true,
                    }
                    attachments.get("folder").or(legacy_folder)
                }
                Some(_) => {
                    attachments_policy_invalid = true;
                    None
                }
                None => legacy_folder,
            };
            match folder {
                Some(Value::String(raw)) => capabilities.chat.attachments_folder = raw.clone(),
                Some(_) => attachments_policy_invalid = true,
                None => {}
            }
            capabilities.chat.attachments_policy_invalid = attachments_policy_invalid;
            if let Some(call) = config.get("call").and_then(Value::as_object) {
                capabilities.call = CallCapabilities {
                    enabled: bool_value(call, &["enabled"], false),
                    breakout_rooms_enabled: bool_value(call, &["breakout-rooms"], false),
                    end_to_end_encryption: capabilities
                        .features
                        .contains("call-end-to-end-encryption")
                        && call.get("end-to-end-encryption").and_then(int_or_bool) != Some(0),
                    recording_enabled: bool_value(call, &["recording"], false),
                    recording_consent_required: bool_value(call, &["recording-consent"], false),
                    recording_consent_mode: call
                        .get("recording-consent")
                        .map_or(0, |v| int_or_bool(v).unwrap_or(-1)),
                    sip_enabled: bool_value(call, &["sip-enabled"], false),
                    sip_dialout_enabled: bool_value(call, &["sip-dialout-enabled"], false),
                    can_enable_sip: bool_value(call, &["can-enable-sip"], false),
                    supported_reactions: call
                        .get("supported-reactions")
                        .filter(|value| value.is_array())
                        .map(parse_string_array)
                        .unwrap_or_default(),
                    max_duration_seconds: optional_int(call, "max-duration"),
                    grid_limit: optional_int(call, "grid-limit"),
                    grid_limit_enforced: bool_value(call, &["grid-limit-enforced"], false),
                };
            }
            if let Some(conversations) = config.get("conversations").and_then(Value::as_object) {
                capabilities.conversations = ConversationCapabilities {
                    can_create: bool_value(conversations, &["can-create"], false),
                    force_passwords: bool_value(conversations, &["force-passwords"], false),
                    description_length: optional_int(conversations, "description-length"),
                    list_style: string_value_keys(conversations, &["list-style"]),
                    retention_event_days: None,
                    retention_instant_meeting_days: None,
                    retention_phone_days: None,
                };
            }
            if let Some(previews) = config.get("previews").and_then(Value::as_object) {
                capabilities.conversations.retention_event_days =
                    optional_int(previews, "conversation-retention-obligation");
                capabilities.conversations.retention_instant_meeting_days =
                    optional_int(previews, "meeting-retention-obligation");
                capabilities.conversations.retention_phone_days =
                    optional_int(previews, "call-retention-obligation");
            }
            if let Some(permissions) = config.get("permissions").and_then(Value::as_object) {
                capabilities.permissions = PermissionCapabilities {
                    max_default: optional_int(permissions, "max-default"),
                    max_custom: optional_int(permissions, "max-custom"),
                    default_permissions: optional_int(permissions, "default"),
                };
            }
            if let Some(federation) = config.get("federation").and_then(Value::as_object) {
                capabilities.federation = FederationCapabilities {
                    enabled: bool_value(federation, &["enabled"], false),
                    incoming_enabled: bool_value(federation, &["incoming-enabled"], false),
                    outgoing_enabled: bool_value(federation, &["outgoing-enabled"], false),
                    only_trusted_servers: bool_value(federation, &["only-trusted-servers"], false),
                };
            }
            if let Some(signaling) = config.get("signaling").and_then(Value::as_object) {
                capabilities.signaling = SignalingCapabilities {
                    mode: string_value_keys(signaling, &["mode"]),
                    session_ping_limit: optional_int(signaling, "session-ping-limit"),
                    hello_v2_token_key: string_value_keys(signaling, &["hello-v2-token-key"]),
                    multi_room_users: false,
                    no_ping: false,
                };
            }
        }
    }

    capabilities.push_websocket_endpoint = caps.get("notify_push").and_then(push_endpoint);

    capabilities.chat.reference_id_enabled =
        capabilities.supports("chat-reference-id") || capabilities.supports("message-reference");
    capabilities.signaling.multi_room_users = capabilities.supports("multi-room-users");
    capabilities.signaling.no_ping = capabilities.supports("no-ping");
    capabilities
}

fn parse_conversation_token(
    operation: &'static str,
    object: &Map<String, Value>,
) -> Result<String, ApiError> {
    match object.get("token") {
        Some(Value::String(token)) if valid_conversation_token(token) => Ok(token.clone()),
        _ => Err(ApiError::parse(operation, "Invalid conversation token")),
    }
}

pub(crate) fn parse_conversation(
    operation: &'static str,
    object: &Map<String, Value>,
) -> Result<Conversation, ApiError> {
    let token = parse_conversation_token(operation, object)?;
    let room_type = safe_i32(object, &["roomType", "type"], 0);
    let mut conversation = Conversation {
        id: scalar_string_value_keys(object, &["id"]),
        token,
        room_type,
        name: string_value_keys(object, &["name"]),
        display_name: string_value_keys(object, &["displayName", "name"]),
        description: string_value_keys(object, &["description"]),
        unread_message_count: safe_i32(object, &["unreadMessages"], 0),
        has_unread_mention: bool_value(object, &["unreadMention"], false),
        last_activity: timestamp_field(object, "lastActivity"),
        has_active_call: bool_value(object, &["hasCall", "hasActiveCall"], false),
        is_favorite: bool_value(object, &["isFavorite"], false),
        is_archived: bool_value(object, &["isArchived"], false),
        is_sensitive: bool_value(object, &["isSensitive"], true),
        notification_level: NotificationLevel::from_wire(safe_i32(
            object,
            &["notificationLevel"],
            0,
        )),
        read_only_state: safe_i32(object, &["readOnly"], 0),
        listable_scope: safe_i32(object, &["listableScope", "listable"], 0),
        can_leave_conversation: bool_value(object, &["canLeaveConversation"], true),
        is_public: bool_value(object, &["isPublic", "isPublicConversation"], false)
            || !trimmed_field(object, "publicToken").is_empty()
            || room_type == 3,
        attendee_pin: string_value_keys(object, &["attendeePin"]),
        actor_type: string_value_keys(object, &["actorType"]),
        actor_id: string_value_keys(object, &["actorId"]),
        permissions: permission_i32(object, "permissions"),
        attendee_permissions: permission_i32(object, "attendeePermissions"),
        call_permissions: permission_i32(object, "callPermissions"),
        default_permissions: permission_i32(object, "defaultPermissions"),
        participant_flags: permission_i32(object, "participantFlags"),
        last_read_message_id: scalar_string_value_keys(
            object,
            &["lastReadMessage", "lastReadMessageId"],
        ),
        last_common_read_message_id: scalar_string_value_keys(
            object,
            &["lastCommonReadMessage", "lastCommonReadMessageId"],
        ),
        status: string_value_keys(object, &["status"]),
        status_icon: string_value_keys(object, &["statusIcon"]),
        status_message: string_value_keys(object, &["statusMessage"]),
        status_clear_at: timestamp_field(object, "statusClearAt"),
        avatar_version: scalar_string_value_keys(object, &["avatarVersion"]),
        is_custom_avatar: bool_value(object, &["isCustomAvatar"], false),
        has_password: bool_value(object, &["hasPassword"], false),
        lobby_state: scalar_string_value_keys(object, &["lobbyState"]),
        lobby_timer: timestamp_field(object, "lobbyTimer"),
        call_start_time: timestamp_field(object, "callStartTime"),
        call_flag: safe_i32(object, &["callFlag"], 0),
        recording_consent: object
            .get("recordingConsent")
            .map_or(0, |v| int_or_bool(v).unwrap_or(-1)),
        call_recording: safe_i32(object, &["callRecording"], 0),
        can_start_call: bool_value(object, &["canStartCall"], false),
        can_delete_conversation: bool_value(object, &["canDeleteConversation"], false),
        sip_enabled: bool_value(object, &["sipEnabled"], false),
        can_enable_sip: bool_value(object, &["canEnableSIP", "canEnableSip"], false),
        mention_permissions: permission_i32(object, "mentionPermissions"),
        message_expiration: safe_i32(object, &["messageExpiration"], 0),
        object_type: string_value_keys(object, &["objectType"]),
        object_id: scalar_string_value_keys(object, &["objectId"]),
        session_id: string_value_keys(object, &["sessionId"]),
        breakout_room_mode: scalar_string_value_keys(object, &["breakoutRoomMode"]),
        breakout_room_status: scalar_string_value_keys(object, &["breakoutRoomStatus"]),
        participant_type: scalar_string_value_keys(object, &["participantType"]),
        attendee_id: scalar_string_value_keys(object, &["attendeeId"]),
        last_message_preview: String::new(),
        last_message: None,
        last_message_notifies: false,
        last_message_parameters: Vec::new(),
        ..Conversation::default()
    };

    if let Some(last_message) = object.get("lastMessage") {
        let last_message_object = last_message.as_object();
        if last_message_object.is_some_and(|last| !matches_room(last, &conversation.token)) {
            conversation.last_message_preview.clear();
        } else {
            conversation.last_message_preview = extract_renderable_text(last_message, 0);
            if let Some(last) = last_message_object {
                let reference = parse_message_reference(last, &conversation.token);
                if conversation.unread_message_count > 0 && !silent(last) {
                    conversation.last_message_notifies = true;
                    conversation.last_message_parameters = parse_message_parameters(last);
                }
                if !reference.text.contains('{') && conversation.last_message_preview.contains('{')
                {
                    conversation.last_message_preview = reference.text.clone();
                }
                conversation.last_message = Some(reference);
            }
        }
    }

    if conversation.display_name.is_empty() {
        conversation.display_name = conversation.token.clone();
    }
    Ok(conversation)
}

fn object_list_array<'a>(value: &'a Value, wrapper_keys: &[&str]) -> Option<&'a Vec<Value>> {
    if let Some(array) = value.as_array() {
        return Some(array);
    }
    let object = value.as_object()?;
    wrapper_keys
        .iter()
        .find_map(|key| object.get(*key).and_then(Value::as_array))
}

fn parse_object_entries<T>(
    value: &Value,
    wrapper_keys: &[&str],
    parse_element: impl Fn(&Map<String, Value>) -> T,
) -> Vec<T> {
    let Some(array) = object_list_array(value, wrapper_keys) else {
        return Vec::new();
    };
    array
        .iter()
        .filter_map(Value::as_object)
        .map(parse_element)
        .collect()
}

fn parse_conversation_entries(
    operation: &'static str,
    value: &Value,
    wrapper_keys: &[&str],
) -> Result<Vec<Conversation>, ApiError> {
    let Some(array) = object_list_array(value, wrapper_keys) else {
        return Ok(Vec::new());
    };
    let mut conversations = Vec::new();
    for entry in array {
        if let Some(object) = entry.as_object() {
            conversations.push(parse_conversation(operation, object)?);
        }
    }
    Ok(conversations)
}

fn parse_participant(object: &Map<String, Value>) -> Participant {
    let session_ids = object
        .get("sessionIds")
        .and_then(Value::as_array)
        .map(|entries| {
            entries
                .iter()
                .map(scalar_string_value)
                .filter(|session_id| !session_id.is_empty())
                .collect()
        })
        .unwrap_or_default();
    Participant {
        attendee_id: scalar_string_value_keys(object, &["attendeeId"]),
        actor_type: string_value_keys(object, &["actorType"]),
        actor_id: string_value_keys(object, &["actorId"]),
        display_name: string_value_keys(object, &["displayName", "name"]),
        participant_type: scalar_string_value_keys(object, &["participantType"]),
        session_id: string_value_keys(object, &["sessionId"]),
        session_ids,
        permissions: permission_i32(object, "permissions"),
        attendee_permissions: permission_i32(object, "attendeePermissions"),
        in_call_flags: int_value_keys(object, &["inCall", "inCallFlags"], 0),
        last_ping: timestamp_field(object, "lastPing"),
        status: string_value_keys(object, &["status"]),
        status_icon: string_value_keys(object, &["statusIcon"]),
        status_message: string_value_keys(object, &["statusMessage"]),
        room_token: string_value_keys(object, &["roomToken"]),
        phone_number: string_value_keys(object, &["phoneNumber"]),
        call_id: string_value_keys(object, &["callId"]),
    }
}

pub(crate) fn parse_participants_data(value: &Value) -> Vec<Participant> {
    parse_object_entries(value, &["participants"], parse_participant)
}

pub(crate) fn parse_breakout_rooms_data(
    operation: &'static str,
    value: &Value,
) -> Result<Vec<Conversation>, ApiError> {
    if !value.is_array() && !value.is_object() {
        return Err(ApiError::parse(operation, "Expected breakout rooms array"));
    }
    parse_conversation_entries(
        operation,
        value,
        &["conversations", "rooms", "breakoutRooms", "breakout-rooms"],
    )
}

/// Validates one breakout mutation room result, including aliases relative to
/// its actual token. Prior room read routes keep their historical parser.
pub(crate) fn parse_breakout_room_result(
    operation: &'static str,
    object: &Map<String, Value>,
) -> Result<Conversation, ApiError> {
    let conversation = parse_conversation(operation, object)?;
    if !matches_room(object, &conversation.token) {
        return Err(ApiError::parse(
            operation,
            "Conversation token aliases conflict",
        ));
    }
    Ok(conversation)
}

/// Checked breakout mutation list: wrapper/absent tolerance and non-object
/// skip stay as before, while duplicate room tokens and conflicting or invalid
/// aliases fail closed.
pub(crate) fn parse_breakout_room_list_results(
    operation: &'static str,
    value: &Value,
) -> Result<Vec<Conversation>, ApiError> {
    if !value.is_array() && !value.is_object() {
        return Err(ApiError::parse(operation, "Expected breakout rooms array"));
    }
    let Some(array) = object_list_array(
        value,
        &["conversations", "rooms", "breakoutRooms", "breakout-rooms"],
    ) else {
        return Ok(Vec::new());
    };
    let mut rooms = Vec::new();
    let mut tokens = BTreeSet::new();
    for entry in array {
        let Some(object) = entry.as_object() else {
            continue;
        };
        let conversation = parse_breakout_room_result(operation, object)?;
        if !tokens.insert(conversation.token.clone()) {
            return Err(ApiError::parse(operation, "Duplicate conversation token"));
        }
        rooms.push(conversation);
    }
    Ok(rooms)
}

pub(crate) fn parse_breakout_room_participants_data(
    operation: &'static str,
    value: &Value,
) -> Result<Vec<Participant>, ApiError> {
    if !value.is_array() && !value.is_object() {
        return Err(ApiError::parse(
            operation,
            "Expected breakout room participants",
        ));
    }
    Ok(parse_participants_data(value))
}

pub(crate) fn parse_add_participant_result(data: Option<&Value>) -> AddParticipantResult {
    let conversation_type = data
        .and_then(Value::as_object)
        .and_then(|object| object.get("type"))
        .and_then(checked_i32);
    AddParticipantResult { conversation_type }
}

pub(crate) fn parse_active_session_conflict(object: &Map<String, Value>) -> ActiveSessionConflict {
    ActiveSessionConflict {
        session_id: string_value_keys(object, &["sessionId"]),
        in_call_flags: int_value_keys(object, &["inCall", "inCallFlags"], 0),
        last_ping: timestamp_field(object, "lastPing"),
    }
}

pub(crate) fn parse_message(object: &Map<String, Value>, token: &str) -> Message {
    let reference = parse_message_reference(object, token);
    let mut message = Message {
        id: reference.id,
        thread_id: object.get("threadId").and_then(Value::as_u64),
        conversation_token: reference.conversation_token,
        timestamp: reference.timestamp,
        actor_type: reference.actor_type,
        author_id: reference.author_id,
        author_display_name: reference.author_display_name,
        text: reference.text,
        text_may_be_truncated: reference.text_may_be_truncated,
        system_message: reference.system_message,
        system_message_type: reference.system_message_type,
        message_type: reference.message_type,
        message_parameters: parse_message_parameters(object),
        reactions: parse_reactions(object),
        reactions_self: object
            .get("reactionsSelf")
            .map(parse_string_array)
            .unwrap_or_default(),
        is_replyable: reference.is_replyable,
        reference_id: reference.reference_id,
        expiration_timestamp: timestamp_field(object, "expirationTimestamp"),
        parent: None,
        deleted: reference.deleted,
        silent: silent(object),
        last_edited_timestamp: timestamp_field(object, "lastEditTimestamp")
            .or_else(|| timestamp_field(object, "lastEditedTimestamp"))
            .or_else(|| timestamp_field(object, "edited")),
        poll: extract_poll_from_message(object, token).map(Box::new),
        ..Message::default()
    };

    if let Some(parent) = object.get("parent").and_then(Value::as_object)
        && matches_room(parent, token)
    {
        let mut parent_reference = parse_message_reference(parent, token);
        if parent.contains_key("reactions") {
            parent_reference.reactions = Some(parse_reactions(parent));
            if let Some(self_reactions) = parent.get("reactionsSelf") {
                parent_reference.reactions_self = parse_string_array(self_reactions);
            }
        }
        message.parent = Some(Box::new(parent_reference));
    }
    message
}

// Servers without silent-send-state omit this field. A malformed flag
// still suppresses alerts, both in room summaries and the open timeline.
fn silent(object: &Map<String, Value>) -> bool {
    object
        .get("silent")
        .is_some_and(|v| parse_bool(v) != Some(false))
}

fn parse_message_reference(object: &Map<String, Value>, token: &str) -> MessageReference {
    let (initial_text, initial_truncated) = extract_message_text(object);
    let (mut text, text_may_be_truncated) =
        expand_parameters(initial_text, initial_truncated, object);

    let mut system_message_type = string_value_keys(object, &["systemMessage"]);
    if system_message_type.is_empty() {
        system_message_type = string_value_keys(object, &["systemMessageType"]);
    }
    let message_type = scalar_string_value_keys(object, &["messageType"]);
    let deleted = bool_value(object, &["deleted"], false)
        || system_message_type == "comment_deleted"
        || message_type == "comment_deleted";
    let files = object
        .get("messageParameters")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter(|(_, param)| param.get("type").is_some_and(|kind| kind == "file"))
        .map(|(key, _)| key.as_str());
    let file_only_count = if deleted || text_may_be_truncated {
        0
    } else {
        crate::model::file_only_count(&text, files)
    };
    if text.is_empty() && file_only_count == 0 {
        text = scalar_string_value_keys(object, &["systemMessageType", "messageType"]);
    }
    MessageReference {
        id: scalar_string_value_keys(object, &["id"]),
        conversation_token: if token.is_empty() {
            scalar_string_value_keys(object, &["conversationToken", "roomToken", "token"])
        } else {
            token.to_owned()
        },
        timestamp: timestamp_field(object, "timestamp"),
        actor_type: string_value_keys(object, &["actorType"]),
        author_id: string_value_keys(object, &["actorId"]),
        author_display_name: string_value_keys(object, &["actorDisplayName"]),
        file_only_count,
        text,
        system_message: bool_value(object, &["systemMessage"], false)
            || !system_message_type.is_empty()
            || message_type == "system",
        system_message_type,
        message_type,
        deleted,
        is_replyable: bool_value(object, &["isReplyable"], false),
        reference_id: scalar_string_value_keys(object, &["referenceId"]),
        reactions: None,
        reactions_self: Vec::new(),
        text_may_be_truncated,
    }
}

fn extract_message_text(object: &Map<String, Value>) -> (&str, bool) {
    const PREFERRED_KEYS: &[&str] = &[
        "message",
        "message_plain",
        "messagePlain",
        "messagePlaintext",
        "message_plain_text",
        "message_rich",
        "messageRich",
        "messageParsedText",
        "message_parsed_text",
    ];
    for key in PREFERRED_KEYS {
        let Some(value) = object.get(*key) else {
            continue;
        };
        let candidate = if let Some(text) = value.as_str() {
            Some(text)
        } else if let Some(nested) = value.as_object() {
            nested.get("text").and_then(Value::as_str).or_else(|| {
                nested
                    .get("message")
                    .and_then(Value::as_object)
                    .and_then(|message| message.get("text"))
                    .and_then(Value::as_str)
            })
        } else {
            None
        };
        if let Some(text) = candidate.filter(|text| !text.is_empty()) {
            return bounded_literal_detailed(text);
        }
    }
    ("", false)
}

pub(crate) fn parse_message_parameters(object: &Map<String, Value>) -> Vec<MessageParameter> {
    let Some(parameters) = object.get("messageParameters").and_then(Value::as_object) else {
        return Vec::new();
    };
    parameters
        .iter()
        .map(|(name, value)| {
            let mut parameter = MessageParameter {
                name: name.clone(),
                ..MessageParameter::default()
            };
            if let Some(parameter_object) = value.as_object() {
                parameter.parameter_type = string_value_keys(parameter_object, &["type"]);
                parameter.id = scalar_string_value_keys(parameter_object, &["id"]);
                parameter.label = string_value_keys(parameter_object, &["label", "name", "title"]);
                parameter.link = string_value_keys(parameter_object, &["link", "url"]);
                parameter.text = extract_renderable_text(value, 0);
                if parameter.parameter_type == "file" {
                    parameter.mimetype = string_value_keys(parameter_object, &["mimetype"]);
                    if matches!(parameter.mimetype.as_str(), "video/mp4" | "video/webm")
                        && parameter_object
                            .get("hide-download")
                            .is_none_or(|v| v == "no" || v == false)
                    {
                        parameter.video_path = parameter_object
                            .get("path")
                            .and_then(Value::as_str)
                            .filter(|p| !p.is_empty() && p.len() <= 4096)
                            .map(str::to_owned);
                    }
                    let size = scalar_string_value_keys(parameter_object, &["size"]);
                    if let Ok(bytes) = size.parse::<i64>()
                        && bytes >= 0
                    {
                        parameter.size = Some(bytes);
                        if bytes > crate::client::MAX_VIDEO_BYTES as i64 {
                            parameter.video_path = None;
                        }
                    }
                }
            } else {
                parameter.text = extract_renderable_text(value, 0);
            }
            parameter
        })
        .collect()
}

fn parse_reactions(object: &Map<String, Value>) -> BTreeMap<String, i32> {
    let Some(reactions) = object.get("reactions").and_then(Value::as_object) else {
        return BTreeMap::new();
    };
    reactions
        .iter()
        .filter_map(|(key, value)| {
            checked_i32(value)
                .filter(|count| *count >= 0)
                .map(|count| (key.clone(), count))
        })
        .collect()
}

fn raw_identifier_text(value: &Value) -> Result<String, ()> {
    match value {
        Value::String(text) => Ok(text.clone()),
        Value::Number(number) => {
            if let Some(integer) = number.as_i64() {
                Ok(integer.to_string())
            } else if let Some(integer) = number.as_u64() {
                Ok(integer.to_string())
            } else {
                Err(())
            }
        }
        _ => Err(()),
    }
}

fn identifier_from_keys(object: &Map<String, Value>, keys: &[&str]) -> Result<Option<String>, ()> {
    let mut found: Option<String> = None;
    for key in keys {
        let Some(value) = object.get(*key) else {
            continue;
        };
        if value.is_null() {
            continue;
        }
        let text = raw_identifier_text(value)?;
        if text.is_empty() {
            continue;
        }
        if !valid_path_segment(&text) {
            return Err(());
        }
        match &found {
            Some(existing) if existing != &text => return Err(()),
            Some(_) => {}
            None => found = Some(text),
        }
    }
    Ok(found)
}

fn poll_identity(object: &Map<String, Value>) -> Result<Option<String>, ()> {
    identifier_from_keys(object, &["id", "pollId"])
}

/// Strictly validates a poll object returned by a poll API route.
///
/// Embedded message polls stay on lenient [`parse_poll`]; API boundaries reject
/// missing/conflicting poll identities, cross-room aliases and unexpected ids.
pub(crate) fn parse_poll_response(
    operation: &'static str,
    object: &Map<String, Value>,
    token: &str,
    expected_poll_id: Option<&str>,
) -> Result<Poll, ApiError> {
    if token.is_empty() || !matches_room(object, token) {
        return Err(ApiError::parse(
            operation,
            "Poll token does not match conversation",
        ));
    }
    let id = match poll_identity(object) {
        Ok(Some(id)) => id,
        Ok(None) => return Err(ApiError::parse(operation, "Missing poll id")),
        Err(()) => {
            return Err(ApiError::parse(operation, "Invalid or conflicting poll id"));
        }
    };
    if let Some(expected) = expected_poll_id
        && id != expected
    {
        return Err(ApiError::parse(operation, "Poll id does not match request"));
    }
    let mut poll = parse_poll(object, token);
    poll.id = id;
    Ok(poll)
}

/// Lenient poll list container matching `parsePollsData`; malformed entries
/// are rejected, non-object entries skipped and duplicate ids fail closed.
pub(crate) fn parse_polls_data(
    operation: &'static str,
    value: &Value,
    token: &str,
) -> Result<Vec<Poll>, ApiError> {
    let Some(array) = object_list_array(value, &["polls"]) else {
        return Ok(Vec::new());
    };
    // Non-object entries are skipped; never reserve from the raw array length.
    let mut polls = Vec::new();
    let mut ids = BTreeSet::new();
    for entry in array {
        let Some(object) = entry.as_object() else {
            continue;
        };
        let poll = parse_poll_response(operation, object, token, None)?;
        if !ids.insert(poll.id.clone()) {
            return Err(ApiError::parse(operation, "Duplicate poll id"));
        }
        polls.push(poll);
    }
    Ok(polls)
}

fn extract_poll_from_message(object: &Map<String, Value>, token: &str) -> Option<Poll> {
    for key in ["poll", "pollData"] {
        if let Some(poll_object) = object.get(key).and_then(Value::as_object) {
            if !matches_room(poll_object, token) {
                return None;
            }
            return Some(parse_poll(poll_object, token));
        }
    }
    if trimmed_field(object, "messageType") == "poll"
        && matches_room(object, token)
        && (object.contains_key("question") || object.contains_key("options"))
        && object
            .get("pollId")
            .is_some_and(|value| !value.is_null() && !value.as_str().is_some_and(str::is_empty))
    {
        // Never fall back to the outer message id (or a truncated poll id) when
        // pollId is malformed or conflicts: keep the displayable poll with an
        // empty, non-actionable id instead.
        let poll_id = identifier_from_keys(object, &["pollId"])
            .ok()
            .flatten()
            .unwrap_or_default();
        let mut poll = parse_poll(object, token);
        poll.id = poll_id;
        return Some(poll);
    }
    if let Some(parameters) = object.get("messageParameters").and_then(Value::as_object) {
        for value in parameters.values() {
            if let Some(parameter) = value.as_object()
                && trimmed_field(parameter, "type") == "talk-poll"
            {
                if !matches_room(parameter, token) {
                    continue;
                }
                let mut poll = parse_poll(parameter, token);
                if poll.question.is_empty() {
                    poll.question = string_value_keys(parameter, &["name"]);
                }
                return Some(poll);
            }
        }
    }
    None
}

pub(crate) fn parse_poll(object: &Map<String, Value>, token: &str) -> Poll {
    let status = safe_i32(object, &["status"], 0);
    let mut poll = Poll {
        id: poll_identity(object).ok().flatten().unwrap_or_default(),
        conversation_token: if token.is_empty() {
            scalar_string_value_keys(object, &["conversationToken", "roomToken", "token"])
        } else {
            token.to_owned()
        },
        question: string_value_keys(object, &["question"]),
        actor_type: string_value_keys(object, &["actorType"]),
        actor_id: string_value_keys(object, &["actorId"]),
        actor_display_name: string_value_keys(object, &["actorDisplayName"]),
        has_settings: optional_int(object, "status").is_some()
            && optional_int(object, "resultMode").is_some()
            && optional_int(object, "maxVotes").is_some(),
        status,
        result_mode: safe_i32(object, &["resultMode"], 0),
        max_votes: safe_i32(object, &["maxVotes"], 1),
        num_voters: safe_i32(object, &["numVoters"], 0),
        // Upstream draft renders use status=2 without a boolean draft flag.
        draft: bool_value(object, &["draft"], false) || status == 2,
        thread_id: scalar_string_value_keys(object, &["threadId"]),
        ..Poll::default()
    };

    if let Some(options) = object.get("options").and_then(Value::as_array) {
        poll.options.reserve(options.len());
        for entry in options {
            if let Some(text) = entry.as_str() {
                poll.options
                    .push(bounded_literal_detailed(text).0.to_owned());
            } else if let Some(option) = entry.as_object() {
                poll.options.push(string_value_keys(
                    option,
                    &["label", "text", "title", "name"],
                ));
            } else {
                // Option IDs are array offsets; never shift later votes onto
                // another answer.
                poll.options.push(String::new());
            }
        }
    }

    if let Some(votes) = object.get("votes").and_then(Value::as_object) {
        for (key, value) in votes {
            let key = key.strip_prefix("option-").unwrap_or(key);
            if let Ok(option_id) = key.parse::<i32>()
                && option_id >= 0
                && let Some(count) = checked_i32(value)
                && count >= 0
            {
                poll.votes.insert(option_id, count);
            }
        }
    }

    if let Some(voted_self) = object.get("votedSelf") {
        poll.voted_self = parse_int_array(voted_self);
    }

    if let Some(details) = object.get("details").and_then(Value::as_array) {
        poll.details = details
            .iter()
            .filter_map(Value::as_object)
            .map(|detail| PollVoteDetail {
                actor_type: string_value_keys(detail, &["actorType"]),
                actor_id: string_value_keys(detail, &["actorId"]),
                actor_display_name: string_value_keys(detail, &["actorDisplayName"]),
                option_id: safe_i32(detail, &["optionId"], 0),
                ..PollVoteDetail::default()
            })
            .collect();
    }
    poll
}

fn expand_parameters(
    text: &str,
    input_truncated: bool,
    object: &Map<String, Value>,
) -> (String, bool) {
    let mut truncated = input_truncated || text.len() >= MAX_RENDERABLE_TEXT;
    if !text.contains('{') {
        return (text.to_owned(), truncated);
    }
    let Some(parameters) = object
        .get("messageParameters")
        .and_then(Value::as_object)
        .filter(|map| !map.is_empty())
    else {
        return (text.to_owned(), truncated);
    };
    let mut output = String::with_capacity(text.len());
    let mut rest = text;
    while !rest.is_empty() && output.len() < MAX_RENDERABLE_TEXT {
        let Some(start) = rest.find('{') else {
            truncated |= append_capped(&mut output, rest, "");
            rest = "";
            break;
        };
        let Some(relative_end) = rest[start + 1..].find('}') else {
            truncated |= append_capped(&mut output, rest, "");
            rest = "";
            break;
        };
        let end = start + 1 + relative_end;
        truncated |= append_capped(&mut output, &rest[..start], "");
        let key = &rest[start + 1..end];
        let mut replacement = Cow::Borrowed(&rest[start..=end]);
        if let Some(parameter) = parameters.get(key).and_then(Value::as_object)
            && trimmed_field(parameter, "type") != "file"
        {
            let (value, value_truncated) =
                string_value_keys_detailed(parameter, &["name", "label", "title"]);
            truncated |= value_truncated;
            if !value.is_empty() {
                replacement = Cow::Borrowed(value);
            }
            if key.starts_with("mention-") {
                let id = scalar_string_value_keys(parameter, &["mentionId", "id"]);
                if !id.is_empty() && !id.contains(['\r', '\n', '"']) {
                    replacement = Cow::Owned(if id.contains([' ', '/']) {
                        format!("@\"{id}\"")
                    } else {
                        format!("@{id}")
                    });
                }
            }
        }
        truncated |= append_capped(&mut output, &replacement, "");
        rest = &rest[end + 1..];
    }
    truncated |= !rest.is_empty() || output.len() >= MAX_RENDERABLE_TEXT;
    (output, truncated)
}

pub(crate) fn matches_room(object: &Map<String, Value>, token: &str) -> bool {
    if token.is_empty() {
        return true;
    }
    ["conversationToken", "roomToken", "token"]
        .iter()
        .all(|key| match object.get(*key) {
            None => true,
            Some(Value::String(value)) => value == token,
            Some(_) => false,
        })
}

fn extract_renderable_text(value: &Value, depth: usize) -> String {
    if depth > MAX_JSON_DEPTH {
        return String::new();
    }
    if let Some(text) = value.as_str() {
        return bounded_trimmed_string(text);
    }
    if let Some(object) = value.as_object() {
        return extract_text_from_object(object, depth + 1);
    }
    if let Some(array) = value.as_array() {
        let mut joined = String::new();
        for entry in array {
            let extracted = extract_renderable_text(entry, depth + 1);
            if !extracted.is_empty() {
                let _ = append_capped(&mut joined, &extracted, " ");
            }
            if joined.len() >= MAX_RENDERABLE_TEXT {
                break;
            }
        }
        return joined;
    }
    String::new()
}

fn extract_text_from_object(object: &Map<String, Value>, depth: usize) -> String {
    if depth > MAX_JSON_DEPTH {
        return String::new();
    }
    const PREFERRED_KEYS: &[&str] = &[
        "messagePlaintext",
        "messagePlain",
        "message_plain_text",
        "message_plain",
        "messageParsedText",
        "message_parsed_text",
        "messageRich",
        "message_rich",
        "lastMessage",
        "message",
        "text",
        "systemMessageType",
        "messageType",
        "label",
        "name",
        "title",
        "value",
    ];
    for key in PREFERRED_KEYS {
        if let Some(value) = object.get(*key) {
            let extracted = extract_renderable_text(value, depth + 1);
            if !extracted.is_empty() {
                return extracted;
            }
        }
    }
    let mut joined = String::new();
    for (key, value) in object {
        if matches!(
            key.as_str(),
            "id" | "token"
                | "timestamp"
                | "actorId"
                | "actorType"
                | "actorDisplayName"
                | "messageParameters"
                | "reactions"
                | "reactionsSelf"
        ) {
            continue;
        }
        let extracted = extract_renderable_text(value, depth + 1);
        if !extracted.is_empty() {
            let _ = append_capped(&mut joined, &extracted, " ");
        }
        if joined.len() >= MAX_RENDERABLE_TEXT {
            break;
        }
    }
    joined
}

fn append_capped(target: &mut String, part: &str, separator: &str) -> bool {
    if part.is_empty() {
        return false;
    }
    if target.len() >= MAX_RENDERABLE_TEXT {
        return true;
    }
    let mut clipped = false;
    if !target.is_empty() && !separator.is_empty() {
        let budget = MAX_RENDERABLE_TEXT - target.len();
        let separator_end = separator.floor_char_boundary(budget);
        target.push_str(&separator[..separator_end]);
        clipped |= separator_end < separator.len();
    }
    let end = part.floor_char_boundary(MAX_RENDERABLE_TEXT - target.len());
    target.push_str(&part[..end]);
    clipped |= end < part.len();
    clipped
}

fn bounded_trimmed_string(value: &str) -> String {
    bounded_literal_detailed(value.trim()).0.to_owned()
}

fn bounded_literal_detailed(value: &str) -> (&str, bool) {
    let end = value.floor_char_boundary(MAX_RENDERABLE_TEXT);
    (&value[..end], end < value.len())
}

fn trimmed_field<'a>(object: &'a Map<String, Value>, key: &str) -> &'a str {
    object
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
}

pub(crate) fn string_value_keys(object: &Map<String, Value>, keys: &[&str]) -> String {
    string_value_keys_detailed(object, keys).0.to_owned()
}

fn string_value_keys_detailed<'a>(
    object: &'a Map<String, Value>,
    keys: &[&str],
) -> (&'a str, bool) {
    for key in keys {
        let value = trimmed_field(object, key);
        if !value.is_empty() {
            return bounded_literal_detailed(value);
        }
    }
    ("", false)
}

fn scalar_string_value_keys(object: &Map<String, Value>, keys: &[&str]) -> String {
    for key in keys {
        if let Some(value) = object.get(*key) {
            let parsed = scalar_string_value(value);
            if !parsed.is_empty() {
                return parsed;
            }
        }
    }
    String::new()
}

// Most identifiers and timestamps already fit in bytes. Longer values
// are limited by Unicode scalar count, not by their UTF-8 byte length.
fn scalar_prefix(text: &str, max: usize) -> &str {
    if text.len() > max
        && let Some((end, _)) = text.char_indices().nth(max)
    {
        &text[..end]
    } else {
        text
    }
}

fn scalar_string_value(value: &Value) -> String {
    if let Some(text) = value.as_str() {
        return scalar_prefix(text, MAX_SCALAR_LENGTH).to_owned();
    }
    if let Some(integer) = json_int(value) {
        return integer.to_string();
    }
    if let Some(boolean) = value.as_bool() {
        return if boolean { "true" } else { "false" }.to_owned();
    }
    String::new()
}

fn json_int(value: &Value) -> Option<i64> {
    if let Some(integer) = value.as_i64() {
        return Some(integer);
    }
    let unsigned = value.as_u64()?;
    i64::try_from(unsigned).ok()
}

fn checked_i32(value: &Value) -> Option<i32> {
    json_int(value).and_then(|integer| i32::try_from(integer).ok())
}

fn optional_int(object: &Map<String, Value>, key: &str) -> Option<i32> {
    object.get(key).and_then(checked_i32)
}

fn int_or_bool(value: &Value) -> Option<i32> {
    checked_i32(value).or_else(|| value.as_bool().map(i32::from))
}

// Participant call flags accept the first valid alias. Room and poll fields
// use the first present key even when malformed.
fn int_value_keys(object: &Map<String, Value>, keys: &[&str], default: i32) -> i32 {
    keys.iter()
        .find_map(|key| int_or_bool(object.get(*key)?))
        .unwrap_or(default)
}

fn safe_i32(object: &Map<String, Value>, keys: &[&str], default: i32) -> i32 {
    keys.iter()
        .find_map(|key| object.get(*key))
        .and_then(int_or_bool)
        .unwrap_or(default)
}

fn permission_i32(object: &Map<String, Value>, key: &str) -> i32 {
    match object.get(key).and_then(checked_i32) {
        Some(value) if value >= 0 => value,
        _ => 0,
    }
}

fn parse_bool(value: &Value) -> Option<bool> {
    match value {
        Value::Bool(flag) => Some(*flag),
        Value::String(text) => match text.trim() {
            "true" | "1" => Some(true),
            "false" | "0" => Some(false),
            _ => None,
        },
        _ => json_int(value).map(|n| n != 0),
    }
}

fn bool_value(object: &Map<String, Value>, keys: &[&str], default: bool) -> bool {
    keys.iter()
        .find_map(|key| parse_bool(object.get(*key)?))
        .unwrap_or(default)
}

fn timestamp_field(object: &Map<String, Value>, key: &str) -> Option<UnixTimestamp> {
    object.get(key).and_then(parse_timestamp)
}

fn parse_timestamp(value: &Value) -> Option<UnixTimestamp> {
    if let Some(integer) = json_int(value) {
        return Some(integer);
    }
    if let Some(text) = value.as_str() {
        return scalar_prefix(text.trim(), 64).parse::<i64>().ok();
    }
    None
}

fn parse_string_array(value: &Value) -> Vec<String> {
    let Some(array) = value.as_array() else {
        return Vec::new();
    };
    array
        .iter()
        .filter_map(Value::as_str)
        .map(|text| scalar_prefix(text, MAX_SCALAR_LENGTH).to_owned())
        .collect()
}

fn parse_int_array(value: &Value) -> Vec<i32> {
    let Some(array) = value.as_array() else {
        return Vec::new();
    };
    array
        .iter()
        .filter_map(checked_i32)
        .filter(|integer| *integer >= 0)
        .collect()
}

/// Parse a canonical Talk object ID. A leading sign, zero or padding
/// would make numeric comparisons disagree with the wire representation.
pub fn parse_object_id(value: &str) -> Option<u64> {
    let [b'1'..=b'9', ..] = value.as_bytes() else {
        return None;
    };
    value.parse().ok()
}

/// Talk may send zero as the initial common read position. It is not a
/// message ID and never counts as a receipt for a visible post.
pub fn is_common_read_position(value: &str) -> bool {
    value == "0" || parse_object_id(value).is_some()
}

fn search_message_id(attributes: &Map<String, Value>) -> Option<String> {
    match attributes.get("messageId")? {
        Value::String(value) if parse_object_id(value).is_some() => Some(value.clone()),
        Value::Number(number) => {
            let id = number.as_u64()?;
            (id != 0).then(|| id.to_string())
        }
        _ => None,
    }
}

pub(crate) fn parse_search_hits(object: &Map<String, Value>, token: &str) -> Vec<Message> {
    let Some(entries) = object.get("entries").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut hits = Vec::new();
    for entry in entries {
        let Some(item) = entry.as_object() else {
            continue;
        };
        let Some(attributes) = item.get("attributes").and_then(Value::as_object) else {
            continue;
        };
        if attributes.get("conversation").and_then(Value::as_str) != Some(token) {
            continue;
        }
        let Some(id) = search_message_id(attributes) else {
            continue;
        };
        hits.push(Message {
            id,
            conversation_token: token.to_owned(),
            timestamp: timestamp_field(attributes, "timestamp"),
            author_id: scalar_string_value_keys(attributes, &["actorId"]),
            author_display_name: string_value_keys(item, &["title"]),
            text: string_value_keys(item, &["subline"]),
            ..Message::default()
        });
    }
    hits
}

fn parse_mention_suggestion(object: &Map<String, Value>) -> MentionSuggestion {
    MentionSuggestion {
        id: scalar_string_value_keys(object, &["id", "attendeeId"]),
        mention_id: scalar_string_value_keys(object, &["mentionId"]),
        label: string_value_keys(object, &["label", "displayName", "name"]),
        source: string_value_keys(object, &["source"]),
        actor_type: string_value_keys(object, &["actorType"]),
        actor_id: string_value_keys(object, &["actorId"]),
        status: string_value_keys(object, &["status"]),
        status_icon: string_value_keys(object, &["statusIcon"]),
        status_message: string_value_keys(object, &["statusMessage"]),
        ..MentionSuggestion::default()
    }
}

pub(crate) fn parse_mention_suggestions_data(
    operation: &'static str,
    value: &Value,
) -> Result<Vec<MentionSuggestion>, ApiError> {
    let array = if let Some(array) = value.as_array() {
        array
    } else if let Some(object) = value.as_object() {
        match object.get("mentions") {
            None => return Ok(Vec::new()),
            Some(entry) => entry
                .as_array()
                .ok_or_else(|| ApiError::parse(operation, "Expected mentions array"))?,
        }
    } else {
        return Err(ApiError::parse(operation, "Expected mentions array"));
    };
    Ok(array
        .iter()
        .filter_map(Value::as_object)
        .map(parse_mention_suggestion)
        .collect())
}

fn parse_message_reaction_actor(object: &Map<String, Value>) -> MessageReactionActor {
    MessageReactionActor {
        actor_type: string_value_keys(object, &["actorType"]),
        actor_id: string_value_keys(object, &["actorId"]),
        actor_display_name: string_value_keys(object, &["actorDisplayName", "displayName", "name"]),
        timestamp: timestamp_field(object, "timestamp"),
        ..MessageReactionActor::default()
    }
}

pub(crate) fn parse_reaction_actors_data(
    operation: &'static str,
    value: &Value,
    reaction: &str,
) -> Result<Vec<MessageReactionActor>, ApiError> {
    if let Some(groups) = value.as_object() {
        let mut actors = Vec::new();
        for (emoji, group) in groups {
            if !reaction.is_empty() && emoji != reaction {
                continue;
            }
            if let Some(entries) = group.as_array() {
                for entry in entries {
                    if let Some(actor) = entry.as_object() {
                        actors.push(parse_message_reaction_actor(actor));
                    }
                }
            }
        }
        return Ok(actors);
    }
    if let Some(array) = value.as_array() {
        return Ok(array
            .iter()
            .filter_map(Value::as_object)
            .map(parse_message_reaction_actor)
            .collect());
    }
    Err(ApiError::parse(operation, "Expected reaction actors"))
}
