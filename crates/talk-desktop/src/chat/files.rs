use super::coordinator::Inner;
#[cfg(not(target_os = "android"))]
use crate::Desktop;
#[cfg(target_os = "android")]
use crate::android::{Document as AttachmentPath, choose_file, read_attachment};
#[cfg(not(target_os = "android"))]
use crate::attachments::{AttachmentPath, read_attachment};
use crate::driver::Action;
#[cfg(target_os = "linux")]
use crate::linux::services::choose_file;
#[cfg(windows)]
use crate::win::choose_file;
use crate::{Preferences, attachments::ConfirmationTarget};
use slint::ComponentHandle;
#[cfg(not(target_os = "android"))]
use slint::winit_030::{EventResult, WinitWindowAccessor, winit::event::WindowEvent};
#[cfg(not(target_os = "android"))]
use std::{cell::Cell, rc::Rc, time::Duration};
#[cfg(not(any(windows, target_os = "linux", target_os = "android")))]
async fn choose_file() -> Result<Option<AttachmentPath>, ()> {
    Err(())
}

type FileConfirmation = crate::attachments::FileConfirmation<AttachmentPath>;
use talk_core::application::operations::{self, Operation, Upload};

#[cfg(not(target_os = "android"))]
pub(super) fn install_drop(ui: &Desktop, inner: &Rc<Inner>) {
    #[cfg(target_os = "linux")]
    let clipboard = crate::linux::file_drop::Clipboard::default();
    #[cfg(target_os = "linux")]
    let wayland = wayland_drops(inner, clipboard.clone());
    #[cfg(any(target_os = "linux", windows))]
    super::paste::install(
        ui,
        inner,
        #[cfg(target_os = "linux")]
        clipboard,
    );
    let mut handle = file_events(inner);
    #[cfg(windows)]
    let mut text_keys = crate::win::text_keys();
    ui.window().on_winit_window_event(move |_window, event| {
        #[cfg(windows)]
        if text_keys(_window, event) {
            return EventResult::PreventDefault;
        }
        #[cfg(target_os = "linux")]
        let _keep_alive = &wayland;
        handle(event);
        EventResult::Propagate
    });
}

#[cfg(target_os = "linux")]
fn wayland_drops(
    inner: &Rc<Inner>,
    clipboard: crate::linux::file_drop::Clipboard,
) -> Option<calloop::channel::Sender<()>> {
    let (guard, mut drags) = crate::linux::file_drop::listen(clipboard, inner.drop_target.clone())?;
    let weak = Rc::downgrade(inner);
    slint::spawn_local(async move {
        while let Some(mut drag) = drags.recv().await {
            let Some(i) = weak.upgrade() else { break };
            if !i.ui.upgrade().is_some_and(|ui| drag.targets(ui.window())) {
                continue;
            }
            let Some(destination) = i.show_file_drop() else {
                continue;
            };
            let runtime = i.runtime.clone();
            drop(i);
            let dropped = drag.accept().await;
            hide_file_drop(&weak);
            if dropped {
                let path = runtime.spawn(drag.path()).await.ok().flatten();
                if let Some(i) = weak.upgrade() {
                    i.finish_drop(&destination, path);
                }
            }
        }
    })
    .ok()?;
    Some(guard)
}

#[cfg(not(target_os = "android"))]
fn hide_file_drop(weak: &std::rc::Weak<Inner>) {
    if let Some(ui) = weak.upgrade().and_then(|i| i.ui.upgrade()) {
        ui.set_file_drop_target(Default::default());
    }
}

// Winit doesn't forward external file drops to Slint DropArea. It emits one
// event per path in the same dispatch. Wait until the batch ends and reject a
// second path instead of silently confirming the first file.
#[cfg(not(target_os = "android"))]
pub(super) fn file_events(inner: &Rc<Inner>) -> impl FnMut(&WindowEvent) + 'static {
    let weak = Rc::downgrade(inner);
    let timer = slint::Timer::default();
    let pending = Rc::new(Cell::new(None));
    let mut hovered = None;
    move |event| {
        let path = match event {
            WindowEvent::HoveredFile(_) => {
                // Retain a rejected hover as an invalid destination. It
                // must not turn into a new drop if the user opens a chat.
                hovered.get_or_insert_with(|| {
                    weak.upgrade()
                        .and_then(|i| i.show_file_drop())
                        .unwrap_or_default()
                });
                return;
            }
            WindowEvent::HoveredFileCancelled => {
                hovered = None;
                hide_file_drop(&weak);
                return;
            }
            WindowEvent::DroppedFile(path) => path,
            _ => return,
        };
        hide_file_drop(&weak);
        if timer.running() {
            pending.set(None);
            return;
        }
        // Some platforms deliver the drop without a preceding hover.
        let Some(destination) = hovered
            .take()
            .or_else(|| weak.upgrade()?.drop_destination())
        else {
            return;
        };
        pending.set(AttachmentPath::new(path).ok());
        let pending = pending.clone();
        let weak = weak.clone();
        timer.start(slint::TimerMode::SingleShot, Duration::ZERO, move || {
            if let Some(i) = weak.upgrade() {
                i.finish_drop(&destination, pending.take());
            }
        });
    }
}

impl Inner {
    #[cfg(not(target_os = "android"))]
    fn show_file_drop(&self) -> Option<operations::Destination> {
        let destination = self.drop_destination()?;
        let ui = self.ui.upgrade()?;
        ui.set_file_drop_target(ui.get_room_scope().target);
        Some(destination)
    }

    #[cfg(not(target_os = "android"))]
    fn drop_destination(&self) -> Option<operations::Destination> {
        self.upload_target()
            .map(|t| self.destination(t.room_token()))
    }

    #[cfg(not(target_os = "android"))]
    fn finish_drop(&self, destination: &operations::Destination, path: Option<AttachmentPath>) {
        if !self
            .state
            .borrow()
            .app
            .login()
            .is_some_and(|l| destination.current(l))
            || self.upload_target().is_none()
        {
            return;
        }
        match path {
            Some(path) => self.confirm_file(path),
            None => self.notice.show("Drop one local file at a time."),
        }
    }

    pub(super) fn upload_target(&self) -> Option<ConfirmationTarget> {
        self.attachment_target(false)
    }

    pub(super) fn attachment_target(&self, image_review: bool) -> Option<ConfirmationTarget> {
        let ui = self.ui.upgrade()?;
        if !ui.get_native_host()
            || !ui.get_chat_visible()
            || !ui.window().is_visible()
            || !ui.get_writable()
            || ui.get_context()
            || ui.get_modal() != image_review
            || ui.get_attaching()
            || ui.global::<Preferences>().get_open()
        {
            return None;
        }
        let s = self.session()?;
        let core = s.borrow();
        if !core.capabilities()?.chat.attachments_allowed || !core.writable() {
            return None;
        }
        let r = core.room(core.active_room()?)?;
        ConfirmationTarget::new(&core.account().profile_id, &r.token, &r.display_name).ok()
    }

    pub(super) fn pick_file(&self) {
        if !self
            .ui
            .upgrade()
            .is_some_and(|ui| ui.get_desktop_services())
        {
            return;
        }
        let Some(target) = self.upload_target() else {
            self.notice.show("Attachments unavailable here.");
            return;
        };
        let token = target.room_token().to_owned();
        self.run_action(
            Operation::local(self.destination(&token), Action::Read, async {
                Ok(choose_file().await)
            }),
            move |i, result| {
                if i.upload_target().as_ref() != Some(&target) {
                    return;
                }
                match result {
                    Ok(Ok(Some(path))) => i.confirm_file(path),
                    Ok(Ok(None)) => {}
                    _ => i
                        .notice
                        .show("Could not select this file. Try another local file."),
                }
            },
        );
    }

    fn confirm_file(&self, path: AttachmentPath) {
        let Some(target) = self.upload_target() else {
            return;
        };
        let token = target.room_token().to_owned();
        let destination = self.destination(&token);
        let info = format!(
            "Send as {} to {}?\n{}",
            self.ui
                .upgrade()
                .map(|ui| ui.get_account())
                .unwrap_or_default(),
            target.room_title(),
            path.display()
        );
        let file = FileConfirmation::new(target, path);
        self.confirm(&token, "Send attachment?", info, "Send", move |i| {
            i.read_file(file, destination)
        });
    }

    fn same_destination(
        &self,
        file: &FileConfirmation,
        destination: &operations::Destination,
    ) -> bool {
        self.upload_target()
            .is_some_and(|t| file.is_current_for(&t))
            && self
                .state
                .borrow()
                .app
                .login()
                .is_some_and(|l| destination.current(l))
    }

    fn read_file(&self, file: FileConfirmation, destination: operations::Destination) {
        if !self.same_destination(&file, &destination) {
            return;
        }
        let Some(ui) = self.ui.upgrade() else { return };
        self.transfer.set(self.transfer.get().wrapping_add(1));
        ui.set_attaching(true);
        let cancelled = std::sync::Arc::<std::sync::atomic::AtomicBool>::default();
        self.run_action(
            Operation::local(
                destination.clone(),
                Action::FileRead(cancelled.clone()),
                async move {
                    let result = tokio::task::spawn_blocking(move || {
                        read_attachment(file.path(), || {
                            cancelled.load(std::sync::atomic::Ordering::Acquire)
                        })
                        .ok()
                        .map(|bytes| (file, bytes))
                    })
                    .await;
                    Ok(result.ok().flatten())
                },
            ),
            move |i, result| {
                let Some(ui) = i.ui.upgrade() else { return };
                ui.set_attaching(false);
                match result {
                    Ok(Some((file, bytes))) if i.same_destination(&file, &destination) => {
                        i.upload_file(file, bytes, destination)
                    }
                    Ok(Some(_)) | Err(_) => {
                        i.notice.show("Conversation changed. Attachment not sent.")
                    }
                    _ => i
                        .notice
                        .show("Cannot read this file. Select a regular file up to 16 MiB."),
                }
            },
        );
    }

    fn upload_file(
        &self,
        file: FileConfirmation,
        bytes: Vec<u8>,
        destination: operations::Destination,
    ) {
        let name = file.path().file_name().to_string_lossy().into_owned();
        self.send_file(operations::upload(destination, name, bytes));
    }

    pub(super) fn send_file(&self, work: Operation<Upload>) {
        self.transfer_file(work, false, |_| {});
    }

    pub(super) fn transfer_file(
        &self,
        work: Operation<Upload>,
        has_more_images: bool,
        next: impl FnOnce(&Self) + 'static,
    ) {
        let Some(ui) = self.ui.upgrade() else { return };
        ui.set_attaching(true);
        let started = self.run_action(work, move |i, result| {
            if let Some(ui) = i.ui.upgrade() {
                ui.set_attaching(false);
            }
            i.changed();
            let failure = match result {
                Ok(Upload::Sent) => {
                    if !has_more_images {
                        i.notice.show("Attachment sent.");
                    }
                    return next(i);
                }
                Ok(Upload::Uploaded) => "Uploaded to Files, but sharing was not confirmed.",
                Ok(Upload::Unconfirmed) => "Upload not confirmed. Check Files before retrying.",
                Ok(Upload::NotUploaded) => "File could not be uploaded.",
                Err(_) => "Transfer interrupted. Check Files and the conversation before retrying.",
            };
            if has_more_images {
                i.notice
                    .show(&format!("{failure} Remaining images not sent."));
            } else {
                i.notice.show(failure);
            }
        });
        if !started {
            ui.set_attaching(false);
            if has_more_images {
                self.notice
                    .show("Talk is busy. This image and the remaining images were not sent.");
            }
        }
    }
}
