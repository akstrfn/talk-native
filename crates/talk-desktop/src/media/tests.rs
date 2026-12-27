use super::*;

#[test]
fn microphone_burst_survives_a_busy_encoder() {
    // Let six DSP chunks arrive before the encoder takes its next buffer.
    // EOS at the queue input makes this independent of thread scheduling.
    let pipe = Pipeline::new(&format!(
        "audiotestsrc num-buffers=6 samplesperbuffer=480 ! {MIC_FILTERS} ! {MIC_QUEUE} ! appsink name=encoder max-buffers=1 sync=false"
    )).unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    pipe.0
        .by_name("mic-queue")
        .unwrap()
        .static_pad("sink")
        .unwrap()
        .add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |_, info| {
            if info
                .event()
                .is_some_and(|e| e.type_() == gst::EventType::Eos)
            {
                let _ = tx.send(());
            }
            gst::PadProbeReturn::Ok
        });
    let sink = pipe
        .0
        .by_name("encoder")
        .unwrap()
        .downcast::<AppSink>()
        .unwrap();
    pipe.start_while(|| true).unwrap();
    rx.recv_timeout(Duration::from_secs(2)).unwrap();
    for i in 0..6 {
        let sample = sink.try_pull_sample(gst::ClockTime::SECOND).unwrap();
        assert_eq!(sample.buffer().unwrap().pts().unwrap().mseconds(), i * 10);
    }
}

#[test]
fn camera_display_skips_hidden_frames_and_mirrors_only_the_local_view() {
    let frames = Frames::default();
    for (id, visible, preview, mirror, displayed) in [
        ("", true, false, true, false),
        ("other", true, false, true, true),
        ("other", false, true, true, false),
        ("", true, true, true, true),
        ("", true, true, false, true),
    ] {
        frames.set_video_visible(visible, preview);
        frames.mirror.set(!mirror);
        let pipe = Pipeline::new(&format!(
            "videotestsrc num-buffers=1 pattern=smpte ! video/x-raw,format=RGBA,width=28,height=16 \
                ! tee name=raw raw. ! {} raw. ! fakesink name=send sync=false async=false",
            live_video()
        ))
        .unwrap();
        frames.camera_sink(pipe.0.upcast_ref(), id.into()).unwrap();
        frames.mirror.set(mirror);
        pipe.0.set_state(State::Playing).unwrap();
        let end = pipe
            .0
            .bus()
            .unwrap()
            .timed_pop_filtered(
                gst::ClockTime::from_seconds(3),
                &[gst::MessageType::Eos, gst::MessageType::Error],
            )
            .unwrap();
        assert_eq!(end.type_(), gst::MessageType::Eos);
        let rendered = |name| {
            pipe.0
                .by_name(name)
                .unwrap()
                .property::<gst::Structure>("stats")
                .get::<u64>("rendered")
                .unwrap()
        };
        assert_eq!(rendered("send"), 1);
        assert_eq!(rendered("screen"), u64::from(displayed));
        let frame = frames.take(id);
        assert_eq!(frame.is_some(), displayed);
        if let Some(frame) = frame {
            let sample = pipe
                .0
                .by_name("send")
                .unwrap()
                .property::<gst::Sample>("last-sample");
            let sent = video_frame(&sample).unwrap();
            assert_eq!(frame.size(), sent.size());
            assert_eq!((sent.width(), sent.height()), (28, 16));
            let shown_rows = frame.as_slice().as_chunks::<28>().0;
            let sent_rows = sent.as_slice().as_chunks::<28>().0;
            // The test card starts with a white bar on the left and blue on the right.
            assert_eq!((sent_rows[0][0].r, sent_rows[0][27].r), (255, 0));
            for (row, source) in shown_rows.iter().zip(sent_rows) {
                if id.is_empty() && mirror {
                    assert!(row.iter().eq(source.iter().rev()));
                } else {
                    assert_eq!(row, source);
                }
            }
        }
    }
}

#[cfg_attr(test, test)]
fn decode_mjpeg_camera_frame() {
    // The usual videotestsrc supplies raw frames and skips camera decoding.
    let pipe = Pipeline::new(
        "appsrc name=input format=time caps=image/jpeg,framerate=24/1 ! jpegdec ! videoconvert ! video/x-raw,format=I420 ! appsink name=screen sync=false",
    )
    .unwrap();
    let input = pipe
        .0
        .by_name("input")
        .unwrap()
        .downcast::<gst_app::AppSrc>()
        .unwrap();
    let screen = pipe
        .0
        .by_name("screen")
        .unwrap()
        .downcast::<AppSink>()
        .unwrap();
    let mut jpeg = Vec::new();
    image::codecs::jpeg::JpegEncoder::new(&mut jpeg)
        .encode(&[128; 32 * 24 * 3], 32, 24, image::ExtendedColorType::Rgb8)
        .unwrap();
    input
        .push_buffer(gst::Buffer::from_mut_slice(jpeg))
        .unwrap();
    input.end_of_stream().unwrap();
    pipe.start_while(|| true).unwrap();
    let frame = screen.try_pull_sample(gst::ClockTime::SECOND).unwrap();
    assert_eq!(frame.buffer().unwrap().size(), 32 * 24 * 3 / 2);
}

#[cfg(target_os = "linux")]
#[cfg_attr(test, test)]
fn rejected_output_does_not_poison_the_fallback() {
    gst::init().unwrap();
    let pipe = Pipeline(gst::Pipeline::new());
    let unavailable = "fakesink state-error=null-to-ready";
    let mut attempts = Vec::new();
    let branch = add_output(&pipe.0, "", |device| {
        attempts.push(device);
        match device {
            "pipewire" => unavailable.into(),
            "default" => "fakesink name=fallback async=false".into(),
            _ => unreachable!(),
        }
    })
    .unwrap();
    assert_eq!(attempts, ["pipewire", "default"]);
    assert!(branch.by_name("fallback").is_some());
    pipe.start_while(|| true).unwrap();
    // Model a pending parent state transition between stopping the
    // old device and removing it from the live pipeline.
    stop_branch(&branch).unwrap();
    pipe.0.set_state(State::Paused).unwrap();
    pipe.start_while(|| true).unwrap();
    assert_eq!(branch.current_state(), State::Null);
    pipe.0.remove(&branch).unwrap();
    let empty = Pipeline(gst::Pipeline::new());
    assert_eq!(
        add_output(&empty.0, "", |_| unavailable.into()).unwrap_err(),
        OUTPUT
    );
}

#[cfg_attr(test, test)]
fn incoming_video_preserves_hd_in_both_orientations() {
    // Exercise the same decoded frame layout as a call. A tightly wrapped
    // I420 Vec lacks the allocator padding used by vp8dec on Android.
    let pipe = Pipeline::new(&format!(
        "appsrc name=input format=time ! vp8enc deadline=1 cpu-used=8 threads=4 keyframe-max-dist=1 ! vp8dec ! {}",
        peer::camera_output()
    ))
    .unwrap();
    peer::bound_camera(pipe.0.upcast_ref()).unwrap();
    let input = pipe
        .0
        .by_name("input")
        .unwrap()
        .downcast::<gst_app::AppSrc>()
        .unwrap();
    let screen = pipe
        .0
        .by_name("screen")
        .unwrap()
        .downcast::<AppSink>()
        .unwrap();
    pipe.start_while(|| true).unwrap();
    // Rotation and bandwidth changes can arrive on the same connection.
    for (index, (w, h, expected)) in [
        (720, 1280, (720, 1280)),
        (1920, 1080, (1920, 1080)),
        (1080, 1920, (1080, 1920)),
        (640, 360, (640, 360)),
        (2560, 1440, (1920, 1080)),
        (1600, 1200, (1600, 1200)),
        (1280, 1280, (1280, 1280)),
    ]
    .into_iter()
    .enumerate()
    {
        let caps = format!(
            "video/x-raw,format=I420,width={w},height={h},framerate=30/1,pixel-aspect-ratio=1/1"
        );
        input.set_caps(Some(&caps.parse().unwrap()));
        let mut pixels = gst::Buffer::from_mut_slice(vec![128u8; w * h * 3 / 2]);
        pixels
            .get_mut()
            .unwrap()
            .set_pts(gst::ClockTime::SECOND * index as u64 / 30);
        input.push_buffer(pixels).unwrap();
        let sample = screen
            .try_pull_sample(gst::ClockTime::from_seconds(5))
            .unwrap_or_else(|| {
                pipe.check().unwrap();
                panic!("no decoded frame for {w} × {h}");
            });
        let frame = video_frame(&sample).unwrap();
        assert_eq!((frame.width(), frame.height()), expected);
    }
}

#[cfg(all(test, not(target_os = "android")))]
#[test]
fn camera_prefers_hd_and_keeps_lower_native_modes() {
    for (source, w, h, fps) in [
        ("videotestsrc num-buffers=3", 1920, 1080, 30),
        (
            "videotestsrc num-buffers=3 ! video/x-raw,width=640,height=480,framerate=15/1 ! identity",
            640,
            480,
            15,
        ),
    ] {
        let input = camera_input(source);
        let pipe = Pipeline::new(&format!("{input} ! appsink name=screen sync=false")).unwrap();
        pipe.start_while(|| true).unwrap();
        let sample = pipe
            .0
            .by_name("screen")
            .unwrap()
            .downcast::<AppSink>()
            .unwrap()
            .try_pull_sample(gst::ClockTime::SECOND)
            .unwrap();
        let actual = sample.caps().unwrap().structure(0).unwrap();
        assert_eq!(actual.get::<i32>("width").unwrap(), w);
        assert_eq!(actual.get::<i32>("height").unwrap(), h);
        assert_eq!(
            actual.get::<gst::Fraction>("framerate").unwrap(),
            gst::Fraction::new(fps, 1)
        );
    }
}

#[cfg_attr(test, test)]
fn start_capture() {
    let both = Devices {
        mic: true,
        camera: true,
    };
    let frames = Frames::default();
    let (control, desired) = tokio::sync::watch::channel(both);
    // A grant can finish after the user has left. Even a fresh
    // subscriber with no unread notification must reject that request.
    let (left, _) = watch::channel(false);
    left.send_replace(true);
    assert!(matches!(
        Engine::new(
            both,
            desired.clone(),
            &left.subscribe(),
            frames.clone(),
            Selection::default()
        ),
        Err(CONNECTION)
    ));
    let (_stop, stopped) = watch::channel(false);
    let mut engine = Engine::new(
        both,
        desired,
        &stopped,
        frames.clone(),
        Selection::default(),
    )
    .unwrap();
    let wait_frame = |live, size| {
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        loop {
            if let Some(frame) = frames.take("")
                && (frame.width(), frame.height()) == size
            {
                let pixels = frame.as_bytes().as_chunks::<4>().0;
                if if live {
                    pixels.iter().any(|p| p[0] > 100)
                } else {
                    pixels.iter().all(|p| p[0] < 10)
                } {
                    return;
                }
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for live={live}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    wait_frame(true, (1280, 720));
    #[cfg(target_os = "android")]
    {
        let rotate = engine.pipe.0.by_name("rotate").unwrap();
        rotate.set_property_from_str("method", "clockwise");
        wait_frame(true, (720, 1280));
        rotate.set_property_from_str("method", "none");
        wait_frame(true, (1280, 720));
    }
    engine.pipe.check().unwrap();
    // The worker has not switched to the idle devices yet. Observe each
    // real source immediately before and after the streaming-thread mute
    // check. Pre-mute frames can still be queued in the preview.
    control.send_replace(Devices::default());
    for input in [&engine.camera, &engine.mic] {
        let downstream = &input.as_ref().unwrap().source.as_ref().unwrap().1;
        let output = downstream.peer().unwrap();
        let (before, events) = std::sync::mpsc::channel();
        let after = before.clone();
        let sink = downstream
            .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                let _ = after.send(false);
                gst::PadProbeReturn::Ok
            })
            .unwrap();
        // Blocking probes run before data probes on the same pad. Pass
        // each buffer on to the actual mute check.
        let source = output
            .add_probe(
                gst::PadProbeType::BLOCK | gst::PadProbeType::BUFFER,
                move |_, _| {
                    let _ = before.send(true);
                    gst::PadProbeReturn::Pass
                },
            )
            .unwrap();
        let next = || events.recv_timeout(Duration::from_secs(3)).unwrap();
        // Ignore any buffer that had already passed the check at attach.
        if !next() {
            assert!(next());
        }
        for _ in 0..4 {
            assert!(next(), "live capture crossed the mute check");
        }
        output.remove_probe(source);
        downstream.remove_probe(sink);
    }
    engine.live_devices(Devices::default()).unwrap();
    wait_frame(false, (1280, 720));
    let mut next = Selection {
        mic: "other microphone".into(),
        camera: "other camera".into(),
        processing: Processing {
            noise: 4,
            ..Default::default()
        },
        ..Default::default()
    };
    engine.routes(&next, Devices::default()).unwrap();
    assert!(engine.camera.as_ref().unwrap().source.is_none());
    assert!(engine.mic.as_ref().unwrap().source.is_none());
    control.send_replace(both);
    engine.live_devices(both).unwrap();
    wait_frame(true, (1280, 720));
    next.speaker_request += 1;
    next.processing.gain = false;
    next.processing.echo = false;
    next.processing.noise = 0;
    next.camera = "third camera".into();
    engine.routes(&next, both).unwrap();
    wait_frame(true, (1280, 720));
    engine.pipe.check().unwrap();
}

use talk_api::client::calls::Signal;

#[cfg(all(test, not(target_os = "android")))]
#[test]
fn joining_with_an_unavailable_input_keeps_the_other_input_live() {
    let both = Devices {
        mic: true,
        camera: true,
    };
    let (_stop, stopped) = watch::channel(false);
    for video in [false, true] {
        let (_control, desired) = watch::channel(both);
        let inputs = Selection {
            mic: if video { "working" } else { "unavailable" }.into(),
            camera: if video { "unavailable" } else { "working" }.into(),
            ..Default::default()
        };
        let mut engine = Engine::new(both, desired, &stopped, Frames::default(), inputs).unwrap();
        // Adding the working input can briefly return the pipeline to PAUSED.
        let (result, state, _) = engine.pipe.0.state(gst::ClockTime::from_seconds(4));
        result.unwrap();
        assert_eq!(state, State::Playing);
        assert_eq!(engine.input_failures.camera, video);
        assert_eq!(engine.input_failures.mic, !video);
        assert_eq!(engine.mic.as_ref().unwrap().source.is_some(), video);
        assert_eq!(engine.camera.as_ref().unwrap().source.is_some(), !video);
        assert!(engine.check_bus().unwrap().is_empty());
    }
}

#[cfg(all(test, not(target_os = "android")))]
#[test]
fn live_route_failure_mutes_only_the_failed_input_and_preserves_playback() {
    let both = Devices {
        mic: true,
        camera: true,
    };
    let (control, desired) = watch::channel(both);
    let (_stop, stopped) = watch::channel(false);
    let mut engine = Engine::new(
        both,
        desired,
        &stopped,
        Frames::default(),
        Selection::default(),
    )
    .unwrap();
    let previous = engine.output.clone();
    let mut next = Selection {
        mic: "unavailable".into(),
        speaker_request: 1,
        speaker: "unavailable".into(),
        ..Default::default()
    };
    engine.routes(&next, both).unwrap();
    assert_eq!(engine.output, previous);
    assert!(engine.input_failures.mic && !engine.input_failures.camera);
    assert!(engine.mic.as_ref().unwrap().source.is_none());
    assert!(engine.camera.as_ref().unwrap().source.is_some());
    let notice = engine.frames.take_route_notice().unwrap();
    assert_eq!(notice.restore_output, Some((1, String::new())));
    assert_eq!(notice.messages.len(), 1);
    engine.routes(&next, both).unwrap();
    assert!(engine.frames.take_route_notice().is_none());
    engine.live_devices(both).unwrap();
    assert!(engine.mic.as_ref().unwrap().source.is_none());

    // A delayed camera error must retire just that live capture.
    let camera = engine.pipe.0.by_name("live-camera").unwrap();
    gst::element_error!(camera, gst::ResourceError::OpenRead, ("device unavailable"));
    assert!(engine.check_bus().unwrap().is_empty());
    assert!(engine.input_failures.camera);
    assert!(engine.camera.as_ref().unwrap().source.is_none());
    control.send_replace(Devices::default());
    next.mic = "working".into();
    next.camera = "working".into();
    next.speaker = "working".into();
    next.speaker_request += 1;
    engine.routes(&next, Devices::default()).unwrap();
    assert_ne!(engine.output, previous);
    assert!(engine.mic.as_ref().unwrap().source.is_none());
    assert!(engine.camera.as_ref().unwrap().source.is_none());
    control.send_replace(both);
    engine.live_devices(both).unwrap();
    assert!(engine.mic.as_ref().unwrap().source.is_some());
    assert!(engine.camera.as_ref().unwrap().source.is_some());
    assert!(engine.check_bus().unwrap().is_empty());
    // Only the leaf is held by this queued error during the switch.
    let queue = engine.pipe.0.by_name("mic-queue").unwrap();
    gst::element_error!(queue, gst::ResourceError::OpenRead, ("old input failed"));
    drop(queue);
    next.mic = "replacement".into();
    engine.routes(&next, both).unwrap();
    assert!(engine.check_bus().unwrap().is_empty());
    assert!(engine.mic.as_ref().unwrap().source.is_some());
    let output = engine.pipe.0.by_name("speaker").unwrap();
    gst::element_error!(output, gst::ResourceError::OpenWrite, ("playback failed"));
    assert!(engine.check_bus().unwrap().is_empty());
    assert!(engine.frames.output_paused());
    next.speaker_request += 1;
    engine.routes(&next, both).unwrap();
    assert!(!engine.frames.output_paused());
    let mixer = engine.pipe.0.by_name("mix").unwrap();
    gst::element_error!(mixer, gst::StreamError::Failed, ("shared mixer failed"));
    assert!(engine.check_bus().is_err());
}

#[cfg_attr(test, test)]
fn vp8_loss_waits_for_a_clean_frame() {
    let pipe = Pipeline::new(&format!(
        "videotestsrc num-buffers=6 pattern=smpte ! video/x-raw,framerate=10/1,width=320,height=240 \
         ! vp8enc keyframe-max-dist=4 ! rtpvp8pay name=wire mtu=64 \
         ! {} ! appsink name=screen sync=false",
        peer::VP8_RECEIVER
    ))
    .unwrap();
    let wire = pipe.0.by_name("wire").unwrap().static_pad("src").unwrap();
    let requested = Arc::new(AtomicBool::new(false));
    let flag = requested.clone();
    let dropped = Arc::new(AtomicBool::new(false));
    let lost = dropped.clone();
    // The noisy area in SMPTE color bars forces multiple packets even on
    // encoders that compress the moving ball into just one or two packets.
    // Drop one packet in frame 1. Suppress feedback so the next keyframe stays at 4.
    wire.add_probe(
        gst::PadProbeType::BUFFER_LIST | gst::PadProbeType::EVENT_UPSTREAM,
        move |_, probe| {
            if let Some(list) = probe.buffer_list_mut()
                && list.len() > 2
                && list.get(0).unwrap().pts() == Some(gst::ClockTime::from_mseconds(100))
            {
                flag.store(false, Ordering::Relaxed);
                list.make_mut().remove(1..2);
                lost.store(true, Ordering::Relaxed);
            }
            if probe
                .event()
                .and_then(|e| e.structure())
                .is_some_and(|s| s.name() == "GstForceKeyUnit")
            {
                flag.store(true, Ordering::Relaxed);
                return gst::PadProbeReturn::Drop;
            }
            gst::PadProbeReturn::Ok
        },
    );
    let sink = pipe
        .0
        .by_name("screen")
        .unwrap()
        .downcast::<AppSink>()
        .unwrap();
    pipe.start_while(|| true).unwrap();
    let mut decoded = Vec::new();
    while let Some(sample) = sink.try_pull_sample(gst::ClockTime::SECOND) {
        decoded.push(sample.buffer().unwrap().pts().unwrap().mseconds());
    }
    assert!(sink.is_eos());
    assert!(dropped.load(Ordering::Relaxed), "no packet was dropped");
    assert_eq!(decoded, [0, 400, 500]);
    assert!(requested.load(Ordering::Relaxed));
}

const REMOTE_SIZE: (u32, u32) = if cfg!(target_os = "android") {
    (1280, 720)
} else {
    (1920, 1080)
};

struct Side {
    engine: Engine,
    _stop: watch::Sender<bool>,
    events: mpsc::Receiver<MediaEvent>,
    media: Media,
    audio: Arc<AtomicBool>,
    connected: bool,
    video: bool,
}
impl Side {
    fn new() -> Self {
        Self::with_devices(Devices {
            mic: true,
            camera: true,
        })
    }
    fn with_devices(allowed: Devices) -> Self {
        let (events, rx) = mpsc::channel(128);
        let (stop, stopped) = watch::channel(false);
        let media = Media {
            screen: tokio::sync::watch::channel(false).1,
            allowed,
            devices: tokio::sync::watch::channel(allowed).1,
            commands: mpsc::channel(1).1,
            events,
            stopped,
            settings: Default::default(),
        };
        let engine = Engine::new(
            allowed,
            media.devices.clone(),
            &media.stopped,
            Frames::default(),
            Selection::default(),
        )
        .unwrap();
        let audio = Arc::new(AtomicBool::new(false));
        let flag = audio.clone();
        engine
            .pipe
            .0
            .by_name("speaker")
            .unwrap()
            .static_pad("sink")
            .unwrap()
            .add_probe(gst::PadProbeType::BUFFER, move |_, p| {
                if p.buffer()
                    .is_some_and(|b| b.map_readable().unwrap().iter().any(|b| *b != 0))
                {
                    flag.store(true, Ordering::Relaxed);
                }
                gst::PadProbeReturn::Ok
            });
        Self {
            engine,
            _stop: stop,
            media,
            events: rx,
            audio,
            connected: false,
            video: false,
        }
    }
    fn connect(&mut self, offer: Option<String>, publish: bool, subscribe: bool) {
        self.engine
            .command(
                &self.media,
                Command::Connect {
                    peer: "other".into(),
                    attempt: 1,
                    publish,
                    subscribe,
                    offer,
                },
            )
            .unwrap();
    }
    fn relay(&mut self, to: &mut Self, mesh: bool, fec: bool) {
        while let Ok(event) = self.events.try_recv() {
            match event {
                MediaEvent::Send { mut signal, .. } => {
                    if !fec && let Signal::Offer(sdp) | Signal::Answer(sdp) = &mut signal {
                        let preference = if mesh {
                            "useinbandfec=0"
                        } else {
                            "minptime=10"
                        };
                        *sdp = sdp.replace("useinbandfec=1", preference);
                    }
                    match signal {
                        Signal::Offer(sdp) => {
                            assert!(sdp.to_ascii_lowercase().contains("opus/48000/2"));
                            if mesh && fec {
                                assert!(sdp.contains("useinbandfec=1"));
                            }
                            if self.media.allowed.camera {
                                assert!(sdp.contains("a=ssrc-group:FID "));
                            }
                            to.connect(Some(sdp), mesh, true)
                        }
                        _ => {
                            if let Signal::Answer(sdp) = &signal {
                                assert!(!fec || sdp.contains("useinbandfec=1"));
                                if to.media.allowed.camera {
                                    assert!(sdp.lines().any(|l| l == "a=rtcp-fb:96 nack"));
                                    assert!(sdp.lines().any(|l| l == "a=rtcp-fb:96 nack pli"));
                                }
                            }
                            if let Signal::Candidate { candidate, .. } = &signal {
                                assert_eq!(candidate.split_whitespace().nth(4), Some("127.0.0.1"));
                            }
                            to.engine
                                .command(
                                    &to.media,
                                    Command::Remote {
                                        peer: "other".into(),
                                        signal,
                                    },
                                )
                                .unwrap();
                        }
                    }
                }
                MediaEvent::Connection { connected, .. } => {
                    assert!(connected);
                    self.connected = true;
                }
                MediaEvent::Failed(e) => panic!("{e}"),
                _ => {}
            }
        }
        assert!(self.engine.check_bus().unwrap().is_empty());
        if let Some(frame) = self.engine.frames.take("other") {
            assert_eq!((frame.width(), frame.height()), REMOTE_SIZE);
            self.video |= frame
                .as_bytes()
                .as_chunks::<4>()
                .0
                .iter()
                .any(|p| p[0] > 100);
        }
    }
    fn received(&self) -> bool {
        self.connected && self.video && self.audio.load(Ordering::Relaxed)
    }
}

#[cfg_attr(test, test)]
fn ringback_reaches_the_local_speaker_then_goes_quiet() {
    let side = Side::new();
    let tone = side.engine.pipe.0.by_name("ringback").unwrap();
    let now = std::time::Instant::now();
    ring::ringback(&tone, now - Duration::from_millis(260));
    for _ in 0..100 {
        if side.audio.load(Ordering::Relaxed) {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(side.audio.load(Ordering::Relaxed));
    #[cfg(target_os = "android")]
    {
        // Simulate losing a selected output while the source stays live.
        side.engine.pause_output(true).unwrap();
        assert!(side.engine.frames.output_paused());
        std::thread::sleep(Duration::from_millis(150));
        side.audio.store(false, Ordering::Relaxed);
        std::thread::sleep(Duration::from_millis(150));
        assert!(!side.audio.load(Ordering::Relaxed));
        side.engine.pause_output(false).unwrap();
        assert!(!side.engine.frames.output_paused());
        std::thread::sleep(Duration::from_millis(250));
        assert!(side.audio.load(Ordering::Relaxed));
    }
    ring::ringback(&tone, now - Duration::from_millis(1400));
    std::thread::sleep(Duration::from_millis(250));
    side.audio.store(false, Ordering::Relaxed);
    std::thread::sleep(Duration::from_millis(150));
    assert!(!side.audio.load(Ordering::Relaxed));
    side.engine.pipe.check().unwrap();
}

#[cfg(test)]
#[test]
fn failed_peer_setup_releases_branches_and_fanout_pads() {
    let mut side = Side::new();
    let pipe = side.engine.pipe.0.clone();
    let resources = || {
        (
            pipe.children().len(),
            pipe.by_name("audio").unwrap().src_pads().len(),
            pipe.by_name("video").unwrap().src_pads().len(),
        )
    };
    let before = resources();
    side.connect(Some("invalid".into()), true, true);
    assert!(matches!(
        side.events.try_recv(),
        Ok(MediaEvent::Connection {
            attempt: 1,
            connected: false
        })
    ));
    assert_eq!(resources(), before);
    side.connect(None, true, true);
    assert!(side.engine.peers.contains_key("other"));
    side.engine
        .command(
            &side.media,
            Command::Remote {
                peer: "other".into(),
                signal: Signal::Answer("invalid".into()),
            },
        )
        .unwrap();
    assert!(side.engine.peers.is_empty());
    assert_eq!(resources(), before);

    // Errors queued by a removed peer must not take down the shared call.
    side.connect(None, true, true);
    for name in ["outgoing", "rtpbin"] {
        let leaf = pipe.by_name(name).unwrap();
        gst::element_error!(leaf, gst::StreamError::Failed, ("retired peer"));
    }
    side.engine
        .command(&side.media, Command::Remove("other".into()))
        .unwrap();
    assert!(side.engine.check_bus().unwrap().is_empty());
    assert!(side.engine.retired.try_recv().is_err());
    assert_eq!(resources(), before);

    // Refuse the offer after tracks and their request pads have been added.
    side.events.close();
    // Keep only a queued error's reference to a leaf during rollback.
    let posted = Arc::new(AtomicBool::new(false));
    let sent = posted.clone();
    let handler = pipe.connect_element_removed(move |pipe, branch| {
        if let Some(leaf) = branch
            .downcast_ref::<gst::Bin>()
            .and_then(|b| b.by_name("outgoing"))
        {
            let error = gst::message::Error::builder(gst::StreamError::Failed, "failed offer")
                .src(&leaf)
                .build();
            sent.store(pipe.post_message(error).is_ok(), Ordering::Relaxed);
        }
    });
    for publish in [true, false] {
        let transport = peer::Transport {
            pipe: &pipe,
            frames: &side.engine.frames,
            screen: false,
            tx_overruns: None,
        };
        assert!(peer::Peer::open(transport, &side.media, "other", 2, publish, true, None).is_err());
        assert_eq!(posted.swap(false, Ordering::Relaxed), publish);
        assert_eq!(resources(), before);
        assert!(side.engine.check_bus().unwrap().is_empty());
    }
    pipe.disconnect(handler);
}

#[cfg_attr(test, test)]
fn loopback_media() {
    #[cfg(all(test, target_os = "linux"))]
    if option_env!("TALK_BUILD_DIAGNOSTICS") == Some("1") {
        return crate::logging::tests::saved_log("media::tests::loopback_media", loopback, |log| {
            let measured = |key| {
                log.lines().any(|line| {
                    line.contains("call sample ")
                        && line.split_whitespace().any(|field| {
                            field
                                .strip_prefix(key)
                                .and_then(|v| v.parse::<u32>().ok())
                                .is_some_and(|v| v > 0)
                        })
                })
            };
            for key in [
                "tx_audio_loss_permille=",
                "tx_audio_overruns=",
                "rx_mix_drops=",
                "tx_audio_kbps=",
                "rx_video_kbps=",
                "opus_fec_loss_pct=",
            ] {
                assert!(measured(key), "missing {key} in synthetic call log: {log}");
            }
            assert!(!log.contains("other") && !log.contains("127.0.0.1"));
        });
    }
    loopback();
}

fn loopback() {
    let mut a = Side::new();
    let mut b = Side::new();
    for (mesh, fec) in [(true, true), (false, true), (false, false), (true, false)] {
        for s in [&mut a, &mut b] {
            s.connected = false;
            s.video = false;
            s.audio.store(false, Ordering::Relaxed);
            while s.events.try_recv().is_ok() {}
        }
        a.connect(None, true, mesh);
        for _ in 0..800 {
            a.relay(&mut b, mesh, fec);
            b.relay(&mut a, mesh, fec);
            if b.received() && a.connected && (!mesh || a.received()) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        for s in [&a, &b] {
            eprintln!(
                "mesh={mesh} connected={} audio={} video={}",
                s.connected,
                s.audio.load(Ordering::Relaxed),
                s.video
            );
        }
        assert!(b.received() && a.connected && (!mesh || a.received()));
        #[cfg(test)]
        {
            // Repeated RTCP corrections can reset speech playout mid-call.
            let sync = element(&b.engine, "rtpbin").property_value("rtcp-sync");
            let (_, mode) = gst::glib::EnumValue::from_value(&sync).unwrap();
            assert_eq!(mode.nick(), "never");
        }
        for (side, sending) in [(&a, fec), (&b, mesh && fec)] {
            let encoder = side.engine.pipe.0.by_name("voice").unwrap();
            assert_eq!(encoder.property::<bool>("inband-fec"), sending);
        }
        assert_eq!(
            b.engine
                .frames
                .speaker
                .lock()
                .unwrap()
                .as_ref()
                .map(|(name, _)| name.as_str()),
            Some("other")
        );
        #[cfg(test)]
        if mesh && fec {
            check_receiver_feedback(&mut a.engine, &mut b.engine);
        }
        a.engine.remove("other");
        b.engine.remove("other");
        assert!(
            !a.engine
                .pipe
                .0
                .by_name("voice")
                .unwrap()
                .property::<bool>("inband-fec")
        );
    }
}

#[cfg(all(test, target_os = "linux"))]
mod speech;

#[cfg(test)]
fn element(engine: &Engine, factory: &str) -> gst::Element {
    engine
        .pipe
        .0
        .iterate_recurse()
        .into_iter()
        .flatten()
        .find(|e| e.factory().is_some_and(|f| f.name() == factory))
        .unwrap()
}

#[cfg(test)]
fn drop_voice_packets(sender: &Engine, interval: u32) {
    let packet = element(sender, "rtpopuspay").static_pad("src").unwrap();
    let count = AtomicU32::new(1);
    packet.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
        if count
            .fetch_add(1, Ordering::Relaxed)
            .is_multiple_of(interval)
        {
            gst::PadProbeReturn::Drop
        } else {
            gst::PadProbeReturn::Ok
        }
    });
}

#[cfg(test)]
fn check_receiver_feedback(sender: &mut Engine, receiver: &mut Engine) {
    if crate::logging::detailed() {
        // Hold one packet before numbering until the six-packet queue
        // fills. Separately force a decoded buffer to miss playout.
        element(sender, "rtpopuspay")
            .static_pad("sink")
            .unwrap()
            .add_probe(gst::PadProbeType::BUFFER, |_, _| {
                std::thread::sleep(Duration::from_millis(180));
                gst::PadProbeReturn::Remove
            });
        element(receiver, "audiomixer")
            .static_pad("sink_1")
            .unwrap()
            .add_probe(gst::PadProbeType::BUFFER, |_, info| {
                let buffer = info.buffer_mut().unwrap().make_mut();
                buffer.set_pts(gst::ClockTime::ZERO);
                buffer.set_flags(gst::BufferFlags::DISCONT);
                gst::PadProbeReturn::Remove
            });
    }
    // Drop one of every five voice packets after sequence numbering. This
    // exercises the remote jitter buffer, RTCP, get-stats and both encoders.
    // Both endpoints schedule RTCP from their estimated session bandwidth.
    // Use the fixture's starting video rate so the first reports don't
    // depend on how much traffic has flowed during startup.
    for engine in [&*sender, &*receiver] {
        let session = element(engine, "rtpsession");
        session.set_property("bandwidth", 1_800_000.0f64);
        session.set_property("rtcp-min-interval", 500_000_000u64);
    }
    drop_voice_packets(sender, 5);
    let camera = sender.pipe.0.by_name("camera-encoder").unwrap();
    let voice = sender.pipe.0.by_name("voice").unwrap();
    // Observe the applied value in the encoder callback. Even a property
    // read on the control thread can block behind a full queue of frames.
    let control = std::thread::current().id();
    let (tx, applied) = std::sync::mpsc::sync_channel(1);
    camera.connect_notify(Some("target-bitrate"), move |enc, _| {
        if enc.property::<i32>("target-bitrate") < 1_800_000 {
            let _ = tx.try_send(std::thread::current().id());
        }
    });
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    let mut measured = false;
    let mut samples = 0;
    loop {
        sender.tune();
        receiver.tune();
        assert!(sender.check_bus().unwrap().is_empty());
        assert!(receiver.check_bus().unwrap().is_empty());
        if let Some(stats) = receiver.frames.take_quality() {
            samples += 1;
            measured |= stats.received.audio.is_some_and(|loss| loss >= 120)
                && stats.received.video == Some(0)
                && stats
                    .incoming
                    .is_some_and(|(w, h, fps)| (w, h) == REMOTE_SIZE && fps > 0);
        }
        // The first tick requests stats. Two responses give a byte rate.
        if samples >= 3 && measured && voice.property::<i32>("packet-loss-percentage") >= 12 {
            let encoder = applied
                .recv_timeout(Duration::from_secs(2))
                .expect("camera did not back off");
            assert_ne!(encoder, control, "control worker waited on the encoder");
            // A pause can fit entirely between two one-second samples.
            let tick = |receiver: &mut Engine| {
                receiver.last_sample = Some(std::time::Instant::now() - Duration::from_secs(1));
                receiver.tune();
                assert!(receiver.frames.take_quality().unwrap().incoming.is_none());
            };
            receiver.frames.set_video_visible(false, true);
            receiver.frames.set_video_visible(true, true);
            tick(receiver);
            receiver.frames.set_video_visible(false, true);
            tick(receiver);
            receiver.frames.set_video_visible(true, true);
            tick(receiver);
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "no voice loss feedback"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

#[cfg_attr(test, test)]
fn local_audio_checks_release_their_devices() {
    use preview::{Reading, check, microphone, tone};
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let locks = preview::Locks::default();
    let mic = check(rt.handle(), locks.mic.clone(), String::new(), microphone);
    let sound = check(rt.handle(), locks.speaker.clone(), String::new(), tone);
    for _ in 0..150 {
        if matches!(*sound.borrow(), Reading::Played | Reading::Failed) {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(matches!(*sound.borrow(), Reading::Played));
    assert!(matches!(*mic.borrow(), Reading::Level(n) if n > 0.5));
    drop(mic);
    drop(sound);
    for _ in 0..100 {
        if locks.mic.try_lock().is_ok() && locks.speaker.try_lock().is_ok() {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("preview still holding the selected devices");
}

#[test]
fn call_layout() {
    use i_slint_backend_testing::{TestingBackend, TestingBackendOptions};
    use slint::{ComponentHandle, LogicalSize, ModelRc};
    let platform = TestingBackend::new(TestingBackendOptions {
        mock_time: true,
        threading: false,
        renderer_name: Some("software".into()),
    });
    slint::platform::set_platform(Box::new(platform)).unwrap();
    let ui = crate::Desktop::new().unwrap();
    ui.set_native_host(true);
    ui.set_test_active("r".into());
    ui.set_room_view(crate::RoomView {
        heading: "Ada Flores".into(),
        ..Default::default()
    });
    ui.set_account("Morgan Blake".into());
    ui.set_call_mic(true);
    ui.set_call_camera(true);
    ui.show().unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let locks = preview::Locks::default();
    let mirror = preview::Mirror::default();
    mirror.set(ui.get_mirror_camera());
    let camera = preview::check(
        runtime.handle(),
        locks.camera.clone(),
        String::new(),
        preview::camera(mirror),
    );
    let frame = (0..100).find_map(|_| {
        std::thread::sleep(Duration::from_millis(20));
        match &*camera.borrow() {
            preview::Reading::Video(frame) => Some(frame.clone()),
            _ => None,
        }
    });
    drop(camera);
    let local = slint::Image::from_rgba8(frame.expect("camera preview frame"));
    let action = std::rc::Rc::new(std::cell::RefCell::new(String::new()));
    let got = action.clone();
    ui.on_call_action(move |s| *got.borrow_mut() = s.to_string());
    for (width, height) in [(980, 640), (425, 290)] {
        ui.window()
            .set_size(LogicalSize::new(width as f32, height as f32));
        for mode in [
            "start", "preview", "conflict", "active", "group", "sharing", "screen", "settings",
            "quality", "mini",
        ] {
            let setup = matches!(mode, "start" | "preview" | "conflict");
            ui.set_mic_level(if mode == "preview" { 0.68 } else { 0.0 });
            ui.set_local_video(if mode == "start" || mode == "conflict" {
                slint::Image::default()
            } else {
                local.clone()
            });
            ui.set_call_mini(mode == "mini");
            ui.set_call_view(crate::CallView {
                title: "Ada Flores".into(),
                status: if setup { "" } else { "In call" }.into(),
                cameras: ModelRc::new(slint::VecModel::from(vec![
                    "0 · Studio camera with a long descriptive device name".into(),
                    "2 · USB webcam".into(),
                ])),
                microphones: ModelRc::new(slint::VecModel::from(vec![
                    "System microphone".into(),
                    "USB microphone".into(),
                ])),
                speakers: ModelRc::new(slint::VecModel::from(vec!["System output".into()])),
                mic_ready: mode == "preview",
                joining: mode == "preview",
                camera_error: mode == "conflict",
                mic_error: mode == "conflict",
                conflict: mode == "conflict",
                recording: mode == "conflict",
                mic: true,
                camera: true,
                consent: mode == "conflict",
                live: !setup,
                can_mute: mode == "settings",
                can_end: mode == "settings",
                can_record: mode == "settings",
                can_silence: mode == "start",
                can_share: !setup,
                gestures: !setup,
                can_raise: !setup,
                raised: mode == "group",
                reactions: ModelRc::new(slint::VecModel::from(vec!["👍".into(), "🎉".into()])),
                sharing: mode == "sharing",
                share_note: if mode == "sharing" {
                    "Sharing your screen"
                } else {
                    ""
                }
                .into(),
                ..Default::default()
            });
            ui.set_call_tiles(ModelRc::new(slint::VecModel::from(vec![
                crate::Tile {
                    name: "Ada Flores".into(),
                    muted: mode == "active" || mode == "group",
                    connecting: mode == "group",
                    raised: mode == "group",
                    ..Default::default()
                };
                if mode == "group" {
                    3
                } else {
                    1
                }
            ])));
            if mode == "screen" {
                ui.set_call_tiles(ModelRc::new(slint::VecModel::from(vec![
                    crate::Tile {
                        name: "Ada Flores".into(),
                        ..Default::default()
                    },
                    crate::Tile {
                        name: "Ada Flores · screen".into(),
                        screen: true,
                        frame: local.clone(),
                        ..Default::default()
                    },
                ])));
                ui.set_call_focus(1);
            } else {
                ui.set_call_focus(-1);
            }
            assert_eq!(ui.get_modal(), mode != "mini");
            if mode == "preview" {
                ui.window().take_snapshot().unwrap();
                i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(150));
            }
            if matches!(mode, "settings" | "quality") {
                action.borrow_mut().clear();
                use slint::platform::{PointerEventButton, WindowEvent};
                ui.window().take_snapshot().unwrap();
                let button = PointerEventButton::Left;
                let position = slint::LogicalPosition::new(
                    if width == 980 { 638. } else { 288. },
                    height as f32 - 34.,
                );
                ui.window()
                    .dispatch_event(WindowEvent::PointerPressed { position, button });
                ui.window()
                    .dispatch_event(WindowEvent::PointerReleased { position, button });
                if mode == "quality" {
                    let mut view = ui.get_call_view();
                    let mut stats = Snapshot {
                        camera: Some((1920, 1080, 1800)),
                        incoming: Some((1080, 1920, 30)),
                        rtt_ms: Some(34),
                        mic_overruns: Some(0),
                        ..Snapshot::default()
                    };
                    stats.sent.audio = Some(2);
                    stats.sent.video = Some(0);
                    stats.received.audio = Some(0);
                    stats.received.video = Some(12);
                    view.set_quality(stats);
                    ui.set_call_view(view);
                    ui.window().take_snapshot().unwrap();
                    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(16));
                    let position =
                        slint::LogicalPosition::new(if width == 980 { 646. } else { 309. }, 90.);
                    ui.window()
                        .dispatch_event(WindowEvent::PointerPressed { position, button });
                    ui.window()
                        .dispatch_event(WindowEvent::PointerReleased { position, button });
                }
            }
            let image = ui.window().take_snapshot().unwrap();
            assert_eq!(image.width(), width);
            i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(16));
            if mode == "group" {
                assert_eq!(ui.get_call_main(), -1);
            }
            if matches!(mode, "settings" | "quality") {
                // Escape closes settings before any call command reaches the host.
                use slint::platform::{Key, WindowEvent};
                if width == 980 && mode == "settings" {
                    use slint::platform::PointerEventButton;
                    let button = PointerEventButton::Left;
                    let position = slint::LogicalPosition::new(300., 452.);
                    ui.window()
                        .dispatch_event(WindowEvent::PointerPressed { position, button });
                    ui.window()
                        .dispatch_event(WindowEvent::PointerReleased { position, button });
                    ui.window().take_snapshot().unwrap();
                    assert!(action.borrow().is_empty());
                    ui.window().dispatch_event(WindowEvent::KeyPressed {
                        text: Key::Escape.into(),
                    });
                    ui.window().dispatch_event(WindowEvent::KeyReleased {
                        text: Key::Escape.into(),
                    });
                    assert!(action.borrow().is_empty());
                }
                for expected in ["", "minimize"] {
                    ui.window().dispatch_event(WindowEvent::KeyPressed {
                        text: Key::Escape.into(),
                    });
                    ui.window().dispatch_event(WindowEvent::KeyReleased {
                        text: Key::Escape.into(),
                    });
                    assert_eq!(action.borrow().as_str(), expected);
                }
            }
            if mode == "active" {
                use slint::platform::{PointerEventButton, WindowEvent};
                let position =
                    slint::LogicalPosition::new(width as f32 - 60., height as f32 - 110.);
                let button = PointerEventButton::Left;
                for expected in [-2, 0] {
                    ui.window()
                        .dispatch_event(WindowEvent::PointerPressed { position, button });
                    ui.window()
                        .dispatch_event(WindowEvent::PointerReleased { position, button });
                    assert_eq!(ui.get_call_focus(), expected);
                    ui.window().take_snapshot().unwrap();
                    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(16));
                    assert_eq!(ui.get_call_main(), if expected == -2 { 1 } else { 0 });
                }
                ui.set_call_focus(-1);
            }
            if let Some(dir) = std::env::var_os("TALK_CALL_RENDER") {
                let path = std::path::PathBuf::from(dir).join(format!("{mode}-{width}.png"));
                image::save_buffer(
                    path,
                    image.as_bytes(),
                    image.width(),
                    image.height(),
                    image::ColorType::Rgba8,
                )
                .unwrap();
            }
        }
    }
    ui.set_call_mini(false);
    ui.set_call_view(crate::CallView {
        title: "Test".into(),
        mic: true,
        camera: true,
        microphones: ModelRc::new(slint::VecModel::from(vec!["Default".into(), "USB".into()])),
        cameras: ModelRc::new(slint::VecModel::from(vec!["Wide".into(), "Desk".into()])),
        ..Default::default()
    });
    action.borrow_mut().clear();
    let key = |key: slint::SharedString| {
        use slint::platform::WindowEvent;
        ui.window()
            .dispatch_event(WindowEvent::KeyPressed { text: key.clone() });
        ui.window()
            .dispatch_event(WindowEvent::KeyReleased { text: key });
    };
    ui.set_call_mic(true);
    ui.window().take_snapshot().unwrap();
    key(slint::platform::Key::Tab.into());
    key(" ".into());
    assert!(!ui.get_mirror_camera());
    assert!(ui.get_call_camera());
    key(slint::platform::Key::Tab.into());
    key(" ".into());
    assert_eq!(action.borrow().as_str(), "camera");
    assert!(!ui.get_call_camera());
    key(slint::platform::Key::Tab.into());
    key(slint::platform::Key::DownArrow.into());
    assert_eq!(ui.get_camera_index(), 1);
    key(slint::platform::Key::Tab.into());
    key(" ".into());
    assert!(!ui.get_call_mic());
    assert_eq!(action.borrow().as_str(), "mic");
    key(slint::platform::Key::Tab.into());
    key(slint::platform::Key::DownArrow.into());
    assert_eq!(ui.get_mic_index(), 1);
    key(slint::platform::Key::Tab.into());
    key(" ".into());
    assert_eq!(action.borrow().as_str(), "test");
    key(slint::platform::Key::Escape.into());
    assert_eq!(action.borrow().as_str(), "leave");
    let mut live = ui.get_call_view();
    live.live = true;
    live.can_raise = true;
    live.gestures = true;
    ui.set_call_view(live);
    ui.window().take_snapshot().unwrap();
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(40));
    for (shortcut, command) in [
        ("m", "mic"),
        ("v", "camera"),
        ("f", "fullscreen"),
        ("h", "hand"),
    ] {
        key(shortcut.into());
        assert_eq!(action.borrow().as_str(), command);
    }
    ui.set_call_fullscreen(true);
    key(slint::platform::Key::Escape.into());
    assert_eq!(action.borrow().as_str(), "fullscreen");
    ui.set_call_fullscreen(false);
    key(slint::platform::Key::Escape.into());
    assert_eq!(action.borrow().as_str(), "minimize");
    ui.hide().unwrap();
}

#[cfg_attr(test, test)]
#[cfg_attr(
    test,
    ignore = "requires locally generated, synthetic MP4 and WebM clips"
)]
fn play_generated_clips() {
    use super::player::{Control, Player};
    use crate::VideoMode::*;
    #[cfg(test)]
    let clip = |file: &str| {
        let root = std::path::PathBuf::from(std::env::var_os("TALK_CLIPS").unwrap());
        std::fs::read(root.join(file)).unwrap()
    };
    #[cfg(talk_media_test)]
    let clip = |file: &str| match file {
        "test.MP4" => include_bytes!(concat!(env!("TALK_CLIPS"), "/test.MP4")).to_vec(),
        "test.WebM" => include_bytes!(concat!(env!("TALK_CLIPS"), "/test.WebM")).to_vec(),
        "only.MP4" => include_bytes!(concat!(env!("TALK_CLIPS"), "/only.MP4")).to_vec(),
        _ => unreachable!(),
    };
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    for file in ["test.MP4", "test.WebM"] {
        let player = Player::new(rt.handle(), clip(file), true);
        let wait = |expected| {
            for _ in 0..500 {
                let state = player.status.borrow().clone();
                if state.mode == expected && (expected != Paused || state.duration > 0.) {
                    return;
                }
                assert_ne!(state.mode, Failed, "{file}");
                std::thread::sleep(Duration::from_millis(10));
            }
            panic!("playback stalled for {file}");
        };
        wait(Playing);
        player.control(Control::Toggle);
        wait(Paused);
        let poster = player.frames.take("poster").expect("first frame");
        assert_eq!((poster.width(), poster.height()), (480, 270));
        assert!((1.9..2.1).contains(&player.status.borrow().duration));
        player.frames.take("");
        player.control(Control::Seek(1.25));
        let sought = (0..250).any(|_| {
            if (player.status.borrow().position - 1.25).abs() < 0.1
                && player.frames.take("").is_some()
            {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
            false
        });
        assert!(sought, "paused seek must display the new frame for {file}");
        assert_eq!(player.status.borrow().mode, Paused);
        player.control(Control::Toggle);
        wait(Finished);
        assert!(player.frames.take("").is_some());
        let end = player.status.borrow().clone();
        assert_eq!(end.position, end.duration);
        player.control(Control::Toggle);
        wait(Playing);
        // The audio clock can run to EOS even if the decoder stalls on
        // the first frame after a seek back to the start.
        let mut replayed = 0;
        let mut last_position = 0.;
        for _ in 0..500 {
            let state = player.status.borrow().clone();
            if player.frames.take("").is_some() {
                replayed += 1;
                last_position = state.position;
            }
            if (replayed > 1 && last_position >= 1.) || state.mode != Playing {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        wait(Finished);
        assert!(
            replayed > 1 && last_position >= 1.,
            "{file} replay stalled (frames received {replayed}, last position {last_position}s)"
        );
    }
    let player = Player::new(rt.handle(), clip("only.MP4"), false);
    for _ in 0..250 {
        if player.status.borrow().mode == Failed {
            return;
        }
        assert_eq!(player.status.borrow().mode, Loading);
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("unsupported video did not fail");
}

// Run the same media tests inside the Android VM, using loopback, generated
// inputs, silent outputs and a separate application ID. No profile is opened.
#[cfg(talk_media_test)]
pub(crate) fn android_suite() {
    gst::init().unwrap();
    let required = include_str!("../../media-elements.txt")
        .lines()
        .filter(|line| {
            !matches!(
                line.split_whitespace().next(),
                Some("pipewire" | "alsa" | "video4linux2")
            )
        })
        .flat_map(|line| line.split_whitespace().skip(1))
        .chain([
            "openslessrc",
            "openslessink",
            "volume",
            "ahcsrc",
            "videoflip",
        ]);
    for factory in required {
        assert!(
            gst::ElementFactory::find(factory).is_some(),
            "missing {factory}"
        );
    }
    eprintln!("Talk media checks: elements available");
    decode_mjpeg_camera_frame();
    incoming_video_preserves_hd_in_both_orientations();
    start_capture();
    vp8_loss_waits_for_a_clean_frame();
    local_audio_checks_release_their_devices();
    ringback_reaches_the_local_speaker_then_goes_quiet();
    eprintln!("Talk media checks: capture and sound passed");
    tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(voice::record_and_review_generated_samples());
    play_generated_clips();
    eprintln!("Talk media checks: voice and clips passed");
    loopback_media();
    screen::share_video_only_and_stop();
    eprintln!("Talk media checks: WebRTC and screen passed");
}
