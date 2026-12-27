//! Winit 0.30 emits no DroppedFile on Wayland. Listen on a separate event
//! queue on its display, requesting clipboard bytes only for an explicit paste.
use std::{
    collections::HashMap,
    os::fd::AsFd,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
    time::Duration,
};

use calloop::{EventLoop, channel};
use calloop_wayland_source::WaylandSource;
use slint::winit_030::{
    WinitWindowAccessor, invoke_from_active_event_loop,
    winit::{
        event_loop::OwnedDisplayHandle,
        platform::wayland::ActiveEventLoopExtWayland,
        raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle},
    },
};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    sync::{mpsc, oneshot, watch},
};
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle, WEnum,
    backend::Backend,
    delegate_noop, event_created_child,
    protocol::{
        wl_data_device::{self, WlDataDevice},
        wl_data_device_manager::{DndAction, WlDataDeviceManager},
        wl_data_offer::{self, WlDataOffer},
        wl_registry::{self, WlRegistry},
        wl_seat::WlSeat,
    },
};

use crate::attachments::AttachmentPath;

const URIS: &str = "text/uri-list";

// Capture the displayed login, selection and room revision on Enter, even
// while Slint is still reading the preceding drop. No room data crosses threads.
type Target = (u64, talk_core::session::SelectionId, u64);

#[derive(Clone, Default)]
pub(crate) struct DropTarget(watch::Sender<Option<Target>>);

impl DropTarget {
    pub fn set(&self, target: Option<Target>) {
        self.0
            .send_if_modified(|old| std::mem::replace(old, target) != target);
    }

    pub fn capture(&self) -> Option<watch::Receiver<Option<Target>>> {
        let current = self.0.subscribe();
        let active = current.borrow().is_some();
        active.then_some(current)
    }
}

struct Display {
    connection: Connection,
    _owner: OwnedDisplayHandle,
}

pub(crate) struct Drag {
    display: Arc<Display>,
    offer: WlDataOffer,
    surface: usize,
    target: watch::Receiver<Option<Target>>,
    dropped: oneshot::Receiver<bool>,
}

impl Drag {
    pub fn targets(&self, window: &slint::Window) -> bool {
        if self.target.has_changed().unwrap_or(true) {
            return false;
        }
        window.with_winit_window(|w| {
            matches!(w.window_handle().map(|h| h.as_raw()), Ok(RawWindowHandle::Wayland(h))
                if h.surface.as_ptr() as usize == self.surface)
        }) == Some(true)
    }

    pub async fn accept(&mut self) -> bool {
        dropped_copy(&mut self.dropped).await && !self.target.has_changed().unwrap_or(true)
    }

    pub async fn path(self) -> Option<AttachmentPath> {
        let (writer, reader) = tokio::net::unix::pipe::pipe().ok()?;
        self.offer.receive(URIS.into(), writer.as_fd());
        drop(writer);
        self.display.connection.flush().ok()?;
        let path = receive(reader).await?;
        self.offer.finish();
        Some(path)
    }
}

// Drop can already be queued when Slint validates the target. Leave and
// seat removal close the sender without reporting a completed transfer.
async fn dropped_copy(dropped: &mut oneshot::Receiver<bool>) -> bool {
    dropped.await.unwrap_or(false)
}

impl Drop for Drag {
    fn drop(&mut self) {
        self.offer.destroy();
        let _ = self.display.connection.flush();
    }
}

async fn receive(reader: impl AsyncRead + Unpin) -> Option<AttachmentPath> {
    const LIMIT: u64 = 16 * 1024;
    let mut list = String::new();
    let mut reader = reader.take(LIMIT + 1);
    let len = tokio::time::timeout(Duration::from_secs(2), reader.read_to_string(&mut list))
        .await
        .ok()?
        .ok()?;
    if len > LIMIT as usize {
        return None;
    }
    let mut items = list
        .lines()
        .filter(|l| !l.is_empty() && !l.starts_with('#'));
    let item = items.next()?;
    if items.next().is_some() {
        return None;
    }
    super::services::local_attachment(item)
}

// Only retain the offer. Reading it requires a foreground composer paste.
// Refuse ambiguous selections on multi-seat systems.
#[derive(Clone, Default)]
pub(crate) struct Clipboard(Arc<Mutex<HashMap<u32, Selection>>>);

struct Selection {
    display: Arc<Display>,
    offer: WlDataOffer,
}

impl Drop for Selection {
    fn drop(&mut self) {
        self.offer.destroy();
        let _ = self.display.connection.flush();
    }
}

impl Clipboard {
    pub fn image(&self) -> Option<tokio::net::unix::pipe::Receiver> {
        let selections = self.0.lock().ok()?;
        if selections.len() != 1 {
            return None;
        }
        let selection = selections.values().next()?;
        let mime = selection.offer.data::<Mime>()?;
        let format = if mime.png.load(Relaxed) {
            "image/png"
        } else if mime.jpeg.load(Relaxed) {
            "image/jpeg"
        } else {
            return None;
        };
        let (writer, reader) = tokio::net::unix::pipe::pipe().ok()?;
        selection.offer.receive(format.into(), writer.as_fd());
        selection.display.connection.flush().ok()?;
        Some(reader)
    }
}

// Closing the window drops this sender, waking and stopping the worker.
pub(crate) fn listen(
    clipboard: Clipboard,
    target: DropTarget,
) -> Option<(channel::Sender<()>, mpsc::Receiver<Drag>)> {
    let (guard, close) = channel::channel();
    let (send, receive) = mpsc::channel(1);
    invoke_from_active_event_loop(move |active| {
        if active.is_wayland() {
            let display = active.owned_display_handle();
            if std::thread::Builder::new()
                .name("talk-file-drops".into())
                .spawn(move || {
                    if run(display, close, send, clipboard, target).is_none() {
                        log::warn!("Wayland file drops unavailable");
                    }
                })
                .is_err()
            {
                log::warn!("Wayland file drop worker could not start");
            }
        }
    })
    .ok()?;
    Some((guard, receive))
}

fn run(
    owner: OwnedDisplayHandle,
    close: channel::Channel<()>,
    send: mpsc::Sender<Drag>,
    clipboard: Clipboard,
    target: DropTarget,
) -> Option<()> {
    let RawDisplayHandle::Wayland(handle) = owner.display_handle().ok()?.as_raw() else {
        return None;
    };
    // SAFETY: winit owns this live display. All queue objects are local to
    // this worker. In-flight drags keep the same owner alive, and the guest
    // connection is dropped before its owner (field order in Display).
    let backend = unsafe { Backend::from_foreign_display(handle.display.as_ptr().cast()) };
    let display = Arc::new(Display {
        connection: Connection::from_backend(backend),
        _owner: owner,
    });
    let mut state = State {
        display,
        send,
        clipboard,
        target,
        manager: None,
        seats: HashMap::new(),
    };
    let connection = &state.display.connection;
    let queue = connection.new_event_queue();
    connection.display().get_registry(&queue.handle(), ());
    let mut events = EventLoop::try_new().ok()?;
    let stop = events.get_signal();
    events
        .handle()
        .insert_source(close, move |_, _, _| stop.stop())
        .ok()?;
    WaylandSource::new(connection.clone(), queue)
        .insert(events.handle())
        .ok()?;
    events.run(None, &mut state, |_| {}).ok()
}

struct State {
    display: Arc<Display>,
    send: mpsc::Sender<Drag>,
    clipboard: Clipboard,
    target: DropTarget,
    manager: Option<WlDataDeviceManager>,
    seats: HashMap<u32, Seat>,
}

struct Seat {
    seat: WlSeat,
    device: Option<WlDataDevice>,
    pending: Option<(WlDataOffer, oneshot::Sender<bool>)>,
}

delegate_noop!(State: ignore WlSeat);
delegate_noop!(State: ignore WlDataDeviceManager);

impl Dispatch<WlRegistry, ()> for State {
    fn event(
        state: &mut Self,
        registry: &WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } if interface == "wl_data_device_manager" && version >= 3 => {
                state.manager = Some(registry.bind(name, 3, qh, ()));
            }
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } if interface == "wl_seat" => {
                state.seats.insert(
                    name,
                    Seat {
                        seat: registry.bind(name, version.min(5), qh, ()),
                        device: None,
                        pending: None,
                    },
                );
            }
            wl_registry::Event::GlobalRemove { name } => {
                state.clipboard.0.lock().unwrap().remove(&name);
                if let Some(seat) = state.seats.remove(&name) {
                    if let Some(device) = seat.device {
                        device.release();
                    }
                    if seat.seat.version() >= 5 {
                        seat.seat.release();
                    }
                }
                return;
            }
            _ => return,
        }
        if let Some(manager) = &state.manager {
            for (&name, seat) in &mut state.seats {
                seat.device
                    .get_or_insert_with(|| manager.get_data_device(&seat.seat, qh, name));
            }
        }
    }
}

#[derive(Default)]
struct Mime {
    png: AtomicBool,
    jpeg: AtomicBool,
    uris: AtomicBool,
    copy: AtomicBool,
}

impl Mime {
    fn update(&self, event: wl_data_offer::Event) {
        match event {
            wl_data_offer::Event::Offer { mime_type } => match mime_type.as_str() {
                URIS => self.uris.store(true, Relaxed),
                "image/png" => self.png.store(true, Relaxed),
                "image/jpeg" => self.jpeg.store(true, Relaxed),
                _ => {}
            },
            wl_data_offer::Event::Action { dnd_action } => self
                .copy
                .store(dnd_action == WEnum::Value(DndAction::Copy), Relaxed),
            _ => {}
        }
    }
}

impl Dispatch<WlDataOffer, Mime> for State {
    fn event(
        _: &mut Self,
        _: &WlDataOffer,
        event: wl_data_offer::Event,
        mime: &Mime,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        mime.update(event);
    }
}

impl Dispatch<WlDataDevice, u32> for State {
    event_created_child!(State, WlDataDevice, [
        wl_data_device::EVT_DATA_OFFER_OPCODE => (WlDataOffer, Mime::default())
    ]);

    fn event(
        state: &mut Self,
        _: &WlDataDevice,
        event: wl_data_device::Event,
        name: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use wl_data_device::Event;
        let Some(seat) = state.seats.get_mut(name) else {
            return;
        };
        match event {
            Event::Selection { id } => {
                let mut selections = state.clipboard.0.lock().unwrap();
                selections.remove(name);
                if let Some(offer) = id {
                    selections.insert(
                        *name,
                        Selection {
                            display: state.display.clone(),
                            offer,
                        },
                    );
                }
            }
            Event::Enter {
                serial,
                surface,
                id: Some(offer),
                ..
            } => {
                if !offer.data::<Mime>().is_some_and(|m| m.uris.load(Relaxed)) {
                    offer.destroy();
                    return;
                }
                let Ok(slot) = state.send.try_reserve() else {
                    offer.destroy();
                    return;
                };
                let Some(target) = state.target.capture() else {
                    offer.destroy();
                    return;
                };
                // Negotiate during Enter, before a queued Drop can run. No
                // bytes are requested until the UI validates the window and
                // destination and the compositor actually selects Copy.
                offer.set_actions(DndAction::Copy, DndAction::Copy);
                offer.accept(serial, Some(URIS.into()));
                let (done, dropped) = oneshot::channel();
                seat.pending = Some((offer.clone(), done));
                slot.send(Drag {
                    display: state.display.clone(),
                    offer,
                    surface: surface.id().as_ptr() as usize,
                    target,
                    dropped,
                });
            }
            Event::Leave => seat.pending = None,
            Event::Drop => {
                if let Some((offer, done)) = seat.pending.take() {
                    let copy = offer.data::<Mime>().is_some_and(|m| m.copy.load(Relaxed));
                    let _ = done.send(copy);
                }
            }
            _ => {}
        }
    }
}

#[tokio::test]
async fn queued_drop_requires_copy_and_leave_cancels() {
    let mime = Mime::default();
    for action in [
        DndAction::Copy,
        DndAction::Move,
        DndAction::Ask,
        DndAction::Copy,
    ] {
        mime.update(wl_data_offer::Event::Action {
            dnd_action: WEnum::Value(action),
        });
        let (done, mut dropped) = oneshot::channel();
        done.send(mime.copy.load(Relaxed)).unwrap();
        assert_eq!(dropped_copy(&mut dropped).await, action == DndAction::Copy);
    }
    let (done, mut dropped) = oneshot::channel();
    drop(done);
    assert!(!dropped_copy(&mut dropped).await);
}

#[tokio::test]
async fn drop_requires_exactly_one_local_uri_and_a_bounded_list() {
    let list = "# drag\r\nfile:///tmp/first%20notes%23%C3%A4.txt\r\n";
    assert_eq!(
        receive(list.as_bytes()).await.unwrap().as_path(),
        std::path::Path::new("/tmp/first notes#ä.txt")
    );
    for raw in [
        "\r\n",
        "file:///tmp/one\nfile:///tmp/two\n",
        "file://elsewhere/tmp/one",
        "file:///tmp/%2e%2e/one",
        "file:///tmp/one?other",
        "file:///tmp/one%00",
        "https://example.test/one",
    ] {
        assert!(receive(raw.as_bytes()).await.is_none(), "{raw}");
    }
    let long = format!("#{}\n{list}", "x".repeat(16 * 1024));
    assert!(receive(long.as_bytes()).await.is_none());
}
