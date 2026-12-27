//! Linux StatusNotifier tray availability evidence and monitor.
//!
//! One-shot observation and an event-driven monitor share one explicit local
//! Unix session-bus address and one caller-supplied Tokio runtime. The watcher
//! owner is pinned and revalidated, signals only invalidate observations, and
//! failure or timeout evidence is always unusable. No service activation,
//! ambient environment lookup, polling, callbacks or background threads are
//! used.

use std::time::{Duration, Instant};

use tokio::runtime::Handle;
use tokio::sync::watch;

use crate::linux::bus::{self, PrivateConnection};

mod monitor;
mod snapshot;

#[cfg(test)]
mod tests;

pub use crate::host::tray_policy::{
    CloseAction, StartupAction, TrayLossAction, on_close, on_startup, on_tray_loss,
};

/// Positive watcher, host and own-item evidence is required to use the tray.
pub const fn is_usable(tray: &TrayObservation) -> bool {
    tray.is_usable()
}

/// A missing configuration keeps the historical close-to-tray default: on.
pub const fn close_to_tray_enabled(config_present: bool, setting: bool) -> bool {
    !config_present || setting
}

/// Default per-snapshot and subscription budget, matching the historical
/// monitor default.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_millis(1000);

/// Three independent availability facts that must be positively observed.
/// Pending and unknown are not promises; loss and errors are failures.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TrayEvidence {
    #[default]
    Unknown,
    Pending,
    Present,
    Lost,
    Error,
}

/// Typed watcher, host and own-item evidence for one tray availability state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TrayObservation {
    pub watcher: TrayEvidence,
    pub host: TrayEvidence,
    pub item: TrayEvidence,
}

impl TrayObservation {
    /// All-unknown evidence with only the watcher fact set. Early failures use
    /// Error; a missing watcher uses Lost.
    pub const fn unavailable(watcher: TrayEvidence) -> Self {
        Self {
            watcher,
            host: TrayEvidence::Unknown,
            item: TrayEvidence::Unknown,
        }
    }

    /// Positive watcher, host and own-item evidence is required to use the tray.
    pub const fn is_usable(&self) -> bool {
        matches!(self.watcher, TrayEvidence::Present)
            && matches!(self.host, TrayEvidence::Present)
            && matches!(self.item, TrayEvidence::Present)
    }
}

/// Observe the Linux StatusNotifier tray once on an explicit local Unix bus
/// address with a bounded total deadline. Returns Error evidence when the
/// address, budget, connection or bus is unusable; a missing watcher is Lost.
pub async fn observe(address: &str, budget: Duration, runtime: &Handle) -> TrayObservation {
    let budget = bus::bounded_budget(budget);
    if budget.is_zero() {
        return TrayObservation::unavailable(TrayEvidence::Error);
    }
    let deadline = Instant::now() + budget;
    let connection = match PrivateConnection::open(address, deadline, runtime).await {
        Ok(connection) => connection,
        Err(_) => return TrayObservation::unavailable(TrayEvidence::Error),
    };
    match tokio::time::timeout_at(
        tokio::time::Instant::from_std(deadline),
        snapshot::observe_on_connection(&connection, deadline),
    )
    .await
    {
        Ok(observation) => observation,
        Err(_) => TrayObservation::unavailable(TrayEvidence::Error),
    }
}

/// Handle to one event-driven tray monitor task on the caller's runtime.
///
/// The task publishes the first observation and then only changed typed
/// observations through a bounded watch channel (`None` means no observation
/// yet). There is no UI callback. Dropping this handle aborts the task, which
/// drops and closes its private connection.
pub struct TrayMonitor {
    task: tokio::task::JoinHandle<()>,
    updates: watch::Receiver<Option<TrayObservation>>,
}

impl TrayMonitor {
    /// Start monitoring one explicit local Unix bus address. No task or timer
    /// polls; the task re-observes only after relevant watcher signals.
    pub fn start(address: impl Into<String>, budget: Duration, runtime: &Handle) -> Self {
        let (sender, updates) = watch::channel(None);
        let task = runtime.spawn(monitor::run(
            address.into(),
            budget,
            runtime.clone(),
            sender,
        ));
        Self { task, updates }
    }

    /// Subscribe to the latest typed change through the bounded watch channel.
    pub fn subscribe(&self) -> watch::Receiver<Option<TrayObservation>> {
        self.updates.clone()
    }

    /// Latest published observation, if the first snapshot has completed.
    pub fn latest(&self) -> Option<TrayObservation> {
        *self.updates.borrow()
    }

    /// Whether the monitor task has ended (fatal error, closed stream or drop).
    pub fn is_finished(&self) -> bool {
        self.task.is_finished()
    }
}

impl Drop for TrayMonitor {
    fn drop(&mut self) {
        self.task.abort();
    }
}
