//! Server capability snapshot (`capabilities.spreed` and notify_push).

use std::collections::BTreeSet;
use std::fmt;

/// Typed subset of the Nextcloud Talk capabilities response.
///
/// `Debug` redacts features and every server-provided string (endpoints,
/// folder paths, styles, reactions and signaling keys/names).
#[derive(Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct Capabilities {
    pub features: BTreeSet<String>,
    pub push_websocket_endpoint: Option<String>,
    pub chat: ChatCapabilities,
    pub call: CallCapabilities,
    pub conversations: ConversationCapabilities,
    pub permissions: PermissionCapabilities,
    pub federation: FederationCapabilities,
    pub signaling: SignalingCapabilities,
}

impl fmt::Debug for Capabilities {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Capabilities")
            .field("features", &"<redacted>")
            .field("features_count", &self.features.len())
            .field(
                "push_websocket_endpoint",
                &self.push_websocket_endpoint.as_ref().map(|_| "<redacted>"),
            )
            .field("chat", &self.chat)
            .field("call", &self.call)
            .field("conversations", &self.conversations)
            .field("permissions", &self.permissions)
            .field("federation", &self.federation)
            .field("signaling", &self.signaling)
            .finish()
    }
}

impl Capabilities {
    pub fn supports(&self, feature: &str) -> bool {
        self.features.contains(feature)
    }

    pub fn insert_feature(&mut self, feature: impl Into<String>) {
        self.features.insert(feature.into());
    }
}

#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ChatCapabilities {
    pub max_message_length: Option<i32>,
    /// Older Talk versions do not advertise an attachment policy; true keeps
    /// the reference default.
    pub attachments_allowed: bool,
    pub attachments_folder: String,
    pub attachment_subfolders: bool,
    /// True when an advertised attachment policy field was malformed; uploads
    /// fail closed instead of falling back to Talk.
    pub(crate) attachments_policy_invalid: bool,
    pub has_read_privacy: bool,
    pub has_typing_privacy: bool,
    pub read_privacy: bool,
    pub typing_privacy: bool,
    pub reference_id_enabled: bool,
    pub has_translation_providers: bool,
    pub has_translation_task_providers: bool,
    pub summary_threshold: Option<i32>,
    pub style: String,
    pub matterbridge_enabled: bool,
}

impl fmt::Debug for ChatCapabilities {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ChatCapabilities")
            .field("max_message_length", &self.max_message_length)
            .field("attachments_allowed", &self.attachments_allowed)
            .field("attachments_folder", &"<redacted>")
            .field("attachment_subfolders", &self.attachment_subfolders)
            .field(
                "attachments_policy_invalid",
                &self.attachments_policy_invalid,
            )
            .field("has_read_privacy", &self.has_read_privacy)
            .field("has_typing_privacy", &self.has_typing_privacy)
            .field("read_privacy", &self.read_privacy)
            .field("typing_privacy", &self.typing_privacy)
            .field("reference_id_enabled", &self.reference_id_enabled)
            .field("has_translation_providers", &self.has_translation_providers)
            .field(
                "has_translation_task_providers",
                &self.has_translation_task_providers,
            )
            .field("summary_threshold", &self.summary_threshold)
            .field("style", &"<redacted>")
            .field("matterbridge_enabled", &self.matterbridge_enabled)
            .finish()
    }
}

impl Default for ChatCapabilities {
    fn default() -> Self {
        Self {
            max_message_length: None,
            attachments_allowed: true,
            attachments_folder: String::new(),
            attachment_subfolders: false,
            attachments_policy_invalid: false,
            has_read_privacy: false,
            has_typing_privacy: false,
            read_privacy: false,
            typing_privacy: false,
            reference_id_enabled: false,
            has_translation_providers: false,
            has_translation_task_providers: false,
            summary_threshold: None,
            style: String::new(),
            matterbridge_enabled: false,
        }
    }
}

#[derive(Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct CallCapabilities {
    pub enabled: bool,
    pub breakout_rooms_enabled: bool,
    pub recording_enabled: bool,
    pub recording_consent_required: bool,
    pub recording_consent_mode: i32,
    pub end_to_end_encryption: bool,
    pub sip_enabled: bool,
    pub sip_dialout_enabled: bool,
    pub can_enable_sip: bool,
    pub supported_reactions: Vec<String>,
    pub max_duration_seconds: Option<i32>,
    pub grid_limit: Option<i32>,
    pub grid_limit_enforced: bool,
}

impl fmt::Debug for CallCapabilities {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CallCapabilities")
            .field("enabled", &self.enabled)
            .field("breakout_rooms_enabled", &self.breakout_rooms_enabled)
            .field("recording_enabled", &self.recording_enabled)
            .field(
                "recording_consent_required",
                &self.recording_consent_required,
            )
            .field("sip_enabled", &self.sip_enabled)
            .field("sip_dialout_enabled", &self.sip_dialout_enabled)
            .field("can_enable_sip", &self.can_enable_sip)
            .field("supported_reactions", &"<redacted>")
            .field("supported_reactions_count", &self.supported_reactions.len())
            .field("max_duration_seconds", &self.max_duration_seconds)
            .field("grid_limit", &self.grid_limit)
            .field("grid_limit_enforced", &self.grid_limit_enforced)
            .finish()
    }
}

#[derive(Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct ConversationCapabilities {
    pub can_create: bool,
    pub force_passwords: bool,
    pub description_length: Option<i32>,
    pub list_style: String,
    pub retention_event_days: Option<i32>,
    pub retention_instant_meeting_days: Option<i32>,
    pub retention_phone_days: Option<i32>,
}

impl fmt::Debug for ConversationCapabilities {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ConversationCapabilities")
            .field("can_create", &self.can_create)
            .field("force_passwords", &self.force_passwords)
            .field("description_length", &self.description_length)
            .field("list_style", &"<redacted>")
            .field("retention_event_days", &self.retention_event_days)
            .field(
                "retention_instant_meeting_days",
                &self.retention_instant_meeting_days,
            )
            .field("retention_phone_days", &self.retention_phone_days)
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct PermissionCapabilities {
    pub max_default: Option<i32>,
    pub max_custom: Option<i32>,
    pub default_permissions: Option<i32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct FederationCapabilities {
    pub enabled: bool,
    pub incoming_enabled: bool,
    pub outgoing_enabled: bool,
    pub only_trusted_servers: bool,
}

#[derive(Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct SignalingCapabilities {
    pub mode: String,
    pub multi_room_users: bool,
    pub no_ping: bool,
    pub session_ping_limit: Option<i32>,
    pub hello_v2_token_key: String,
}

impl fmt::Debug for SignalingCapabilities {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SignalingCapabilities")
            .field("mode", &"<redacted>")
            .field("multi_room_users", &self.multi_room_users)
            .field("no_ping", &self.no_ping)
            .field("session_ping_limit", &self.session_ping_limit)
            .field("hello_v2_token_key", &"<redacted>")
            .finish()
    }
}
