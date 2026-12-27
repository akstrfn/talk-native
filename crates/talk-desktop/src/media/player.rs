//! Seekable memory input only. No URLs, external tracks, disk cache or
//! automatic plugin selection. Dropping the viewer stops the worker.
use super::*;
use crate::{Playback, VideoMode};
use bytes::Bytes;
use gst_app::{AppSrc, AppSrcCallbacks, AppStreamType};
use std::sync::{
    OnceLock,
    atomic::{AtomicUsize, Ordering},
};
use tokio::sync::watch;

pub enum Control {
    Toggle,
    Seek(f32),
}

pub struct Player {
    pub frames: Frames,
    pub status: watch::Receiver<Playback>,
    control: mpsc::Sender<Control>,
}

impl Player {
    pub fn new(runtime: &tokio::runtime::Handle, bytes: Vec<u8>, poster: bool) -> Self {
        let (control, commands) = mpsc::channel(16);
        let (status, rx) = watch::channel(Playback {
            mode: VideoMode::Loading,
            ..Default::default()
        });
        let frames = Frames::default();
        let sink = frames.clone();
        runtime.spawn_blocking(move || {
            if play(bytes, sink, commands, &status, poster).is_err() {
                status.send_modify(|s| s.mode = VideoMode::Failed);
            }
        });
        Self {
            frames,
            status: rx,
            control,
        }
    }

    pub fn control(&self, command: Control) {
        let _ = self.control.try_send(command);
    }
}

fn input(src: AppSrc, bytes: Vec<u8>) {
    let bytes = Bytes::from(bytes);
    let size = bytes.len();
    src.set_size(size as i64);
    src.set_stream_type(AppStreamType::RandomAccess);
    let offset = Arc::new(AtomicUsize::new(0));
    let pos = offset.clone();
    src.set_callbacks(
        AppSrcCallbacks::builder()
            .seek_data(move |_, n| {
                if n > size as u64 {
                    return false;
                }
                pos.store(n as usize, Ordering::Relaxed);
                true
            })
            .need_data(move |src, len| {
                let start = offset.load(Ordering::Relaxed);
                if start >= size {
                    let _ = src.end_of_stream();
                    return;
                }
                let end = start.saturating_add(len as usize).min(size);
                offset.store(end, Ordering::Relaxed);
                let _ = src.push_buffer(gst::Buffer::from_slice(bytes.slice(start..end)));
            })
            .build(),
    );
}

fn stream(pipe: &gst::Pipeline, pad: &gst::Pad, frames: &Frames) -> Result<()> {
    let caps = pad.current_caps().ok_or(DEVICE)?;
    let info = caps.structure(0).ok_or(DEVICE)?;
    let (decoder, video) = match info.name().as_str() {
        "video/x-h264" => ("h264parse ! avdec_h264", true),
        "video/x-vp8" => ("vp8dec", true),
        "video/x-vp9" => ("vp9parse ! vp9dec", true),
        "audio/mpeg" if info.get::<i32>("mpegversion") == Ok(4) => ("aacparse ! avdec_aac", false),
        "audio/x-opus" => ("opusdec", false),
        _ => return Ok(()),
    };
    let name = if video { "movie" } else { "audio-output" };
    if pipe.by_name(name).is_some() {
        return Ok(());
    }
    let branch = if video {
        if ["width", "height"].iter().any(|key| {
            info.get::<i32>(*key)
                .is_ok_and(|n| !(1..=4096).contains(&n))
        }) {
            return Err(DEVICE);
        }
        let branch = bin(&format!("queue ! {decoder} ! {VIDEO_OUTPUT} sync=true"))?;
        branch.set_property("name", name);
        frames.sink(&branch, String::new(), None)?;
        pipe.add(&branch).map_err(|_| DEVICE)?;
        branch
    } else {
        add_output(pipe, "", |device| {
            let sink = audio_sink(device, false);
            format!("queue ! {decoder} ! audioconvert ! audioresample ! {sink}")
        })?
    };
    pad.link(&branch.static_pad("sink").ok_or(DEVICE)?)
        .map_err(|_| DEVICE)?;
    branch.sync_state_with_parent().map_err(|_| DEVICE)?;
    Ok(())
}

fn play(
    bytes: Vec<u8>,
    frames: Frames,
    mut commands: mpsc::Receiver<Control>,
    status: &watch::Sender<Playback>,
    poster: bool,
) -> Result<()> {
    use VideoMode::*;
    let demux = if bytes.get(4..8) == Some(b"ftyp") {
        "qtdemux"
    } else {
        "matroskademux"
    };
    let pipe = Pipeline::new(&format!(
        "appsrc name=input format=bytes ! {demux} name=file"
    ))?;
    let src = pipe
        .0
        .by_name("input")
        .and_then(|e| e.downcast::<AppSrc>().ok())
        .ok_or(DEVICE)?;
    input(src, bytes);
    let weak = pipe.0.downgrade();
    let live = frames.clone();
    let file = pipe.0.by_name("file").ok_or(DEVICE)?;
    file.connect_pad_added(move |_, pad| {
        if let Some(pipe) = weak.upgrade()
            && stream(&pipe, pad, &live).is_err()
        {
            gst::element_error!(pipe, gst::StreamError::Failed, ("Cannot decode track"));
        }
    });
    // The pipeline can reach PAUSED before the demuxer has added a single pad.
    let screen = Arc::new(OnceLock::new());
    let video = screen.clone();
    let weak = pipe.0.downgrade();
    file.connect_no_more_pads(move |_| {
        let _ = video.set(
            weak.upgrade()
                .and_then(|pipe| pipe.by_name("screen"))
                .and_then(|e| e.downcast::<AppSink>().ok()),
        );
    });
    let bus = pipe.0.bus().ok_or(DEVICE)?;
    if commands.is_closed() {
        return Ok(());
    }
    // Inspect tracks in PAUSED. An unsupported movie with a playable
    // soundtrack must never start audio behind a loading message.
    pipe.0.set_state(State::Paused).map_err(|_| DEVICE)?;
    let start = std::time::Instant::now();
    let mut progress = status.borrow().clone();
    let mut last_update: Option<std::time::Instant> = None;
    let seek = |seconds: f32| {
        pipe.0
            .seek_simple(
                gst::SeekFlags::FLUSH | gst::SeekFlags::ACCURATE,
                gst::ClockTime::from_mseconds((seconds * 1000.) as u64),
            )
            .map_err(|_| DEVICE)
    };
    while !commands.is_closed() {
        if progress.mode == Loading {
            if let Some(video) = screen.get()
                && let Some(first) = video
                    .as_ref()
                    .ok_or(DEVICE)?
                    .try_pull_preroll(gst::ClockTime::ZERO)
            {
                pipe.0.set_state(State::Playing).map_err(|_| DEVICE)?;
                progress.mode = Playing;
                if poster
                    && let Some(frame) = video_frame(&first)
                        .ok()
                        .and_then(|frame| crate::attachments::thumbnail(&frame, 480, 480))
                {
                    frames.put("poster".into(), frame);
                }
            } else if start.elapsed() > Duration::from_secs(8) {
                return Err(DEVICE);
            }
        } else if let Ok(command) = commands.try_recv() {
            match command {
                Control::Toggle => {
                    let pause = progress.mode == Playing;
                    if progress.mode == Finished {
                        seek(0.)?;
                        progress.position = 0.;
                    }
                    pipe.0
                        .set_state(if pause { State::Paused } else { State::Playing })
                        .map_err(|_| DEVICE)?;
                    progress.mode = if pause { Paused } else { Playing };
                }
                Control::Seek(seconds) if seconds.is_finite() && progress.duration > 0. => {
                    // A seek at the very end may produce no new frame.
                    let target = seconds.clamp(0., (progress.duration - 0.05).max(0.));
                    if progress.mode == Finished {
                        pipe.0.set_state(State::Paused).map_err(|_| DEVICE)?;
                        progress.mode = Paused;
                    }
                    seek(target)?;
                    progress.position = target;
                    last_update = Some(std::time::Instant::now());
                }
                Control::Seek(_) => {}
            }
        }
        if (progress.mode == Playing || (progress.mode == Paused && progress.duration == 0.))
            && last_update.is_none_or(|t| t.elapsed() >= Duration::from_millis(100))
        {
            last_update = Some(std::time::Instant::now());
            if progress.duration == 0.
                && let Some(time) = pipe.0.query_duration::<gst::ClockTime>()
            {
                progress.duration = time.mseconds() as f32 / 1000.;
            }
            if progress.mode == Playing
                && let Some(time) = pipe.0.query_position::<gst::ClockTime>()
            {
                progress.position = time.mseconds() as f32 / 1000.;
            }
        }
        if *status.borrow() != progress {
            status.send_replace(progress.clone());
        }
        let Some(msg) = bus.timed_pop(gst::ClockTime::from_mseconds(25)) else {
            continue;
        };
        match msg.view() {
            gst::MessageView::Error(_e) => {
                #[cfg(any(test, talk_media_test))]
                eprintln!("video {} {:?}", _e.error(), _e.debug());
                return Err(DEVICE);
            }
            gst::MessageView::Eos(_) => {
                if progress.mode == Loading {
                    return Err(DEVICE);
                }
                progress.mode = Finished;
                progress.position = progress.duration;
            }
            // appsink only delivers new_sample while playing. Paused seeks
            // produce a preroll instead, which the viewer must also display.
            gst::MessageView::AsyncDone(_) if progress.mode == Paused => {
                if let Some(sample) = screen
                    .get()
                    .and_then(Option::as_ref)
                    .and_then(|sink| sink.try_pull_preroll(gst::ClockTime::ZERO))
                {
                    let frame = video_frame(&sample).map_err(|_| DEVICE)?;
                    frames.put(String::new(), frame);
                }
            }
            gst::MessageView::Latency(_) => {
                let _ = pipe.0.recalculate_latency();
            }
            _ => {}
        }
    }
    Ok(())
}
