//! Numeric measurements for the private Linux diagnostics build.
use super::*;

// Only detailed builds log these. Combine rates across mesh destinations
// and keep the worst jitter, without exposing individual connections.
#[derive(Default)]
pub(crate) struct Track {
    pub kbps: Option<u32>,
    pub jitter_ms: Option<u32>,
}

impl Track {
    fn add_rate(&mut self, before: Option<u64>, after: Option<u64>, elapsed: Duration) {
        if let (Some(a), Some(b)) = (before, after)
            && let Some(bytes) = b.checked_sub(a)
            && !elapsed.is_zero()
        {
            let rate = (bytes as f64 * 8.0 / elapsed.as_secs_f64() / 1000.0).round() as u32;
            self.kbps = Some(self.kbps.unwrap_or(0).saturating_add(rate));
        }
    }
}

#[derive(Default)]
pub(crate) struct CallDetail {
    pub tx_audio: Track,
    pub tx_video: Track,
    pub rx_audio: Track,
    pub rx_video: Track,
    pub mic: Option<Processing>,
    pub tx_audio_overruns: u32,
    pub rx_mix_drops: u32,
    pub opus_fec_percent: i32,
    pub stats_request_age_ms: Option<u32>,
    pub audio_feedback_age_ms: Option<u32>,
    pub video_feedback_age_ms: Option<u32>,
}

impl CallDetail {
    pub(super) fn include(&mut self, monitor: &mut Monitor, now: Instant) {
        // A single receiver report can appear in many polls. Keep its age
        // visible even after we stop using the report to tune the encoders.
        let age = |at| u32::try_from(now.duration_since(at).as_millis()).unwrap_or(u32::MAX);
        let feedback = |history: &History| history.0.map(|(at, _)| age(at));
        self.audio_feedback_age_ms = self.audio_feedback_age_ms.max(feedback(&monitor.audio));
        self.video_feedback_age_ms = self.video_feedback_age_ms.max(feedback(&monitor.video));
        let Some((at, next)) = monitor.fresh_bytes.take() else {
            return;
        };
        self.stats_request_age_ms = self.stats_request_age_ms.max(Some(age(at)));
        let tx_audio = monitor.audio.recent(now).and_then(|r| r.jitter_ms);
        let tx_video = monitor.video.recent(now).and_then(|r| r.jitter_ms);
        let rx_audio = monitor.received_audio.and_then(|r| r.jitter_ms);
        let rx_video = monitor.received_video.and_then(|r| r.jitter_ms);
        self.tx_audio.jitter_ms = self.tx_audio.jitter_ms.max(tx_audio);
        self.tx_video.jitter_ms = self.tx_video.jitter_ms.max(tx_video);
        self.rx_audio.jitter_ms = self.rx_audio.jitter_ms.max(rx_audio);
        self.rx_video.jitter_ms = self.rx_video.jitter_ms.max(rx_video);
        if let Some((then, prev)) = monitor.previous_bytes.replace((at, next)) {
            let elapsed = at.duration_since(then);
            self.tx_audio
                .add_rate(prev.tx_audio, next.tx_audio, elapsed);
            self.tx_video
                .add_rate(prev.tx_video, next.tx_video, elapsed);
            self.rx_audio
                .add_rate(prev.rx_audio, next.rx_audio, elapsed);
            self.rx_video
                .add_rate(prev.rx_video, next.rx_video, elapsed);
        }
    }
}

#[test]
fn detailed_rates_need_two_samples_and_use_each_rtp_clock() {
    gst::init().unwrap();
    let stats = |bytes: u64| {
        let stream = |kind, direction, rate, field, count| {
            let source = gst::Structure::builder("source")
                .field("clock-rate", rate)
                .field("have-rb", true)
                .field("rb-jitter", 960u32)
                .field("rb-exthighestseq", 31u32)
                .field("rb-fractionlost", 0u32)
                .field("rb-packetslost", 0i32)
                .field("jitter", 900u32)
                .field("packets-received", 50u64)
                .field("packets-lost", 0i32)
                .build();
            gst::Structure::builder("stream")
                .field("type", direction)
                .field("kind", kind)
                .field(field, count)
                .field("gst-rtpsource-stats", source)
                .build()
        };
        gst::Structure::builder("stats")
            .field(
                "local",
                stream(
                    "audio",
                    WebRTCStatsType::OutboundRtp,
                    48000,
                    "bytes-sent",
                    bytes,
                ),
            )
            .field(
                "remote",
                stream(
                    "video",
                    WebRTCStatsType::InboundRtp,
                    90000,
                    "bytes-received",
                    bytes * 20,
                ),
            )
            .build()
    };
    let regular = Sample::read(&stats(10), false);
    assert!(regular.bytes.is_none() && regular.audio.unwrap().jitter_ms.is_none());
    let mut m = Monitor::new(false);
    let start = Instant::now();
    let mut read = |secs, bytes| {
        let now = start + Duration::from_secs(secs);
        m.observe(now, Sample::read(&stats(bytes), true), true);
        let mut detail = CallDetail::default();
        detail.include(&mut m, now);
        detail
    };
    assert_eq!(read(0, 1000).tx_audio.kbps, None);
    let detail = read(2, 11000);
    assert_eq!(detail.tx_audio.kbps, Some(40));
    assert_eq!(detail.tx_audio.jitter_ms, Some(20));
    assert_eq!(detail.audio_feedback_age_ms, Some(2000));
    assert_eq!(detail.rx_video.kbps, Some(800));
    assert_eq!(detail.rx_video.jitter_ms, Some(10));
    assert_eq!(detail.rx_audio.kbps, None);
    assert_eq!(read(3, 11000).rx_video.kbps, Some(0));
    assert_eq!(read(4, 200).tx_audio.kbps, None);
    let stale = read(13, 300);
    assert_eq!(stale.tx_audio.jitter_ms, None);
    assert_eq!(stale.audio_feedback_age_ms, Some(13000));

    // A long wait to consume the result must not dilute an earlier rate.
    let at = start + Duration::from_secs(14);
    m.observe(at, Sample::read(&stats(5300), true), true);
    let mut delayed = CallDetail::default();
    delayed.include(&mut m, at + Duration::from_millis(2500));
    assert_eq!(delayed.stats_request_age_ms, Some(2500));
    assert_eq!(delayed.tx_audio.kbps, Some(40));
}
