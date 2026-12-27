//! Desktop-only services. No fallback to a default bus, service activation or shell.
use super::bus::{self, PrivateConnection};
use crate::attachments::AttachmentPath;
use std::{
    collections::HashMap,
    pin::Pin,
    process::Stdio,
    time::{Duration, Instant},
};
use tokio::{io::AsyncWriteExt, runtime::Handle, time::timeout};
use zbus::{
    export::futures_core::Stream,
    zvariant::{OwnedObjectPath, OwnedValue, Value},
};

const PORTAL: &str = "org.freedesktop.portal.Desktop";
const REQUEST: &str = "org.freedesktop.portal.Request";
const NOTIFY: &str = "org.freedesktop.Notifications";
const NOTIFY_PATH: &str = "/org/freedesktop/Notifications";

async fn pinned(
    address: &str,
    until: Instant,
    service: &str,
) -> Result<(PrivateConnection, String), ()> {
    let bus = PrivateConnection::open(address, until, &Handle::current())
        .await
        .map_err(|_| ())?;
    let owner = bus::name_owner(&bus, until, service).await;
    if owner.state != bus::ReadState::Ok {
        return Err(());
    }
    Ok((bus, owner.value))
}

const DESKTOP: &str = "/org/freedesktop/portal/desktop";
type Values = HashMap<String, OwnedValue>;

async fn portal() -> Result<(PrivateConnection, String), ()> {
    let address = std::env::var("DBUS_SESSION_BUS_ADDRESS").map_err(|_| ())?;
    let until = Instant::now() + Duration::from_secs(3);
    let (bus, owner) = pinned(&address, until, PORTAL).await?;
    let rule = format!("type='signal',sender='{owner}',interface='{REQUEST}',member='Response'");
    if !bus::add_match_rule(&bus, until, &rule).await {
        return Err(());
    }
    Ok((bus, owner))
}

async fn request<B: serde::Serialize + zbus::zvariant::DynamicType>(
    bus: &PrivateConnection,
    owner: &str,
    interface: &str,
    method: &str,
    args: &B,
) -> Result<Option<Values>, ()> {
    let mut stream = bus.message_stream();
    let reply = bus
        .call(
            owner,
            DESKTOP,
            interface,
            method,
            args,
            owner,
            "o",
            Instant::now() + Duration::from_secs(3),
        )
        .await
        .map_err(|_| ())?;
    if reply.body().len() > 1024 {
        return Err(());
    }
    let path = reply
        .body()
        .deserialize::<OwnedObjectPath>()
        .map_err(|_| ())?;
    if !path
        .as_str()
        .starts_with("/org/freedesktop/portal/desktop/request/")
    {
        return Err(());
    }
    timeout(Duration::from_secs(120), async {
        while let Some(Ok(signal)) =
            std::future::poll_fn(|cx| Pin::new(&mut stream).poll_next(cx)).await
        {
            let header = signal.header();
            if signal.message_type() != zbus::message::Type::Signal
                || header.sender().map(|n| n.as_str()) != Some(owner)
                || header.path().map(|n| n.as_str()) != Some(path.as_str())
                || header.interface().map(|n| n.as_str()) != Some(REQUEST)
                || header.member().map(|n| n.as_str()) != Some("Response")
            {
                continue;
            }
            if signal.body().len() > 65536 {
                return Err(());
            }
            let (code, values) = signal
                .body()
                .deserialize::<(u32, HashMap<String, OwnedValue>)>()
                .map_err(|_| ())?;
            if code == 1 {
                return Ok(None);
            }
            if code != 0 {
                return Err(());
            }
            return Ok(Some(values));
        }
        Err(())
    })
    .await
    .map_err(|_| ())?
}

pub async fn choose_file() -> Result<Option<AttachmentPath>, ()> {
    let (bus, owner) = portal().await?;
    let options = HashMap::from([
        ("multiple", Value::from(false)),
        ("directory", Value::from(false)),
    ]);
    let Some(mut values) = request(
        &bus,
        &owner,
        "org.freedesktop.portal.FileChooser",
        "OpenFile",
        &("", "Choose attachment", options),
    )
    .await?
    else {
        return Ok(None);
    };
    let uris = Vec::<String>::try_from(values.remove("uris").ok_or(())?).map_err(|_| ())?;
    let [raw] = uris.as_slice() else {
        return Err(());
    };
    local_attachment(raw).map(Some).ok_or(())
}

// Validate the original spelling, including dot segments that a URL parser
// would otherwise normalize away before showing the confirmation.
pub(super) fn local_attachment(uri: &str) -> Option<AttachmentPath> {
    let path = uri.strip_prefix("file://")?;
    if !path.starts_with('/') || path.contains(['?', '#']) {
        return None;
    }
    let decoded = percent_encoding::percent_decode_str(path)
        .decode_utf8()
        .ok()?;
    AttachmentPath::new(decoded.as_ref()).ok()
}

pub(crate) struct Cast {
    // The portal closes the session when this private connection goes away.
    _bus: PrivateConnection,
    pub fd: std::os::fd::OwnedFd,
    pub node: u32,
    pub serial: Option<u64>,
}

pub(crate) async fn choose_screen() -> Result<Option<Cast>, ()> {
    const CAST: &str = "org.freedesktop.portal.ScreenCast";
    let (bus, owner) = portal().await?;
    let options = HashMap::from([("session_handle_token", Value::from("talkcast"))]);
    let Some(mut response) = request(&bus, &owner, CAST, "CreateSession", &options).await? else {
        return Ok(None);
    };
    let path = String::try_from(response.remove("session_handle").ok_or(())?).map_err(|_| ())?;
    if !path.starts_with("/org/freedesktop/portal/desktop/session/") {
        return Err(());
    }
    let path = zbus::zvariant::ObjectPath::try_from(path).map_err(|_| ())?;
    let options = HashMap::from([
        ("types", Value::from(3u32)),
        ("multiple", Value::from(false)),
        ("cursor_mode", Value::from(2u32)),
    ]);
    if request(&bus, &owner, CAST, "SelectSources", &(&path, options))
        .await?
        .is_none()
    {
        return Ok(None);
    }
    let empty = HashMap::<&str, Value>::new();
    let Some(mut response) = request(&bus, &owner, CAST, "Start", &(&path, "", &empty)).await?
    else {
        return Ok(None);
    };
    let streams =
        Vec::<(u32, Values)>::try_from(response.remove("streams").ok_or(())?).map_err(|_| ())?;
    let [(node, mut properties)] = <[_; 1]>::try_from(streams).map_err(|_| ())?;
    if node == 0 || node == u32::MAX {
        return Err(());
    }
    let serial = properties
        .remove("pipewire-serial")
        .map(u64::try_from)
        .transpose()
        .map_err(|_| ())?;
    let reply = bus
        .call(
            &owner,
            DESKTOP,
            CAST,
            "OpenPipeWireRemote",
            &(path, empty),
            &owner,
            "h",
            Instant::now() + Duration::from_secs(3),
        )
        .await
        .map_err(|_| ())?;
    let fd = reply
        .body()
        .deserialize::<zbus::zvariant::OwnedFd>()
        .map_err(|_| ())?;
    Ok(Some(Cast {
        _bus: bus,
        fd: fd.into(),
        node,
        serial,
    }))
}

fn notification_text(text: &str, markup: bool) -> String {
    let plain: String = text.chars().filter(|c| !c.is_control()).take(300).collect();
    if markup {
        plain
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
    } else {
        plain
    }
}

async fn notify(
    address: &str,
    title: String,
    body: String,
    login: &tokio::sync::watch::Receiver<()>,
) {
    let until = Instant::now() + Duration::from_secs(2);
    let Ok((bus, owner)) = pinned(address, until, NOTIFY).await else {
        crate::logging::event("desktop notification service unavailable");
        return;
    };
    let actions: Vec<&str> = vec![];
    let hints = HashMap::from([
        ("desktop-entry", Value::from(crate::host::APP_ID)),
        ("category", Value::from("im.received")),
        ("urgency", Value::from(1u8)),
        ("suppress-sound", Value::from(true)),
    ]);
    // Ask the same pinned daemon that receives Notify. Keep the body
    // escaped if it sends an invalid reply or cannot report capabilities.
    let markup = bus
        .call(
            &owner,
            NOTIFY_PATH,
            NOTIFY,
            "GetCapabilities",
            &(),
            &owner,
            "as",
            until.min(Instant::now() + Duration::from_millis(500)),
        )
        .await
        .ok()
        .filter(|reply| reply.body().len() <= 4096)
        .and_then(|reply| reply.body().deserialize::<Vec<String>>().ok())
        .is_none_or(|caps| caps.iter().any(|c| c == "body-markup"));
    let args = (
        "Talk Native",
        0u32,
        "nextcloud-talk-slint",
        notification_text(&title, false),
        notification_text(&body, markup),
        actions,
        hints,
        -1i32,
    );
    if !matches!(login.has_changed(), Ok(false)) {
        return;
    }
    if bus
        .call(
            &owner,
            NOTIFY_PATH,
            NOTIFY,
            "Notify",
            &args,
            &owner,
            "u",
            until,
        )
        .await
        .is_err()
    {
        crate::logging::event("desktop notification failed");
    }
}

pub(crate) async fn message() -> std::io::Result<()> {
    // Only the bundled mono PCM16 asset is accepted, never user or server data.
    const WAV: &[u8] = include_bytes!("../../../../resources/sounds/message.wav");
    let mut child = tokio::process::Command::new("/usr/bin/paplay")
        .args(["--file-format=wav", "--client-name=Talk Native"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    child.stdin.take().unwrap().write_all(WAV).await?;
    if !child.wait().await?.success() {
        return Err(std::io::ErrorKind::BrokenPipe.into());
    }
    Ok(())
}

pub fn install_alerts(ui: &crate::Desktop, address: String, runtime: Handle) {
    let (retire, login) = tokio::sync::watch::channel(());
    ui.on_cancel_alerts(move || {
        retire.send_replace(());
    });
    let notifications = std::sync::Arc::new(tokio::sync::Semaphore::new(8));
    ui.on_alert(move |title, body, show| {
        if show && let Ok(slot) = notifications.clone().try_acquire_owned() {
            let address = address.clone();
            let mut active = login.clone();
            active.mark_unchanged();
            let check = active.clone();
            runtime.spawn(async move {
                let _slot = slot;
                tokio::select! {
                    biased;
                    _ = active.changed() => (),
                    _ = notify(&address,title.to_string(),body.to_string(), &check) => (),
                }
            });
        }
    });
}

#[cfg(test)]
mod notification_tests {
    use super::*;

    struct Daemon {
        markup: bool,
        received: tokio::sync::mpsc::UnboundedSender<(String, String)>,
    }

    #[zbus::interface(name = "org.freedesktop.Notifications")]
    impl Daemon {
        fn get_capabilities(&mut self) -> Vec<&'static str> {
            self.markup = !self.markup;
            if self.markup {
                vec!["body-markup"]
            } else {
                vec!["body"]
            }
        }

        #[allow(clippy::too_many_arguments)]
        fn notify(
            &self,
            _app: &str,
            _id: u32,
            _icon: &str,
            title: String,
            body: String,
            _actions: Vec<String>,
            _hints: Values,
            _timeout: i32,
        ) -> u32 {
            self.received.send((title, body)).unwrap();
            1
        }
    }

    #[tokio::test]
    #[ignore = "requires scripts/private-dbus-test.sh"]
    async fn only_markup_aware_bodies_are_escaped() {
        let address = crate::linux::secret_tests::fixture_address();
        let (received, mut replies) = tokio::sync::mpsc::unbounded_channel();
        let _daemon = zbus::connection::Builder::address(address.as_str())
            .unwrap()
            .name(NOTIFY)
            .unwrap()
            .serve_at(
                NOTIFY_PATH,
                Daemon {
                    markup: false,
                    received,
                },
            )
            .unwrap()
            .build()
            .await
            .unwrap();
        let (_retire, login) = tokio::sync::watch::channel(());
        for body in ["A &amp; B &lt;C&gt;", "A & B <C>"] {
            notify(&address, "A & B <C>".into(), "A & B <C>\n".into(), &login).await;
            assert_eq!(
                replies.try_recv().unwrap(),
                ("A & B <C>".into(), body.into())
            );
        }
    }
}

#[cfg(test)]
mod cast_tests {
    use super::*;
    use zbus::{Connection, zvariant::OwnedFd};

    struct Picker;
    const SESSION: &str = "/org/freedesktop/portal/desktop/session/test/talkcast";

    async fn respond(bus: &Connection, values: Values) -> OwnedObjectPath {
        let path = "/org/freedesktop/portal/desktop/request/test/picker";
        bus.emit_signal(None::<&str>, path, REQUEST, "Response", &(0u32, values))
            .await
            .unwrap();
        path.try_into().unwrap()
    }

    #[zbus::interface(name = "org.freedesktop.portal.ScreenCast")]
    impl Picker {
        async fn create_session(
            &self,
            _options: Values,
            #[zbus(connection)] bus: &Connection,
        ) -> OwnedObjectPath {
            respond(
                bus,
                Values::from([(
                    "session_handle".into(),
                    Value::from(SESSION).try_into().unwrap(),
                )]),
            )
            .await
        }
        async fn select_sources(
            &self,
            session: OwnedObjectPath,
            options: Values,
            #[zbus(connection)] bus: &Connection,
        ) -> OwnedObjectPath {
            assert_eq!(session.as_str(), SESSION);
            assert_eq!(u32::try_from(&options["types"]).unwrap(), 3);
            assert!(!bool::try_from(&options["multiple"]).unwrap());
            respond(bus, Values::new()).await
        }
        async fn start(
            &self,
            _session: OwnedObjectPath,
            _parent: String,
            _options: Values,
            #[zbus(connection)] bus: &Connection,
        ) -> OwnedObjectPath {
            let properties = Values::from([("pipewire-serial".into(), 77u64.into())]);
            let streams = Value::from(vec![(42u32, properties)]);
            respond(
                bus,
                Values::from([("streams".into(), streams.try_into().unwrap())]),
            )
            .await
        }
        #[zbus(name = "OpenPipeWireRemote")]
        fn open_remote(&self, _session: OwnedObjectPath, _options: Values) -> OwnedFd {
            let (fd, _other) = std::os::unix::net::UnixStream::pair().unwrap();
            std::os::fd::OwnedFd::from(fd).into()
        }
    }

    #[test]
    #[ignore = "requires scripts/private-dbus-test.sh"]
    fn screen_portal_returns_one_granted_node_and_fd() {
        let address = crate::linux::secret_tests::fixture_address();
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let _portal = zbus::connection::Builder::address(address.as_str())
                    .unwrap()
                    .name(PORTAL)
                    .unwrap()
                    .serve_at(DESKTOP, Picker)
                    .unwrap()
                    .build()
                    .await
                    .unwrap();
                let cast = choose_screen().await.unwrap().unwrap();
                assert_eq!((cast.node, cast.serial), (42, Some(77)));
                std::os::unix::net::UnixStream::from(cast.fd)
                    .local_addr()
                    .unwrap();
            });
    }
}
