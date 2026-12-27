//! Shared coordinator state types and pure identity helpers.

use std::collections::{BTreeSet, VecDeque};
use std::rc::Rc;

use talk_api::{AccountSession, Message};

use talk_core::session::Session;

use crate::models::{self, Models};
use crate::profile::{
    DesktopProfile, SavedAccount as ProfileAccount, is_safe_account_server,
    normalized_account_server,
};

/// Maximum remembered viewport offsets for inactive rooms within one login.
pub(crate) const MAX_UI_OFFSETS: usize = 64;

pub(super) use talk_core::application::{Login, PendingLaunch, encode_scope};

#[derive(Default)]
pub(super) struct View {
    pub models: Option<Rc<Models>>,
    pub pictures: super::pictures::Pictures,
    // Oldest saved position first. The list is bounded by MAX_UI_OFFSETS.
    positions: VecDeque<(String, crate::viewport::Anchor)>,
}

impl View {
    pub fn models(&self) -> Rc<Models> {
        self.models.as_ref().expect("attached login").clone()
    }

    pub(super) fn forget(&mut self, room: &str) {
        self.positions.retain(|(token, _)| token != room);
    }

    pub(super) fn position(&self, room: &str) -> Option<&crate::viewport::Anchor> {
        self.positions
            .iter()
            .find(|(token, _)| token == room)
            .map(|(_, anchor)| anchor)
    }

    pub(super) fn remember(
        &mut self,
        core: &Session,
        room: &str,
        position: crate::viewport::SavedPosition,
    ) {
        self.forget(room);
        if let crate::viewport::SavedPosition::Message(anchor) = position
            // An already visible deletion placeholder is a valid scroll position.
            && core.timeline().get(&anchor.id).is_some()
        {
            if self.positions.len() >= MAX_UI_OFFSETS {
                self.positions.pop_front();
            }
            self.positions.push_back((room.into(), anchor));
        }
    }

    pub(super) fn target(&self, core: &talk_core::session::Session) -> crate::viewport::Target {
        use crate::viewport::Target;
        core.active_room()
            .and_then(|room| self.position(room))
            .and_then(|a| {
                core.timeline()
                    .row_index(&a.id)
                    .map(|row| Target::message(a.id.clone(), row, a.offset))
            })
            .unwrap_or(Target::Bottom)
    }
}

/// Coordinator-owned state, shared only by the event-thread callbacks.
#[derive(Default)]
pub(crate) struct State {
    pub app: talk_core::Application,
    pub(super) view: View,
    pub closing: bool,
    pub finish_done: Option<Box<dyn FnOnce()>>,
    pub(super) panel: Option<super::commands::Panel>,
    pub restore_selection: bool,
    pub ui_draft_oversized: bool,
    pub deferred_composer: bool,
    pub force_composer_clear: bool,
}

impl State {
    pub(super) fn clear_view(&mut self) {
        self.panel = None;
        self.restore_selection = false;
        self.ui_draft_oversized = false;
        self.deferred_composer = false;
        self.force_composer_clear = false;
        self.view.positions.clear();
        self.view.pictures = Default::default();
    }

    pub(super) fn current(&self, generation: u64) -> bool {
        self.app.current(generation)
    }
}

pub(crate) fn account_identity(account: &ProfileAccount) -> &str {
    if account.user_id.is_empty() {
        account.login_name.as_str()
    } else {
        account.user_id.as_str()
    }
}

pub(crate) fn scope_for_account(account: &ProfileAccount) -> String {
    encode_scope(
        &account.id,
        normalized_account_server(&account.server_url),
        account_identity(account),
    )
}

pub(crate) fn account_scopes(profile: &DesktopProfile) -> BTreeSet<String> {
    profile.accounts.iter().map(scope_for_account).collect()
}

/// Verifies the committed session belongs to the selected saved account and
/// uses a safe installation. Anything uncertain fails closed.
pub(crate) fn matching_account<'a>(
    profile: &'a DesktopProfile,
    session: &AccountSession,
) -> Option<&'a ProfileAccount> {
    let active = profile.active_account_id(true);
    if active.is_empty() {
        return None;
    }
    let account = profile.accounts.iter().find(|entry| entry.id == active)?;
    if account.id.is_empty()
        || !is_safe_account_server(&account.server_url)
        || account.login_name.is_empty()
        || account_identity(account).is_empty()
    {
        return None;
    }
    if session.server_url() != account.server_url
        || session.login_name() != account.login_name
        || session.user_id() != account_identity(account)
    {
        return None;
    }
    Some(account)
}

pub(crate) fn account_label(session: &AccountSession) -> String {
    if session.display_name().is_empty() {
        session.login_name().to_owned()
    } else {
        session.display_name().to_owned()
    }
}

pub(crate) fn prepare_launch(
    profile: &DesktopProfile,
    session: Option<AccountSession>,
) -> Option<PendingLaunch> {
    let session = session?;
    let account = matching_account(profile, &session)?;
    Some(PendingLaunch {
        profile_id: account.id.clone(),
        account: session,
    })
}

/// Safe static reply label for the given live message.
pub(crate) fn reply_label(message: &Message) -> String {
    let preview =
        talk_core::timeline::file_summary(message.file_only_count()).unwrap_or(&message.text);
    format!(
        "Replying to {}: {}",
        message.author_display_name,
        models::text::preview(preview)
    )
}
