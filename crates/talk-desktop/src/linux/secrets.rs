//! Linux Secret Service persistent credential backend.
//!
//! Each credential operation opens a fresh private connection, pins the
//! current unique owner of `org.freedesktop.secrets`, verifies every reply
//! sender and signature, and runs under one total deadline. No activation,
//! cache, fallback store, plaintext write or secret logging is used.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use serde::Serialize;
use tokio::runtime::Handle;
use zbus::zvariant::{DynamicType, ObjectPath, OwnedObjectPath, Value};

use super::bus::{self, PrivateConnection, ReadState};
use crate::profile::{CredentialBackend, CredentialError, CredentialWrite};

const SERVICE_NAME: &str = "org.freedesktop.secrets";
const SERVICE_PATH: &str = "/org/freedesktop/secrets";
const SERVICE_INTERFACE: &str = "org.freedesktop.Secret.Service";
const COLLECTION_INTERFACE: &str = "org.freedesktop.Secret.Collection";
const ITEM_INTERFACE: &str = "org.freedesktop.Secret.Item";
const CONTENT_TYPE: &str = "text/plain; charset=utf-8";
const APPLICATION: &str = "NextcloudTalkQtNative";
const LABEL_KEY: &str = "org.freedesktop.Secret.Item.Label";
const ATTRIBUTES_KEY: &str = "org.freedesktop.Secret.Item.Attributes";
const MAX_SECRET_BYTES: usize = 64 * 1024;
const MAX_ID_BYTES: usize = 1024;
const MAX_METADATA_REPLY_BYTES: usize = 4 * 1024;
const MAX_REPLY_OVERHEAD: usize = 1024;
const MAX_SECRET_REPLY_BYTES: usize = MAX_SECRET_BYTES + MAX_REPLY_OVERHEAD;
const OPERATION_BUDGET: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    Read,
    Create,
    Replace,
    Erase,
}

/// Real default-collection Secret Service backend for worker-thread use.
///
/// The explicit validated local session bus address and the host runtime
/// handle are injected once; no runtime is created per operation.
pub struct LinuxSecretService {
    address: String,
    runtime: Handle,
}

impl LinuxSecretService {
    /// Create the backend for one explicit session bus address.
    pub fn new(address: impl Into<String>, runtime: Handle) -> Self {
        Self {
            address: address.into(),
            runtime,
        }
    }

    fn run(&self, action: Action, id: &str, value: &str) -> Result<String, CredentialError> {
        validate(action, id, value)?;
        let deadline = Instant::now() + OPERATION_BUDGET;
        self.runtime.block_on(async {
            tokio::time::timeout_at(
                tokio::time::Instant::from_std(deadline),
                run_operation(&self.address, &self.runtime, action, id, value, deadline),
            )
            .await
            .unwrap_or(Err(CredentialError::Unavailable))
        })
    }
}

impl CredentialBackend for LinuxSecretService {
    fn persistent(&self) -> bool {
        true
    }

    fn read(&mut self, id: &str) -> Result<String, CredentialError> {
        self.run(Action::Read, id, "")
    }

    fn write(
        &mut self,
        id: &str,
        value: &str,
        mode: CredentialWrite,
    ) -> Result<(), CredentialError> {
        let action = match mode {
            CredentialWrite::CreateOnly => Action::Create,
            CredentialWrite::Replace => Action::Replace,
        };
        self.run(action, id, value).map(|_| ())
    }

    fn erase(&mut self, id: &str) -> Result<(), CredentialError> {
        self.run(Action::Erase, id, "").map(|_| ())
    }
}

fn validate(action: Action, id: &str, value: &str) -> Result<(), CredentialError> {
    if id.is_empty()
        || id.len() > MAX_ID_BYTES
        || !bus::is_valid_dbus_string(id)
        || value.len() > MAX_SECRET_BYTES
        || !bus::is_valid_dbus_string(value)
        || (matches!(action, Action::Create | Action::Replace) && value.is_empty())
    {
        return Err(CredentialError::Invalid);
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn invoke<B>(
    connection: &PrivateConnection,
    owner: &str,
    path: &str,
    interface: &str,
    member: &str,
    expected_signature: &str,
    body: &B,
    deadline: Instant,
) -> Result<zbus::Message, CredentialError>
where
    B: Serialize + DynamicType,
{
    connection
        .call(
            owner,
            path,
            interface,
            member,
            body,
            owner,
            expected_signature,
            deadline,
        )
        .await
        .map_err(|_| CredentialError::Unavailable)
}

fn check_reply_size(reply: &zbus::Message, max: usize) -> Result<(), CredentialError> {
    if reply.body().len() > max {
        return Err(CredentialError::Unavailable);
    }
    Ok(())
}

async fn read_alias(
    connection: &PrivateConnection,
    owner: &str,
    alias: &str,
    deadline: Instant,
) -> Result<String, CredentialError> {
    let reply = invoke(
        connection,
        owner,
        SERVICE_PATH,
        SERVICE_INTERFACE,
        "ReadAlias",
        "o",
        &alias,
        deadline,
    )
    .await?;
    check_reply_size(&reply, MAX_METADATA_REPLY_BYTES)?;
    let path: OwnedObjectPath = reply
        .body()
        .deserialize()
        .map_err(|_| CredentialError::Unavailable)?;
    Ok(path.as_str().to_string())
}

fn plain_session_output(output: &Value<'_>) -> bool {
    match output {
        Value::Str(text) => text.as_str().is_empty(),
        // KWallet encodes the specified empty string as an empty QByteArray.
        Value::Array(array) => array.is_empty() && array.signature().to_string_no_parens() == "ay",
        _ => false,
    }
}

fn decode_secret(reply: &zbus::Message, session: &str) -> Result<String, CredentialError> {
    check_reply_size(reply, MAX_SECRET_REPLY_BYTES)?;
    let (secret_session, parameters, bytes, _content_type): (
        OwnedObjectPath,
        Vec<u8>,
        Vec<u8>,
        String,
    ) = reply
        .body()
        .deserialize()
        .map_err(|_| CredentialError::Unavailable)?;
    if secret_session.as_str() != session || !parameters.is_empty() {
        return Err(CredentialError::Unavailable);
    }
    if bytes.is_empty() || bytes.len() > MAX_SECRET_BYTES {
        return Err(CredentialError::Unavailable);
    }
    let text = String::from_utf8(bytes).map_err(|_| CredentialError::Unavailable)?;
    if !bus::is_valid_dbus_string(&text) {
        return Err(CredentialError::Unavailable);
    }
    Ok(text)
}

async fn run_operation(
    address: &str,
    runtime: &Handle,
    action: Action,
    id: &str,
    value: &str,
    deadline: Instant,
) -> Result<String, CredentialError> {
    let connection = PrivateConnection::open(address, deadline, runtime)
        .await
        .map_err(|_| CredentialError::Unavailable)?;
    let owner = bus::name_owner(&connection, deadline, SERVICE_NAME).await;
    if owner.state != ReadState::Ok || !owner.value.starts_with(':') || owner.value.len() <= 1 {
        return Err(CredentialError::Unavailable);
    }
    let owner = owner.value;

    let collection = read_alias(&connection, &owner, "default", deadline).await?;
    if collection == "/" {
        return Err(CredentialError::Unavailable);
    }
    // A default alias pointing at the transient session collection is not
    // durable storage; a successful read-back there must not count.
    let session_collection = read_alias(&connection, &owner, "session", deadline).await?;
    if collection == session_collection {
        return Err(CredentialError::Unavailable);
    }

    let attributes = HashMap::from([("application", APPLICATION), ("account-id", id)]);
    let matches = invoke(
        &connection,
        &owner,
        &collection,
        COLLECTION_INTERFACE,
        "SearchItems",
        "ao",
        &attributes,
        deadline,
    )
    .await?;
    check_reply_size(&matches, MAX_METADATA_REPLY_BYTES)?;
    let items: Vec<OwnedObjectPath> = matches
        .body()
        .deserialize()
        .map_err(|_| CredentialError::Unavailable)?;
    let mut items = items.into_iter();
    let item = match (items.next(), items.next()) {
        (Some(_), Some(_)) => return Err(CredentialError::Conflict),
        (Some(first), None) => {
            if first.as_str() == "/" {
                return Err(CredentialError::Conflict);
            }
            if action == Action::Create {
                return Err(CredentialError::Conflict);
            }
            Some(first.as_str().to_string())
        }
        (None, _) => {
            if matches!(action, Action::Read | Action::Erase) {
                return Ok(String::new());
            }
            None
        }
    };

    if action == Action::Erase {
        let item = item.ok_or(CredentialError::Unavailable)?;
        let reply = invoke(
            &connection,
            &owner,
            &item,
            ITEM_INTERFACE,
            "Delete",
            "o",
            &(),
            deadline,
        )
        .await?;
        check_reply_size(&reply, MAX_METADATA_REPLY_BYTES)?;
        let deleted: OwnedObjectPath = reply
            .body()
            .deserialize()
            .map_err(|_| CredentialError::Unavailable)?;
        if deleted.as_str() != "/" {
            return Err(CredentialError::Unavailable);
        }
        return Ok(String::new());
    }

    let open_body = ("plain", Value::new(""));
    let opened = invoke(
        &connection,
        &owner,
        SERVICE_PATH,
        SERVICE_INTERFACE,
        "OpenSession",
        "vo",
        &open_body,
        deadline,
    )
    .await?;
    check_reply_size(&opened, MAX_METADATA_REPLY_BYTES)?;
    let opened_body = opened.body();
    let (output, session): (Value<'_>, OwnedObjectPath) = opened_body
        .deserialize()
        .map_err(|_| CredentialError::Unavailable)?;
    if !plain_session_output(&output) || session.as_str() == "/" {
        return Err(CredentialError::Unavailable);
    }
    let session = session.as_str().to_string();

    if action == Action::Read {
        let item = item.ok_or(CredentialError::Unavailable)?;
        let session_path =
            ObjectPath::try_from(session.as_str()).map_err(|_| CredentialError::Unavailable)?;
        let reply = invoke(
            &connection,
            &owner,
            &item,
            ITEM_INTERFACE,
            "GetSecret",
            "(oayays)",
            &session_path,
            deadline,
        )
        .await?;
        return decode_secret(&reply, &session);
    }

    let session_path =
        ObjectPath::try_from(session.as_str()).map_err(|_| CredentialError::Unavailable)?;
    let secret_parameters = Vec::<u8>::new();
    let secret_bytes = value.as_bytes().to_vec();
    if let Some(item) = item {
        let secret = (session_path, secret_parameters, secret_bytes, CONTENT_TYPE);
        let body = (secret,);
        let reply = invoke(
            &connection,
            &owner,
            &item,
            ITEM_INTERFACE,
            "SetSecret",
            "",
            &body,
            deadline,
        )
        .await?;
        check_reply_size(&reply, MAX_METADATA_REPLY_BYTES)?;
        return Ok(String::new());
    }

    let attributes = HashMap::from([("application", APPLICATION), ("account-id", id)]);
    let attributes_value = Value::new(attributes);
    let label = format!("{APPLICATION} ({id})");
    let mut properties: HashMap<&str, Value> = HashMap::new();
    properties.insert(LABEL_KEY, Value::new(label.as_str()));
    properties.insert(ATTRIBUTES_KEY, attributes_value);
    let secret = (session_path, secret_parameters, secret_bytes, CONTENT_TYPE);
    let body = (properties, secret, false);
    let created = invoke(
        &connection,
        &owner,
        &collection,
        COLLECTION_INTERFACE,
        "CreateItem",
        "oo",
        &body,
        deadline,
    )
    .await?;
    check_reply_size(&created, MAX_METADATA_REPLY_BYTES)?;
    let (created_item, prompt): (OwnedObjectPath, OwnedObjectPath) =
        created
            .body()
            .deserialize()
            .map_err(|_| CredentialError::Unavailable)?;
    if created_item.as_str() == "/" || prompt.as_str() != "/" {
        return Err(CredentialError::Unavailable);
    }
    Ok(String::new())
}
