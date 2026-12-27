//! Check the voice signal through WebRTC, decoding and the far-end mixer.
use super::*;
use std::sync::atomic::AtomicUsize;

const SECOND: usize = 48_000 * 2; // mono S16LE
const MAX_BYTES: usize = 120 * SECOND;

// Short, separated bursts so silence, a steady tone and a missing syllable
// are distinguishable. An optional synthetic speech fixture can replace them.
fn bursts() -> Vec<u8> {
    [330, 0, 550, 660, 0, 440, 0, 550, 0, 330, 660, 0]
        .into_iter()
        .flat_map(|hz| {
            (0..9600).flat_map(move |i| {
                let phase = std::f32::consts::TAU * hz as f32 * i as f32 / 48_000.;
                ((phase.sin() * 6000.) as i16).to_le_bytes()
            })
        })
        .collect()
}

fn tap(element: gst::Element, limit: usize) -> Arc<Mutex<Vec<u8>>> {
    let pcm = Arc::new(Mutex::new(Vec::with_capacity(limit)));
    let samples = pcm.clone();
    let input = element.static_pad("sink").unwrap();
    input.add_probe(gst::PadProbeType::BUFFER, move |_, probe| {
        let data = probe.buffer().unwrap().map_readable().unwrap();
        let mut samples = samples.lock().unwrap();
        let count = data.len().min(limit - samples.len());
        samples.extend_from_slice(&data[..count]);
        if samples.len() == limit {
            gst::PadProbeReturn::Remove
        } else {
            gst::PadProbeReturn::Ok
        }
    });
    pcm
}

// Compare 10 ms envelopes, allowing for receiver buffering and automatic
// gain. This catches missing bursts and shifts in speech timing.
fn envelope(pcm: &[u8]) -> Vec<f64> {
    pcm.as_chunks::<{ SECOND / 100 }>()
        .0
        .iter()
        .map(|chunk| {
            chunk
                .as_chunks::<2>()
                .0
                .iter()
                .map(|&v| f64::from(i16::from_le_bytes(v).unsigned_abs()))
                .sum()
        })
        .collect()
}

fn correlation(a: &[f64], b: &[f64]) -> f64 {
    let mean = |v: &[f64]| v.iter().sum::<f64>() / v.len() as f64;
    let (ma, mb) = (mean(a), mean(b));
    let (mut aa, mut bb, mut ab) = (0., 0., 0.);
    for (x, y) in a.iter().zip(b) {
        let (x, y) = (x - ma, y - mb);
        aa += x * x;
        bb += y * y;
        ab += x * y;
    }
    ab / (aa * bb).sqrt()
}

// A busy camera gradually falls 450 ms behind the microphone, then
// catches up. Change capture timestamps without stalling either stream.
fn lag_camera(engine: &Engine) {
    let start = std::time::Instant::now();
    element(engine, "vp8enc")
        .static_pad("sink")
        .unwrap()
        .add_probe(gst::PadProbeType::BUFFER, move |_, probe| {
            let ms = start.elapsed().as_millis() as u64;
            let lag = ms.saturating_sub(2000).min(15_000u64.saturating_sub(ms)) / 4;
            let frame = probe.buffer_mut().unwrap().make_mut();
            let pts = frame.pts().unwrap();
            frame.set_pts(pts.saturating_sub(gst::ClockTime::from_mseconds(lag.min(450))));
            gst::PadProbeReturn::Ok
        });
}

#[test]
fn streamed_audio() {
    let dir = std::env::var_os("TALK_SPEECH").map(std::path::PathBuf::from);
    let source = dir.as_ref().map_or_else(bursts, |d| {
        use std::io::Read;
        let mut bytes = Vec::new();
        std::fs::File::open(d.join("source.pcm"))
            .unwrap()
            .take(MAX_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .unwrap();
        bytes
    });
    assert!((SECOND..=MAX_BYTES).contains(&source.len()) && source.len().is_multiple_of(2));
    let expected = envelope(&source);
    let limit = source.len() + SECOND;
    let timeout = Duration::from_secs((limit / SECOND) as u64 + 5);
    let option = |name: &str| dir.is_some() && std::env::var_os(name).is_some();
    let skew = option("TALK_SPEECH_SKEW");
    assert!(
        !skew || source.len() >= 25 * SECOND,
        "provide 25 seconds of speech for camera lag"
    );
    let camera = skew || option("TALK_SPEECH_VIDEO");
    let mesh = option("TALK_SPEECH_MESH");
    let loss = option("TALK_SPEECH_LOSS");
    let mut sender = Side::with_devices(Devices { mic: true, camera });
    let mut receiver = Side::with_devices(Devices::default());

    // Feed silence until connected, then speak immediately. Keep GStreamer's
    // live capture timestamps and the normal WebRTC processing chain.
    let start = Arc::new(AtomicBool::new(false));
    let playing = start.clone();
    let offset = AtomicUsize::new(0);
    element(&sender.engine, "webrtcdsp")
        .static_pad("sink")
        .unwrap()
        .add_probe(gst::PadProbeType::BUFFER, move |_, probe| {
            let mut pcm = probe
                .buffer_mut()
                .unwrap()
                .make_mut()
                .map_writable()
                .unwrap();
            pcm.fill(0);
            if playing.load(Ordering::Relaxed) {
                let at = offset.fetch_add(pcm.len(), Ordering::Relaxed);
                if let Some(data) = source.get(at..) {
                    let n = pcm.len().min(data.len());
                    pcm[..n].copy_from_slice(&data[..n]);
                }
            }
            gst::PadProbeReturn::Ok
        });

    // Delay the answer until the encoder has seen 200 ms of audio. No old
    // audio should be waiting in the transport when negotiation completes.
    sender.connect(None, true, mesh);
    let encoder = element(&sender.engine, "opusenc");
    let warmup = tap(encoder.clone(), SECOND / 5);
    let deadline = std::time::Instant::now() + Duration::from_secs(8);
    while warmup.lock().unwrap().len() < SECOND / 5 {
        assert!(std::time::Instant::now() < deadline, "encoder stalled");
        std::thread::sleep(Duration::from_millis(10));
    }
    // GST_CLOCK_TIME_NONE until the first RTP packet.
    let check_waiting = |pay| {
        let stats = element(&sender.engine, pay).property::<gst::Structure>("stats");
        assert_eq!(
            stats.get::<u64>("running-time").unwrap(),
            u64::MAX,
            "{pay} sent before connection"
        );
    };
    check_waiting("rtpopuspay");
    if camera {
        check_waiting("rtpvp8pay");
    }
    if loss {
        drop_voice_packets(&sender.engine, 10);
    }
    while !sender.connected || !receiver.connected {
        assert!(std::time::Instant::now() < deadline, "audio did not start");
        sender.relay(&mut receiver, mesh, true);
        receiver.relay(&mut sender, mesh, true);
        std::thread::sleep(Duration::from_millis(10));
    }

    let processed = dir.as_ref().map(|_| tap(encoder, limit));
    let stalled = option("TALK_SPEECH_STALL");
    let tx_drops = Arc::new(AtomicU32::new(0));
    if stalled {
        // Stall the sender after encoding and before packet numbering.
        // The microphone, camera and simulated speaker keep running.
        let input = element(&sender.engine, "rtpopuspay")
            .static_pad("sink")
            .unwrap();
        let queue = input.peer().unwrap().parent_element().unwrap();
        assert_eq!(queue.name().as_str(), "outgoing");
        count_overruns(queue, &tx_drops);
        let seq = AtomicU32::new(1);
        input
            .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                if seq.fetch_add(1, Ordering::Relaxed).is_multiple_of(25) {
                    std::thread::sleep(Duration::from_millis(115));
                }
                gst::PadProbeReturn::Ok
            })
            .expect("install sender stall probe");
    }
    if skew {
        lag_camera(&sender.engine);
    }
    let heard = tap(receiver.engine.pipe.0.by_name("speaker").unwrap(), limit);
    start.store(true, Ordering::Relaxed);
    let started = std::time::Instant::now();
    let mut peak_loss = 0;
    // Statistics arrive one poll late. A one-second clip can finish before
    // the first loss reading. The recording taps stop at the same limit.
    while heard.lock().unwrap().len() < limit
        || (loss && peak_loss == 0 && started.elapsed() < Duration::from_secs(4))
    {
        assert!(started.elapsed() < timeout, "playout stalled");
        sender.engine.tune();
        receiver.engine.tune();
        if let Some(q) = receiver.engine.frames.take_quality() {
            peak_loss = peak_loss.max(q.received.audio.unwrap_or(0));
        }
        sender.relay(&mut receiver, mesh, true);
        receiver.relay(&mut sender, mesh, true);
        std::thread::sleep(Duration::from_millis(10));
    }
    let heard = std::mem::take(&mut *heard.lock().unwrap());
    let levels = envelope(&heard);
    let (offset, score) = levels
        .windows(expected.len())
        .enumerate()
        .map(|(i, window)| (i, correlation(&expected, window)))
        .filter(|(_, score)| score.is_finite())
        .max_by(|a, b| a.1.total_cmp(&b.1))
        .expect("no varying audio at receiver");
    if let (Some(dir), Some(processed)) = (dir, processed) {
        let processed = std::mem::take(&mut *processed.lock().unwrap());
        let overruns = sender
            .engine
            .mic
            .as_ref()
            .unwrap()
            .overruns
            .load(Ordering::Relaxed);
        eprintln!("microphone queue overruns {overruns}");
        assert!(!camera || receiver.video, "camera frames did not arrive");
        std::fs::write(dir.join("processed.pcm"), &processed).unwrap();
        std::fs::write(dir.join("received.pcm"), heard).unwrap();
        eprintln!("received envelope correlation {score:.3}");
        if stalled {
            assert_eq!(
                tx_drops.load(Ordering::Relaxed),
                0,
                "speech dropped before RTP"
            );
        }
        assert!(processed.len() >= limit - SECOND, "short encoder capture");
        if skew {
            // A long clean ending can hide a timing jump in the middle.
            let during = correlation(&expected[500..1300], &levels[offset + 500..offset + 1300]);
            assert!(
                during > 0.8,
                "speech shifted during camera lag ({during:.3})"
            );
        }
        if loss {
            eprintln!("peak reported voice loss {peak_loss} per thousand");
            assert!(peak_loss > 0, "missing voice loss feedback");
        }
    } else {
        // A clipped opening can still correlate well over the whole clip.
        let first = &levels[offset + 2..offset + 12];
        assert!(
            first.iter().filter(|&&n| n > 480. * 64.).count() >= 7,
            "opening burst clipped"
        );
    }
    assert!(score > 0.8, "receiver lost the speech pattern ({score:.3})");
}
