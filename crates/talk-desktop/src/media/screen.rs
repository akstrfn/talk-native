//! Keep the screen grant and its pipeline separate from the camera. One
//! permission is consumed per request and released on every stop or failure.
use super::*;
#[cfg(target_os = "android")]
use crate::android::screen::{Cast, choose_screen};
#[cfg(target_os = "linux")]
use crate::linux::services::{Cast, choose_screen};
#[cfg(windows)]
use crate::win::{Cast, choose_screen};
#[cfg(target_os = "linux")]
use std::os::fd::AsRawFd;

#[cfg(target_os = "linux")]
const CAPTURE: &str = "pipewiresrc";
#[cfg(windows)]
const CAPTURE: &str = "d3d11screencapturesrc";
#[cfg(target_os = "android")]
const CAPTURE: &str = "appsrc";

use std::sync::atomic::{AtomicBool, Ordering};
use talk_api::client::calls::Signal;
use talk_core::application::calls::{Sharing, screen_key};
use tokio::task::JoinHandle;

struct Publisher {
    pipe: Pipeline,
    rate: quality::VideoRate,
    _cast: Option<Cast>,
    ready: Arc<AtomicBool>,
    ended: Arc<AtomicBool>,
    starting: Option<std::time::Instant>,
}

impl Publisher {
    fn open(cast: Cast, media: &Media) -> Result<Self> {
        #[cfg(target_os = "linux")]
        let source =
            "pipewiresrc name=desktop do-timestamp=true always-copy=true keepalive-time=500";
        #[cfg(windows)]
        let source = {
            let primary = "d3d11screencapturesrc name=desktop monitor-index=-1 show-cursor=true ! video/x-raw";
            match Self::new(primary, None, media) {
                Ok(publisher) => return Ok(publisher),
                Err(e) if !cast.single_display() => return Err(e),
                Err(_) => (),
            }
            // Desktop Duplication can be unavailable (including in Wine).
            // GDI enumerates monitors by index, so only use it if the
            // consented primary display is the sole display.
            "gdiscreencapsrc name=desktop monitor=0"
        };
        #[cfg(target_os = "android")]
        let source = "appsrc name=desktop is-live=true do-timestamp=true format=time max-buffers=1 leaky-type=downstream";
        Self::new(source, Some(cast), media)
    }

    fn new(source: &str, cast: Option<Cast>, media: &Media) -> Result<Self> {
        let pipe = Pipeline::new(&format!(
            "{source} ! queue max-size-buffers=2 leaky=downstream ! videoconvert ! videoscale ! videorate drop-only=true \
             ! video/x-raw,format=I420,width=[1,1920],height=[1,1080],pixel-aspect-ratio=1/1,framerate=[0/1,15/1] \
             ! vp8enc name=share-encoder deadline=1 cpu-used=6 target-bitrate=2500000 keyframe-max-dist=30 \
               end-usage=cbr buffer-size=500 buffer-initial-size=200 buffer-optimal-size=300 dropframe-threshold=25 \
             ! tee name=video allow-not-linked=true"
        ))?;
        let source = pipe.0.by_name("desktop").ok_or(DEVICE)?;
        #[cfg(target_os = "android")]
        let mut cast = cast;
        #[cfg(target_os = "android")]
        if let Some(cast) = &mut cast {
            cast.connect(&source)?;
        }
        #[cfg(target_os = "linux")]
        if let Some(cast) = &cast {
            source.set_property("fd", cast.fd.as_raw_fd());
            if let Some(serial) = cast.serial
                && source.has_property("target-object")
            {
                source.set_property("target-object", serial.to_string());
            } else {
                source.set_property("path", cast.node.to_string());
            }
        }
        let ready = Arc::new(AtomicBool::new(false));
        let ended = Arc::new(AtomicBool::new(false));
        let eos = ended.clone();
        source.static_pad("src").ok_or(DEVICE)?.add_probe(
            gst::PadProbeType::EVENT_DOWNSTREAM,
            move |_, info| {
                if info
                    .event()
                    .is_some_and(|e| e.type_() == gst::EventType::Eos)
                {
                    eos.store(true, Ordering::Relaxed);
                }
                gst::PadProbeReturn::Ok
            },
        );
        // A cancelled or superseded grant stays closed even if the worker
        // is waiting on an SDP promise and the user clicks Share again.
        let request = media.screen.clone();
        let stopped = media.stopped.clone();
        let first = ready.clone();
        pipe.0
            .by_name("video")
            .and_then(|e| e.static_pad("sink"))
            .ok_or(DEVICE)?
            .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                if matches!(request.has_changed(), Ok(false))
                    && *request.borrow()
                    && active(&stopped)
                {
                    first.store(true, Ordering::Relaxed);
                    gst::PadProbeReturn::Ok
                } else {
                    gst::PadProbeReturn::Drop
                }
            });
        let rate = quality::VideoRate::attach(&pipe.0, "share-encoder")?;
        pipe.0.set_state(State::Playing).map_err(|_| DEVICE)?;
        Ok(Self {
            pipe,
            rate,
            _cast: cast,
            ready,
            ended,
            starting: Some(std::time::Instant::now()),
        })
    }
}

type Picker = JoinHandle<std::result::Result<Option<Cast>, ()>>;

#[derive(Default)]
pub(super) struct Screens {
    picker: Option<Picker>,
    publisher: Option<Publisher>,
    // Each incoming screen has its own decoder and error bus.
    tracks: HashMap<u64, (peer::Peer, Option<Pipeline>)>,
}

impl Drop for Screens {
    fn drop(&mut self) {
        if let Some(task) = self.picker.take() {
            task.abort();
        }
    }
}

fn notify(media: &Media, event: MediaEvent) -> Result<()> {
    media.events.try_send(event).map_err(|_| CONNECTION)
}

impl Screens {
    pub(super) fn publishers(&mut self) -> impl Iterator<Item = &mut peer::Peer> {
        self.tracks
            .values_mut()
            .filter_map(|(peer, pipe)| pipe.is_none().then_some(peer))
    }

    pub(super) fn set_bitrate(&mut self, kbps: i32) {
        if let Some(p) = &mut self.publisher {
            p.rate.set(kbps);
        }
    }

    fn stop(&mut self, media: &Media, frames: &Frames, state: Sharing) -> Result<()> {
        if let Some(picker) = self.picker.take() {
            picker.abort();
        }
        for id in self
            .tracks
            .iter()
            .filter(|(_, (_, pipe))| pipe.is_none())
            .map(|(&id, _)| id)
            .collect::<Vec<_>>()
        {
            self.remove(frames, id);
        }
        self.publisher = None;
        notify(media, MediaEvent::Sharing(state))
    }

    pub fn update(&mut self, media: &mut Media, frames: &Frames) -> Result<()> {
        if media.screen.has_changed().unwrap_or(false) {
            let start = *media.screen.borrow_and_update();
            if !start {
                if self.publisher.is_some() || self.picker.is_some() {
                    self.stop(media, frames, Sharing::Idle)?;
                }
            } else if gst::ElementFactory::find(CAPTURE).is_none() {
                notify(media, MediaEvent::Sharing(Sharing::MissingPlugin))?;
            } else {
                self.picker = Some(tokio::spawn(choose_screen()));
                notify(media, MediaEvent::Sharing(Sharing::Selecting))?;
            }
        }
        if self.picker.as_ref().is_some_and(JoinHandle::is_finished) {
            let picked = tokio::runtime::Handle::current().block_on(self.picker.take().unwrap());
            let state = match picked {
                Ok(Ok(Some(cast))) => {
                    self.publisher = Publisher::open(cast, media).ok();
                    Sharing::Failed
                }
                Ok(Ok(None)) => Sharing::Idle,
                _ => Sharing::Failed,
            };
            if self.publisher.is_none() {
                notify(media, MediaEvent::Sharing(state))?;
            }
        }
        if let Some(p) = &mut self.publisher {
            #[cfg(target_os = "android")]
            if let Some(cast) = &mut p._cast
                && !cast.update()
            {
                p.ended.store(true, Ordering::Relaxed);
            }
            if p.ended.load(Ordering::Relaxed) {
                self.stop(media, frames, Sharing::Idle)?;
            } else if p.pipe.check().is_err()
                || p.starting
                    .is_some_and(|t| t.elapsed() > Duration::from_secs(8))
            {
                self.stop(media, frames, Sharing::Failed)?;
            } else if p.ready.load(Ordering::Relaxed) && p.starting.take().is_some() {
                notify(media, MediaEvent::Sharing(Sharing::Active))?;
            }
        }
        let failed = self
            .tracks
            .iter()
            .filter_map(|(&attempt, (_, pipe))| {
                pipe.as_ref()
                    .filter(|pipe| pipe.check().is_err())
                    .map(|_| attempt)
            })
            .collect::<Vec<_>>();
        for attempt in failed {
            self.remove(frames, attempt);
            peer_failed(media, attempt)?;
        }
        Ok(())
    }

    pub fn connect(
        &mut self,
        media: &Media,
        frames: &Frames,
        attempt: u64,
        offer: Option<String>,
    ) -> Result<()> {
        let receiving = offer.is_some();
        let receiver = receiving.then(|| Pipeline(gst::Pipeline::new()));
        let pipe = if let Some(incoming) = &receiver {
            if incoming.0.set_state(State::Playing).is_err() {
                return peer_failed(media, attempt);
            }
            &incoming.0
        } else if let Some(p) = &self.publisher
            && *media.screen.borrow()
        {
            &p.pipe.0
        } else {
            return peer_failed(media, attempt);
        };
        let transport = peer::Transport {
            pipe,
            frames,
            screen: true,
            tx_overruns: None,
        };
        match peer::Peer::open(
            transport,
            media,
            &screen_key(attempt),
            attempt,
            !receiving,
            receiving,
            offer,
        ) {
            Ok(peer) => {
                self.tracks.insert(attempt, (peer, receiver));
                Ok(())
            }
            Err(_) => peer_failed(media, attempt),
        }
    }

    pub fn remote(
        &mut self,
        media: &Media,
        frames: &Frames,
        attempt: u64,
        signal: Signal,
    ) -> Result<()> {
        if let Some((peer, _)) = self.tracks.get_mut(&attempt)
            && peer.remote(signal).is_err()
        {
            self.remove(frames, attempt);
            peer_failed(media, attempt)?;
        }
        Ok(())
    }

    pub fn remove(&mut self, frames: &Frames, attempt: u64) {
        if self.tracks.remove(&attempt).is_some() {
            frames.take(&screen_key(attempt));
        }
    }
}

#[cfg(any(test, talk_media_test))]
#[cfg_attr(test, test)]
#[cfg_attr(
    test,
    ignore = "requires numeric loopback WebRTC and synthetic GStreamer"
)]
pub(super) fn share_video_only_and_stop() {
    use tokio::sync::watch;
    fn endpoint(
        on: bool,
    ) -> (
        Media,
        watch::Sender<bool>,
        watch::Sender<bool>,
        mpsc::Receiver<MediaEvent>,
    ) {
        let (events, rx) = mpsc::channel(128);
        let (stop, stopped) = watch::channel(false);
        let (intent, screen) = watch::channel(on);
        (
            Media {
                screen,
                stopped,
                events,
                commands: mpsc::channel(1).1,
                devices: watch::channel(Devices::default()).1,
                settings: Default::default(),
                allowed: Devices::default(),
            },
            intent,
            stop,
            rx,
        )
    }
    let (mut a, intent, _a_stop, mut out) = endpoint(true);
    let (mut b, _intent, _b_stop, mut back) = endpoint(false);
    let frames = Frames::default();
    let mut sender = Screens::default();
    let source =
        "videotestsrc name=desktop is-live=true ! video/x-raw,width=1440,height=900,framerate=30/1";
    sender.publisher = Some(Publisher::new(source, None, &a).unwrap());
    let mut receiver = Screens::default();
    let deadline = std::time::Instant::now() + Duration::from_secs(12);
    loop {
        sender.update(&mut a, &frames).unwrap();
        receiver.update(&mut b, &frames).unwrap();
        while let Ok(e) = out.try_recv() {
            match e {
                MediaEvent::Sharing(Sharing::Active) => {
                    sender.connect(&a, &frames, 1, None).unwrap()
                }
                MediaEvent::Send {
                    signal: Signal::Offer(s),
                    ..
                } => {
                    assert!(
                        s.contains("m=video") && s.contains("a=sendonly") && !s.contains("m=audio")
                    );
                    receiver.connect(&b, &frames, 2, Some(s)).unwrap();
                }
                MediaEvent::Send { signal, .. } => receiver.remote(&b, &frames, 2, signal).unwrap(),
                MediaEvent::Connection {
                    connected: true, ..
                } => {}
                _ => panic!("screen publisher failed"),
            }
        }
        while let Ok(e) = back.try_recv() {
            match e {
                MediaEvent::Send { signal, .. } => sender.remote(&a, &frames, 1, signal).unwrap(),
                MediaEvent::Connection {
                    connected: true, ..
                } => {}
                _ => panic!("screen subscriber failed"),
            }
        }
        if let Some(frame) = frames.take(&screen_key(2)) {
            assert_eq!((frame.width(), frame.height()), (1440, 900));
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "no shared screen frame"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let pipe = &receiver.tracks[&2].1.as_ref().unwrap().0;
    gst::element_error!(pipe, gst::StreamError::Decode, ("screen decoder failed"));
    receiver.update(&mut b, &frames).unwrap();
    assert!(receiver.tracks.is_empty());
    assert!(
        std::iter::from_fn(|| back.try_recv().ok()).any(|e| matches!(
            e,
            MediaEvent::Connection {
                attempt: 2,
                connected: false,
                ..
            }
        ))
    );
    intent.send_replace(false);
    sender.update(&mut a, &frames).unwrap();
    assert!(sender.tracks.is_empty() && sender.publisher.is_none());
    receiver.remove(&frames, 2);
}
