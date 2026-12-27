//! Browser login runs on the host runtime. Only the browser prompt and the
//! final result reach the owner thread. Dropping the attempt cancels both.
use crate::driver::Schedule;
use std::{pin::Pin, rc::Rc, time::Duration};
use talk_api::{AccountSession, Client, Installation, LoginPollResult, LoginStart};
use tokio::{runtime::Handle, sync::oneshot, task::AbortHandle};

#[derive(Debug, PartialEq, Eq)]
pub enum SignInError {
    InvalidServer,
    Start,
    Browser,
    Checkpoint,
    Poll,
    Timeout,
    ServerMismatch,
}

type PollGate = fn() -> Pin<Box<dyn Future<Output = bool> + Send>>;
type CheckpointFn = Box<dyn FnOnce(&LoginStart) -> bool + Send>;

/// Optional host support for an activity that can be reclaimed during login.
/// Checkpoint runs on a blocking worker before dispatching the browser.
#[derive(Default)]
pub struct SignInOptions {
    pub resume: Option<LoginStart>,
    pub checkpoint: Option<CheckpointFn>,
    /// Wait for the host to be ready to receive credentials, or report expiry.
    pub before_poll: Option<PollGate>,
}

#[must_use = "dropping the attempt cancels sign-in"]
pub struct SignIn(Rc<AbortHandle>);

impl Drop for SignIn {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl SignIn {
    /// The opener can synchronously close the host or replace this attempt.
    /// Wait for approval before the first poll and recheck liveness afterwards.
    pub fn start(
        server: &str,
        runtime: &Handle,
        schedule: Schedule,
        open: impl FnOnce(&str) -> bool + 'static,
        finish: impl FnOnce(Result<AccountSession, SignInError>) + 'static,
    ) -> Result<Self, SignInError> {
        Self::start_with(
            server,
            runtime,
            schedule,
            SignInOptions::default(),
            open,
            finish,
        )
    }

    pub fn start_with(
        server: &str,
        runtime: &Handle,
        schedule: Schedule,
        options: SignInOptions,
        open: impl FnOnce(&str) -> bool + 'static,
        finish: impl FnOnce(Result<AccountSession, SignInError>) + 'static,
    ) -> Result<Self, SignInError> {
        use SignInError::*;
        let raw = server.trim_matches([' ', '\t', '\r', '\n']);
        let installation = Installation::parse(raw).map_err(|_| InvalidServer)?;
        let (prompt, request) = oneshot::channel();
        let (answer, approved) = oneshot::channel();
        let task = runtime.spawn(async move {
            let client = Client::new(installation).map_err(|_| Start)?;
            let flow = if let Some(flow) = options.resume {
                drop(prompt);
                flow
            } else {
                let mut flow = client.begin_login().await.map_err(|_| Start)?;
                if let Some(save) = options.checkpoint {
                    flow = tokio::task::spawn_blocking(move || save(&flow).then_some(flow))
                        .await
                        .map_err(|_| Checkpoint)?
                        .ok_or(Checkpoint)?;
                }
                prompt.send(flow.browser_url.clone()).map_err(|_| Browser)?;
                if approved.await != Ok(true) {
                    return Err(Browser);
                }
                flow
            };
            for _ in 0..120 {
                // Nextcloud returns credentials only once. Don't consume them
                // while the browser is in front and the host can be reclaimed.
                if let Some(ready) = options.before_poll
                    && !ready().await
                {
                    return Err(Timeout);
                }
                match client.poll_login(&flow).await.map_err(|_| Poll)? {
                    LoginPollResult::Pending => tokio::time::sleep(Duration::from_secs(2)).await,
                    LoginPollResult::Complete(session) => {
                        if session.server_url() != flow.server_url {
                            return Err(ServerMismatch);
                        }
                        return Ok(*session);
                    }
                }
            }
            Err(Timeout)
        });
        let attempt = Self(Rc::new(task.abort_handle()));
        let active = Rc::downgrade(&attempt.0);
        let queued = schedule(Box::pin(async move {
            if let Ok(url) = request.await
                && active.strong_count() != 0
            {
                let opened = open(&url);
                if active.strong_count() == 0 {
                    return;
                }
                let _ = answer.send(opened);
            }
            let result = task.await.unwrap_or(Err(Start));
            if active.strong_count() != 0 {
                finish(result);
            }
        }));
        queued.then_some(attempt).ok_or(Start)
    }
}
