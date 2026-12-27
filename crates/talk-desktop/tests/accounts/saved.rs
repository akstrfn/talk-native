use std::cell::Cell;
use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use slint::{ComponentHandle, Model};
use talk_api::AccountSession;
use tokio::runtime::Handle;

use talk_desktop::accounts::{AccountsCoordinator, ProfileSource};
use talk_desktop::host::NativeNotice;
use talk_desktop::profile::{
    CredentialBackend, CredentialError, CredentialWrite, DesktopProfile,
    SavedAccount as ProfileAccount, SessionCredentials, SettingsStore,
};
use talk_desktop::{Desktop, Preferences};

const PROFILE_PROBLEM: &str = "Could not load the profile. No changes will be saved.";
const MISSING_LOGIN: &str = "Saved login unavailable. Retry or sign in again.";
use super::support::{
    Approval, BrowserState, Channels, PublishEvent, ServerEvent, TestServer, finish_callback,
    reset_preferences, wait_server_event, wait_until,
};

#[derive(Default)]
pub(super) struct FakeCredentials {
    items: BTreeMap<String, String>,
}

impl CredentialBackend for FakeCredentials {
    fn persistent(&self) -> bool {
        true
    }

    fn read(&mut self, id: &str) -> Result<String, CredentialError> {
        if id == "locked" && !self.items.contains_key(id) {
            return Ok("old-secret".to_owned());
        }
        Ok(self.items.get(id).cloned().unwrap_or_default())
    }

    fn write(
        &mut self,
        id: &str,
        value: &str,
        mode: CredentialWrite,
    ) -> Result<(), CredentialError> {
        if value == "rejected-secret" {
            return Err(CredentialError::Unavailable);
        }
        if mode == CredentialWrite::CreateOnly && self.items.contains_key(id) {
            return Err(CredentialError::Conflict);
        }
        self.items.insert(id.to_owned(), value.to_owned());
        Ok(())
    }

    fn erase(&mut self, id: &str) -> Result<(), CredentialError> {
        if id == "locked" {
            return Err(CredentialError::Unavailable);
        }
        self.items.remove(id);
        Ok(())
    }
}

fn saved_source(store: SettingsStore, records: Arc<Mutex<Vec<Option<String>>>>) -> ProfileSource {
    ProfileSource::saved(store, move || {
        records
            .lock()
            .expect("worker records")
            .push(std::thread::current().name().map(str::to_owned));
        Box::new(FakeCredentials::default())
    })
}

fn assert_no_secrets(path: &std::path::Path, secrets: &[&str]) {
    let bytes = std::fs::read(path).expect("read profile");
    let text = String::from_utf8_lossy(&bytes);
    for secret in secrets {
        assert!(!text.contains(secret));
    }
}

pub(super) async fn run(ui: &Desktop, runtime: &Handle, notice: &NativeNotice) {
    let dir = super::root::TempRoot::new("accounts");
    let root = dir.path();
    let profile_path = root.join("profile.conf");
    let recovery_path = root.join("recovery.conf");
    let worker_records = Arc::new(Mutex::new(Vec::<Option<String>>::new()));

    // Saved profile: pending approval, keyring failure notice, switching,
    // stale logout, queued local setting behind switch and quit drain.
    {
        reset_preferences(ui, false);
        notice.dismiss();
        let preferences = ui.global::<Preferences>();
        let (server, mut server_events) = TestServer::start(runtime);
        let mut channels = Channels::new();
        let browser_state = BrowserState::new(false);
        let accounts = channels.start(
            ui,
            runtime,
            notice,
            saved_source(
                SettingsStore::new(profile_path.clone()),
                worker_records.clone(),
            ),
            browser_state.clone(),
        );

        let zoom = preferences.get_zoom();
        assert!(!preferences.get_profile_ready());
        preferences.invoke_set_zoom(if zoom == 100 { 120 } else { 100 });
        assert_eq!(preferences.get_zoom(), zoom);
        let initial = channels.next_publish().await;
        assert!(preferences.get_profile_ready());
        assert!(initial.profile.accounts.is_empty());
        assert!(initial.session.is_none());
        assert!(!preferences.get_profile_unavailable());
        assert!(!preferences.get_temporary());
        assert!(!preferences.get_session_only());
        assert!(preferences.get_open());
        assert_eq!(preferences.get_active_id().as_str(), "");
        assert!(!profile_path.exists());
        {
            let records = worker_records.lock().expect("worker records");
            assert_eq!(records.len(), 1);
            assert_eq!(records[0].as_deref(), Some("talk-profile-owner"));
        }

        preferences.invoke_set_startup(true);
        wait_until(|| !accounts.busy() && !preferences.get_startup()).await;
        assert!(!preferences.get_startup());
        assert_eq!(
            ui.get_notice().as_str(),
            "Could not save your settings. Check the profile and startup permissions."
        );
        assert!(notice.pending());
        notice.dismiss();
        assert!(!profile_path.exists());

        preferences.set_server("https://example.invalid//".into());
        preferences.invoke_login();
        assert!(!preferences.get_login_error().is_empty());
        assert!(!preferences.get_connecting());
        assert_eq!(server.snapshot().begins, 0);

        preferences.set_server(format!("{}//", server.base()).into());
        preferences.invoke_login();
        assert!(!preferences.get_login_error().is_empty());
        assert_eq!(server.snapshot().begins, 0);

        server.configure(false, Some(Approval::new("alice", "alice-secret")));
        preferences.set_server(format!(" \t{}/ \r\n", server.base()).into());
        preferences.invoke_login();
        preferences.invoke_login();
        preferences.invoke_retry();
        preferences.invoke_switch_account("invalid".into());
        assert!(preferences.get_connecting());
        channels.next_browser().await;
        wait_until(|| !preferences.get_connecting() && !preferences.get_login_error().is_empty())
            .await;
        assert!(preferences.get_login_error().as_str().contains("browser"));
        assert_eq!(server.snapshot().begins, 1);
        assert_eq!(server.snapshot().polls, 0);
        assert!(channels.no_publish());

        browser_state.allow.set(true);
        server.configure(false, Some(Approval::new("bad:name", "bad-secret")));
        preferences.set_server(server.base().into());
        preferences.invoke_login();
        assert!(preferences.get_connecting());
        wait_until(|| !preferences.get_connecting() && !preferences.get_login_error().is_empty())
            .await;
        assert!(
            preferences
                .get_login_error()
                .as_str()
                .contains("confirm sign-in")
        );
        assert!(channels.no_publish());
        assert!(!profile_path.exists());

        server.configure(true, Some(Approval::new("alice", "alice-secret")));
        browser_state.allow.set(true);
        preferences.set_server(format!(" \t{}/ \r\n", server.base()).into());
        preferences.invoke_login();
        preferences.invoke_login();
        preferences.invoke_retry();
        preferences.invoke_switch_account("invalid".into());
        assert!(preferences.get_connecting());
        wait_server_event(&mut server_events, |event| {
            matches!(event, ServerEvent::Poll { status: 404 })
        })
        .await;
        assert!(preferences.get_connecting());
        assert_eq!(
            preferences.get_account_progress().as_str(),
            "Waiting for browser confirmation…"
        );
        preferences.invoke_set_large(true);
        preferences.invoke_set_contrast(true);
        assert!(preferences.get_large());
        assert!(preferences.get_contrast());

        let published = channels.next_publish().await;
        assert_eq!(published.profile.accounts.len(), 1);
        let alice = &published.profile.accounts[0];
        assert_eq!(alice.login_name, "alice");
        assert_eq!(alice.server_url, server.base());
        let alice_id = published.profile.active_account_id(true).to_owned();
        assert!(!alice_id.is_empty());
        let session = published.session.as_ref().expect("alice session");
        assert_eq!(session.app_password(), "alice-secret");
        assert_eq!(session.user_id(), "alice");
        assert_eq!(preferences.get_active_id().as_str(), alice_id);
        assert_eq!(preferences.get_accounts().row_count(), 1);
        assert!(preferences.get_problem().is_empty());
        assert!(preferences.get_login_error().is_empty());
        assert!(!preferences.get_connecting());
        assert!(!preferences.get_rejected());
        assert!(preferences.get_large());
        assert!(preferences.get_contrast());
        let snapshot = server.snapshot();
        assert_eq!(snapshot.begins, 3);
        assert_eq!(snapshot.polls, 3);
        assert!(!snapshot.authorization_seen);
        wait_until(|| !accounts.busy()).await;

        server.configure(
            false,
            Some(Approval::with_identity(
                "alice",
                "alice-rotated",
                "new-alice",
            )),
        );
        preferences.set_server(server.base().into());
        preferences.invoke_login();
        assert!(preferences.get_connecting());
        let published = channels.next_publish().await;
        assert_eq!(published.profile.accounts.len(), 1);
        assert_eq!(published.profile.active_account_id(true), alice_id);
        assert_eq!(published.profile.accounts[0].user_id, "new-alice");
        let session = published.session.as_ref().expect("reauth session");
        assert_eq!(session.app_password(), "alice-rotated");
        assert_eq!(session.user_id(), "new-alice");
        assert_eq!(preferences.get_active_id().as_str(), alice_id);
        assert!(preferences.get_problem().is_empty());
        assert!(preferences.get_login_error().is_empty());
        assert!(!preferences.get_connecting());
        let snapshot = server.snapshot();
        assert_eq!(snapshot.begins, 4);
        assert_eq!(snapshot.polls, 4);
        wait_until(|| !accounts.busy()).await;

        server.configure(false, Some(Approval::new("eve", "rejected-secret")));
        preferences.set_open(false);
        preferences.set_server(server.base().into());
        preferences.invoke_login();
        assert!(preferences.get_connecting());
        wait_until(|| !preferences.get_connecting() && !preferences.get_login_error().is_empty())
            .await;
        let error = preferences.get_login_error();
        assert!(error.as_str().contains("keyring"));
        assert_eq!(ui.get_notice().as_str(), error.as_str());
        assert!(notice.pending());
        assert_eq!(preferences.get_active_id().as_str(), alice_id);
        assert_eq!(preferences.get_accounts().row_count(), 1);
        assert!(channels.no_publish());
        assert_eq!(server.snapshot().begins, 5);
        assert_eq!(server.snapshot().polls, 5);

        server.configure(false, Some(Approval::new("bob", "bob-secret")));
        preferences.set_open(true);
        preferences.set_server(server.base().into());
        preferences.invoke_login();
        assert!(preferences.get_connecting());
        let published = channels.next_publish().await;
        assert_eq!(published.profile.accounts.len(), 2);
        let bob_id = published.profile.active_account_id(true).to_owned();
        assert_ne!(bob_id, alice_id);
        let bob = published
            .profile
            .accounts
            .iter()
            .find(|account| account.id == bob_id)
            .expect("bob account");
        assert_eq!(bob.login_name, "bob");
        let session = published.session.as_ref().expect("bob session");
        assert_eq!(session.app_password(), "bob-secret");
        assert_eq!(preferences.get_active_id().as_str(), bob_id);
        assert_eq!(preferences.get_accounts().row_count(), 2);
        assert!(preferences.get_problem().is_empty());
        assert_eq!(server.snapshot().begins, 6);
        assert_eq!(server.snapshot().polls, 6);

        assert!(!preferences.invoke_logout(alice_id.clone().into()));
        assert!(!accounts.busy());
        assert!(!preferences.get_connecting());
        assert!(channels.no_publish());

        preferences.invoke_switch_account(alice_id.clone().into());
        assert!(preferences.get_connecting());
        assert!(!preferences.invoke_logout(bob_id.clone().into()));
        preferences.invoke_set_contrast(false);
        assert!(!preferences.get_contrast());
        let published = channels.next_publish().await;
        assert_eq!(published.profile.accounts.len(), 2);
        assert_eq!(published.profile.active_account_id(true), alice_id);
        assert_eq!(
            published
                .session
                .as_ref()
                .expect("alice session")
                .app_password(),
            "alice-rotated"
        );
        assert_eq!(preferences.get_active_id().as_str(), alice_id);
        assert!(preferences.get_login_error().is_empty());

        assert!(preferences.invoke_logout(alice_id.clone().into()));
        assert!(preferences.get_connecting());
        let published = channels.next_publish().await;
        assert_eq!(published.profile.accounts.len(), 1);
        assert_eq!(published.profile.accounts[0].login_name, "bob");
        assert_eq!(published.profile.active_account_id(true), bob_id);
        assert_eq!(
            published
                .session
                .as_ref()
                .expect("bob session")
                .app_password(),
            "bob-secret"
        );
        assert_eq!(preferences.get_active_id().as_str(), bob_id);
        assert_eq!(preferences.get_accounts().row_count(), 1);
        assert!(preferences.get_problem().is_empty());

        preferences.invoke_choose_theme(2);
        preferences.invoke_set_enter_sends(false);
        preferences.invoke_set_inline_images(false);
        preferences.invoke_set_zoom(130);
        preferences.invoke_set_monochrome(true);
        preferences.invoke_set_background_launch(true);
        accounts.finish(channels.finish());
        preferences.invoke_set_message_sound(false);
        assert!(channels.next_finish().await);
        assert!(!accounts.busy());
        let disk = SettingsStore::new(profile_path.clone())
            .load()
            .expect("load saved profile");
        assert_eq!(disk.accounts.len(), 1);
        assert_eq!(disk.accounts[0].login_name, "bob");
        assert_eq!(disk.app.last_active_account_id, bob_id);
        assert_eq!(disk.app.theme_mode, 2);
        assert!(!disk.app.send_on_enter);
        assert!(!disk.app.inline_images);
        assert_eq!(disk.app.zoom_percent, 130);
        assert!(disk.app.monochrome_tray);
        assert!(disk.app.launch_in_background);
        assert!(disk.app.large_text);
        assert!(!disk.app.high_contrast);
        assert!(!disk.app.run_on_startup);
        assert!(disk.app.play_message_sound);
        assert_no_secrets(
            &profile_path,
            &["alice-secret", "bob-secret", "rejected-secret"],
        );
        drop(accounts);
    }

    // Saved source with a non-persistent backend fails closed, not temporary.
    {
        reset_preferences(ui, false);
        notice.dismiss();
        let preferences = ui.global::<Preferences>();
        let path = root.join("rejected.conf");
        let mut channels = Channels::new();
        let browser_state = BrowserState::new(true);
        let accounts = channels.start(
            ui,
            runtime,
            notice,
            ProfileSource::saved(SettingsStore::new(path.clone()), || {
                Box::new(SessionCredentials::default())
            }),
            browser_state,
        );
        let initial = channels.next_publish().await;
        assert!(initial.profile.accounts.is_empty());
        assert!(initial.session.is_none());
        assert!(preferences.get_profile_unavailable());
        assert!(!preferences.get_profile_ready());
        assert_eq!(preferences.get_problem().as_str(), PROFILE_PROBLEM);
        assert!(preferences.get_open());
        assert!(!preferences.get_temporary());
        assert!(!preferences.get_session_only());
        assert!(!path.exists());
        accounts.finish(channels.finish());
        assert!(!channels.next_finish().await);
        drop(accounts);
    }

    // Retry profile open, missing-secret vs rejected, then reentrant publish
    // close with failed logout during shutdown and a successful local drain.
    {
        reset_preferences(ui, false);
        notice.dismiss();
        let preferences = ui.global::<Preferences>();
        std::fs::create_dir_all(&recovery_path).expect("blocking directory");
        let mut channels = Channels::new();
        let browser_state = BrowserState::new(true);
        let enabled = Rc::new(Cell::new(false));
        let done = Rc::new(Cell::new(false));
        let enabled_callback = enabled.clone();
        let done_callback = done.clone();
        let ui_weak = ui.as_weak();
        let slot = channels.slot.clone();
        let events_tx = channels.publish_tx.clone();
        let finish_tx = channels.finish_tx.clone();
        let publish = move |profile: DesktopProfile, session: Option<AccountSession>| {
            let active = profile.active_account_id(true).to_owned();
            let has_session = session.is_some();
            let _ = events_tx.send(PublishEvent { profile, session });
            if !enabled_callback.get() || done_callback.get() || active != "locked" || !has_session
            {
                return;
            }
            done_callback.set(true);
            let Some(accounts) = slot.get().and_then(std::rc::Weak::upgrade) else {
                return;
            };
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let preferences = ui.global::<Preferences>();
            preferences.invoke_logout("locked".into());
            preferences.invoke_set_large(true);
            accounts.finish(finish_callback(finish_tx.clone()));
        };
        let browser = channels.browser(browser_state);
        let accounts = Rc::new(AccountsCoordinator::start(
            ui,
            runtime.clone(),
            saved_source(
                SettingsStore::new(recovery_path.clone()),
                worker_records.clone(),
            ),
            notice.clone(),
            browser,
            publish,
        ));
        channels.slot.set(Rc::downgrade(&accounts)).unwrap();

        let initial = channels.next_publish().await;
        assert!(initial.profile.accounts.is_empty());
        assert!(initial.session.is_none());
        assert!(preferences.get_profile_unavailable());
        assert!(!preferences.get_profile_ready());
        assert_eq!(preferences.get_problem().as_str(), PROFILE_PROBLEM);
        assert!(preferences.get_open());
        assert!(!preferences.get_session_only());

        std::fs::remove_dir(&recovery_path).expect("remove blocking directory");
        let recovery_base = "http://127.0.0.1:9/alpha";
        let mut seed = DesktopProfile::default();
        seed.accounts.push(ProfileAccount {
            id: "locked".into(),
            server_url: recovery_base.into(),
            login_name: "eve".into(),
            display_name: "Eve".into(),
            user_id: "eve".into(),
            talk_capabilities: Default::default(),
        });
        seed.accounts.push(ProfileAccount {
            id: "missing".into(),
            server_url: "http://127.0.0.1:9/beta/".into(),
            login_name: "eve".into(),
            display_name: "Mallory".into(),
            user_id: "mallory".into(),
            talk_capabilities: Default::default(),
        });
        seed.app.last_active_account_id = "missing".into();
        SettingsStore::new(recovery_path.clone())
            .save(&DesktopProfile::default(), &seed, None)
            .expect("seed recovery profile");

        preferences.invoke_retry();
        assert!(accounts.busy());
        assert!(!preferences.get_profile_ready());
        let published = channels.next_publish().await;
        assert!(preferences.get_profile_ready());
        assert_eq!(published.profile.accounts.len(), 2);
        assert_eq!(published.profile.active_account_id(true), "missing");
        assert!(published.session.is_none());
        assert_eq!(preferences.get_active_id().as_str(), "missing");
        assert_eq!(preferences.get_accounts().row_count(), 2);
        let labels: Vec<_> = preferences
            .get_accounts()
            .iter()
            .map(|account| account.label)
            .collect();
        assert_eq!(
            labels,
            [
                "eve · http://127.0.0.1:9/alpha",
                "eve · http://127.0.0.1:9/beta"
            ]
        );
        assert_eq!(preferences.get_problem().as_str(), MISSING_LOGIN);
        assert!(!preferences.get_rejected());
        assert!(!preferences.get_profile_unavailable());
        assert!(!preferences.get_session_only());

        preferences.set_rejected(true);
        preferences.invoke_switch_account("locked".into());
        assert!(preferences.get_connecting());
        let published = channels.next_publish().await;
        assert_eq!(published.profile.accounts.len(), 2);
        assert_eq!(published.profile.active_account_id(true), "locked");
        assert_eq!(
            published
                .session
                .as_ref()
                .expect("locked session")
                .app_password(),
            "old-secret"
        );
        assert_eq!(preferences.get_active_id().as_str(), "locked");
        assert!(preferences.get_problem().is_empty());
        assert!(!preferences.get_rejected());

        enabled.set(true);
        preferences.invoke_retry();
        assert!(preferences.get_connecting());
        let published = channels.next_publish().await;
        assert_eq!(published.profile.active_account_id(true), "locked");
        assert!(published.session.is_some());
        assert!(!channels.next_finish().await);
        assert!(done.get());
        assert!(!accounts.busy());
        let disk = SettingsStore::new(recovery_path.clone())
            .load()
            .expect("load recovery profile");
        assert_eq!(disk.accounts.len(), 2);
        assert_eq!(disk.active_account_id(true), "locked");
        assert!(disk.app.large_text);
        assert_no_secrets(&recovery_path, &["old-secret"]);
        {
            let records = worker_records.lock().expect("worker records");
            assert_eq!(records.len(), 2);
            assert!(
                records
                    .iter()
                    .all(|name| name.as_deref() == Some("talk-profile-owner"))
            );
        }
        drop(accounts);
    }
}
