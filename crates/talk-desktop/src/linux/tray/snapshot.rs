//! Bounded, read-only StatusNotifier tray evidence over one private connection.
//!
//! The watcher owner is pinned through the bus daemon and revalidated before a
//! snapshot is accepted. Every reply is checked for its exact sender and wire
//! signature by `bus.rs`, and its body length is checked before deserialization.
//! Signals only invalidate a snapshot; their payloads are never positive proof.

use std::time::Instant;

use zbus::export::futures_core::Stream;
use zbus::message::Type;
use zbus::zvariant::Value;
use zbus::{Message, MessageStream};

use super::{TrayEvidence, TrayObservation};
use crate::linux::bus::{self, BusError, PrivateConnection, ReadState, StringResult};

pub(super) const WATCHER_NAME: &str = "org.kde.StatusNotifierWatcher";
pub(super) const WATCHER_PATH: &str = "/StatusNotifierWatcher";
pub(super) const WATCHER_INTERFACE: &str = "org.kde.StatusNotifierWatcher";

const ITEM_INTERFACE: &str = "org.kde.StatusNotifierItem";
const ITEM_PATH: &str = "/StatusNotifierItem";
const ITEM_PATH_ELEMENT: &str = "StatusNotifierItem";
const ITEM_ID_PROPERTY: &str = "Id";
const HOST_PROPERTY: &str = "IsStatusNotifierHostRegistered";
const ITEMS_PROPERTY: &str = "RegisteredStatusNotifierItems";
const BUS_NAME: &str = "org.freedesktop.DBus";
const BUS_PATH: &str = "/org/freedesktop/DBus";
const BUS_INTERFACE: &str = "org.freedesktop.DBus";
const PROPERTIES_INTERFACE: &str = "org.freedesktop.DBus.Properties";

const MAX_REGISTERED_ITEMS: usize = 1024;
const MAX_SERVICE_NAME_BYTES: usize = 255;
const MAX_HOST_REPLY_BYTES: usize = 64;
const MAX_ITEMS_REPLY_BYTES: usize = 512 * 1024;
const MAX_ID_REPLY_BYTES: usize = 4096;
const MAX_PID_REPLY_BYTES: usize = 16;
pub(super) const MAX_SIGNAL_BODY_BYTES: usize = 64 * 1024;
pub(super) const MAX_MESSAGES_PER_SNAPSHOT: usize = 8192;
pub(super) const MAX_SIGNALS_PER_SNAPSHOT: usize = 1024;

// Subscribed before the first snapshot. Only watcher ownership, the four
// registration/host signals and the watcher's PropertiesChanged invalidate the
// snapshot; item signals do not.
pub(super) const NAME_OWNER_CHANGED_RULE: &str = "type='signal',sender='org.freedesktop.DBus',\
     interface='org.freedesktop.DBus',member='NameOwnerChanged',\
     arg0='org.kde.StatusNotifierWatcher'";
pub(super) const SUBSCRIPTION_RULES: [&str; 6] = [
    NAME_OWNER_CHANGED_RULE,
    "type='signal',path='/StatusNotifierWatcher',\
     interface='org.kde.StatusNotifierWatcher',member='StatusNotifierItemRegistered'",
    "type='signal',path='/StatusNotifierWatcher',\
     interface='org.kde.StatusNotifierWatcher',member='StatusNotifierItemUnregistered'",
    "type='signal',path='/StatusNotifierWatcher',\
     interface='org.kde.StatusNotifierWatcher',member='StatusNotifierHostRegistered'",
    "type='signal',path='/StatusNotifierWatcher',\
     interface='org.kde.StatusNotifierWatcher',member='StatusNotifierHostUnregistered'",
    "type='signal',path='/StatusNotifierWatcher',\
     interface='org.freedesktop.DBus.Properties',member='PropertiesChanged',\
     arg0='org.kde.StatusNotifierWatcher'",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SignalRelevance {
    Unrelated,
    Relevant,
}

struct PropertyReply {
    state: ReadState,
    reply: Option<Message>,
}

fn failure(state: ReadState) -> ReadState {
    if state == ReadState::Ok {
        ReadState::Error
    } else {
        state
    }
}

/// One bounded snapshot on an already-authenticated private connection.
pub(super) async fn observe_on_connection(
    connection: &PrivateConnection,
    deadline: Instant,
) -> TrayObservation {
    if bus::remaining(deadline).is_zero() {
        return TrayObservation::unavailable(TrayEvidence::Error);
    }

    let pinned = bus::name_owner(connection, deadline, WATCHER_NAME).await;
    match pinned.state {
        ReadState::Missing => return TrayObservation::unavailable(TrayEvidence::Lost),
        ReadState::Error => return TrayObservation::unavailable(TrayEvidence::Error),
        ReadState::Ok => {}
    }

    let host = read_host_registered(connection, &pinned.value, deadline).await;
    let items = read_registered_items(connection, &pinned.value, deadline).await;
    if host.state == ReadState::Missing || items.state == ReadState::Missing {
        return TrayObservation::unavailable(TrayEvidence::Lost);
    }
    if host.state != ReadState::Ok || items.state != ReadState::Ok {
        return TrayObservation::unavailable(TrayEvidence::Error);
    }

    let mut matched = false;
    let mut error = false;
    for entry in items.value {
        if bus::remaining(deadline).is_zero() {
            error = true;
            break;
        }
        match match_registered_item(connection, &entry, deadline).await {
            ItemMatch::Matched => {
                matched = true;
                break;
            }
            ItemMatch::Error => error = true,
            ItemMatch::NotMatched => {}
        }
    }

    // A reply from a watcher that lost the name while it was being read cannot
    // be accepted: the pinned owner has to be the same at the decision point.
    let revalidated = bus::name_owner(connection, deadline, WATCHER_NAME).await;
    if revalidated.state != ReadState::Ok || revalidated.value != pinned.value {
        return TrayObservation::unavailable(if revalidated.state == ReadState::Error {
            TrayEvidence::Error
        } else {
            TrayEvidence::Lost
        });
    }
    if bus::remaining(deadline).is_zero() {
        return TrayObservation::unavailable(TrayEvidence::Error);
    }

    TrayObservation {
        watcher: TrayEvidence::Present,
        host: if host.value {
            TrayEvidence::Present
        } else {
            TrayEvidence::Lost
        },
        item: if matched {
            TrayEvidence::Present
        } else if error {
            TrayEvidence::Error
        } else {
            TrayEvidence::Lost
        },
    }
}

async fn get_property(
    connection: &PrivateConnection,
    owner: &str,
    path: &str,
    interface: &str,
    property: &str,
    max_body: usize,
    deadline: Instant,
) -> PropertyReply {
    let body = (interface, property);
    let reply = connection
        .call(
            owner,
            path,
            PROPERTIES_INTERFACE,
            "Get",
            &body,
            owner,
            "v",
            deadline,
        )
        .await;
    match reply {
        Ok(reply) => {
            if reply.body().len() > max_body {
                PropertyReply {
                    state: ReadState::Error,
                    reply: None,
                }
            } else {
                PropertyReply {
                    state: ReadState::Ok,
                    reply: Some(reply),
                }
            }
        }
        Err(BusError::Missing) => PropertyReply {
            state: ReadState::Missing,
            reply: None,
        },
        Err(_) => PropertyReply {
            state: ReadState::Error,
            reply: None,
        },
    }
}

struct BoolResult {
    state: ReadState,
    value: bool,
}

async fn read_host_registered(
    connection: &PrivateConnection,
    owner: &str,
    deadline: Instant,
) -> BoolResult {
    let property = get_property(
        connection,
        owner,
        WATCHER_PATH,
        WATCHER_INTERFACE,
        HOST_PROPERTY,
        MAX_HOST_REPLY_BYTES,
        deadline,
    )
    .await;
    let Some(reply) = property.reply else {
        return BoolResult {
            state: failure(property.state),
            value: false,
        };
    };
    match reply.body().deserialize::<Value<'_>>() {
        Ok(Value::Bool(value)) => BoolResult {
            state: ReadState::Ok,
            value,
        },
        _ => BoolResult {
            state: ReadState::Error,
            value: false,
        },
    }
}

struct ItemsResult {
    state: ReadState,
    value: Vec<String>,
}

async fn read_registered_items(
    connection: &PrivateConnection,
    owner: &str,
    deadline: Instant,
) -> ItemsResult {
    let property = get_property(
        connection,
        owner,
        WATCHER_PATH,
        WATCHER_INTERFACE,
        ITEMS_PROPERTY,
        MAX_ITEMS_REPLY_BYTES,
        deadline,
    )
    .await;
    let Some(reply) = property.reply else {
        return ItemsResult {
            state: failure(property.state),
            value: Vec::new(),
        };
    };
    let body = reply.body();
    let Ok(Value::Array(array)) = body.deserialize::<Value<'_>>() else {
        return ItemsResult {
            state: ReadState::Error,
            value: Vec::new(),
        };
    };
    if array.element_signature().to_string() != "s" || array.len() > MAX_REGISTERED_ITEMS {
        return ItemsResult {
            state: ReadState::Error,
            value: Vec::new(),
        };
    }
    let mut items = Vec::with_capacity(array.len());
    for value in array.inner() {
        let Value::Str(text) = value else {
            return ItemsResult {
                state: ReadState::Error,
                value: Vec::new(),
            };
        };
        if text.as_str().is_empty() {
            return ItemsResult {
                state: ReadState::Error,
                value: Vec::new(),
            };
        }
        items.push(text.as_str().to_string());
    }
    ItemsResult {
        state: ReadState::Ok,
        value: items,
    }
}

async fn read_item_id(
    connection: &PrivateConnection,
    owner: &str,
    deadline: Instant,
) -> StringResult {
    let property = get_property(
        connection,
        owner,
        ITEM_PATH,
        ITEM_INTERFACE,
        ITEM_ID_PROPERTY,
        MAX_ID_REPLY_BYTES,
        deadline,
    )
    .await;
    let Some(reply) = property.reply else {
        return StringResult {
            state: failure(property.state),
            value: String::new(),
        };
    };
    match reply.body().deserialize::<Value<'_>>() {
        Ok(Value::Str(text)) if !text.is_empty() => StringResult {
            state: ReadState::Ok,
            value: text.as_str().to_string(),
        },
        _ => StringResult {
            state: ReadState::Error,
            value: String::new(),
        },
    }
}

struct PidResult {
    state: ReadState,
    value: u32,
}

async fn read_process_id(
    connection: &PrivateConnection,
    deadline: Instant,
    owner: &str,
) -> PidResult {
    let reply = connection
        .call(
            BUS_NAME,
            BUS_PATH,
            BUS_INTERFACE,
            "GetConnectionUnixProcessID",
            &owner,
            BUS_NAME,
            "u",
            deadline,
        )
        .await;
    let reply = match reply {
        Ok(reply) => reply,
        Err(BusError::Missing) => {
            return PidResult {
                state: ReadState::Missing,
                value: 0,
            };
        }
        Err(_) => {
            return PidResult {
                state: ReadState::Error,
                value: 0,
            };
        }
    };
    if reply.body().len() > MAX_PID_REPLY_BYTES {
        return PidResult {
            state: ReadState::Error,
            value: 0,
        };
    }
    match reply.body().deserialize::<u32>() {
        Ok(value) => PidResult {
            state: ReadState::Ok,
            value,
        },
        Err(_) => PidResult {
            state: ReadState::Error,
            value: 0,
        },
    }
}

enum ItemMatch {
    NotMatched,
    Matched,
    Error,
}

/// The watcher lists either a bare bus name or `service/StatusNotifierItem`;
/// only the exact `/StatusNotifierItem` path is in contract. The service must
/// resolve through the bus daemon to this process and answer as an SNI item.
async fn match_registered_item(
    connection: &PrivateConnection,
    entry: &str,
    deadline: Instant,
) -> ItemMatch {
    let (service, path_ok) = match entry.split_once('/') {
        Some((service, rest)) => (service, rest == ITEM_PATH_ELEMENT),
        None => (entry, true),
    };
    if service.is_empty() || !path_ok {
        return ItemMatch::NotMatched;
    }
    if service.len() > MAX_SERVICE_NAME_BYTES {
        return ItemMatch::Error;
    }

    let owner = bus::name_owner(connection, deadline, service).await;
    if owner.state != ReadState::Ok {
        return if owner.state == ReadState::Error {
            ItemMatch::Error
        } else {
            ItemMatch::NotMatched
        };
    }
    let pid = read_process_id(connection, deadline, &owner.value).await;
    if pid.state != ReadState::Ok {
        return if pid.state == ReadState::Error {
            ItemMatch::Error
        } else {
            ItemMatch::NotMatched
        };
    }
    if pid.value != std::process::id() {
        return ItemMatch::NotMatched;
    }

    // A foreign name in the watcher's list is never enough: the registered
    // object must answer as a StatusNotifierItem on the resolved connection.
    let id = read_item_id(connection, &owner.value, deadline).await;
    match id.state {
        ReadState::Ok => ItemMatch::Matched,
        ReadState::Missing => ItemMatch::NotMatched,
        ReadState::Error => ItemMatch::Error,
    }
}

/// Classify a signal as a relevant invalidation without using its payload as
/// evidence. A malformed or oversized pertinent signal fails closed.
pub(super) fn classify_signal(message: &Message) -> Result<SignalRelevance, ()> {
    if message.message_type() != Type::Signal {
        return Ok(SignalRelevance::Unrelated);
    }
    let header = message.header();
    let (Some(sender), Some(interface), Some(member), Some(path)) = (
        header.sender().map(|value| value.as_str()),
        header.interface().map(|value| value.as_str()),
        header.member().map(|value| value.as_str()),
        header.path().map(|value| value.as_str()),
    ) else {
        return Ok(SignalRelevance::Unrelated);
    };

    if interface == BUS_INTERFACE {
        if sender != BUS_NAME || member != "NameOwnerChanged" {
            return Ok(SignalRelevance::Unrelated);
        }
        return first_string_argument(message, WATCHER_NAME);
    }
    if path != WATCHER_PATH {
        return Ok(SignalRelevance::Unrelated);
    }
    if interface == PROPERTIES_INTERFACE {
        if member != "PropertiesChanged" {
            return Ok(SignalRelevance::Unrelated);
        }
        return first_string_argument(message, WATCHER_INTERFACE);
    }
    if interface == WATCHER_INTERFACE
        && matches!(
            member,
            "StatusNotifierItemRegistered"
                | "StatusNotifierItemUnregistered"
                | "StatusNotifierHostRegistered"
                | "StatusNotifierHostUnregistered"
        )
    {
        ensure_signal_body_bound(message)?;
        return Ok(SignalRelevance::Relevant);
    }
    Ok(SignalRelevance::Unrelated)
}

fn ensure_signal_body_bound(message: &Message) -> Result<(), ()> {
    if message.body().len() > MAX_SIGNAL_BODY_BYTES {
        Err(())
    } else {
        Ok(())
    }
}

fn first_string_argument(message: &Message, expected: &str) -> Result<SignalRelevance, ()> {
    ensure_signal_body_bound(message)?;
    let body = message.body();
    let first: String = body
        .data()
        .deserialize_for_signature::<_, String>("s")
        .map(|(value, _)| value)
        .map_err(|_| ())?;
    Ok(if first == expected {
        SignalRelevance::Relevant
    } else {
        SignalRelevance::Unrelated
    })
}

/// Counts messages and relevant invalidations within one snapshot attempt.
/// The revision survives bound resets and is compared before and after a
/// snapshot so stale in-flight snapshots are rejected.
#[derive(Debug, Default)]
pub(super) struct SignalTracker {
    revision: u64,
    messages: usize,
    signals: usize,
}

impl SignalTracker {
    pub(super) fn new() -> Self {
        Self::default()
    }

    pub(super) fn revision(&self) -> u64 {
        self.revision
    }

    pub(super) fn reset_bounds(&mut self) {
        self.messages = 0;
        self.signals = 0;
    }

    /// Record one stream message. Returns whether it was a relevant signal.
    pub(super) fn note(&mut self, message: &Message) -> Result<bool, ()> {
        self.messages = self.messages.checked_add(1).ok_or(())?;
        if self.messages > MAX_MESSAGES_PER_SNAPSHOT {
            return Err(());
        }
        if classify_signal(message)? == SignalRelevance::Unrelated {
            return Ok(false);
        }
        self.signals = self.signals.checked_add(1).ok_or(())?;
        if self.signals > MAX_SIGNALS_PER_SNAPSHOT {
            return Err(());
        }
        self.revision = self.revision.wrapping_add(1);
        Ok(true)
    }
}

/// Poll every message currently buffered on the stream, without waiting.
pub(super) async fn drain_ready(
    stream: &mut MessageStream,
    tracker: &mut SignalTracker,
) -> Result<(), ()> {
    std::future::poll_fn(|cx| {
        loop {
            match Stream::poll_next(std::pin::Pin::new(&mut *stream), cx) {
                std::task::Poll::Pending => return std::task::Poll::Ready(Ok(())),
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
    })
    .await
}

/// Await the next message from the stream.
pub(super) async fn next_message(stream: &mut MessageStream) -> Option<zbus::Result<Message>> {
    std::future::poll_fn(|cx| Stream::poll_next(std::pin::Pin::new(&mut *stream), cx)).await
}
