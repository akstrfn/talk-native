//! Native media lives on a blocking worker, with one latest frame per stream.
//! Slint images are constructed only by the UI thread.
pub mod inputs;
mod peer;
pub mod player;
pub mod preview;
mod quality;
pub(crate) use quality::{CallDetail, Snapshot};
pub mod ring;
mod screen;
#[cfg(any(test, talk_media_test))]
pub(crate) mod tests;
#[cfg(any(not(target_os = "linux"), test))]
pub mod voice;

// Android's media plugins need the Activity VM, including during tests.
const SYNTHETIC: bool = cfg!(any(test, talk_media_test));

use gst::{State, prelude::*};
use gst_app::AppSink;
use inputs::{Processing, Selection};
use std::{
    collections::HashMap,
    sync::atomic::{AtomicBool, AtomicU32, Ordering},
    sync::{Arc, Mutex},
    time::Duration,
};
use talk_core::application::calls::{Command, Devices, Failure, Media, MediaEvent};
use tokio::sync::{mpsc, watch};

const DEVICE: Failure = "Could not start the media pipeline.";
const OUTPUT: Failure = "Could not open audio output. Check your speaker or headset.";
const MIC: Failure = "Could not open the microphone. Check the input or join muted.";
const CAMERA: Failure = "Could not open the camera. Check the device or join with video off.";
const CONNECTION: Failure = "Could not connect the media streams. Try joining again.";
// Combine conversion and scaling. Separate elements let the self-view's
// 1280 limit negotiate the shared camera input down to 720p before encoding.
const VIDEO_OUTPUT: &str = "videoconvertscale ! video/x-raw,format=RGBA,width=[1,1280],height=[1,1280],pixel-aspect-ratio=1/1 ! appsink name=screen max-buffers=1 drop=true";

fn live_video() -> String {
    live_output(VIDEO_OUTPUT)
}

fn live_output(output: &str) -> String {
    format!(
        "queue name=display leaky=downstream max-size-buffers=2 ! {output} sync=false async=false"
    )
}
type Result<T> = std::result::Result<T, Failure>;
pub type Frame = slint::SharedPixelBuffer<slint::Rgba8Pixel>;
#[derive(Default)]
struct CameraDisplay {
    hidden: AtomicBool,
    preview_hidden: AtomicBool,
    interrupted: AtomicBool,
}

#[derive(Default)]
pub(crate) struct RouteNotice {
    pub messages: Vec<Failure>,
    pub restore_output: Option<(u64, String)>,
}

#[derive(Clone, Default)]
pub struct Frames {
    route_notice: Arc<Mutex<RouteNotice>>,
    quality: Arc<Mutex<Option<Snapshot>>>,
    output_paused: Arc<AtomicBool>,
    display: Arc<CameraDisplay>,
    pub(crate) mirror: preview::Mirror,
    video: Arc<Mutex<HashMap<String, Frame>>>,
    speaker: Arc<Mutex<Option<(String, std::time::Instant)>>>,
}
impl Frames {
    pub(crate) fn take_route_notice(&self) -> Option<RouteNotice> {
        let mut notice = self.route_notice.try_lock().ok()?;
        (!notice.messages.is_empty() || notice.restore_output.is_some())
            .then(|| std::mem::take(&mut *notice))
    }

    fn warn(&self, message: Failure) {
        let mut notice = self.route_notice.lock().unwrap();
        if !notice.messages.contains(&message) {
            notice.messages.push(message);
        }
    }

    pub(crate) fn set_video_visible(&self, visible: bool, preview: bool) {
        // The entire pause can fall between two quality samples.
        if !visible {
            self.display.interrupted.store(true, Ordering::Relaxed);
        }
        self.display.hidden.store(!visible, Ordering::Release);
        self.display
            .preview_hidden
            .store(!visible || !preview, Ordering::Relaxed);
    }

    pub(crate) fn take_quality(&self) -> Option<Snapshot> {
        self.quality.try_lock().ok()?.take()
    }

    pub fn output_paused(&self) -> bool {
        self.output_paused.load(Ordering::Relaxed)
    }

    pub(crate) fn put(&self, key: String, frame: Frame) {
        self.video.lock().unwrap().insert(key, frame);
    }

    pub fn take(&self, key: &str) -> Option<Frame> {
        self.video.lock().unwrap().remove(key)
    }
    pub fn speaker(&self, peers: &[talk_core::application::calls::ParticipantStatus]) -> i32 {
        let last = self.speaker.lock().unwrap();
        last.as_ref()
            .filter(|(_, time)| time.elapsed() < Duration::from_secs(8))
            .and_then(|(id, _)| {
                peers
                    .iter()
                    .position(|p| p.id == *id && p.devices.mic && !p.connecting)
            })
            .map_or(-1, |i| i as i32)
    }

    fn listen(&self, pad: &gst::Pad, id: String) {
        let speaker = self.speaker.clone();
        pad.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
            if let Some(buffer) = info.buffer()
                && let Ok(data) = buffer.map_readable()
                && preview::level(&data).is_ok_and(|peak| peak > 0.42)
            {
                let mut last = speaker.lock().unwrap();
                // Stay with the current speaker through overlapping speech.
                match last.as_mut() {
                    Some((name, time)) if *name == id => *time = std::time::Instant::now(),
                    Some((_, time)) if time.elapsed() < Duration::from_millis(650) => {}
                    _ => *last = Some((id.clone(), std::time::Instant::now())),
                }
            }
            gst::PadProbeReturn::Ok
        });
    }

    // Only skip the camera display branch. Keep sending, decoding and
    // negotiating caps even if the UI currently has no video tiles.
    fn camera_sink(&self, bin: &gst::Bin, id: String) -> Result<()> {
        let display = self.display.clone();
        let preview = id.is_empty();
        bin.by_name("display")
            .and_then(|queue| queue.static_pad("sink"))
            .ok_or(DEVICE)?
            .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                let hidden = if preview {
                    &display.preview_hidden
                } else {
                    &display.hidden
                };
                if hidden.load(Ordering::Relaxed) {
                    gst::PadProbeReturn::Drop
                } else {
                    gst::PadProbeReturn::Ok
                }
            })
            .ok_or(DEVICE)?;
        self.sink(bin, id, preview.then(|| self.mirror.clone()))
    }

    fn sink(&self, bin: &gst::Bin, id: String, mirror: Option<preview::Mirror>) -> Result<()> {
        let sink = bin
            .by_name("screen")
            .and_then(|e| e.downcast::<AppSink>().ok())
            .ok_or(DEVICE)?;
        let frames = self.clone();
        sink.set_callbacks(
            gst_app::AppSinkCallbacks::builder()
                .new_sample(move |sink| {
                    let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                    let mut frame = video_frame(&sample)?;
                    if let Some(mirror) = &mirror {
                        mirror.apply(&mut frame);
                    }
                    frames.put(id.clone(), frame);
                    Ok(gst::FlowSuccess::Ok)
                })
                .build(),
        );
        Ok(())
    }
}

fn video_frame(sample: &gst::Sample) -> std::result::Result<Frame, gst::FlowError> {
    let info = sample
        .caps()
        .and_then(|c| c.structure(0))
        .ok_or(gst::FlowError::Error)?;
    let size = |name: &str| info.get::<i32>(name).unwrap_or_default() as u32;
    let (w, h) = (size("width"), size("height"));
    if !(1..=1920).contains(&w) || !(1..=1920).contains(&h) || w * h > 1920 * 1080 {
        return Err(gst::FlowError::Error);
    }
    let data = sample
        .buffer()
        .ok_or(gst::FlowError::Error)?
        .map_readable()
        .map_err(|_| gst::FlowError::Error)?;
    if data.len() != (w * h * 4) as usize {
        return Err(gst::FlowError::Error);
    }
    Ok(Frame::clone_from_slice(&data, w, h))
}

// A pending parent transition can otherwise restart a stopped branch
// before we unlink it. Only permanently retired branches stay locked.
fn stop_branch(branch: &impl IsA<gst::Element>) -> std::result::Result<(), gst::StateChangeError> {
    branch.set_locked_state(true);
    if let Err(error) = branch.set_state(State::Null) {
        branch.set_locked_state(false);
        return Err(error);
    }
    Ok(())
}

struct Pipeline(gst::Pipeline);
impl Drop for Pipeline {
    fn drop(&mut self) {
        let _ = self.0.set_state(State::Null);
    }
}
impl Pipeline {
    fn new(desc: &str) -> Result<Self> {
        gst::init().map_err(|_| DEVICE)?;
        let element = gst::parse::launch(desc).map_err(|e| {
            #[cfg(any(test, talk_media_test))]
            eprintln!("pipeline {e}");
            let _ = e;
            DEVICE
        })?;
        Ok(Self(element.downcast().map_err(|_| DEVICE)?))
    }
    fn start_while(&self, mut active: impl FnMut() -> bool) -> Result<()> {
        if !active() {
            return Err(DEVICE);
        }
        let started = self.0.set_state(State::Playing);
        self.check()?;
        started.map_err(|_| DEVICE)?;
        let deadline = std::time::Instant::now() + Duration::from_secs(4);
        while active() && std::time::Instant::now() < deadline {
            let (result, state, _) = self.0.state(gst::ClockTime::from_mseconds(40));
            self.check()?;
            result.map_err(|_| DEVICE)?;
            if state == State::Playing {
                return Ok(());
            }
        }
        Err(DEVICE)
    }
    // Count mixer input drops while draining the bus. Other QoS messages
    // can come from the speaker, video decoders or frame sinks.
    fn check(&self) -> Result<u32> {
        self.check_with(|_| false)
    }

    fn check_with(&self, mut handled: impl FnMut(&gst::Object) -> bool) -> Result<u32> {
        let bus = self.0.bus().ok_or(DEVICE)?;
        let mut mix_drops = 0u32;
        while let Some(message) = bus.pop() {
            match message.view() {
                gst::MessageView::Latency(_) => {
                    let _ = self.0.recalculate_latency();
                }
                gst::MessageView::Qos(_) => {
                    if let Some(pad) = message.src().and_then(|s| s.downcast_ref::<gst::Pad>())
                        && pad.parent_element().is_some_and(|e| e.name() == "mix")
                    {
                        mix_drops += 1;
                    }
                }
                gst::MessageView::Error(err) => {
                    #[cfg(any(test, talk_media_test))]
                    eprintln!("media error {} {:?}", err.error(), err.debug());
                    if message.src().is_some_and(&mut handled) {
                        continue;
                    }
                    return Err(match message.src().map(|s| s.name()).as_deref() {
                        Some("mic-input") => MIC,
                        Some("camera-input")
                            if err.error().kind::<gst::StreamError>().is_some() =>
                        {
                            "Could not process camera video. Try joining with video off."
                        }
                        Some("camera-input") => CAMERA,
                        Some("speaker") => OUTPUT,
                        _ => DEVICE,
                    });
                }
                _ => {}
            }
        }
        Ok(mix_drops)
    }
}

fn bin(desc: &str) -> Result<gst::Bin> {
    gst::parse::bin_from_description(desc, true).map_err(|_e| {
        #[cfg(any(test, talk_media_test))]
        eprintln!("bin {_e}");
        DEVICE
    })
}

// ALSA opens the device on NULL -> READY. Keep each attempt off the live
// pipeline's bus so a rejected route cannot abort the working fallback.
fn add_output(
    parent: &gst::Pipeline,
    selected: &str,
    mut description: impl FnMut(&'static str) -> String,
) -> Result<gst::Bin> {
    #[cfg(target_os = "linux")]
    let defaults = ["pipewire", "default"];
    #[cfg(not(target_os = "linux"))]
    let defaults = [""];
    for device in defaults {
        let branch = bin(&description(device))?;
        let name = if parent.by_name("audio-output").is_some() {
            "alternate-output"
        } else {
            "audio-output"
        };
        branch.set_property("name", name);
        #[cfg(not(target_os = "android"))]
        if !SYNTHETIC && !selected.is_empty() {
            branch
                .by_name("speaker")
                .ok_or(OUTPUT)?
                .set_property("device", selected);
        }
        if branch.set_state(State::Ready).is_err() {
            let _ = branch.set_state(State::Null);
            if !selected.is_empty() {
                return Err(OUTPUT);
            }
            continue;
        }
        parent.add(&branch).map_err(|_| {
            let _ = branch.set_state(State::Null);
            DEVICE
        })?;
        return Ok(branch);
    }
    Err(OUTPUT)
}

const IDLE_CAMERA: &str =
    "video/x-raw,format=I420,width=1280,height=720,framerate=30/1,pixel-aspect-ratio=1/1";

// State the preference at the device, before decodebin. Scaling a low
// resolution raw mode afterwards cannot recover detail from a better JPEG mode.
fn camera_input(source: &str) -> String {
    let (width, height) = if cfg!(target_os = "android") {
        (1280, 720)
    } else {
        (1920, 1080)
    };
    let preferred = format!("width={width},height={height},framerate=30/1");
    let hd = "width=1280,height=720,framerate=30/1";
    format!(
        "{source} ! video/x-raw,{preferred};image/jpeg,{preferred};video/x-raw,{hd};image/jpeg,{hd};video/x-raw;image/jpeg \
         ! decodebin ! videoconvert ! videoscale ! videorate drop-only=true \
         ! video/x-raw,format=I420,width=[1,{width}],height=[1,{height}],framerate=[0/1,30/1],pixel-aspect-ratio=1/1"
    )
}

fn camera_source() -> String {
    #[cfg(target_os = "linux")]
    let camera = "v4l2src";
    #[cfg(windows)]
    let camera = "mfvideosrc";
    #[cfg(target_os = "android")]
    let camera = "ahcsrc";
    let source = if SYNTHETIC {
        "videotestsrc name=camera-input is-live=true pattern=ball ! video/x-raw,format=I420 ! identity".into()
    } else {
        format!("{camera} name=camera-input do-timestamp=true")
    };
    #[cfg(target_os = "android")]
    // Rotate after scaling so portrait frames remain portrait all the way
    // through the encoder and the receiver can choose how to fit them.
    let orientation = " ! videoflip name=rotate";
    #[cfg(not(target_os = "android"))]
    let orientation = "";
    format!("{}{orientation}", camera_input(&source))
}

// Device identifiers are data, never part of a parse-launch description.
fn set_input(bin: &gst::Bin, video: bool, device: &str) -> Result<()> {
    if SYNTHETIC {
        #[cfg(test)]
        if device == "unavailable" {
            return Err(DEVICE);
        }
        return Ok(());
    }
    let name = if video { "camera-input" } else { "mic-input" };
    let source = bin.by_name(name).ok_or(DEVICE)?;
    #[cfg(target_os = "linux")]
    source.set_property("device", device);
    #[cfg(windows)]
    if !device.is_empty() {
        source.set_property(if video { "device-path" } else { "device" }, device);
    }
    #[cfg(target_os = "android")]
    if video {
        // The Java Camera API takes an integer, but GStreamer's
        // GstAHCSrc exposes the same index as a string property.
        if source.find_property("device").is_none_or(|p| {
            p.value_type() != String::static_type()
                || !p.flags().contains(gst::glib::ParamFlags::READABLE)
        }) {
            return Err(CAMERA);
        }
        source.set_property("device", device);
        orient(bin, device)?;
    } else if !crate::android::has_microphone() {
        return Err(MIC);
    }
    Ok(())
}

#[cfg(target_os = "android")]
fn orient(bin: &gst::Bin, device: &str) -> Result<()> {
    let id = device.parse::<i32>().map_err(|_| CAMERA)?;
    let method = match crate::android::camera_rotation(id) {
        Some(0) => "none",
        Some(90) => "clockwise",
        Some(180) => "rotate-180",
        Some(270) => "counterclockwise",
        _ => return Err(CAMERA),
    };
    bin.by_name("rotate")
        .ok_or(CAMERA)?
        .set_property_from_str("method", method);
    Ok(())
}

// Android may defer the Activity's configuration events while we are
// sharing another app. Poll the display on the camera worker instead.
#[cfg(target_os = "android")]
fn rotation_updates() -> impl FnMut(&gst::Pipeline) -> Result<()> {
    let mut checked = std::time::Instant::now();
    let last_source = gst::glib::WeakRef::<gst::Element>::new();
    let mut last_rotation = None;
    move |pipe| {
        if checked.elapsed() >= Duration::from_millis(250) {
            checked = std::time::Instant::now();
            if let Some(input) = pipe.by_name("camera-input")
                && let Some(rotation) = crate::android::display_rotation()
                && (last_source != input || last_rotation != Some(rotation))
            {
                orient(pipe.upcast_ref(), &input.property::<String>("device"))?;
                // Toggling video can replace the source between polls.
                last_source.set(Some(&input));
                last_rotation = Some(rotation);
            }
        }
        Ok(())
    }
}

fn mic_source() -> &'static str {
    if SYNTHETIC {
        return "audiotestsrc is-live=true freq=440";
    }
    #[cfg(target_os = "linux")]
    let input = "alsasrc name=mic-input do-timestamp=true provide-clock=false";
    #[cfg(windows)]
    let input = "wasapi2src name=mic-input do-timestamp=true provide-clock=false";
    #[cfg(target_os = "android")]
    let input = "openslessrc name=mic-input do-timestamp=true provide-clock=false";
    input
}

const MIC_FILTERS: &str =
    "audioconvert ! audioresample ! audio/x-raw,format=S16LE,channels=1,rate=48000";
// WebRTC DSP produces 10 ms chunks. Absorb short scheduling stalls without
// adding a playout delay or letting a slow encoder build an unbounded backlog.
const MIC_QUEUE: &str = "queue name=mic-queue max-size-buffers=6 leaky=downstream";

fn count_overruns(queue: gst::Element, count: &Arc<AtomicU32>) {
    let count = count.clone();
    queue.connect("overrun", false, move |_| {
        count.fetch_add(1, Ordering::Relaxed);
        None
    });
}

fn audio_sink(_device: &str, live: bool) -> String {
    if SYNTHETIC {
        return "fakesink name=speaker sync=true async=false".into();
    }
    #[cfg(target_os = "linux")]
    let sink = {
        // GStreamer's default 200 ms ALSA buffer can skip short call
        // tones. Request a 40 ms buffer for live output.
        let buffer = if live { " buffer-time=40000" } else { "" };
        format!("alsasink name=speaker device={_device}{buffer}")
    };
    #[cfg(windows)]
    let sink = "wasapi2sink name=speaker".to_owned();
    #[cfg(target_os = "android")]
    let sink = if live {
        "openslessink name=speaker stream-type=voice".to_owned()
    } else {
        "openslessink name=speaker".to_owned()
    };
    if live {
        format!("{sink} provide-clock=false")
    } else {
        sink
    }
}

fn speaker(pipe: &gst::Pipeline, selected: &str) -> Result<gst::Bin> {
    // The echo reference must stay mono S16. WASAPI's shared endpoint
    // negotiates its own mix format when the device enters READY.
    add_output(pipe, selected, |device| {
        #[cfg(test)]
        if selected == "unavailable" {
            return "fakesink state-error=null-to-ready".into();
        }
        let sink = audio_sink(device, true);
        if cfg!(windows) {
            format!("audioconvert ! audioresample ! {sink}")
        } else if cfg!(target_os = "android") {
            format!("volume name=call-volume ! {sink}")
        } else {
            sink
        }
    })
}

// Leaving a call and losing its login both revoke capture. A late
// subscriber can see the final true value without an unread change.
fn active(stopped: &watch::Receiver<bool>) -> bool {
    matches!(stopped.has_changed(), Ok(false)) && !*stopped.borrow()
}

struct Capture {
    failed: bool,
    overruns: Arc<AtomicU32>,
    processing: Processing,
    device: String,
    desired: watch::Receiver<Devices>,
    stopped: watch::Receiver<bool>,
    selector: gst::Element,
    idle: gst::Pad,
    source: Option<(gst::Bin, gst::Pad)>,
    video: bool,
}
impl Capture {
    fn new(
        pipe: &gst::Pipeline,
        video: bool,
        device: String,
        desired: watch::Receiver<Devices>,
        stopped: &watch::Receiver<bool>,
    ) -> Option<Self> {
        let selector = pipe.by_name(if video { "camera" } else { "mic" })?;
        let idle = selector.static_pad("sink_0")?;
        Some(Self {
            failed: false,
            overruns: Arc::default(),
            device,
            desired,
            stopped: stopped.clone(),
            processing: Processing::default(),
            selector,
            idle,
            source: None,
            video,
        })
    }

    // Remove the real source when muted. A black/silent input keeps the
    // negotiated track alive without holding a camera or microphone open.
    fn change(&mut self, pipe: &gst::Pipeline, on: bool) -> Result<()> {
        if !on {
            self.failed = false;
        }
        if on == self.source.is_some() || self.failed {
            return Ok(());
        }
        // Keep ownership through shutdown. If enable was cancelled while
        // starting, fail_input must still be able to retry a failed stop.
        if let Some((source, pad)) = &self.source {
            self.selector.set_property("active-pad", &self.idle);
            if self.video {
                // A camera still negotiating can be inside a downstream
                // query. Stop its producer while decodebin can answer, before
                // the bin deactivates the intervening pads.
                let camera = source.by_name("camera-input").ok_or(CAMERA)?;
                stop_branch(&camera).map_err(|_| CAMERA)?;
            }
            stop_branch(source).map_err(|_| DEVICE)?;
            pipe.remove(source).map_err(|_| DEVICE)?;
            self.selector.release_request_pad(pad);
            self.source = None;
            return Ok(());
        }
        let input = if self.video {
            camera_source()
        } else {
            let Processing { echo, gain, noise } = self.processing;
            format!(
                "{} ! {MIC_FILTERS} ! webrtcdsp probe=echo echo-cancel={echo} gain-control={gain} noise-suppression={} noise-suppression-level={}",
                mic_source(),
                noise != 0,
                (noise - 1).clamp(0, 3)
            )
        };
        // Expose only the output. Automatic ghosting would claim videoconvert's
        // input before decodebin creates its output pad during startup.
        let queue = if self.video {
            "queue max-size-buffers=2 leaky=downstream"
        } else {
            MIC_QUEUE
        };
        let desc = format!("{input} ! {queue}");
        let source = gst::parse::bin_from_description(&desc, false).map_err(|_| DEVICE)?;
        set_input(&source, self.video, &self.device)?;
        if !self.video {
            count_overruns(source.by_name("mic-queue").ok_or(DEVICE)?, &self.overruns);
        }
        let output = source
            .find_unlinked_pad(gst::PadDirection::Src)
            .ok_or(DEVICE)?;
        let output = gst::GhostPad::with_target(&output).map_err(|_| DEVICE)?;
        source.add_pad(&output).map_err(|_| DEVICE)?;
        // A slow SDP promise must never delay muting. Check intent on the
        // streaming thread too, before samples leave the live source.
        let desired = self.desired.clone();
        let stopped = self.stopped.clone();
        let video = self.video;
        output.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
            let d = desired.borrow();
            if active(&stopped) && if video { d.camera } else { d.mic } {
                gst::PadProbeReturn::Ok
            } else {
                gst::PadProbeReturn::Drop
            }
        });
        source.set_property("name", if video { "live-camera" } else { "live-mic" });
        pipe.add(&source).map_err(|_| DEVICE)?;
        let Some(pad) = self.selector.request_pad_simple("sink_%u") else {
            pipe.remove(&source).map_err(|_| DEVICE)?;
            return Err(DEVICE);
        };
        self.source = Some((source.clone(), pad.clone()));
        output.link(&pad).map_err(|_| DEVICE)?;
        let wanted = || {
            let desired = self.desired.borrow();
            active(&self.stopped) && if video { desired.camera } else { desired.mic }
        };
        if !wanted() {
            return self.change(pipe, false);
        }
        source
            .sync_state_with_parent()
            .map_err(|_| if self.video { CAMERA } else { MIC })?;
        if !wanted() {
            return self.change(pipe, false);
        }
        self.selector.set_property("active-pad", &pad);
        Ok(())
    }
}

fn peer_failed(media: &Media, attempt: u64) -> Result<()> {
    media
        .events
        .try_send(MediaEvent::Connection {
            attempt,
            connected: false,
        })
        .map_err(|_| CONNECTION)
}

struct Engine {
    speaker_request: u64,
    retired: std::sync::mpsc::Receiver<gst::Element>,
    input_failures: Devices,
    #[cfg(not(target_os = "android"))]
    output: Option<gst::Bin>,
    diagnostics: quality::Diagnostics,
    last_sample: Option<std::time::Instant>,
    speaker: String,
    pipe: Pipeline,
    mic: Option<Capture>,
    camera: Option<Capture>,
    camera_rate: Option<quality::VideoRate>,
    peers: HashMap<String, peer::Peer>,
    screens: screen::Screens,
    frames: Frames,
    #[cfg(target_os = "android")]
    route: crate::android::audio::Route,
}
impl Engine {
    fn new(
        allowed: Devices,
        devices: watch::Receiver<Devices>,
        stopped: &watch::Receiver<bool>,
        frames: Frames,
        inputs: Selection,
    ) -> Result<Self> {
        // The foreground-service request on Android can outlive the call.
        if !active(stopped) {
            return Err(CONNECTION);
        }
        let mut desc = String::from(
            "audiomixer name=mix force-live=true ignore-inactive-pads=true ! audioconvert ! audioresample ! audio/x-raw,format=S16LE,channels=1,rate=48000 ! webrtcechoprobe name=echo ! tee name=outputs allow-not-linked=true audiotestsrc name=ringback is-live=true freq=440 volume=0 samplesperbuffer=480 ! audio/x-raw,format=S16LE,channels=1,rate=48000 ! mix.",
        );
        if allowed.mic {
            desc.push_str(" audiotestsrc is-live=true wave=silence ! audio/x-raw,format=S16LE,channels=1,rate=48000 ! input-selector name=mic ! opusenc name=voice bitrate=32000 ! tee name=audio allow-not-linked=true");
        }
        if allowed.camera {
            desc.push_str(&format!(
                " videotestsrc is-live=true pattern=black ! {IDLE_CAMERA} ! input-selector name=camera \
                ! tee name=raw raw. ! {} raw. ! queue leaky=downstream max-size-buffers=2 \
                ! vp8enc name=camera-encoder deadline=1 cpu-used=8 target-bitrate=1800000 keyframe-max-dist=60 \
                  end-usage=cbr buffer-size=500 buffer-initial-size=200 buffer-optimal-size=300 dropframe-threshold=25 resize-allowed=true \
                ! tee name=video allow-not-linked=true",
                live_video()
            ));
        }
        #[cfg(target_os = "android")]
        let route = crate::android::audio::Route::open(&inputs.speaker).ok_or(OUTPUT)?;
        let pipe = Pipeline::new(&desc)?;
        // Queued errors keep only the posting leaf alive. Retain each
        // removed branch until the bus drains, including setup rollbacks
        // and removals from streaming callbacks.
        let (removed, retired) = std::sync::mpsc::channel();
        pipe.0.connect_element_removed(move |_, branch| {
            let _ = removed.send(branch.clone());
        });
        let output = speaker(&pipe.0, &inputs.speaker)?;
        pipe.0
            .by_name("outputs")
            .ok_or(DEVICE)?
            .link(&output)
            .map_err(|_| OUTPUT)?;
        if allowed.camera {
            frames.camera_sink(pipe.0.upcast_ref(), String::new())?;
        }
        let mut engine = Self {
            speaker_request: inputs.speaker_request,
            retired,
            input_failures: Devices::default(),
            #[cfg(not(target_os = "android"))]
            output: Some(output),
            diagnostics: quality::Diagnostics::default(),
            last_sample: None,
            speaker: inputs.speaker,
            mic: Capture::new(&pipe.0, false, inputs.mic, devices.clone(), stopped),
            camera: Capture::new(&pipe.0, true, inputs.camera, devices.clone(), stopped),
            camera_rate: allowed
                .camera
                .then(|| quality::VideoRate::attach(&pipe.0, "camera-encoder"))
                .transpose()?,
            pipe,
            peers: HashMap::new(),
            screens: Default::default(),
            frames,
            #[cfg(target_os = "android")]
            route,
        };
        if let Some(mic) = &mut engine.mic {
            mic.processing = inputs.processing;
        }
        #[cfg(target_os = "android")]
        engine.pause_output(!engine.route.ready())?;
        // Start on silence and black video. A device can disappear between
        // preview and join. Attach it to the running pipeline so its startup
        // errors take the same recovery path as a later route change.
        engine.pipe.start_while(|| active(stopped))?;
        let initial = *devices.borrow();
        engine.live_devices(initial)?;
        Ok(engine)
    }

    // Keep the call and its outgoing streams alive if Android changes the
    // requested route. Only local playback should wait for a valid output.
    #[cfg(target_os = "android")]
    fn pause_output(&self, pause: bool) -> Result<()> {
        if self.frames.output_paused() != pause {
            self.pipe
                .0
                .by_name("call-volume")
                .ok_or(OUTPUT)?
                .set_property("mute", pause);
            self.frames.output_paused.store(pause, Ordering::Relaxed);
        }
        Ok(())
    }

    fn routes(&mut self, next: &Selection, on: Devices) -> Result<()> {
        if let Some(mic) = &mut self.mic
            && (mic.device != next.mic || mic.processing != next.processing)
        {
            mic.change(&self.pipe.0, false)?;
            mic.device.clone_from(&next.mic);
            mic.processing = next.processing;
        }
        if let Some(camera) = &mut self.camera
            && camera.device != next.camera
        {
            camera.change(&self.pipe.0, false)?;
            camera.device.clone_from(&next.camera);
            self.frames.take("");
        }
        // Retry only on an explicit speaker choice, including the same
        // device after a late failure. Unrelated input changes never reroute.
        if self.speaker_request != next.speaker_request {
            self.speaker_request = next.speaker_request;
            #[cfg(target_os = "android")]
            {
                self.pause_output(true)?;
                self.route.select(&next.speaker);
                self.pause_output(!self.route.ready())?;
            }
            #[cfg(not(target_os = "android"))]
            {
                let pipe = &self.pipe.0;
                let outputs = pipe.by_name("outputs").ok_or(OUTPUT)?;
                // Probe READY before disconnecting the selected output. Never
                // redirect private call audio to an unrequested system device.
                if let Ok(updated) = speaker(pipe, &next.speaker) {
                    self.detach_output()?;
                    self.output = Some(updated.clone());
                    if outputs.link(&updated).is_err() || updated.sync_state_with_parent().is_err()
                    {
                        self.pause_failed_output()?;
                    } else {
                        self.frames.output_paused.store(false, Ordering::Relaxed);
                    }
                } else if self.output.is_some() {
                    self.frames.route_notice.lock().unwrap().restore_output =
                        Some((self.speaker_request, self.speaker.clone()));
                    return self.live_devices(on);
                } else {
                    self.pause_failed_output()?;
                }
            }
            self.speaker.clone_from(&next.speaker);
        }
        self.live_devices(on)
    }

    #[cfg(not(target_os = "android"))]
    fn detach_output(&mut self) -> Result<()> {
        if let Some(output) = self.output.take() {
            if let Some(pad) = output.static_pad("sink").and_then(|p| p.peer()) {
                self.pipe
                    .0
                    .by_name("outputs")
                    .ok_or(OUTPUT)?
                    .release_request_pad(&pad);
            }
            stop_branch(&output).map_err(|_| OUTPUT)?;
            self.pipe.0.remove(&output).map_err(|_| OUTPUT)?;
        }
        Ok(())
    }

    #[cfg(not(target_os = "android"))]
    fn pause_failed_output(&mut self) -> Result<()> {
        self.detach_output()?;
        self.frames.output_paused.store(true, Ordering::Relaxed);
        self.frames
            .warn("Audio playback paused. Choose another output.");
        Ok(())
    }

    fn fail_input(&mut self, video: bool) -> Result<()> {
        let capture = if video {
            &mut self.camera
        } else {
            &mut self.mic
        };
        let capture = capture.as_mut().ok_or(DEVICE)?;
        capture.change(&self.pipe.0, false)?;
        capture.failed = true;
        if video {
            self.frames.take("");
            self.input_failures.camera = true;
            self.frames
                .warn("Camera unavailable. Video is off. Choose another camera.");
        } else {
            self.input_failures.mic = true;
            self.frames
                .warn("Microphone unavailable. You are muted. Choose another microphone.");
        }
        Ok(())
    }

    fn live_devices(&mut self, on: Devices) -> Result<()> {
        for (video, enabled) in [(false, on.mic), (true, on.camera)] {
            let capture = if video {
                &mut self.camera
            } else {
                &mut self.mic
            };
            if let Some(capture) = capture
                && let Err(error) = capture.change(&self.pipe.0, enabled)
            {
                if !enabled || !active(&capture.stopped) {
                    return Err(error);
                }
                self.fail_input(video)?;
            }
        }
        Ok(())
    }

    fn remove(&mut self, id: &str) {
        if self.peers.remove(id).is_some() {
            self.configure_opus();
        }
        self.frames.take(id);
        let mut last = self.frames.speaker.lock().unwrap();
        if last.as_ref().is_some_and(|(name, _)| name == id) {
            *last = None;
        }
    }
    fn configure_opus(&self) -> i32 {
        // A mesh shares one encoder. Receivers that don't use redundancy
        // can still decode the original audio (RFC 7587, section 5).
        if let Some(voice) = self.pipe.0.by_name("voice") {
            let loss = self
                .peers
                .values()
                .filter(|p| p.wants_fec)
                .map(|p| p.monitor.opus_loss())
                .max()
                .unwrap_or(0);
            let enabled = loss > 0;
            if enabled != voice.property::<bool>("inband-fec") {
                voice.set_property("inband-fec", enabled);
            }
            if loss != voice.property::<i32>("packet-loss-percentage") {
                voice.set_property("packet-loss-percentage", loss);
            }
            return loss;
        }
        0
    }

    fn check_bus(&mut self) -> Result<Vec<u64>> {
        // Leave anything removed during this drain for the next one.
        let _retired: Vec<_> = self.retired.try_iter().collect();
        // Device and WebRTC errors may arrive after sync_state_with_parent
        // succeeded, or after the failing branch has already been removed.
        // Match the exact branch object so a late error cannot stop its replacement.
        let mut branches = Vec::new();
        let drops = self.pipe.check_with(|source| {
            let mut branch = source.clone();
            while let Some(parent) = branch.parent() {
                if parent == self.pipe.0 {
                    break;
                }
                branch = parent;
            }
            let name = branch.name();
            if !matches!(
                name.as_str(),
                "live-mic" | "live-camera" | "audio-output" | "alternate-output"
            ) && !name.starts_with("call-peer-")
                && !name.starts_with("peer-stream-")
            {
                return false;
            }
            if branch.parent().is_some() && !branches.contains(&branch) {
                branches.push(branch);
            }
            true
        })?;
        let total = &mut self.diagnostics.rx_mix_drops;
        *total = total.saturating_add(drops);
        let mut failed = Vec::new();
        for branch in branches {
            match branch.name().as_str() {
                "live-mic" => self.fail_input(false)?,
                "live-camera" => self.fail_input(true)?,
                #[cfg(not(target_os = "android"))]
                "audio-output" | "alternate-output" => self.pause_failed_output()?,
                #[cfg(target_os = "android")]
                "audio-output" | "alternate-output" => return Err(OUTPUT),
                _ => {
                    if let Some((id, peer)) = self.peers.iter().find(|(_, p)| p.owns(&branch)) {
                        failed.push(peer.attempt);
                        let id = id.clone();
                        self.remove(&id);
                    }
                }
            }
        }
        Ok(failed)
    }

    fn command(&mut self, media: &Media, command: Command) -> Result<()> {
        match command {
            Command::Connect {
                peer,
                attempt,
                publish,
                subscribe,
                offer,
            } => {
                self.remove(&peer);
                let transport = peer::Transport {
                    pipe: &self.pipe.0,
                    frames: &self.frames,
                    screen: false,
                    tx_overruns: crate::logging::detailed()
                        .then_some(&self.diagnostics.tx_audio_overruns),
                };
                let Ok(p) =
                    peer::Peer::open(transport, media, &peer, attempt, publish, subscribe, offer)
                else {
                    self.remove(&peer);
                    return peer_failed(media, attempt);
                };
                self.peers.insert(peer, p);
                self.configure_opus();
            }
            Command::Remote { peer, signal } => {
                if let Some(active) = self.peers.get_mut(&peer) {
                    let answer = matches!(signal, talk_api::client::calls::Signal::Answer(_));
                    if active.remote(signal).is_err() {
                        let attempt = active.attempt;
                        self.remove(&peer);
                        return peer_failed(media, attempt);
                    }
                    if answer {
                        self.configure_opus();
                    }
                }
            }
            Command::Remove(id) => self.remove(&id),
            Command::ConnectScreen { attempt, offer } => {
                self.screens.connect(media, &self.frames, attempt, offer)?
            }
            Command::ScreenRemote { attempt, signal } => {
                self.screens.remote(media, &self.frames, attempt, signal)?
            }
            Command::RemoveScreen(attempt) => self.screens.remove(&self.frames, attempt),
        }
        Ok(())
    }
}

fn run(
    media: &mut Media,
    frames: Frames,
    mut inputs: tokio::sync::watch::Receiver<Selection>,
    ringing: tokio::sync::watch::Receiver<bool>,
) -> Result<()> {
    if !active(&media.stopped) {
        return Ok(());
    }
    #[cfg(all(target_os = "android", not(any(test, talk_media_test))))]
    let _call = crate::android::Call::begin(media.allowed)
        .ok_or("Return to Talk and allow media access before joining.")?;
    // Never hold a watch lock through a blocking device operation.
    let initial = inputs.borrow_and_update().clone();
    let mut engine = Engine::new(
        media.allowed,
        media.devices.clone(),
        &media.stopped,
        frames,
        initial,
    )?;
    if !active(&media.stopped) {
        return Ok(());
    }
    let output = engine.pipe.0.by_name("ringback").ok_or(OUTPUT)?;
    let mut started = None;
    media
        .events
        .try_send(MediaEvent::Ready)
        .map_err(|_| CONNECTION)?;
    #[cfg(target_os = "android")]
    let mut rotate = rotation_updates();
    #[cfg(target_os = "android")]
    let mut route_check = std::time::Instant::now();
    while active(&media.stopped) {
        #[cfg(target_os = "android")]
        {
            rotate(&engine.pipe.0)?;
            if route_check.elapsed() >= Duration::from_millis(100) {
                engine.pause_output(!engine.route.ready())?;
                route_check = std::time::Instant::now();
            }
        }
        if *ringing.borrow() {
            ring::ringback(
                &output,
                *started.get_or_insert_with(std::time::Instant::now),
            );
        } else if started.take().is_some() {
            output.set_property("volume", 0.0_f64);
        }
        if inputs.has_changed().unwrap_or(false) {
            let devices = *media.devices.borrow_and_update();
            let requested = inputs.borrow_and_update().clone();
            engine.routes(&requested, devices)?;
        } else if media.devices.has_changed().unwrap_or(false) {
            let devices = *media.devices.borrow_and_update();
            engine.live_devices(devices)?;
        }
        engine.screens.update(media, &engine.frames)?;
        engine.tune();
        match media.commands.try_recv() {
            Ok(command) => engine.command(media, command)?,
            Err(mpsc::error::TryRecvError::Disconnected) => break,
            Err(mpsc::error::TryRecvError::Empty) => std::thread::sleep(Duration::from_millis(12)),
        }
        for attempt in engine.check_bus()? {
            peer_failed(media, attempt)?;
        }
        if engine.input_failures != Devices::default() {
            media
                .events
                .try_send(MediaEvent::Unavailable(std::mem::take(
                    &mut engine.input_failures,
                )))
                .map_err(|_| CONNECTION)?;
        }
    }
    Ok(())
}
pub fn start(
    mut media: Media,
    frames: Frames,
    inputs: tokio::sync::watch::Receiver<Selection>,
    capture: preview::Locks,
    ringing: tokio::sync::watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    tokio::task::spawn_blocking(move || {
        let Some(_guards) =
            tokio::runtime::Handle::current().block_on(capture.acquire(&mut media.stopped))
        else {
            return;
        };
        if let Err(e) = run(&mut media, frames, inputs, ringing)
            && active(&media.stopped)
        {
            if crate::logging::detailed() {
                crate::logging::event(match e {
                    MIC => "call media failed microphone",
                    CAMERA => "call media failed camera",
                    OUTPUT => "call media failed output",
                    CONNECTION => "call media failed connection",
                    _ => "call media failed pipeline",
                });
            }
            let _ = media.events.try_send(MediaEvent::Failed(e));
        }
    })
}
