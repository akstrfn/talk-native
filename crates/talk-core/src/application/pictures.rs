//! Authorize pictures against the current account, room or fresh message row.
//! A login owns the work. The view owns the pixels and can lose interest.
use super::{Application, Login, Message, SelectionId, Session};
use crate::{driver::PictureRequest, session::Failure};
use std::rc::Rc;

#[derive(Clone, PartialEq, Eq)]
enum Source {
    Room(String),
    Author(String),
    File(String),
    Shared(String),
}

#[derive(Clone, PartialEq, Eq)]
pub struct Picture {
    generation: u64,
    room: String,
    revision: u64,
    row: Option<(SelectionId, String)>,
    source: Source,
    video_path: Option<String>,
}

impl Picture {
    fn new(
        core: &Session,
        room: &str,
        row: Option<(SelectionId, String)>,
        source: Source,
    ) -> Option<Self> {
        Some(Self {
            generation: core.account().generation,
            room: room.to_owned(),
            revision: core.rooms().revision(room)?,
            row,
            source,
            video_path: None,
        })
    }

    fn current(&self, core: &Session) -> bool {
        if core.is_closed() || core.is_rejected() || core.account().generation != self.generation {
            return false;
        }
        // The signed-in user's photo is independent of room membership.
        if let (Source::Author(id), None) = (&self.source, &self.row) {
            return *id == core.account().user_id;
        }
        if core.rooms().revision(&self.room) != Some(self.revision) {
            return false;
        }
        let Some((selection, key)) = &self.row else {
            return matches!(&self.source, Source::Room(version)
                if Self::room_version(core, &self.room) == Some(version));
        };
        if core.selection() != Some(*selection)
            || !core.fresh_loaded()
            || core.active_room() != Some(&self.room)
        {
            return false;
        }
        if matches!(self.source, Source::Shared(_)) {
            return core.timeline().allows_snippet(key)
                && core.message(key).is_none_or(|m| self.matches(m));
        }
        // Only a withdrawn or replaced first row needs the slower fallback.
        // Another live group may still be using this author's avatar.
        core.message(key).is_some_and(|m| self.matches(m))
            || matches!(self.source, Source::Author(_))
                && core.timeline().rows().iter().any(|m| self.matches(m))
    }

    fn matches(&self, message: &Message) -> bool {
        !message.deleted
            && (message.conversation_token.is_empty() || message.conversation_token == self.room)
            && match &self.source {
                Source::Author(id) => crate::timeline::authored_by(message, "users", id),
                Source::File(id) | Source::Shared(id) => message.file(id).is_some_and(|file| {
                    if self.is_video() {
                        file.video_path == self.video_path
                    } else {
                        file.is_image()
                    }
                }),
                Source::Room(_) => false,
            }
    }

    /// Only a response to this login's shared-items request can authorize
    /// a picture outside the loaded timeline.
    pub(super) fn shared_images(
        core: &Session,
    ) -> Option<impl Fn(&Message, &talk_api::MessageParameter) -> Option<Self> + Send + use<>> {
        let room = core.ready_conversation()?.token.clone();
        let selection = core.selection()?;
        let generation = core.account().generation;
        let revision = core.rooms().revision(&room)?;
        Some(
            move |message: &Message, file: &talk_api::MessageParameter| {
                talk_api::parse_object_id(&message.id)?;
                talk_api::parse_object_id(&file.id)?;
                let picture = Self {
                    generation,
                    room: room.clone(),
                    revision,
                    row: Some((selection, message.id.clone())),
                    source: Source::Shared(file.id.clone()),
                    video_path: file.video_path.clone(),
                };
                picture.matches(message).then_some(picture)
            },
        )
    }

    pub fn is_video(&self) -> bool {
        self.video_path.is_some()
    }

    pub fn attachment(&self, login: &Login) -> Option<&str> {
        self.attachment_in(&login.session())
    }

    pub(super) fn attachment_in(&self, core: &Session) -> Option<&str> {
        let (Source::File(file) | Source::Shared(file)) = &self.source else {
            return None;
        };
        (core.capabilities().is_some() && self.current(core)).then_some(file)
    }

    fn selection(&self) -> Option<SelectionId> {
        self.row.as_ref().map(|(selection, _)| *selection)
    }

    /// Avatars can be shared across groups in one selection. Attachment
    /// previews stay bound to the exact message that authorized them.
    pub fn same_image(&self, other: &Self) -> bool {
        self.generation == other.generation
            && self.revision == other.revision
            && self.room == other.room
            && self.video_path == other.video_path
            && self.source == other.source
            && match self.source {
                Source::Author(_) => self.selection() == other.selection(),
                _ => self.row == other.row,
            }
    }

    /// Reuse only settled avatars. Pending requests still need their original
    /// selection and row. User avatar URLs are account-wide, unlike room URLs.
    pub fn same_avatar(&self, other: &Self) -> bool {
        match self.source {
            Source::Author(_) => self.generation == other.generation && self.source == other.source,
            Source::Room(_) => self.same_image(other),
            Source::File(_) | Source::Shared(_) => false,
        }
    }

    fn room_version<'a>(core: &'a Session, token: &str) -> Option<&'a str> {
        let room = core.rooms().authorized(token)?;
        (core.supports("avatar") && (room.room_type == 1 || room.is_custom_avatar))
            .then_some(room.avatar_version.as_str())
    }

    pub fn is_avatar(&self) -> bool {
        matches!(self.source, Source::Author(_) | Source::Room(_))
    }

    /// A cached row can reuse a settled login avatar, never start a request.
    pub fn cache_only(&self, login: &Login) -> bool {
        self.row.is_some() && !login.session().fresh_loaded()
    }
}

impl Application {
    /// Only the authenticated user can supply a user picture without a row.
    pub fn account_avatar(&self) -> Option<Picture> {
        let core = self.login()?.session();
        let account = core.account();
        if core.is_closed() || core.is_rejected() || account.user_id.is_empty() {
            return None;
        }
        Some(Picture {
            generation: account.generation,
            room: String::new(),
            revision: 0,
            row: None,
            source: Source::Author(account.user_id.clone()),
            video_path: None,
        })
    }

    pub fn room_avatar(&self, token: &str) -> Option<Picture> {
        let core = self.login()?.session();
        let version = Picture::room_version(&core, token)?;
        Picture::new(&core, token, None, Source::Room(version.to_owned()))
    }

    /// Without a file ID this identifies the local author of the row.
    pub fn message_picture(&self, target: &str, key: &str, file: Option<&str>) -> Option<Picture> {
        if self.target() != Some(target) {
            return None;
        }
        let core = self.login()?.session();
        let room = if file.is_none() && core.cached_history() {
            core.active_conversation()?
        } else {
            core.ready_conversation()?
        };
        let message = core.message(key)?;
        let source = match file {
            Some(id) if !id.is_empty() => Source::File(id.to_owned()),
            None if !message.author_id.is_empty() => Source::Author(message.author_id.clone()),
            _ => return None,
        };
        let mut picture = Picture::new(
            &core,
            &room.token,
            Some((core.selection()?, key.to_owned())),
            source,
        )?;
        picture.video_path = file.and_then(|id| message.file(id)?.video_path.clone());
        picture.matches(message).then_some(picture)
    }
}

impl Login {
    pub fn load_picture<T: Send + 'static>(
        &self,
        picture: Rc<Picture>,
        enlarged: bool,
        decode: impl FnOnce(Vec<u8>) -> Option<T> + Send + 'static,
        done: impl Fn(Result<Option<T>, Failure>) + 'static,
    ) -> PictureRequest {
        let session = Rc::downgrade(&self.session);
        let binding = picture.clone();
        let current = move || {
            session
                .upgrade()
                .is_some_and(|s| binding.current(&s.borrow()))
        };
        let check = current.clone();
        self.driver.picture(
            picture.room.clone(),
            picture.selection(),
            move |client| {
                if !check() {
                    return None;
                }
                let request = (*picture).clone();
                Some(async move {
                    match request.source {
                        Source::Room(_) => client.fetch_conversation_avatar(&request.room).await,
                        Source::Author(id) => client.fetch_user_avatar(&id).await,
                        Source::File(id) | Source::Shared(id) => {
                            if enlarged && let Some(path) = request.video_path {
                                client.fetch_video(&id, &path).await
                            } else if enlarged {
                                client.fetch_large_preview(&id).await
                            } else {
                                client.fetch_file_preview(&id).await
                            }
                        }
                    }
                    .map_err(Into::into)
                })
            },
            decode,
            move |result| {
                if result.as_ref().is_err_and(Failure::is_auth) || current() {
                    done(result);
                } else {
                    done(Ok(None));
                }
            },
        )
    }
}
