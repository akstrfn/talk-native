//! Typed asynchronous client foundation for Nextcloud Talk.
//!
//! The crate is UI-, storage- and runtime-agnostic: callers bring their Tokio
//! runtime, keep their own session owner and choose when to drop in-flight
//! futures to cancel them. A [`Client`] is bound to one validated
//! [`Installation`] (scheme, host, effective port and base path); authenticated
//! requests are only sent to URLs inside that installation, redirects are never
//! followed, retries are disabled, ambient proxies are ignored and response
//! bodies are size-checked before JSON decoding.
//!
//! This crate covers Login Flow v2, capabilities, conversation snapshots,
//! room administration, participants and membership, v1 chat
//! history/incremental polling, send/edit/delete with replies, reactions,
//! reminders, search/shared items, message context, mentions, read markers,
//! polls and breakout rooms, conversation avatars, attachment DAV upload and
//! sharing, bounded raster file previews, inert signaling settings,
//! conversation URLs and strict bounded wire parsing. Push and the remaining
//! endpoints are intentionally deferred.

#![forbid(unsafe_code)]

pub mod auth;
pub mod capabilities;
pub mod client;
pub mod credentials;
pub mod error;
pub mod model;
mod parse;
pub mod server;

pub use auth::{AccountSession, LoginPollResult, LoginStart};
pub use capabilities::{
    CallCapabilities, Capabilities, ChatCapabilities, ConversationCapabilities,
    FederationCapabilities, PermissionCapabilities, SignalingCapabilities,
};
pub use client::{
    AddParticipant, ChatWrite, Client, ClientOptions, ConfigureBreakoutRooms, CreateConversation,
    CreatePoll, EmojiAvatar, FetchConversations, FetchMentionSuggestions, FetchMessageContext,
    FetchMessages, FetchParticipants, JoinConversation, MAX_ATTACHMENT_BYTES, MAX_AVATAR_BYTES,
    MAX_CAPABILITIES_RESPONSE_BYTES, MAX_CONVERSATIONS_RESPONSE_BYTES, MAX_JSON_RESPONSE_BYTES,
    MAX_LOGIN_RESPONSE_BYTES, MAX_PREVIEW_RESPONSE_BYTES, MAX_SIGNALING_RESPONSE_BYTES,
    MAX_WRITE_RESPONSE_BYTES, PushEvent, PushOrigin, SendAttachmentError, SendMessage,
    SignalingHelloAuthParameter, SignalingSettings, SignalingTurnServer,
    UpdateAllAttendeePermissions, UpdateAttendeePermissions, UpdateBreakoutRoomAttendees,
    UpdateDraftPoll, UploadAvatar, VotePoll,
};
pub use credentials::Credentials;
pub use error::{ApiError, ErrorCategory};
pub use model::{
    ActiveSessionConflict, AddParticipantResult, Conversation, ConversationList,
    JoinConversationResult, MentionSuggestion, Message, MessagePage, MessageParameter,
    MessageReactionActor, MessageReference, NotificationLevel, Participant, Poll, PollVoteDetail,
    UnixTimestamp, UserSuggestion,
};
pub use parse::{is_common_read_position, parse_object_id, valid_attachment_segment};
pub use server::Installation;
