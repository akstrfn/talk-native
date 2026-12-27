//! Committed editor input is bound to the exact account and room selection.
use super::{Application, PollTimer, replyable};
use crate::{
    composer::{
        DRAFT_BUDGET, Draft, EditError, RecoveryError, RecoveryId, RecoveryInfo, RecoveryTarget,
        Reply, Selection, SendError,
    },
    session::{SelectionId, SendRejectReason, Session},
};

#[derive(Clone, Copy, Default)]
pub struct EditorInput<'a> {
    pub text: &'a str,
    pub selection: Selection,
    pub silent: bool,
}

impl<'a> From<&'a str> for EditorInput<'a> {
    fn from(text: &'a str) -> Self {
        Self {
            text,
            selection: Selection::collapsed(text.len()),
            silent: false,
        }
    }
}

pub enum DraftEdit<'a> {
    Insert(&'a str),
    Wrap(&'a str),
    Link,
    Mention,
    Complete(usize),
}

pub(super) fn binding(scope: &str, core: &Session) -> Option<(SelectionId, String)> {
    let selection = core.selection()?;
    let room = core.active_room()?;
    let generation = core.account().generation;
    Some((
        selection,
        format!("{generation}:{}:{}:{scope}{room}", selection.0, scope.len()),
    ))
}

impl Application {
    /// An old A view cannot target a later A selection.
    pub fn target(&self) -> Option<&str> {
        let login = self.login.as_ref()?;
        let (selection, target) = login.target.as_ref()?;
        let core = login.session.borrow();
        (core.selection() == Some(*selection)
            && self.authoring.account() == Some(&login.scope)
            && self.authoring.bound_to(core.active_conversation()?))
        .then_some(target)
    }

    /// Only fresh, accessible rows of the displayed selection can drive actions.
    pub fn with_message<T>(
        &self,
        target: &str,
        key: &str,
        read: impl FnOnce(super::operations::MessageActions<'_>) -> T,
    ) -> Option<T> {
        if self.target() != Some(target) {
            return None;
        }
        let core = self.login.as_ref()?.session();
        Some(read(core.actions_for(key)?))
    }

    pub fn draft(&self) -> &Draft {
        self.authoring.draft()
    }

    /// Room tokens and their access revisions, never the draft contents.
    pub fn draft_rooms(&self, include_active: bool) -> std::collections::BTreeMap<String, u64> {
        let Some(login) = self
            .login
            .as_ref()
            .filter(|login| login.ready && self.authoring.account() == Some(login.scope.as_str()))
        else {
            return Default::default();
        };
        self.authoring
            .draft_rooms(&login.session(), include_active)
            .map(|(token, revision)| (token.to_owned(), revision))
            .collect()
    }

    pub(super) fn writable_editor(&self, target: &str) -> Option<std::cell::Ref<'_, Session>> {
        let login = self.login.as_ref()?;
        if !login.ready || self.target() != Some(target) {
            return None;
        }
        let core = login.session.borrow();
        core.writable().then_some(core)
    }

    pub fn sending(&self, target: &str) -> Option<&str> {
        self.writable_editor(target)?;
        self.authoring.pending_text()
    }

    pub fn can_send(&self, target: &str) -> bool {
        self.writable_editor(target).is_some_and(|core| {
            !core.has_pending_send(core.active_room().unwrap_or_default())
                && self
                    .draft()
                    .reply
                    .as_ref()
                    .is_none_or(|r| core.message(&r.message_id).is_some_and(replyable))
        })
    }

    pub fn edit_draft(
        &mut self,
        target: &str,
        edit: DraftEdit<'_>,
    ) -> Result<Selection, EditError> {
        if self.writable_editor(target).is_none() {
            return Err(EditError::NotWritable);
        }
        let author = &mut self.authoring;
        match edit {
            DraftEdit::Insert(text) => author.insert(text)?,
            DraftEdit::Wrap(marker) => author.wrap_selection(marker)?,
            DraftEdit::Link => author.insert_link()?,
            DraftEdit::Mention => author.insert_mention_marker()?,
            DraftEdit::Complete(index) => author.try_complete_mention(index)?,
        }
        Ok(author.draft().selection)
    }

    pub fn reply(&mut self, target: &str, key: Option<&str>) -> bool {
        let Some(key) = key else {
            return self.target() == Some(target) && self.authoring.set_reply(None);
        };
        if self.writable_editor(target).is_none()
            || self.with_message(target, key, |row| row.can_reply) != Some(true)
        {
            return false;
        }
        self.authoring.set_reply(Some(Reply {
            message_id: key.to_owned(),
        }))
    }

    pub fn has_recovery(&self) -> bool {
        self.login
            .as_ref()
            .is_some_and(|login| self.authoring.recovery_count(&login.scope) != 0)
    }

    pub fn recoveries(&self) -> Vec<RecoveryInfo> {
        self.login
            .as_ref()
            .map(|login| self.authoring.recoveries(&login.scope))
            .unwrap_or_default()
    }

    pub fn recovery(&self, id: RecoveryId) -> Option<(RecoveryInfo, &str)> {
        let scope = &self.login.as_ref()?.scope;
        Some((
            self.authoring.recovery_info(scope, id)?,
            self.authoring.recovery_text(scope, id)?,
        ))
    }

    pub fn restore_recovery(
        &mut self,
        target: &str,
        id: RecoveryId,
    ) -> Result<RecoveryTarget, RecoveryError> {
        if self.writable_editor(target).is_none() {
            return Err(RecoveryError::CannotRestore);
        }
        let login = self.login.as_ref().ok_or(RecoveryError::Stale)?;
        let core = login.session.borrow();
        let room = core.active_room().ok_or(RecoveryError::Stale)?;
        self.authoring.restore_recovery(&login.scope, id, room)
    }

    pub fn discard_recovery(&mut self, id: RecoveryId) -> bool {
        self.login
            .as_ref()
            .is_some_and(|login| self.authoring.discard_recovery(&login.scope, id))
    }

    /// Pass no text for a disabled preview. IME preedit stays in the frontend.
    pub fn sync_editor(
        &mut self,
        target: &str,
        input: Option<EditorInput<'_>>,
        focused: bool,
        preedit: bool,
    ) -> Result<(), EditError> {
        if self.target() != Some(target) {
            return Err(EditError::InactiveRoom);
        }
        let result = input.map_or(Ok(()), |input| self.capture(input));
        // A disabled preview cannot confirm that a previously rejected capture
        // is safe to merge into again. Only a new committed input can do that.
        if preedit || input.is_some() {
            self.authoring.set_preedit(preedit || result.is_err());
        }
        self.authoring.set_focus(focused || preedit);
        result
    }

    fn capture(&mut self, input: EditorInput<'_>) -> Result<(), EditError> {
        if input.text.len() > DRAFT_BUDGET {
            return Err(EditError::TooLarge);
        }
        let login = self.login.as_ref().ok_or(EditError::InactiveRoom)?;
        let core = login.session.borrow();
        self.authoring
            .set_text_and_selection(input.text, input.selection)?;
        if core.capabilities().is_some() {
            self.authoring
                .set_silent(input.silent && core.supports("silent-send"));
        }
        Ok(())
    }

    /// Submit the displayed editor's committed text. Call only once IME
    /// composition has ended, even if its final change has not been synced.
    /// A refusal before handoff preserves the selection and reply.
    pub fn send(&mut self, target: &str, input: EditorInput<'_>) -> Result<PollTimer, SendError> {
        self.send_at(target, input, None)
    }

    /// The timestamp is for the server scheduler. Failed scheduling must never
    /// fall back to sending the message immediately.
    pub fn send_at(
        &mut self,
        target: &str,
        input: EditorInput<'_>,
        send_at: Option<i64>,
    ) -> Result<PollTimer, SendError> {
        if !self.can_send(target) {
            return Err(SendError::NotWritable);
        }
        self.capture(input).map_err(|error| match error {
            EditError::TooLarge => SendError::RecoveryBudget,
            _ => SendError::EmptyIdentifier,
        })?;
        let login = self.login.as_mut().expect("validated target");
        let mut session = login.session.borrow_mut();
        if send_at.is_some() && !session.can_schedule() {
            return Err(SendError::Rejected(SendRejectReason::Forbidden));
        }
        let author = &mut self.authoring;
        author.set_writable(true);
        author.set_preedit(false);
        let reservation = login.driver.try_reserve_send().ok_or(SendError::Capacity)?;
        let reply = author.draft().reply.clone();
        let request = author.reserve_send(send_at.is_some())?;
        let id = request.id;
        let started = match session.send_at(request, send_at) {
            Ok(started) => started,
            Err(rejected) => {
                author.undo_send(id, input.selection, reply);
                return Err(SendError::Rejected(rejected.reason));
            }
        };
        if let Err(rejected) = login.driver.dispatch_reserved(started.effect, reservation) {
            rejected.settle(&mut session);
            author.undo_send(id, input.selection, reply);
            return Err(SendError::Capacity);
        }
        login.markers.arm(&session);
        drop(session);
        for effect in started.follow_ups {
            if let Some(failed) = login.dispatch_read(effect) {
                return Ok(failed.poll);
            }
        }
        Ok(PollTimer::Keep)
    }
}
