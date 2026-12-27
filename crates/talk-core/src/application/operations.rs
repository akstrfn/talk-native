//! Only these operations receive the authenticated client. The host can
//! schedule local work, but cannot read credentials or replace a login.
use super::{editable, own_message};
use crate::{
    driver::{Action, Refusal},
    session::{Failure, Session},
};
use std::{
    cell::RefCell,
    future::Future,
    pin::Pin,
    rc::{Rc, Weak},
};
use talk_api::{
    AddParticipant, ApiError, Client, Conversation, CreateConversation, CreatePoll,
    FetchMentionSuggestions, FetchMessageContext, FetchParticipants, MentionSuggestion, Message,
    MessagePage, NotificationLevel, Participant, Poll, VotePoll,
};

type Work<T> = Pin<Box<dyn Future<Output = Result<T, Failure>> + Send>>;

type Prepare<T> = Box<dyn FnOnce(&Session, Client, String) -> Option<Work<T>>>;

/// A room action belongs to the login and selection that produced it.
/// Only sidebar actions may target a different accessible room.
#[derive(Clone, Default)]
pub struct Destination {
    session: Weak<RefCell<Session>>,
    selection: Option<crate::session::SelectionId>,
    room: Option<String>,
    revision: Option<u64>,
    sidebar: bool,
}

impl Destination {
    fn revision(core: &Session, token: &str) -> Option<u64> {
        if core.active_room() == Some(token) && !core.fresh_loaded() {
            return None;
        }
        core.rooms().revision(token)
    }

    fn matches(&self, core: &Session, token: &str) -> bool {
        self.selection == core.selection()
            && self.revision.is_some()
            && self.revision == Self::revision(core, token)
    }

    /// Check a displayed action or confirmation against its original login,
    /// selection and room details. A fresh message alone does not expire it.
    pub fn current(&self, login: &super::Login) -> bool {
        login.session().capabilities().is_some() && self.same_room(login)
    }

    /// Only for keeping an existing view visible while settings reload.
    /// Executing an action still requires `current`.
    pub fn same_room(&self, login: &super::Login) -> bool {
        let core = login.session();
        self.session.ptr_eq(&Rc::downgrade(&login.session))
            && self.room.as_deref().is_some_and(|t| self.matches(&core, t))
    }
}

impl super::Application {
    pub fn destination(&self, token: &str) -> Destination {
        let Some(login) = self.login() else {
            return Destination::default();
        };
        let core = login.session();
        Destination {
            selection: core.selection(),
            room: Some(token.into()),
            revision: Destination::revision(&core, token),
            ..login.account_destination()
        }
    }
}

impl super::Login {
    fn account_destination(&self) -> Destination {
        Destination {
            session: Rc::downgrade(&self.session),
            ..Destination::default()
        }
    }
}

/// An intent. Check permissions against the destination login at dispatch.
pub struct Operation<T> {
    target: Destination,
    action: Action,
    prepare: Prepare<T>,
}

impl<T: Send + 'static> Operation<T> {
    fn checked<F: Future<Output = Result<T, ApiError>> + Send + 'static>(
        target: Destination,
        action: Action,
        prepare: impl FnOnce(&Session, Client, String) -> Option<F> + 'static,
    ) -> Self {
        Self {
            target,
            action,
            prepare: Box::new(move |core, c, t| {
                let work = prepare(core, c, t)?;
                Some(Box::pin(async move { work.await.map_err(Into::into) }))
            }),
        }
    }

    fn new<F: Future<Output = Result<T, ApiError>> + Send + 'static>(
        target: Destination,
        action: Action,
        work: impl FnOnce(Client, String) -> F + 'static,
    ) -> Self {
        Self::checked(target, action, move |_, c, t| Some(work(c, t)))
    }

    pub fn local(
        target: Destination,
        action: Action,
        future: impl Future<Output = Result<T, Failure>> + Send + 'static,
    ) -> Self {
        Self {
            target,
            action,
            prepare: Box::new(move |_, _, _| Some(Box::pin(future))),
        }
    }

    pub fn action(&self) -> &Action {
        &self.action
    }
}

impl super::Login {
    /// Suppress stale reads. A completed write for a superseded selection
    /// requests a refresh without publishing its result into the new view.
    pub fn run<T: Send + 'static>(
        &self,
        op: Operation<T>,
        refresh: impl FnOnce() + 'static,
        done: impl FnOnce(Result<T, Failure>) + 'static,
    ) -> Result<(), Refusal> {
        let core = self.session();
        let target = op.target;
        if !self.ready || core.is_closed() {
            return Err(Refusal::NotReady);
        }
        if !target.session.ptr_eq(&Rc::downgrade(&self.session)) {
            return Err(Refusal::ForeignGeneration);
        }
        if let Some(t) = target.room.as_deref()
            && (!target.matches(&core, t) || !target.sidebar && core.active_room() != Some(t))
        {
            return Err(Refusal::StaleSelection);
        }
        let lookup = matches!(op.action, Action::Lookup);
        let write = matches!(
            op.action,
            Action::Write | Action::Message(_) | Action::Transfer(_)
        );
        let client = self.driver.client().ok_or(Refusal::NotReady)?;
        let work = (op.prepare)(&core, client, target.room.clone().unwrap_or_default())
            .ok_or(Refusal::StaleHandle)?;
        drop(core);
        self.driver
            .action(target.room.clone(), op.action, work, move |result| {
                if !result.as_ref().is_err_and(Failure::is_auth) {
                    let Some(session) = target.session.upgrade() else {
                        return;
                    };
                    let core = session.borrow();
                    if core.is_closed() || core.is_rejected() {
                        return;
                    }
                    let room = target.room.as_deref();
                    if lookup
                        && (core.capabilities().is_none()
                            || room.is_some_and(|t| !target.matches(&core, t)))
                    {
                        return;
                    }
                    // Room creation may already have committed. Refresh the
                    // list without navigating while permissions are unknown.
                    let stale = match room {
                        Some(token) => {
                            core.selection() != target.selection || !core.accessible(token)
                        }
                        None => core.capabilities().is_none(),
                    };
                    if stale {
                        drop(core);
                        if write {
                            refresh();
                        }
                        return;
                    }
                }
                done(result);
            })
    }
}

pub fn moderator(role: &str) -> bool {
    matches!(
        role,
        "1" | "2" | "6" | "owner" | "moderator" | "guest-moderator"
    )
}

fn administrator(role: &str) -> bool {
    matches!(role, "1" | "2" | "owner" | "moderator")
}

pub fn manages(room: &Conversation) -> bool {
    matches!(room.room_type, 2 | 3)
        && !matches!(room.object_type.as_str(), "share:password" | "room")
        && administrator(&room.participant_type)
}

fn email_allowed(room: &Conversation, force_passwords: bool) -> bool {
    room.room_type == 3 && room.is_public && (!force_passwords || room.has_password)
}

pub fn manageable_participant(room: &Conversation, p: &Participant, user: &str) -> bool {
    manages(room)
        && !user.is_empty()
        && (p.room_token.is_empty() || p.room_token == room.token)
        && p.attendee_id
            .parse::<i64>()
            .is_ok_and(|id| id > 0 && id.to_string() == p.attendee_id)
        && p.attendee_id != room.attendee_id
        && !p.actor_id.is_empty()
        && matches!(p.actor_type.as_str(), "users" | "guests")
        && (p.actor_type != "users" || user != p.actor_id)
        && matches!(
            p.participant_type.as_str(),
            "2" | "3" | "4" | "5" | "6" | "user" | "guest" | "moderator" | "guest-moderator"
        )
}

#[test]
fn administration_and_email_require_the_actual_room_policy() {
    let mut r = Conversation::default();
    r.participant_type = "1".into();
    r.room_type = 2;
    r.is_public = true;
    r.token = "A".into();
    let mut p = Participant::default();
    p.actor_type = "users".into();
    p.actor_id = "bob".into();
    p.attendee_id = "2".into();
    p.participant_type = "user".into();
    assert!(manageable_participant(&r, &p, "alice"));
    assert!(!manageable_participant(&r, &p, "bob"));
    p.room_token = "B".into();
    assert!(!manageable_participant(&r, &p, "alice"));
    p.room_token = "A".into();
    p.participant_type = "owner".into();
    assert!(!manageable_participant(&r, &p, "alice"));
    assert!(manages(&r));
    assert!(!email_allowed(&r, false));
    r.room_type = 3;
    assert!(!email_allowed(&r, true));
    r.has_password = true;
    assert!(email_allowed(&r, true));
    for kind in ["share:password", "room"] {
        r.object_type = kind.into();
        assert!(!manages(&r));
    }
    assert!(!administrator("6") && !administrator("guest-moderator"));
}

pub enum Change {
    Favourite(bool),
    Archive(bool),
    Notify(i32),
    Leave,
    Delete,
    Rename,
    Description,
    Password,
    Public(bool),
    Lobby(bool),
    ReadOnly(bool),
    Expire(i32),
    Visibility(i32),
    Invite(&'static str),
    Participant(Box<Participant>, Option<bool>),
}

impl Change {
    pub fn allowed(&self, core: &Session, r: &Conversation) -> bool {
        use Change::*;
        let Some(c) = core.capabilities() else {
            return false;
        };
        if !core.accessible(&r.token)
            || (core.active_room() == Some(&r.token) && !core.fresh_loaded())
        {
            return false;
        }
        match self {
            Favourite(v) => core.supports("favorites") && r.is_favorite != *v,
            Archive(v) => core.supports("archived-conversations-v2") && r.is_archived != *v,
            Notify(_) => core.supports("notification-levels"),
            Leave => r.can_leave_conversation && r.room_type != 6,
            _ if !manages(r)
                || !core.supports("conversation-v4")
                || core.active_room() != Some(&r.token) =>
            {
                false
            }
            Delete => r.can_delete_conversation,
            Description => core.supports("room-description"),
            Password => r.is_public,
            Visibility(_) => r.is_public && core.supports("listable-rooms"),
            Lobby(_) => core.supports("webinary-lobby"),
            ReadOnly(_) => core.supports("read-only-rooms"),
            Expire(_) => core.supports("message-expiration"),
            Invite("users") | Rename | Public(_) => true,
            Participant(p, role) => {
                manageable_participant(r, p, &core.account().user_id)
                    && role.is_none_or(|promote| promote != moderator(&p.participant_type))
            }
            Invite(source) => {
                core.supports("invite-groups-and-mails")
                    && (*source == "groups"
                        || *source == "emails" && email_allowed(r, c.conversations.force_passwords))
            }
        }
    }
    pub fn apply(self, mut target: Destination, value: String) -> Operation<bool> {
        target.sidebar = true;
        Operation::checked(target, Action::Write, move |core, c, t| {
            use Change::*;
            let room = core.room(&t).filter(|r| self.allowed(core, r))?;
            if matches!(self, Password | Public(true))
                && core
                    .capabilities()
                    .is_some_and(|c| c.conversations.force_passwords)
                && value.trim().is_empty()
            {
                return None;
            }
            let user = core.account().user_id.clone();
            let viewer = room.attendee_id.clone();
            Some(async move {
                match self {
                    Favourite(v) => c.set_favorite(&t, v).await,
                    Archive(v) => c.archive_conversation(&t, v).await,
                    Notify(n) => {
                        c.set_notification_level(&t, NotificationLevel::from_wire(n))
                            .await
                    }
                    Leave => c.leave_conversation(&t).await,
                    Delete => c.delete_conversation(&t).await,
                    Rename => c.rename_conversation(&t, &value).await,
                    Description => c.set_conversation_description(&t, &value).await,
                    Password => c.set_conversation_password(&t, &value).await,
                    Public(v) => {
                        c.set_conversation_public(
                            &t,
                            v,
                            (!value.is_empty()).then_some(value.as_str()),
                        )
                        .await
                    }
                    Lobby(v) => c.set_conversation_lobby(&t, v).await,
                    ReadOnly(v) => c.set_conversation_read_only(&t, i32::from(v)).await,
                    Expire(n) => c.set_message_expiration(&t, n).await,
                    Visibility(n) => c.set_conversation_listable_scope(&t, n).await,
                    Invite(source) => c
                        .add_participant(&t, {
                            let mut person = AddParticipant::default();
                            person.participant = value;
                            person.source = source.into();
                            person
                        })
                        .await
                        .map(|_| ()),
                    Participant(p, role) => {
                        let current = c
                            .fetch_participants(&t, FetchParticipants::default())
                            .await?;
                        let mut viewers = current.iter().filter(|a| {
                            (!viewer.is_empty() && a.attendee_id == viewer)
                                || (a.actor_type == "users" && a.actor_id == user)
                        });
                        let mut targets = current.iter().filter(|a| a.attendee_id == p.attendee_id);
                        if !viewers.next().is_some_and(|v| {
                            v.actor_type == "users"
                                && v.actor_id == user
                                && (viewer.is_empty() || v.attendee_id == viewer)
                                && v.attendee_id != p.attendee_id
                                && administrator(&v.participant_type)
                        }) || viewers.next().is_some()
                            || !targets.next().is_some_and(|a| {
                                a.actor_id == p.actor_id
                                    && a.actor_type == p.actor_type
                                    && a.participant_type == p.participant_type
                                    && a.display_name == p.display_name
                            })
                            || targets.next().is_some()
                            || current
                                .iter()
                                .any(|a| !a.room_token.is_empty() && a.room_token != t)
                        {
                            return Ok(false);
                        }
                        match role {
                            Some(v) => c.set_participant_moderator(&t, &p.attendee_id, v).await,
                            None => c.remove_participant(&t, &p.attendee_id).await,
                        }
                    }
                }
                .map(|_| true)
            })
        })
    }
}

pub fn participants(target: Destination) -> Operation<Vec<Participant>> {
    Operation::new(target, Action::Lookup, |c, t| async move {
        let mut request = FetchParticipants::default();
        request.include_status = true;
        c.fetch_participants(&t, request).await
    })
}

impl Session {
    pub fn can_create_room(&self, kind: i32) -> bool {
        self.capabilities().is_some_and(|caps| {
            caps.supports("conversation-v4")
                && match kind {
                    1 => true,
                    2 => caps.conversations.can_create,
                    3 => {
                        caps.conversations.can_create
                            && (!caps.conversations.force_passwords
                                || caps.supports("conversation-creation-password"))
                    }
                    _ => false,
                }
        })
    }
}

pub struct CreatedRoom {
    generation: u64,
    navigation: u64,
    token: String,
}

impl super::Application {
    pub fn search_users(&self, query: String) -> Option<Operation<Vec<talk_api::UserSuggestion>>> {
        let target = self.login()?.account_destination();
        Some(Operation::checked(
            target,
            Action::Lookup,
            move |core, client, _| {
                core.can_create_room(1)
                    .then_some(async move { client.search_users(&query).await })
            },
        ))
    }

    pub fn create_room(&mut self, request: CreateConversation) -> Option<Operation<CreatedRoom>> {
        let login = self.login.as_mut()?;
        let generation = login.generation;
        let navigation = login.navigate();
        Some(Operation::checked(
            login.account_destination(),
            Action::Write,
            move |core, c, _| {
                let caps = core.capabilities()?;
                (core.can_create_room(request.room_type)
                    && (request.room_type != 1 || !request.invite.trim().is_empty())
                    && (request.room_type != 3
                        || !caps.conversations.force_passwords
                        || !request.password.is_empty())
                    && (request.password.is_empty()
                        || caps.supports("conversation-creation-password")))
                .then_some(async move {
                    let room = c.create_conversation(request).await?;
                    Ok(CreatedRoom {
                        generation,
                        navigation,
                        token: room.token,
                    })
                })
            },
        ))
    }

    /// Always refresh the list. Only the latest user choice can open a room,
    /// and only after the list confirms access.
    pub fn room_created(
        &mut self,
        room: CreatedRoom,
        now: std::time::Instant,
    ) -> Option<super::ReadFailure> {
        let login = self.current_login(room.generation)?;
        if login.navigation == room.navigation {
            login.created = Some(room.token);
        }
        login.refresh_rooms(now)
    }
}

/// Read the live row and its available actions together. Dispatch repeats
/// the same checks, including the displayed room and the confirmed values.
pub struct MessageActions<'a> {
    pub message: &'a Message,
    pub room: &'a Conversation,
    pub can_reply: bool,
    pub can_react: bool,
    pub can_edit: bool,
    pub can_delete: bool,
    pub can_remind: bool,
    pub poll: Option<&'a Poll>,
    pub can_vote: bool,
    pub can_close_poll: bool,
}

impl Session {
    /// Servers with separate reaction permissions can allow reactions in a
    /// room where this participant cannot post a message.
    pub fn can_react(&self) -> bool {
        self.supports("reactions")
            && if self.supports("react-permission") {
                self.ready_conversation()
                    .is_some_and(|room| room.read_only_state == 0 && room.permissions & 256 != 0)
            } else {
                self.writable()
            }
    }

    pub(super) fn actions_for(&self, key: &str) -> Option<MessageActions<'_>> {
        let room = self.ready_conversation()?;
        let message = self.message(key)?;
        if !message.conversation_token.is_empty() && message.conversation_token != room.token {
            return None;
        }
        let user = &self.account().user_id;
        let writable = self.writable();
        let actionable = !super::projected_system_message(message)
            && !crate::timeline::id_before(self.forward_cursor(), key);
        let patch = writable && actionable;
        let poll = message.poll.as_deref().filter(|p| {
            !p.id.is_empty()
                && self.supports("talk-polls")
                && (p.conversation_token.is_empty() || p.conversation_token == room.token)
        });
        let can_vote = patch && poll.is_some_and(open_ballot);
        Some(MessageActions {
            message,
            room,
            poll,
            can_vote,
            can_reply: writable && super::replyable(message),
            can_react: actionable && self.can_react(),
            can_edit: patch && editable(message, user),
            can_delete: patch && (own_message(message, user) || moderator(&room.participant_type)),
            can_remind: self.supports("remind-me-later"),
            can_close_poll: can_vote && poll.is_some_and(|p| can_close(message, p, user, room)),
        })
    }

    pub fn last_editable(&self) -> Option<&str> {
        if !self.writable() {
            return None;
        }
        self.timeline()
            .rows()
            .iter()
            .rev()
            .find(|m| {
                editable(m, &self.account().user_id)
                    && !crate::timeline::id_before(self.forward_cursor(), &m.id)
            })
            .map(|m| m.id.as_str())
    }

    pub fn can_create_poll(&self) -> bool {
        self.writable()
            && self.supports("talk-polls")
            && self.ready_conversation().is_some_and(|r| r.room_type != 1)
    }
}

/// A completion can be held by the frontend after delivery. Recheck its
/// original login and selection before touching a row, even on A → B → A.
struct Row {
    generation: u64,
    selection: crate::session::SelectionId,
    key: String,
}

impl Row {
    fn new(core: &Session, key: String) -> Option<Self> {
        Some(Self {
            generation: core.account().generation,
            selection: core.selection()?,
            key,
        })
    }

    fn current<'a>(&self, core: &'a Session) -> Option<&'a Message> {
        if core.account().generation != self.generation || core.selection() != Some(self.selection)
        {
            return None;
        }
        core.message(&self.key)
    }
}

pub struct Confirmed {
    row: Row,
    patch: Patch,
}

enum Patch {
    Edit {
        original: String,
        text: String,
        truncated: bool,
        timestamp: talk_api::UnixTimestamp,
    },
    Reaction {
        emoji: String,
        remove: bool,
        before: Option<i32>,
        count: i32,
    },
    Delete,
}

impl Confirmed {
    fn apply(self, core: &mut Session) -> Option<crate::session::Update> {
        let mut row = self.row.current(core)?.clone();
        match self.patch {
            Patch::Edit {
                original,
                text,
                truncated,
                timestamp,
            } => {
                if row.text != original || text.is_empty() {
                    return None;
                }
                row.text = text;
                row.text_may_be_truncated = truncated;
                row.last_edited_timestamp = Some(timestamp);
            }
            Patch::Reaction {
                emoji,
                remove,
                before,
                count,
            } => {
                if row.reactions.get(&emoji).copied() != before
                    || row.reactions_self.contains(&emoji) != remove
                {
                    return None;
                }
                row.reactions_self.retain(|e| e != &emoji);
                if count == 0 {
                    row.reactions.remove(&emoji);
                } else {
                    if !remove {
                        row.reactions_self.push(emoji.clone());
                    }
                    row.reactions.insert(emoji, count);
                }
            }
            Patch::Delete => row.deleted = true,
        }
        core.patch_message(row)
    }
}

impl super::Application {
    pub fn confirm(
        &mut self,
        change: Confirmed,
        now: std::time::Instant,
    ) -> Option<(u64, super::Changes)> {
        let generation = change.row.generation;
        let login = self.current_login(generation)?;
        let update = change.apply(&mut login.session.borrow_mut());
        let mut changes = match update {
            Some(update) => self.reconcile(generation, None, update, now)?,
            None => super::Changes::default(),
        };
        if let Some(failed) = self.refresh_after_write(now) {
            if failed.notify && changes.notices.is_empty() {
                changes.notices.push(super::Notice::LoadFailed);
            }
            if !matches!(failed.poll, super::PollTimer::Keep) {
                changes.poll = failed.poll;
            }
        }
        Some((generation, changes))
    }
}

pub fn edit(
    target: Destination,
    id: String,
    original: String,
    value: String,
) -> Operation<Confirmed> {
    Operation::checked(target, Action::Message(id.clone()), move |core, c, t| {
        let actions = core.actions_for(&id)?;
        let row = Row::new(core, id)?;
        (actions.can_edit && actions.message.text == original && !value.trim().is_empty())
            .then_some(async move {
                let edited = c.edit_message(&t, &row.key, &value).await?;
                Ok(Confirmed {
                    row,
                    patch: Patch::Edit {
                        original,
                        text: edited.text,
                        truncated: edited.text_may_be_truncated,
                        timestamp: edited.last_edited_timestamp.unwrap_or_default(),
                    },
                })
            })
    })
}

pub fn react(target: Destination, id: String, emoji: String) -> Operation<Confirmed> {
    Operation::checked(target, Action::Message(id.clone()), move |core, c, t| {
        let actions = core.actions_for(&id)?;
        if !actions.can_react || emoji.is_empty() || emoji.len() > 128 {
            return None;
        }
        let m = actions.message;
        let remove = m.reactions_self.contains(&emoji);
        let before = m.reactions.get(&emoji).copied();
        let row = Row::new(core, id)?;
        Some(async move {
            let actors = if remove {
                c.remove_reaction(&t, &row.key, &emoji).await
            } else {
                c.add_reaction(&t, &row.key, &emoji).await
            }?;
            Ok(Confirmed {
                row,
                patch: Patch::Reaction {
                    emoji,
                    remove,
                    before,
                    count: actors.len() as i32,
                },
            })
        })
    })
}

pub fn delete(
    target: Destination,
    id: String,
    author: String,
    text: String,
) -> Operation<Confirmed> {
    Operation::checked(target, Action::Message(id.clone()), move |core, c, t| {
        let actions = core.actions_for(&id)?;
        let m = actions.message;
        let row = Row::new(core, id)?;
        (actions.can_delete && m.author_id == author && m.text == text).then_some(async move {
            c.delete_message(&t, &row.key).await?;
            Ok(Confirmed {
                row,
                patch: Patch::Delete,
            })
        })
    })
}

pub fn reminder(target: Destination, id: String, when: talk_api::UnixTimestamp) -> Operation<()> {
    Operation::checked(target, Action::Write, move |core, c, t| {
        core.actions_for(&id)?
            .can_remind
            .then_some(async move { c.set_message_reminder(&t, &id, when).await })
    })
}

pub fn search(target: Destination, search: String) -> Operation<Vec<Message>> {
    Operation::new(target, Action::Lookup, move |c, t| async move {
        c.search_messages(&t, &search).await
    })
}

pub struct Threads {
    version: u64,
    rows: Vec<talk_api::model::Thread>,
}

impl Threads {
    pub fn available(self, core: &Session) -> impl Iterator<Item = talk_api::model::Thread> {
        self.rows.into_iter().filter(move |thread| {
            core.supports("threads")
                && Destination::revision(core, &thread.room).is_some_and(|rev| rev <= self.version)
                && core
                    .room_timeline(&thread.room)
                    .is_none_or(|t| t.allows_snippet(&thread.id.to_string()))
        })
    }
}

impl super::Application {
    pub fn threads(&self, room: Option<&str>) -> Option<Operation<Threads>> {
        let login = self.login()?;
        let target = room.map_or_else(|| login.account_destination(), |t| self.destination(t));
        Some(Operation::checked(
            target,
            Action::Lookup,
            |core, client, token| {
                let version = core.rooms().version();
                core.supports("threads").then_some(async move {
                    let rows = client
                        .fetch_threads((!token.is_empty()).then_some(token.as_str()))
                        .await?;
                    Ok(Threads { version, rows })
                })
            },
        ))
    }
}

pub struct ThreadPage {
    room: String,
    id: u64,
    messages: Vec<Message>,
}

impl ThreadPage {
    pub fn rows(self, core: &Session) -> Vec<Message> {
        if !core.supports("threads") || !core.accessible(&self.room) {
            return Vec::new();
        }
        let empty = crate::timeline::Timeline::default();
        let timeline = core.room_timeline(&self.room).unwrap_or(&empty);
        let root = self.id.to_string();
        timeline
            .context_rows(self.messages)
            .into_iter()
            .filter(|m| m.thread_id == Some(self.id) || m.id == root)
            .collect()
    }
}

pub fn thread_messages(mut target: Destination, id: u64) -> Operation<ThreadPage> {
    // A subscription can be read without selecting its room or moving read markers.
    target.sidebar = true;
    Operation::checked(target, Action::Lookup, move |core, client, room| {
        core.supports("threads").then_some(async move {
            let mut query = talk_api::FetchMessages::default();
            query.thread_id = Some(id.to_string());
            query.limit = 50;
            query.no_status_update = true;
            let messages = client.fetch_messages(&room, query).await?;
            Ok(ThreadPage { room, id, messages })
        })
    })
}

#[derive(Clone, Default)]
pub struct SharedCursor {
    offsets: Vec<String>,
    withdrawn: std::collections::BTreeSet<u64>,
}

const SHARED_PAGE_SIZE: usize = 25;

pub enum SharedItem<'a> {
    Message(&'a Message),
    File(
        &'a Message,
        &'a talk_api::MessageParameter,
        Option<super::Picture>,
    ),
}

type SharedImage = dyn Fn(&Message, &talk_api::MessageParameter) -> Option<super::Picture> + Send;

pub struct SharedPage {
    messages: Vec<Message>,
    image: Box<SharedImage>,
    pub newer: Option<SharedCursor>,
    pub older: Option<SharedCursor>,
}

impl SharedPage {
    // The server pages messages. One message can contain many files. Keep
    // the original response and only expand the visible batch into choices.
    pub fn items<'a>(&'a self, core: &'a Session, batch: usize) -> (Vec<SharedItem<'a>>, bool) {
        let mut entries = self
            .messages
            .iter()
            .flat_map(|message| {
                let plain = message.file_parameters().next().is_none().then_some(None);
                message
                    .file_parameters()
                    .map(Some)
                    .chain(plain)
                    .map(move |file| (message, file))
            })
            .skip(batch.saturating_mul(SHARED_PAGE_SIZE));
        let items = entries
            .by_ref()
            .take(SHARED_PAGE_SIZE)
            .filter_map(|(message, file)| {
                if !core.timeline().allows_snippet(&message.id) {
                    return None;
                }
                let current = core.message(&message.id).unwrap_or(message);
                let Some(file) = file else {
                    return Some(SharedItem::Message(current));
                };
                let original = message.file(&file.id)?;
                let file = current.file(&file.id)?;
                let image = (self.image)(message, original);
                if image
                    .as_ref()
                    .is_some_and(|p| p.attachment_in(core) != Some(file.id.as_str()))
                {
                    return None;
                }
                Some(SharedItem::File(current, file, image))
            })
            .collect();
        (items, entries.next().is_some())
    }
}

pub fn shared_items(
    target: Destination,
    kind: Option<&'static str>,
    mut cursor: SharedCursor,
) -> Operation<SharedPage> {
    Operation::checked(target, Action::Lookup, move |core, c, t| {
        let image = super::Picture::shared_images(core)?;
        Some(async move {
            let page = match kind {
                Some(kind) => {
                    c.fetch_shared_page(&t, kind, cursor.offsets.last().map(String::as_str))
                        .await?
                }
                None => c.fetch_shared_overview(&t).await?,
            };
            // A withdrawal can arrive on a different page from its original.
            let mut rows = crate::timeline::Timeline::default();
            let report = rows.replace_recent(page.messages);
            cursor.withdrawn.extend(
                report
                    .withdrawn
                    .iter()
                    .filter_map(|id| talk_api::parse_object_id(id)),
            );
            let messages = rows
                .into_rows()
                .into_iter()
                .filter(|m| {
                    !m.deleted
                        && talk_api::parse_object_id(&m.id)
                            .is_some_and(|id| !cursor.withdrawn.contains(&id))
                })
                .rev()
                .collect();
            let newer = (!cursor.offsets.is_empty()).then(|| {
                let mut newer = cursor.clone();
                newer.offsets.pop();
                newer
            });
            let older = page.last_given_message_id.map(|id| {
                cursor.offsets.push(id);
                cursor
            });
            Ok(SharedPage {
                messages,
                image: Box::new(image),
                newer,
                older,
            })
        })
    })
}

pub fn context(target: Destination, query: String) -> Operation<MessagePage> {
    Operation::new(target, Action::Lookup, move |c, t| async move {
        c.fetch_message_context(&t, &query, FetchMessageContext::default())
            .await
    })
}

pub struct Mentions {
    generation: u64,
    request: crate::composer::MentionRequest,
    rows: Vec<MentionSuggestion>,
}

impl super::Application {
    pub fn mention_query(&self) -> Option<&str> {
        self.authoring.mention_query()
    }

    pub fn mentions(&mut self, target: &str) -> Option<Operation<Mentions>> {
        self.writable_editor(target)?;
        let request = self.authoring.begin_mention_request()?;
        let destination = self.destination(&request.room);
        Some(Operation::checked(
            destination,
            Action::Read,
            move |core, c, t| {
                let generation = core.account().generation;
                core.writable().then_some(async move {
                    let mut query = FetchMentionSuggestions::default();
                    query.search = request.query.clone();
                    query.limit = 10;
                    query.include_status = true;
                    let rows = c.fetch_mention_suggestions(&t, query).await?;
                    Ok(Mentions {
                        generation,
                        request,
                        rows,
                    })
                })
            },
        ))
    }

    pub fn accept_mentions(
        &mut self,
        result: Mentions,
    ) -> Option<&[crate::composer::MentionSuggestion]> {
        if !self.current(result.generation) {
            return None;
        }
        let entries = result
            .rows
            .into_iter()
            .map(|m| crate::composer::MentionCandidate {
                id: m.id,
                mention_id: Some(m.mention_id),
                label: Some(m.label),
            });
        self.authoring
            .accept_mention_response(&result.request, entries)
            .then(|| self.authoring.mention_suggestions())
    }

    pub fn clear_mentions(&mut self, target: &str) {
        if self.target() == Some(target) {
            self.authoring.clear_mentions();
        }
    }
}

pub fn create_poll(target: Destination, request: CreatePoll) -> Operation<Poll> {
    Operation::checked(target, Action::Write, move |core, c, t| {
        core.can_create_poll()
            .then_some(async move { c.create_poll(&t, request).await })
    })
}

enum BallotAction {
    Read,
    Vote,
    Close,
}

pub struct BallotChange {
    row: Row,
    action: BallotAction,
    before: Poll,
    after: Poll,
}

pub enum BallotUpdate {
    Changed(usize),
    Refresh { key: String, id: String },
    CloseUnconfirmed,
}

impl super::Application {
    /// Queue only identities while the single detail-read slot is occupied.
    pub fn ballot(
        &self,
        key: &str,
        id: &str,
        retry: impl FnOnce() + 'static,
    ) -> Option<Operation<BallotChange>> {
        let login = self.login.as_ref()?;
        let core = login.session.borrow();
        let room = core.active_room()?;
        let row = Row::new(&core, key.to_owned())?;
        let poll = core.actions_for(key)?.poll?;
        if poll.id != id {
            return None;
        }
        let owner = Rc::downgrade(&login.session);
        let selection = row.selection;
        if login.driver.defer_ballot(room, key, move || {
            if owner
                .upgrade()
                .is_some_and(|s| s.borrow().selection() == Some(selection))
            {
                retry();
            }
        }) {
            return None;
        }
        let id = id.to_owned();
        Some(Operation::checked(
            self.destination(room),
            Action::Ballot(key.to_owned()),
            move |core, c, t| {
                let poll = row.current(core)?.poll.as_deref()?;
                if !core.supports("talk-polls") || poll.id != id {
                    return None;
                }
                let before = poll.clone();
                Some(async move {
                    let after = c.fetch_poll(&t, &id).await?;
                    Ok(BallotChange {
                        row,
                        action: BallotAction::Read,
                        before,
                        after,
                    })
                })
            },
        ))
    }

    pub fn apply_ballot(&mut self, change: BallotChange) -> Option<BallotUpdate> {
        let BallotChange {
            row,
            action,
            before,
            after,
        } = change;
        let mut core = self.login.as_ref()?.session.borrow_mut();
        let current = row.current(&core)?.poll.as_deref()?;
        if !core.supports("talk-polls") || !core.fresh_loaded() || current.id != before.id {
            return None;
        }
        if matches!(action, BallotAction::Close) && after.status != 1 {
            return Some(BallotUpdate::CloseUnconfirmed);
        }
        let unchanged = current == &after;
        let raced = current != &before;
        if !matches!(action, BallotAction::Read) {
            core.ballot_written();
        }
        if unchanged {
            return None;
        }
        if raced {
            // History or a delayed detail response raced this write. Read the
            // latest result once. Never replay a vote or close.
            return (!matches!(action, BallotAction::Read)).then_some(BallotUpdate::Refresh {
                key: row.key,
                id: before.id,
            });
        }
        core.update_poll(&row.key, after).map(BallotUpdate::Changed)
    }
}

fn open_ballot(p: &Poll) -> bool {
    p.has_settings
        && (0..=1).contains(&p.result_mode)
        && p.status == 0
        && !p.draft
        && p.max_votes >= 0
        && p.options.len() >= 2
        && p.options.iter().all(|v| !v.is_empty())
}

fn can_close(msg: &Message, p: &Poll, user: &str, room: &Conversation) -> bool {
    let creator = if p.actor_id.is_empty() && p.actor_type.is_empty() {
        own_message(msg, user)
    } else {
        p.actor_type == "users" && p.actor_id == user
    };
    creator || moderator(&room.participant_type)
}

pub fn vote(
    target: Destination,
    key: String,
    poll: std::rc::Rc<Poll>,
    votes: Option<Vec<i32>>,
) -> Operation<BallotChange> {
    Operation::checked(target, Action::Message(key.clone()), move |core, c, t| {
        let actions = core.actions_for(&key)?;
        if actions.poll != Some(&poll)
            || !actions.can_vote
            || votes.is_none() && !actions.can_close_poll
        {
            return None;
        }
        let row = Row::new(core, key)?;
        let before = Rc::unwrap_or_clone(poll);
        Some(async move {
            let (action, after) = match votes {
                Some(option_ids) => {
                    let mut vote = VotePoll::default();
                    vote.option_ids = option_ids;
                    (BallotAction::Vote, c.vote_poll(&t, &before.id, vote).await?)
                }
                None => (BallotAction::Close, c.close_poll(&t, &before.id).await?),
            };
            Ok(BallotChange {
                row,
                action,
                before,
                after,
            })
        })
    })
}

pub enum Upload {
    Sent,
    Uploaded,
    Unconfirmed,
    NotUploaded,
}

pub fn upload(target: Destination, name: String, bytes: Vec<u8>) -> Operation<Upload> {
    transfer(target, Some(name), bytes)
}

pub fn voice_message(target: Destination, wav: Vec<u8>) -> Operation<Upload> {
    transfer(target, None, wav)
}

fn transfer(target: Destination, name: Option<String>, bytes: Vec<u8>) -> Operation<Upload> {
    let stop = std::sync::Arc::<std::sync::atomic::AtomicBool>::default();
    Operation::checked(target, Action::Transfer(stop.clone()), move |core, c, t| {
        if core.active_room() != Some(&t)
            || !core.writable()
            || !core.capabilities()?.chat.attachments_allowed
            || (name.is_none() && !core.supports("voice-message-sharing"))
        {
            return None;
        }
        Some(async move {
            let allowed = || !stop.load(std::sync::atomic::Ordering::Acquire);
            let result = match name {
                Some(name) => c.send_attachment_while(&t, &name, bytes, allowed).await,
                None => c.send_voice_while(&t, bytes, allowed).await,
            };
            match result {
                Ok(()) => Ok(Upload::Sent),
                Err(e) if Failure::from(e.api_error().clone()).is_auth() => {
                    Err(e.api_error().clone())
                }
                Err(talk_api::SendAttachmentError::UploadedUnconfirmed(_)) => Ok(Upload::Uploaded),
                Err(talk_api::SendAttachmentError::UploadOutcomeUnknown(_)) => {
                    Ok(Upload::Unconfirmed)
                }
                Err(talk_api::SendAttachmentError::NotUploaded(_)) => Ok(Upload::NotUploaded),
            }
        })
    })
}
