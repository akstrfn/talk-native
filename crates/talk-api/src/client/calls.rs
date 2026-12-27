//! An active Talk session owns its HTTP cookie jar and its signaling channel.
//! Neither the ordinary chat client nor a WebSocket ever sees these cookies.
mod invitations;
mod wire;
use super::{
    ApiRequest, Client, JoinConversation, MAX_SIGNALING_RESPONSE_BYTES, SignalingSettings, ocs::*,
    require_success,
};
use crate::{ApiError, Conversation, parse};
pub use invitations::Invitation;
use reqwest::{
    Method,
    header::{HeaderMap, SET_COOKIE},
};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{sync::mpsc, time::timeout};
pub use wire::{Event, Packet, Participant, Signal, VideoLayer};

#[derive(Default)]
pub(super) struct Cookies(Mutex<BTreeMap<String, String>>);

impl Cookies {
    // All requests use one fixed HTTPS installation and API prefix. Ignore
    // Domain/Path widening and never persist cookies beyond a single call.
    pub(super) fn accept(&self, headers: &HeaderMap) {
        if !headers.contains_key(SET_COOKIE) {
            return;
        }
        // A cookie update is optional even when the response confirms a
        // write. Keep the last complete jar if this batch cannot fit.
        let mut current = self.0.lock().unwrap();
        let mut jar = current.clone();
        for header in headers.get_all(SET_COOKIE) {
            let Ok(line) = header.to_str() else { continue };
            let Some((key, value)) = line.split(';').next().unwrap_or("").split_once('=') else {
                continue;
            };
            if key.is_empty()
                || !key
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
            {
                continue;
            }
            if value.is_empty() {
                jar.remove(key);
            } else {
                jar.insert(key.to_owned(), value.to_owned());
            }
            if jar.len() > 32 || jar.iter().map(|(k, v)| k.len() + v.len()).sum::<usize>() > 16384 {
                return;
            }
        }
        *current = jar;
    }
    pub(super) fn header(&self) -> Option<String> {
        let jar = self.0.lock().unwrap();
        (!jar.is_empty()).then(|| {
            jar.iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join("; ")
        })
    }
}

fn invalid() -> ApiError {
    ApiError::protocol("call", "Invalid call session or signaling response")
}
fn lost() -> ApiError {
    ApiError::transport_unavailable("call")
}

fn at(operation: &'static str) -> impl FnOnce(ApiError) -> ApiError {
    move |mut error| {
        error.operation = operation;
        error
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum MeetingAction {
    RecordAudio,
    RecordVideo,
    StopRecording,
    EndForEveryone,
}

pub struct Call {
    client: Client,
    token: String,
    session: String,
    join_attempted: bool,
    joined: bool,
}

impl Client {
    pub fn call(&self, token: &str) -> Result<Call, ApiError> {
        parse::validate_conversation_token("call", token)?;
        let account = self.session().ok_or_else(invalid)?;
        let mut client =
            Client::with_options(self.installation().clone(), self.inner.options.clone())?;
        Arc::get_mut(&mut client.inner).unwrap().call_cookies = Some(Cookies::default());
        client.set_session(account)?;
        Ok(Call {
            client,
            token: token.to_owned(),
            session: String::new(),
            join_attempted: false,
            joined: false,
        })
    }
}

impl Call {
    pub async fn activate(&mut self, force: bool) -> Result<Option<Conversation>, ApiError> {
        let request = JoinConversation {
            force,
            ..Default::default()
        };
        let result = self.client.join_conversation(&self.token, request).await?;
        if let Some(room) = &result.conversation {
            if !wire::valid_id(&room.session_id) {
                return Err(invalid());
            }
            self.session.clone_from(&room.session_id);
        }
        Ok(result.conversation)
    }
    pub async fn settings(&self) -> Result<SignalingSettings, ApiError> {
        let settings = self.client.fetch_signaling_settings(&self.token).await?;
        if settings.federated
            || !matches!(settings.signaling_mode.as_str(), "internal" | "external")
            || settings.user_id != self.client.session_auth("call")?.credentials.user_id()
        {
            return Err(invalid());
        }
        Ok(settings)
    }

    async fn update(&self, method: Method, body: Option<Value>) -> Result<(), ApiError> {
        if self.session.is_empty() {
            return Err(invalid());
        }
        let auth = self.client.session_auth("call")?;
        let path = token_path("v4/call", &self.token, "");
        let leave = method == Method::DELETE;
        self.client
            .ocs_void(
                "call",
                &auth,
                method,
                &path,
                body.map(|b| encode_json("call", &b)).transpose()?,
                leave,
            )
            .await
    }
    pub async fn join(&mut self, flags: u8, consent: bool) -> Result<(), ApiError> {
        self.join_with_notifications(flags, consent, true).await
    }

    pub async fn join_with_notifications(
        &mut self,
        flags: u8,
        consent: bool,
        notify: bool,
    ) -> Result<(), ApiError> {
        if !matches!(flags, 1 | 3 | 5 | 7) || self.join_attempted || self.session.is_empty() {
            return Err(invalid());
        }
        self.join_attempted = true;
        self.update(
            Method::POST,
            Some(json!({"flags":flags,"recordingConsent":consent,"silent":!notify})),
        )
        .await?;
        self.joined = true;
        Ok(())
    }
    pub async fn moderate(&self, action: MeetingAction) -> Result<(), ApiError> {
        if !self.joined || self.session.is_empty() {
            return Err(invalid());
        }
        let auth = self.client.session_auth("call")?;
        if action == MeetingAction::EndForEveryone {
            let path = token_path("v4/call", &self.token, "");
            let mut query = format_query();
            query.insert("all".into(), "1".into());
            return self
                .client
                .ocs_void_query("call", &auth, Method::DELETE, &path, query, None)
                .await;
        }
        let path = token_path("v1/recording", &self.token, "");
        let (method, body) = if action == MeetingAction::StopRecording {
            (Method::DELETE, None)
        } else {
            let status = if action == MeetingAction::RecordVideo {
                1
            } else {
                2
            };
            (
                Method::POST,
                Some(encode_json("call", &json!({"status":status}))?),
            )
        };
        self.client
            .ocs_void("call", &auth, method, &path, body, false)
            .await
    }

    pub async fn flags(&self, flags: u8) -> Result<(), ApiError> {
        if !matches!(flags, 1 | 3 | 5 | 7) || !self.joined {
            return Err(invalid());
        }
        self.update(Method::PUT, Some(json!({"flags":flags}))).await
    }

    pub async fn leave(self) {
        if self.join_attempted {
            let _ = timeout(Duration::from_secs(3), self.update(Method::DELETE, None)).await;
        }
        if !self.session.is_empty() {
            let _ = timeout(
                Duration::from_secs(3),
                self.client.leave_active_conversation(&self.token),
            )
            .await;
        }
    }

    async fn poll(&self) -> Result<Vec<Event>, ApiError> {
        let auth = self.client.session_auth("signal")?;
        let path = token_path("v3/signaling", &self.token, "");
        let url = self.client.installation().endpoint(&path, &format_query());
        let request = ApiRequest::authenticated(
            &auth,
            Method::GET,
            url,
            MAX_SIGNALING_RESPONSE_BYTES,
            Duration::from_secs(45),
        );
        let raw = self.client.execute("signal", request).await?;
        let (_, data) = raw.into_ocs("signal")?;
        wire::internal(&data.ok_or_else(invalid)?, &self.session)
    }

    async fn send(&self, packet: Packet) -> Result<(), ApiError> {
        let auth = self.client.session_auth("signal")?;
        let path = token_path("v3/signaling", &self.token, "");
        let messages = json!([{"ev":"message","sessionId":self.session,"fn":packet.encode(&self.session).to_string()}]);
        let body = encode_json("signal", &json!({"messages":messages.to_string()}))?;
        self.client
            .ocs_void("signal", &auth, Method::POST, &path, Some(body), false)
            .await
    }

    pub async fn connect(&self, settings: &SignalingSettings) -> Result<Channel, ApiError> {
        if settings.conversation_token != self.token || self.session.is_empty() {
            return Err(invalid());
        }
        let mut channel = Channel {
            identity: self.session.clone(),
            simulcast: false,
            socket: None,
        };
        if settings.signaling_mode == "external" {
            channel = wire::open(self, settings).await?;
        } else if settings.signaling_mode != "internal" {
            return Err(invalid());
        }
        Ok(channel)
    }
}

pub struct Channel {
    pub identity: String,
    pub simulcast: bool,
    socket: Option<wire::Socket>,
}

impl Channel {
    pub async fn run(
        mut self,
        call: &Call,
        mut outgoing: mpsc::Receiver<Packet>,
        incoming: mpsc::Sender<Vec<Event>>,
    ) -> Result<(), ApiError> {
        if let Some(socket) = self.socket.take() {
            return wire::run(socket, &self.identity, &call.token, outgoing, incoming).await;
        }
        loop {
            // Keep servicing outgoing packets (including shutdown) while the
            // consumer makes space for this batch. Never restart a pending poll.
            let poll = async {
                let events = call.poll().await.map_err(at("signal_poll"))?;
                incoming.send(events).await.map_err(|_| lost())
            };
            tokio::pin!(poll);
            loop {
                tokio::select! {
                    response=&mut poll=>{
                        response?;
                        break;
                    }
                    packet=outgoing.recv()=>match packet{
                        Some(packet) => call.send(packet).await.map_err(at("signal_send"))?,
                        None=>return Ok(()),
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AccountSession, ClientOptions, Credentials, Installation};

    #[test]
    fn private_call_client_inherits_timeouts() {
        let server = "https://cloud.invalid";
        let options = ClientOptions {
            request_timeout: Duration::from_secs(8),
            connect_timeout: Duration::from_secs(4),
        };
        let client =
            Client::with_options(Installation::parse(server).unwrap(), options.clone()).unwrap();
        client
            .set_session(AccountSession::new(
                server,
                Credentials::new("alice", "secret"),
                "Alice",
                "alice",
            ))
            .unwrap();
        let call = client.call("room").unwrap();
        assert_eq!(call.client.inner.options, options);
    }
}
