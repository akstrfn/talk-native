//! Keep a short-lived Login Flow v2 request with its Android task. The
//! browser URL and the eventual app password aren't needed for recovery.
use super::activity;
use jni::{JValue, jni_sig, jni_str, objects::JString};
use std::{sync::LazyLock, time::Duration};
use talk_api::LoginStart;
use talk_core::application::SignInOptions;
use tokio::sync::watch;

static VISIBLE: LazyLock<watch::Sender<bool>> = LazyLock::new(|| watch::channel(false).0);

pub(crate) fn foreground(visible: bool) {
    VISIBLE.send_replace(visible);
}

pub(crate) fn options(active: String, resume: Option<LoginStart>) -> SignInOptions {
    if super::directory().is_none() {
        // Headless account tests have no Activity.
        return SignInOptions::default();
    }
    SignInOptions {
        resume,
        checkpoint: Some(Box::new(move |flow| {
            let Ok(value) = serde_json::to_string(&(
                &active,
                &flow.server_url,
                &flow.poll_endpoint,
                &flow.poll_token,
            )) else {
                return false;
            };
            activity(|env, app| {
                let value = JString::new(env, value)?;
                env.call_method(
                    app,
                    jni_str!("checkpointLogin"),
                    jni_sig!("(Ljava/lang/String;)V"),
                    &[JValue::Object(&value)],
                )?
                .v()
            })
            .is_some()
        })),
        before_poll: Some(|| Box::pin(wait_for_return())),
    }
}

fn remaining() -> Duration {
    let ms = activity(|env, app| {
        env.call_method(app, jni_str!("loginRemainingMillis"), jni_sig!("()J"), &[])?
            .j()
    })
    .unwrap_or(0);
    Duration::from_millis(ms.max(0) as u64)
}

async fn wait_for_return() -> bool {
    let mut visible = VISIBLE.subscribe();
    // Android elapsedRealtime includes deep sleep, unlike the Tokio timer.
    // Recheck the original deadline on wake, including after process death.
    matches!(
        tokio::time::timeout(remaining(), visible.wait_for(|ready| *ready)).await,
        Ok(Ok(_))
    ) && !remaining().is_zero()
}

// Called on the profile owner after opening the saved account list.
pub(crate) fn restore(active: &str) -> Result<Option<LoginStart>, ()> {
    if super::directory().is_none() {
        return Ok(None);
    }
    let raw = activity(|env, app| {
        let value = env
            .call_method(
                app,
                jni_str!("restoreLogin"),
                jni_sig!("()Ljava/lang/String;"),
                &[],
            )?
            .l()?;
        env.cast_local::<JString>(value)?.try_to_string(env)
    })
    .ok_or(())?;
    if raw.is_empty() {
        return Ok(None);
    }
    let (previous, server, endpoint, token): (String, String, String, String) =
        serde_json::from_str(&raw).map_err(|_| ())?;
    if previous != active {
        return Err(());
    }
    Ok(Some(LoginStart::new(server, "", endpoint, token)))
}

pub(crate) fn clear() {
    activity(|env, app| {
        env.call_method(app, jni_str!("clearLogin"), jni_sig!("()V"), &[])?
            .v()
    });
}
