//! Async Talk HTTP client bound to one validated installation.

mod attachments;
mod avatars;
mod breakouts;
pub mod calls;
mod chat;
mod ocs;
mod polls;
mod preview;
mod push;
pub use push::{PushEvent, PushOrigin};
mod rooms;
mod signaling;
mod video;
#[cfg(windows)]
mod windows;
pub use video::MAX_VIDEO_BYTES;
#[cfg(windows)]
pub use windows::require_explicit_windows_roots;

pub use attachments::{MAX_ATTACHMENT_BYTES, SendAttachmentError};
pub use avatars::{EmojiAvatar, MAX_AVATAR_BYTES, UploadAvatar};
pub use breakouts::{ConfigureBreakoutRooms, UpdateBreakoutRoomAttendees};
pub use chat::{FetchMentionSuggestions, FetchMessageContext};
pub use polls::{CreatePoll, UpdateDraftPoll, VotePoll};
pub use preview::MAX_PREVIEW_RESPONSE_BYTES;
pub use rooms::{
    AddParticipant, CreateConversation, FetchParticipants, JoinConversation,
    UpdateAllAttendeePermissions, UpdateAttendeePermissions,
};
pub use signaling::{
    MAX_SIGNALING_RESPONSE_BYTES, SignalingHelloAuthParameter, SignalingSettings,
    SignalingTurnServer,
};

use std::collections::BTreeMap;
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use reqwest::Method;
use reqwest::header::{HeaderMap, HeaderValue};
use serde::Serialize;
use serde_json::{Map, Value};
use url::Url;

use crate::auth::{AccountSession, LoginPollResult, LoginStart};
use crate::capabilities::Capabilities;
use crate::credentials::Credentials;
use crate::error::{ApiError, ErrorCategory};
use crate::model::{Conversation, ConversationList, Message, MessagePage, UnixTimestamp};
use crate::parse;
use crate::server::Installation;

/// Upper bound on ordinary JSON responses (history pages are the largest).
pub const MAX_JSON_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
/// Upper bound on conversation snapshots.
pub const MAX_CONVERSATIONS_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
/// Upper bound on capabilities responses.
pub const MAX_CAPABILITIES_RESPONSE_BYTES: usize = 1024 * 1024;
/// Upper bound on Login Flow v2 responses.
pub const MAX_LOGIN_RESPONSE_BYTES: usize = 256 * 1024;
/// Upper bound on send/read-marker responses.
pub const MAX_WRITE_RESPONSE_BYTES: usize = 512 * 1024;

const LONG_POLL_MARGIN_SECS: u64 = 15;
const MAX_LONG_POLL_HOLD_SECS: u64 = 300;
const LONG_POLL_READ_CAP_SECS: u64 = 285;
const ACCEPT_JSON: (&str, &str) = ("accept", "application/json");
const JSON_TYPE: (&str, &str) = ("content-type", "application/json");
const OCS: (&str, &str) = ("ocs-apirequest", "true");
const USER_AGENT: (&str, &str) = ("user-agent", "talk-api/0.1");

/// Client runtime options. `Debug` is safe: no endpoint or credential lives here.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ClientOptions {
    /// Budget for ordinary requests, also the connect/read base for long polls.
    pub request_timeout: Duration,
    /// TCP/TLS connect budget.
    pub connect_timeout: Duration,
}

impl Default for ClientOptions {
    fn default() -> Self {
        Self {
            request_timeout: Duration::from_secs(30),
            connect_timeout: Duration::from_secs(15),
        }
    }
}

/// Request parameters for `fetch_conversations`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct FetchConversations {
    pub modified_since: Option<UnixTimestamp>,
    pub include_status: bool,
    pub no_status_update: bool,
    pub include_last_message: bool,
}

impl Default for FetchConversations {
    fn default() -> Self {
        Self {
            modified_since: None,
            include_status: false,
            no_status_update: false,
            include_last_message: true,
        }
    }
}

/// Request parameters for `fetch_message_page` / long polling.
///
/// `Debug` includes flags and counts only and redacts all supplied identifiers.
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct FetchMessages {
    /// Preferred cursor name; when empty, `since_message_id` is used.
    pub last_known_message_id: Option<String>,
    /// Legacy alias for `last_known_message_id`.
    pub since_message_id: Option<String>,
    pub limit: u32,
    pub last_common_read_message_id: Option<String>,
    pub look_into_future: bool,
    pub timeout_seconds: Option<u32>,
    pub set_read_marker: bool,
    pub include_last_known: bool,
    pub no_status_update: bool,
    pub mark_notifications_as_read: bool,
    pub thread_id: Option<String>,
}

impl fmt::Debug for FetchMessages {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("FetchMessages")
            .field("limit", &self.limit)
            .field("look_into_future", &self.look_into_future)
            .field("timeout_seconds", &self.timeout_seconds)
            .field("set_read_marker", &self.set_read_marker)
            .field("include_last_known", &self.include_last_known)
            .field("no_status_update", &self.no_status_update)
            .field(
                "mark_notifications_as_read",
                &self.mark_notifications_as_read,
            )
            .field(
                "has_last_known_message_id",
                &self.last_known_message_id.is_some(),
            )
            .field("has_since_message_id", &self.since_message_id.is_some())
            .field(
                "has_last_common_read_message_id",
                &self.last_common_read_message_id.is_some(),
            )
            .field("has_thread_id", &self.thread_id.is_some())
            .finish()
    }
}

impl Default for FetchMessages {
    fn default() -> Self {
        Self {
            last_known_message_id: None,
            since_message_id: None,
            limit: 100,
            last_common_read_message_id: None,
            look_into_future: false,
            timeout_seconds: None,
            set_read_marker: false,
            include_last_known: false,
            no_status_update: false,
            mark_notifications_as_read: false,
            thread_id: None,
        }
    }
}

/// A successful chat write and the server's optional shared read position.
/// The write itself never implies that another participant read a message.
#[derive(Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct ChatWrite<T> {
    pub value: T,
    pub last_common_read_message_id: Option<String>,
}

impl<T> ChatWrite<T> {
    fn from_response(operation: &'static str, headers: &HeaderMap, value: T) -> Self {
        // A bad optional header must never turn a completed POST into a failed
        // write that the user might repeat.
        let last_common_read_message_id =
            cursor_header(operation, headers, "x-chat-last-common-read")
                .ok()
                .flatten()
                .filter(|id| crate::is_common_read_position(id));
        Self {
            value,
            last_common_read_message_id,
        }
    }
}

impl<T> fmt::Debug for ChatWrite<T> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ChatWrite")
            .field("has_receipt", &self.last_common_read_message_id.is_some())
            .finish_non_exhaustive()
    }
}

/// Request parameters for sending one chat message.
///
/// `Debug` redacts message text and identifiers.
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct SendMessage {
    pub text: String,
    pub actor_display_name: Option<String>,
    pub reference_id: Option<String>,
    pub reply_to_message_id: Option<String>,
    pub silent: bool,
}

impl SendMessage {
    pub fn new(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            actor_display_name: None,
            reference_id: None,
            reply_to_message_id: None,
            silent: false,
        }
    }

    pub fn reply_to(mut self, message_id: impl Into<String>) -> Self {
        self.reply_to_message_id = Some(message_id.into());
        self
    }

    pub fn reference_id(mut self, reference_id: impl Into<String>) -> Self {
        self.reference_id = Some(reference_id.into());
        self
    }

    pub fn actor_display_name(mut self, display_name: impl Into<String>) -> Self {
        self.actor_display_name = Some(display_name.into());
        self
    }

    pub fn silent(mut self, silent: bool) -> Self {
        self.silent = silent;
        self
    }
}

impl Default for SendMessage {
    fn default() -> Self {
        Self::new(String::new())
    }
}

impl fmt::Debug for SendMessage {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SendMessage")
            .field("text", &"<redacted>")
            .field("actor_display_name", &"<redacted>")
            .field("reference_id", &"<redacted>")
            .field("reply_to_message_id", &"<redacted>")
            .field("silent", &self.silent)
            .finish()
    }
}

struct SessionAuth {
    credentials: Arc<AccountSession>,
    generation: u64,
}

struct Inner {
    installation: Installation,
    options: ClientOptions,
    http: reqwest::Client,
    #[cfg(windows)]
    tls: Option<native_tls::TlsConnector>,
    call_cookies: Option<calls::Cookies>,
    state: Mutex<State>,
}

struct State {
    session: Option<Arc<AccountSession>>,
    push: Option<push::Control>,
    generation: u64,
    capabilities: Capabilities,
    capabilities_loaded: bool,
    capabilities_epoch: u64,
}

struct RawResponse {
    status: u16,
    headers: HeaderMap,
    body: Vec<u8>,
    replay_safe: bool,
}

impl RawResponse {
    /// Release the response buffer before mapping the JSON into domain rows.
    fn into_ocs(self, operation: &'static str) -> Result<(HeaderMap, Option<Value>), ApiError> {
        require_success(operation, &self)?;
        let payload = parse::extract_ocs_payload(operation, self.status, &self.body)?;
        Ok((self.headers, payload.data))
    }

    fn into_messages(
        self,
        operation: &'static str,
        token: &str,
    ) -> Result<(HeaderMap, Option<Vec<Message>>), ApiError> {
        require_success(operation, &self)?;
        let messages = parse::snapshot::messages(operation, self.status, &self.body, token)?;
        Ok((self.headers, messages))
    }

    fn into_conversation(
        self,
        operation: &'static str,
        token: &str,
    ) -> Result<Conversation, ApiError> {
        let (_, data) = self.into_ocs(operation)?;
        let Some(Value::Object(object)) = data else {
            return Err(ApiError::parse(operation, "Expected conversation object"));
        };
        let conversation = parse::parse_conversation(operation, &object)?;
        if conversation.token != token {
            return Err(ApiError::parse(
                operation,
                "Conversation token does not match request",
            ));
        }
        Ok(conversation)
    }
}

struct ApiRequest<'a> {
    method: Method,
    url: Url,
    headers: &'a [(&'static str, &'a str)],
    body: Option<Bytes>,
    max_body: usize,
    timeout: Duration,
    auth: Option<&'a SessionAuth>,
    /// Narrow opt-in for `joinConversation`'s 409 conflict payload only. Every
    /// other error (and 304) response body stays unread and unchecked.
    read_conflict_body: bool,
}

impl<'a> ApiRequest<'a> {
    fn login(method: Method, url: Url, max_body: usize, timeout: Duration) -> Self {
        Self {
            method,
            url,
            headers: &[ACCEPT_JSON, JSON_TYPE, USER_AGENT],
            body: None,
            max_body,
            timeout,
            auth: None,
            read_conflict_body: false,
        }
    }

    fn authenticated(
        auth: &'a SessionAuth,
        method: Method,
        url: Url,
        max_body: usize,
        timeout: Duration,
    ) -> Self {
        Self {
            headers: &[ACCEPT_JSON, JSON_TYPE, OCS, USER_AGENT],
            auth: Some(auth),
            ..Self::login(method, url, max_body, timeout)
        }
    }

    fn with_body(mut self, body: impl Into<Bytes>) -> Self {
        self.body = Some(body.into());
        self
    }

    fn with_conflict_body(mut self) -> Self {
        self.read_conflict_body = true;
        self
    }
}

/// Typed asynchronous Nextcloud Talk API client.
///
/// Cloning a client shares its session/capabilities state and HTTP pool. Each
/// future owns its request state; dropping a future cancels the in-flight
/// request (including a held long poll).
#[derive(Clone)]
pub struct Client {
    inner: Arc<Inner>,
}

impl fmt::Debug for Client {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Client")
            .field("installation", &"<redacted>")
            .field("session_configured", &self.has_session())
            .finish()
    }
}

impl Client {
    /// Builds a client for a validated installation with default options.
    pub fn new(installation: Installation) -> Result<Self, ApiError> {
        Self::with_options(installation, ClientOptions::default())
    }

    fn websocket_connector(&self) -> Option<tokio_tungstenite::Connector> {
        #[cfg(windows)]
        if let Some(tls) = &self.inner.tls {
            return Some(tokio_tungstenite::Connector::NativeTls(tls.clone()));
        }
        None
    }

    /// Convenience: validates the server URL and builds a client with defaults.
    pub fn for_server(server_url: &str) -> Result<Self, ApiError> {
        Self::new(Installation::parse(server_url)?)
    }

    /// Builds a client with explicit timeouts.
    pub fn with_options(
        installation: Installation,
        options: ClientOptions,
    ) -> Result<Self, ApiError> {
        let http = reqwest::Client::builder();
        #[cfg(windows)]
        let tls = windows::connector()?;
        #[cfg(windows)]
        let http = match &tls {
            Some(connector) => http.tls_backend_preconfigured(connector.clone()),
            None => http,
        };
        let http = http
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .no_proxy()
            .connect_timeout(options.connect_timeout)
            .build()
            .map_err(|_| ApiError::transport_unavailable("client_build"))?;
        Ok(Self {
            inner: Arc::new(Inner {
                installation,
                options,
                http,
                #[cfg(windows)]
                tls,
                call_cookies: None,
                state: Mutex::new(State {
                    session: None,
                    push: None,
                    generation: 0,
                    capabilities: Capabilities::default(),
                    capabilities_loaded: false,
                    capabilities_epoch: 0,
                }),
            }),
        })
    }

    pub fn installation(&self) -> &Installation {
        &self.inner.installation
    }

    pub fn has_session(&self) -> bool {
        self.lock_state().session.is_some()
    }

    /// Snapshot with current capabilities. Contains credentials, never log it.
    pub fn session(&self) -> Option<AccountSession> {
        let state = self.lock_state();
        Some(
            state
                .session
                .as_deref()?
                .clone()
                .with_capabilities(state.capabilities.clone()),
        )
    }

    /// Installs an authenticated session. The session server URL must match
    /// this client's installation origin and base path.
    pub fn set_session(&self, mut session: AccountSession) -> Result<(), ApiError> {
        let operation = "set_session";
        let capabilities = session.take_capabilities();
        self.inner
            .installation
            .validate_session_server(operation, session.server_url())?;
        if !session.credentials().validate() {
            return Err(ApiError::invalid_request(
                operation,
                "Active session credentials are incomplete or invalid",
            ));
        }
        let loaded = capabilities_looks_loaded(&capabilities);
        let mut state = self.lock_state();
        state.generation = state.generation.wrapping_add(1);
        state.capabilities_epoch = state.capabilities_epoch.wrapping_add(1);
        push::cancel(&mut state);
        state.session = Some(Arc::new(session));
        state.capabilities = capabilities;
        state.capabilities_loaded = loaded;
        Ok(())
    }

    /// Removes the session and retires its generation.
    pub fn clear_session(&self) {
        let mut state = self.lock_state();
        state.generation = state.generation.wrapping_add(1);
        state.capabilities_epoch = state.capabilities_epoch.wrapping_add(1);
        push::cancel(&mut state);
        state.session = None;
        state.capabilities = Capabilities::default();
        state.capabilities_loaded = false;
    }

    /// True only after capabilities have been loaded for the current session.
    pub fn supports(&self, feature: &str) -> bool {
        let state = self.lock_state();
        state.capabilities_loaded && state.capabilities.supports(feature)
    }

    /// Snapshot of the currently cached capabilities, if loaded.
    pub fn cached_capabilities(&self) -> Option<Capabilities> {
        let state = self.lock_state();
        state
            .capabilities_loaded
            .then(|| state.capabilities.clone())
    }

    /// Starts Login Flow v2 against the bound installation.
    pub async fn begin_login(&self) -> Result<LoginStart, ApiError> {
        let operation = "begin_login";
        // Login Flow v2 is a core endpoint and takes no OCS format parameter.
        let url = self
            .inner
            .installation
            .endpoint("index.php/login/v2", &BTreeMap::new());

        let raw = self
            .execute(
                operation,
                ApiRequest::login(
                    Method::POST,
                    url,
                    MAX_LOGIN_RESPONSE_BYTES,
                    self.inner.options.request_timeout,
                ),
            )
            .await?;
        require_success(operation, &raw)?;

        let value = parse::parse_json_body(operation, &raw.body)?;
        let Some(root) = value.as_object() else {
            return Err(ApiError::parse(operation, "Expected JSON object response"));
        };
        let login_url = response_string_field(root, "login")
            .map_err(|_| ApiError::parse(operation, "Login flow response missing required fields"))?
            .unwrap_or_default();
        let poll = root.get("poll").and_then(Value::as_object);
        let poll_endpoint = poll
            .map(|poll| response_string_field(poll, "endpoint"))
            .transpose()
            .map_err(|_| ApiError::parse(operation, "Login flow response missing required fields"))?
            .flatten()
            .unwrap_or_default();
        let poll_token = poll
            .map(|poll| response_string_field(poll, "token"))
            .transpose()
            .map_err(|_| ApiError::parse(operation, "Login flow response missing required fields"))?
            .flatten()
            .unwrap_or_default();
        if login_url.is_empty() || poll_endpoint.is_empty() || poll_token.is_empty() {
            return Err(ApiError::parse(
                operation,
                "Login flow response missing required fields",
            ));
        }
        if !validate_login_token(&poll_token) {
            return Err(ApiError::parse(
                operation,
                "Login flow response contains an invalid poll token",
            ));
        }

        self.inner.installation.validate_login_url(
            operation,
            "Login browser URL",
            &login_url,
            true,
        )?;
        self.inner.installation.validate_login_url(
            operation,
            "Login poll endpoint",
            &poll_endpoint,
            false,
        )?;

        Ok(LoginStart {
            server_url: self.inner.installation.as_str().to_owned(),
            browser_url: login_url,
            poll_endpoint,
            poll_token,
        })
    }

    /// Performs one Login Flow v2 poll.
    ///
    /// A 404 or an incomplete credential payload yields
    /// [`LoginPollResult::Pending`]. A complete payload is accepted only when
    /// its `server` belongs to this installation; the poll endpoint is checked
    /// before any network request.
    pub async fn poll_login(&self, start: &LoginStart) -> Result<LoginPollResult, ApiError> {
        let operation = "poll_login";
        if start.poll_endpoint.is_empty() || !validate_login_token(&start.poll_token) {
            return Err(ApiError::invalid_request(
                operation,
                "Login polling requires endpoint and token",
            ));
        }
        if start.server_url.is_empty() {
            return Err(ApiError::invalid_request(
                operation,
                "Login polling requires a valid server URL",
            ));
        }
        self.inner
            .installation
            .validate_session_server(operation, &start.server_url)?;
        let poll_url = self.inner.installation.validate_login_url(
            operation,
            "Login poll endpoint",
            &start.poll_endpoint,
            false,
        )?;

        #[derive(Serialize)]
        struct PollBody<'a> {
            token: &'a str,
        }
        let body = serde_json::to_vec(&PollBody {
            token: &start.poll_token,
        })
        .map_err(|_| ApiError::parse(operation, "Failed to encode login poll request"))?;

        let raw = self
            .execute(
                operation,
                ApiRequest::login(
                    Method::POST,
                    poll_url,
                    MAX_LOGIN_RESPONSE_BYTES,
                    self.inner.options.request_timeout,
                )
                .with_body(body),
            )
            .await?;
        if raw.status == 404 {
            return Ok(LoginPollResult::Pending);
        }
        require_success(operation, &raw)?;

        let value = parse::parse_json_body(operation, &raw.body)?;
        let Some(object) = value.as_object() else {
            return Err(ApiError::parse(operation, "Expected JSON object response"));
        };
        let invalid =
            |_| ApiError::parse(operation, "Login credential response fields are invalid");
        let server = response_string_field(object, "server").map_err(invalid)?;
        let login_name = response_string_field(object, "loginName").map_err(invalid)?;
        let app_password = response_string_field(object, "appPassword").map_err(invalid)?;
        let display_name = response_string_field(object, "displayName").map_err(invalid)?;
        let user_id = response_string_field(object, "userId").map_err(invalid)?;
        let (Some(server), Some(login_name), Some(app_password)) =
            (server, login_name, app_password)
        else {
            return Ok(LoginPollResult::Pending);
        };
        if server.is_empty() || login_name.is_empty() || app_password.is_empty() {
            return Ok(LoginPollResult::Pending);
        }
        let display_name = display_name.unwrap_or_default();
        let user_id = user_id.unwrap_or_default();
        if server.len() > 2048
            || login_name.len() > 1024
            || app_password.len() > 4096
            || display_name.len() > 1024
            || user_id.len() > 1024
            || display_name.contains('\0')
            || user_id.contains('\0')
        {
            return Err(invalid(()));
        }
        self.inner
            .installation
            .validate_session_server(operation, &server)?;

        let credentials = Credentials::new(login_name.clone(), app_password);
        if !credentials.validate() {
            return Err(invalid(()));
        }
        let display_name = if display_name.is_empty() {
            login_name.clone()
        } else {
            display_name
        };
        let user_id = if user_id.is_empty() {
            login_name
        } else {
            user_id
        };
        Ok(LoginPollResult::Complete(Box::new(AccountSession::new(
            self.inner.installation.as_str(),
            credentials,
            display_name,
            user_id,
        ))))
    }

    /// Loads and caches capabilities for the current session.
    ///
    /// Existing cached or seeded capabilities are returned without network IO
    /// (legacy cached semantics). Use [`Self::refresh_capabilities`] to force
    /// a fresh server GET.
    pub async fn fetch_capabilities(&self) -> Result<Capabilities, ApiError> {
        let operation = "fetch_capabilities";
        let auth = self.session_auth(operation)?;
        self.with_capabilities(operation, &auth, Clone::clone).await
    }

    /// Forces a real capabilities GET for the current session.
    ///
    /// The old cache is invalidated before the request starts. Completion
    /// commits when the captured login generation is still current and its
    /// epoch is unchanged (no newer explicit refresh or session change);
    /// ordinary autoloads share the epoch and cannot supersede or overwrite a
    /// successful forced refresh. The prior cache remains invalid after
    /// cancellation or failure so a later fetch recovers from the server.
    /// Errors from a still-current login (including 401) are propagated even
    /// when this refresh epoch was superseded by a newer explicit refresh.
    pub async fn refresh_capabilities(&self) -> Result<Capabilities, ApiError> {
        let operation = "refresh_capabilities";
        let auth = self.session_auth(operation)?;
        let epoch = {
            let mut state = self.lock_session(&auth, operation)?;
            push::cancel(&mut state);
            state.capabilities_epoch = state.capabilities_epoch.wrapping_add(1);
            state.capabilities = Capabilities::default();
            state.capabilities_loaded = false;
            state.capabilities_epoch
        };
        let capabilities = self.request_capabilities(operation, &auth).await?;
        let mut state = self.lock_session(&auth, operation)?;
        if state.capabilities_epoch != epoch {
            return Err(ApiError::cancelled(
                operation,
                "Capabilities refresh superseded",
            ));
        }
        state.capabilities = capabilities.clone();
        state.capabilities_loaded = true;
        Ok(capabilities)
    }

    /// Fetches conversation snapshots. A 304 yields `not_modified = true`.
    pub async fn fetch_conversations(
        &self,
        request: FetchConversations,
    ) -> Result<ConversationList, ApiError> {
        let operation = "fetch_conversations";
        let auth = self.session_auth(operation)?;
        let mut query = ocs::format_query();
        query.insert(
            "includeStatus".to_owned(),
            bool_flag(request.include_status),
        );
        query.insert(
            "noStatusUpdate".to_owned(),
            bool_flag(request.no_status_update),
        );
        query.insert(
            "includeLastMessage".to_owned(),
            bool_flag(request.include_last_message),
        );
        if let Some(modified_since) = request.modified_since {
            query.insert("modifiedSince".to_owned(), modified_since.to_string());
        }
        let url = self
            .inner
            .installation
            .endpoint("ocs/v2.php/apps/spreed/api/v4/room", &query);
        let raw = self
            .execute(
                operation,
                ApiRequest::authenticated(
                    &auth,
                    Method::GET,
                    url,
                    MAX_CONVERSATIONS_RESPONSE_BYTES,
                    self.inner.options.request_timeout,
                ),
            )
            .await?;
        if raw.status == 304 {
            return Ok(ConversationList {
                conversations: Vec::new(),
                not_modified: true,
            });
        }
        require_success(operation, &raw)?;
        Ok(ConversationList {
            conversations: parse::snapshot::conversations(operation, raw.status, &raw.body)?,
            not_modified: false,
        })
    }

    /// Fetches one conversation snapshot.
    pub async fn fetch_conversation(&self, token: &str) -> Result<Conversation, ApiError> {
        let operation = "fetch_conversation";
        parse::validate_conversation_token(operation, token)?;
        let auth = self.session_auth(operation)?;
        let query = ocs::format_query();
        let path = rooms::room_path(token, "");
        let url = self.inner.installation.endpoint(&path, &query);
        let raw = self
            .execute(
                operation,
                ApiRequest::authenticated(
                    &auth,
                    Method::GET,
                    url,
                    MAX_CONVERSATIONS_RESPONSE_BYTES,
                    self.inner.options.request_timeout,
                ),
            )
            .await?;
        raw.into_conversation(operation, token)
    }

    /// Fetches a history page or waits on an incremental long poll.
    ///
    /// Dropping the future cancels the request and closes its connection.
    /// Cursor headers are preserved even for filtered/empty pages and 304.
    pub async fn fetch_message_page(
        &self,
        token: &str,
        request: FetchMessages,
    ) -> Result<MessagePage, ApiError> {
        let operation = "fetch_message_page";
        parse::validate_conversation_token(operation, token)?;
        let last_known = request
            .last_known_message_id
            .as_deref()
            .filter(|value| !value.is_empty())
            .or_else(|| {
                request
                    .since_message_id
                    .as_deref()
                    .filter(|value| !value.is_empty())
            });
        if let Some(id) = last_known {
            validate_identifier(operation, "Last known message id", id)?;
        }
        if let Some(id) = request
            .last_common_read_message_id
            .as_deref()
            .filter(|value| !value.is_empty())
        {
            validate_identifier(operation, "Last common read message id", id)?;
        }
        if let Some(thread_id) = request
            .thread_id
            .as_deref()
            .filter(|value| !value.is_empty())
        {
            validate_identifier(operation, "Thread id", thread_id)?;
        }

        let auth = self.session_auth(operation)?;
        let mut query = ocs::format_query();
        query.insert(
            "lookIntoFuture".to_owned(),
            bool_flag(request.look_into_future),
        );
        query.insert("limit".to_owned(), request.limit.max(1).to_string());
        query.insert(
            "setReadMarker".to_owned(),
            bool_flag(request.set_read_marker),
        );
        query.insert(
            "includeLastKnown".to_owned(),
            bool_flag(request.include_last_known),
        );
        query.insert(
            "noStatusUpdate".to_owned(),
            bool_flag(request.no_status_update),
        );
        query.insert(
            "markNotificationsAsRead".to_owned(),
            bool_flag(request.mark_notifications_as_read),
        );
        query.insert(
            "lastKnownMessageId".to_owned(),
            last_known.unwrap_or("0").to_owned(),
        );
        if let Some(last_common) = request
            .last_common_read_message_id
            .as_deref()
            .filter(|value| !value.is_empty())
        {
            query.insert("lastCommonReadId".to_owned(), last_common.to_owned());
        }
        if let Some(thread_id) = request
            .thread_id
            .as_deref()
            .filter(|value| !value.is_empty())
        {
            query.insert("threadId".to_owned(), thread_id.to_owned());
        }
        let hold_seconds = if let Some(timeout) = request.timeout_seconds {
            query.insert("timeout".to_owned(), timeout.to_string());
            u64::from(timeout)
        } else if request.look_into_future {
            query.insert("timeout".to_owned(), "30".to_owned());
            30
        } else {
            0
        };

        let path = chat::chat_path(token, "");
        let url = self.inner.installation.endpoint(&path, &query);
        let budget = message_request_budget(self.inner.options.request_timeout, hold_seconds);
        let raw = self
            .execute(
                operation,
                ApiRequest::authenticated(&auth, Method::GET, url, MAX_JSON_RESPONSE_BYTES, budget),
            )
            .await?;

        let not_modified = raw.status == 304;
        let (headers, messages) = if not_modified {
            (raw.headers, None)
        } else {
            raw.into_messages(operation, token)?
        };
        let mut page = message_page(operation, &headers, messages.unwrap_or_default())?;
        page.not_modified = not_modified;
        Ok(page)
    }

    /// Convenience wrapper returning only the messages from a history page.
    pub async fn fetch_messages(
        &self,
        token: &str,
        request: FetchMessages,
    ) -> Result<Vec<Message>, ApiError> {
        Ok(self.fetch_message_page(token, request).await?.messages)
    }

    /// Sends one message, optionally as a reply with reference/metadata.
    ///
    /// The request is never transparently replayed by the HTTP client.
    pub async fn send_message(
        &self,
        token: &str,
        request: SendMessage,
    ) -> Result<Message, ApiError> {
        Ok(self.send_message_with_receipt(token, request).await?.value)
    }

    /// Like [`Self::send_message`], retaining any confirmed common read position.
    pub async fn send_message_with_receipt(
        &self,
        token: &str,
        request: SendMessage,
    ) -> Result<ChatWrite<Message>, ApiError> {
        let operation = "send_message";
        parse::validate_conversation_token(operation, token)?;
        if request.text.is_empty() {
            return Err(ApiError::invalid_request(
                operation,
                "Conversation token and message text are required",
            ));
        }
        if let Some(reply_to) = request
            .reply_to_message_id
            .as_deref()
            .filter(|value| !value.is_empty())
        {
            validate_identifier(operation, "Reply message id", reply_to)?;
        }
        if let Some(reference_id) = request.reference_id.as_deref()
            && (reference_id.len() > 256
                || reference_id.bytes().any(|byte| byte < 0x20 || byte == 0x7f))
        {
            return Err(ApiError::invalid_request(
                operation,
                "Reference id is invalid",
            ));
        }

        let auth = self.session_auth(operation)?;

        #[derive(Serialize)]
        struct SendMessageBody<'a> {
            message: &'a str,
            #[serde(rename = "actorDisplayName", skip_serializing_if = "Option::is_none")]
            actor_display_name: Option<&'a str>,
            #[serde(rename = "referenceId", skip_serializing_if = "Option::is_none")]
            reference_id: Option<&'a str>,
            #[serde(rename = "replyTo", skip_serializing_if = "Option::is_none")]
            reply_to: Option<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            silent: Option<bool>,
        }
        let body = serde_json::to_vec(&SendMessageBody {
            message: &request.text,
            actor_display_name: request
                .actor_display_name
                .as_deref()
                .filter(|value| !value.is_empty()),
            reference_id: request
                .reference_id
                .as_deref()
                .filter(|value| !value.is_empty()),
            reply_to: request
                .reply_to_message_id
                .as_deref()
                .filter(|value| !value.is_empty()),
            silent: request.silent.then_some(true),
        })
        .map_err(|_| ApiError::parse(operation, "Failed to encode message request"))?;

        let query = ocs::format_query();
        let path = chat::chat_path(token, "");
        let url = self.inner.installation.endpoint(&path, &query);
        let raw = self
            .execute(
                operation,
                ApiRequest::authenticated(
                    &auth,
                    Method::POST,
                    url,
                    MAX_WRITE_RESPONSE_BYTES,
                    self.inner.options.request_timeout,
                )
                .with_body(body),
            )
            .await?;
        let (headers, data) = raw.into_ocs(operation)?;
        let Some(Value::Object(object)) = data else {
            return Err(ApiError::parse(operation, "Expected message object"));
        };
        if !parse::matches_room(&object, token) {
            return Err(ApiError::parse(
                operation,
                "Message token does not match conversation",
            ));
        }
        Ok(ChatWrite::from_response(
            operation,
            &headers,
            parse::parse_message(&object, token),
        ))
    }

    /// Sets the read marker, gated by the `chat-read-marker` capability.
    pub async fn set_read_marker(
        &self,
        token: &str,
        last_message_id: &str,
    ) -> Result<(), ApiError> {
        self.set_read_marker_with_receipt(token, last_message_id)
            .await
            .map(|_| ())
    }

    /// Like [`Self::set_read_marker`], retaining any confirmed common read position.
    pub async fn set_read_marker_with_receipt(
        &self,
        token: &str,
        last_message_id: &str,
    ) -> Result<ChatWrite<()>, ApiError> {
        let operation = "set_read_marker";
        parse::validate_conversation_token(operation, token)?;
        validate_identifier(operation, "Message id", last_message_id)?;
        let auth = self.session_auth(operation)?;
        self.ensure_feature(operation, &auth, "chat-read-marker")
            .await?;

        #[derive(Serialize)]
        struct ReadMarkerBody<'a> {
            #[serde(rename = "lastReadMessage")]
            last_read_message: &'a str,
        }
        let body = serde_json::to_vec(&ReadMarkerBody {
            last_read_message: last_message_id,
        })
        .map_err(|_| ApiError::parse(operation, "Failed to encode read marker"))?;

        let query = ocs::format_query();
        let path = chat::chat_path(token, "/read");
        let url = self.inner.installation.endpoint(&path, &query);
        let raw = self
            .execute(
                operation,
                ApiRequest::authenticated(
                    &auth,
                    Method::POST,
                    url,
                    MAX_WRITE_RESPONSE_BYTES,
                    self.inner.options.request_timeout,
                )
                .with_body(body),
            )
            .await?;
        validate_void(operation, &raw, false)?;
        Ok(ChatWrite::from_response(operation, &raw.headers, ()))
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, State> {
        self.inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn session_auth(&self, operation: &'static str) -> Result<SessionAuth, ApiError> {
        let state = self.lock_state();
        let Some(credentials) = state.session.as_ref() else {
            return Err(ApiError::invalid_request(
                operation,
                "No active session configured",
            ));
        };
        Ok(SessionAuth {
            credentials: Arc::clone(credentials),
            generation: state.generation,
        })
    }

    fn lock_session(
        &self,
        auth: &SessionAuth,
        operation: &'static str,
    ) -> Result<std::sync::MutexGuard<'_, State>, ApiError> {
        let state = self.lock_state();
        if state.generation != auth.generation || state.session.is_none() {
            return Err(ApiError::cancelled(operation, "Session changed"));
        }
        Ok(state)
    }

    fn ensure_session_current(
        &self,
        auth: &SessionAuth,
        operation: &'static str,
    ) -> Result<(), ApiError> {
        self.lock_session(auth, operation).map(drop)
    }

    async fn request_capabilities(
        &self,
        operation: &'static str,
        auth: &SessionAuth,
    ) -> Result<Capabilities, ApiError> {
        let query = ocs::format_query();
        let url = self
            .inner
            .installation
            .endpoint("ocs/v2.php/cloud/capabilities", &query);
        let raw_result = self
            .execute(
                operation,
                ApiRequest::authenticated(
                    auth,
                    Method::GET,
                    url,
                    MAX_CAPABILITIES_RESPONSE_BYTES,
                    self.inner.options.request_timeout,
                ),
            )
            .await;
        // Check the captured login generation before interpreting either an
        // error or a response: a retired login's late 401/500/malformed body
        // becomes Cancelled and cannot invalidate or poison a replacement.
        self.ensure_session_current(auth, operation)?;
        let (_, data) = raw_result?.into_ocs(operation)?;
        Ok(parse::parse_capabilities_payload(data))
    }

    /// Read only the fields needed by this operation. The projection runs
    /// under the session lock and must not re-enter the client.
    async fn with_capabilities<T>(
        &self,
        operation: &'static str,
        auth: &SessionAuth,
        read: impl FnOnce(&Capabilities) -> T,
    ) -> Result<T, ApiError> {
        let epoch = {
            let state = self.lock_session(auth, operation)?;
            if state.capabilities_loaded {
                return Ok(read(&state.capabilities));
            }
            // Ordinary autoloads share the current epoch; only session changes
            // and explicit refresh start a new epoch.
            state.capabilities_epoch
        };

        let capabilities = self.request_capabilities(operation, auth).await?;

        let mut state = self.lock_session(auth, operation)?;
        // A successful concurrent load or explicit refresh wins. A failed
        // refresh must never let this older response restore permissions.
        if !state.capabilities_loaded {
            if state.capabilities_epoch != epoch {
                return Err(ApiError::cancelled(operation, "Capabilities changed"));
            }
            state.capabilities = capabilities;
            state.capabilities_loaded = true;
        }
        Ok(read(&state.capabilities))
    }

    async fn ensure_feature(
        &self,
        operation: &'static str,
        auth: &SessionAuth,
        feature: &str,
    ) -> Result<(), ApiError> {
        if self
            .with_capabilities(operation, auth, |caps| caps.supports(feature))
            .await?
        {
            Ok(())
        } else {
            Err(ApiError::unsupported(operation, feature))
        }
    }

    async fn execute(
        &self,
        operation: &'static str,
        request: ApiRequest<'_>,
    ) -> Result<RawResponse, ApiError> {
        let ApiRequest {
            method,
            url,
            headers,
            body,
            max_body,
            timeout,
            auth,
            read_conflict_body,
        } = request;
        self.inner.installation.ensure_bound(operation, &url)?;
        if let Some(binding) = auth {
            self.ensure_session_current(binding, operation)?;
        }
        let replay_safe = method == Method::GET;

        let result = tokio::time::timeout(timeout, async move {
            let mut builder = self.inner.http.request(method, url);
            if let Some(cookies) = &self.inner.call_cookies
                && let Some(value) = cookies.header()
            {
                builder = builder.header(reqwest::header::COOKIE, value);
            }
            for &(name, value) in headers {
                let header_value = HeaderValue::from_str(value)
                    .map_err(|_| ApiError::protocol(operation, "Invalid request header"))?;
                builder = builder.header(name, header_value);
            }
            if let Some(binding) = auth {
                builder = builder.basic_auth(
                    binding.credentials.login_name(),
                    Some(binding.credentials.app_password()),
                );
            }
            if let Some(body) = body {
                builder = builder.body(body);
            }
            let mut response = builder
                .send()
                .await
                .map_err(|error| map_reqwest(operation, &error))?;
            let status = response.status().as_u16();
            let success = (200..300).contains(&status);
            if success && let Some(cookies) = &self.inner.call_cookies {
                cookies.accept(response.headers());
            }
            let mut bytes = Vec::new();
            // Classify status first: error and not-modified responses are
            // returned without reading, waiting for or size-checking a body.
            // The only exception is the explicit 409 join-conflict opt-in.
            let read_body = (success && status != 204) || (status == 409 && read_conflict_body);
            if read_body {
                if let Some(length) = response.content_length()
                    && length > max_body as u64
                {
                    return Err(ApiError::parse(
                        operation,
                        "Response body exceeds size limit",
                    ));
                }
                loop {
                    let chunk = response
                        .chunk()
                        .await
                        .map_err(|error| map_reqwest(operation, &error))?;
                    let Some(chunk) = chunk else {
                        break;
                    };
                    if bytes.len().saturating_add(chunk.len()) > max_body {
                        return Err(ApiError::parse(
                            operation,
                            "Response body exceeds size limit",
                        ));
                    }
                    bytes.extend_from_slice(&chunk);
                }
            }
            let headers = if success || status == 304 {
                std::mem::take(response.headers_mut())
            } else {
                HeaderMap::new()
            };
            Ok(RawResponse {
                status,
                headers,
                body: bytes,
                replay_safe,
            })
        })
        .await;

        let result = match result {
            Ok(result) => result,
            Err(_) => Err(ApiError::timeout(operation)),
        };
        match result {
            Ok(response) => Ok(response),
            Err(mut error) => {
                if !replay_safe
                    && matches!(
                        error.category,
                        ErrorCategory::Network | ErrorCategory::Timeout
                    )
                {
                    // A write whose outcome is unknown must never be presented
                    // as safely replayable.
                    error.retryable = false;
                }
                Err(error)
            }
        }
    }
}

fn capabilities_looks_loaded(capabilities: &Capabilities) -> bool {
    !capabilities.features.is_empty()
        || capabilities.push_websocket_endpoint.is_some()
        || !capabilities.chat.attachments_folder.is_empty()
        || !capabilities.chat.attachments_allowed
        || capabilities.chat.attachment_subfolders
        || capabilities.chat.attachments_policy_invalid
}

fn bool_flag(value: bool) -> String {
    if value { "1" } else { "0" }.to_owned()
}

fn require_success(operation: &'static str, raw: &RawResponse) -> Result<(), ApiError> {
    if raw.status >= 400 {
        return Err(ApiError::http(operation, raw.status, raw.replay_safe));
    }
    if !(200..300).contains(&raw.status) {
        return Err(ApiError::unexpected_status(operation, raw.status));
    }
    Ok(())
}

fn validate_void(
    operation: &'static str,
    raw: &RawResponse,
    tolerate_not_found: bool,
) -> Result<(), ApiError> {
    if raw.status >= 400 {
        if tolerate_not_found && raw.status == 404 {
            return Ok(());
        }
        return Err(ApiError::http(operation, raw.status, raw.replay_safe));
    }
    if raw.status == 204 {
        return Ok(());
    }
    if !(200..300).contains(&raw.status) {
        return Err(ApiError::unexpected_status(operation, raw.status));
    }
    if raw.body.is_empty() {
        return Ok(());
    }
    match parse::extract_ocs_payload(operation, raw.status, &raw.body) {
        Ok(_) => Ok(()),
        Err(error)
            if tolerate_not_found
                && error.category == ErrorCategory::ProtocolError
                && error.ocs_status == Some(404) =>
        {
            Ok(())
        }
        Err(error) => Err(error),
    }
}

fn message_page(
    operation: &'static str,
    headers: &HeaderMap,
    messages: Vec<Message>,
) -> Result<MessagePage, ApiError> {
    let page = MessagePage {
        last_given_message_id: cursor_header(operation, headers, "x-chat-last-given")?,
        last_common_read_message_id: cursor_header(operation, headers, "x-chat-last-common-read")?,
        messages,
        ..Default::default()
    };
    // History and polls also promote nonempty row IDs to wire cursors.
    if page
        .messages
        .iter()
        .any(|message| !message.id.is_empty() && !valid_identifier(&message.id))
    {
        return Err(ApiError::parse(operation, "Invalid message cursor in page"));
    }
    Ok(page)
}

fn single_header_value<'a>(
    operation: &'static str,
    headers: &'a HeaderMap,
    name: &str,
    duplicate_message: &'static str,
    invalid_message: &'static str,
) -> Result<Option<&'a str>, ApiError> {
    debug_assert!(name.bytes().all(|byte| byte.is_ascii()));
    let mut values = headers.get_all(name).iter();
    let Some(value) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some() {
        return Err(ApiError::parse(operation, duplicate_message));
    }
    value
        .to_str()
        .map(Some)
        .map_err(|_| ApiError::parse(operation, invalid_message))
}

fn cursor_header(
    operation: &'static str,
    headers: &HeaderMap,
    name: &str,
) -> Result<Option<String>, ApiError> {
    let Some(value) = single_header_value(
        operation,
        headers,
        name,
        "Duplicate message cursor header",
        "Invalid message cursor header",
    )?
    else {
        return Ok(None);
    };
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    // A stored cursor must be usable as an identifier on the next request.
    if !valid_identifier(trimmed) {
        return Err(ApiError::parse(operation, "Invalid message cursor header"));
    }
    Ok(Some(trimmed.to_owned()))
}

fn valid_identifier(value: &str) -> bool {
    !matches!(value, "" | "." | "..")
        && value.len() <= 255
        && !value.bytes().any(|byte| byte < 0x20 || byte == 0x7f)
}

fn validate_identifier(
    operation: &'static str,
    label: &'static str,
    value: &str,
) -> Result<(), ApiError> {
    if !valid_identifier(value) {
        return Err(ApiError::invalid_request(
            operation,
            format!("{label} is invalid"),
        ));
    }
    Ok(())
}

fn message_request_budget(base: Duration, hold_seconds: u64) -> Duration {
    let base = base.min(Duration::from_secs(MAX_LONG_POLL_HOLD_SECS));
    if hold_seconds == 0 {
        return base;
    }
    let hold = hold_seconds.min(LONG_POLL_READ_CAP_SECS);
    base + Duration::from_secs(hold + LONG_POLL_MARGIN_SECS)
}

fn map_reqwest(operation: &'static str, error: &reqwest::Error) -> ApiError {
    if error.is_timeout() {
        return ApiError::timeout(operation);
    }
    if error.is_builder() {
        return ApiError::invalid_request(operation, "HTTP request could not be built");
    }
    if error.is_connect() {
        return ApiError::network(operation, "Connection failed");
    }
    ApiError::network(operation, "HTTP request failed")
}

fn response_string_field(object: &Map<String, Value>, key: &str) -> Result<Option<String>, ()> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(()),
    }
}

fn validate_login_token(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 4096
        && value.bytes().all(|byte| (0x21..=0x7e).contains(&byte))
}
