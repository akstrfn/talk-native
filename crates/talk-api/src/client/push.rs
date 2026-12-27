//! One caller-driven socket per client. Dropping the future drops every
//! in-flight operation; there is no detached reader, retry or event backlog.
use super::{Client, SessionAuth, State};
use futures_util::{SinkExt, StreamExt};
use std::{fmt, time::Duration};
use tokio::{net::TcpStream, sync::watch, time::timeout};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, client_async_tls_with_config,
    tungstenite::{Message, protocol::WebSocketConfig},
};

const OP: &str = "connect_push";
type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;
pub(super) struct Control {
    stop: watch::Sender<bool>,
    authenticated: bool,
}

pub(super) fn cancel(state: &mut State) {
    if let Some(tx) = state.push.as_ref() {
        tx.stop.send_replace(true);
    }
}

#[derive(Default)]
pub enum PushOrigin<'a> {
    #[default]
    Account,
    /// Independently trusted *exact* secure websocket URL, not a host wildcard.
    Approved(&'a str),
}

#[derive(PartialEq, Eq)]
pub enum PushEvent {
    Connected,
    Disconnected,
    Unavailable,
    RefreshRequested,
    ConversationChanged { token: String },
    MessageChanged { token: String },
}

impl fmt::Debug for PushEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Connected => "Connected",
            Self::Disconnected => "Disconnected",
            Self::Unavailable => "Unavailable",
            Self::RefreshRequested => "RefreshRequested",
            Self::ConversationChanged { .. } => "ConversationChanged",
            Self::MessageChanged { .. } => "MessageChanged",
        })
    }
}

fn targeted(text: &str) -> Option<PushEvent> {
    let obj = serde_json::from_str::<serde_json::Value>(text).ok()?;
    let token = obj
        .get("conversationToken")
        .or_else(|| obj.get("roomToken"))?
        .as_str()?;
    if obj
        .get("roomToken")
        .is_some_and(|v| v.as_str() != Some(token))
    {
        return None;
    }
    crate::parse::validate_conversation_token(OP, token).ok()?;
    match obj.get("type")?.as_str()? {
        "message" | "chat" => Some(PushEvent::MessageChanged {
            token: token.to_owned(),
        }),
        "conversation" | "room" => Some(PushEvent::ConversationChanged {
            token: token.to_owned(),
        }),
        _ => None,
    }
}

impl Client {
    pub fn push_connected(&self) -> bool {
        self.lock_state()
            .push
            .as_ref()
            .is_some_and(|p| p.authenticated && !p.stop.is_closed() && !*p.stop.borrow())
    }

    async fn authenticate_push(
        &self,
        auth: &SessionAuth,
        origin: PushOrigin<'_>,
    ) -> Option<Socket> {
        let endpoint = self
            .with_capabilities(OP, auth, |caps| caps.push_websocket_endpoint.clone())
            .await
            .ok()??;
        let url = self.installation().push_url(
            &endpoint,
            match origin {
                PushOrigin::Account => None,
                PushOrigin::Approved(url) => Some(url),
            },
        )?;
        let host = url.host_str()?.trim_matches(['[', ']']);
        let stream = TcpStream::connect((host, url.port_or_known_default()?))
            .await
            .ok()?;
        // Unlike connect_async this performs a single handshake, no redirects.
        let config = WebSocketConfig::default()
            .max_message_size(Some(65536))
            .max_frame_size(Some(65536))
            .read_buffer_size(8192)
            .write_buffer_size(0);
        let (mut socket, _) = client_async_tls_with_config(
            url.as_str(),
            stream,
            Some(config),
            self.websocket_connector(),
        )
        .await
        .ok()?;
        for text in [
            auth.credentials.login_name(),
            auth.credentials.app_password(),
        ] {
            {
                let state = self.lock_state();
                if state.generation != auth.generation
                    || state.capabilities.push_websocket_endpoint.as_ref() != Some(&endpoint)
                {
                    return None;
                }
            }
            socket.send(Message::text(text.to_owned())).await.ok()?;
        }
        loop {
            match socket.next().await?.ok()? {
                Message::Text(s) if s.trim().eq_ignore_ascii_case("authenticated") => {
                    return Some(socket);
                }
                Message::Ping(_) => socket.flush().await.ok()?,
                Message::Pong(_) => {}
                _ => return None,
            }
        }
    }

    /// The callback runs synchronously on the caller's task and must not block.
    /// No REST session is rejected because of push failure.
    pub async fn connect_push(&self, origin: PushOrigin<'_>, mut emit: impl FnMut(PushEvent)) {
        let Ok(auth) = self.session_auth(OP) else {
            return emit(PushEvent::Unavailable);
        };
        let (tx, mut stop) = watch::channel(false);
        let admitted = {
            let mut state = self.lock_state();
            if state.generation != auth.generation
                || state.push.as_ref().is_some_and(|old| !old.stop.is_closed())
            {
                false
            } else {
                state.push = Some(Control {
                    stop: tx,
                    authenticated: false,
                });
                true
            }
        };
        if !admitted {
            return emit(PushEvent::Unavailable);
        }
        let mut socket = tokio::select! {
            biased;
            _=stop.changed()=>return,
            result=timeout(Duration::from_secs(10),self.authenticate_push(&auth,origin))=>{
                let Ok(Some(socket))=result else{return emit(PushEvent::Unavailable)};
                socket
            }
        };
        {
            let mut state = self.lock_state();
            if *stop.borrow() || state.generation != auth.generation {
                return;
            }
            if let Some(p) = state.push.as_mut() {
                p.authenticated = true;
            }
        }
        emit(PushEvent::Connected);
        let cancelled = stop.clone();
        let listen = async {
            while let Some(Ok(frame)) = socket.next().await {
                if *cancelled.borrow() {
                    break;
                }
                match frame {
                    Message::Text(text) => {
                        emit(targeted(&text).unwrap_or(PushEvent::RefreshRequested))
                    }
                    Message::Ping(_) => {
                        if socket.flush().await.is_err() {
                            break;
                        }
                    }
                    Message::Pong(_) => {}
                    Message::Close(_) => break,
                    _ => emit(PushEvent::RefreshRequested),
                }
                tokio::task::yield_now().await;
            }
        };
        tokio::select! {biased; _=stop.changed()=>{}, _=listen=>{}}
        if let Some(p) = self.lock_state().push.as_mut() {
            p.authenticated = false;
        }
        let _ = timeout(Duration::from_secs(2), socket.close(None)).await;
        if self.ensure_session_current(&auth, OP).is_ok() {
            emit(PushEvent::Disconnected)
        }
    }

    /// Request cancellation even during discovery/upgrade and await socket drop.
    pub async fn disconnect_push(&self) {
        let control = self.lock_state().push.as_ref().map(|p| p.stop.clone());
        if let Some(tx) = control {
            tx.send_replace(true);
            tx.closed().await;
        }
    }
}
