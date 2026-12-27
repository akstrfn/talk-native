//! Outgoing audio and video share an uplink. Use fresh RTCP receiver
//! reports to back off video first. Incoming loss belongs to the remote
//! sender and must never drive our encoder.
mod detail;
use super::*;
pub(crate) use detail::CallDetail;
use gst_webrtc::WebRTCStatsType;
use std::sync::atomic::AtomicI32;
use std::sync::mpsc::{Receiver, SyncSender, TryRecvError, sync_channel};
use std::time::Instant;

const START_KBPS: i32 = 1800;
const SHARE_KBPS: i32 = 2500;
const MAX_KBPS: i32 = 3200;
const MIN_KBPS: i32 = 240;

// RFC 3550 reception report block. Loss is measured in parts per thousand.
#[derive(Clone, Copy, Default)]
struct Report {
    sequence: u32,
    lost: i32,
    loss: u32,
    rtt_ms: u32,
    jitter_ms: Option<u32>,
}

// Both kinds of jitter in gst-rtpsource-stats use RTP clock ticks.
fn jitter_ms(source: &gst::StructureRef, name: &str) -> Option<u32> {
    let rate = source.get::<i32>("clock-rate").ok()?;
    let ticks = source.get::<u32>(name).ok()?;
    (rate > 0).then(|| (f64::from(ticks) * 1000.0 / f64::from(rate)).round() as u32)
}

impl Report {
    fn read(source: &gst::StructureRef, detailed: bool) -> Option<Self> {
        if !source.get::<bool>("have-rb").ok()? {
            return None;
        }
        let fraction = source.get::<u32>("rb-fractionlost").ok()?;
        let rtt = source.get::<u32>("rb-round-trip").unwrap_or(0);
        Some(Self {
            sequence: source.get("rb-exthighestseq").ok()?,
            lost: source.get("rb-packetslost").ok()?,
            loss: fraction.min(255) * 1000 / 256,
            rtt_ms: ((u64::from(rtt) * 1000 + 32768) >> 16) as u32,
            jitter_ms: if detailed {
                jitter_ms(source, "rb-jitter")
            } else {
                None
            },
        })
    }
}

#[derive(Default)]
struct Sample {
    audio: Option<Report>,
    video: Option<Report>,
    received_audio: Option<Received>,
    received_video: Option<Received>,
    bytes: Option<Bytes>,
}

#[derive(Default, Clone, Copy)]
struct Bytes {
    tx_audio: Option<u64>,
    tx_video: Option<u64>,
    rx_audio: Option<u64>,
    rx_video: Option<u64>,
}

#[derive(Clone, Copy, Default)]
struct Received {
    packets: u64,
    lost: i32,
    jitter_ms: Option<u32>,
}

impl Received {
    fn read(source: &gst::StructureRef, detailed: bool) -> Option<Self> {
        Some(Self {
            packets: source.get("packets-received").ok()?,
            // The top-level jitter-buffer count may refer to another
            // bundled track. Use the counters on this RTP source.
            lost: source.get("packets-lost").ok()?,
            jitter_ms: if detailed {
                jitter_ms(source, "jitter")
            } else {
                None
            },
        })
    }

    fn loss(self, previous: Option<Self>) -> Option<u32> {
        let last = previous.unwrap_or_default();
        let received = self.packets.checked_sub(last.packets)?;
        let lost = self.lost.saturating_sub(last.lost).max(0) as u64;
        let expected = received.saturating_add(lost);
        (expected > 0).then(|| (lost * 1000 / expected) as u32)
    }
}

impl Sample {
    // Extract only these counters. No candidates, stream IDs or raw stats
    // leave the GStreamer callback. One audio and one VP8 track per peer.
    fn read(stats: &gst::StructureRef, detailed: bool) -> Self {
        let mut sample = Self {
            bytes: detailed.then(Bytes::default),
            ..Self::default()
        };
        for (_, value) in stats.iter() {
            let Ok(s) = value.get::<&gst::StructureRef>() else {
                continue;
            };
            let Ok(source) = s.get::<&gst::StructureRef>("gst-rtpsource-stats") else {
                continue;
            };
            match (s.get::<WebRTCStatsType>("type"), s.get::<&str>("kind")) {
                (Ok(WebRTCStatsType::OutboundRtp), Ok("audio")) => {
                    sample.audio = Report::read(source, detailed);
                    if let Some(b) = &mut sample.bytes {
                        b.tx_audio = s.get("bytes-sent").ok();
                    }
                }
                (Ok(WebRTCStatsType::OutboundRtp), Ok("video")) => {
                    sample.video = Report::read(source, detailed);
                    if let Some(b) = &mut sample.bytes {
                        b.tx_video = s.get("bytes-sent").ok();
                    }
                }
                (Ok(WebRTCStatsType::InboundRtp), Ok("audio")) => {
                    sample.received_audio = Received::read(source, detailed);
                    if let Some(b) = &mut sample.bytes {
                        b.rx_audio = s.get("bytes-received").ok();
                    }
                }
                (Ok(WebRTCStatsType::InboundRtp), Ok("video")) => {
                    sample.received_video = Received::read(source, detailed);
                    if let Some(b) = &mut sample.bytes {
                        b.rx_video = s.get("bytes-received").ok();
                    }
                }
                _ => {}
            }
        }
        sample
    }
}

#[derive(Default)]
struct History(Option<(Instant, Report)>);
impl History {
    fn recent(&self, now: Instant) -> Option<Report> {
        self.0
            .filter(|(at, _)| now.duration_since(*at) < Duration::from_secs(12))
            .map(|(_, r)| r)
    }

    fn update(&mut self, now: Instant, mut next: Report) -> Option<(u32, u32)> {
        let mut delay_rise = 0;
        if let Some((_, last)) = self.0 {
            let count = next.sequence.wrapping_sub(last.sequence);
            // Reading stats is independent of when the receiver sends RTCP.
            if count == 0 || count > i32::MAX as u32 {
                return None;
            }
            // Bundled reports can repeat the last sequence with a zero
            // fraction even when cumulative loss increased since our poll.
            let lost = (i64::from(next.lost) - i64::from(last.lost)).clamp(0, i64::from(count));
            next.loss = (lost * 1000 / i64::from(count)) as u32;
            if last.rtt_ms != 0 {
                delay_rise = next.rtt_ms.saturating_sub(last.rtt_ms);
            }
        }
        self.0 = Some((now, next));
        Some((next.loss, delay_rise))
    }
}

pub(super) struct Monitor {
    pending: Option<(Instant, Receiver<Sample>)>,
    audio: History,
    video: History,
    kbps: i32,
    clean: u8,
    received_audio: Option<Received>,
    received_video: Option<Received>,
    received_loss: Loss,
    previous_bytes: Option<(Instant, Bytes)>,
    fresh_bytes: Option<(Instant, Bytes)>,
    rendered: Option<u64>,
}

impl Monitor {
    pub(super) fn new(screen: bool) -> Self {
        Self {
            pending: None,
            audio: History::default(),
            video: History::default(),
            kbps: if screen { SHARE_KBPS } else { START_KBPS },
            clean: 0,
            received_audio: None,
            received_video: None,
            received_loss: Loss::default(),
            previous_bytes: None,
            fresh_bytes: None,
            rendered: None,
        }
    }

    pub(super) fn disconnected(&mut self) {
        self.pending = None;
        self.clean = 0;
        self.received_audio = None;
        self.received_video = None;
        self.previous_bytes = None;
        self.fresh_bytes = None;
    }

    fn request_sample(&mut self, now: Instant, live_video: bool) -> Option<SyncSender<Sample>> {
        if let Some((at, rx)) = &self.pending
            && now.duration_since(*at) < Duration::from_secs(3)
        {
            match rx.try_recv() {
                Ok(sample) => self.observe(*at, sample, live_video),
                Err(TryRecvError::Empty) => return None,
                Err(TryRecvError::Disconnected) => {}
            }
        }
        // Replace the receiver even if the old callback never ran. A late
        // reply then has no path to the current sample or bitrate controller.
        let (tx, rx) = sync_channel(1);
        self.pending = Some((now, rx));
        Some(tx)
    }

    pub(super) fn poll(&mut self, rtc: &gst::Element, now: Instant, live_video: bool) {
        let Some(tx) = self.request_sample(now, live_video) else {
            return;
        };
        let detailed = crate::logging::detailed();
        let promise = gst::Promise::with_change_func(move |reply| {
            if let Ok(Some(stats)) = reply {
                let _ = tx.try_send(Sample::read(stats, detailed));
            }
        });
        rtc.emit_by_name::<()>("get-stats", &[&None::<gst::Pad>, &promise]);
    }

    fn observe(&mut self, now: Instant, sample: Sample, live_video: bool) {
        self.fresh_bytes = sample.bytes.map(|bytes| (now, bytes));
        self.received_loss = Loss {
            audio: sample
                .received_audio
                .and_then(|r| r.loss(self.received_audio)),
            video: sample
                .received_video
                .and_then(|r| r.loss(self.received_video)),
        };
        self.received_audio = sample.received_audio;
        self.received_video = sample.received_video;
        let audio = sample.audio.and_then(|r| self.audio.update(now, r));
        let video = sample.video.and_then(|r| self.video.update(now, r));
        if audio.is_none() && video.is_none() {
            return;
        }
        let (voice, a_delay) = audio.unwrap_or_default();
        let (picture, v_delay) = video.unwrap_or_default();
        let loss = voice.max(picture);
        if loss >= 80 {
            self.kbps = (self.kbps / 2).max(MIN_KBPS);
            self.clean = 0;
        } else if voice >= 20 || picture >= 30 || a_delay.max(v_delay) >= 150 {
            self.kbps = (self.kbps * 3 / 4).max(MIN_KBPS);
            self.clean = 0;
        } else if loss >= 10 || self.audio.recent(now).is_some_and(|r| r.loss >= 10) {
            self.clean = 0;
        } else if video.is_some() || !live_video {
            self.clean += 1;
            if self.clean >= 2 {
                self.kbps = (self.kbps + 200).min(MAX_KBPS);
                self.clean = 0;
            }
        }
    }

    pub(super) fn opus_loss(&self) -> i32 {
        self.audio
            .recent(Instant::now())
            .map_or(8, |r| ((r.loss + 5) / 10).clamp(5, 25) as i32)
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Loss {
    pub audio: Option<u32>,
    pub video: Option<u32>,
}

impl Loss {
    fn include(&mut self, other: Self) {
        self.audio = self.audio.max(other.audio);
        self.video = self.video.max(other.video);
    }
}

// Values exposed to the UI and the regular saved-session logger.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Snapshot {
    pub sent: Loss,
    pub received: Loss,
    pub rtt_ms: Option<u32>,
    pub mic_overruns: Option<u32>,
    pub camera: Option<(u32, u32, i32)>,
    pub incoming: Option<(u32, u32, u32)>,
}

fn size(element: &gst::Element) -> Option<(u32, u32)> {
    let caps = element.static_pad("sink")?.current_caps()?;
    let s = caps.structure(0)?;
    let dimension = |field: &str| u32::try_from(s.get::<i32>(field).ok()?).ok();
    Some((dimension("width")?, dimension("height")?))
}

impl Snapshot {
    fn include_loss(&mut self, other: Self) {
        self.sent.include(other.sent);
        self.received.include(other.received);
        self.rtt_ms = self.rtt_ms.max(other.rtt_ms);
    }

    fn include_peer(
        &mut self,
        peer: &mut peer::Peer,
        now: Instant,
        display_interval: Option<Duration>,
    ) {
        let audio = peer.monitor.audio.recent(now);
        let video = peer.monitor.video.recent(now);
        self.sent.include(Loss {
            audio: audio.map(|r| r.loss),
            video: video.map(|r| r.loss),
        });
        for r in [audio, video].into_iter().flatten() {
            if r.rtt_ms > 0 {
                self.rtt_ms = self.rtt_ms.max(Some(r.rtt_ms));
            }
        }
        self.received
            .include(std::mem::take(&mut peer.monitor.received_loss));
        // The largest active camera is representative of the main view.
        // Always update the baseline, but only report uninterrupted intervals.
        if let Some(sink) = peer.camera_sink()
            && let Some((w, h)) = size(&sink)
            && let Ok(count) = sink
                .property::<gst::Structure>("stats")
                .get::<u64>("rendered")
            && let Some(previous) = peer.monitor.rendered.replace(count)
            && let Some(elapsed) = display_interval
            && let Some(frames) = count.checked_sub(previous)
        {
            let fps = (frames as f64 / elapsed.as_secs_f64()).round() as u32;
            if self
                .incoming
                .is_none_or(|(x, y, f)| (fps > 0, w * h, fps) > (f > 0, x * y, f))
            {
                self.incoming = Some((w, h, fps));
            }
        }
    }
}

#[derive(Default)]
pub(super) struct Diagnostics {
    window: Option<(Instant, Snapshot)>,
    pub(super) tx_audio_overruns: Arc<AtomicU32>,
    pub(super) rx_mix_drops: u32,
}

impl Diagnostics {
    fn record(&mut self, now: Instant, mut snapshot: Snapshot) {
        if let Some((start, previous)) = self.window {
            snapshot.include_loss(previous);
            if now.duration_since(start) >= Duration::from_secs(10) {
                crate::logging::call_quality(snapshot);
                self.window = None;
            } else {
                self.window = Some((start, snapshot));
            }
        } else {
            self.window = Some((now, snapshot));
        }
    }
}

impl Drop for Diagnostics {
    fn drop(&mut self) {
        if let Some((_, snapshot)) = self.window {
            crate::logging::call_quality(snapshot);
        }
    }
}

// Count each mesh destination. A shared screen gets twice the camera's
// weight for legibility. The minimum applies to the whole upload budget.
fn targets(budget: i32, cameras: i32, shares: i32) -> (i32, i32) {
    let parts = (cameras + 2 * shares).max(1);
    (budget / parts, 2 * budget / parts)
}

// Even reading target-bitrate can wait seconds for a busy VP8 encoder.
// The control worker publishes the latest target. Apply it on the streaming
// thread between frames, where it cannot contend with an ongoing encode.
pub(super) struct VideoRate {
    encoder: gst::Element,
    requested: i32,
    pending: Arc<AtomicI32>,
}

impl VideoRate {
    pub(super) fn attach(pipe: &gst::Pipeline, name: &str) -> Result<Self> {
        let encoder = pipe.by_name(name).ok_or(DEVICE)?;
        // VP8 workers can spend more time waiting for each other than
        // encoding when oversubscribed. Leave room for audio, decoding
        // and a second encoder when sharing the screen.
        let threads =
            std::thread::available_parallelism().map_or(1, |n| (n.get() / 2).clamp(1, 4) as i32);
        encoder.set_property("threads", threads);
        // Both pipelines attach before PLAYING.
        let requested = encoder.property::<i32>("target-bitrate");
        let pending = Arc::new(AtomicI32::new(-1));
        let next = pending.clone();
        encoder
            .static_pad("sink")
            .ok_or(DEVICE)?
            .add_probe(gst::PadProbeType::BUFFER, move |pad, _| {
                let target = next.swap(-1, Ordering::Relaxed);
                if target >= 0
                    && let Some(enc) = pad.parent_element()
                {
                    enc.set_property("target-bitrate", target);
                }
                gst::PadProbeReturn::Ok
            })
            .ok_or(DEVICE)?;
        Ok(Self {
            encoder,
            requested,
            pending,
        })
    }

    pub(super) fn set(&mut self, kbps: i32) {
        let target = kbps * 1000;
        if self.requested != target {
            self.requested = target;
            self.pending.store(target, Ordering::Relaxed);
        }
    }
}

impl Engine {
    pub(super) fn tune(&mut self) {
        let now = Instant::now();
        if self
            .last_sample
            .is_some_and(|last| now.duration_since(last) < Duration::from_secs(1))
        {
            return;
        }
        let control_interval = self
            .last_sample
            .replace(now)
            .map(|last| now.duration_since(last));
        let mut snapshot = Snapshot::default();
        let detailed = crate::logging::detailed();
        let mut detail = detailed.then(CallDetail::default);
        let mut stage = now;
        let mut check = |label| {
            if detailed {
                let end = Instant::now();
                crate::logging::call_delay(label, end.duration_since(stage));
                stage = end;
            }
        };
        let mut budget = MAX_KBPS;
        let mut cameras = 0;
        let mut shares = 0;
        let camera_active = self.camera.as_ref().is_some_and(|c| c.source.is_some());
        let display = &self.frames.display;
        let display_interval = control_interval.filter(|_| {
            !display.hidden.load(Ordering::Acquire)
                && !display.interrupted.swap(false, Ordering::Relaxed)
        });
        for peer in self.peers.values_mut() {
            let live_video = peer.sends_video && camera_active;
            peer.sample(now, live_video);
            check("stats");
            if let Some(detail) = &mut detail {
                detail.include(&mut peer.monitor, now);
            }
            snapshot.include_peer(peer, now, display_interval);
            check("decode-stats");
            if live_video {
                cameras += 1;
                budget = budget.min(peer.monitor.kbps);
            } else {
                // Black frames cannot establish capacity for a live camera.
                // Audio loss still needs to slow a simultaneous screen share.
                if peer.monitor.kbps < START_KBPS {
                    budget = budget.min(peer.monitor.kbps);
                } else {
                    peer.monitor.kbps = START_KBPS;
                    peer.monitor.clean = 0;
                }
            }
        }
        for peer in self.screens.publishers() {
            peer.sample(now, true);
            shares += 1;
            budget = budget.min(peer.monitor.kbps);
        }
        check("share-stats");
        let opus_fec_percent = self.configure_opus();
        check("opus");
        let (camera, screen) = targets(budget, cameras, shares);
        if cameras > 0
            && let Some(rate) = &mut self.camera_rate
        {
            rate.set(camera);
            snapshot.camera = size(&rate.encoder).map(|(w, h)| (w, h, camera));
            check("camera-size");
        }
        if shares > 0 {
            self.screens.set_bitrate(screen);
        }
        if !self.peers.is_empty() {
            snapshot.mic_overruns = self
                .mic
                .as_ref()
                .map(|m| m.overruns.load(Ordering::Relaxed));
            if let Some(mut detail) = detail {
                detail.opus_fec_percent = opus_fec_percent;
                detail.tx_audio_overruns =
                    self.diagnostics.tx_audio_overruns.load(Ordering::Relaxed);
                detail.rx_mix_drops = self.diagnostics.rx_mix_drops;
                detail.mic = self
                    .mic
                    .as_ref()
                    .filter(|m| m.source.is_some())
                    .map(|m| m.processing);
                crate::logging::call_sample(snapshot, detail, control_interval);
            }
            self.diagnostics.record(now, snapshot);
        }
        *self.frames.quality.lock().unwrap() = Some(snapshot);
    }
}

#[test]
fn stalled_stats_expire_and_late_loss_cannot_drive_the_bitrate() {
    let now = Instant::now();
    let mut m = Monitor::new(false);
    let loss = || Sample {
        video: Some(Report {
            loss: 100,
            ..Report::default()
        }),
        ..Sample::default()
    };
    let stalled = m.request_sample(now, true).unwrap();
    assert!(
        m.request_sample(now + Duration::from_secs(2), true)
            .is_none()
    );
    let slow = m
        .request_sample(now + Duration::from_secs(3), true)
        .unwrap();
    assert!(stalled.try_send(loss()).is_err());
    slow.try_send(loss()).unwrap();
    let fresh = m
        .request_sample(now + Duration::from_secs(6), true)
        .unwrap();
    assert_eq!(m.kbps, START_KBPS);
    fresh.try_send(loss()).unwrap();
    let _ = m.request_sample(now + Duration::from_secs(7), true);
    assert_eq!(m.kbps, START_KBPS / 2);
}

#[test]
fn repeated_reports_cannot_drive_the_bitrate_and_recovery_is_gradual() {
    let now = Instant::now();
    let mut m = Monitor::new(false);
    let mut report = |sequence, lost| {
        m.observe(
            now,
            Sample {
                video: Some(Report {
                    sequence,
                    lost,
                    ..Report::default()
                }),
                ..Sample::default()
            },
            true,
        );
        m.kbps
    };
    assert_eq!(report(100, 0), START_KBPS);
    // A zero fraction with increased cumulative loss on a bundled connection.
    assert_eq!(report(200, 15), 900);
    assert_eq!(report(200, 15), 900);
    assert_eq!(report(199, 14), 900);
    assert_eq!(report(300, 15), 900);
    assert_eq!(report(400, 15), 1100);
    for i in 5..40 {
        report(i * 100, 15);
    }
    assert_eq!(report(4000, 15), MAX_KBPS);
    for i in 41..50 {
        report(i * 100, i as i32 * 25);
    }
    assert_eq!(report(5000, 1250), MIN_KBPS);
}

#[test]
fn clean_audio_alone_cannot_restore_a_live_camera() {
    let now = Instant::now();
    let mut m = Monitor::new(false);
    let video = Some(Report {
        sequence: 10,
        loss: 100,
        ..Report::default()
    });
    m.observe(
        now,
        Sample {
            video,
            ..Sample::default()
        },
        true,
    );
    for sequence in 1..=4 {
        let audio = Some(Report {
            sequence,
            ..Report::default()
        });
        m.observe(
            now + Duration::from_secs(20 + u64::from(sequence)),
            Sample {
                video,
                audio,
                ..Sample::default()
            },
            sequence <= 2,
        );
        if sequence == 2 {
            assert_eq!(m.kbps, 900);
        }
    }
    // Audio can clear its own restriction on a separate screen share.
    assert_eq!(m.kbps, 1100);
}

#[test]
fn mesh_copies_fit_the_total_video_budget() {
    assert_eq!(targets(MIN_KBPS, 8, 0).0, 30);
    let (camera, screen) = targets(MIN_KBPS, 8, 8);
    assert_eq!(8 * (camera + screen), MIN_KBPS);
    assert_eq!(screen, 2 * camera);
}
