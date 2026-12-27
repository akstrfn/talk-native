//! A screen is a separate, one-way WebRTC connection. A participant can
//! simultaneously publish a camera, send a screen and receive our screen.
use super::*;

#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub enum Sharing {
    #[default]
    Idle,
    Selecting,
    Active,
    Failed,
    MissingPlugin,
}

// A space is outside the alphabet of signaling session IDs.
pub fn screen_key(attempt: u64) -> String {
    format!("screen {attempt}")
}

struct Screen {
    peer: String,
    sid: String,
    sending: bool,
    deadline: Option<Instant>,
}

pub(super) struct Screens {
    pub permitted: bool,
    pub request: watch::Sender<bool>,
    pub state: Sharing,
    tracks: BTreeMap<u64, Screen>,
}

impl Screens {
    pub fn new(permitted: bool, request: watch::Sender<bool>) -> Self {
        Self {
            permitted,
            request,
            state: Sharing::Idle,
            tracks: BTreeMap::new(),
        }
    }

    pub fn session(&self, attempt: u64) -> Option<(&str, &str)> {
        self.tracks
            .get(&attempt)
            .map(|s| (s.peer.as_str(), s.sid.as_str()))
    }

    pub fn tiles<'a>(
        &'a self,
        peers: &'a BTreeMap<String, Peer>,
    ) -> impl Iterator<Item = ParticipantStatus> + 'a {
        self.tracks
            .iter()
            .filter(|(_, s)| !s.sending)
            .filter_map(|(attempt, s)| {
                let name = &peers.get(&s.peer)?.name;
                Some(ParticipantStatus {
                    raised: false,
                    reaction: String::new(),
                    id: screen_key(*attempt),
                    name: if name.is_empty() {
                        "Shared screen".into()
                    } else {
                        format!("{name} · screen")
                    },
                    screen: true,
                    devices: Devices {
                        camera: true,
                        mic: false,
                    },
                    connecting: s.deadline.is_some(),
                })
            })
    }
}

impl Peers<'_> {
    fn signal_screen(&self, peer: &str, signal: Signal) -> Result<(), Failure> {
        self.out
            .try_send(Packet {
                screen: true,
                peer: peer.into(),
                sid: String::new(),
                signal,
            })
            .map_err(|_| LOST)
    }

    fn open_screen(
        &mut self,
        peer: String,
        offer: Option<(String, String)>,
    ) -> Result<(), Failure> {
        self.sequence += 1;
        let attempt = self.sequence;
        let (sid, offer) = match offer {
            Some((sid, sdp)) => (sid, Some(sdp)),
            // Opposite directions may start on the same sequence in a mesh.
            None => (
                format!("screen-{}-{attempt}", u8::from(self.me > peer)),
                None,
            ),
        };
        self.screens.tracks.insert(
            attempt,
            Screen {
                peer,
                sid,
                sending: offer.is_none(),
                deadline: Some(Instant::now() + Duration::from_secs(25)),
            },
        );
        self.command(Command::ConnectScreen { attempt, offer })
    }

    pub(super) fn remove_screens(&mut self, peer: &str, both: bool) -> Result<(), Failure> {
        let ids = self
            .screens
            .tracks
            .iter()
            .filter(|(_, s)| s.peer == peer && (both || !s.sending))
            .map(|(id, _)| *id)
            .collect::<Vec<_>>();
        for id in ids {
            self.close_screen(id)?;
        }
        Ok(())
    }

    fn close_screen(&mut self, attempt: u64) -> Result<(), Failure> {
        self.screens.tracks.remove(&attempt);
        self.command(Command::RemoveScreen(attempt))
    }

    fn unshare(&mut self, attempt: u64) -> Result<(), Failure> {
        let s = &self.screens.tracks[&attempt];
        self.out
            .try_send(Packet {
                screen: true,
                peer: s.peer.clone(),
                sid: s.sid.clone(),
                signal: Signal::Unshare,
            })
            .map_err(|_| LOST)?;
        self.close_screen(attempt)
    }

    pub(super) fn screen_message(&mut self, p: Packet) -> Result<(), Failure> {
        if p.peer != self.me && !self.peers.contains_key(&p.peer) {
            return Ok(());
        }
        if matches!(p.signal, Signal::Unshare) {
            if p.sid.is_empty()
                || self
                    .screens
                    .tracks
                    .values()
                    .any(|s| !s.sending && s.peer == p.peer && s.sid == p.sid)
            {
                self.remove_screens(&p.peer, false)?;
            }
            return Ok(());
        }
        let current = self
            .screens
            .tracks
            .iter()
            .find(|(_, s)| s.peer == p.peer && s.sid == p.sid);
        match p.signal {
            Signal::Offer(sdp)
                if p.peer != self.me
                    && self.peers[&p.peer].can_share
                    && current.is_none()
                    && (!self.external || self.seen_self) =>
            {
                self.remove_screens(&p.peer, false)?;
                self.open_screen(p.peer, Some((p.sid, sdp)))
            }
            Signal::Answer(_) | Signal::Candidate { .. } | Signal::End => {
                if let Some((&attempt, s)) = current
                    && (s.sending || !matches!(p.signal, Signal::Answer(_)))
                {
                    self.command(Command::ScreenRemote {
                        attempt,
                        signal: p.signal,
                    })?;
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    pub(super) fn share_with(&mut self, peer: &str) -> Result<(), Failure> {
        if self.screens.state != Sharing::Active || !*self.screens.request.borrow() {
            return Ok(());
        }
        if !self.external {
            return self.open_screen(peer.into(), None);
        }
        if self
            .screens
            .tracks
            .values()
            .any(|s| s.sending && s.deadline.is_none())
        {
            self.signal_screen(peer, Signal::SendOffer)?;
        }
        Ok(())
    }

    pub(super) fn sharing(&mut self, state: Sharing) -> Result<(), Failure> {
        // Worker shutdown acknowledges a failed negotiation with Idle.
        if self.screens.state == Sharing::Failed && state == Sharing::Idle {
            return Ok(());
        }
        let was_active = self.screens.state == Sharing::Active;
        if matches!(state, Sharing::Selecting | Sharing::Active) {
            if !self.screens.permitted || !*self.screens.request.borrow() {
                self.screens.request.send_replace(false);
                return Ok(());
            }
        } else {
            self.screens.request.send_replace(false);
        }
        self.screens.state = state;
        if was_active == (state == Sharing::Active) {
            return Ok(());
        }
        if was_active {
            let sending = self
                .screens
                .tracks
                .iter()
                .filter(|(_, s)| s.sending)
                .map(|(&id, _)| id)
                .collect::<Vec<_>>();
            for id in sending {
                self.unshare(id)?;
            }
        } else if self.external {
            self.open_screen(self.me.clone(), None)?;
        } else {
            for id in self.peers.keys().cloned().collect::<Vec<_>>() {
                self.share_with(&id)?;
            }
        }
        Ok(())
    }

    pub(super) fn screen_rejected(&mut self, sid: &str) -> Result<(), Failure> {
        if self.external
            && self
                .screens
                .tracks
                .values()
                .any(|s| s.sending && s.sid == sid)
        {
            self.sharing(Sharing::Failed)?;
        }
        Ok(())
    }

    pub(super) fn screen_connection(
        &mut self,
        attempt: u64,
        connected: bool,
    ) -> Result<(), Failure> {
        let Some(s) = self.screens.tracks.get_mut(&attempt) else {
            return Ok(());
        };
        if !connected {
            if !s.sending {
                return self.close_screen(attempt);
            }
            if self.external || self.screens.tracks.values().filter(|s| s.sending).count() == 1 {
                return self.sharing(Sharing::Failed);
            }
            return self.unshare(attempt);
        }
        if s.deadline.take().is_some() && self.external && s.sending {
            for peer in self.peers.keys().filter(|id| **id != self.me) {
                self.signal_screen(peer, Signal::SendOffer)?;
            }
        }
        Ok(())
    }

    pub(super) fn expire_screens(&mut self, now: Instant) -> Result<(), Failure> {
        let due = self
            .screens
            .tracks
            .iter()
            .filter(|(_, s)| s.deadline.is_some_and(|d| d <= now))
            .map(|(&id, _)| id)
            .collect::<Vec<_>>();
        for id in due {
            self.screen_connection(id, false)?;
        }
        Ok(())
    }
}
