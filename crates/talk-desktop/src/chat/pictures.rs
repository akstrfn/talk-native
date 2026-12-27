//! Slint holds a single image slot per live picture. Unmounting a delegate
//! drops its interest. The login owns admission, validation and cancellation.
use super::coordinator::Inner;
use crate::{
    Desktop,
    attachments::{decode_enlarged, decode_preview, thumbnail},
};
#[cfg(native_media)]
use crate::{
    Playback, VideoMode,
    media::player::{Control, Player},
};
use slint::{Image, Model, ModelRc, ModelTracker, Rgba8Pixel, SharedPixelBuffer, VecModel};
use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
    rc::{Rc, Weak},
    time::{Duration, Instant},
};
use talk_core::{
    Application,
    application::{Login, Picture},
    driver::PictureRequest,
    session::Failure,
};

type Pixels = SharedPixelBuffer<Rgba8Pixel>;

struct Slot {
    picture: Rc<Picture>,
    image: VecModel<Image>,
    request: Cell<Option<PictureRequest>>,
    #[cfg(native_media)]
    player: RefCell<Option<(slint::Timer, Player)>>,
}

impl Slot {
    fn failed(&self) -> bool {
        self.row_count() > 0 && self.missing()
    }

    fn missing(&self) -> bool {
        self.row_data(0).is_none_or(|image| image.size().width == 0)
    }

    fn repair(&self, poster: Pixels) {
        if self.missing() {
            self.set(Image::from_rgba8(poster));
        }
    }

    fn set(&self, image: Image) {
        if self.image.row_count() == 0 {
            self.image.push(image);
        } else {
            self.image.set_row_data(0, image);
        }
    }

    fn new(picture: Picture) -> Rc<Self> {
        Rc::new(Self {
            picture: Rc::new(picture),
            image: VecModel::default(),
            request: Cell::default(),
            #[cfg(native_media)]
            player: RefCell::default(),
        })
    }
}

impl Model for Slot {
    type Data = Image;
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
    fn row_count(&self) -> usize {
        self.image.row_count()
    }
    fn row_data(&self, row: usize) -> Option<Image> {
        self.image.row_data(row)
    }
    fn model_tracker(&self) -> &dyn ModelTracker {
        self.image.model_tracker()
    }
}

pub(super) fn preview_expired(ui: &Desktop, login: &Login) -> bool {
    !ui.get_preview_file().is_empty()
        && ui
            .get_preview_photo()
            .as_any()
            .downcast_ref::<Slot>()
            .is_none_or(|slot| slot.picture.attachment(login).is_none())
}

#[derive(Default)]
pub(super) struct Pictures {
    live: RefCell<Vec<Weak<Slot>>>,
    avatars: RefCell<VecDeque<(Instant, Rc<Picture>, Image)>>,
}

pub(super) fn install(ui: &Desktop, inner: &Rc<Inner>) {
    #[cfg(native_media)]
    ui.on_seek_video({
        let weak = inner.me.clone();
        move |seconds| {
            if let Some(inner) = weak.upgrade() {
                inner.video_control(Control::Seek(seconds));
            }
        }
    });
    let weak = inner.me.clone();
    ui.on_room_photo(move |token, _version| {
        weak.upgrade()
            .and_then(|i| i.photo(|app| app.room_avatar(&token)))
            .unwrap_or_default()
    });
    let weak = inner.me.clone();
    ui.on_shared_photo(move |index, _choices| {
        weak.upgrade()
            .and_then(|i| {
                i.photo(|app| {
                    let state = i.state.borrow();
                    let picture = state.panel.as_ref()?.image(index)?;
                    picture.attachment(app.login()?)?;
                    Some(picture.clone())
                })
            })
            .unwrap_or_default()
    });
    let weak = inner.me.clone();
    ui.on_message_photo(move |target, _version, key, file| {
        weak.upgrade()
            .and_then(|i| {
                i.photo(|app| {
                    app.message_picture(&target, &key, (!file.is_empty()).then_some(file.as_str()))
                })
            })
            .unwrap_or_else(|| ModelRc::new(VecModel::from(vec![Image::default()])))
    });
}

impl Pictures {
    pub(super) fn avatar(&self, picture: &Picture, now: Instant) -> Option<Image> {
        if !picture.is_avatar() {
            return None;
        }
        let mut cache = self.avatars.borrow_mut();
        cache.retain(|(until, _, _)| *until > now);
        cache
            .iter()
            .rev()
            .find(|(_, key, _)| key.same_avatar(picture))
            .map(|(_, _, image)| image.clone())
    }

    pub(super) fn remember(&self, picture: &Rc<Picture>, image: &Image, now: Instant) {
        let mut cache = self.avatars.borrow_mut();
        cache.retain(|(until, key, _)| *until > now && !key.same_avatar(picture));
        // 128 thumbnails at 96 × 96 RGBA use at most 4.5 MiB of pixels.
        if cache.len() == 128 {
            cache.pop_front();
        }
        // A 404 can become a real photo soon after the user updates it.
        let seconds = if image.size().width == 0 { 30 } else { 300 };
        cache.push_back((
            now + Duration::from_secs(seconds),
            picture.clone(),
            image.clone(),
        ));
    }

    fn find(&self, picture: &Picture) -> Option<Rc<Slot>> {
        let mut live = self.live.borrow_mut();
        live.retain(|slot| slot.strong_count() > 0);
        live.iter().filter_map(Weak::upgrade).find(|slot| {
            slot.picture.same_image(picture) && !(picture.is_avatar() && slot.failed())
        })
    }
}

impl Inner {
    pub(super) fn file_card(&self, key: &str, kind: &str, id: &str) {
        let Some(number) = id
            .parse::<u64>()
            .ok()
            .filter(|n| *n > 0 && n.to_string() == id)
        else {
            return;
        };
        let Some(Some(image)) = self.with_message(key, |row| {
            row.message
                .file(id)
                .map(|file| file.is_image() || cfg!(native_media) && file.video_path.is_some())
        }) else {
            return;
        };
        if image {
            let Some(ui) = self.ui.upgrade() else { return };
            let picture =
                self.state
                    .borrow()
                    .app
                    .message_picture(&ui.get_room_scope().target, key, Some(id));
            if let Some(picture) = picture {
                self.open_preview(picture, kind == "preview");
            }
        } else if kind == "file" {
            let link = self
                .state
                .borrow()
                .app
                .login()
                .and_then(|l| l.file_url(number));
            if let Some(link) = link
                && !self.browser.open(&link)
            {
                self.notice.show("Could not open Files.");
            }
        }
    }

    pub(super) fn open_preview(&self, picture: Picture, retry_inline: bool) {
        let Some(ui) = self.ui.upgrade() else { return };
        let state = self.state.borrow();
        let Some(login) = state.app.login().filter(|l| l.ready && !state.closing) else {
            return;
        };
        let Some(file) = picture.attachment(login) else {
            return;
        };
        // A separate slot keeps large pixels out of the thumbnail list and
        // drops the high-resolution request as soon as the viewer closes.
        let viewer = Slot::new(picture.clone());
        let small = state.view.pictures.find(&picture);
        let missing = small.as_ref().filter(|s| s.missing()).map(Rc::downgrade);
        if let Some(slot) = small {
            if retry_inline && !picture.is_video() && slot.failed() {
                slot.image.remove(0);
                self.load_photo(login, &slot, false, None);
                return;
            }
            ui.set_preview_fallback(slot.into());
        }
        ui.set_preview_photo(viewer.clone().into());
        ui.set_preview_file(file.into());
        #[cfg(native_media)]
        if picture.is_video() {
            ui.set_playback(Playback {
                mode: VideoMode::Loading,
                ..Default::default()
            });
            self.load_video(login, &viewer, missing);
            return;
        }
        self.load_photo(login, &viewer, true, missing);
    }

    pub(super) fn retry_preview(&self) {
        let Some(ui) = self.ui.upgrade() else { return };
        if let Some(slot) = ui.get_preview_photo().as_any().downcast_ref::<Slot>()
            && !slot.picture.is_video()
            && slot.failed()
        {
            self.open_preview((*slot.picture).clone(), false);
        }
    }

    pub(super) fn photo(
        &self,
        identify: impl FnOnce(&Application) -> Option<Picture>,
    ) -> Option<ModelRc<Image>> {
        let state = self.state.borrow();
        let login = state.app.login().filter(|l| l.ready && !state.closing)?;
        let picture = identify(&state.app)?;
        let pictures = &state.view.pictures;
        if let Some(slot) = pictures.find(&picture) {
            return Some(slot.into());
        }
        let slot = Slot::new(picture);
        if let Some(image) = pictures.avatar(&slot.picture, self.now()) {
            slot.image.push(image);
        } else if slot.picture.cache_only(login) {
            // Leave no empty slot that could block a fetch after revalidation.
            return None;
        } else {
            self.load_photo(login, &slot, false, None);
        }
        pictures.live.borrow_mut().push(Rc::downgrade(&slot));
        Some(slot.into())
    }

    fn load_photo(
        &self,
        login: &Login,
        slot: &Rc<Slot>,
        enlarged: bool,
        missing: Option<Weak<Slot>>,
    ) {
        let repair = missing.is_some();
        let sink = Rc::downgrade(slot);
        let avatar = slot.picture.is_avatar();
        let weak = self.me.clone();
        let generation = login.generation;
        let request = login.load_picture(
            slot.picture.clone(),
            enlarged,
            move |bytes| {
                let frame = pixels(&bytes, avatar, enlarged)?;
                let poster = if repair {
                    thumbnail(&frame, 640, 480)
                } else {
                    None
                };
                Some((frame, poster))
            },
            move |result| {
                if result.as_ref().is_err_and(Failure::is_auth) {
                    if let Some(inner) = weak.upgrade() {
                        inner.reject_login(generation);
                    }
                } else if let Some(slot) = sink.upgrade() {
                    let image = match result {
                        Ok(Some((frame, poster))) => {
                            if let Some(poster) = poster
                                && let Some(missing) = missing.as_ref().and_then(Weak::upgrade)
                            {
                                missing.repair(poster);
                            }
                            Image::from_rgba8(frame)
                        }
                        Err(error) if avatar && error.is_not_found() => Image::default(),
                        _ => {
                            // The viewer may already have supplied a thumbnail.
                            if slot.row_count() == 0 {
                                slot.image.push(Image::default());
                            }
                            return;
                        }
                    };
                    if avatar && let Some(inner) = weak.upgrade() {
                        inner.state.borrow().view.pictures.remember(
                            &slot.picture,
                            &image,
                            inner.now(),
                        );
                    }
                    slot.set(image);
                }
            },
        );
        slot.request.set(Some(request));
    }
}

fn pixels(bytes: &[u8], avatar: bool, enlarged: bool) -> Option<Pixels> {
    if enlarged {
        let image = decode_enlarged(bytes).ok()?;
        return Some(Pixels::clone_from_slice(
            image.rgba(),
            image.width(),
            image.height(),
        ));
    }
    let (w, h) = if avatar { (96, 96) } else { (640, 480) };
    decode_preview(bytes).ok()?.into_thumbnail(w, h)
}

pub(super) fn clear_preview(ui: &Desktop) {
    stop_preview(ui);
    ui.set_preview_file(Default::default());
    ui.set_preview_photo(Default::default());
    ui.set_preview_fallback(Default::default());
}

pub(super) fn stop_preview(ui: &Desktop) {
    if let Some(slot) = ui.get_preview_photo().as_any().downcast_ref::<Slot>() {
        slot.request.take();
        #[cfg(native_media)]
        slot.player.take();
    }
    ui.set_playback(Default::default());
}
#[cfg(native_media)]
impl Inner {
    pub(super) fn video_in_files(&self) {
        let Some(ui) = self.ui.upgrade() else { return };
        if !matches!(
            ui.get_playback().mode,
            VideoMode::Failed | VideoMode::Unavailable
        ) {
            return;
        }
        let photo = ui.get_preview_photo();
        let Some(slot) = photo
            .as_any()
            .downcast_ref::<Slot>()
            .filter(|s| s.picture.is_video())
        else {
            return;
        };
        let link = self
            .state
            .borrow()
            .app
            .login()
            .and_then(|l| l.file_url(slot.picture.attachment(l)?.parse().ok()?));
        if let Some(link) = link
            && !self.browser.open(&link)
        {
            self.notice.show("Could not open Files.");
        }
    }
    pub(super) fn video_control(&self, command: Control) {
        if let Some(ui) = self.ui.upgrade()
            && let Some(slot) = ui.get_preview_photo().as_any().downcast_ref::<Slot>()
            && let Some((_, player)) = slot.player.borrow().as_ref()
        {
            player.control(command);
        }
    }

    fn load_video(&self, login: &Login, viewer: &Rc<Slot>, missing: Option<Weak<Slot>>) {
        let sink = Rc::downgrade(viewer);
        let weak = self.me.clone();
        let generation = login.generation;
        let request = login.load_picture(viewer.picture.clone(), true, Some, move |result| {
            let Some(inner) = weak.upgrade() else { return };
            if result.as_ref().is_err_and(Failure::is_auth) {
                return inner.reject_login(generation);
            }
            let (Some(slot), Some(ui)) = (sink.upgrade(), inner.ui.upgrade()) else {
                return;
            };
            if !ui
                .get_preview_photo()
                .as_any()
                .downcast_ref::<Slot>()
                .is_some_and(|s| std::ptr::eq(s, &*slot))
            {
                return;
            }
            let Ok(Some(bytes)) = result else {
                crate::logging::event("video download failed");
                ui.set_playback(Playback {
                    mode: VideoMode::Unavailable,
                    ..Default::default()
                });
                return;
            };
            crate::logging::event("video downloaded");
            let player = Player::new(&inner.runtime, bytes, missing.is_some());
            let timer = slint::Timer::default();
            let sink = sink.clone();
            let missing = missing.clone();
            let window = inner.ui.clone();
            timer.start(
                slint::TimerMode::Repeated,
                Duration::from_millis(32),
                move || {
                    let (Some(slot), Some(ui)) = (sink.upgrade(), window.upgrade()) else {
                        return;
                    };
                    let active = slot.player.borrow();
                    let Some((_, player)) = active.as_ref() else {
                        return;
                    };
                    let progress = player.status.borrow().clone();
                    let previous = ui.get_playback();
                    if previous.mode != progress.mode
                        && matches!(progress.mode, VideoMode::Failed | VideoMode::Unavailable)
                    {
                        crate::logging::event("video playback failed");
                    }
                    if previous != progress {
                        ui.set_playback(progress);
                    }
                    if let Some(frame) = player.frames.take("") {
                        slot.set(Image::from_rgba8(frame));
                    }
                    if let Some(frame) = player.frames.take("poster")
                        && let Some(small) = missing.as_ref().and_then(Weak::upgrade)
                    {
                        small.repair(frame);
                    }
                },
            );
            slot.player.replace(Some((timer, player)));
        });
        viewer.request.set(Some(request));
    }
}
