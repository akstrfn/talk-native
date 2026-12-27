//! Project OCS list responses one row at a time. No rows leave this module
//! until the whole bounded body and its metadata have been verified.
use super::{ApiError, Value, extract_ocs_payload, validate_meta};
use crate::model::{Conversation, Message};
use serde::de::{DeserializeSeed, Deserializer, Error, MapAccess, SeqAccess, Visitor};
use std::fmt;

pub(crate) fn conversations(
    operation: &'static str,
    status: u16,
    body: &[u8],
) -> Result<Vec<Conversation>, ApiError> {
    List::Rooms
        .read(operation, status, body, |entry| {
            let object = entry
                .as_object()
                .ok_or_else(|| ApiError::parse(operation, "Expected conversation object"))?;
            super::parse_conversation(operation, object).map(Some)
        })?
        .ok_or_else(|| ApiError::parse(operation, "Expected conversations array"))
}

pub(crate) fn messages(
    operation: &'static str,
    status: u16,
    body: &[u8],
    token: &str,
) -> Result<Option<Vec<Message>>, ApiError> {
    let messages = List::Messages.read(operation, status, body, |row| Ok(message(row, token)))?;
    Ok(messages.map(ordered))
}

fn message(row: &Value, token: &str) -> Option<Message> {
    let object = row.as_object()?;
    super::matches_room(object, token).then(|| super::parse_message(object, token))
}

fn ordered(mut rows: Vec<Message>) -> Vec<Message> {
    rows.sort_by(|left, right| {
        left.timestamp
            .unwrap_or(i64::MIN)
            .cmp(&right.timestamp.unwrap_or(i64::MIN))
            .then_with(|| left.id.len().cmp(&right.id.len()))
            .then_with(|| left.id.cmp(&right.id))
    });
    rows
}

/// The share endpoint can return an object indexed by message ID. Only
/// this endpoint accepts that shape. Never infer identity from the key.
/// Preserve the page size before filtering so paging can continue.
pub(crate) fn shares(
    operation: &'static str,
    data: Option<Value>,
    token: &str,
) -> Result<(Vec<Message>, usize), ApiError> {
    let received;
    let rows = match data {
        None => return Ok((Vec::new(), 0)),
        Some(Value::Object(map)) if !map.contains_key("messages") => {
            received = map.len();
            map.into_iter()
                .filter_map(|(key, row)| {
                    let id = super::parse_object_id(&key)?;
                    let wire = row.get("id")?;
                    if wire.as_u64() != Some(id) && wire.as_str() != Some(&key) {
                        return None;
                    }
                    message(&row, token)
                })
                .collect()
        }
        Some(data) => {
            let rows = List::Messages.rows(operation, data)?;
            received = rows.len();
            rows.into_iter()
                .filter_map(|row| message(&row, token))
                .collect()
        }
    };
    Ok((ordered(rows), received))
}

#[derive(Clone, Copy)]
enum List {
    Rooms,
    Messages,
}

impl List {
    fn keys(self) -> &'static [&'static str] {
        match self {
            Self::Rooms => &["conversations", "rooms", "breakoutRooms", "breakout-rooms"],
            Self::Messages => &["messages"],
        }
    }

    fn rows(self, operation: &'static str, data: Value) -> Result<Vec<Value>, ApiError> {
        let value = match data {
            Value::Object(mut map) => self.keys().iter().find_map(|&key| map.remove(key)),
            value => Some(value),
        };
        match (self, value) {
            (_, Some(Value::Array(items))) => Ok(items),
            (Self::Messages, None) => Ok(Vec::new()),
            (Self::Messages, _) => Err(ApiError::parse(operation, "Expected messages array")),
            (Self::Rooms, _) => Err(ApiError::parse(operation, "Expected conversations array")),
        }
    }

    fn read<T>(
        self,
        operation: &'static str,
        status: u16,
        body: &[u8],
        project: impl Fn(&Value) -> Result<Option<T>, ApiError>,
    ) -> Result<Option<Vec<T>>, ApiError> {
        let mut json = serde_json::Deserializer::from_slice(body);
        let mut meta = None;
        let mut rows = Ok(Vec::new());
        let mut received = false;
        let visitor = Array {
            level: Level::Root,
            list: self,
            meta: &mut meta,
            emit: &mut |row| {
                received = true;
                if let Ok(items) = &mut rows {
                    match project(&row) {
                        Ok(Some(item)) => items.push(item),
                        Ok(None) => (),
                        Err(error) => rows = Err(error),
                    }
                }
            },
        };
        let items = match visitor.deserialize(&mut json).and_then(|()| json.end()) {
            Ok(()) => {
                validate_meta(operation, status, meta.as_ref(), false)?;
                rows?
            }
            // Missing, malformed or repeated fields need the ordinary parser's
            // exact errors, alias priority and last-key semantics.
            Err(error) if error.is_data() || body.is_empty() => {
                drop(json);
                drop(rows);
                drop(meta);
                let Some(data) = extract_ocs_payload(operation, status, body)?.data else {
                    return Ok(None);
                };
                let input = self.rows(operation, data)?;
                received = !input.is_empty();
                input
                    .into_iter()
                    .filter_map(|row| project(&row).transpose())
                    .collect::<Result<_, _>>()?
            }
            Err(_) => return Err(ApiError::parse(operation, "Failed to parse JSON response")),
        };
        // A filtered-out page cannot attest to an empty conversation or
        // supply a trustworthy cursor. Mixed pages still keep matching rows.
        if received && items.is_empty() {
            return Err(ApiError::protocol(operation, "No valid rows in response"));
        }
        Ok(Some(items))
    }
}

#[derive(Clone, Copy)]
enum Level {
    Root,
    Envelope,
    Data,
    Rows,
}

struct Array<'a> {
    level: Level,
    list: List,
    meta: &'a mut Option<Value>,
    emit: &'a mut dyn FnMut(Value),
}

impl<'de> DeserializeSeed<'de> for Array<'_> {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        match self.level {
            Level::Root | Level::Envelope => deserializer.deserialize_map(self),
            Level::Data => deserializer.deserialize_any(self),
            Level::Rows => deserializer.deserialize_seq(self),
        }
    }
}

impl<'de> Visitor<'de> for Array<'_> {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("an OCS response with a data array")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        let (keys, level): (&[&str], _) = match self.level {
            Level::Root => (&["ocs"], Level::Envelope),
            Level::Envelope => (&["data"], Level::Data),
            Level::Data => (self.list.keys(), Level::Rows),
            Level::Rows => return Err(A::Error::custom("expected array")),
        };
        let mut found = false;
        while let Some(key) = map.next_key::<String>()? {
            if keys.contains(&key.as_str()) {
                if found {
                    return Err(A::Error::custom("ambiguous response fields"));
                }
                map.next_value_seed(Array {
                    level,
                    list: self.list,
                    meta: self.meta,
                    emit: self.emit,
                })?;
                found = true;
            } else {
                let value = map.next_value::<Value>()?;
                if matches!(self.level, Level::Envelope) && key == "meta" {
                    *self.meta = Some(value);
                }
            }
        }
        if !found {
            return Err(A::Error::custom("missing response field"));
        }
        Ok(())
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut rows: A) -> Result<(), A::Error> {
        while let Some(row) = rows.next_element()? {
            (self.emit)(row);
        }
        Ok(())
    }
}
