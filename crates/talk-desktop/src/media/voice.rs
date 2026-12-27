//! Bounded mono PCM recording and playback on the same devices as calls.
//! The caller owns cancellation. GStreamer teardown stays on the worker.
use super::*;
use bytes::Bytes;
use std::io;
use tokio::sync::oneshot::{self, error::TryRecvError};

const PCM: &str = "audio/x-raw,format=S16LE,channels=1,rate=16000,layout=interleaved";
const TICK: gst::ClockTime = gst::ClockTime::from_mseconds(40);

pub(crate) async fn record(
    stop: oneshot::Receiver<()>,
    bytes: Vec<u8>,
    limit: usize,
) -> io::Result<Vec<u8>> {
    tokio::task::spawn_blocking(move || record_pcm(stop, bytes, limit))
        .await
        .map_err(io::Error::other)?
        .map_err(io::Error::other)
}

fn record_pcm(
    mut stop: oneshot::Receiver<()>,
    mut bytes: Vec<u8>,
    limit: usize,
) -> Result<Vec<u8>> {
    if stop.try_recv() != Err(TryRecvError::Empty) {
        return Err(MIC);
    }
    let pipe = Pipeline::new(&format!(
        "{} ! audioconvert ! audioresample ! {PCM} ! appsink name=recording max-buffers=8 sync=false",
        mic_source()
    ))?;
    set_input(pipe.0.upcast_ref(), false, "")?;
    let source = pipe
        .0
        .by_name("recording")
        .and_then(|e| e.downcast::<AppSink>().ok())
        .ok_or(MIC)?;
    pipe.start_while(|| stop.try_recv() == Err(TryRecvError::Empty))?;
    let start = std::time::Instant::now();
    while bytes.len() < limit && start.elapsed() < Duration::from_secs(120) {
        match stop.try_recv() {
            Ok(()) => break,
            Err(TryRecvError::Closed) => return Err(MIC),
            Err(TryRecvError::Empty) => (),
        }
        if let Some(sample) = source.try_pull_sample(TICK) {
            let data = sample
                .buffer()
                .ok_or(MIC)?
                .map_readable()
                .map_err(|_| MIC)?;
            bytes.extend_from_slice(&data[..data.len().min(limit - bytes.len())]);
        } else {
            pipe.check()?;
            if source.is_eos() {
                return Err(MIC);
            }
        }
    }
    Ok(bytes)
}

pub(crate) async fn play(samples: Bytes) -> io::Result<()> {
    play_mono(samples, 16000).await
}

#[cfg(not(target_os = "linux"))]
pub(crate) async fn message() -> io::Result<()> {
    // The bundled alert is a 44.1 kHz PCM16 mono WAV with a 44-byte header.
    const ALERT: &[u8] = include_bytes!("../../../../resources/sounds/message.wav");
    play_mono(Bytes::from_static(&ALERT[44..]), 44100).await
}

async fn play_mono(samples: Bytes, rate: usize) -> io::Result<()> {
    let (guard, cancelled) = oneshot::channel::<()>();
    let result = tokio::task::spawn_blocking(move || play_pcm(samples, rate, cancelled)).await;
    drop(guard);
    result.map_err(io::Error::other)?.map_err(io::Error::other)
}

fn play_pcm(samples: Bytes, rate: usize, mut cancelled: oneshot::Receiver<()>) -> Result<()> {
    if cancelled.try_recv() != Err(TryRecvError::Empty) {
        return Ok(());
    }
    let pipe = Pipeline::new(&format!(
        "appsrc name=pcm format=time caps=audio/x-raw,format=S16LE,channels=1,layout=interleaved,rate={rate} ! audioconvert ! audioresample ! {}",
        audio_sink("", false)
    ))?;
    let src = pipe
        .0
        .by_name("pcm")
        .and_then(|e| e.downcast::<gst_app::AppSrc>().ok())
        .ok_or(OUTPUT)?;
    let bus = pipe.0.bus().ok_or(OUTPUT)?;
    pipe.0.set_state(State::Playing).map_err(|_| OUTPUT)?;
    // Feed short timestamped chunks so stopping the review is immediate.
    for (i, chunk) in samples.chunks(rate / 5).enumerate() {
        if cancelled.try_recv() != Err(TryRecvError::Empty) {
            return Ok(());
        }
        let mut buffer = gst::Buffer::from_slice(samples.slice_ref(chunk));
        buffer
            .get_mut()
            .unwrap()
            .set_pts(gst::ClockTime::from_mseconds(i as u64 * 100));
        src.push_buffer(buffer).map_err(|_| OUTPUT)?;
    }
    src.end_of_stream().map_err(|_| OUTPUT)?;
    loop {
        if cancelled.try_recv() != Err(TryRecvError::Empty) {
            return Ok(());
        }
        if let Some(message) = bus.timed_pop(TICK) {
            match message.view() {
                gst::MessageView::Error(_) => return Err(OUTPUT),
                gst::MessageView::Eos(_) => return Ok(()),
                _ => (),
            }
        }
    }
}

#[cfg(any(test, talk_media_test))]
#[cfg_attr(test, tokio::test)]
pub(super) async fn record_and_review_generated_samples() {
    let (_stop, rx) = oneshot::channel();
    let data = Bytes::from(record(rx, vec![0; 44], 44 + 9600).await.unwrap());
    assert_eq!(&data[..44], &[0; 44]);
    let samples = data.slice(44..);
    assert_eq!(samples.len(), 9600);
    assert!(samples.iter().any(|b| *b != 0));
    play(samples).await.unwrap();
}
