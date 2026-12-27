//! Slint desktop host for Nextcloud Talk.
//!
//! Wires the real Slint 1.19 design (`desktop.slint` and `NativeTray.slint`)
//! through the generated Rust bindings and exposes the host surface: shared
//! notice/zoom setup, transactional profiles, chat and desktop services.

mod generated {
    pub mod desktop {
        include!(concat!(env!("OUT_DIR"), "/desktop.rs"));
    }

    #[cfg(not(target_os = "android"))]
    pub mod tray {
        include!(concat!(env!("OUT_DIR"), "/native_tray.rs"));
    }
}

pub use generated::desktop::{
    CallMetric, CallView, Channel, Choice, ComposerMenu, Date, Desktop, Detail, EmojiChoice,
    ListState, PanelView, Playback, Post, Preferences, RoomScope, RoomView, SavedAccount,
    SharedTab, SoundTest, Tile, Time, VideoMode, VoiceMode,
};
#[cfg(not(target_os = "android"))]
pub use generated::tray::NativeTray;

// Keep the typed protocol and UI-independent state crates reachable from the
// host crate for presenter and profile wiring.
pub use talk_api;
pub use talk_core;

pub mod accounts;
#[cfg(target_os = "android")]
mod android;
pub mod attachments;
pub mod chat;
#[cfg(windows)]
mod win;
pub use talk_core::driver;
pub mod host;
pub mod launch;
#[cfg(target_os = "linux")]
pub mod linux;
mod logging;
#[cfg(native_media)]
mod media;
pub mod models;
mod navigation;
pub mod profile;
pub mod viewport;
mod zoom;

#[cfg(target_os = "android")]
#[unsafe(no_mangle)]
fn android_main(app: slint::android::AndroidApp) {
    let _activity = android::Activity::enter(app.clone());
    #[cfg(talk_media_test)]
    {
        let suite = std::thread::spawn(media::tests::android_suite);
        while !suite.is_finished() {
            app.poll_events(Some(std::time::Duration::from_millis(50)), |_| {});
        }
        suite.join().unwrap();
    }
    #[cfg(not(talk_media_test))]
    if slint::android::init_with_event_listener(app, android::lifecycle).is_err() {
        eprintln!("Talk could not initialize the Android display.");
        return;
    }
    #[cfg(not(talk_media_test))]
    if host::run_desktop(launch::LaunchMode::Saved, chat::make_chat).is_err() {
        eprintln!("Talk could not complete its Android session.");
    }
}
