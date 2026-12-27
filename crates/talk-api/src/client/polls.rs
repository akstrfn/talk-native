//! Poll operations for the typed Talk client.

use std::fmt;

use reqwest::Method;
use serde::Serialize;
use serde_json::Value;

use super::Client;
use super::ocs::{encode_json, format_query};
use crate::error::ApiError;
use crate::model::Poll;
use crate::parse;
use crate::server::percent_encode;

/// Request parameters for `create_poll`.
///
/// `Debug` redacts the question, option text and thread id.
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct CreatePoll {
    pub question: String,
    pub options: Vec<String>,
    pub result_mode: i32,
    pub max_votes: i32,
    pub draft: bool,
    pub thread_id: String,
}

impl Default for CreatePoll {
    fn default() -> Self {
        Self {
            question: String::new(),
            options: Vec::new(),
            result_mode: 0,
            max_votes: 1,
            draft: false,
            thread_id: String::new(),
        }
    }
}

impl fmt::Debug for CreatePoll {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CreatePoll")
            .field("question", &"<redacted>")
            .field("options", &"<redacted>")
            .field("result_mode", &self.result_mode)
            .field("max_votes", &self.max_votes)
            .field("draft", &self.draft)
            .field("thread_id", &"<redacted>")
            .finish()
    }
}

/// Request parameters for `update_draft_poll`.
///
/// `Debug` redacts the question and option text.
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct UpdateDraftPoll {
    pub question: String,
    pub options: Vec<String>,
    pub result_mode: i32,
    pub max_votes: i32,
}

impl Default for UpdateDraftPoll {
    fn default() -> Self {
        Self {
            question: String::new(),
            options: Vec::new(),
            result_mode: 0,
            max_votes: 1,
        }
    }
}

impl fmt::Debug for UpdateDraftPoll {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("UpdateDraftPoll")
            .field("question", &"<redacted>")
            .field("options", &"<redacted>")
            .field("result_mode", &self.result_mode)
            .field("max_votes", &self.max_votes)
            .finish()
    }
}

/// Request parameters for `vote_poll`. An empty `option_ids` list withdraws.
///
/// `Debug` redacts the ballot choice list.
#[derive(Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct VotePoll {
    pub option_ids: Vec<i32>,
}

impl fmt::Debug for VotePoll {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("VotePoll")
            .field("option_ids", &"<redacted>")
            .finish()
    }
}

#[derive(Serialize)]
struct CreatePollBody<'a> {
    question: &'a str,
    options: &'a [String],
    #[serde(rename = "resultMode")]
    result_mode: i32,
    #[serde(rename = "maxVotes")]
    max_votes: i32,
    #[serde(skip_serializing_if = "Option::is_none")]
    draft: Option<bool>,
    #[serde(rename = "threadId", skip_serializing_if = "Option::is_none")]
    thread_id: Option<&'a str>,
}

#[derive(Serialize)]
struct UpdateDraftPollBody<'a> {
    question: &'a str,
    options: &'a [String],
    #[serde(rename = "resultMode")]
    result_mode: i32,
    #[serde(rename = "maxVotes")]
    max_votes: i32,
}

#[derive(Serialize)]
struct VotePollBody<'a> {
    #[serde(rename = "optionIds")]
    option_ids: &'a [i32],
}

fn poll_path(token: &str, suffix: &str) -> String {
    super::ocs::token_path("v1/poll", token, suffix)
}

fn poll_from_data(
    operation: &'static str,
    data: Option<Value>,
    token: &str,
    expected_poll_id: Option<&str>,
) -> Result<Poll, ApiError> {
    let Some(Value::Object(object)) = data else {
        return Err(ApiError::parse(operation, "Expected poll object"));
    };
    parse::parse_poll_response(operation, &object, token, expected_poll_id)
}

impl Client {
    /// Creates a poll in a conversation.
    ///
    /// A true `draft` adds `"draft":true`; otherwise the field is omitted.
    /// A nonempty `thread_id` is sent as `"threadId"`.
    pub async fn create_poll(&self, token: &str, request: CreatePoll) -> Result<Poll, ApiError> {
        let operation = "create_poll";
        parse::validate_conversation_token(operation, token)?;
        if request.question.is_empty() || request.options.is_empty() {
            return Err(ApiError::invalid_request(
                operation,
                "Conversation token, question, and options are required",
            ));
        }
        let auth = self.session_auth(operation)?;
        let body = encode_json(
            operation,
            &CreatePollBody {
                question: &request.question,
                options: &request.options,
                result_mode: request.result_mode,
                max_votes: request.max_votes,
                draft: request.draft.then_some(true),
                thread_id: (!request.thread_id.is_empty()).then_some(request.thread_id.as_str()),
            },
        )?;
        let path = poll_path(token, "");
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
        poll_from_data(operation, data, token, None)
    }

    /// Updates a draft poll, gated by `edit-draft-poll`.
    pub async fn update_draft_poll(
        &self,
        token: &str,
        poll_id: &str,
        request: UpdateDraftPoll,
    ) -> Result<Poll, ApiError> {
        let operation = "update_draft_poll";
        parse::validate_conversation_token(operation, token)?;
        parse::validate_path_segment(operation, "Poll id", poll_id)?;
        if request.question.is_empty() || request.options.is_empty() {
            return Err(ApiError::invalid_request(
                operation,
                "Conversation token, poll id, question, and options are required",
            ));
        }
        let auth = self.session_auth(operation)?;
        self.ensure_feature(operation, &auth, "edit-draft-poll")
            .await?;
        let body = encode_json(
            operation,
            &UpdateDraftPollBody {
                question: &request.question,
                options: &request.options,
                result_mode: request.result_mode,
                max_votes: request.max_votes,
            },
        )?;
        let suffix = format!("/draft/{}", percent_encode(poll_id));
        let path = poll_path(token, &suffix);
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
        poll_from_data(operation, data, token, Some(poll_id))
    }

    /// Lists a conversation's draft polls, gated by `talk-polls-drafts`.
    pub async fn fetch_poll_drafts(&self, token: &str) -> Result<Vec<Poll>, ApiError> {
        let operation = "fetch_poll_drafts";
        parse::validate_conversation_token(operation, token)?;
        let auth = self.session_auth(operation)?;
        self.ensure_feature(operation, &auth, "talk-polls-drafts")
            .await?;
        let path = poll_path(token, "/drafts");
        let (_, data) = self
            .ocs_get_payload(operation, &auth, &path, format_query())
            .await?;
        poll_list_from_data(operation, data, token)
    }

    /// Fetches one poll and requires the response to match room and poll id.
    pub async fn fetch_poll(&self, token: &str, poll_id: &str) -> Result<Poll, ApiError> {
        let operation = "fetch_poll";
        parse::validate_conversation_token(operation, token)?;
        parse::validate_path_segment(operation, "Poll id", poll_id)?;
        let auth = self.session_auth(operation)?;
        let suffix = format!("/{}", percent_encode(poll_id));
        let path = poll_path(token, &suffix);
        let (_, data) = self
            .ocs_get_payload(operation, &auth, &path, format_query())
            .await?;
        poll_from_data(operation, data, token, Some(poll_id))
    }

    /// Submits or withdraws (`option_ids` empty) a poll vote.
    pub async fn vote_poll(
        &self,
        token: &str,
        poll_id: &str,
        request: VotePoll,
    ) -> Result<Poll, ApiError> {
        let operation = "vote_poll";
        parse::validate_conversation_token(operation, token)?;
        parse::validate_path_segment(operation, "Poll id", poll_id)?;
        let auth = self.session_auth(operation)?;
        let body = encode_json(
            operation,
            &VotePollBody {
                option_ids: &request.option_ids,
            },
        )?;
        let suffix = format!("/{}", percent_encode(poll_id));
        let path = poll_path(token, &suffix);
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
        poll_from_data(operation, data, token, Some(poll_id))
    }

    /// Closes a poll.
    pub async fn close_poll(&self, token: &str, poll_id: &str) -> Result<Poll, ApiError> {
        let operation = "close_poll";
        parse::validate_conversation_token(operation, token)?;
        parse::validate_path_segment(operation, "Poll id", poll_id)?;
        let auth = self.session_auth(operation)?;
        let suffix = format!("/{}", percent_encode(poll_id));
        let path = poll_path(token, &suffix);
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
        poll_from_data(operation, data, token, Some(poll_id))
    }
}

fn poll_list_from_data(
    operation: &'static str,
    data: Option<Value>,
    token: &str,
) -> Result<Vec<Poll>, ApiError> {
    let Some(value) = data else {
        return Ok(Vec::new());
    };
    parse::parse_polls_data(operation, &value, token)
}
