//! Image paste is explicit, in memory and scoped to one confirmation panel.
//! Never request clipboard contents on focus, hover, startup or a timer.
use super::{commands::Menu, coordinator::Inner};
use crate::{
    Desktop,
    attachments::{ConfirmationTarget, MAX_ATTACHMENT_BYTES},
};
use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits};
use slint::{Image, ModelRc, Rgba8Pixel, SharedPixelBuffer, VecModel};
use std::{cell::RefCell, io::Cursor, rc::Rc};
use talk_core::application::operations::{self, Destination};

const MAX_IMAGES: usize = 6;
const MAX_BATCH: usize = 32 * 1024 * 1024;
const MAX_PIXELS: u64 = 20_000_000;

// Windows may supply an uncompressed DIB. A single 4K screenshot is
// already over 16 MiB before PNG encoding.
fn input_limit(dib: bool) -> u64 {
    if dib {
        MAX_PIXELS * 4 + 4096
    } else {
        MAX_ATTACHMENT_BYTES
    }
}
type Pixels = SharedPixelBuffer<Rgba8Pixel>;

// Keep the original confirmation across additions and removals. A change to
// the room or login must never retarget images already in the panel.
pub(super) struct Batch {
    target: ConfirmationTarget,
    destination: Destination,
    images: RefCell<Vec<Pasted>>,
}

impl Batch {
    fn current(&self, inner: &Inner, reviewing: bool) -> bool {
        inner.attachment_target(reviewing).as_ref() == Some(&self.target)
            && inner
                .state
                .borrow()
                .app
                .login()
                .is_some_and(|l| self.destination.current(l))
    }
}

pub(super) struct Pasted {
    bytes: Vec<u8>,
    preview: Pixels,
}

pub(super) fn install(
    ui: &Desktop,
    inner: &Rc<Inner>,
    #[cfg(target_os = "linux")] clipboard: crate::linux::file_drop::Clipboard,
) {
    let weak = Rc::downgrade(inner);
    ui.on_remove_pasted(move |index| {
        let Some(i) = weak.upgrade() else { return };
        let Some(ui) = i.ui.upgrade() else { return };
        if i.applying.get() || i.is_closing() || ui.get_backgrounded() || ui.get_paste_pending() {
            return;
        }
        let Some(batch) = i.paste_batch(true) else {
            return;
        };
        let mut images = batch.images.borrow_mut();
        if images.len() < 2 || index as usize >= images.len() {
            return;
        }
        images.remove(index as usize);
        drop(images);
        i.show_paste(batch);
    });
    let weak = Rc::downgrade(inner);
    ui.on_paste_image(move || {
        let Some(i) = weak.upgrade() else {
            return false;
        };
        let Some(ui) = i.ui.upgrade() else {
            return false;
        };
        let reviewing = ui.get_modal();
        if i.applying.get()
            || i.is_closing()
            || ui.get_backgrounded()
            || (!reviewing && !ui.get_composing())
        {
            return false;
        }
        let Some(batch) = i.paste_batch(reviewing) else {
            return false;
        };
        if ui.get_paste_pending() {
            return true;
        }
        if batch.images.borrow().len() >= MAX_IMAGES {
            i.notice.show("Remove an image to add another.");
            return true;
        }
        #[cfg(target_os = "linux")]
        let read = {
            use slint::ComponentHandle;
            use slint::winit_030::{
                WinitWindowAccessor,
                winit::raw_window_handle::{HasDisplayHandle, RawDisplayHandle},
            };
            let Some(x11) = ui.window().with_winit_window(|w| {
                matches!(
                    w.display_handle().map(|d| d.as_raw()),
                    Ok(RawDisplayHandle::Xlib(_) | RawDisplayHandle::Xcb(_))
                )
            }) else {
                return false;
            };
            let _runtime = i.runtime.enter();
            let pipe = if x11 {
                None
            } else {
                let Some(pipe) = clipboard.image() else {
                    return false;
                };
                Some(pipe)
            };
            linux_image(pipe)
        };
        #[cfg(windows)]
        let read = {
            if windows_format().is_none() {
                return false;
            }
            async {
                tokio::task::spawn_blocking(windows_image)
                    .await
                    .map_err(|_| ())?
                    .map(Some)
            }
        };
        let ticket = i.lookup.get();
        let selection = (ui.get_draft(), ui.get_anchor(), ui.get_cursor());
        if reviewing {
            // Preparing a paste disables the focused remove button.
            ui.invoke_focus_routing();
        }
        ui.set_paste_pending(true);
        let weak = weak.clone();
        let job = i.runtime.spawn(read);
        let result = slint::spawn_local(async move {
            let result = job.await.unwrap_or(Err(()));
            let Some(i) = weak.upgrade() else { return };
            let Some(ui) = i.ui.upgrade() else { return };
            ui.set_paste_pending(false);
            if ticket != i.lookup.get()
                || i.is_closing()
                || ui.get_backgrounded()
                || !batch.current(&i, reviewing)
                || (!reviewing && !ui.get_composing())
            {
                return;
            }
            match result {
                Ok(Some(image)) => i.review_paste(batch, image),
                Ok(None)
                    if !reviewing
                        && selection == (ui.get_draft(), ui.get_anchor(), ui.get_cursor()) =>
                {
                    ui.invoke_paste_text()
                }
                Ok(None) => i.notice.show("Copy an image, then paste again."),
                Err(()) => i
                    .notice
                    .show("Cannot paste this image. Try a smaller PNG or JPEG up to 16 MiB."),
            }
        });
        if result.is_err() {
            ui.set_paste_pending(false);
        }
        true
    });
}

impl Inner {
    pub(super) fn paste_batch(&self, reviewing: bool) -> Option<Rc<Batch>> {
        if reviewing {
            let batch = self.state.borrow().panel.as_ref()?.pasted.clone()?;
            return batch.current(self, true).then_some(batch);
        }
        let target = self.upload_target()?;
        Some(Rc::new(Batch {
            destination: self.destination(target.room_token()),
            target,
            images: RefCell::default(),
        }))
    }

    pub(super) fn review_paste(&self, batch: Rc<Batch>, image: Pasted) {
        let mut images = batch.images.borrow_mut();
        if images.len() >= MAX_IMAGES
            || images.iter().map(|p| p.bytes.len()).sum::<usize>() + image.bytes.len() > MAX_BATCH
        {
            self.notice
                .show("Send up to six images and 32 MiB at a time.");
            return;
        }
        images.push(image);
        drop(images);
        self.show_paste(batch);
    }

    fn show_paste(&self, batch: Rc<Batch>) {
        let Some(ui) = self.ui.upgrade() else { return };
        let images = batch.images.borrow();
        let count = images.len();
        let mut menu = Menu::new(if count == 1 {
            "Send image?"
        } else {
            "Send images?"
        });
        menu.panel.guard = Some(batch.destination.clone());
        menu.view.pasted = ModelRc::new(VecModel::from(
            images
                .iter()
                .map(|p| Image::from_rgba8(p.preview.clone()))
                .collect::<Vec<_>>(),
        ));
        drop(images);
        let hint = if count == MAX_IMAGES {
            "Remove an image to add another."
        } else {
            "Paste again to add another image."
        };
        menu.view.info = format!(
            "Send as {} to {}?\n{hint}",
            ui.get_account(),
            batch.target.room_title()
        )
        .into();
        menu.panel.pasted = Some(batch.clone());
        let label = if count == 1 {
            "Send image".into()
        } else {
            format!("Send {count} images")
        };
        menu.item(label, move |i| {
            let images = batch.images.take();
            i.send_pasted(batch, images.into_iter());
        });
        menu.item("Cancel", |_| {});
        // The focused preview button may be removed by this update.
        ui.invoke_focus_routing();
        menu.show(self);
    }

    fn send_pasted(&self, batch: Rc<Batch>, mut images: std::vec::IntoIter<Pasted>) {
        let Some(image) = images.next() else { return };
        if !batch.current(self, false) {
            self.notice
                .show("Conversation changed. Remaining images not sent.");
            return;
        }
        let name = format!(
            "Screenshot-{}.png",
            chrono::Utc::now().format("%Y%m%d-%H%M%S-%f")
        );
        self.transfer_file(
            operations::upload(batch.destination.clone(), name, image.bytes),
            !images.as_slice().is_empty(),
            move |i| i.send_pasted(batch, images),
        );
    }
}

// Decode and re-encode on the worker. Only visible pixels are uploaded, never
// clipboard metadata, file paths or data appended after an image.
pub(super) fn decode(bytes: Vec<u8>, dib: bool) -> Result<Pasted, ()> {
    if bytes.len() as u64 > input_limit(dib) {
        return Err(());
    }
    let mut limits = Limits::default();
    limits.max_image_width = Some(8192);
    limits.max_image_height = Some(8192);
    limits.max_alloc = Some(128 * 1024 * 1024);
    let mut decoder: Box<dyn ImageDecoder> = if dib {
        #[cfg(windows)]
        {
            Box::new(
                image::codecs::bmp::BmpDecoder::new_without_file_header(Cursor::new(bytes))
                    .map_err(|_| ())?,
            )
        }
        #[cfg(not(windows))]
        {
            return Err(());
        }
    } else {
        let mut reader = ImageReader::new(Cursor::new(bytes))
            .with_guessed_format()
            .map_err(|_| ())?;
        if !matches!(reader.format(), Some(ImageFormat::Png | ImageFormat::Jpeg)) {
            return Err(());
        }
        reader.limits(limits.clone());
        Box::new(reader.into_decoder().map_err(|_| ())?)
    };
    let (w, h) = decoder.dimensions();
    if w == 0 || h == 0 || u64::from(w) * u64::from(h) > MAX_PIXELS {
        return Err(());
    }
    decoder.set_limits(limits).map_err(|_| ())?;
    let orientation = decoder.orientation().map_err(|_| ())?;
    let mut photo = DynamicImage::from_decoder(decoder).map_err(|_| ())?;
    photo.apply_orientation(orientation);
    let thumb = photo.thumbnail(436, 154).into_rgba8();
    let preview = Pixels::clone_from_slice(thumb.as_raw(), thumb.width(), thumb.height());
    let mut out = Cursor::new(Vec::new());
    photo.write_to(&mut out, ImageFormat::Png).map_err(|_| ())?;
    let bytes = out.into_inner();
    if bytes.len() as u64 > MAX_ATTACHMENT_BYTES {
        return Err(());
    }
    Ok(Pasted { bytes, preview })
}

#[cfg(target_os = "linux")]
async fn linux_image(pipe: Option<tokio::net::unix::pipe::Receiver>) -> Result<Option<Pasted>, ()> {
    use tokio::{
        io::{AsyncRead, AsyncReadExt},
        process::Command,
        time::{Duration, timeout},
    };
    async fn receive(reader: impl AsyncRead + Unpin, limit: u64) -> Result<Vec<u8>, ()> {
        let mut bytes = Vec::new();
        reader
            .take(limit + 1)
            .read_to_end(&mut bytes)
            .await
            .map_err(|_| ())?;
        if bytes.len() as u64 > limit {
            return Err(());
        }
        Ok(bytes)
    }
    async fn xclip(format: &str, limit: u64) -> Result<Vec<u8>, ()> {
        use std::process::Stdio;
        let mut child = Command::new("/usr/bin/xclip")
            .args(["-selection", "clipboard", "-out", "-target", format])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|_| ())?;
        let data = receive(child.stdout.take().ok_or(())?, limit).await?;
        child
            .wait()
            .await
            .map_err(|_| ())?
            .success()
            .then_some(data)
            .ok_or(())
    }
    let bytes = timeout(Duration::from_secs(3), async {
        if let Some(pipe) = pipe {
            return receive(pipe, MAX_ATTACHMENT_BYTES).await.map(Some);
        }
        let Ok(types) = xclip("TARGETS", 16 * 1024).await else {
            return Ok(None);
        };
        let types = String::from_utf8_lossy(&types);
        let Some(mime) = ["image/png", "image/jpeg"]
            .into_iter()
            .find(|t| types.lines().any(|l| l == *t))
        else {
            return Ok(None);
        };
        xclip(mime, MAX_ATTACHMENT_BYTES).await.map(Some)
    })
    .await
    .map_err(|_| ())??;
    let Some(bytes) = bytes else { return Ok(None) };
    tokio::task::spawn_blocking(move || decode(bytes, false))
        .await
        .map_err(|_| ())?
        .map(Some)
}

#[cfg(windows)]
fn windows_format() -> Option<(u32, bool)> {
    use clipboard_win::{formats::CF_DIB, is_format_avail, register_format};
    if let Some(png) = register_format("PNG").filter(|f| is_format_avail(f.get())) {
        Some((png.get(), false))
    } else {
        is_format_avail(CF_DIB).then_some((CF_DIB, true))
    }
}

#[cfg(windows)]
fn windows_image() -> Result<Pasted, ()> {
    use clipboard_win::{Clipboard, formats::RawData, get, size};
    let guard = Clipboard::new_attempts(5).map_err(|_| ())?;
    let (format, dib) = windows_format().ok_or(())?;
    if size(format).ok_or(())?.get() as u64 > input_limit(dib) {
        return Err(());
    }
    let bytes = get(RawData(format)).map_err(|_| ())?;
    drop(guard);
    decode(bytes, dib)
}
