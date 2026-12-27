use super::*;
use futures_util::{SinkExt, StreamExt};
use tokio::net::TcpStream;
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, client_async_tls_with_config,
    tungstenite::{Error as WebSocketError, Message, protocol::WebSocketConfig},
};
use url::Url;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum VideoLayer {
    Low = 0,
    Medium = 1,
    High = 2,
}

#[derive(Clone)]
pub enum Signal {
    ForceMute(String),
    Hand {
        raised: bool,
        timestamp: u64,
    },
    Reaction(String),
    SelectStream(VideoLayer),
    RequestOffer,
    SendOffer,
    Unshare,
    Offer(String),
    Answer(String),
    Candidate {
        line: u32,
        mid: String,
        candidate: String,
    },
    End,
    Mute {
        video: bool,
        muted: bool,
    },
    Restart,
}

pub struct Packet {
    pub screen: bool,
    pub peer: String,
    pub sid: String,
    pub signal: Signal,
}

pub struct Participant {
    pub id: String,
    pub name: String,
    /// An account or actor identifier can label a new peer, but cannot rename one.
    pub name_is_fallback: bool,
    pub flags: u64,
    pub permissions: Option<u64>,
}

pub enum Event {
    Members { full: bool, users: Vec<Participant> },
    Message(Packet),
    ForceMute(String),
    MuteRejected,
    ScreenRejected(String),
    End,
}

pub(super) fn valid_id(s: &str) -> bool {
    !s.is_empty() && s != "0" && s.len() <= 1024 && s.bytes().all(|c| c.is_ascii_graphic())
}

impl Packet {
    fn envelope(&self, me: &str) -> Value {
        let data = self.encode(me);
        let recipient = json!({"type":"session","sessionid":self.peer});
        if matches!(self.signal, Signal::ForceMute(_)) {
            json!({"id":"moderation","type":"control","control":{"recipient":recipient,"data":data["payload"]}})
        } else {
            let mut envelope =
                json!({"type":"message","message":{"recipient":recipient,"data":data}});
            if matches!(self.signal, Signal::SelectStream(_)) {
                envelope["id"] = json!("layer");
            }
            envelope
        }
    }

    pub(super) fn encode(&self, sender: &str) -> Value {
        let (kind, payload) = match &self.signal {
            Signal::Offer(sdp) => ("offer", json!({"type":"offer","sdp":sdp})),
            Signal::Answer(sdp) => ("answer", json!({"type":"answer","sdp":sdp})),
            Signal::Candidate {
                line,
                mid,
                candidate,
            } => (
                "candidate",
                json!({"candidate":{"candidate":candidate,"sdpMLineIndex":line,"sdpMid":mid}}),
            ),
            Signal::End => ("endOfCandidates", json!({})),
            Signal::ForceMute(id) => ("control", json!({"action":"forceMute","peerId":id})),
            Signal::Mute { video, muted } => (
                if *muted { "mute" } else { "unmute" },
                json!({"name":if *video{"video"}else{"audio"}}),
            ),
            Signal::Hand { raised, timestamp } => {
                ("raiseHand", json!({"state":raised,"timestamp":timestamp}))
            }
            Signal::Reaction(emoji) => ("reaction", json!({"reaction":emoji})),
            // Keep smooth motion even when reducing the spatial layer.
            Signal::SelectStream(layer) => (
                "selectStream",
                json!({"substream":*layer as u8,"temporal":VideoLayer::High as u8}),
            ),
            Signal::Restart => ("connectivityError", Value::Null),
            Signal::SendOffer => return json!({"type":"sendoffer","roomType":"screen"}),
            Signal::Unshare => {
                return json!({"type":"unshareScreen","roomType":"screen","to":self.peer,"sid":self.sid,"broadcaster":sender});
            }
            Signal::RequestOffer => return json!({"type":"requestoffer","roomType":"video"}),
        };
        let mut data = json!({"to":self.peer,"roomType":"video","type":kind,"payload":payload});
        if self.screen {
            data["roomType"] = json!("screen");
            if matches!(self.signal, Signal::Offer(_)) {
                data["broadcaster"] = json!(sender);
            }
        }
        if !self.sid.is_empty() {
            data["sid"] = json!(self.sid)
        }
        data
    }
}

fn message(data: &Value, peer: &str, me: &str) -> Option<Event> {
    let screen = data["roomType"] == "screen";
    if !valid_id(peer)
        || (!screen && data["roomType"] != "video")
        || data.get("to").is_some_and(|to| to != me)
    {
        return None;
    }
    let sid = data["sid"].as_str().unwrap_or("");
    if sid.len() > 1024 {
        return None;
    }
    let p = &data["payload"];
    let sdp = || {
        p["sdp"]
            .as_str()
            .filter(|s| s.len() <= 128 * 1024 && !s.contains('\0'))
            .map(str::to_owned)
    };
    let signal = match data["type"].as_str()? {
        "raiseHand" if !screen && sid.is_empty() => Signal::Hand {
            raised: p["state"].as_bool()?,
            timestamp: p["timestamp"].as_u64()?,
        },
        "reaction" if !screen && sid.is_empty() => {
            Signal::Reaction(p["reaction"].as_str().filter(|s| s.len() <= 64)?.into())
        }
        "offer" => Signal::Offer(sdp()?),
        "answer" => Signal::Answer(sdp()?),
        "candidate" => {
            let c = &p["candidate"];
            let line = c["sdpMLineIndex"].as_u64()?;
            let candidate = c["candidate"].as_str()?;
            if line > 15
                || candidate.len() > 4096
                || !candidate.starts_with("candidate:")
                || candidate.contains(['\r', '\n', '\0'])
            {
                return None;
            }
            Signal::Candidate {
                line: line as u32,
                mid: c["sdpMid"].as_str().unwrap_or("").into(),
                candidate: candidate.into(),
            }
        }
        "endOfCandidates" => Signal::End,
        "connectivityError" => Signal::Restart,
        "unshareScreen" if screen => Signal::Unshare,
        "mute" | "unmute" if !screen => Signal::Mute {
            video: match p["name"].as_str()? {
                "video" => true,
                "audio" => false,
                _ => return None,
            },
            muted: data["type"] == "mute",
        },
        _ => return None,
    };
    Some(Event::Message(Packet {
        screen,
        peer: peer.into(),
        sid: sid.into(),
        signal,
    }))
}

fn members(data: &Value, full: bool) -> Result<Event, ApiError> {
    let mut users = Vec::new();
    for u in data.as_array().ok_or_else(invalid)? {
        let Some(id) = u["sessionId"]
            .as_str()
            .or_else(|| u["sessionid"].as_str())
            .filter(|s| valid_id(s))
        else {
            continue;
        };
        let display = u["displayName"].as_str().filter(|s| !s.trim().is_empty());
        let name = display
            .or_else(|| {
                ["userId", "actorId"]
                    .into_iter()
                    .filter_map(|k| u[k].as_str())
                    .find(|s| !s.is_empty())
            })
            .unwrap_or_default();
        users.push(Participant {
            id: id.into(),
            name_is_fallback: display.is_none(),
            name: name.chars().take(100).collect(),
            flags: u["inCall"].as_u64().unwrap_or(0),
            permissions: u
                .get("participantPermissions")
                .map(|v| v.as_u64().unwrap_or(0)),
        });
    }
    Ok(Event::Members { full, users })
}

fn control(data: &Value) -> Option<Event> {
    let target = data["peerId"].as_str()?;
    (data["action"] == "forceMute" && valid_id(target)).then(|| Event::ForceMute(target.into()))
}

pub(super) fn internal(data: &Value, me: &str) -> Result<Vec<Event>, ApiError> {
    let mut events = Vec::new();
    let list = data.as_array().ok_or_else(invalid)?;
    let snapshot = list
        .last()
        .filter(|v| v["type"] == "usersInRoom")
        .ok_or_else(invalid)?;
    events.push(members(&snapshot["data"], true)?);
    for entry in list {
        if entry["type"] == "message"
            && let Some(data) = entry["data"]
                .as_str()
                .and_then(|s| serde_json::from_str::<Value>(s).ok())
            && data["to"] == me
            && let Some(from) = data["from"].as_str().filter(|s| valid_id(s))
        {
            if data["type"] == "control" {
                events.extend(control(&data["payload"]));
            } else if let Some(event) = message(&data, from, me) {
                events.push(event);
            }
        }
    }
    Ok(events)
}

pub(super) type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

async fn write(socket: &mut Socket, data: Value) -> Result<(), ApiError> {
    timeout(
        Duration::from_secs(8),
        socket.send(Message::text(data.to_string())),
    )
    .await
    .map_err(|_| lost())?
    .map_err(|_| lost())
}

// Control frames count as activity but never answer a signaling request.
async fn receive(socket: &mut Socket) -> Result<Option<Value>, ApiError> {
    match socket.next().await.ok_or_else(lost)?.map_err(|_| lost())? {
        Message::Text(s) => serde_json::from_str(&s).map(Some).map_err(|_| invalid()),
        Message::Ping(_) => {
            socket.flush().await.map_err(|_| lost())?;
            Ok(None)
        }
        Message::Pong(_) => Ok(None),
        _ => Err(lost()),
    }
}

async fn read(socket: &mut Socket) -> Result<Value, ApiError> {
    loop {
        if let Some(reply) = receive(socket).await? {
            return Ok(reply);
        }
    }
}

fn endpoint(server: &str) -> Result<Url, ApiError> {
    let mut url = Url::parse(server).map_err(|_| invalid())?;
    if !matches!(url.scheme(), "wss" | "https")
        || url.query().is_some()
        || url.fragment().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(invalid());
    }
    url.set_scheme("wss").map_err(|_| invalid())?;
    let path = url.path().trim_end_matches('/');
    if !path.ends_with("/spreed") {
        url.set_path(&format!("{path}/spreed"))
    }
    Ok(url)
}

pub(super) async fn open(call: &Call, settings: &SignalingSettings) -> Result<Channel, ApiError> {
    let mut stage = "hpb_endpoint";
    let result = timeout(Duration::from_secs(15), connect(call, settings, &mut stage)).await;
    result
        .map_err(|_| ApiError::timeout(stage))?
        .map_err(at(stage))
}

async fn connect(
    call: &Call,
    settings: &SignalingSettings,
    stage: &mut &'static str,
) -> Result<Channel, ApiError> {
    let url = endpoint(&settings.server)?;
    let host = url.host_str().ok_or_else(invalid)?.trim_matches(['[', ']']);
    *stage = "hpb_connect";
    let stream = TcpStream::connect((host, url.port_or_known_default().ok_or_else(invalid)?))
        .await
        .map_err(|_| lost())?;
    let config = WebSocketConfig::default()
        .max_message_size(Some(MAX_SIGNALING_RESPONSE_BYTES))
        .max_frame_size(Some(MAX_SIGNALING_RESPONSE_BYTES))
        .write_buffer_size(0);
    *stage = "hpb_websocket";
    let (socket, _) = client_async_tls_with_config(
        url.as_str(),
        stream,
        Some(config),
        call.client.websocket_connector(),
    )
    .await
    .map_err(|e| match e {
        WebSocketError::Http(response) => {
            ApiError::http("hpb_websocket", response.status().as_u16(), false)
        }
        WebSocketError::Tls(_) => {
            *stage = "hpb_tls";
            lost()
        }
        _ => lost(),
    })?;
    handshake(socket, call, settings, stage).await
}

async fn handshake(
    mut socket: Socket,
    call: &Call,
    settings: &SignalingSettings,
    stage: &mut &'static str,
) -> Result<Channel, ApiError> {
    *stage = "hpb_welcome";
    let welcome = read(&mut socket).await?;
    if welcome["type"] != "welcome" {
        return Err(invalid());
    }
    if !welcome["welcome"]["features"]
        .as_array()
        .is_some_and(|a| a.iter().any(|f| f == "mcu"))
    {
        *stage = "hpb_mcu";
        return Err(invalid());
    }
    let v2 = welcome["welcome"]["features"]
        .as_array()
        .is_some_and(|a| a.iter().any(|f| f == "hello-v2"));
    let token = |version: &str, key: &str| {
        settings
            .hello_auth_params
            .iter()
            .find(|p| p.version == version)?
            .parameters
            .get(key)
            .filter(|v| !v.is_empty())
    };
    *stage = "hpb_auth";
    // The settings parser stores a bare versioned credential under "value".
    let jwt = token("2.0", "token").or_else(|| token("2.0", "value"));
    let (version, params) = if let Some(token) = jwt.filter(|_| v2) {
        ("2.0", json!({"token":token}))
    } else {
        let ticket = token("1.0", "ticket").unwrap_or(&settings.ticket);
        if ticket.is_empty() {
            *stage = "hpb_auth_missing";
            return Err(invalid());
        }
        ("1.0", json!({"userid":settings.user_id,"ticket":ticket}))
    };
    let backend = format!(
        "{}/ocs/v2.php/apps/spreed/api/v3/signaling/backend",
        call.client.installation().as_str().trim_end_matches('/')
    );
    write(&mut socket,json!({"id":"1","type":"hello","hello":{"version":version,"auth":{"url":backend,"params":params}}})).await?;
    let hello = read(&mut socket).await?;
    if hello["type"] == "error" {
        *stage = match hello["error"]["code"].as_str() {
            Some("token_expired") => "hpb_auth_expired",
            Some("token_not_valid_yet") => "hpb_auth_early",
            Some("invalid_backend") => "hpb_auth_backend",
            Some("invalid_token") => "hpb_auth_token",
            _ => "hpb_auth_rejected",
        };
        return Err(invalid());
    }
    if hello["type"] != "hello" {
        return Err(invalid());
    }
    *stage = "hpb_identity";
    if hello["hello"]["userid"] != settings.user_id {
        return Err(invalid());
    }
    let identity = hello["hello"]["sessionid"]
        .as_str()
        .filter(|s| valid_id(s))
        .ok_or_else(invalid)?
        .to_owned();
    *stage = "hpb_room";
    write(
        &mut socket,
        json!({"id":"2","type":"room","room":{"roomid":call.token,"sessionid":call.session}}),
    )
    .await?;
    loop {
        let reply = read(&mut socket).await?;
        match reply["type"].as_str() {
            Some("room") if reply["room"]["roomid"] == call.token => break,
            Some("event") => continue,
            _ => return Err(invalid()),
        }
    }
    Ok(Channel {
        identity,
        // The authenticated server advertises the features of this session.
        simulcast: hello["hello"]["server"]["features"]
            .as_array()
            .is_some_and(|a| a.iter().any(|f| f == "simulcast")),
        socket: Some(socket),
    })
}

fn external(v: &Value, me: &str, token: &str) -> Result<Option<Event>, ApiError> {
    let e = &v["event"];
    let m = &v["message"];
    match v["type"].as_str() {
        Some("error") if v["id"] == "screen" || v["id"] == "layer" => Ok(None),
        Some("error") if v["id"] == "moderation" => Ok(Some(Event::MuteRejected)),
        Some("error")
            if v["id"]
                .as_str()
                .is_some_and(|id| id.starts_with("publish-")) =>
        {
            Ok(v["id"]
                .as_str()
                .and_then(|id| id.strip_prefix("publish-"))
                .map(|sid| Event::ScreenRejected(sid.into())))
        }
        Some("error")
            if v["id"] == "subscription"
                && matches!(
                    v["error"]["code"].as_str(),
                    Some("no_such_session" | "processing_failed" | "client_not_found")
                ) =>
        {
            Ok(None)
        }
        Some("bye" | "error") => Ok(Some(Event::End)),
        Some("room") if v["room"]["roomid"] != token => Ok(Some(Event::End)),
        Some("event")
            if e["target"] == "roomlist"
                && e["type"] == "disinvite"
                && e["disinvite"]["roomid"] == token =>
        {
            Ok(Some(Event::End))
        }
        Some("event") if e["target"] == "room" && e["type"] == "leave" => {
            // We cannot safely keep publishing if we cannot determine
            // whether the server removed our own session.
            let ids = e["leave"].as_array().ok_or_else(invalid)?;
            if !ids.iter().all(|id| id.as_str().is_some_and(valid_id)) {
                return Err(invalid());
            }
            if ids.iter().any(|id| id == me) {
                return Ok(Some(Event::End));
            }
            Ok(Some(Event::Members {
                full: false,
                users: ids
                    .iter()
                    .filter_map(Value::as_str)
                    .map(|id| Participant {
                        id: id.into(),
                        name: String::new(),
                        name_is_fallback: false,
                        flags: 0,
                        permissions: None,
                    })
                    .collect(),
            }))
        }
        Some("event") if e["target"] == "participants" && e["type"] == "update" => {
            let u = &e["update"];
            if u["roomid"] != token {
                return Ok(None);
            }
            if u["all"] == true && u["incall"] == 0 {
                return Ok(Some(Event::End));
            }
            if u["users"].is_array() {
                // A user who left the call can be absent from this snapshot
                // while their signaling session remains in the room.
                members(&u["users"], true).map(Some)
            } else if u["changed"].is_array() {
                members(&u["changed"], false).map(Some)
            } else {
                Ok(None)
            }
        }
        Some("control") => Ok(control(&v["control"]["data"])),
        Some("message") => Ok(message(
            &m["data"],
            m["sender"]["sessionid"].as_str().unwrap_or(""),
            me,
        )),
        _ => Ok(None),
    }
}

pub(super) async fn run(
    mut socket: Socket,
    me: &str,
    token: &str,
    mut outgoing: mpsc::Receiver<Packet>,
    incoming: mpsc::Sender<Vec<Event>>,
) -> Result<(), ApiError> {
    // Pause reads at one pending event, keeping writes and hangup live.
    let mut pending = None;
    let mut deadline = Box::pin(tokio::time::sleep(Duration::from_secs(90)));
    loop {
        tokio::select! {
            _=&mut deadline=>return Err(lost()),
            packet=outgoing.recv()=>{
                let Some(packet)=packet else {return write(&mut socket,json!({"type":"bye"})).await};
                let mut envelope=packet.envelope(me);
                if packet.screen {
                    envelope["id"]=if matches!(packet.signal,Signal::Offer(_)) {
                        json!(format!("publish-{}",packet.sid))
                    } else {json!("screen")};
                }
                if matches!(packet.signal,Signal::Unshare) {
                    // Notify viewers and close the publisher in the MCU.
                    write(&mut socket,json!({"id":"screen","type":"message","message":{
                        "recipient":{"type":"room"},"data":{"roomType":"screen","type":"unshareScreen"}
                    }})).await?;
                }
                if matches!(packet.signal,Signal::RequestOffer){envelope["id"]=json!("subscription");}
                write(&mut socket,envelope).await?;
            }
            slot=incoming.reserve(), if pending.is_some()=>{
                slot.map_err(|_|lost())?.send(pending.take().unwrap());
            }
            response=receive(&mut socket), if pending.is_none()=>{
                deadline.as_mut().reset(tokio::time::Instant::now()+Duration::from_secs(90));
                if let Some(value) = response? && let Some(event)=external(&value,me,token)? {
                    pending=Some(vec![event]);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn internal_snapshot_precedes_offers_and_foreign_messages_are_ignored() {
        let mut offer = json!({"from":"b","to":"a","roomType":"video","type":"offer","sid":"1","payload":{"sdp":"v=0"}});
        let first = offer.to_string();
        let mut v = vec![json!({"type":"message","data":first})];
        for to in [json!("c"), json!(42), Value::Null] {
            offer["to"] = to;
            v.push(json!({"type":"message","data":offer.to_string()}));
        }
        offer.as_object_mut().unwrap().remove("to");
        v.push(json!({"type":"message","data":offer.to_string()}));
        v.push(json!(
            {"type":"usersInRoom","data":[{"sessionId":"b","inCall":7}]}));
        let v = Value::Array(v);
        assert!(matches!(
            internal(&v, "a").unwrap().as_slice(),
            [
                Event::Members { full: true, .. },
                Event::Message(Packet {
                    signal: Signal::Offer(_),
                    ..
                })
            ]
        ));
    }
    #[test]
    fn screen_signals_keep_their_own_room_and_identity() {
        let mut p = Packet {
            peer: "b".into(),
            screen: true,
            sid: "1".into(),
            signal: Signal::Offer("v=0".into()),
        };
        let offer = p.encode("a");
        assert_eq!(offer["broadcaster"], "a");
        assert!(matches!(
            message(&offer, "a", "b"),
            Some(Event::Message(Packet {
                screen: true,
                signal: Signal::Offer(_),
                ..
            }))
        ));
        assert!(message(&offer, "a", "other").is_none());
        p.signal = Signal::Unshare;
        let mut stop = p.encode("a");
        assert!(matches!(
            message(&stop, "a", "b"),
            Some(Event::Message(Packet {
                signal: Signal::Unshare,
                ..
            }))
        ));
        assert_eq!(stop["sid"], "1");
        assert_eq!(stop["broadcaster"], "a");
        assert!(stop.get("payload").is_none());
        stop["roomType"] = json!("video");
        assert!(message(&stop, "a", "b").is_none());
    }

    #[test]
    fn hands_and_reactions_are_call_signals_without_a_media_session() {
        let mut packet = Packet {
            screen: false,
            peer: "b".into(),
            sid: String::new(),
            signal: Signal::Hand {
                raised: true,
                timestamp: 123,
            },
        };
        let mut data = packet.encode("a");
        assert!(matches!(
            message(&data, "a", "b"),
            Some(Event::Message(Packet {
                signal: Signal::Hand {
                    raised: true,
                    timestamp: 123
                },
                ..
            }))
        ));
        data["roomType"] = json!("screen");
        assert!(message(&data, "a", "b").is_none());
        packet.signal = Signal::Reaction("👍".into());
        assert!(
            matches!(message(&packet.encode("a"),"a","b"),Some(Event::Message(Packet{signal:Signal::Reaction(emoji),..})) if emoji=="👍")
        );
    }

    #[test]
    fn moderator_mute_uses_the_server_control_channel() {
        let p = Packet {
            screen: false,
            sid: String::new(),
            peer: "bob".into(),
            signal: Signal::ForceMute("ann".into()),
        };
        assert_eq!(p.encode("me")["type"], "control");
        let v = p.envelope("me");
        assert_eq!(v["type"], "control");
        assert_eq!(v["control"]["recipient"]["sessionid"], "bob");
        assert_eq!(v["control"]["data"]["peerId"], "ann");
        assert!(v.get("message").is_none());
    }

    #[test]
    fn mute_is_scoped_to_a_known_track() {
        let mut m = json!({"roomType":"video","type":"mute","payload":{"name":"screen"}});
        assert!(message(&m, "a", "b").is_none());
        m["payload"]["name"] = json!("audio");
        assert!(matches!(
            message(&m, "a", "b"),
            Some(Event::Message(Packet {
                signal: Signal::Mute {
                    video: false,
                    muted: true
                },
                ..
            }))
        ));
    }

    #[test]
    fn hpb_uses_authenticated_sender_and_exact_room() {
        // The MCU can omit "to" in an answer. An explicit recipient must still match.
        let mut m = json!({"type":"message","message":{"sender":{"sessionid":"real"},"data":{"from":"fake","roomType":"video","type":"answer","payload":{"sdp":"v=0"}}}});
        assert!(
            matches!(external(&m,"me","room").unwrap(),Some(Event::Message(Packet{peer,..})) if peer=="real")
        );
        for to in [Value::Null, json!(42), json!("someone-else")] {
            m["message"]["data"]["to"] = to;
            assert!(external(&m, "me", "room").unwrap().is_none());
        }
        let m = json!({"type":"event","event":{"target":"participants","type":"update","update":{"roomid":"other","all":true,"incall":0}}});
        assert!(external(&m, "me", "room").unwrap().is_none());
        assert!(matches!(
            external(&m, "me", "other").unwrap(),
            Some(Event::End)
        ));
        assert_eq!(
            endpoint("https://signal.invalid/base/").unwrap().as_str(),
            "wss://signal.invalid/base/spreed"
        );
        for bad in [
            "ws://signal.invalid",
            "wss://user@signal.invalid",
            "https://signal.invalid/?token=x",
        ] {
            assert!(endpoint(bad).is_err());
        }
    }
    #[test]
    fn simulcast_targets_the_video_subscription_and_rejection_is_optional() {
        let packet = Packet {
            peer: "camera".into(),
            sid: "sub".into(),
            screen: false,
            signal: Signal::SelectStream(VideoLayer::High),
        };
        assert_eq!(
            packet.envelope("me"),
            json!({
                "id":"layer","type":"message","message":{
                    "recipient":{"type":"session","sessionid":"camera"},
                    "data":{"type":"selectStream","to":"camera","roomType":"video","sid":"sub",
                        "payload":{"substream":2,"temporal":2}}
                }
            })
        );
        let error = json!({"type":"error","id":"layer","error":{"code":"processing_failed"}});
        assert!(external(&error, "me", "room").unwrap().is_none());
        assert!(matches!(
            external(&json!({"type":"error"}), "me", "room").unwrap(),
            Some(Event::End)
        ));
    }

    #[test]
    fn moderator_control_retains_target_and_rejection_is_nonfatal() {
        let data = json!({"to":"me","type":"control","roomType":"video","payload":{"action":"forceMute","peerId":"me"},"from":"peer"});
        let fake = json!({"type":"message","message":{"sender":{"sessionid":"peer"},"data":data}});
        assert!(external(&fake, "me", "room").unwrap().is_none());
        let control = json!({"type":"control","control":{"data":data["payload"]}});
        let error = json!({"type":"error","id":"moderation"});
        assert!(matches!(
            external(&error, "me", "room").unwrap(),
            Some(Event::MuteRejected)
        ));
        assert!(matches!(
            external(&control, "other", "room").unwrap(),
            Some(Event::ForceMute(target)) if target == "me"
        ));
        let plain =
            json!([{"type":"message","data":data.to_string()},{"type":"usersInRoom","data":[]}]);
        assert!(matches!(
            internal(&plain, "me").unwrap().last(),
            Some(Event::ForceMute(target)) if target == "me"
        ));
    }
    #[test]
    fn hpb_distinguishes_snapshots_from_changes_and_room_departures() {
        let mut update = json!({"type":"event","event":{"type":"update","target":"participants","update":{"roomid":"r","changed":[{"sessionid":"listener","inCall":0}]}}});
        assert!(
            matches!(external(&update,"me","r").unwrap(),Some(Event::Members{full:false,users}) if users[0].id=="listener" && users[0].flags == 0)
        );
        update["event"]["update"]["users"] = json!([{"sessionId":"me","inCall":7}]);
        assert!(
            matches!(external(&update,"me","r").unwrap(),Some(Event::Members{full:true,users}) if users.len()==1 && users[0].id=="me")
        );
        for value in [json!("me"), json!(["listener", null])] {
            let malformed =
                json!({"type":"event","event":{"target":"room","type":"leave","leave":value}});
            assert!(external(&malformed, "me", "r").is_err());
        }
        let leave =
            json!({"type":"event","event":{"target":"room","type":"leave","leave":["listener"]}});
        assert!(
            matches!(external(&leave,"me","r").unwrap(),Some(Event::Members{full:false,users}) if users[0].flags==0)
        );
        assert!(matches!(
            external(&leave, "listener", "r").unwrap(),
            Some(Event::End)
        ));
    }
    #[test]
    fn account_ids_are_distinguished_from_display_names() {
        let data = json!([{"sessionId":"alice","displayName":"Ada","userId":"a"},
                          {"sessionId":"bob","userId":"b"},{"sessionId":"carol","actorId":"c"}]);
        let Event::Members { users, .. } = members(&data, false).unwrap() else {
            panic!()
        };
        assert_eq!(
            users
                .iter()
                .map(|u| (u.name.as_str(), u.name_is_fallback))
                .collect::<Vec<_>>(),
            [("Ada", false), ("b", true), ("c", true)]
        );
    }

    #[test]
    fn call_encryption_follows_the_feature_even_when_config_is_omitted() {
        for (call, expected) in [
            (json!({}), true),
            (json!({"end-to-end-encryption":true}), true),
            (json!({"end-to-end-encryption":false}), false),
        ] {
            let caps = parse::parse_capabilities_payload(Some(
                json!({"capabilities":{"spreed":{"features":["call-end-to-end-encryption"],"config":{"call":call}}}}),
            ));
            assert_eq!(caps.call.end_to_end_encryption, expected);
        }
    }
    #[tokio::test]
    async fn hpb_burst_waits_for_the_consumer_and_still_accepts_hangup() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = async {
            let stream = listener.accept().await.unwrap().0;
            tokio_tungstenite::accept_async(MaybeTlsStream::Plain(stream))
                .await
                .unwrap()
        };
        let client = async {
            tokio_tungstenite::client_async(
                format!("ws://{addr}/spreed"),
                MaybeTlsStream::Plain(TcpStream::connect(addr).await.unwrap()),
            )
            .await
            .unwrap()
            .0
        };
        let (mut server, client) = tokio::join!(server, client);
        for id in 0..66 {
            write(
                &mut server,
                json!({"type":"error","id":format!("publish-{id}")}),
            )
            .await
            .unwrap();
        }
        let (out, outgoing) = mpsc::channel(1);
        let (incoming, mut events) = mpsc::channel(32);
        let transport = run(client, "me", "room", outgoing, incoming);
        tokio::pin!(transport);
        timeout(Duration::from_secs(3), async {
            for id in 0..33 {
                tokio::select! {
                    biased;
                    _ = &mut transport => panic!("transport ended during a burst"),
                    batch = events.recv() => assert!(matches!(batch.unwrap().as_slice(),
                        [Event::ScreenRejected(sid)] if *sid == id.to_string())),
                }
            }
            // Stop consuming while another full queue is pending.
            drop(out);
            transport.await.unwrap();
            assert_eq!(read(&mut server).await.unwrap()["type"], "bye");
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn hpb_handshake_keeps_http_and_signaling_identities_separate() {
        check_room_handshake(None, true).await;
        for rejection in [None, Some("hpb_room"), Some("hpb_auth_expired")] {
            check_room_handshake(rejection, false).await;
        }
    }

    async fn check_room_handshake(rejection: Option<&'static str>, simulcast: bool) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let stream = listener.accept().await.unwrap().0;
            let mut socket = tokio_tungstenite::accept_async(MaybeTlsStream::Plain(stream))
                .await
                .unwrap();
            write(
                &mut socket,
                json!({"type":"welcome","welcome":{"features":["mcu","hello-v2","simulcast"]}}),
            )
            .await
            .unwrap();
            let hello = read(&mut socket).await.unwrap();
            assert_eq!(hello["hello"]["version"], "2.0");
            assert_eq!(
                hello["hello"]["auth"]["params"],
                json!({"token":"test-token"})
            );
            assert_eq!(
                hello["hello"]["auth"]["url"],
                "https://cloud.invalid/nc/ocs/v2.php/apps/spreed/api/v3/signaling/backend"
            );
            // The server can check liveness before answering the client's hello.
            socket
                .send(Message::Ping(b"qa".to_vec().into()))
                .await
                .unwrap();
            let pong = timeout(Duration::from_secs(2), socket.next())
                .await
                .unwrap();
            assert!(matches!(pong, Some(Ok(Message::Pong(data))) if data == b"qa"[..]));
            if rejection == Some("hpb_auth_expired") {
                write(&mut socket, json!({"type":"error","error":{"code":"token_expired","message":"private details"}})).await.unwrap();
                return;
            }
            let mut hello = json!({"type":"hello","hello":{"userid":"alice","sessionid":"signal"}});
            if simulcast {
                hello["hello"]["server"] = json!({"features":["mcu","simulcast"]});
            }
            write(&mut socket, hello).await.unwrap();
            let room = read(&mut socket).await.unwrap();
            assert_eq!(room["room"], json!({"roomid":"room","sessionid":"php"}));
            let reply = if rejection == Some("hpb_room") {
                json!({"type":"error","error":{"message":"private details"}})
            } else {
                json!({"type":"room","room":{"roomid":"room"}})
            };
            write(&mut socket, reply).await.unwrap();
        });
        let call = Call {
            client: Client::for_server("https://cloud.invalid/nc").unwrap(),
            token: "room".into(),
            session: "php".into(),
            join_attempted: false,
            joined: false,
        };
        let key = if rejection.is_some() {
            "value"
        } else {
            "token"
        };
        let settings = SignalingSettings {
            user_id: "alice".into(),
            hello_auth_params: vec![crate::SignalingHelloAuthParameter {
                version: "2.0".into(),
                parameters: BTreeMap::from([(key.into(), "test-token".into())]),
            }],
            ..Default::default()
        };
        let socket = tokio_tungstenite::client_async(
            format!("ws://{addr}/spreed"),
            MaybeTlsStream::Plain(TcpStream::connect(addr).await.unwrap()),
        )
        .await
        .unwrap()
        .0;
        let mut stage = "";
        let result = handshake(socket, &call, &settings, &mut stage).await;
        if let Some(expected) = rejection {
            assert_eq!(stage, expected);
            let error = result.err().unwrap();
            assert!(!error.message.contains("private details"));
        } else {
            let channel = result.unwrap();
            assert_eq!(channel.identity, "signal");
            assert_eq!(channel.simulcast, simulcast);
        }
        server.await.unwrap();
    }
}
