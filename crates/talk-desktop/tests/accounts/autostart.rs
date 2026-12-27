use super::root::TempRoot;
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex, mpsc as std_mpsc};

use slint::ComponentHandle;
use tokio::runtime::Handle;
use tokio::sync::oneshot;

use talk_desktop::accounts::{AccountsCoordinator, ProfileSource, StartupBackend, StartupError};
use talk_desktop::host::NativeNotice;
use talk_desktop::linux::autostart::LinuxAutostart;
use talk_desktop::profile::{AppSettings, DesktopProfile, SettingsStore};
use talk_desktop::{Desktop, Preferences};

use super::support::{BrowserState, Channels, reset_preferences, wait_until};

const SETTINGS_FAILED: &str =
    "Could not save your settings. Check the profile and startup permissions.";
const STARTUP_INCONSISTENT: &str =
    "Startup settings may be inconsistent. Check your login settings.";
const ENTRY_NAME: &str = "nextcloud-talk-qt-native.desktop";

#[derive(Clone)]
struct FakeStartup {
    state: Arc<Mutex<FakeState>>,
}

struct FakeState {
    actual: bool,
    inspect_calls: usize,
    set_calls: Vec<bool>,
    entered: Option<oneshot::Sender<()>>,
    release: Option<std_mpsc::Receiver<()>>,
}

impl FakeStartup {
    fn gated(actual: bool) -> (Self, oneshot::Receiver<()>, std_mpsc::Sender<()>) {
        let (entered_tx, entered_rx) = oneshot::channel();
        let (release_tx, release_rx) = std_mpsc::channel();
        (
            Self {
                state: Arc::new(Mutex::new(FakeState {
                    actual,
                    inspect_calls: 0,
                    set_calls: Vec::new(),
                    entered: Some(entered_tx),
                    release: Some(release_rx),
                })),
            },
            entered_rx,
            release_tx,
        )
    }

    fn set_calls(&self) -> Vec<bool> {
        self.state
            .lock()
            .expect("fake startup state")
            .set_calls
            .clone()
    }
}

impl StartupBackend for FakeStartup {
    fn enabled(&mut self) -> Result<bool, StartupError> {
        let mut state = self.state.lock().expect("fake startup state");
        state.inspect_calls += 1;
        if state.inspect_calls == 1 {
            Ok(state.actual)
        } else {
            Err(StartupError)
        }
    }

    fn set_enabled(&mut self, enabled: bool) -> Result<(), StartupError> {
        let (entered, release) = {
            let mut state = self.state.lock().expect("fake startup state");
            state.set_calls.push(enabled);
            (state.entered.take(), state.release.take())
        };
        if let Some(entered) = entered {
            let _ = entered.send(());
            if let Some(release) = release {
                let _ = release.recv();
            }
            return Err(StartupError);
        }
        Ok(())
    }
}

fn expected_entry(executable: &Path) -> String {
    let mut contents = String::from(
        "[Desktop Entry]\nType=Application\nVersion=1.0\nName=Talk Native\nIcon=nextcloud-talk-slint\nExec=",
    );
    contents.push_str(executable.to_str().expect("synthetic executable"));
    contents.push_str(" --autostart\nX-GNOME-Autostart-enabled=true\nTerminal=false\n");
    contents
}

fn legacy_entry() -> &'static str {
    "[Desktop Entry]\nType=Application\nName=Nextcloud Talk Qt Native\nExec=/opt/old/nextcloud-talk-slint\n"
}

fn config_paths(root: &Path) -> (PathBuf, PathBuf, PathBuf) {
    let config_home = root.join("xdg");
    (
        config_home.clone(),
        config_home
            .join("Nextcloud")
            .join("NextcloudTalkQtNative.conf"),
        config_home.join("autostart").join(ENTRY_NAME),
    )
}

fn seed_profile(path: &Path, settings: AppSettings) {
    let profile = DesktopProfile {
        app: settings,
        ..Default::default()
    };
    SettingsStore::new(path)
        .save(&DesktopProfile::default(), &profile, None)
        .expect("seed synthetic profile");
}

fn startup_source(path: &Path, startup: impl StartupBackend + 'static) -> ProfileSource {
    ProfileSource::saved_with_startup(
        SettingsStore::new(path.to_path_buf()),
        || Box::new(super::saved::FakeCredentials::default()),
        startup,
    )
}

async fn start_accounts(
    ui: &Desktop,
    runtime: &Handle,
    notice: &NativeNotice,
    source: ProfileSource,
) -> (Channels, Rc<AccountsCoordinator>) {
    let mut channels = Channels::new();
    let accounts = channels.start(ui, runtime, notice, source, BrowserState::new(false));
    assert!(channels.next_publish().await.session.is_none());
    (channels, accounts)
}

async fn finish_accounts(accounts: &AccountsCoordinator, channels: &mut Channels) -> bool {
    accounts.finish(channels.finish());
    channels.next_finish().await
}

pub(super) async fn run(ui: &Desktop, runtime: &Handle, notice: &NativeNotice) {
    // Legacy entry beats the disk flag; loading and unrelated settings do not
    // rewrite it, while background change, disable and enable update it.
    {
        reset_preferences(ui, false);
        notice.dismiss();
        let root = TempRoot::new("flow");
        let (config_home, path, entry) = config_paths(root.path());
        let executable = root.path().join("nextcloud-talk-slint");
        fs::create_dir_all(entry.parent().expect("parent")).expect("legacy dir");
        fs::write(&entry, legacy_entry()).expect("legacy entry");
        seed_profile(
            &path,
            AppSettings {
                large_text: true,
                zoom_percent: 125,
                ..AppSettings::default()
            },
        );
        let profile_before = fs::read(&path).expect("profile bytes");
        let entry_before = fs::read(&entry).expect("entry bytes");
        let source = startup_source(
            &path,
            LinuxAutostart::with_executable(&config_home, &executable),
        );
        let (mut channels, accounts) = start_accounts(ui, runtime, notice, source).await;
        wait_until(|| !accounts.busy()).await;
        let preferences = ui.global::<Preferences>();
        assert!(preferences.get_startup());
        assert!(preferences.get_large());
        assert_eq!(preferences.get_zoom(), 125);
        assert!(ui.get_notice().as_str().is_empty());
        assert_eq!(fs::read(&entry).expect("entry bytes"), entry_before);
        assert_eq!(fs::read(&path).expect("profile bytes"), profile_before);

        preferences.invoke_set_contrast(true);
        wait_until(|| !accounts.busy() && preferences.get_contrast()).await;
        assert_eq!(fs::read(&entry).expect("entry bytes"), entry_before);
        let disk = SettingsStore::new(&path).load().expect("load");
        assert!(disk.app.large_text && disk.app.high_contrast);
        assert!(!disk.app.launch_in_background && !disk.app.run_on_startup);

        preferences.invoke_set_background_launch(true);
        wait_until(|| !accounts.busy() && preferences.get_background_launch()).await;
        assert_eq!(
            fs::read_to_string(&entry).expect("entry"),
            expected_entry(&executable)
        );
        assert!(preferences.get_startup());
        let disk = SettingsStore::new(&path).load().expect("load");
        assert!(disk.app.launch_in_background && !disk.app.run_on_startup);

        preferences.invoke_set_startup(false);
        wait_until(|| !accounts.busy() && !preferences.get_startup()).await;
        assert!(!entry.exists());
        let disk = SettingsStore::new(&path).load().expect("load");
        assert!(!disk.app.run_on_startup && disk.app.launch_in_background);

        preferences.invoke_set_startup(true);
        wait_until(|| !accounts.busy() && preferences.get_startup()).await;
        assert_eq!(
            fs::read_to_string(&entry).expect("entry"),
            expected_entry(&executable)
        );
        assert!(
            SettingsStore::new(&path)
                .load()
                .expect("load")
                .app
                .run_on_startup
        );
        assert!(finish_accounts(&accounts, &mut channels).await);
        drop(accounts);
    }

    // Inspection failure at open is a distinct notice and uncertain finish.
    {
        reset_preferences(ui, false);
        notice.dismiss();
        let root = TempRoot::new("inspect-fail");
        let (_, path, _) = config_paths(root.path());
        let blocker = root.path().join("blocker");
        fs::write(&blocker, "not a directory\n").expect("blocking config");
        let source = startup_source(
            &path,
            LinuxAutostart::with_executable(&blocker, root.path().join("exe")),
        );
        let (mut channels, accounts) = start_accounts(ui, runtime, notice, source).await;
        wait_until(|| !accounts.busy()).await;
        assert!(!ui.global::<Preferences>().get_startup());
        assert_eq!(ui.get_notice().as_str(), STARTUP_INCONSISTENT);
        assert!(notice.pending());
        assert!(!finish_accounts(&accounts, &mut channels).await);
        drop(accounts);
    }

    // A rejected settings save performs no entry mutation.
    {
        reset_preferences(ui, false);
        notice.dismiss();
        let root = TempRoot::new("reject");
        let (config_home, path, entry) = config_paths(root.path());
        let executable = root.path().join("nextcloud-talk-slint");
        let source = startup_source(
            &path,
            LinuxAutostart::with_executable(&config_home, &executable),
        );
        let (mut channels, accounts) = start_accounts(ui, runtime, notice, source).await;
        wait_until(|| !accounts.busy()).await;
        seed_profile(
            &path,
            AppSettings {
                large_text: true,
                ..AppSettings::default()
            },
        );
        let before = fs::read(&path).expect("profile bytes");
        let preferences = ui.global::<Preferences>();
        preferences.invoke_set_startup(true);
        wait_until(|| !accounts.busy() && !preferences.get_startup()).await;
        assert_eq!(ui.get_notice().as_str(), SETTINGS_FAILED);
        assert!(!entry.exists());
        assert_eq!(fs::read(&path).expect("profile bytes"), before);
        assert!(!finish_accounts(&accounts, &mut channels).await);
        drop(accounts);
    }

    // Entry write failure compensates runOnStartup from the actual entry while
    // retaining the unrelated edit; a later successful save clears the notice
    // state and finishes cleanly.
    {
        reset_preferences(ui, false);
        notice.dismiss();
        let root = TempRoot::new("write-fail");
        let (config_home, path, entry) = config_paths(root.path());
        let executable = root.path().join("nextcloud-talk-slint");
        fs::create_dir_all(&entry).expect("blocking entry directory");
        fs::write(entry.join("sentinel"), "sentinel contents\n").expect("sentinel");
        let source = startup_source(
            &path,
            LinuxAutostart::with_executable(&config_home, &executable),
        );
        let (mut channels, accounts) = start_accounts(ui, runtime, notice, source).await;
        wait_until(|| !accounts.busy()).await;
        let preferences = ui.global::<Preferences>();
        assert!(!preferences.get_startup());
        preferences.invoke_set_large(true);
        wait_until(|| !accounts.busy() && preferences.get_large()).await;
        preferences.invoke_set_startup(true);
        wait_until(|| !accounts.busy() && !preferences.get_startup()).await;
        assert_eq!(ui.get_notice().as_str(), SETTINGS_FAILED);
        let disk = SettingsStore::new(&path).load().expect("load");
        assert!(disk.app.large_text && !disk.app.run_on_startup);
        assert!(entry.is_dir());
        assert_eq!(
            fs::read_to_string(entry.join("sentinel")).expect("sentinel"),
            "sentinel contents\n"
        );
        assert_eq!(
            fs::read_dir(entry.parent().expect("parent"))
                .expect("dir")
                .count(),
            1
        );
        notice.dismiss();
        preferences.invoke_set_contrast(true);
        wait_until(|| !accounts.busy() && preferences.get_contrast()).await;
        assert!(finish_accounts(&accounts, &mut channels).await);
        drop(accounts);
    }

    // Failed entry mutation and failed inspection are uncertain: a queued
    // disable and unrelated edit still drain, but finish stays unsuccessful.
    {
        reset_preferences(ui, false);
        notice.dismiss();
        let root = TempRoot::new("uncertain");
        let (_, path, _) = config_paths(root.path());
        let (fake, entered, release) = FakeStartup::gated(true);
        let source = startup_source(&path, fake.clone());
        let (mut channels, accounts) = start_accounts(ui, runtime, notice, source).await;
        wait_until(|| !accounts.busy()).await;
        let preferences = ui.global::<Preferences>();
        assert!(preferences.get_startup());

        preferences.invoke_set_startup(false);
        entered.await.expect("entry mutation reached owner");
        preferences.invoke_set_startup(false);
        preferences.invoke_set_large(true);
        release.send(()).expect("release failed entry mutation");
        wait_until(|| !accounts.busy() && ui.get_notice().as_str() == STARTUP_INCONSISTENT).await;
        assert!(preferences.get_large());
        assert!(!preferences.get_startup());
        assert_eq!(fake.set_calls(), vec![false, false]);
        let disk = SettingsStore::new(&path).load().expect("load");
        assert!(disk.app.large_text && !disk.app.run_on_startup);
        assert!(!finish_accounts(&accounts, &mut channels).await);
        drop(accounts);
    }
}
