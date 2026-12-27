//! Minimal private D-Bus boundary for Linux desktop services.
//!
//! Only one explicit, validated local Unix session address is accepted. No
//! ambient address lookup, service activation or fallback transport list is
//! used. Every connection is private to its caller; the caller owns its
//! deadline and cancellation through a Tokio runtime handle.

use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt;
use std::path::PathBuf;
use std::pin::Pin;
use std::time::{Duration, Instant};

use serde::Serialize;
use tokio::runtime::Handle;
use zbus::address::transport::{Transport, Unix, UnixSocket};
use zbus::connection::Builder;
use zbus::export::futures_core::Stream as _;
use zbus::message::{Flags, Type};
use zbus::zvariant::DynamicType;
use zbus::{Address, Connection, Message, MessageStream};

/// Largest accepted operation budget, matching the historical libdbus clamp.
pub const MAX_BUDGET: Duration = Duration::from_millis(60_000);

const BUS_NAME: &str = "org.freedesktop.DBus";
const BUS_PATH: &str = "/org/freedesktop/DBus";
const BUS_INTERFACE: &str = "org.freedesktop.DBus";
const MISSING_OWNER: &str = "org.freedesktop.DBus.Error.NameHasNoOwner";
const MISSING_SERVICE: &str = "org.freedesktop.DBus.Error.ServiceUnknown";
const MAX_NAME_REPLY_BYTES: usize = 512;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadState {
    Ok,
    Missing,
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StringResult {
    pub state: ReadState,
    pub value: String,
}

impl StringResult {
    fn error() -> Self {
        Self {
            state: ReadState::Error,
            value: String::new(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BusError {
    Invalid,
    TimedOut,
    Missing,
    Failed,
}

/// Clamp a millisecond budget to the supported positive range.
pub fn bounded_budget(budget: Duration) -> Duration {
    if budget.is_zero() || budget > MAX_BUDGET {
        return Duration::ZERO;
    }
    Duration::from_millis(budget.as_millis() as u64)
}

/// Remaining time before a deadline, clamped to the historical maximum.
pub fn remaining(deadline: Instant) -> Duration {
    let now = Instant::now();
    if deadline <= now {
        return Duration::ZERO;
    }
    (deadline - now).min(MAX_BUDGET)
}

/// Rust strings are already UTF-8; D-Bus additionally forbids embedded NULs.
pub fn is_valid_dbus_string(text: &str) -> bool {
    !text.contains('\0')
}

fn decode_hex(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn decode_address_value(value: &str) -> Option<Vec<u8>> {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        if byte == b'%' {
            let high = decode_hex(*bytes.get(index + 1)?)?;
            let low = decode_hex(*bytes.get(index + 2)?)?;
            decoded.push((high << 4) | low);
            index += 3;
        } else if byte.is_ascii_alphanumeric()
            || matches!(byte, b'-' | b'_' | b'/' | b'.' | b'\\' | b'*')
        {
            decoded.push(byte);
            index += 1;
        } else {
            return None;
        }
    }
    Some(decoded)
}

struct ParsedLocalAddress {
    abstract_socket: bool,
    name: Vec<u8>,
    guid: Option<String>,
}

fn parse_local_session_address(address: &str) -> Option<ParsedLocalAddress> {
    if address.is_empty() || address.contains(';') || address.starts_with(' ') {
        return None;
    }
    let (base, guid) = match address.split_once(',') {
        Some((base, options)) => {
            let guid = options.strip_prefix("guid=")?;
            if guid.len() != 32 || !guid.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return None;
            }
            (base, Some(guid.to_string()))
        }
        None => (address, None),
    };
    let (abstract_socket, raw) = match base.strip_prefix("unix:path=") {
        Some(value) => (false, value),
        None => (true, base.strip_prefix("unix:abstract=")?),
    };
    let name = decode_address_value(raw)?;
    if name.is_empty() || name.contains(&0) {
        return None;
    }
    if !abstract_socket && name.first() != Some(&b'/') {
        return None;
    }
    Some(ParsedLocalAddress {
        abstract_socket,
        name,
        guid,
    })
}

/// Parse one explicit local Unix session address into a zbus address.
///
/// Percent escapes are decoded here because zbus keeps Unix paths as given,
/// while the D-Bus address format permits percent-encoding.
pub fn local_session_address(address: &str) -> Option<Address> {
    let parsed = parse_local_session_address(address)?;
    let name = OsString::from_vec(parsed.name);
    let socket = if parsed.abstract_socket {
        UnixSocket::Abstract(name)
    } else {
        UnixSocket::File(PathBuf::from(name))
    };
    let mut result = Address::new(Transport::Unix(Unix::new(socket)));
    if let Some(guid) = parsed.guid {
        let guid = zbus::Guid::try_from(guid.as_str()).ok()?;
        result = result.set_guid(guid).ok()?;
    }
    Some(result)
}

/// Exactly one explicit local Unix-socket session address; no autolaunch,
/// unixexec, TCP, runtime lookup or fallback list.
pub fn is_local_session_address(address: &str) -> bool {
    parse_local_session_address(address).is_some()
}

/// A private connection whose internal zbus executor is driven by the injected
/// Tokio runtime. Dropping the value closes the connection and lets the tiny
/// driver task observe the empty executor and exit.
pub struct PrivateConnection {
    connection: Connection,
    _driver: tokio::task::JoinHandle<()>,
}

impl PrivateConnection {
    /// Open a fresh private connection using the explicit address and budget.
    pub async fn open(
        address: &str,
        deadline: Instant,
        runtime: &Handle,
    ) -> Result<Self, BusError> {
        let parsed = local_session_address(address).ok_or(BusError::Invalid)?;
        if remaining(deadline).is_zero() {
            return Err(BusError::TimedOut);
        }
        let builder = Builder::address(parsed)
            .map_err(|_| BusError::Invalid)?
            .internal_executor(false);
        let connection = tokio::time::timeout_at(tokio_deadline(deadline), builder.build())
            .await
            .map_err(|_| BusError::TimedOut)?
            .map_err(|_| BusError::Failed)?;
        let executor = connection.executor().clone();
        let driver = runtime.spawn(async move {
            while !executor.is_empty() {
                executor.tick().await;
            }
        });
        Ok(Self {
            connection,
            _driver: driver,
        })
    }

    /// Create a message stream that receives every message on this private
    /// connection. The caller must keep polling it; no match rule is added.
    pub(crate) fn message_stream(&self) -> MessageStream {
        MessageStream::from(&self.connection)
    }

    /// Send one method call with NoAutoStart and require an exact reply sender
    /// and wire signature before returning the reply message.
    #[allow(clippy::too_many_arguments)]
    pub async fn call<B>(
        &self,
        destination: &str,
        path: &str,
        interface: &str,
        member: &str,
        body: &B,
        expected_sender: &str,
        expected_signature: &str,
        deadline: Instant,
    ) -> Result<Message, BusError>
    where
        B: Serialize + DynamicType,
    {
        if remaining(deadline).is_zero() {
            return Err(BusError::TimedOut);
        }
        let mut builder = Message::method_call(path, member)
            .map_err(|_| BusError::Invalid)?
            .interface(interface)
            .map_err(|_| BusError::Invalid)?
            .destination(destination)
            .map_err(|_| BusError::Invalid)?
            .with_flags(Flags::NoAutoStart)
            .map_err(|_| BusError::Invalid)?;
        if let Some(sender) = self.connection.unique_name() {
            builder = builder
                .sender(sender.as_str())
                .map_err(|_| BusError::Invalid)?;
        }
        let message = builder.build(body).map_err(|_| BusError::Invalid)?;
        let serial = message.primary_header().serial_num();
        let mut stream = MessageStream::from(&self.connection);
        tokio::time::timeout_at(tokio_deadline(deadline), self.connection.send(&message))
            .await
            .map_err(|_| BusError::TimedOut)?
            .map_err(|_| BusError::Failed)?;
        loop {
            let next = std::future::poll_fn(|cx| Pin::new(&mut stream).poll_next(cx));
            let item = tokio::time::timeout_at(tokio_deadline(deadline), next)
                .await
                .map_err(|_| BusError::TimedOut)?;
            let Some(item) = item else {
                return Err(BusError::Failed);
            };
            let reply = item.map_err(|_| BusError::Failed)?;
            match reply.message_type() {
                Type::MethodReturn | Type::Error => {
                    if reply.header().reply_serial() != Some(serial) {
                        continue;
                    }
                    if reply.header().sender().map(|sender| sender.as_str())
                        != Some(expected_sender)
                    {
                        return Err(BusError::Failed);
                    }
                    if reply.message_type() == Type::Error {
                        let name = reply
                            .header()
                            .error_name()
                            .map(|name| name.as_str().to_string())
                            .unwrap_or_default();
                        return Err(
                            if matches!(name.as_str(), MISSING_OWNER | MISSING_SERVICE) {
                                BusError::Missing
                            } else {
                                BusError::Failed
                            },
                        );
                    }
                    if exact_wire_signature(&reply).as_deref() != Some(expected_signature) {
                        return Err(BusError::Failed);
                    }
                    return Ok(reply);
                }
                _ => continue,
            }
        }
    }
}

/// Ask the bus daemon for the unique owner of a service name.
pub async fn name_owner(
    connection: &PrivateConnection,
    deadline: Instant,
    service: &str,
) -> StringResult {
    let reply = connection
        .call(
            BUS_NAME,
            BUS_PATH,
            BUS_INTERFACE,
            "GetNameOwner",
            &service,
            BUS_NAME,
            "s",
            deadline,
        )
        .await;
    let reply = match reply {
        Ok(reply) => reply,
        Err(BusError::Missing) => {
            return StringResult {
                state: ReadState::Missing,
                value: String::new(),
            };
        }
        Err(_) => return StringResult::error(),
    };
    if reply.body().len() > MAX_NAME_REPLY_BYTES {
        return StringResult::error();
    }
    match reply.body().deserialize::<String>() {
        Ok(owner) if owner.starts_with(':') && owner.len() > 1 => StringResult {
            state: ReadState::Ok,
            value: owner,
        },
        _ => StringResult::error(),
    }
}

/// Register one bus match rule with the remaining budget and no activation.
pub async fn add_match_rule(connection: &PrivateConnection, deadline: Instant, rule: &str) -> bool {
    connection
        .call(
            BUS_NAME,
            BUS_PATH,
            BUS_INTERFACE,
            "AddMatch",
            &rule,
            BUS_NAME,
            "",
            deadline,
        )
        .await
        .is_ok()
}

fn tokio_deadline(deadline: Instant) -> tokio::time::Instant {
    tokio::time::Instant::from_std(deadline)
}

fn align(value: usize, alignment: usize) -> Option<usize> {
    value
        .checked_add(alignment.checked_sub(1)?)
        .map(|value| value & !(alignment - 1))
}

fn read_u32(bytes: &[u8], offset: usize, big_endian: bool) -> Option<u32> {
    let slice: [u8; 4] = bytes.get(offset..offset.checked_add(4)?)?.try_into().ok()?;
    Some(if big_endian {
        u32::from_be_bytes(slice)
    } else {
        u32::from_le_bytes(slice)
    })
}

/// Extract the exact wire signature string of a message header.
///
/// zbus normalizes parsed signatures, which cannot distinguish a single
/// struct argument `(vo)` from two arguments `vo`; comparing the raw header
/// field keeps the historical exact-signature check.
fn exact_wire_signature(message: &Message) -> Option<String> {
    let all = message.data().bytes();
    if all.len() < 16 {
        return None;
    }
    let big_endian = match all[0] {
        b'l' => false,
        b'B' => true,
        _ => return None,
    };
    let fields_len = usize::try_from(read_u32(all, 12, big_endian)?).ok()?;
    let end = 16usize.checked_add(fields_len)?;
    let bytes = all.get(..end)?;
    let mut position = 16usize;
    let mut signature = None;
    while position < end {
        position = align(position, 8)?;
        if position >= end {
            break;
        }
        let code = *bytes.get(position)?;
        position += 1;
        let signature_len = usize::from(*bytes.get(position)?);
        position += 1;
        let field_signature = bytes.get(position..position.checked_add(signature_len)?)?;
        position += signature_len;
        if *bytes.get(position)? != 0 {
            return None;
        }
        position += 1;
        match field_signature {
            b"g" => {
                let len = usize::from(*bytes.get(position)?);
                position += 1;
                let value = bytes.get(position..position.checked_add(len)?)?;
                position += len;
                if *bytes.get(position)? != 0 {
                    return None;
                }
                position += 1;
                if code == 8 {
                    if signature.is_some() {
                        return None;
                    }
                    signature = Some(std::str::from_utf8(value).ok()?.to_string());
                }
            }
            b"s" | b"o" => {
                position = align(position, 4)?;
                let len = usize::try_from(read_u32(bytes, position, big_endian)?).ok()?;
                position += 4;
                let value_end = position.checked_add(len)?;
                if *bytes.get(value_end)? != 0 {
                    return None;
                }
                if value_end >= end {
                    return None;
                }
                position = value_end + 1;
            }
            b"u" => {
                position = align(position, 4)?;
                position = position.checked_add(4)?;
                if position > end {
                    return None;
                }
            }
            _ => return None,
        }
    }
    Some(signature.unwrap_or_default())
}
