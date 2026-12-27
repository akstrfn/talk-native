//! Chat actions for the typed Talk client.

use std::fmt;

use reqwest::Method;
use serde::Serialize;
use serde_json::{Map, Value};

use super::ocs::{encode_json, format_query};
use super::{Client, cursor_header, message_page, validate_identifier};
use crate::error::ApiError;
use crate::model::{MentionSuggestion, Message, MessagePage, MessageReactionActor, UnixTimestamp};
use crate::parse;
use crate::server::percent_encode;

const SEARCH_TERM_MAX_BYTES: usize = 1024;
const REACTION_MAX_BYTES: usize = 256;
const SHARED_PAGE_SIZE: usize = 25;

/// Request parameters for `fetch_message_context`.
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct FetchMessageContext {
    pub limit: u32,
    pub thread_id: Option<String>,
}

impl Default for FetchMessageContext {
    fn default() -> Self {
        Self {
            limit: 50,
            thread_id: None,
        }
    }
}

impl fmt::Debug for FetchMessageContext {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("FetchMessageContext")
            .field("limit", &self.limit)
            .field("thread_id", &"<redacted>")
            .finish()
    }
}

/// Request parameters for `fetch_mention_suggestions`.
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct FetchMentionSuggestions {
    pub search: String,
    pub limit: u32,
    pub include_status: bool,
}

impl Default for FetchMentionSuggestions {
    fn default() -> Self {
        Self {
            search: String::new(),
            limit: 20,
            include_status: false,
        }
    }
}

impl fmt::Debug for FetchMentionSuggestions {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("FetchMentionSuggestions")
            .field("search", &"<redacted>")
            .field("limit", &self.limit)
            .field("include_status", &self.include_status)
            .finish()
    }
}

#[derive(Serialize)]
struct ReminderBody {
    timestamp: UnixTimestamp,
}

#[derive(Serialize)]
struct ReactionBody<'a> {
    reaction: &'a str,
}

#[derive(Serialize)]
struct EditBody<'a> {
    message: &'a str,
}

fn validate_text(
    operation: &'static str,
    label: &'static str,
    value: &str,
    max_bytes: usize,
) -> Result<(), ApiError> {
    if value.is_empty()
        || value.len() > max_bytes
        || value.bytes().any(|byte| byte < 0x20 || byte == 0x7f)
    {
        return Err(ApiError::invalid_request(
            operation,
            format!("{label} is invalid"),
        ));
    }
    Ok(())
}

fn validate_message_id(operation: &'static str, value: &str) -> Result<(), ApiError> {
    if crate::parse_object_id(value).is_none() {
        return Err(ApiError::invalid_request(
            operation,
            "Message id is invalid",
        ));
    }
    Ok(())
}

pub(super) fn chat_path(token: &str, suffix: &str) -> String {
    super::ocs::token_path("v1/chat", token, suffix)
}

fn reaction_path(token: &str, message_id: &str) -> String {
    format!(
        "ocs/v2.php/apps/spreed/api/v1/reaction/{}/{}",
        percent_encode(token),
        percent_encode(message_id)
    )
}

fn reaction_actors(
    operation: &'static str,
    data: Option<Value>,
    reaction: &str,
) -> Result<Vec<MessageReactionActor>, ApiError> {
    match data {
        None => Ok(Vec::new()),
        Some(value) => parse::parse_reaction_actors_data(operation, &value, reaction),
    }
}

fn room_message(
    operation: &'static str,
    data: Option<Value>,
    token: &str,
) -> Result<Map<String, Value>, ApiError> {
    let Some(Value::Object(object)) = data else {
        return Err(ApiError::parse(operation, "Expected message object"));
    };
    if !parse::matches_room(&object, token) {
        return Err(ApiError::parse(
            operation,
            "Message token does not match conversation",
        ));
    }
    Ok(object)
}

impl Client {
    /// Unified Talk message search, strictly filtered to `token`.
    ///
    /// Snippets are returned as lightweight `Message` values and must never be
    /// merged into the timeline. Provider failures are returned to the caller.
    pub async fn search_messages(&self, token: &str, term: &str) -> Result<Vec<Message>, ApiError> {
        let operation = "search_messages";
        parse::validate_conversation_token(operation, token)?;
        validate_text(operation, "Search term", term, SEARCH_TERM_MAX_BYTES)?;
        let auth = self.session_auth(operation)?;
        let mut query = format_query();
        query.insert("conversation".to_owned(), token.to_owned());
        query.insert("limit".to_owned(), "25".to_owned());
        query.insert("term".to_owned(), term.to_owned());
        let (_, data) = self
            .ocs_get_payload(
                operation,
                &auth,
                "ocs/v2.php/search/providers/talk-message/search",
                query,
            )
            .await?;
        let Some(Value::Object(object)) = data else {
            return Err(ApiError::parse(operation, "Expected search results"));
        };
        Ok(parse::parse_search_hits(&object, token))
    }

    /// Fetches the room's shared items (files, media, links, polls, ...).
    pub async fn fetch_shared_items(
        &self,
        token: &str,
        object_type: &str,
    ) -> Result<Vec<Message>, ApiError> {
        Ok(self
            .fetch_shared_page(token, object_type, None)
            .await?
            .messages)
    }

    /// Schedule on the server. A schedule receipt is never a chat history row.
    pub async fn schedule_message(
        &self,
        token: &str,
        message: super::SendMessage,
        send_at: UnixTimestamp,
    ) -> Result<(), ApiError> {
        let operation = "schedule_message";
        parse::validate_conversation_token(operation, token)?;
        if message.text.trim().is_empty() || send_at <= 0 {
            return Err(ApiError::invalid_request(
                operation,
                "Missing message or delivery time",
            ));
        }
        let reply = message
            .reply_to_message_id
            .as_deref()
            .filter(|id| !id.is_empty());
        if let Some(id) = reply {
            validate_message_id(operation, id)?;
        }
        let auth = self.session_auth(operation)?;
        self.ensure_feature(operation, &auth, "scheduled-messages")
            .await?;
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Schedule<'a> {
            message: &'a str,
            send_at: UnixTimestamp,
            #[serde(skip_serializing_if = "Option::is_none")]
            reply_to: Option<&'a str>,
            silent: bool,
        }
        let body = encode_json(
            operation,
            &Schedule {
                message: &message.text,
                send_at,
                reply_to: reply,
                silent: message.silent,
            },
        )?;
        let data = self
            .ocs_write_payload(
                operation,
                &auth,
                Method::POST,
                &chat_path(token, "/schedule"),
                format_query(),
                Some(body),
            )
            .await?;
        if let Some(Value::Object(receipt)) = data
            && parse::matches_room(&receipt, token)
            && receipt
                .get("id")
                .and_then(Value::as_str)
                .and_then(crate::parse_object_id)
                .is_some()
            && receipt.get("actorId").and_then(Value::as_str) == Some(auth.credentials.user_id())
            && receipt.get("sendAt").and_then(Value::as_i64) == Some(send_at)
            && receipt.get("silent").and_then(Value::as_bool) == Some(message.silent)
        {
            return Ok(());
        }
        Err(ApiError::parse(operation, "Unexpected schedule receipt"))
    }

    /// Recent threads for one conversation, or the user's latest subscriptions.
    pub async fn fetch_threads(
        &self,
        room: Option<&str>,
    ) -> Result<Vec<crate::model::Thread>, ApiError> {
        let operation = "fetch_threads";
        let (path, limit) = if let Some(token) = room {
            parse::validate_conversation_token(operation, token)?;
            (chat_path(token, "/threads/recent"), 50)
        } else {
            (
                "ocs/v2.php/apps/spreed/api/v1/chat/subscribed-threads".to_owned(),
                100,
            )
        };
        let auth = self.session_auth(operation)?;
        let mut query = format_query();
        query.insert("limit".into(), limit.to_string());
        let (_, data) = self.ocs_get_payload(operation, &auth, &path, query).await?;
        let rows = data
            .as_ref()
            .and_then(Value::as_array)
            .ok_or_else(|| ApiError::parse(operation, "Expected threads array"))?;
        let mut seen = std::collections::BTreeSet::new();
        Ok(rows
            .iter()
            .filter_map(|row| {
                let item = row.get("thread")?;
                let token = item.get("roomToken")?.as_str()?;
                if !parse::valid_conversation_token(token) || room.is_some_and(|r| r != token) {
                    return None;
                }
                let id = item.get("id")?.as_u64().filter(|id| *id > 0)?;
                let title = item.get("title")?.as_str()?;
                let replies = item.get("numReplies")?.as_u64()?;
                seen.insert((token, id)).then(|| crate::model::Thread {
                    room: token.to_owned(),
                    id,
                    title: title.to_owned(),
                    replies,
                })
            })
            .take(limit)
            .collect())
    }

    /// Recent shares across all categories. The overview has no cursor.
    pub async fn fetch_shared_overview(&self, token: &str) -> Result<MessagePage, ApiError> {
        let operation = "fetch_shared_overview";
        parse::validate_conversation_token(operation, token)?;
        let auth = self.session_auth(operation)?;
        self.ensure_feature(operation, &auth, "rich-object-list-media")
            .await?;
        let mut query = format_query();
        query.insert("limit".into(), "4".into());
        let path = chat_path(token, "/share/overview");
        let (_, data) = self.ocs_get_payload(operation, &auth, &path, query).await?;
        let mut page = MessagePage::default();
        match data {
            Some(Value::Object(groups)) => {
                for rows in groups.into_values() {
                    let (messages, _) = parse::snapshot::shares(operation, Some(rows), token)?;
                    page.messages.extend(messages);
                }
            }
            Some(Value::Array(rows)) if rows.is_empty() => {}
            _ => return Err(ApiError::parse(operation, "Expected shared item groups")),
        }
        Ok(page)
    }

    /// The server cursor can advance even when all visible rows were filtered.
    pub async fn fetch_shared_page(
        &self,
        token: &str,
        object_type: &str,
        before: Option<&str>,
    ) -> Result<MessagePage, ApiError> {
        // Preserve the original public error label for both Shared entry points.
        let operation = "fetch_shared_items";
        parse::validate_conversation_token(operation, token)?;
        validate_text(operation, "Shared item type", object_type, 255)?;
        let auth = self.session_auth(operation)?;
        let mut query = format_query();
        query.insert("limit".to_owned(), SHARED_PAGE_SIZE.to_string());
        query.insert("objectType".to_owned(), object_type.to_owned());
        if let Some(id) = before {
            validate_message_id(operation, id)?;
            query.insert("lastKnownMessageId".to_owned(), id.to_owned());
        }
        let path = chat_path(token, "/share");
        let (headers, data) = self.ocs_get_payload(operation, &auth, &path, query).await?;
        let (messages, received) = parse::snapshot::shares(operation, data, token)?;
        // Prefer the server offset, including on filtered pages. If the
        // header was omitted, a full page still gives us a safe upper bound.
        let last_given_message_id = cursor_header(operation, &headers, "x-chat-last-given")?
            .or_else(|| {
                if received < SHARED_PAGE_SIZE || headers.contains_key("x-chat-last-given") {
                    return None;
                }
                messages
                    .iter()
                    .filter_map(|m| crate::parse_object_id(&m.id))
                    .min()
                    .map(|id| id.to_string())
            })
            .filter(|id| {
                crate::parse_object_id(id).is_some()
                    && before.is_none_or(|old| (id.len(), id.as_str()) < (old.len(), old))
            });
        Ok(MessagePage {
            messages,
            last_given_message_id,
            ..Default::default()
        })
    }

    /// Sets (`timestamp > 0`) or removes (`timestamp == 0`) a message reminder.
    pub async fn set_message_reminder(
        &self,
        token: &str,
        message_id: &str,
        timestamp: UnixTimestamp,
    ) -> Result<(), ApiError> {
        let operation = "set_message_reminder";
        parse::validate_conversation_token(operation, token)?;
        validate_message_id(operation, message_id)?;
        if timestamp < 0 {
            return Err(ApiError::invalid_request(
                operation,
                "Invalid conversation, message or reminder time",
            ));
        }
        let auth = self.session_auth(operation)?;
        let suffix = format!("/{}/reminder", percent_encode(message_id));
        let path = chat_path(token, &suffix);
        let (method, body) = if timestamp == 0 {
            (Method::DELETE, None)
        } else {
            (
                Method::POST,
                Some(encode_json(operation, &ReminderBody { timestamp })?),
            )
        };
        self.ocs_void(operation, &auth, method, &path, body, false)
            .await
    }

    /// Fetches the context window around one message, optionally scoped to a thread.
    pub async fn fetch_message_context(
        &self,
        token: &str,
        message_id: &str,
        request: FetchMessageContext,
    ) -> Result<MessagePage, ApiError> {
        let operation = "fetch_message_context";
        parse::validate_conversation_token(operation, token)?;
        validate_message_id(operation, message_id)?;
        let thread_id = request
            .thread_id
            .as_deref()
            .filter(|value| !value.is_empty());
        if let Some(thread_id) = thread_id {
            validate_identifier(operation, "Thread id", thread_id)?;
        }
        let auth = self.session_auth(operation)?;
        let mut query = format_query();
        query.insert("limit".to_owned(), request.limit.max(1).to_string());
        if let Some(thread_id) = thread_id {
            query.insert("threadId".to_owned(), thread_id.to_owned());
        }
        let suffix = format!("/{}/context", percent_encode(message_id));
        let path = chat_path(token, &suffix);
        let (headers, messages) = self
            .ocs_execute(operation, &auth, Method::GET, &path, query, None)
            .await?
            .into_messages(operation, token)?;
        message_page(operation, &headers, messages.unwrap_or_default())
    }

    /// Room-scoped mention autocomplete suggestions.
    pub async fn fetch_mention_suggestions(
        &self,
        token: &str,
        request: FetchMentionSuggestions,
    ) -> Result<Vec<MentionSuggestion>, ApiError> {
        let operation = "fetch_mention_suggestions";
        parse::validate_conversation_token(operation, token)?;
        validate_text(
            operation,
            "Search term",
            &request.search,
            SEARCH_TERM_MAX_BYTES,
        )?;
        let auth = self.session_auth(operation)?;
        let mut query = format_query();
        query.insert(
            "includeStatus".to_owned(),
            if request.include_status { "1" } else { "0" }.to_owned(),
        );
        query.insert("limit".to_owned(), request.limit.max(1).to_string());
        query.insert("search".to_owned(), request.search);
        let path = chat_path(token, "/mentions");
        let (_, data) = self.ocs_get_payload(operation, &auth, &path, query).await?;
        match data {
            None => Ok(Vec::new()),
            Some(value) => parse::parse_mention_suggestions_data(operation, &value),
        }
    }

    /// Fetches reaction actors for one message; `reaction` optionally selects one bucket.
    pub async fn fetch_reactions(
        &self,
        token: &str,
        message_id: &str,
        reaction: Option<&str>,
    ) -> Result<Vec<MessageReactionActor>, ApiError> {
        let operation = "fetch_reactions";
        parse::validate_conversation_token(operation, token)?;
        validate_message_id(operation, message_id)?;
        let reaction = reaction.filter(|value| !value.is_empty());
        if let Some(reaction) = reaction {
            validate_text(operation, "Reaction", reaction, REACTION_MAX_BYTES)?;
        }
        let auth = self.session_auth(operation)?;
        let mut query = format_query();
        if let Some(reaction) = reaction {
            query.insert("reaction".to_owned(), reaction.to_owned());
        }
        let path = reaction_path(token, message_id);
        let (_, data) = self.ocs_get_payload(operation, &auth, &path, query).await?;
        reaction_actors(operation, data, reaction.unwrap_or(""))
    }

    /// Adds a reaction and returns the actors in the requested emoji bucket.
    pub async fn add_reaction(
        &self,
        token: &str,
        message_id: &str,
        reaction: &str,
    ) -> Result<Vec<MessageReactionActor>, ApiError> {
        let operation = "add_reaction";
        parse::validate_conversation_token(operation, token)?;
        validate_message_id(operation, message_id)?;
        validate_text(operation, "Reaction", reaction, REACTION_MAX_BYTES)?;
        let auth = self.session_auth(operation)?;
        let body = encode_json(operation, &ReactionBody { reaction })?;
        let path = reaction_path(token, message_id);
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
        reaction_actors(operation, data, reaction)
    }

    /// Removes a reaction and returns the remaining actors in that emoji bucket.
    pub async fn remove_reaction(
        &self,
        token: &str,
        message_id: &str,
        reaction: &str,
    ) -> Result<Vec<MessageReactionActor>, ApiError> {
        let operation = "remove_reaction";
        parse::validate_conversation_token(operation, token)?;
        validate_message_id(operation, message_id)?;
        validate_text(operation, "Reaction", reaction, REACTION_MAX_BYTES)?;
        let auth = self.session_auth(operation)?;
        let mut query = format_query();
        query.insert("reaction".to_owned(), reaction.to_owned());
        let path = reaction_path(token, message_id);
        let data = self
            .ocs_write_payload(operation, &auth, Method::DELETE, &path, query, None)
            .await?;
        reaction_actors(operation, data, reaction)
    }

    /// Edits a message via PUT, unwrapping Talk's edit event and validating the target id.
    pub async fn edit_message(
        &self,
        token: &str,
        message_id: &str,
        text: &str,
    ) -> Result<Message, ApiError> {
        let operation = "edit_message";
        parse::validate_conversation_token(operation, token)?;
        validate_message_id(operation, message_id)?;
        if text.is_empty() {
            return Err(ApiError::invalid_request(
                operation,
                "Conversation token, message id, and text are required",
            ));
        }
        let auth = self.session_auth(operation)?;
        let body = encode_json(operation, &EditBody { message: text })?;
        let suffix = format!("/{}", percent_encode(message_id));
        let path = chat_path(token, &suffix);
        let data = self
            .ocs_write_payload(
                operation,
                &auth,
                Method::PUT,
                &path,
                format_query(),
                Some(body),
            )
            .await?;
        let object = room_message(operation, data, token)?;
        let row = if parse::string_value_keys(&object, &["systemMessage"]) == "message_edited" {
            object
                .get("parent")
                .and_then(Value::as_object)
                .ok_or_else(|| ApiError::parse(operation, "Missing edited parent"))?
        } else {
            &object
        };
        if !parse::matches_room(row, token) {
            return Err(ApiError::parse(
                operation,
                "Message token does not match conversation",
            ));
        }
        let edited = parse::parse_message(row, token);
        if edited.id != message_id {
            return Err(ApiError::parse(operation, "Unexpected edited message id"));
        }
        Ok(edited)
    }

    /// Deletes a message via DELETE and returns Talk's delete event row.
    pub async fn delete_message(&self, token: &str, message_id: &str) -> Result<Message, ApiError> {
        let operation = "delete_message";
        parse::validate_conversation_token(operation, token)?;
        validate_message_id(operation, message_id)?;
        let auth = self.session_auth(operation)?;
        let suffix = format!("/{}", percent_encode(message_id));
        let path = chat_path(token, &suffix);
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
        let message = parse::parse_message(&room_message(operation, data, token)?, token);
        // The event has its own ID. Its parent identifies the deleted row.
        // Some responses return the tombstone itself instead.
        let matches = if message.system_message_type == "message_deleted" {
            message
                .parent
                .as_ref()
                .is_some_and(|parent| parent.id == message_id)
        } else {
            message.deleted && message.id == message_id
        };
        if !matches {
            return Err(ApiError::parse(operation, "Unexpected deleted message"));
        }
        Ok(message)
    }

    /// Marks the conversation unread (DELETE, gated by `chat-unread`; 404 is success).
    pub async fn mark_conversation_unread(&self, token: &str) -> Result<(), ApiError> {
        let operation = "mark_conversation_unread";
        parse::validate_conversation_token(operation, token)?;
        let auth = self.session_auth(operation)?;
        self.ensure_feature(operation, &auth, "chat-unread").await?;
        let path = chat_path(token, "/read");
        self.ocs_void(operation, &auth, Method::DELETE, &path, None, true)
            .await
    }

    /// Sets or clears the favourite flag (gated by `favorites`).
    pub async fn set_favorite(&self, token: &str, favorite: bool) -> Result<(), ApiError> {
        let operation = "set_favorite";
        parse::validate_conversation_token(operation, token)?;
        let auth = self.session_auth(operation)?;
        self.ensure_feature(operation, &auth, "favorites").await?;
        let path = super::rooms::room_path(token, "/favorite");
        // Both POST and DELETE use an empty JSON object.
        self.ocs_void(
            operation,
            &auth,
            if favorite {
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

    /// Safe conversation web URL within the validated installation base path.
    ///
    /// Returns `None` without an active session or for an invalid/empty token.
    pub fn conversation_url(&self, token: &str) -> Option<String> {
        if !self.has_session()
            || parse::validate_conversation_token("conversation_url", token).is_err()
        {
            return None;
        }
        Some(format!(
            "{}/index.php/call/{}",
            self.inner.installation.as_str(),
            percent_encode(token)
        ))
    }
}
