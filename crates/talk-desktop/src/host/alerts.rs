//! Message sounds and native notifications. The chat coordinator has
//! already applied account, room, visibility and preview rules.
use crate::Desktop;
use tokio::{runtime::Handle, sync::oneshot};

#[cfg(target_os = "android")]
use crate::android as platform;
#[cfg(windows)]
use crate::win as platform;

// A call can silence a queued chime without cancelling its popup. Dropping
// the sender also stops playback on the next message or on window teardown.
pub(super) fn install_sound(ui: &Desktop, runtime: Handle) {
    #[cfg(target_os = "linux")]
    use crate::linux::services::message;
    #[cfg(not(target_os = "linux"))]
    use crate::media::voice::message;

    let mut playing = None;
    ui.on_message_tone(move |play| {
        playing.take();
        if play {
            let (stop, cancelled) = oneshot::channel::<()>();
            playing = Some(stop);
            runtime.spawn(async move {
                tokio::select! {
                    biased;
                    _ = cancelled => (),
                    result = tokio::time::timeout(std::time::Duration::from_secs(4), message()) => {
                        if !matches!(result, Ok(Ok(()))) {
                            crate::logging::event("message sound failed");
                        }
                    }
                }
            });
        }
    });
}

#[cfg(not(target_os = "linux"))]
pub(super) fn install(ui: &Desktop, runtime: Handle) {
    // Serialize posts so a pending notification cannot overtake login cleanup.
    let (sender, mut changes) = tokio::sync::watch::channel(None);
    let cancel = sender.clone();
    ui.on_cancel_alerts(move || {
        cancel.send_replace(None);
    });
    ui.on_alert(move |title, body, show| {
        let clean = |text: slint::SharedString| {
            text.chars()
                .filter(|ch| !ch.is_control())
                .take(300)
                .collect::<String>()
        };
        sender.send_replace(Some((clean(title), clean(body), show)));
    });
    runtime.spawn(async move {
        while changes.changed().await.is_ok() {
            let event = changes.borrow_and_update().clone();
            let check = changes.clone();
            let _ = tokio::task::spawn_blocking(move || {
                if !matches!(check.has_changed(), Ok(false)) {
                    return;
                }
                match event {
                    Some((title, body, true)) => platform::notify(&title, &body),
                    _ => platform::notify("", ""),
                }
            })
            .await;
        }
    });
}
