//! Event-driven StatusNotifier tray availability monitor.
//!
//! One task on the caller's runtime subscribes before the first snapshot, then
//! re-observes only after a pertinent signal. No periodic polling, second
//! runtime or background thread is created. Dropping the monitor aborts the
//! task, which drops and closes its private connection.

use std::future::Future;
use std::time::{Duration, Instant};

use tokio::runtime::Handle;
use tokio::sync::watch;
use zbus::MessageStream;
use zbus::export::futures_core::Stream;

use super::snapshot::{self, SUBSCRIPTION_RULES, SignalTracker};
use super::{TrayEvidence, TrayObservation};
use crate::linux::bus::{self, PrivateConnection};

// A snapshot that races with more than this many invalidations is uncertain.
const MAX_STABLE_SNAPSHOTS: usize = 3;

pub(super) async fn run(
    address: String,
    budget: Duration,
    runtime: Handle,
    sender: watch::Sender<Option<TrayObservation>>,
) {
    let mut last = None;
    let budget = bus::bounded_budget(budget);
    if budget.is_zero() {
        deliver(
            &sender,
            &mut last,
            TrayObservation::unavailable(TrayEvidence::Error),
        );
        return;
    }

    let deadline = Instant::now() + budget;
    let connection = match PrivateConnection::open(&address, deadline, &runtime).await {
        Ok(connection) => connection,
        Err(_) => {
            deliver(
                &sender,
                &mut last,
                TrayObservation::unavailable(TrayEvidence::Error),
            );
            return;
        }
    };

    let subscribe_deadline = Instant::now() + budget;
    for rule in SUBSCRIPTION_RULES {
        if !bus::add_match_rule(&connection, subscribe_deadline, rule).await {
            deliver(
                &sender,
                &mut last,
                TrayObservation::unavailable(TrayEvidence::Error),
            );
            return;
        }
    }
    // All match rules are installed before this stream is activated and before
    // the initial snapshot starts. A change racing subscription is therefore
    // either seen by that snapshot or delivered to this stream afterwards.
    let mut stream = connection.message_stream();

    let mut tracker = SignalTracker::new();
    let mut observation = match refresh(&connection, &mut stream, budget, &mut tracker).await {
        Ok(observation) => observation,
        Err(()) => {
            deliver(
                &sender,
                &mut last,
                TrayObservation::unavailable(TrayEvidence::Error),
            );
            return;
        }
    };

    loop {
        if observation.watcher == TrayEvidence::Error {
            deliver(&sender, &mut last, observation);
            return;
        }
        if !deliver(&sender, &mut last, observation) {
            return;
        }

        // Wait for a pertinent signal. Unrelated traffic never refreshes the
        // snapshot; relevant signal payloads only invalidate it.
        tracker.reset_bounds();
        loop {
            match snapshot::next_message(&mut stream).await {
                Some(Ok(message)) => match tracker.note(&message) {
                    Ok(true) => break,
                    Ok(false) => continue,
                    Err(()) => {
                        deliver(
                            &sender,
                            &mut last,
                            TrayObservation::unavailable(TrayEvidence::Error),
                        );
                        return;
                    }
                },
                _ => {
                    deliver(
                        &sender,
                        &mut last,
                        TrayObservation::unavailable(TrayEvidence::Error),
                    );
                    return;
                }
            }
        }

        observation = match refresh(&connection, &mut stream, budget, &mut tracker).await {
            Ok(observation) => observation,
            Err(()) => {
                deliver(
                    &sender,
                    &mut last,
                    TrayObservation::unavailable(TrayEvidence::Error),
                );
                return;
            }
        };
    }
}

fn deliver(
    sender: &watch::Sender<Option<TrayObservation>>,
    last: &mut Option<TrayObservation>,
    observation: TrayObservation,
) -> bool {
    if *last == Some(observation) {
        return true;
    }
    *last = Some(observation);
    sender.send(Some(observation)).is_ok()
}

async fn refresh(
    connection: &PrivateConnection,
    stream: &mut MessageStream,
    budget: Duration,
    tracker: &mut SignalTracker,
) -> Result<TrayObservation, ()> {
    for attempt in 0..MAX_STABLE_SNAPSHOTS {
        if attempt > 0 {
            tracker.reset_bounds();
        }
        snapshot::drain_ready(stream, tracker).await?;
        let before = tracker.revision();
        let deadline = Instant::now() + budget;
        let observation = snapshot_while_draining(connection, stream, deadline, tracker).await?;
        snapshot::drain_ready(stream, tracker).await?;
        if tracker.revision() == before {
            return Ok(observation);
        }
    }
    Err(())
}

async fn snapshot_while_draining(
    connection: &PrivateConnection,
    stream: &mut MessageStream,
    deadline: Instant,
    tracker: &mut SignalTracker,
) -> Result<TrayObservation, ()> {
    let mut snapshot = std::pin::pin!(snapshot::observe_on_connection(connection, deadline));
    let future = std::future::poll_fn(|cx| {
        // Keep the stream drained while the snapshot is in flight, then poll
        // the snapshot. Both futures register the same task waker when pending.
        loop {
            match Stream::poll_next(std::pin::Pin::new(&mut *stream), cx) {
                std::task::Poll::Pending => break,
                std::task::Poll::Ready(None) | std::task::Poll::Ready(Some(Err(_))) => {
                    return std::task::Poll::Ready(Err(()));
                }
                std::task::Poll::Ready(Some(Ok(message))) => {
                    if tracker.note(&message).is_err() {
                        return std::task::Poll::Ready(Err(()));
                    }
                }
            }
        }
        match snapshot.as_mut().poll(cx) {
            std::task::Poll::Ready(observation) => std::task::Poll::Ready(Ok(observation)),
            std::task::Poll::Pending => std::task::Poll::Pending,
        }
    });
    match tokio::time::timeout_at(tokio::time::Instant::from_std(deadline), future).await {
        Ok(result) => result,
        Err(_) => Err(()),
    }
}
