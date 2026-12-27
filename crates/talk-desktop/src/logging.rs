//! Saved-session diagnostics. Only fixed labels, numeric counters and timings
//! may cross this boundary. Never enqueue user data or formatted errors.
use std::io::Write;
use std::sync::{Mutex, mpsc::SyncSender};

use chrono::{DateTime, Utc};
use talk_core::driver::DriverEvent;
use talk_core::session::{Failure, RequestKind};

#[cfg(any(target_os = "linux", windows, target_os = "android"))]
mod file;
#[cfg(all(test, target_os = "linux"))]
pub(crate) mod tests;

type Entry = (DateTime<Utc>, String);
static QUEUE: Mutex<Option<SyncSender<Entry>>> = Mutex::new(None);

// Set at compile time for a private Linux build. The saved-session and
// TALK_LOG gates still apply, as do the writer's directory and file checks.
#[cfg(any(target_os = "linux", windows, target_os = "android"))]
fn detail_build() -> bool {
    cfg!(target_os = "linux") && option_env!("TALK_BUILD_DIAGNOSTICS") == Some("1")
}

pub(crate) fn detailed() -> bool {
    #[cfg(target_os = "linux")]
    {
        detail_build() && file::ACTIVE.load(std::sync::atomic::Ordering::Relaxed)
    }
    #[cfg(not(target_os = "linux"))]
    false
}

pub(crate) fn revision() -> &'static str {
    option_env!("TALK_BUILD_REVISION")
        .filter(|s| s.len() == 12 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .unwrap_or("local")
}

pub(crate) fn location() -> &'static str {
    #[cfg(any(target_os = "linux", windows, target_os = "android"))]
    if file::ACTIVE.load(std::sync::atomic::Ordering::Relaxed) {
        #[cfg(target_os = "linux")]
        return if detail_build() {
            "detailed · $XDG_STATE_HOME/nextcloud-talk-slint/desktop.log"
        } else {
            "$XDG_STATE_HOME/nextcloud-talk-slint/desktop.log"
        };
        #[cfg(target_os = "android")]
        return "app-private talk/logs/desktop.log";
        #[cfg(windows)]
        return "%LOCALAPPDATA%/NextcloudTalkNative/logs/desktop.log";
    }
    "off"
}

fn write(message: impl FnOnce() -> Option<String>) -> bool {
    if let Ok(slot) = QUEUE.try_lock()
        && let Some(queue) = slot.as_ref()
        && let Some(message) = message()
    {
        // A slow disk must never stall the event loop.
        return queue.try_send((Utc::now(), message)).is_ok();
    }
    false
}

pub(crate) fn mark_issue() -> bool {
    detailed() && write(|| Some("issue marked".into()))
}

pub(crate) fn event(label: &'static str) {
    write(|| Some(label.into()));
}

#[cfg(native_media)]
pub(crate) fn call_quality(q: crate::media::Snapshot) {
    write(|| Some(quality_line("quality", q)));
}

#[cfg(native_media)]
fn value(n: Option<impl ToString>) -> String {
    n.map_or_else(|| "-".into(), |n| n.to_string())
}

#[cfg(native_media)]
fn quality_line(kind: &'static str, q: crate::media::Snapshot) -> String {
    let mut line = format!(
        "call {kind} mic_overruns={} rtt_ms={} tx_audio_loss_permille={} tx_video_loss_permille={} rx_audio_loss_permille={} rx_video_loss_permille={}",
        value(q.mic_overruns),
        value(q.rtt_ms),
        value(q.sent.audio),
        value(q.sent.video),
        value(q.received.audio),
        value(q.received.video)
    );
    if let Some((w, h, target)) = q.camera {
        line.push_str(&format!(" camera={w}x{h} target_kbps={target}"));
    }
    if let Some((w, h, fps)) = q.incoming {
        line.push_str(&format!(" received={w}x{h} fps={fps}"));
    }
    line
}

#[cfg(native_media)]
pub(crate) fn call_sample(
    q: crate::media::Snapshot,
    detail: crate::media::CallDetail,
    control_interval: Option<std::time::Duration>,
) {
    write(|| {
        use std::fmt::Write;
        let mut line = quality_line("sample", q);
        let _ = write!(
            line,
            " tx_audio_overruns={} rx_mix_drops={}",
            detail.tx_audio_overruns, detail.rx_mix_drops
        );
        let _ = write!(
            line,
            " control_interval_ms={} stats_request_age_ms={} opus_fec_loss_pct={} audio_feedback_age_ms={} video_feedback_age_ms={}",
            value(control_interval.map(|d| d.as_millis())),
            value(detail.stats_request_age_ms),
            detail.opus_fec_percent,
            value(detail.audio_feedback_age_ms),
            value(detail.video_feedback_age_ms)
        );
        if let Some(p) = detail.mic {
            let _ = write!(
                line,
                " mic=on echo={} gain={} noise={}",
                p.echo, p.gain, p.noise
            );
        } else {
            line.push_str(" mic=off");
        }
        for (name, track) in [
            ("tx_audio", detail.tx_audio),
            ("tx_video", detail.tx_video),
            ("rx_audio", detail.rx_audio),
            ("rx_video", detail.rx_video),
        ] {
            let _ = write!(
                line,
                " {name}_kbps={} {name}_jitter_ms={}",
                value(track.kbps),
                value(track.jitter_ms)
            );
        }
        Some(line)
    });
}

#[cfg(native_media)]
pub(crate) fn call_ui_gap(gap: std::time::Duration) {
    write(|| Some(format!("call ui_gap_ms={}", gap.as_millis())));
}

#[cfg(native_media)]
pub(crate) fn call_delay(stage: &'static str, delay: std::time::Duration) {
    if delay >= std::time::Duration::from_millis(250) {
        write(|| {
            Some(format!(
                "call delay stage={stage} elapsed_ms={}",
                delay.as_millis()
            ))
        });
    }
}

pub(crate) fn driver(event: &DriverEvent) {
    write(|| outcome(event));
}

pub(crate) fn reading_view(view: talk_core::sync::ReadingView) {
    if view == Default::default() {
        // The presenter also uses an empty view to explicitly suspend reads.
        return event("read view inactive");
    }
    write(|| {
        Some(format!(
            "read view window={} focused={} chat={} bottom={} modal={} settings={} context={}",
            view.window_visible,
            view.focused,
            view.chat_visible,
            view.at_bottom,
            view.modal,
            view.preferences,
            view.context
        ))
    });
}

pub(crate) fn read_scheduled(delay: std::time::Duration) {
    write(|| Some(format!("read timer delay_ms={}", delay.as_millis())));
}

fn outcome(event: &DriverEvent) -> Option<String> {
    use DriverEvent::*;
    let (label, error) = match event {
        AuthenticationLost { .. } => return Some("authentication lost".into()),
        Ready { result, .. } => ("client", result.as_ref().err()),
        Capabilities { result, .. } => ("capabilities", result.as_ref().err()),
        Setting { result, .. } => ("settings", result.as_ref().err()),
        Preloaded { result: Err(e), .. } => ("preload", Some(e)),
        ReadMarker { handle, result } if detailed() => {
            use talk_core::sync::MarkerKind;
            let label = match handle.kind() {
                MarkerKind::AutoRead => "read-marker auto",
                MarkerKind::ManualRead => "read-marker manual",
                MarkerKind::ManualUnread => "unread-marker manual",
            };
            (label, result.as_ref().err())
        }
        ReadMarker { result: Err(e), .. } => ("read-marker", Some(e)),
        Delivery(d) => {
            let label = match d.handle.kind {
                RequestKind::Rooms if d.result.is_ok() => return None,
                RequestKind::Poll if d.result.is_ok() => return None,
                RequestKind::Rooms => "rooms",
                RequestKind::Poll => "poll",
                RequestKind::History => "history",
                RequestKind::Older => "older",
                RequestKind::Send => "send",
            };
            (label, d.result.as_ref().err())
        }
        _ => return None,
    };
    Some(match error {
        None => format!("{label} ok"),
        Some(Failure::Api(e)) => {
            let mut line = format!("{label} {}", e.category);
            if let Some(code) = e.http_status {
                line.push_str(&format!(" http={code}"));
            }
            if let Some(code) = e.ocs_status {
                line.push_str(&format!(" ocs={code}"));
            }
            line
        }
        Some(Failure::Http(code)) => format!("{label} http={code}"),
        Some(Failure::Category(category)) => format!("{label} {category}"),
    })
}

// Slint's log feature redirects its stderr diagnostics through this target.
// Also allow fixed Wayland worker warnings on stderr. Only the known layout
// warning is persisted. Never forward general dependency logs.
struct SlintLog;

impl log::Log for SlintLog {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        metadata.target() == "i_slint_core::debug_log"
            || (metadata.target() == "talk_desktop::linux::file_drop"
                && metadata.level() == log::Level::Warn)
    }

    fn log(&self, record: &log::Record<'_>) {
        if self.enabled(record.metadata()) {
            let message = record.args().to_string();
            let _ = writeln!(std::io::stderr(), "{message}");
            if message == "Slint: long callback/instantiation chain detected" {
                event("slint long callback/instantiation chain");
            }
        }
    }

    fn flush(&self) {}
}

pub(crate) fn run(
    mode: crate::launch::LaunchMode,
    desktop: impl FnOnce() -> Result<(), crate::host::HostError>,
) -> Result<(), crate::host::HostError> {
    if log::set_logger(&SlintLog).is_ok() {
        log::set_max_level(log::LevelFilter::Debug);
    }
    #[cfg(any(target_os = "linux", windows, target_os = "android"))]
    let worker = file::start(mode);
    #[cfg(not(any(target_os = "linux", windows, target_os = "android")))]
    let _ = mode;
    let result = desktop();
    #[cfg(any(target_os = "linux", windows, target_os = "android"))]
    if let Some(worker) = worker {
        event(if result.is_ok() {
            "stop"
        } else {
            "desktop failed"
        });
        // Disconnect even if the queue is full. A stalled disk must not
        // prevent the process from exiting or reporting a startup error.
        QUEUE.lock().unwrap().take();
        let _ = worker.recv_timeout(std::time::Duration::from_millis(250));
    }
    result
}

#[test]
fn log_filter_limits_worker_warnings_to_the_drop_module() {
    use log::{Level, Log, Metadata};
    let enabled =
        |target, level| SlintLog.enabled(&Metadata::builder().target(target).level(level).build());
    assert!(enabled("talk_desktop::linux::file_drop", Level::Warn));
    assert!(!enabled("talk_desktop::linux::file_drop", Level::Debug));
    assert!(!enabled("reqwest::connect", Level::Warn));
}

#[test]
fn send_failure_omits_request_identity() {
    use talk_core::driver::Delivery;
    use talk_core::session::{RequestHandle, RequestId, SelectionId};
    let event = DriverEvent::Delivery(Delivery {
        handle: RequestHandle {
            generation: 123,
            request: RequestId(456),
            selection: Some(SelectionId(789)),
            room: Some("private room".into()),
            kind: RequestKind::Send,
        },
        result: Err(Failure::Http(403)),
    });
    assert_eq!(outcome(&event).as_deref(), Some("send http=403"));
}
