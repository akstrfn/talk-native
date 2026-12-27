use slint::{ComponentHandle, Model};
use tokio::runtime::Handle;

use talk_desktop::accounts::ProfileSource;
use talk_desktop::host::NativeNotice;
use talk_desktop::{Desktop, Preferences};

use super::support::{
    Approval, BrowserState, Channels, ServerEvent, TestServer, reset_preferences, tick,
    wait_server_event,
};

pub(super) async fn run(ui: &Desktop, runtime: &Handle, notice: &NativeNotice) {
    // Temporary session: real Login Flow v2, local preferences only, no store.
    {
        reset_preferences(ui, true);
        notice.dismiss();
        let preferences = ui.global::<Preferences>();
        let (server, _server_events) = TestServer::start(runtime);
        let mut channels = Channels::new();
        let browser_state = BrowserState::new(true);
        let accounts = channels.start(
            ui,
            runtime,
            notice,
            ProfileSource::session_only(),
            browser_state.clone(),
        );

        let initial = channels.next_publish().await;
        assert!(initial.profile.accounts.is_empty());
        assert!(initial.session.is_none());
        assert!(!preferences.get_profile_unavailable());
        assert!(preferences.get_temporary());
        assert!(preferences.get_session_only());
        assert!(preferences.get_open());
        assert_eq!(preferences.get_accounts().row_count(), 0);

        preferences.set_server(format!("{}//", server.base()).into());
        preferences.invoke_login();
        assert!(!preferences.get_login_error().is_empty());
        assert!(!preferences.get_connecting());
        assert_eq!(server.snapshot().begins, 0);

        server.configure(false, Some(Approval::new("temp", "temp-secret")));
        preferences.set_server(format!(" \t{}/ \r\n", server.base()).into());
        preferences.invoke_login();
        preferences.invoke_login();
        preferences.invoke_retry();
        preferences.invoke_switch_account("invalid".into());
        assert!(preferences.get_connecting());

        let published = channels.next_publish().await;
        assert_eq!(published.profile.accounts.len(), 1);
        let account = &published.profile.accounts[0];
        assert_eq!(account.login_name, "temp");
        assert_eq!(account.server_url, server.base());
        let active = published.profile.active_account_id(true);
        assert!(!active.is_empty());
        assert_eq!(preferences.get_active_id().as_str(), active);
        assert_eq!(
            preferences.get_accounts().row_data(0).unwrap().label,
            format!("temp · {}", server.base()).as_str()
        );
        assert_eq!(preferences.get_accounts().row_count(), 1);
        assert!(preferences.get_problem().is_empty());
        assert!(preferences.get_login_error().is_empty());
        assert!(!preferences.get_connecting());
        assert!(!preferences.get_rejected());
        let session = published.session.as_ref().expect("temporary session");
        assert_eq!(session.app_password(), "temp-secret");
        assert_eq!(session.user_id(), "temp");
        let snapshot = server.snapshot();
        assert_eq!(snapshot.begins, 1);
        assert_eq!(snapshot.polls, 1);
        assert!(!snapshot.authorization_seen);

        preferences.invoke_choose_theme(2);
        preferences.invoke_set_large(true);
        preferences.invoke_set_zoom(130);
        assert_eq!(preferences.get_theme(), 2);
        assert!(preferences.get_large());
        assert_eq!(preferences.get_zoom(), 130);

        accounts.finish(channels.finish());
        assert!(channels.next_finish().await);
        assert!(!accounts.busy());
        assert!(!preferences.get_connecting());
        drop(accounts);
        drop(server);
    }

    // Pending timer finish clears progress and cancels late approval.
    {
        reset_preferences(ui, true);
        notice.dismiss();
        let preferences = ui.global::<Preferences>();
        let (server, mut server_events) = TestServer::start(runtime);
        let mut channels = Channels::new();
        let browser_state = BrowserState::new(true);
        let accounts = channels.start(
            ui,
            runtime,
            notice,
            ProfileSource::session_only(),
            browser_state,
        );
        let initial = channels.next_publish().await;
        assert!(initial.profile.accounts.is_empty());
        assert!(initial.session.is_none());

        server.configure(true, Some(Approval::new("late", "late-secret")));
        preferences.set_server(server.base().into());
        preferences.invoke_login();
        assert!(preferences.get_connecting());
        wait_server_event(&mut server_events, |event| {
            matches!(event, ServerEvent::Poll { status: 404 })
        })
        .await;
        tick().await;
        tick().await;
        assert!(preferences.get_connecting());
        assert_eq!(
            preferences.get_account_progress().as_str(),
            "Waiting for browser confirmation…"
        );
        accounts.finish(channels.finish());
        assert!(channels.next_finish().await);
        assert!(!preferences.get_connecting());
        assert!(preferences.get_login_error().is_empty());
        assert!(channels.no_publish());
        assert_eq!(server.snapshot().polls, 1);
        drop(accounts);
    }

    // Restart on the same Desktop without resetting UI; stale inline state is
    // cleared on start, and a reentrant refusal finish makes no changes.
    {
        let preferences = ui.global::<Preferences>();
        preferences.set_account_progress("stale progress".into());
        preferences.set_login_error("stale error".into());
        notice.dismiss();
        let (server, _server_events) = TestServer::start(runtime);
        let mut channels = Channels::new();
        let browser_state = BrowserState::new(false);
        browser_state.finish_on_call.set(true);
        let accounts = channels.start(
            ui,
            runtime,
            notice,
            ProfileSource::session_only(),
            browser_state.clone(),
        );
        assert!(!preferences.get_connecting());
        assert!(preferences.get_login_error().is_empty());
        let initial = channels.next_publish().await;
        assert!(initial.profile.accounts.is_empty());
        assert!(initial.session.is_none());
        assert!(preferences.get_temporary());
        assert!(preferences.get_session_only());
        assert!(preferences.get_open());
        assert_eq!(preferences.get_accounts().row_count(), 0);
        assert_eq!(preferences.get_active_id().as_str(), "");

        server.configure(false, None);
        preferences.set_server(server.base().into());
        preferences.invoke_login();
        assert!(preferences.get_connecting());
        assert!(channels.next_finish().await);
        tick().await;
        assert_eq!(browser_state.calls.get(), 1);
        assert!(preferences.get_login_error().is_empty());
        assert!(!preferences.get_connecting());
        assert_eq!(preferences.get_account_progress().as_str(), "");
        assert_eq!(ui.get_notice().as_str(), "");
        assert!(channels.no_publish());
        let snapshot = server.snapshot();
        assert_eq!(snapshot.begins, 1);
        assert_eq!(snapshot.polls, 0);
        drop(accounts);
    }

    // Pending auth cancelled during a held poll; the late approval never publishes.
    {
        reset_preferences(ui, true);
        notice.dismiss();
        let preferences = ui.global::<Preferences>();
        let (server, mut server_events) = TestServer::start(runtime);
        let mut channels = Channels::new();
        let browser_state = BrowserState::new(true);
        let accounts = channels.start(
            ui,
            runtime,
            notice,
            ProfileSource::session_only(),
            browser_state,
        );
        let initial = channels.next_publish().await;
        assert!(initial.profile.accounts.is_empty());
        assert!(initial.session.is_none());

        server.configure(false, Some(Approval::new("late", "late-secret")));
        server.hold_next_poll();
        preferences.set_server(server.base().into());
        preferences.invoke_login();
        assert!(preferences.get_connecting());
        wait_server_event(&mut server_events, |event| {
            matches!(event, ServerEvent::PollHeld)
        })
        .await;

        accounts.finish(channels.finish());
        assert!(channels.next_finish().await);
        assert!(!preferences.get_connecting());
        server.release();
        wait_server_event(&mut server_events, |event| {
            matches!(event, ServerEvent::PollDone)
        })
        .await;
        tick().await;
        assert!(channels.no_publish());
        assert!(preferences.get_login_error().is_empty());
        assert_eq!(ui.get_notice().as_str(), "");
        assert_eq!(server.snapshot().polls, 1);
        drop(accounts);
    }
}
