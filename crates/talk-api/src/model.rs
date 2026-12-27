//! Wire models returned by Talk. All timestamps are Unix seconds.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

/// Unix timestamp in seconds, matching the wire format used by Talk.
pub type UnixTimestamp = i64;

/// Notification preference value, preserving unknown numeric levels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum NotificationLevel {
    #[default]
    Default,
    Always,
    Mention,
    Never,
    Other(i32),
}

impl NotificationLevel {
    pub fn from_wire(value: i32) -> Self {
        match value {
            0 => Self::Default,
            1 => Self::Always,
            2 => Self::Mention,
            3 => Self::Never,
            other => Self::Other(other),
        }
    }

    pub const fn as_i32(self) -> i32 {
        match self {
            Self::Default => 0,
            Self::Always => 1,
            Self::Mention => 2,
            Self::Never => 3,
            Self::Other(other) => other,
        }
    }
}

/// A file/mention/rich-object parameter attached to a message template.
///
/// `Debug` redacts the parameter name, type, identifier, label, text, link and
/// mimetype.
#[derive(Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct MessageParameter {
    pub name: String,
    pub parameter_type: String,
    pub id: String,
    pub label: String,
    pub text: String,
    pub link: String,
    pub mimetype: String,
    pub video_path: Option<String>,
    pub size: Option<i64>,
}

impl MessageParameter {
    pub fn is_image(&self) -> bool {
        self.mimetype
            .get(..6)
            .is_some_and(|p| p.eq_ignore_ascii_case("image/"))
    }
}

impl fmt::Debug for MessageParameter {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("MessageParameter")
            .field("name", &"<redacted>")
            .field("parameter_type", &"<redacted>")
            .field("id", &"<redacted>")
            .field("label", &"<redacted>")
            .field("text", &"<redacted>")
            .field("link", &"<redacted>")
            .field("mimetype", &"<redacted>")
            .field("size", &self.size)
            .finish()
    }
}

/// Message or parent summary used by conversations and replies.
#[derive(Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct MessageReference {
    pub id: String,
    pub conversation_token: String,
    pub timestamp: Option<UnixTimestamp>,
    pub actor_type: String,
    pub author_id: String,
    pub author_display_name: String,
    pub text: String,
    /// Number of attachments when there is no caption. Room and reply
    /// summaries need no filenames or download paths to identify a share.
    pub file_only_count: usize,
    pub system_message: bool,
    pub system_message_type: String,
    pub message_type: String,
    pub deleted: bool,
    pub is_replyable: bool,
    pub reference_id: String,
    /// Authoritative parent reaction summary when the event carried one.
    /// An empty map is meaningful after the last reaction is removed.
    pub reactions: Option<BTreeMap<String, i32>>,
    pub reactions_self: Vec<String>,
    /// True when the display text reached the parser's render limit and is not
    /// safe as the basis for a replacing edit.
    pub text_may_be_truncated: bool,
}

impl fmt::Debug for MessageReference {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("MessageReference")
            .field("id", &"<redacted>")
            .field("conversation_token", &"<redacted>")
            .field("timestamp", &self.timestamp)
            .field("actor_type", &"<redacted>")
            .field("author_id", &"<redacted>")
            .field("author_display_name", &"<redacted>")
            .field("text", &"<redacted>")
            .field("system_message", &self.system_message)
            .field("message_type", &"<redacted>")
            .field("deleted", &self.deleted)
            .field("is_replyable", &self.is_replyable)
            .field("has_reactions", &self.reactions.is_some())
            .field("text_may_be_truncated", &self.text_may_be_truncated)
            .finish()
    }
}

/// Poll vote detail.
#[derive(Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct PollVoteDetail {
    pub actor_type: String,
    pub actor_id: String,
    pub actor_display_name: String,
    pub option_id: i32,
}

impl fmt::Debug for PollVoteDetail {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PollVoteDetail")
            .field("actor_type", &"<redacted>")
            .field("actor_id", &"<redacted>")
            .field("actor_display_name", &"<redacted>")
            .field("option_id", &"<redacted>")
            .finish()
    }
}

/// A thread belongs to one conversation, including in the account-wide list.
pub struct Thread {
    pub room: String,
    pub id: u64,
    pub title: String,
    pub replies: u64,
}

/// Poll attached to a message or returned by a poll operation.
#[derive(Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct Poll {
    pub id: String,
    pub conversation_token: String,
    pub question: String,
    pub options: Vec<String>,
    /// Option index -> vote count.
    pub votes: BTreeMap<i32, i32>,
    pub actor_type: String,
    pub actor_id: String,
    pub actor_display_name: String,
    pub status: i32,
    pub result_mode: i32,
    pub max_votes: i32,
    pub voted_self: Vec<i32>,
    pub num_voters: i32,
    pub details: Vec<PollVoteDetail>,
    /// Distinguishes a full ballot from a partial response.
    pub has_settings: bool,
    pub draft: bool,
    pub thread_id: String,
}

impl fmt::Debug for Poll {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Poll")
            .field("id", &"<redacted>")
            .field("conversation_token", &"<redacted>")
            .field("question", &"<redacted>")
            .field("options_count", &self.options.len())
            .field("votes", &"<redacted>")
            .field("actor_type", &"<redacted>")
            .field("actor_id", &"<redacted>")
            .field("actor_display_name", &"<redacted>")
            .field("status", &self.status)
            .field("result_mode", &self.result_mode)
            .field("max_votes", &self.max_votes)
            .field("voted_self", &"<redacted>")
            .field("num_voters", &self.num_voters)
            .field("details_count", &self.details.len())
            .field("has_settings", &self.has_settings)
            .field("draft", &self.draft)
            .field("thread_id", &"<redacted>")
            .finish()
    }
}

/// A chat message with lifecycle, reply, attachment and poll metadata.
#[derive(Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct Message {
    pub id: String,
    pub thread_id: Option<u64>,
    pub conversation_token: String,
    pub timestamp: Option<UnixTimestamp>,
    pub actor_type: String,
    pub author_id: String,
    pub author_display_name: String,
    pub text: String,
    pub system_message: bool,
    pub system_message_type: String,
    pub message_type: String,
    pub message_parameters: Vec<MessageParameter>,
    pub reactions: BTreeMap<String, i32>,
    pub reactions_self: Vec<String>,
    pub is_replyable: bool,
    pub reference_id: String,
    pub expiration_timestamp: Option<UnixTimestamp>,
    // Keep quotes and polls out of the inline storage of every timeline row.
    pub parent: Option<Box<MessageReference>>,
    pub deleted: bool,
    pub silent: bool,
    pub last_edited_timestamp: Option<UnixTimestamp>,
    pub poll: Option<Box<Poll>>,
    pub text_may_be_truncated: bool,
}

impl Message {
    /// A card must identify exactly one current attachment in the row.
    pub fn file(&self, id: &str) -> Option<&MessageParameter> {
        if self.deleted || id.is_empty() {
            return None;
        }
        let mut matches = self.file_parameters().filter(|file| file.id == id);
        let file = matches.next()?;
        matches.next().is_none().then_some(file)
    }

    /// File parameters carried by the message template. The full file card is
    /// projected by the UI from these fields; placeholder text is not resolved.
    pub fn file_parameters(&self) -> impl Iterator<Item = &MessageParameter> {
        self.message_parameters
            .iter()
            .filter(|parameter| parameter.parameter_type == "file")
    }

    /// Number of files if the body contains only their placeholders or is empty.
    pub fn file_only_count(&self) -> usize {
        if self.deleted || self.text_may_be_truncated {
            return 0;
        }
        file_only_count(&self.text, self.file_parameters().map(|p| p.name.as_str()))
    }
}

pub(crate) fn file_only_count<'a>(text: &str, names: impl Iterator<Item = &'a str>) -> usize {
    let text = text.trim_start();
    if text.is_empty() {
        return names.count();
    }
    if !text.starts_with('{') {
        return 0;
    }
    let files: BTreeSet<_> = names.collect();
    if text.split_whitespace().all(|word| {
        word.strip_prefix('{')
            .and_then(|s| s.strip_suffix('}'))
            .is_some_and(|name| files.contains(name))
    }) {
        files.len()
    } else {
        0
    }
}

impl fmt::Debug for Message {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Message")
            .field("id", &"<redacted>")
            .field("conversation_token", &"<redacted>")
            .field("timestamp", &self.timestamp)
            .field("actor_type", &"<redacted>")
            .field("author_id", &"<redacted>")
            .field("author_display_name", &"<redacted>")
            .field("text", &"<redacted>")
            .field("system_message", &self.system_message)
            .field("message_type", &"<redacted>")
            .field("message_parameters", &"<redacted>")
            .field("reactions_count", &self.reactions.len())
            .field("is_replyable", &self.is_replyable)
            .field("deleted", &self.deleted)
            .field("silent", &self.silent)
            .field("has_parent", &self.parent.is_some())
            .field("has_poll", &self.poll.is_some())
            .field("text_may_be_truncated", &self.text_may_be_truncated)
            .finish()
    }
}

/// Conversation snapshot returned by the room list and room detail calls.
#[derive(Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct Conversation {
    pub token: String,
    pub id: String,
    pub room_type: i32,
    pub display_name: String,
    pub description: String,
    pub unread_message_count: i32,
    pub has_unread_mention: bool,
    pub last_message_preview: String,
    pub last_activity: Option<UnixTimestamp>,
    pub has_active_call: bool,
    pub is_favorite: bool,
    pub is_archived: bool,
    pub is_sensitive: bool,
    pub notification_level: NotificationLevel,
    pub read_only_state: i32,
    pub listable_scope: i32,
    pub can_leave_conversation: bool,
    pub is_public: bool,
    pub last_message: Option<MessageReference>,
    pub participant_type: String,
    pub attendee_id: String,
    pub attendee_pin: String,
    pub actor_type: String,
    pub actor_id: String,
    pub permissions: i32,
    pub attendee_permissions: i32,
    pub call_permissions: i32,
    pub default_permissions: i32,
    pub participant_flags: i32,
    pub last_read_message_id: String,
    pub last_common_read_message_id: String,
    pub status: String,
    pub status_icon: String,
    pub status_message: String,
    pub status_clear_at: Option<UnixTimestamp>,
    pub avatar_version: String,
    pub is_custom_avatar: bool,
    pub has_password: bool,
    pub lobby_state: String,
    pub lobby_timer: Option<UnixTimestamp>,
    pub call_start_time: Option<UnixTimestamp>,
    pub call_flag: i32,
    pub recording_consent: i32,
    pub call_recording: i32,
    pub can_start_call: bool,
    pub can_delete_conversation: bool,
    pub sip_enabled: bool,
    pub can_enable_sip: bool,
    pub mention_permissions: i32,
    pub message_expiration: i32,
    pub object_type: String,
    pub object_id: String,
    pub session_id: String,
    pub breakout_room_mode: String,
    pub breakout_room_status: String,
    pub name: String,
    pub last_message_notifies: bool,
    pub last_message_parameters: Vec<MessageParameter>,
}

impl fmt::Debug for Conversation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Conversation")
            .field("token", &"<redacted>")
            .field("id", &"<redacted>")
            .field("room_type", &self.room_type)
            .field("display_name", &"<redacted>")
            .field("description", &"<redacted>")
            .field("unread_message_count", &self.unread_message_count)
            .field("has_unread_mention", &self.has_unread_mention)
            .field("last_message_preview", &"<redacted>")
            .field("attendee_pin", &"<redacted>")
            .field("session_id", &"<redacted>")
            .field("status_message", &"<redacted>")
            .field("has_last_message", &self.last_message.is_some())
            .field("is_public", &self.is_public)
            .field("permissions", &self.permissions)
            .finish()
    }
}

/// One actor in a message reaction bucket.
///
/// `Debug` redacts actor content and identities.
#[derive(Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct MessageReactionActor {
    pub actor_type: String,
    pub actor_id: String,
    pub actor_display_name: String,
    pub timestamp: Option<UnixTimestamp>,
}

impl fmt::Debug for MessageReactionActor {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("MessageReactionActor(<redacted>)")
    }
}

/// Room-scoped mention autocomplete suggestion.
///
/// `Debug` redacts label, identity and status text.
#[derive(Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct MentionSuggestion {
    pub id: String,
    pub mention_id: String,
    pub label: String,
    pub source: String,
    pub actor_type: String,
    pub actor_id: String,
    pub status: String,
    pub status_icon: String,
    pub status_message: String,
}

impl fmt::Debug for MentionSuggestion {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("MentionSuggestion(<redacted>)")
    }
}

/// Result of a conversation list snapshot. `not_modified` is true for a 304.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct ConversationList {
    pub conversations: Vec<Conversation>,
    pub not_modified: bool,
}

/// A page of history or long-poll messages with server wire cursors.
///
/// `Debug` redacts message content and both opaque wire cursor values.
#[derive(Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct MessagePage {
    pub messages: Vec<Message>,
    /// Preserved `X-Chat-Last-Given` header, even when no visible message was
    /// returned (foreign-token filtered, empty page or 304 not modified).
    pub last_given_message_id: Option<String>,
    /// Preserved `X-Chat-Last-Common-Read` header under the same conditions.
    pub last_common_read_message_id: Option<String>,
    pub not_modified: bool,
}

impl fmt::Debug for MessagePage {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("MessagePage")
            .field("messages_count", &self.messages.len())
            .field(
                "last_given_message_id",
                &self.last_given_message_id.as_ref().map(|_| "<redacted>"),
            )
            .field(
                "last_common_read_message_id",
                &self
                    .last_common_read_message_id
                    .as_ref()
                    .map(|_| "<redacted>"),
            )
            .field("not_modified", &self.not_modified)
            .finish()
    }
}

/// One conversation participant as returned by Talk's participant list.
///
/// `Debug` redacts identities, session ids, contact details and status text.
#[derive(Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct Participant {
    pub attendee_id: String,
    pub actor_type: String,
    pub actor_id: String,
    pub display_name: String,
    pub participant_type: String,
    pub session_id: String,
    pub session_ids: Vec<String>,
    pub permissions: i32,
    pub attendee_permissions: i32,
    pub in_call_flags: i32,
    pub last_ping: Option<UnixTimestamp>,
    pub status: String,
    pub status_icon: String,
    pub status_message: String,
    pub room_token: String,
    pub phone_number: String,
    pub call_id: String,
}

impl fmt::Debug for Participant {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Participant")
            .field("attendee_id", &"<redacted>")
            .field("display_name", &"<redacted>")
            .field("participant_type", &"<redacted>")
            .field("session_ids_count", &self.session_ids.len())
            .field("permissions", &self.permissions)
            .field("attendee_permissions", &self.attendee_permissions)
            .field("in_call_flags", &self.in_call_flags)
            .field("last_ping", &self.last_ping)
            .finish()
    }
}

/// Result of adding a participant. The advisory conversation type is optional.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct AddParticipantResult {
    pub conversation_type: Option<i32>,
}

/// Active-session details returned by a `joinConversation` 409 conflict.
///
/// `Debug` redacts the session id.
#[derive(Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct ActiveSessionConflict {
    pub session_id: String,
    pub in_call_flags: i32,
    pub last_ping: Option<UnixTimestamp>,
}

impl fmt::Debug for ActiveSessionConflict {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ActiveSessionConflict")
            .field("session_id", &"<redacted>")
            .field("in_call_flags", &self.in_call_flags)
            .field("last_ping", &self.last_ping)
            .finish()
    }
}

/// Outcome of joining a conversation: either the joined conversation or the
/// active-session conflict that requires an explicit force decision.
#[derive(Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct JoinConversationResult {
    pub conversation: Option<Conversation>,
    pub conflict: Option<ActiveSessionConflict>,
}

impl JoinConversationResult {
    pub fn joined(&self) -> bool {
        self.conversation.is_some()
    }

    pub fn has_conflict(&self) -> bool {
        self.conflict.is_some()
    }
}

impl fmt::Debug for JoinConversationResult {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("JoinConversationResult")
            .field("joined", &self.joined())
            .field("has_conflict", &self.has_conflict())
            .field(
                "conversation",
                &self.conversation.as_ref().map(|_| "<redacted>"),
            )
            .field("conflict", &self.conflict)
            .finish()
    }
}

/// One local account returned by Nextcloud's directory. The label is for
/// display only. Conversation creation must use the exact user ID.
#[non_exhaustive]
pub struct UserSuggestion {
    pub id: String,
    pub label: String,
}
