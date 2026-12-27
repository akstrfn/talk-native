//! Local device checks. Each worker owns just one device and stops when the
//! picker drops its receiver. A slow camera cannot block the microphone.
use super::*;
use tokio::sync::{Mutex, MutexGuard, watch};

#[derive(Default, Clone)]
pub struct Locks {
    pub camera: Arc<Mutex<()>>,
    pub mic: Arc<Mutex<()>>,
    pub speaker: Arc<Mutex<()>>,
}

impl Locks {
    // Drop partial acquisitions when a join is cancelled. A reopened picker
    // may already be previewing one of the other devices.
    pub(super) async fn acquire(
        &self,
        stopped: &mut watch::Receiver<bool>,
    ) -> Option<[MutexGuard<'_, ()>; 3]> {
        tokio::select! {
            biased;
            _ = stopped.changed() => None,
            guards = async { [self.camera.lock().await, self.mic.lock().await, self.speaker.lock().await] } => Some(guards),
        }
    }
}

#[derive(Clone)]
pub enum Reading {
    Starting,
    Video(Frame),
    Level(f32),
    Played,
    Failed,
}

pub type Monitor = watch::Receiver<Reading>;

#[derive(Clone, Default)]
pub struct Mirror(Arc<AtomicBool>);

impl Mirror {
    pub fn set(&self, enabled: bool) {
        self.0.store(enabled, Ordering::Relaxed);
    }

    // Slint's software renderer ignores scale transforms. Flip the private
    // preview buffer on the worker before sharing it with the UI.
    pub(super) fn apply(&self, frame: &mut Frame) {
        if self.0.load(Ordering::Relaxed) {
            let width = frame.width() as usize;
            for row in frame.make_mut_slice().chunks_exact_mut(width) {
                row.reverse();
            }
        }
    }
}

pub fn check(
    runtime: &tokio::runtime::Handle,
    lock: Arc<Mutex<()>>,
    device: String,
    run: impl FnOnce(&str, &watch::Sender<Reading>) -> Result<()> + Send + 'static,
) -> Monitor {
    let (tx, rx) = watch::channel(Reading::Starting);
    runtime.spawn_blocking(move || {
        let _guard = lock.blocking_lock();
        if !tx.is_closed() && run(&device, &tx).is_err() {
            tx.send_replace(Reading::Failed);
        }
    });
    rx
}

pub fn camera(mirror: Mirror) -> impl FnOnce(&str, &watch::Sender<Reading>) -> Result<()> {
    move |device, tx| {
        let pipe = Pipeline::new(&format!("{} ! {}", camera_source(), live_video()))?;
        set_input(pipe.0.upcast_ref(), true, device)?;
        monitor(pipe, "screen", tx, |sample| {
            let mut frame = video_frame(sample).map_err(|_| CAMERA)?;
            mirror.apply(&mut frame);
            Ok(Reading::Video(frame))
        })
    }
}

pub fn microphone(device: &str, tx: &watch::Sender<Reading>) -> Result<()> {
    let pipe = Pipeline::new(&format!(
        "{} ! {MIC_FILTERS} ! appsink name=meter sync=false async=false enable-last-sample=false max-buffers=1 drop=true",
        mic_source()
    ))?;
    set_input(pipe.0.upcast_ref(), false, device)?;
    monitor(pipe, "meter", tx, |sample| {
        let data = sample
            .buffer()
            .ok_or(MIC)?
            .map_readable()
            .map_err(|_| MIC)?;
        level(&data).map(Reading::Level)
    })
}

// A silent buffer means the stream is open. Missing samples do not.
pub(super) fn level(bytes: &[u8]) -> Result<f32> {
    let peak = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&pair| i16::from_le_bytes(pair).unsigned_abs())
        .max()
        .ok_or(MIC)?;
    let db = 20.0 * (f32::from(peak) / 32768.0).log10();
    Ok((1.0 + db / 54.0).clamp(0.0, 1.0))
}

fn monitor(
    pipe: Pipeline,
    name: &str,
    tx: &watch::Sender<Reading>,
    read: impl Fn(&gst::Sample) -> Result<Reading>,
) -> Result<()> {
    let sink = pipe
        .0
        .by_name(name)
        .and_then(|e| e.downcast::<AppSink>().ok())
        .ok_or(DEVICE)?;
    if tx.is_closed() {
        return Ok(());
    }
    // Wait for actual samples in short, cancellable steps, not for preroll.
    pipe.0.set_state(State::Playing).map_err(|_| DEVICE)?;
    let mut last = std::time::Instant::now();
    #[cfg(target_os = "android")]
    let mut rotate = rotation_updates();
    while !tx.is_closed() {
        #[cfg(target_os = "android")]
        rotate(&pipe.0)?;
        pipe.check()?;
        if let Some(sample) = sink.try_pull_sample(gst::ClockTime::from_mseconds(40)) {
            tx.send_replace(read(&sample)?);
            last = std::time::Instant::now();
        } else if sink.is_eos() || last.elapsed() > Duration::from_secs(5) {
            return Err(DEVICE);
        }
    }
    Ok(())
}

pub fn tone(device: &str, tx: &watch::Sender<Reading>) -> Result<()> {
    #[cfg(target_os = "android")]
    let route = crate::android::audio::Route::open(device).ok_or(OUTPUT)?;
    let pipe = Pipeline::new(
        "audiotestsrc freq=523 volume=0.07 num-buffers=20 samplesperbuffer=960 ! audio/x-raw,rate=48000 ! audioconvert ! audioresample name=tone",
    )?;
    if tx.is_closed() {
        return Ok(());
    }
    let output = speaker(&pipe.0, device)?;
    pipe.0
        .by_name("tone")
        .ok_or(OUTPUT)?
        .link(&output)
        .map_err(|_| OUTPUT)?;
    let bus = pipe.0.bus().ok_or(OUTPUT)?;
    if tx.is_closed() {
        return Ok(());
    }
    #[cfg(target_os = "android")]
    {
        let requested = std::time::Instant::now();
        while !route.ready() {
            if tx.is_closed() {
                return Ok(());
            }
            if requested.elapsed() >= Duration::from_secs(30) {
                return Err(OUTPUT);
            }
            std::thread::sleep(Duration::from_millis(40));
        }
    }
    // Consume this bus here only. A short tone can already have reached EOS
    // by the time the pipeline finishes starting.
    pipe.0.set_state(State::Playing).map_err(|_| OUTPUT)?;
    let started = std::time::Instant::now();
    while !tx.is_closed() && started.elapsed() < Duration::from_secs(3) {
        #[cfg(target_os = "android")]
        if !route.ready() {
            return Err(OUTPUT);
        }
        if let Some(message) = bus.timed_pop(gst::ClockTime::from_mseconds(40)) {
            match message.view() {
                gst::MessageView::Eos(_) => {
                    tx.send_replace(Reading::Played);
                    return Ok(());
                }
                gst::MessageView::Error(_) => return Err(OUTPUT),
                _ => {}
            }
        }
    }
    Err(OUTPUT)
}

#[test]
fn meter_distinguishes_silence_from_missing_samples() {
    assert!(level(&[]).is_err());
    assert_eq!(level(&[0; 8]), Ok(0.0));
    assert_eq!(level(&[0, 0, 0, 128]), Ok(1.0));
    assert!((0.3..0.8).contains(&level(&1000_i16.to_le_bytes()).unwrap()));
}

#[tokio::test]
async fn cancelled_join_releases_camera_while_another_mic_is_previewing() {
    let locks = Locks::default();
    let _mic = locks.mic.lock().await;
    let (stop, mut stopped) = watch::channel(false);
    let cancel = async {
        assert!(locks.camera.try_lock().is_err());
        stop.send_replace(true);
    };
    let (guards, ()) = tokio::join!(biased; locks.acquire(&mut stopped), cancel);
    assert!(guards.is_none());
    assert!(locks.camera.try_lock().is_ok());
}
