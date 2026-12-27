use super::*;
use gst_webrtc::{
    WebRTCICE, WebRTCPeerConnectionState as StateOfPeer, WebRTCRTPTransceiver as Transceiver,
    WebRTCRTPTransceiverDirection as Direction, WebRTCSDPType as Kind,
    WebRTCSessionDescription as Description,
    gst_sdp::{SDPAttribute, SDPMessage},
};
use talk_api::client::calls::Signal;

// One Opus frame at the call encoder's default duration.
const PACKET_MS: u64 = 20;

struct Stream {
    branch: gst::Bin,
    tee: Option<gst::Pad>,
    sink: Option<gst::Pad>,
}

impl Stream {
    fn attach(pipe: &gst::Pipeline, branch: gst::Bin) -> Result<Self> {
        branch.set_property("name", format!("peer-stream-{}", branch.name()));
        pipe.add(&branch).map_err(|_| CONNECTION)?;
        Ok(Self {
            branch,
            tee: None,
            sink: None,
        })
    }
}

// Own each request as soon as it succeeds, including during partial setup.
impl Drop for Stream {
    fn drop(&mut self) {
        for pad in [&self.tee, &self.sink].into_iter().flatten() {
            if let Some(owner) = pad.parent_element() {
                owner.release_request_pad(pad);
            }
        }
        let _ = stop_branch(&self.branch);
        if let Some(parent) = self.branch.parent().and_downcast::<gst::Pipeline>() {
            let _ = parent.remove(&self.branch);
        }
    }
}

pub(super) struct Transport<'a> {
    pub pipe: &'a gst::Pipeline,
    pub frames: &'a Frames,
    pub screen: bool,
    pub tx_overruns: Option<&'a Arc<AtomicU32>>,
}

pub(super) struct Peer {
    pub(super) attempt: u64,
    pub(super) monitor: quality::Monitor,
    pub(super) sends_video: bool,
    outgoing_opus: Option<u8>,
    pub(super) wants_fec: bool,
    stopped: tokio::sync::watch::Receiver<bool>,
    rtc: gst::Element,
    streams: Arc<Mutex<Vec<Stream>>>,
    pending: Option<Vec<Signal>>,
}

// The fmtp preference belongs to the receiver and to one payload type.
// An offer can include different preferences for several audio codecs.
fn requests_fec(d: &Description, outgoing: Option<u8>) -> bool {
    let Some(pt) = outgoing else { return false };
    d.sdp().medias().any(|m| {
        m.media() == Some("audio")
            && m.formats().any(|f| f.parse().ok() == Some(pt))
            && !m
                .attributes()
                .any(|a| matches!(a.key(), "inactive" | "sendonly"))
            && (m.port() != 0 || m.attributes().any(|a| a.key() == "bundle-only"))
            && m.caps_from_media(pt.into()).is_some_and(|caps| {
                caps.structure(0).is_some_and(|s| {
                    s.get::<&str>("encoding-name")
                        .is_ok_and(|v| v.eq_ignore_ascii_case("OPUS"))
                        && s.get::<&str>("useinbandfec").ok() == Some("1")
                })
            })
    })
}

// Advertise our receive preference in SDP. Putting this on the payloader
// caps makes peers offering useinbandfec=0 lose audio in one direction.
fn advertise_fec(d: &mut Description, pt: u8) -> Result<()> {
    let Some(m) = d
        .sdp_mut()
        .medias_mut()
        .find(|m| m.media() == Some("audio") && m.formats().any(|f| f.parse().ok() == Some(pt)))
    else {
        return Ok(());
    };
    let fmtp = m.attributes().enumerate().find_map(|(i, a)| {
        let (id, params) = a.value()?.split_once(' ')?;
        (a.key() == "fmtp" && id.parse().ok() == Some(pt)).then_some((i, params))
    });
    let mut value = format!("{pt} useinbandfec=1");
    if let Some((index, params)) = fmtp {
        for param in params.split(';').map(str::trim).filter(|s| !s.is_empty()) {
            let key = param.split_once('=').map_or(param, |(key, _)| key.trim());
            if !key.eq_ignore_ascii_case("useinbandfec") {
                value.push(';');
                value.push_str(param);
            }
        }
        m.replace_attribute(index as u32, SDPAttribute::new("fmtp", Some(&value)))
            .map_err(|_| CONNECTION)?;
    } else {
        m.add_attribute("fmtp", Some(&value));
    }
    Ok(())
}

fn ice(rtc: &gst::Element, media: &Media) -> Result<()> {
    if SYNTHETIC {
        // libnice uses getaddrinfo even for a numeric address, before GIO
        // opens its first socket. A standalone test has no login connection
        // to initialize Winsock. Let std own its process-wide lifetime.
        #[cfg(all(windows, test))]
        drop(
            std::net::UdpSocket::bind((std::net::Ipv4Addr::LOCALHOST, 0))
                .expect("initialize Winsock for loopback ICE"),
        );
        let agent = rtc.property::<WebRTCICE>("ice-agent");
        if !agent.emit_by_name::<bool>("add-local-ip-address", &[&"127.0.0.1"]) {
            #[cfg(test)]
            eprintln!("WebRTC ICE rejected the loopback address");
            return Err(CONNECTION);
        }
        return Ok(());
    }
    if let Some(host) = media
        .settings
        .stun_servers
        .iter()
        .find_map(|s| s.strip_prefix("stun:"))
    {
        rtc.set_property(
            "stun-server",
            format!("stun://{}", host.trim_start_matches("//")),
        );
    }
    let encode = |s: &str| {
        url::form_urlencoded::byte_serialize(s.as_bytes())
            .collect::<String>()
            .replace('+', "%20")
    };
    for server in &media.settings.turn_servers {
        for url in &server.urls {
            let Some((kind, host)) = url.split_once(':') else {
                continue;
            };
            if !matches!(kind, "turn" | "turns") {
                continue;
            }
            let uri = format!(
                "{kind}://{}:{}@{}",
                encode(&server.username),
                encode(&server.credential),
                host.trim_start_matches("//")
            );
            rtc.emit_by_name::<bool>("add-turn-server", &[&uri]);
        }
    }
    Ok(())
}

fn wait(
    stopped: &tokio::sync::watch::Receiver<bool>,
    rtc: &gst::Element,
    action: &str,
    desc: Option<&Description>,
) -> Result<Option<Description>> {
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let promise = gst::Promise::with_change_func(move |reply| {
        let result = reply.map_err(|_| CONNECTION).and_then(|r| match r {
            Some(s) if s.has_field("error") => {
                #[cfg(any(test, talk_media_test))]
                eprintln!(
                    "WebRTC promise error {:?}",
                    s.get::<gst::glib::Error>("error")
                );
                Err(CONNECTION)
            }
            Some(s) => Ok(s.get("offer").or_else(|_| s.get("answer")).ok()),
            None => Ok(None),
        });
        let _ = tx.send(result);
    });
    if let Some(description) = desc {
        rtc.emit_by_name::<()>(action, &[description, &promise]);
    } else {
        rtc.emit_by_name::<()>(action, &[&None::<gst::Structure>, &promise]);
    }
    for _ in 0..100 {
        if *stopped.borrow() {
            break;
        }
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(reply) => return reply,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            Err(_) => {}
        }
    }
    Err(CONNECTION)
}

fn parse(s: &str, kind: Kind) -> Result<Description> {
    let sdp = SDPMessage::parse_buffer(s.as_bytes()).map_err(|_| CONNECTION)?;
    if sdp.medias_len() > 8
        || sdp.medias_len() == 0
        || sdp.medias().any(|m| {
            !matches!(
                m.proto(),
                Some("UDP/TLS/RTP/SAVPF" | "UDP/DTLS/SCTP" | "DTLS/SCTP" | "RTP/SAVPF")
            )
        })
    {
        return Err(CONNECTION);
    }
    Ok(Description::new(kind, sdp))
}

// A lost reference frame can corrupt every subsequent delta until the next keyframe.
pub(super) const VP8_RECEIVER: &str =
    "rtpvp8depay request-keyframe=true wait-for-keyframe=true ! vp8dec";

pub(super) fn camera_output() -> String {
    live_output(
        "videoscale name=resize ! capsfilter name=limit ! videoconvert ! video/x-raw,format=RGBA ! appsink name=screen max-buffers=1 drop=true",
    )
}

// The first caps alternative wins even for a portrait stream. Select the
// bounding box on each resolution change, keeping the 2 MP frame budget.
pub(super) fn bound_camera(branch: &gst::Bin) -> Result<()> {
    let filter = branch.by_name("limit").ok_or(DEVICE)?;
    let input = branch
        .by_name("resize")
        .and_then(|e| e.static_pad("sink"))
        .ok_or(DEVICE)?;
    input.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |_, info| {
        if let Some(gst::EventView::Caps(event)) = info.event().map(|e| e.view())
            && let Some(s) = event.caps().structure(0)
            && let (Ok(w), Ok(h)) = (s.get::<i32>("width"), s.get::<i32>("height"))
        {
            let long = w.max(h).clamp(1440, 1920);
            let short = 1920 * 1080 / long;
            let (width, height) = if w < h { (short, long) } else { (long, short) };
            let caps = gst::Caps::builder("video/x-raw")
                .field("width", gst::IntRange::new(1, width))
                .field("height", gst::IntRange::new(1, height))
                .field("pixel-aspect-ratio", gst::Fraction::new(1, 1))
                .build();
            filter.set_property("caps", &caps);
        }
        gst::PadProbeReturn::Ok
    });
    Ok(())
}

fn receive(
    pipe: &gst::Pipeline,
    pad: &gst::Pad,
    frames: &Frames,
    id: &str,
    screen: bool,
) -> Result<Stream> {
    let caps = pad.current_caps().ok_or(CONNECTION)?;
    let encoding = caps
        .structure(0)
        .and_then(|s| s.get::<String>("encoding-name").ok())
        .ok_or(CONNECTION)?;
    let (desc, audio) = match encoding.to_ascii_uppercase().as_str() {
        "VP8" if screen => {
            let video = live_output(
                "videoconvert ! videoscale ! video/x-raw,format=RGBA,width=[1,1920],height=[1,1080],pixel-aspect-ratio=1/1 ! appsink name=screen max-buffers=1 drop=true",
            );
            (format!("queue ! {VP8_RECEIVER} ! {video}"), false)
        }
        "VP8" => (format!("queue ! {VP8_RECEIVER} ! {}", camera_output()), false),
        "OPUS" if !screen => (
            "queue ! rtpopusdepay ! opusdec plc=true use-inband-fec=true ! audioconvert ! audioresample \
             ! audio/x-raw,format=S16LE,channels=1,rate=48000 ! identity"
                .into(),
            true,
        ),
        _ => return Err(CONNECTION),
    };
    let branch = bin(&desc)?;
    if !audio {
        if screen {
            frames.sink(&branch, id.into(), None)?;
        } else {
            bound_camera(&branch)?;
            frames.camera_sink(&branch, id.into())?;
        }
    }
    let mut stream = Stream::attach(pipe, branch)?;
    let branch = &stream.branch;
    if audio {
        stream.sink = pipe
            .by_name("mix")
            .and_then(|m| m.request_pad_simple("sink_%u"));
        let sink = stream.sink.as_ref().ok_or(CONNECTION)?;
        let output = branch.static_pad("src").ok_or(CONNECTION)?;
        if crate::logging::detailed() {
            sink.set_property("qos-messages", true);
        }
        frames.listen(&output, id.into());
        output.link(sink).map_err(|_| CONNECTION)?;
    }
    pad.link(&branch.static_pad("sink").ok_or(CONNECTION)?)
        .map_err(|_| CONNECTION)?;
    branch.sync_state_with_parent().map_err(|_| CONNECTION)?;
    Ok(stream)
}

// Queued media arrives in a burst when DTLS connects. Even a backlog on
// just the camera can make the receiver jump its synchronized audio clock.
// Drop only buffers on the new peer's branch. Pass negotiation events.
fn start_live(pad: &gst::Pad, ready: Arc<AtomicBool>, video: bool) {
    let requested = AtomicBool::new(false);
    pad.add_probe(
        gst::PadProbeType::BUFFER | gst::PadProbeType::BUFFER_LIST,
        move |pad, probe| {
            if !ready.load(Ordering::Relaxed) {
                return gst::PadProbeReturn::Drop;
            }
            // A new receiver cannot decode references sent before it joined.
            if video
                && probe
                    .buffer()
                    .is_some_and(|b| b.flags().contains(gst::BufferFlags::DELTA_UNIT))
            {
                if !requested.swap(true, Ordering::Relaxed) {
                    let request = gst::Structure::builder("GstForceKeyUnit")
                        .field("running-time", gst::ClockTime::NONE)
                        .field("all-headers", true)
                        .field("count", 0u32)
                        .build();
                    pad.send_event(gst::event::CustomUpstream::new(request));
                }
                return gst::PadProbeReturn::Drop;
            }
            gst::PadProbeReturn::Remove
        },
    );
}

fn track(
    rtc: &gst::Element,
    pipe: &gst::Pipeline,
    media: &str,
    pt: u8,
    publish: bool,
    subscribe: bool,
    ready: Option<&Arc<AtomicBool>>,
) -> Result<Option<Stream>> {
    let (pay, codec, rate) = if media == "audio" {
        ("rtpopuspay", "OPUS", 48000)
    } else {
        ("rtpvp8pay picture-id-mode=15-bit", "VP8", 90000)
    };
    let mut caps = gst::Caps::builder("application/x-rtp")
        .field("media", media)
        .field("encoding-name", codec)
        .field("payload", pt as i32)
        .field("clock-rate", rate)
        .field_if("encoding-params", "2", media == "audio")
        .build();
    let (transceiver, stream) = if let Some(tee) = pipe.by_name(media).filter(|_| publish) {
        // Negotiation can precede the first packet. Advertise the same SSRC the
        // payloader will use so the receiver can map loss feedback to this track.
        caps.make_mut()
            .set("ssrc", gst::glib::random_int().clamp(1, u32::MAX - 1));
        // A brief transport stall can discard speech before it gets an RTP
        // sequence number. Allow up to 120 ms of Opus per peer, with no
        // minimum fill. Keep dropping stale data on longer stalls.
        let buffers = if media == "audio" { 6 } else { 4 };
        let branch = bin(&format!(
            "queue name=outgoing max-size-buffers={buffers} leaky=downstream ! {pay} pt={pt} ! capsfilter name=rtp"
        ))?;
        branch
            .by_name("rtp")
            .ok_or(CONNECTION)?
            .set_property("caps", &caps);
        let mut stream = Stream::attach(pipe, branch)?;
        let branch = &stream.branch;
        stream.sink = rtc.request_pad_simple("sink_%u");
        let sink = stream.sink.as_ref().ok_or(CONNECTION)?;
        let transceiver = sink.property::<Transceiver>("transceiver");
        if !subscribe {
            transceiver.set_direction(Direction::Sendonly);
        }
        transceiver.set_codec_preferences(Some(&caps));
        branch
            .static_pad("src")
            .ok_or(CONNECTION)?
            .link(sink)
            .map_err(|_| CONNECTION)?;
        branch.sync_state_with_parent().map_err(|_| CONNECTION)?;
        stream.tee = tee.request_pad_simple("src_%u");
        let request = stream.tee.as_ref().ok_or(CONNECTION)?;
        if let Some(ready) = ready {
            start_live(request, ready.clone(), media == "video");
        }
        request
            .link(&branch.static_pad("sink").ok_or(CONNECTION)?)
            .map_err(|_| CONNECTION)?;
        (transceiver, Some(stream))
    } else {
        let recv =
            rtc.emit_by_name::<Transceiver>("add-transceiver", &[&Direction::Recvonly, &caps]);
        (recv, None)
    };
    if media == "video" {
        transceiver.set_property("do-nack", true);
    }
    Ok(stream)
}

impl Peer {
    pub(super) fn owns(&self, branch: &gst::Object) -> bool {
        self.rtc.upcast_ref::<gst::Object>() == branch
            || self
                .streams
                .lock()
                .unwrap()
                .iter()
                .any(|s| s.branch.upcast_ref::<gst::Object>() == branch)
    }

    pub(super) fn camera_sink(&self) -> Option<gst::Element> {
        self.streams
            .lock()
            .unwrap()
            .iter()
            .find_map(|s| s.branch.by_name("screen"))
    }

    pub(super) fn sample(&mut self, now: std::time::Instant, live_video: bool) {
        if self.rtc.property::<StateOfPeer>("connection-state") == StateOfPeer::Connected {
            self.monitor.poll(&self.rtc, now, live_video);
        } else {
            self.monitor.disconnected();
        }
    }

    pub(super) fn open(
        transport: Transport<'_>,
        media: &Media,
        id: &str,
        attempt: u64,
        publish: bool,
        subscribe: bool,
        offer: Option<String>,
    ) -> Result<Self> {
        let Transport {
            pipe,
            frames,
            screen,
            tx_overruns,
        } = transport;
        let rtc = gst::ElementFactory::make("webrtcbin")
            .name(format!("call-peer-{attempt}"))
            .property_from_str("bundle-policy", "max-bundle")
            // HPB subscriptions need room to reassemble relayed keyframes.
            // Keep the default receive buffer on those one-way connections.
            .property_if("latency", 100u32, publish)
            .build()
            .map_err(|_| CONNECTION)?;
        ice(&rtc, media)?;
        let bin = rtc.downcast_ref::<gst::Bin>().ok_or(CONNECTION)?;
        // Camera views display the latest decoded frame immediately.
        // Even small cross-stream adjustments can force a voice resync
        // during a burst of late packets, making the mixer skip speech.
        // Keep per-stream jitter buffering and RTCP feedback. Check the
        // plugin's enum before setting the mode introduced in 1.26.
        if subscribe
            && !screen
            && let Some(rtp) = bin.by_name("rtpbin")
            && let Some(sync) = rtp.find_property("rtcp-sync")
            && let Ok(mode) = gst::glib::Value::deserialize_with_pspec("never", &sync)
        {
            rtp.set_property_from_value("rtcp-sync", &mode);
        }
        // Request missing packets only after a sequence gap. Predicting the next
        // packet from frame timing can request retransmits on a clean connection.
        bin.connect_deep_element_added(|_, _, element| {
            if element.has_property("rtx-next-seqnum") {
                element.set_property("rtx-next-seqnum", false);
            }
        });
        let streams = Arc::new(Mutex::new(Vec::new()));
        let mut peer = Self {
            attempt,
            monitor: quality::Monitor::new(screen),
            sends_video: false,
            outgoing_opus: None,
            wants_fec: false,
            stopped: media.stopped.clone(),
            rtc: rtc.clone(),
            streams: streams.clone(),
            pending: offer.is_none().then(Vec::new),
        };
        let weak = pipe.downgrade();
        let name = id.to_owned();
        let events = media.events.clone();
        let frames = frames.clone();
        rtc.connect_pad_added(move |_, pad| {
            if pad.direction() != gst::PadDirection::Src {
                return;
            }
            if let Some(pipe) = weak.upgrade() {
                match receive(&pipe, pad, &frames, &name, screen) {
                    Ok(stream) => streams.lock().unwrap().push(stream),
                    Err(_) => {
                        let _ = events.try_send(MediaEvent::Connection {
                            attempt,
                            connected: false,
                        });
                    }
                }
            }
        });
        let events = media.events.clone();
        let transport_ready = Arc::new(AtomicBool::new(false));
        let ready = transport_ready.clone();
        rtc.connect_notify(Some("connection-state"), move |rtc, _| {
            let connected = match rtc.property::<StateOfPeer>("connection-state") {
                StateOfPeer::Connected => true,
                StateOfPeer::Failed => false,
                StateOfPeer::Disconnected if !screen => {
                    let _ = events.try_send(MediaEvent::Interrupted { attempt });
                    return;
                }
                _ => return,
            };
            ready.store(connected, Ordering::Relaxed);
            let _ = events.try_send(MediaEvent::Connection { attempt, connected });
        });
        let events = media.events.clone();
        let send = move |signal| {
            events
                .try_send(MediaEvent::Send { attempt, signal })
                .map_err(|_| CONNECTION)
        };
        // ICE gathering may race the set-local-description callback. Serialize
        // the description before its candidates and use the negotiated MID.
        let local = Arc::new(Mutex::new((
            Vec::<String>::new(),
            Vec::<(u32, String)>::new(),
        )));
        let ice = local.clone();
        let emit = send.clone();
        rtc.connect("on-ice-candidate", false, move |args| {
            let line = args[1].get::<u32>().ok()?;
            let candidate = args[2].get::<String>().ok()?;
            let mut queue = ice.lock().unwrap();
            if let Some(mid) = queue.0.get(line as usize) {
                let _ = emit(if candidate.is_empty() {
                    Signal::End
                } else {
                    Signal::Candidate {
                        line,
                        mid: mid.clone(),
                        candidate,
                    }
                });
            } else if queue.1.len() < 128 {
                queue.1.push((line, candidate));
            }
            None
        });
        pipe.add(&rtc).map_err(|_| CONNECTION)?;
        rtc.sync_state_with_parent().map_err(|_| CONNECTION)?;
        let remote = offer
            .as_deref()
            .map(|s| parse(s, Kind::Offer))
            .transpose()?;
        let mut tracks = Vec::new();
        if let Some(d) = &remote {
            for m in d.sdp().medias() {
                let (name, codec) = match m.media() {
                    Some("audio") if !screen => ("audio", "opus/"),
                    Some("video") => ("video", "vp8/"),
                    _ => continue,
                };
                if tracks.iter().any(|(n, _)| *n == name) {
                    return Err(CONNECTION);
                }
                let payload = m
                    .attributes()
                    .filter(|a| a.key() == "rtpmap")
                    .filter_map(|a| a.value())
                    .find_map(|v| {
                        let (pt, fmt) = v.split_once(' ')?;
                        fmt.to_ascii_lowercase()
                            .starts_with(codec)
                            .then(|| pt.parse::<u8>().ok())
                            .flatten()
                    })
                    .filter(|pt| *pt < 128)
                    .ok_or(CONNECTION)?;
                tracks.push((name, payload));
            }
        } else {
            if !screen {
                tracks.push(("audio", 111));
            }
            tracks.push(("video", 96));
        }
        if screen && tracks.is_empty() {
            return Err(CONNECTION);
        }
        let mut incoming_opus = None;
        for (name, pt) in tracks {
            if !subscribe && pipe.by_name(name).is_none() {
                continue;
            }
            if subscribe && name == "audio" {
                incoming_opus = Some(pt);
                // Ringback starts the mixer before remote pads exist. Allow
                // for this peer's jitter buffer and one Opus packet while
                // the decoder is linked, or the mixer drops the first word.
                let latency = u64::from(rtc.property::<u32>("latency"));
                pipe.by_name("mix")
                    .ok_or(DEVICE)?
                    .set_property("min-upstream-latency", (latency + PACKET_MS) * 1_000_000);
            }
            let ready = (!screen).then_some(&transport_ready);
            if let Some(stream) = track(&rtc, pipe, name, pt, publish, subscribe, ready)? {
                if name == "audio" {
                    peer.outgoing_opus = Some(pt);
                    // This queue can lose encoded speech before the RTP
                    // payloader assigns sequence numbers. RTCP cannot see it.
                    if let Some(count) = tx_overruns {
                        count_overruns(stream.branch.by_name("outgoing").ok_or(DEVICE)?, count);
                    }
                } else {
                    peer.sends_video = true;
                }
                peer.streams.lock().unwrap().push(stream);
            }
        }
        if let Some(d) = &remote {
            wait(&media.stopped, &rtc, "set-remote-description", Some(d))?;
            peer.wants_fec = requests_fec(d, peer.outgoing_opus);
        }
        let mut d = wait(
            &media.stopped,
            &rtc,
            if remote.is_some() {
                "create-answer"
            } else {
                "create-offer"
            },
            None,
        )?
        .ok_or(CONNECTION)?;
        if let Some(pt) = incoming_opus {
            advertise_fec(&mut d, pt)?;
        }
        let text = d.sdp().as_text().map_err(|_| CONNECTION)?;
        wait(&media.stopped, &rtc, "set-local-description", Some(&d))?;
        send(if remote.is_some() {
            Signal::Answer(text)
        } else {
            Signal::Offer(text)
        })?;
        let mut queue = local.lock().unwrap();
        queue.0 = d
            .sdp()
            .medias()
            .enumerate()
            .map(|(i, m)| {
                m.attribute_val("mid")
                    .map(str::to_owned)
                    .unwrap_or_else(|| i.to_string())
            })
            .collect();
        for (line, candidate) in std::mem::take(&mut queue.1) {
            if let Some(mid) = queue.0.get(line as usize) {
                send(if candidate.is_empty() {
                    Signal::End
                } else {
                    Signal::Candidate {
                        line,
                        mid: mid.clone(),
                        candidate,
                    }
                })?;
            }
        }
        Ok(peer)
    }
    pub(super) fn remote(&mut self, signal: Signal) -> Result<()> {
        if let Signal::Answer(sdp) = signal {
            let d = parse(&sdp, Kind::Answer)?;
            wait(&self.stopped, &self.rtc, "set-remote-description", Some(&d))?;
            self.wants_fec = requests_fec(&d, self.outgoing_opus);
            for ice in self.pending.take().unwrap_or_default() {
                self.remote(ice)?;
            }
        } else if let Some(pending) = &mut self.pending {
            if pending.len() >= 128 {
                return Err(CONNECTION);
            }
            pending.push(signal);
        } else if let Signal::Candidate {
            line, candidate, ..
        } = signal
        {
            self.rtc
                .emit_by_name::<()>("add-ice-candidate", &[&line, &candidate]);
        } else if matches!(signal, Signal::End) {
            self.rtc
                .emit_by_name::<()>("add-ice-candidate", &[&0u32, &""]);
        }
        Ok(())
    }
}

// Setup errors and normal removal must release the same resources.
impl Drop for Peer {
    fn drop(&mut self) {
        let Some(pipe) = self.rtc.parent().and_downcast::<gst::Pipeline>() else {
            return;
        };
        // Disconnect the live fan-out before shutting down a peer. Otherwise
        // a flushing branch can stop the shared encoder for other participants.
        let outgoing = self
            .streams
            .lock()
            .unwrap()
            .extract_if(.., |s| s.tee.is_some())
            .collect::<Vec<_>>();
        drop(outgoing);
        let _ = stop_branch(&self.rtc);
        let incoming = std::mem::take(&mut *self.streams.lock().unwrap());
        drop(incoming);
        let _ = pipe.remove(&self.rtc);
    }
}
