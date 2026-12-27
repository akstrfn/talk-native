//! Linux startup without a desktop session, profile or keyring.
#![cfg(target_os = "linux")]

#[path = "common/root.rs"]
mod root;

use root::TempRoot;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::time::Duration;
use tokio::process::Command;

async fn launch(state: &TempRoot, args: &[&str], logging: bool, code: i32) -> String {
    let mut app = Command::new(env!("CARGO_BIN_EXE_nextcloud-talk-native"));
    // Keep direct Cargo invocations isolated too. No display or bus can open.
    let bus = format!("unix:path={}/no-bus", state.path().display());
    app.env_clear()
        .env("DBUS_SESSION_BUS_ADDRESS", &bus)
        .env("DBUS_SYSTEM_BUS_ADDRESS", &bus)
        .env("NO_AT_BRIDGE", "1")
        .env("TMPDIR", state.path())
        .env("XDG_RUNTIME_DIR", state.path())
        .env("XDG_STATE_HOME", state.path().join("state"))
        .args(args)
        .kill_on_drop(true);
    if args == ["--session-only"] {
        app.env("HOME", state.path());
    }
    if !logging {
        app.env("TALK_LOG", "off");
    }
    let output = tokio::time::timeout(Duration::from_secs(3), app.output())
        .await
        .expect("desktop launch hung")
        .unwrap();
    assert_eq!(output.status.code(), Some(code), "{output:?}");
    String::from_utf8(output.stderr).unwrap()
}

#[tokio::test]
async fn usage_and_temporary_launches_leave_no_state() {
    let state = TempRoot::new("cli");
    assert!(
        launch(&state, &["--help"], true, 0)
            .await
            .contains("--session-only")
    );
    for args in [
        &[""][..],
        &["--unknown"],
        &["--saved", "--session-only"],
        &["--autostart", "extra"],
        &["--session-only", "unexpected"],
    ] {
        assert!(launch(&state, args, true, 2).await.starts_with("Usage:"));
    }
    // With no display the temporary session fails before opening a window.
    let error = launch(&state, &["--session-only"], true, 1).await;
    assert!(error.contains("desktop platform unavailable"));
    launch(&state, &[], false, 1).await;
    assert!(!state.path().join("state").exists());
}

#[tokio::test]
async fn saved_launches_rotate_private_logs_and_reject_unsafe_destinations() {
    let state = TempRoot::new("startup");
    let dir = state.path().join("state/nextcloud-talk-slint");
    let log = dir.join("desktop.log");
    // No HOME or XDG_CONFIG_HOME. Startup must fail before profile access.
    let failure = "Talk Native desktop failed: invalid desktop configuration.";
    assert_eq!(launch(&state, &[], true, 1).await.trim(), failure);
    for (path, mode) in [(&dir, 0o700), (&log, 0o600)] {
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, mode);
    }
    let text = fs::read_to_string(&log).unwrap();
    assert!(text.contains("start revision=") && text.contains("autostart=false"));
    let detailed = option_env!("TALK_BUILD_DIAGNOSTICS") == Some("1");
    assert_eq!(text.contains(" diagnostics=detailed"), detailed);
    assert!(text.ends_with("desktop failed\n"));

    let limit = if detailed {
        4 * 1024 * 1024
    } else {
        512 * 1024
    };
    fs::File::options()
        .write(true)
        .open(&log)
        .unwrap()
        .set_len(limit)
        .unwrap();
    assert_eq!(
        launch(&state, &["--autostart"], true, 1).await.trim(),
        failure
    );
    assert_eq!(dir.join("desktop.log.1").metadata().unwrap().len(), limit);
    let text = fs::read_to_string(&log).unwrap();
    assert!(text.contains("autostart=true"));
    assert_eq!(text.contains(" diagnostics=detailed"), detailed);
    launch(&state, &["--saved"], false, 1).await;
    assert_eq!(fs::read_to_string(&log).unwrap(), text);

    let original = dir.join("original");
    fs::rename(&log, &original).unwrap();
    symlink(&original, &log).unwrap();
    assert_eq!(launch(&state, &["--saved"], true, 1).await.trim(), failure);
    assert_eq!(fs::read_to_string(original).unwrap(), text);

    fs::remove_file(&log).unwrap();
    use rustix::fs::{CWD, Mode, mkfifoat};
    mkfifoat(CWD, &log, Mode::RUSR | Mode::WUSR).unwrap();
    assert_eq!(launch(&state, &["--saved"], true, 1).await.trim(), failure);
}

#[test]
fn native_media_plugins_load_without_opening_devices() {
    use gst::prelude::*;
    gst::init().unwrap();
    let verify = |name: &str, feature: Option<gst::PluginFeature>| {
        let plugin = feature
            .and_then(|f| f.load().ok())
            .and_then(|f| f.plugin())
            .unwrap_or_else(|| panic!("Missing GStreamer feature: {name}"));
        if option_env!("TALK_GST_STATIC").is_some() {
            assert!(
                plugin.filename().is_none(),
                "{name} came from a shared plugin"
            );
        }
    };
    let provider = "v4l2deviceprovider";
    verify(
        provider,
        gst::DeviceProviderFactory::find(provider).map(|p| p.upcast()),
    );
    for name in include_str!("../media-elements.txt")
        .lines()
        .flat_map(|line| line.split_whitespace().skip(1))
    {
        verify(name, gst::ElementFactory::find(name).map(|f| f.upcast()));
    }
}

// The accounts integration binary initializes a process-wide event loop.
// Here all other tests either launch a subprocess or only inspect plugins.
#[test]
fn unavailable_event_loop_stops_before_reading_credentials() {
    use slint::ComponentHandle;
    use std::{cell::Cell, rc::Rc, sync::mpsc};
    use talk_desktop::accounts::{AccountsCoordinator, ProfileSource};
    use talk_desktop::host::NativeNotice;
    use talk_desktop::profile::{
        CredentialBackend, CredentialError, CredentialWrite, DesktopProfile, SavedAccount,
        SettingsStore,
    };
    use talk_desktop::{Desktop, Preferences};

    struct Probe {
        read: bool,
        stopped: mpsc::Sender<bool>,
    }
    impl CredentialBackend for Probe {
        fn persistent(&self) -> bool {
            true
        }
        fn read(&mut self, _: &str) -> Result<String, CredentialError> {
            self.read = true;
            Err(CredentialError::Unavailable)
        }
        fn write(&mut self, _: &str, _: &str, _: CredentialWrite) -> Result<(), CredentialError> {
            unreachable!()
        }
        fn erase(&mut self, _: &str) -> Result<(), CredentialError> {
            unreachable!()
        }
    }
    impl Drop for Probe {
        fn drop(&mut self) {
            let _ = self.stopped.send(self.read);
        }
    }

    i_slint_backend_testing::init_no_event_loop();
    assert!(slint::spawn_local(async {}).is_err());
    let root = TempRoot::new("no-loop");
    let store = SettingsStore::new(root.path().join("profile.conf"));
    let mut profile = DesktopProfile::default();
    profile.accounts.push(SavedAccount {
        id: "probe".into(),
        server_url: "http://127.0.0.1:9".into(),
        login_name: "probe".into(),
        display_name: "Probe".into(),
        user_id: "probe".into(),
        ..Default::default()
    });
    profile.app.last_active_account_id = "probe".into();
    store
        .save(&DesktopProfile::default(), &profile, None)
        .unwrap();

    let (tx, rx) = mpsc::channel();
    let source = ProfileSource::saved(store, move || {
        Box::new(Probe {
            read: false,
            stopped: tx,
        })
    });
    let ui = Desktop::new().unwrap();
    ui.set_native_host(true);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let published = Rc::new(Cell::new(0));
    let count = published.clone();
    let accounts = AccountsCoordinator::start(
        &ui,
        runtime.handle().clone(),
        source,
        NativeNotice::new(&ui),
        |_| false,
        move |_, session| {
            assert!(session.is_none());
            count.set(count.get() + 1);
        },
    );
    let preferences = ui.global::<Preferences>();
    assert!(!accounts.busy());
    assert!(preferences.get_profile_unavailable());
    assert_eq!(
        preferences.get_problem().as_str(),
        "Could not load the profile. No changes will be saved."
    );
    assert_eq!(published.get(), 1);
    let finished = Rc::new(Cell::new(None));
    let result = finished.clone();
    accounts.finish(move |ok| result.set(Some(ok)));
    assert_eq!(finished.get(), Some(false));
    drop(accounts);
    assert!(
        !rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        "read credentials before worker shutdown"
    );
}
