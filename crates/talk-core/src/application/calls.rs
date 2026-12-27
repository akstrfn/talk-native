//! A login owns at most one call. Only this worker decides who may receive
//! media. The host supplies capture, peer connections and rendered frames.
mod incoming;
mod screens;
use super::{Application, Login};
pub(crate) use incoming::Inbox;
use screens::Screens;
pub use screens::{Sharing, screen_key};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;
pub use talk_api::client::calls::MeetingAction;
use talk_api::{
    ApiError, Conversation, SignalingSettings,
    client::calls::{Call, Channel, Event, Packet, Participant, Signal, VideoLayer},
};
use tokio::{
    sync::{mpsc, watch},
    time::{Instant, interval},
};

pub type Failure = &'static str;
const AUTH: Failure = "Your login expired.";
const LOST: Failure = "The call connection was lost. Join again to reconnect.";
const ACCESS: Failure = "Call permissions changed. Check the conversation and join again.";
const BUSY: Failure = "Another device is active. Switch here to disconnect that session.";
const LIMIT: usize = 8;

#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub struct Devices {
    pub mic: bool,
    pub camera: bool,
}
impl Devices {
    fn flags(self) -> u8 {
        1 | (u8::from(self.mic) * 2) | (u8::from(self.camera) * 4)
    }
    fn allowed(self, permissions: u64) -> bool {
        (!self.mic || permissions & 16 != 0) && (!self.camera || permissions & 32 != 0)
    }
}
#[derive(Clone, Copy, Default)]
pub struct Options {
    pub silent: bool,
    /// OS-authorized routes that can be enabled during this call, including
    /// devices the user has chosen to mute before joining.
    pub available: Devices,
    pub devices: Devices,
    pub consent: bool,
    pub force: bool,
}

#[derive(Clone, PartialEq)]
pub struct Setup {
    pub can_silence: bool,
    pub can_raise: bool,
    pub reactions: Arc<[String]>,
    pub generation: u64,
    pub token: String,
    pub title: String,
    pub allowed: Devices,
    pub consent: bool,
    pub recording: bool,
    pub joining: bool,
    pub invitation: Option<u64>,
    started: Option<i64>,
}

fn consent(mode: i32, room: &Conversation) -> Option<bool> {
    match (mode, room.recording_consent) {
        (0, _) => Some(false),
        (1, _) => Some(true),
        (2, 0) => Some(false),
        (2, 1) => Some(true),
        _ => None,
    }
}

fn call_mode(caps: &talk_api::Capabilities) -> Option<i32> {
    let c = &caps.call;
    (c.enabled && !c.end_to_end_encryption).then_some(c.recording_consent_mode)
}

fn permitted(r: &Conversation) -> bool {
    r.read_only_state == 0 && (r.can_start_call || r.has_active_call)
}

impl Login {
    pub fn call_setup(&self) -> Option<Setup> {
        let s = self.session();
        self.setup_for(s.ready_conversation()?, None)
    }

    /// Preview and Join must use the same authorization snapshot.
    pub fn setup_is_current(&self, setup: &Setup) -> bool {
        let current = match setup.invitation {
            Some(id) => self.incoming_setup(id),
            None => self.call_setup(),
        };
        current.as_ref() == Some(setup)
    }

    fn setup_for(&self, r: &Conversation, invitation: Option<u64>) -> Option<Setup> {
        let s = self.session();
        let caps = s.capabilities()?;
        let mode = call_mode(caps)?;
        if !self.ready || !permitted(r) || self.call.is_some() {
            return None;
        }
        Some(Setup {
            can_silence: !r.has_active_call
                && matches!(r.room_type, 2 | 3)
                && caps.supports("silent-call"),
            can_raise: caps.supports("raise-hand"),
            reactions: caps
                .call
                .supported_reactions
                .iter()
                .filter(|s| !s.is_empty() && s.len() <= 64 && !s.chars().any(char::is_control))
                .take(32)
                .cloned()
                .collect(),
            generation: self.generation,
            token: r.token.clone(),
            title: r.display_name.clone(),
            allowed: Devices {
                mic: r.permissions & 16 != 0,
                camera: r.permissions & 32 != 0,
            },
            consent: consent(mode, r)?,
            recording: matches!(r.call_recording, 1..=4),
            joining: r.has_active_call,
            invitation,
            started: r.call_start_time,
        })
    }
}

pub enum Command {
    ConnectScreen {
        attempt: u64,
        offer: Option<String>,
    },
    ScreenRemote {
        attempt: u64,
        signal: Signal,
    },
    RemoveScreen(u64),
    Connect {
        peer: String,
        attempt: u64,
        publish: bool,
        subscribe: bool,
        offer: Option<String>,
    },
    Remote {
        peer: String,
        signal: Signal,
    },
    Remove(String),
}

pub enum MediaEvent {
    Unavailable(Devices),
    Sharing(Sharing),
    Ready,
    Connection { attempt: u64, connected: bool },
    Interrupted { attempt: u64 },
    Send { attempt: u64, signal: Signal },
    Failed(Failure),
}

pub struct Media {
    pub screen: watch::Receiver<bool>,
    pub settings: SignalingSettings,
    pub allowed: Devices,
    pub devices: watch::Receiver<Devices>,
    pub commands: mpsc::Receiver<Command>,
    pub events: mpsc::Sender<MediaEvent>,
    pub stopped: watch::Receiver<bool>,
}

#[derive(Clone, PartialEq)]
pub enum Phase {
    Connecting,
    StartingMedia,
    Joining,
    Waiting,
    Negotiating,
    Connected,
    Conflict,
    Ended(String),
}

#[derive(Clone)]
pub struct Status {
    pub can_end: bool,
    pub can_mute: bool,
    pub can_record: bool,
    pub meeting_note: &'static str,
    pub changing: bool,
    pub joined: bool,
    pub raised: bool,
    pub reaction: String,
    pub can_share: bool,
    pub sharing: Sharing,
    pub phase: Phase,
    pub recording: bool,
    pub devices: Devices,
    pub participants: Arc<[ParticipantStatus]>,
}

#[derive(PartialEq, Eq)]
pub struct ParticipantStatus {
    pub raised: bool,
    pub reaction: String,
    pub screen: bool,
    pub id: String,
    pub name: String,
    pub devices: Devices,
    pub connecting: bool,
}
pub enum Gesture {
    Mute(String),
    ToggleHand,
    React(String),
}

#[derive(Clone, Copy)]
enum Meeting {
    Ready,
    Pending(MeetingAction),
    Note(&'static str),
}

fn meeting_result(
    action: MeetingAction,
    result: Result<(), ApiError>,
) -> Result<Option<&'static str>, String> {
    match result {
        Ok(()) if action == MeetingAction::EndForEveryone => Ok(None),
        Ok(()) if action == MeetingAction::StopRecording => Ok(Some("Recording stop requested.")),
        Ok(()) => Ok(Some("Recording start requested.")),
        Err(e) if api("Meeting control", e.clone()) == AUTH => Err(AUTH.into()),
        Err(_) => Ok(Some(
            "Talk could not confirm the change. Check the call status.",
        )),
    }
}

#[derive(PartialEq, Eq)]
pub enum VideoLayout {
    Grid,
    Focus(String),
    Thumbnails,
}

pub(super) struct Active {
    // Only the already joined call can bridge a settings refresh. Check
    // consent against the live room even while the new mode is pending.
    refresh_mode: Option<i32>,
    layout: watch::Sender<VideoLayout>,
    meeting_start: std::sync::OnceLock<i64>,
    meeting: watch::Sender<Meeting>,
    gestures: mpsc::Sender<Gesture>,
    screen: watch::Sender<bool>,
    setup: Setup,
    status: watch::Receiver<Status>,
    stop: watch::Sender<bool>,
    devices: watch::Sender<Devices>,
}

impl Active {
    pub(super) fn refresh_permissions(
        &mut self,
        previous: Option<&talk_api::Capabilities>,
        refreshing: bool,
    ) {
        if !refreshing || !self.status.borrow().joined {
            self.refresh_mode = None;
        } else if let Some(previous) = previous {
            self.refresh_mode = call_mode(previous);
        }
    }
}

impl Application {
    pub fn start_call(
        &mut self,
        setup: Setup,
        options: Options,
        media: impl FnOnce(Media) -> tokio::task::JoinHandle<()> + Send + 'static,
    ) -> bool {
        let Some(login) = &mut self.login else {
            return false;
        };
        let allowed = Devices {
            mic: setup.allowed.mic && options.available.mic,
            camera: setup.allowed.camera && options.available.camera,
        };
        if !login.setup_is_current(&setup)
            || (options.silent && !setup.can_silence)
            || setup.consent != options.consent
            || (options.devices.mic && !allowed.mic)
            || (options.devices.camera && !allowed.camera)
        {
            return false;
        }
        let Some(client) = login.driver.client() else {
            return false;
        };
        let (stop, mut stopped) = watch::channel(false);
        let (devices, toggles) = watch::channel(options.devices);
        let control = devices.clone();
        let (meeting, mut requests) = watch::channel(Meeting::Ready);
        let reply = meeting.clone();
        let (gestures, actions) = mpsc::channel(4);
        let (layout, view_layout) = watch::channel(VideoLayout::Grid);
        let can_raise = setup.can_raise;
        let reactions = setup.reactions.clone();
        let (screen, request) = watch::channel(false);
        let sharing = screen.clone();
        let recording = setup.recording;
        let joining = setup.joining;
        let started = setup.started;
        let invitation = setup.invitation;
        let (status, view) = watch::channel(Status {
            can_end: false,
            can_mute: false,
            can_record: false,
            meeting_note: "",
            changing: false,
            joined: false,
            raised: false,
            reaction: String::new(),
            can_share: false,
            sharing: Sharing::Idle,
            phase: Phase::Connecting,
            recording: false,
            devices: options.devices,
            participants: Arc::default(),
        });
        let token = setup.token.clone();
        let mode = login
            .session()
            .capabilities()
            .unwrap()
            .call
            .recording_consent_mode;
        let task = async move {
            let Ok(mut call) = client.call(&token) else {
                status.send_modify(|s| s.phase = Phase::Ended(ACCESS.into()));
                return false;
            };
            let (shutdown, media_stop) = watch::channel(false);
            let mut worker = None;
            let run = async {
                if let Some(id) = invitation {
                    let invites = client
                        .call_invitations()
                        .await
                        .map_err(|e| api("Call invitation", e))?;
                    if !invites.iter().any(|i| i.id == id && i.token == token) {
                        return Err("The call invitation is no longer active.".into());
                    }
                }
                let room = call
                    .activate(options.force)
                    .await
                    .map_err(|e| api("Conversation activation", e))?
                    .ok_or(BUSY)?;
                if joining
                    && (!room.has_active_call
                        || started.is_some_and(|t| room.call_start_time != Some(t)))
                {
                    return Err("The call ended while you were choosing devices.".into());
                }
                if !permitted(&room)
                    || !allowed.allowed(room.permissions as u64)
                    || consent(mode, &room) != Some(options.consent)
                    || (matches!(room.call_recording, 1..=4) && !recording)
                {
                    return Err(ACCESS.into());
                }
                let settings = call
                    .settings()
                    .await
                    .map_err(|e| api("Talk signaling settings", e))?;
                let channel = call
                    .connect(&settings)
                    .await
                    .map_err(|e| api("Signaling setup", e))?;
                let (commands, rx) = mpsc::channel(128);
                let (events, mut incoming) = mpsc::channel(128);
                let external = settings.signaling_mode == "external";
                status.send_modify(|s| s.phase = Phase::StartingMedia);
                worker = Some(media(Media {
                    screen: request,
                    settings,
                    allowed,
                    devices: toggles.clone(),
                    commands: rx,
                    events,
                    stopped: media_stop,
                }));
                match tokio::time::timeout(Duration::from_secs(12), incoming.recv()).await {
                    Ok(Some(MediaEvent::Ready)) => {}
                    Ok(Some(MediaEvent::Failed(msg))) => return Err(msg.into()),
                    _ => return Err("Call media did not start in time.".into()),
                }
                status.send_modify(|s| s.phase = Phase::Joining);
                call.join_with_notifications(allowed.flags(), options.consent, !options.silent)
                    .await
                    .map_err(|e| api("Joining the Talk call", e))?;
                let (out, tx) = mpsc::channel(128);
                let mut peers = Peers {
                    layout: view_layout,
                    actions,
                    can_raise,
                    reactions,
                    local: Feedback::default(),
                    screens: Screens::new(room.permissions & 64 != 0, sharing),
                    allowed,
                    me: channel.identity.clone(),
                    external,
                    peers: BTreeMap::new(),
                    out,
                    commands,
                    devices: options.devices,
                    status: &status,
                    sequence: 0,
                    seen_self: false,
                    meeting: reply.clone(),
                };
                let manage = async {
                    loop {
                        requests.changed().await.map_err(|_| LOST)?;
                        let request = *requests.borrow_and_update();
                        let Meeting::Pending(action) = request else {
                            continue;
                        };
                        let Some(note) = meeting_result(action, call.moderate(action).await)?
                        else {
                            return Ok(());
                        };
                        reply.send_replace(Meeting::Note(note));
                    }
                };
                tokio::select! {
                    result=peers.run(&call,channel,tx,&mut incoming,toggles,control)=>result,
                    result=manage=>result,
                }
            };
            let phase = tokio::select! {
                biased;
                _ = stopped.changed() => Phase::Ended(String::new()),
                result = run => match result {
                    Err(e) if e == BUSY => Phase::Conflict,
                    Err(e) => Phase::Ended(e),
                    Ok(()) => Phase::Ended(String::new()),
                }
            };
            shutdown.send_replace(true);
            let expired = matches!(&phase, Phase::Ended(e) if e == AUTH);
            status.send_modify(|s| s.phase = phase);
            tokio::join!(call.leave(), async {
                if let Some(worker) = worker {
                    let _ = worker.await;
                }
            });
            expired
        };
        if login.driver.call(stop.clone(), task).is_err() {
            return false;
        }
        login.call = Some(Active {
            refresh_mode: None,
            layout,
            meeting_start: Default::default(),
            meeting,
            gestures,
            screen,
            setup: Setup { allowed, ..setup },
            status: view,
            stop,
            devices,
        });
        true
    }

    pub fn end_call(&mut self) {
        if let Some(active) = self.login.as_mut().and_then(|l| l.call.take()) {
            active.screen.send_replace(false);
            active.stop.send_replace(true);
        }
    }

    pub fn call_layout(&self, layout: VideoLayout) {
        if let Some(active) = self.login().and_then(|l| l.call.as_ref()) {
            active.layout.send_replace(layout);
        }
    }

    pub fn meeting_action(&mut self, action: MeetingAction) {
        let Some(status) = self.call_status() else {
            return;
        };
        if !status.allows(action) {
            return;
        }
        if let Some(active) = self.login().and_then(|l| l.call.as_ref()) {
            active.meeting.send_replace(Meeting::Pending(action));
        }
    }

    pub fn call_gesture(&mut self, gesture: Gesture) {
        if self
            .login()
            .is_none_or(|l| l.session().capabilities().is_none())
        {
            return;
        }
        if let Gesture::Mute(target) = &gesture
            && !self.call_status().is_some_and(|s| {
                s.can_mute
                    && s.participants
                        .iter()
                        .any(|p| &p.id == target && !p.screen && p.devices.mic)
            })
        {
            return;
        }
        if let Some(active) = self.login().and_then(|l| l.call.as_ref()) {
            let _ = active.gestures.try_send(gesture);
        }
    }

    pub fn toggle_screen_share(&self) {
        let Some(login) = self.login() else { return };
        let Some(active) = &login.call else { return };
        let status = active.status.borrow();
        let permitted = status.can_share
            && login.session().capabilities().is_some()
            && login
                .session()
                .room(&active.setup.token)
                .is_some_and(|r| r.permissions & 64 != 0 && r.read_only_state == 0);
        active.screen.send_modify(|on| {
            *on =
                !*on && permitted && !matches!(status.sharing, Sharing::Selecting | Sharing::Active)
        });
    }

    pub fn toggle_call_device(&self, camera: bool) {
        if let Some(login) = self.login()
            && let Some(active) = login.call.as_ref()
            && if camera {
                active.setup.allowed.camera
            } else {
                active.setup.allowed.mic
            }
        {
            let enable = login.session().capabilities().is_some();
            active.devices.send_modify(|d| {
                if camera {
                    d.camera = enable && !d.camera
                } else {
                    d.mic = enable && !d.mic
                }
            });
        }
    }

    pub fn call_status(&mut self) -> Option<Status> {
        let login = self.login.as_ref()?;
        let active = login.call.as_ref()?;
        let mut status = active.status.borrow().clone();
        match *active.meeting.borrow() {
            Meeting::Ready => {}
            Meeting::Pending(_) => {
                status.changing = true;
                status.meeting_note = "Waiting for Talk…";
            }
            Meeting::Note(note) => status.meeting_note = note,
        }
        status.devices = *active.devices.borrow();
        let access = {
            let s = login.session();
            let caps = s.capabilities();
            let mode = match caps {
                Some(caps) => call_mode(caps),
                None if status.joined && login.settings_pending() => active.refresh_mode,
                None => None,
            };
            s.accessible(&active.setup.token)
                && s.room(&active.setup.token).is_some_and(|r| {
                    status.can_share &= r.permissions & 64 != 0;
                    if !status.can_share && *active.screen.borrow() {
                        active.screen.send_replace(false);
                    }
                    status.recording = matches!(r.call_recording, 1..=4);
                    status.can_end = status.joined
                        && caps.is_some()
                        && same_meeting(
                            &active.meeting_start,
                            active.setup.joining,
                            active.setup.started,
                            r,
                        )
                        && matches!(r.room_type, 2 | 3)
                        && super::operations::moderator(&r.participant_type);
                    status.can_mute =
                        status.can_end && caps.is_some_and(|c| c.supports("force-mute"));
                    status.can_record &= status.can_end
                        && caps.is_some_and(|c| {
                            c.call.recording_enabled && c.supports("recording-v1")
                        });
                    r.read_only_state == 0
                        && active.setup.allowed.allowed(r.permissions as u64)
                        && mode.and_then(|m| consent(m, r)) == Some(active.setup.consent)
                })
        };
        if !access {
            status.phase = Phase::Ended(ACCESS.into());
        }
        if matches!(status.phase, Phase::Conflict | Phase::Ended(_)) {
            self.end_call();
        }
        Some(status)
    }
}

// A room token outlives a meeting. Pin the first confirmed start of a
// locally started call and never reuse a confirmation in a later meeting.
fn same_meeting(
    bound: &std::sync::OnceLock<i64>,
    joining: bool,
    started: Option<i64>,
    room: &Conversation,
) -> bool {
    let Some(current) = room
        .call_start_time
        .filter(|t| *t > 0 && room.has_active_call)
    else {
        return false;
    };
    if joining && started != Some(current) {
        return false;
    }
    *bound.get_or_init(|| current) == current
}

impl Status {
    fn allows(&self, action: MeetingAction) -> bool {
        self.joined
            && !self.changing
            && match action {
                MeetingAction::EndForEveryone => self.can_end,
                MeetingAction::StopRecording => self.can_record && self.recording,
                MeetingAction::RecordAudio | MeetingAction::RecordVideo => {
                    self.can_record && !self.recording
                }
            }
    }
}

fn api(stage: &str, e: ApiError) -> String {
    // An HPB rejection concerns the signaling ticket, never the Talk login.
    if !e.operation.starts_with("hpb_")
        && (e.category == talk_api::ErrorCategory::AuthenticationFailed
            || e.http_status == Some(401)
            || e.ocs_status == Some(401))
    {
        return AUTH.into();
    }
    let stage = match e.operation {
        "hpb_endpoint" => return "The HPB signaling address is invalid.".into(),
        "hpb_connect" => "HPB connection",
        "hpb_tls" => "HPB TLS handshake",
        "hpb_websocket" => "HPB WebSocket upgrade",
        "hpb_welcome" => "HPB welcome",
        "hpb_mcu" => return "The HPB did not advertise media support.".into(),
        "hpb_auth" => "HPB authentication",
        "hpb_auth_missing" => return "Talk provided no compatible HPB token or ticket.".into(),
        "hpb_auth_expired" => return "The HPB signaling token expired. Try joining again.".into(),
        "hpb_auth_early" => return "The HPB signaling token is not valid yet.".into(),
        "hpb_auth_backend" => return "The HPB rejected the Talk server address.".into(),
        "hpb_auth_token" => return "The HPB rejected the signaling token.".into(),
        "hpb_auth_rejected" => return "The HPB rejected the authentication request.".into(),
        "hpb_identity" => "HPB session verification",
        "hpb_room" => "Joining the HPB room",
        "signal_poll" => "Receiving Talk signaling",
        "signal_send" => "Sending Talk signaling",
        _ => stage,
    };
    if e.http_status == Some(412) && !e.operation.starts_with("hpb_") {
        return "The lobby is closed. Wait for a moderator and try again.".into();
    }
    // Keep diagnostics independent of exception text and server payloads.
    let detail = match (e.ocs_status, e.http_status) {
        (Some(code), _) => format!("OCS {code}"),
        (_, Some(code)) => format!("HTTP {code}"),
        _ => e.category.name().replace('_', " "),
    };
    format!("{stage} failed ({detail}).")
}

#[derive(Default)]
struct Track {
    advertised: bool,
    enabled: Option<bool>,
}

impl Track {
    fn update(&mut self, advertised: bool) {
        // A dropped track supersedes an unmute. Adding a track must not
        // override a mute already sent by its owner.
        if self.advertised && !advertised && self.enabled == Some(true) {
            self.enabled = None;
        }
        self.advertised = advertised;
    }

    fn active(&self) -> bool {
        self.enabled.unwrap_or(self.advertised)
    }
}

#[derive(Default)]
struct Feedback {
    hand_time: u64,
    raised: bool,
    reaction: Option<(String, Instant)>,
}
impl Feedback {
    fn display(&self) -> String {
        self.reaction
            .as_ref()
            .filter(|(_, end)| *end > Instant::now())
            .map(|(s, _)| s.clone())
            .unwrap_or_default()
    }
    fn react(&mut self, emoji: String) {
        self.reaction = Some((emoji, Instant::now() + Duration::from_secs(3)));
    }
}

#[derive(PartialEq, Eq)]
enum Link {
    Pending,
    Connected,
    // WebRTC can recover this same connection without a new offer.
    Interrupted,
}

struct Peer {
    requested_layer: Option<VideoLayer>,
    feedback: Feedback,
    can_share: bool,
    name: String,
    // HPB can reuse or omit its wire SID. Local events belong to one attempt.
    session: Option<(u64, String)>,
    link: Link,
    mic: Track,
    camera: Track,
    deadline: Option<Instant>,
}
impl Peer {
    fn new(name: String, deadline: Instant) -> Self {
        Self {
            requested_layer: None,
            name,
            can_share: true,
            feedback: Feedback::default(),
            session: None,
            link: Link::Pending,
            mic: Track::default(),
            camera: Track::default(),
            deadline: Some(deadline),
        }
    }

    fn sid(&self, attempt: u64) -> Option<&str> {
        let (active, sid) = self.session.as_ref()?;
        (*active == attempt).then_some(sid)
    }

    fn set_tracks(&mut self, flags: u64) {
        self.mic.update(flags & 2 != 0);
        self.camera.update(flags & 4 != 0);
    }

    fn publishing(&self) -> bool {
        self.mic.advertised || self.camera.advertised
    }
}
const MEDIA_TIMEOUT: Duration = Duration::from_secs(25);
const OFFER_WAIT: Duration = Duration::from_secs(10);
struct Peers<'a> {
    layout: watch::Receiver<VideoLayout>,
    actions: mpsc::Receiver<Gesture>,
    can_raise: bool,
    reactions: Arc<[String]>,
    local: Feedback,
    screens: Screens,
    allowed: Devices,
    me: String,
    external: bool,
    peers: BTreeMap<String, Peer>,
    out: mpsc::Sender<Packet>,
    commands: mpsc::Sender<Command>,
    devices: Devices,
    status: &'a watch::Sender<Status>,
    sequence: u64,
    seen_self: bool,
    meeting: watch::Sender<Meeting>,
}

impl Peers<'_> {
    fn command(&self, command: Command) -> Result<(), Failure> {
        self.commands.try_send(command).map_err(|_| LOST)
    }
    fn send(&self, peer: &str, signal: Signal) -> Result<(), Failure> {
        self.out
            .try_send(Packet {
                screen: false,
                peer: peer.into(),
                sid: String::new(),
                signal,
            })
            .map_err(|_| LOST)
    }
    fn announce(&self, peer: &str) -> Result<(), Failure> {
        self.send(
            peer,
            Signal::Mute {
                video: false,
                muted: !self.devices.mic,
            },
        )?;
        self.send(
            peer,
            Signal::Mute {
                video: true,
                muted: !self.devices.camera,
            },
        )
    }
    // Talk sends forceMute to everyone. Only the target changes its input.
    fn force_mute(&mut self, target: &str, control: &watch::Sender<Devices>) {
        if target == self.me {
            control.send_modify(|d| d.mic = false);
        } else if let Some(peer) = self.peers.get_mut(target) {
            peer.mic.enabled = Some(false);
        }
    }

    fn gesture(&mut self, action: Gesture) -> Result<(), Failure> {
        // Talk sends gestures once to the current participants. Never replay
        // a prior hand or reaction to someone joining afterwards.
        if !self.seen_self || self.peers.keys().all(|id| *id == self.me) {
            return Ok(());
        }
        let signal = match action {
            Gesture::ToggleHand if self.can_raise => {
                self.local.raised = !self.local.raised;
                let timestamp = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis() as u64;
                Signal::Hand {
                    raised: self.local.raised,
                    timestamp,
                }
            }
            Gesture::Mute(target)
                if target != self.me && self.peers.get(&target).is_some_and(|p| p.mic.active()) =>
            {
                Signal::ForceMute(target)
            }
            Gesture::React(emoji) if self.reactions.contains(&emoji) => {
                self.local.react(emoji.clone());
                Signal::Reaction(emoji)
            }
            _ => return Ok(()),
        };
        for peer in self.peers.keys().filter(|id| **id != self.me) {
            self.send(peer, signal.clone())?;
        }
        Ok(())
    }

    fn publish(&self) {
        let participants: Arc<[ParticipantStatus]> = self
            .peers
            .iter()
            .filter(|(id, _)| **id != self.me)
            .map(|(id, p)| ParticipantStatus {
                raised: p.feedback.raised,
                reaction: p.feedback.display(),
                screen: false,
                id: id.clone(),
                name: p.name.clone(),
                devices: Devices {
                    mic: p.publishing() && p.mic.active(),
                    camera: p.publishing() && p.camera.active(),
                },
                connecting: p.publishing() && p.link != Link::Connected,
            })
            .chain(self.screens.tiles(&self.peers))
            .collect();
        let phase = if self
            .peers
            .get(&self.me)
            .is_some_and(|p| p.link == Link::Interrupted)
        {
            Phase::Negotiating
        } else if participants.is_empty() {
            Phase::Waiting
        } else if self
            .peers
            .iter()
            .any(|(id, p)| *id != self.me && p.link == Link::Connected)
            || (self.external
                && self.seen_self
                && self
                    .peers
                    .values()
                    .all(|p| !p.publishing() || p.link == Link::Connected))
        {
            Phase::Connected
        } else {
            Phase::Negotiating
        };
        self.status.send_replace(Status {
            can_end: false,
            can_mute: false,
            can_record: self.external,
            meeting_note: "",
            changing: false,
            joined: self.seen_self,
            raised: self.local.raised,
            reaction: self.local.display(),
            can_share: self.screens.permitted && self.seen_self,
            sharing: self.screens.state,
            phase,
            recording: false,
            devices: self.devices,
            participants,
        });
    }
    fn select_streams(&mut self) {
        if !self.external || !self.seen_self {
            return;
        }
        let layout = self.layout.borrow_and_update();
        for (id, peer) in &mut self.peers {
            if id == &self.me
                || peer.link != Link::Connected
                || !peer.camera.advertised
                || !peer.camera.active()
            {
                peer.requested_layer = None;
                continue;
            }
            let Some((_, sid)) = &peer.session else {
                continue;
            };
            let layer = match &*layout {
                VideoLayout::Focus(main) if main == id => VideoLayer::High,
                VideoLayout::Grid => VideoLayer::Medium,
                _ => VideoLayer::Low,
            };
            // Leave room for membership, ICE and device updates. Retry
            // skipped choices with the latest layout on the next tick.
            if peer.requested_layer != Some(layer)
                && self.out.capacity() > self.out.max_capacity() / 2
                && self
                    .out
                    .try_send(Packet {
                        peer: id.clone(),
                        sid: sid.clone(),
                        screen: false,
                        signal: Signal::SelectStream(layer),
                    })
                    .is_ok()
            {
                peer.requested_layer = Some(layer);
            }
        }
    }

    fn connect(&mut self, id: &str, offer: Option<(String, String)>) -> Result<(), Failure> {
        let peer = self.peers.get_mut(id).ok_or(LOST)?;
        self.sequence += 1;
        let (sid, offer) = match offer {
            Some((sid, sdp)) => (sid, Some(sdp)),
            None => (
                format!(
                    "{}-{}",
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_millis(),
                    self.sequence
                ),
                None,
            ),
        };
        peer.session = Some((self.sequence, sid));
        peer.requested_layer = None;
        peer.link = Link::Pending;
        peer.deadline = Some(Instant::now() + MEDIA_TIMEOUT);
        self.command(Command::Connect {
            peer: id.into(),
            attempt: self.sequence,
            publish: !self.external || id == self.me,
            subscribe: id != self.me,
            offer,
        })
    }
    fn remove(&mut self, id: &str) -> Result<(), Failure> {
        if self.peers.remove(id).is_some() {
            self.remove_screens(id, true)?;
            self.command(Command::Remove(id.into()))?
        }
        Ok(())
    }
    fn members(&mut self, full: bool, users: Vec<Participant>) -> Result<(), Failure> {
        if full {
            if (self.seen_self || !self.external)
                && !users.iter().any(|u| u.id == self.me && u.flags & 1 != 0)
            {
                return Err(ACCESS);
            }
            for id in self
                .peers
                .keys()
                .filter(|id| **id != self.me && !users.iter().any(|u| u.id == ***id))
                .cloned()
                .collect::<Vec<_>>()
            {
                self.remove(&id)?;
            }
        }
        if self.external && users.iter().any(|u| u.id == self.me && u.flags & 1 != 0) {
            self.seen_self = true;
        }
        for u in users {
            if u.id == self.me {
                if (self.seen_self && u.flags & 1 == 0)
                    || u.permissions.is_some_and(|p| !self.allowed.allowed(p))
                {
                    return Err(ACCESS);
                }
                if u.permissions.is_some_and(|p| p & 64 == 0) {
                    self.screens.permitted = false;
                    self.sharing(Sharing::Idle)?;
                }
                self.seen_self |= u.flags & 1 != 0;
                continue;
            }
            if u.flags & 1 == 0 {
                self.remove(&u.id)?;
                continue;
            }
            let deadline = if self.external && !self.seen_self {
                Instant::now()
            } else {
                Instant::now() + OFFER_WAIT
            };
            let publishing = u.flags & 6 != 0;
            let share = u.permissions.map(|p| p & 64 != 0);
            if share == Some(false) {
                self.remove_screens(&u.id, false)?;
            }
            if let Some(old) = self.peers.get_mut(&u.id) {
                if let Some(allowed) = share {
                    old.can_share = allowed;
                }
                let was_publishing = old.publishing();
                if !u.name.is_empty() && (!u.name_is_fallback || old.name.is_empty()) {
                    old.name = u.name;
                }
                old.set_tracks(u.flags);
                if was_publishing == publishing {
                    continue;
                }
                old.session = None;
                old.link = Link::Pending;
                old.deadline = Some(deadline);
                self.command(Command::Remove(u.id.clone()))?;
            } else {
                if self.peers.len() >= LIMIT + usize::from(self.peers.contains_key(&self.me)) {
                    return Err(
                        "This call is too large for native video. Open it in your browser.",
                    );
                }
                let mut peer = Peer::new(u.name, deadline);
                peer.can_share = share.unwrap_or(true);
                peer.set_tracks(u.flags);
                self.peers.insert(u.id.clone(), peer);
                self.share_with(&u.id)?;
            }
            if self.external {
                if publishing && self.seen_self {
                    self.send(&u.id, Signal::RequestOffer)?;
                }
                self.announce(&u.id)?;
            } else if self.allowed.flags() != 1 && (!publishing || self.me > u.id) {
                self.connect(&u.id, None)?;
            }
        }
        if self.external
            && self.seen_self
            && self.allowed.flags() != 1
            && !self.peers.contains_key(&self.me)
        {
            let me = self.me.clone();
            let mut publisher = Peer::new(String::new(), Instant::now());
            publisher.set_tracks(self.allowed.flags().into());
            self.peers.insert(me.clone(), publisher);
            self.connect(&me, None)?;
        }
        Ok(())
    }
    fn message(&mut self, p: Packet) -> Result<(), Failure> {
        if p.screen {
            return self.screen_message(p);
        }
        let Some(peer) = self.peers.get_mut(&p.peer) else {
            return Ok(());
        };
        let current = peer.session.as_ref().is_some_and(|(_, sid)| *sid == p.sid);
        match p.signal {
            Signal::Offer(sdp)
                if p.peer != self.me
                    && (!self.external || (self.seen_self && peer.publishing())) =>
            {
                if current {
                    return Ok(());
                }
                self.connect(&p.peer, Some((p.sid, sdp)))
            }
            Signal::Mute { video, muted } => {
                let track = if video {
                    &mut peer.camera
                } else {
                    &mut peer.mic
                };
                track.enabled = Some(!muted);
                Ok(())
            }
            Signal::Hand { raised, timestamp }
                if self.can_raise && timestamp >= peer.feedback.hand_time =>
            {
                peer.feedback.hand_time = timestamp;
                peer.feedback.raised = raised;
                Ok(())
            }
            Signal::Reaction(emoji) if self.reactions.contains(&emoji) => {
                peer.feedback.react(emoji);
                Ok(())
            }
            Signal::Restart if !self.external => self.connect(&p.peer, None),
            Signal::Answer(_) | Signal::Candidate { .. } | Signal::End if current => {
                self.command(Command::Remote {
                    peer: p.peer,
                    signal: p.signal,
                })
            }
            _ => Ok(()),
        }
    }

    fn session(&self, attempt: u64) -> Option<(&str, &str)> {
        self.peers
            .iter()
            .find_map(|(id, peer)| peer.sid(attempt).map(|sid| (id.as_str(), sid)))
    }

    fn interrupted(&mut self, attempt: u64) {
        if let Some(peer) = self.peers.values_mut().find(|p| p.sid(attempt).is_some())
            && peer.link == Link::Connected
        {
            // Give the current transport a fresh recovery window. If no
            // further event arrives, fall back to the usual media timeout.
            peer.link = Link::Interrupted;
            peer.deadline = Some(Instant::now() + MEDIA_TIMEOUT);
        }
    }

    fn connection(&mut self, attempt: u64, connected: bool) -> Result<(), Failure> {
        let Some((id, peer)) = self
            .peers
            .iter_mut()
            .find(|(_, p)| p.sid(attempt).is_some())
        else {
            return self.screen_connection(attempt, connected);
        };
        let id = id.clone();
        if connected {
            peer.link = Link::Connected;
            if id != self.me {
                self.announce(&id)?;
            }
        } else {
            if id == self.me {
                return Err("Could not connect the media streams. Try joining again.");
            }
            peer.session = None;
            peer.link = Link::Pending;
            // A failed mesh attempt waits for fresh signaling or membership.
            // HPB subscriptions continue to request an offer after a delay.
            peer.deadline = self.external.then(|| Instant::now() + OFFER_WAIT);
            self.command(Command::Remove(id))?;
            self.check_mesh()?;
        }
        Ok(())
    }

    fn expects_media(&self, peer: &Peer) -> bool {
        peer.session.is_some()
            || (peer.publishing() && (self.external || self.allowed.flags() != 1))
    }

    fn check_mesh(&self) -> Result<(), Failure> {
        if !self.external
            && self.peers.values().any(|p| p.deadline.is_none())
            && !self
                .peers
                .values()
                .any(|p| p.deadline.is_some() && self.expects_media(p))
        {
            return Err("Could not connect the media streams. Try joining again.");
        }
        Ok(())
    }

    fn tick(&mut self, now: Instant) -> Result<(), Failure> {
        self.expire_screens(now)?;
        let due: Vec<_> = self
            .peers
            .iter()
            .filter(|(_, p)| {
                p.link != Link::Connected
                    && p.deadline.is_some_and(|deadline| deadline <= now)
                    && self.expects_media(p)
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in due {
            if self.external && id != self.me {
                // HPB subscriptions are independent of our publisher and of each other.
                let peer = self.peers.get_mut(&id).unwrap();
                peer.deadline = Some(now + OFFER_WAIT);
                if peer.session.take().is_some() {
                    self.command(Command::Remove(id.clone()))?;
                }
                self.send(&id, Signal::RequestOffer)?;
            } else if let Some((attempt, _)) = self.peers[&id].session {
                if id == self.me {
                    return Err("The WebRTC media connection timed out.");
                }
                self.connection(attempt, false)?;
            } else {
                self.connect(&id, None)?;
            }
        }
        self.check_mesh()
    }

    async fn run(
        &mut self,
        call: &Call,
        channel: Channel,
        tx: mpsc::Receiver<Packet>,
        media: &mut mpsc::Receiver<MediaEvent>,
        mut toggles: watch::Receiver<Devices>,
        control: watch::Sender<Devices>,
    ) -> Result<(), String> {
        let (events, mut incoming) = mpsc::channel(32);
        let simulcast = channel.simulcast;
        let transport = channel.run(call, tx, events);
        tokio::pin!(transport);
        let mut tick = interval(Duration::from_secs(2));
        let started = Instant::now();
        self.publish();
        loop {
            let mut change = None;
            tokio::select! {
                result = &mut transport => {
                    result.map_err(|e| api(if self.external { "HPB signaling" } else { "Talk signaling" }, e))?;
                    return Err(LOST.into());
                },
                batch=incoming.recv()=>for event in batch.ok_or(LOST)? {
                    match event {
                        Event::Members{full,users}=>self.members(full,users)?,
                        Event::Message(p)=>self.message(p)?,
                        Event::ScreenRejected(sid)=>self.screen_rejected(&sid)?,
                        Event::ForceMute(target)=>self.force_mute(&target, &control),
                        Event::MuteRejected=>self.meeting.send_modify(|state| {
                            if !matches!(state, Meeting::Pending(_)) {
                                *state=Meeting::Note("Talk could not confirm the mute request.");
                            }
                        }),
                        Event::End=>return Err(LOST.into()),
                    }
                },
                Some(gesture)=self.actions.recv()=>self.gesture(gesture)?,
                Ok(())=self.layout.changed(), if simulcast=>{
                    self.select_streams();
                    continue;
                },
                toggle=toggles.changed()=>{toggle.map_err(|_|LOST)?;change=Some(*toggles.borrow_and_update())}
                event=media.recv()=>match event.ok_or(LOST)? {
                    MediaEvent::Unavailable(failed)=>control.send_modify(|d| {
                        d.mic &= !failed.mic;
                        d.camera &= !failed.camera;
                    }),
                    MediaEvent::Sharing(state)=>self.sharing(state)?,
                    MediaEvent::Failed(e)=>return Err(e.into()),
                    MediaEvent::Send{attempt,signal}=>{
                        let screen = self.screens.session(attempt);
                        if let Some((peer,sid))=screen.or_else(||self.session(attempt)) {
                            self.out.try_send(Packet {screen:screen.is_some(),peer:peer.into(),sid:sid.into(),signal}).map_err(|_|LOST)?;
                        }
                        continue
                    },
                    MediaEvent::Connection{attempt,connected}=>self.connection(attempt,connected)?,
                    MediaEvent::Interrupted{attempt}=>self.interrupted(attempt),
                    MediaEvent::Ready=>continue,
                },
                _=tick.tick()=>{
                    if self.external && !self.seen_self {
                        if started.elapsed()>Duration::from_secs(20){return Err("The HPB did not confirm call membership in time.".into())}
                        continue;
                    }
                    self.tick(Instant::now())?;
                }
            }
            if let Some(devices) = change
                && self.devices != devices
            {
                self.devices = devices;
                for id in self.peers.keys().filter(|id| **id != self.me) {
                    self.announce(id)?
                }
            }
            if simulcast {
                self.select_streams();
            }
            self.publish();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    impl Login {
        pub(crate) fn simulate_call(&mut self, joined: bool) -> watch::Sender<Status> {
            let setup = self.call_setup().unwrap();
            let status = hpb_status();
            status.send_modify(|s| {
                s.phase = if joined {
                    Phase::Connected
                } else {
                    Phase::Joining
                };
                s.joined = joined;
            });
            self.call = Some(Active {
                refresh_mode: None,
                layout: watch::channel(VideoLayout::Grid).0,
                meeting_start: Default::default(),
                meeting: watch::channel(Meeting::Ready).0,
                gestures: mpsc::channel(1).0,
                screen: watch::channel(false).0,
                setup,
                status: status.subscribe(),
                stop: watch::channel(false).0,
                devices: watch::channel(Devices::default()).0,
            });
            status
        }
    }

    #[test]
    fn call_diagnostics_keep_the_stage_private_data_and_login_separate() {
        let mut error = talk_api::Client::for_server("").err().unwrap();
        error.message = "private server text".into();
        error.http_status = Some(401);
        error.category = talk_api::ErrorCategory::AuthenticationFailed;
        error.operation = "hpb_websocket";
        assert_eq!(
            api("Setup", error.clone()),
            "HPB WebSocket upgrade failed (HTTP 401)."
        );
        error.operation = "hpb_auth_expired";
        assert_eq!(
            api("Setup", error.clone()),
            "The HPB signaling token expired. Try joining again."
        );
        error.operation = "call";
        assert_eq!(api("Joining", error.clone()), AUTH);
        assert_eq!(
            meeting_result(MeetingAction::RecordAudio, Err(error.clone())).unwrap_err(),
            AUTH
        );
        error.category = talk_api::ErrorCategory::ProtocolError;
        error.http_status = Some(200);
        error.ocs_status = Some(400);
        assert_eq!(api("Joining", error), "Joining failed (OCS 400).");
    }

    #[test]
    fn consent_is_explicit_and_never_waived_by_an_unknown_mode() {
        let mut r = Conversation::default();
        for (mode, expected) in [
            (0, Some(false)),
            (1, Some(true)),
            (2, Some(false)),
            (3, None),
        ] {
            assert_eq!(consent(mode, &r), expected)
        }
        r.recording_consent = 1;
        assert_eq!(consent(2, &r), Some(true));
    }

    #[test]
    fn internal_offer_order_and_membership_gate() {
        let (out, _) = mpsc::channel(10);
        let (commands, mut rx) = mpsc::channel(10);
        let devices = Devices {
            mic: true,
            camera: true,
        };
        let (status, _) = watch::channel(Status {
            can_end: false,
            can_mute: false,
            can_record: false,
            meeting_note: "",
            changing: false,
            joined: false,
            raised: false,
            reaction: String::new(),
            can_share: false,
            sharing: Sharing::Idle,
            phase: Phase::Connecting,
            recording: false,
            devices,
            participants: Arc::default(),
        });
        let mut p = Peers {
            layout: watch::channel(VideoLayout::Grid).1,
            screens: Screens::new(true, watch::channel(false).0),
            actions: mpsc::channel(1).1,
            can_raise: true,
            reactions: vec!["👍".into()].into(),
            local: Feedback::default(),
            allowed: devices,
            me: "b".into(),
            external: false,
            peers: BTreeMap::new(),
            out,
            commands,
            devices,
            status: &status,
            sequence: 0,
            seen_self: false,
            meeting: watch::channel(Meeting::Ready).0,
        };
        let user = |id: &str| Participant {
            id: id.into(),
            flags: 7,
            permissions: Some(254),
            name: id.into(),
            name_is_fallback: false,
        };
        p.members(true, vec![user("a"), user("b"), user("c")])
            .unwrap();
        assert!(matches!(rx.try_recv(),Ok(Command::Connect{peer,..}) if peer=="a"));
        p.message(Packet {
            screen: false,
            peer: "foreign".into(),
            sid: "s".into(),
            signal: Signal::Offer("v=0".into()),
        })
        .unwrap();
        assert!(rx.try_recv().is_err());
        assert_eq!(p.members(true, vec![user("a")]), Err(ACCESS));
        assert_eq!(
            p.members(
                false,
                vec![Participant {
                    permissions: Some(16),
                    ..user("b")
                }]
            ),
            Err(ACCESS)
        );
    }
    #[test]
    fn mesh_failure_retires_only_that_attempt_and_waits_for_a_fresh_offer() {
        let status = hpb_status();
        let (mut p, mut commands, _messages) = hpb_peers(&status);
        p.external = false;
        p.members(true, vec![user("me", 7), user("a", 7), user("b", 7)])
            .unwrap();
        let Command::Connect { attempt: first, .. } = commands.try_recv().unwrap() else {
            panic!()
        };
        let Command::Connect { attempt: other, .. } = commands.try_recv().unwrap() else {
            panic!()
        };
        p.connection(other, true).unwrap();
        p.connection(first, false).unwrap();
        assert!(matches!(commands.try_recv(), Ok(Command::Remove(id)) if id == "a"));
        p.connection(first, true).unwrap();
        p.tick(Instant::now() + Duration::from_secs(60)).unwrap();
        assert!(commands.try_recv().is_err());
        assert!(p.session(first).is_none() && p.peers["b"].link == Link::Connected);
        p.message(Packet {
            peer: "a".into(),
            screen: false,
            sid: "fresh".into(),
            signal: Signal::Offer("v=0".into()),
        })
        .unwrap();
        assert!(matches!(commands.try_recv(), Ok(Command::Connect { peer, .. }) if peer == "a"));
        p.tick(Instant::now() + Duration::from_secs(60)).unwrap();
        assert!(matches!(commands.try_recv(), Ok(Command::Remove(id)) if id == "a"));
        assert!(p.connection(other, false).is_err());
    }

    fn hpb_status() -> watch::Sender<Status> {
        let devices = Devices {
            mic: true,
            camera: true,
        };
        let (status, _) = watch::channel(Status {
            can_end: false,
            can_mute: false,
            can_record: false,
            meeting_note: "",
            changing: false,
            joined: false,
            raised: false,
            reaction: String::new(),
            can_share: false,
            sharing: Sharing::Idle,
            phase: Phase::Connecting,
            recording: false,
            devices,
            participants: Arc::default(),
        });
        status
    }

    fn hpb_peers(
        status: &watch::Sender<Status>,
    ) -> (Peers<'_>, mpsc::Receiver<Command>, mpsc::Receiver<Packet>) {
        let (out, messages) = mpsc::channel(32);
        let (commands, rx) = mpsc::channel(32);
        let devices = status.borrow().devices;
        (
            Peers {
                layout: watch::channel(VideoLayout::Grid).1,
                screens: Screens::new(true, watch::channel(false).0),
                actions: mpsc::channel(1).1,
                can_raise: true,
                reactions: vec!["👍".into()].into(),
                local: Feedback::default(),
                allowed: devices,
                me: "me".into(),
                external: true,
                peers: BTreeMap::new(),
                out,
                commands,
                devices,
                status,
                sequence: 0,
                seen_self: false,
                meeting: watch::channel(Meeting::Ready).0,
            },
            rx,
            messages,
        )
    }
    #[test]
    fn screen_routes_are_separate_and_permission_loss_stops_publication() {
        for external in [false, true] {
            let status = hpb_status();
            let (mut p, mut commands, mut out) = hpb_peers(&status);
            p.external = external;
            p.members(true, vec![user("me", 7), user("a", 7)]).unwrap();
            let camera = p.peers["a"].session.clone();
            while commands.try_recv().is_ok() {}
            while out.try_recv().is_ok() {}
            let offer = |peer: &str| Packet {
                screen: true,
                peer: peer.into(),
                sid: "remote".into(),
                signal: Signal::Offer("v=0".into()),
            };
            p.message(offer("outsider")).unwrap();
            assert!(commands.try_recv().is_err());
            p.screens.request.send_replace(true);
            p.sharing(Sharing::Active).unwrap();
            let Command::ConnectScreen {
                attempt,
                offer: None,
            } = commands.try_recv().unwrap()
            else {
                panic!()
            };
            assert_eq!(
                p.screens.session(attempt).unwrap().0,
                if external { "me" } else { "a" }
            );
            p.connection(attempt, true).unwrap();
            if external {
                assert!(
                    matches!(out.try_recv(),Ok(Packet{screen:true,signal:Signal::SendOffer,peer,..}) if peer=="a")
                );
            }
            p.message(offer("a")).unwrap();
            let Command::ConnectScreen {
                attempt: remote,
                offer: Some(_),
            } = commands.try_recv().unwrap()
            else {
                panic!()
            };
            p.publish();
            assert_eq!(status.borrow().participants[1].id, screen_key(remote));
            p.members(
                false,
                vec![Participant {
                    permissions: Some(48),
                    ..user("me", 7)
                }],
            )
            .unwrap();
            assert!(!*p.screens.request.borrow());
            assert!(p.screens.session(attempt).is_none());
            assert!(matches!(
                out.try_recv(),
                Ok(Packet {
                    screen: true,
                    signal: Signal::Unshare,
                    ..
                })
            ));
            assert!(p.screens.session(remote).is_some());
            p.message(Packet {
                signal: Signal::Unshare,
                ..offer("a")
            })
            .unwrap();
            assert!(p.screens.session(remote).is_none());
            p.message(offer("a")).unwrap();
            p.members(
                false,
                vec![Participant {
                    permissions: Some(48),
                    ..user("a", 7)
                }],
            )
            .unwrap();
            p.message(offer("a")).unwrap();
            p.publish();
            assert_eq!(status.borrow().participants.len(), 1);
            assert_eq!(camera, p.peers["a"].session);
        }
    }

    #[test]
    fn one_stalled_mesh_receiver_does_not_stop_a_working_share() {
        let status = hpb_status();
        let (mut p, mut commands, _out) = hpb_peers(&status);
        p.external = false;
        p.members(true, vec![user("me", 7), user("a", 7), user("b", 7)])
            .unwrap();
        while commands.try_recv().is_ok() {}
        p.screens.request.send_replace(true);
        p.sharing(Sharing::Active).unwrap();
        let Command::ConnectScreen { attempt, .. } = commands.try_recv().unwrap() else {
            panic!()
        };
        p.connection(attempt, true).unwrap();
        p.expire_screens(Instant::now() + Duration::from_secs(30))
            .unwrap();
        assert!(p.screens.session(attempt).is_some());
        assert!(*p.screens.request.borrow());
        p.connection(attempt, false).unwrap();
        p.sharing(Sharing::Idle).unwrap();
        assert!(p.screens.state == Sharing::Failed);
    }
    #[test]
    fn moderator_mute_reaches_all_peers_but_only_changes_the_target_input() {
        let status = hpb_status();
        let (mut p, _commands, mut out) = hpb_peers(&status);
        p.members(true, vec![user("me", 7), user("a", 7), user("b", 7)])
            .unwrap();
        while out.try_recv().is_ok() {}
        p.gesture(Gesture::Mute("a".into())).unwrap();
        for recipient in ["a", "b"] {
            let packet = out.try_recv().unwrap();
            assert_eq!(packet.peer, recipient);
            assert!(matches!(packet.signal, Signal::ForceMute(id) if id=="a"));
        }
        assert!(out.try_recv().is_err());
        let control = watch::channel(p.devices).0;
        p.force_mute("a", &control);
        assert!(control.borrow().mic && p.peers["b"].mic.active());
        assert!(!p.peers["a"].mic.active());
        p.force_mute("me", &control);
        assert!(!control.borrow().mic && control.borrow().camera);
    }
    #[test]
    fn gestures_are_scoped_to_the_call_and_advertised_reactions() {
        let status = hpb_status();
        let (mut p, _commands, mut out) = hpb_peers(&status);
        p.members(true, vec![user("me", 7), user("a", 7)]).unwrap();
        while out.try_recv().is_ok() {}
        p.gesture(Gesture::React("unsupported".into())).unwrap();
        assert!(out.try_recv().is_err());
        p.gesture(Gesture::ToggleHand).unwrap();
        let packet = out.try_recv().unwrap();
        assert_eq!(packet.peer, "a");
        assert!(packet.sid.is_empty() && !packet.screen);
        p.message(packet).unwrap();
        p.gesture(Gesture::React("👍".into())).unwrap();
        p.message(out.try_recv().unwrap()).unwrap();
        p.publish();
        assert!(status.borrow().raised && status.borrow().participants[0].raised);
        assert_eq!(status.borrow().participants[0].reaction, "👍");
        p.message(Packet {
            peer: "a".into(),
            sid: String::new(),
            screen: false,
            signal: Signal::Hand {
                raised: false,
                timestamp: 1,
            },
        })
        .unwrap();
        p.publish();
        assert!(status.borrow().participants[0].raised);
        p.members(false, vec![user("b", 7)]).unwrap();
        while let Ok(packet) = out.try_recv() {
            assert!(!matches!(
                packet.signal,
                Signal::Hand { .. } | Signal::Reaction(_)
            ));
        }
        p.can_raise = false;
        p.gesture(Gesture::ToggleHand).unwrap();
        assert!(out.try_recv().is_err());
    }
    fn user(id: &str, flags: u64) -> Participant {
        Participant {
            id: id.into(),
            flags,
            permissions: Some(254),
            name: id.into(),
            name_is_fallback: false,
        }
    }
    #[test]
    fn moderation_requires_the_same_known_meeting() {
        let mut room = Conversation::default();
        room.has_active_call = true;
        let bound = Default::default();
        assert!(!same_meeting(&bound, false, None, &room));
        room.call_start_time = Some(20);
        assert!(!same_meeting(&bound, true, None, &room));
        assert!(same_meeting(&bound, false, None, &room));
        room.call_start_time = Some(30);
        assert!(!same_meeting(&bound, false, None, &room));
        assert!(!same_meeting(&bound, true, Some(20), &room));
    }
    #[test]
    fn moderation_obeys_permissions_busy_and_recording_state() {
        use MeetingAction::*;
        let mut s = hpb_status().borrow().clone();
        assert!(!s.allows(EndForEveryone));
        s.joined = true;
        s.can_end = true;
        assert!(s.allows(EndForEveryone) && !s.allows(RecordVideo));
        s.can_record = true;
        assert!(s.allows(RecordAudio) && !s.allows(StopRecording));
        s.recording = true;
        assert!(s.allows(StopRecording) && !s.allows(RecordVideo));
        s.changing = true;
        assert!(!s.allows(StopRecording) && !s.allows(EndForEveryone));
    }

    #[test]
    fn hpb_listeners_stay_visible_without_subscriptions() {
        let status = hpb_status();
        let view = status.subscribe();
        let (mut p, mut rx, mut messages) = hpb_peers(&status);
        p.members(false, vec![user("listener", 1)]).unwrap();
        p.publish();
        assert!(matches!(view.borrow().phase, Phase::Negotiating));
        p.members(false, vec![user("me", 7)]).unwrap();
        assert!(matches!(
            rx.try_recv(),
            Ok(Command::Connect {
                publish: true,
                subscribe: false,
                ..
            })
        ));
        p.publish();
        assert_eq!(view.borrow().participants.len(), 1);
        assert!(!view.borrow().participants[0].devices.mic);
        assert!(!view.borrow().participants[0].connecting);
        while let Ok(packet) = messages.try_recv() {
            assert!(!matches!(packet.signal, Signal::RequestOffer));
        }
        let mut speaker = user("listener", 3);
        speaker.name = "Ada".into();
        p.members(false, vec![speaker]).unwrap();
        assert!(matches!(rx.try_recv(), Ok(Command::Remove(id)) if id == "listener"));
        assert!(matches!(
            messages.try_recv().unwrap().signal,
            Signal::RequestOffer
        ));
        let mut tracks = user("listener", 7);
        tracks.name = "account-id".into();
        tracks.name_is_fallback = true;
        p.members(false, vec![tracks]).unwrap();
        p.publish();
        assert_eq!(view.borrow().participants[0].name, "Ada");
        assert!(view.borrow().participants[0].devices.camera);
        assert!(view.borrow().participants[0].connecting);
        assert!(view.borrow().participants[0].devices.mic);
        let mic = |muted| Packet {
            screen: false,
            peer: "listener".into(),
            sid: String::new(),
            signal: Signal::Mute {
                video: false,
                muted,
            },
        };
        p.message(mic(true)).unwrap();
        p.members(false, vec![user("listener", 7)]).unwrap();
        p.publish();
        assert!(!view.borrow().participants[0].devices.mic);
        assert!(view.borrow().participants[0].devices.camera);
        p.message(mic(false)).unwrap();
        p.publish();
        assert!(view.borrow().participants[0].devices.mic);
        let camera = |muted| Packet {
            screen: false,
            peer: "listener".into(),
            sid: String::new(),
            signal: Signal::Mute { video: true, muted },
        };
        p.members(false, vec![user("listener", 3)]).unwrap();
        p.message(camera(true)).unwrap();
        p.members(false, vec![user("listener", 7)]).unwrap();
        p.publish();
        assert!(!view.borrow().participants[0].devices.camera);
        p.message(camera(false)).unwrap();
        p.publish();
        assert!(view.borrow().participants[0].devices.camera);
        p.members(false, vec![user("listener", 3)]).unwrap();
        p.publish();
        assert!(!view.borrow().participants[0].devices.camera);
        p.message(camera(false)).unwrap();
        p.publish();
        assert!(view.borrow().participants[0].devices.camera);
        assert!(rx.try_recv().is_err());
        p.members(false, vec![user("listener", 0)]).unwrap();
        p.publish();
        assert!(view.borrow().participants.is_empty());
        assert!(p.members(false, vec![user("me", 0)]).is_err());
    }

    #[test]
    fn hpb_selects_layers_only_for_current_camera_subscriptions() {
        let status = hpb_status();
        let (mut p, _commands, mut messages) = hpb_peers(&status);
        let (layout, view) = watch::channel(VideoLayout::Grid);
        p.layout = view;
        p.members(true, vec![user("me", 7), user("cam", 7), user("mic", 3)])
            .unwrap();
        for id in ["cam", "mic"] {
            p.connect(id, Some(("first".into(), "v=0".into()))).unwrap();
        }
        let mut select = |p: &mut Peers<'_>| {
            p.select_streams();
            std::iter::from_fn(|| messages.try_recv().ok())
                .filter_map(|packet| {
                    let Signal::SelectStream(layer) = packet.signal else {
                        return None;
                    };
                    assert_eq!(packet.peer, "cam");
                    assert!(!packet.screen);
                    Some((packet.sid, layer as u8))
                })
                .collect::<Vec<_>>()
        };
        assert!(select(&mut p).is_empty());
        for id in ["me", "mic", "cam"] {
            p.connection(p.peers[id].session.as_ref().unwrap().0, true)
                .unwrap();
        }
        assert_eq!(select(&mut p), [("first".into(), 1)]);
        assert!(select(&mut p).is_empty());
        layout.send_replace(VideoLayout::Focus("cam".into()));
        assert_eq!(select(&mut p), [("first".into(), 2)]);
        layout.send_replace(VideoLayout::Thumbnails);
        assert_eq!(select(&mut p), [("first".into(), 0)]);
        p.connect("cam", Some(("second".into(), "v=0".into())))
            .unwrap();
        p.connection(p.peers["cam"].session.as_ref().unwrap().0, true)
            .unwrap();
        assert_eq!(select(&mut p), [("second".into(), 0)]);
        p.peers.get_mut("cam").unwrap().camera.enabled = Some(false);
        layout.send_replace(VideoLayout::Grid);
        assert!(select(&mut p).is_empty());
        p.peers.get_mut("cam").unwrap().camera.enabled = Some(true);
        p.external = false;
        assert!(select(&mut p).is_empty());
    }

    #[test]
    fn hpb_rejoins_and_retries_only_the_stalled_subscription() {
        let status = hpb_status();
        let (mut p, mut rx, mut messages) = hpb_peers(&status);
        let offer = || Packet {
            screen: false,
            peer: "phone".into(),
            sid: String::new(),
            signal: Signal::Offer("v=0".into()),
        };
        let attempt = |rx: &mut mpsc::Receiver<Command>| {
            let Command::Connect { attempt, .. } = rx.try_recv().unwrap() else {
                panic!("expected peer connection")
            };
            attempt
        };
        p.members(true, vec![user("me", 7), user("phone", 7)])
            .unwrap();
        p.connection(attempt(&mut rx), true).unwrap();
        p.message(offer()).unwrap();
        let first = attempt(&mut rx);
        p.connection(first, true).unwrap();
        p.peers.get_mut("phone").unwrap().deadline = Some(Instant::now());
        p.interrupted(first);
        p.publish();
        assert!(matches!(status.borrow().phase, Phase::Negotiating));
        p.tick(Instant::now() + OFFER_WAIT).unwrap();
        assert!(p.session(first).is_some());
        p.connection(first, true).unwrap();
        p.publish();
        assert!(matches!(status.borrow().phase, Phase::Connected));
        p.members(true, vec![user("me", 7)]).unwrap();
        p.publish();
        assert!(matches!(status.borrow().phase, Phase::Waiting));
        assert!(matches!(rx.try_recv(),Ok(Command::Remove(id)) if id=="phone"));
        while messages.try_recv().is_ok() {}
        p.members(false, vec![user("phone", 7)]).unwrap();
        assert!(matches!(
            messages.try_recv().unwrap().signal,
            Signal::RequestOffer
        ));
        p.message(offer()).unwrap();
        let second = attempt(&mut rx);
        p.connection(first, true).unwrap();
        assert!(p.session(first).is_none());
        p.publish();
        assert!(matches!(status.borrow().phase, Phase::Negotiating));
        assert!(status.borrow().participants[0].connecting);
        let now = Instant::now();
        p.tick(now + OFFER_WAIT).unwrap();
        assert!(rx.try_recv().is_err());
        p.tick(now + Duration::from_secs(26)).unwrap();
        assert!(matches!(rx.try_recv(),Ok(Command::Remove(id)) if id=="phone"));
        assert!(
            std::iter::from_fn(|| messages.try_recv().ok())
                .any(|p| matches!(p.signal, Signal::RequestOffer) && p.peer == "phone")
        );
        p.message(offer()).unwrap();
        let current = attempt(&mut rx);
        p.connection(current, true).unwrap();
        p.connection(second, false).unwrap();
        p.interrupted(second);
        p.tick(now + Duration::from_secs(60)).unwrap();
        assert!(p.peers["me"].link == Link::Connected && p.peers["phone"].link == Link::Connected);
        p.publish();
        assert!(!status.borrow().participants[0].connecting);
        p.interrupted(current);
        p.tick(Instant::now() + MEDIA_TIMEOUT).unwrap();
        assert!(matches!(rx.try_recv(),Ok(Command::Remove(id)) if id=="phone"));
    }
}
