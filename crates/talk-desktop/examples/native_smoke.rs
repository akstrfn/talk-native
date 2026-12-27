//! Run only under scripts/test-native.sh, never on a personal desktop.

// Cargo also builds examples during cross-platform workspace tests.
#[cfg(not(target_os = "linux"))]
fn main() -> std::process::ExitCode {
    eprintln!("This example requires the private Linux Wayland compositor and session bus.");
    std::process::ExitCode::FAILURE
}

#[cfg(target_os = "linux")]
fn main() {
    use slint::{
        ComponentHandle, Timer, TimerMode, platform::WindowEvent, winit_030::WinitWindowAccessor,
    };
    use std::{env, fs, path::PathBuf, time::Duration};
    use talk_desktop::{Preferences, chat, host, launch::LaunchMode};

    let root = PathBuf::from(env::var_os("TALK_TEST_ROOT").unwrap());
    assert!(
        root.starts_with("/tmp")
            && root
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("talk-private-bus.")
    );
    for (key, suffix) in [
        ("XDG_RUNTIME_DIR", "run"),
        ("HOME", "home"),
        ("XDG_CONFIG_HOME", "config"),
    ] {
        assert_eq!(PathBuf::from(env::var_os(key).unwrap()), root.join(suffix));
    }
    assert_eq!(env::var("WAYLAND_DISPLAY").unwrap(), "talk-test");
    assert!(root.join("run/talk-test").exists() && !root.join("config/Nextcloud").exists());
    assert_eq!(
        env::var("DBUS_SESSION_BUS_ADDRESS")
            .unwrap()
            .split(',')
            .next()
            .unwrap(),
        format!("unix:path={}/run/bus", root.display())
    );
    let timer = Timer::default();
    host::run_desktop(LaunchMode::Saved, |ui, runtime, notice, browser| {
        let chat = chat::make_chat(ui, runtime, notice, browser);
        let window = ui.as_weak();
        let mut stage = 0;
        timer.start(TimerMode::Repeated, Duration::from_millis(40), move || {
            let ui = window.unwrap();
            let prefs = ui.global::<Preferences>();
            match stage {
                0 if prefs.get_open() && prefs.get_tray_available() => {
                    // The tray can register before Wayland gives us keyboard focus.
                    // A copy made then never becomes the clipboard selection.
                    if ui.window().with_winit_window(|w| w.has_focus()) != Some(true) {
                        return;
                    }
                    let image = ui.window().take_snapshot().unwrap();
                    assert!(image.width() > 400 && image.height() > 300);
                    assert!(image.as_bytes().windows(2).any(|p| p[0] != p[1]));
                    prefs.set_open(false);
                    ui.set_unread_total(7);
                    prefs.invoke_set_monochrome(true);
                    ui.invoke_copy_text("Talk synthetic ✓".into());
                    assert!(ui.get_clipboard_source_idle());
                    fs::write(root.join("copy"), []).unwrap();
                    stage = 1;
                }
                1 if root.join("verified").exists() => {
                    prefs.set_close_to_tray(true);
                    ui.window().dispatch_event(WindowEvent::CloseRequested);
                    assert!(!ui.window().is_visible());
                    fs::write(root.join("hidden"), []).unwrap();
                    stage = 2;
                }
                2 if !prefs.get_tray_available() && ui.window().is_visible() => {
                    fs::write(root.join("revealed"), []).unwrap();
                    ui.invoke_quit_app();
                    stage = 3;
                }
                _ => {}
            }
        });
        chat
    })
    .unwrap();
    println!("native-smoke: shutdown complete");
}
