//! Reconcile accepted changes before the host publishes rows or touches timers.
use super::PollWakeKind;
use super::{Application, sync_authoring};
use crate::composer::{RecoveryError, RecoveryKind, RecoveryTarget, SwitchOutcome};
use crate::driver::{DriverEvent, Refusal};
use crate::session::{Completion, Failure, RequestKind, SendOutcome, Update};
use crate::sync::{AlertMode, Alerts, MarkerKind, PollAction, PollSchedule};
use std::time::Instant;

// Track through receipt on the owner thread, including a result queued by
// the host after its network slot has already been released.
#[derive(PartialEq, Eq)]
pub(super) enum Settings {
    Idle,
    Loading,
    Invalidated,
    Saving,
}

pub enum Notice {
    Scheduled,
    Unconfirmed,
    UnsentSaved,
    Saved,
    Lost,
    LoadFailed,
    MarkerFailed,
    SettingFailed,
}

#[derive(Default)]
pub enum AccountChange {
    #[default]
    None,
    Drained,
    /// Socket hints never require a projection or an editor change.
    Timers {
        push: super::TimerAction<u64>,
    },
    /// Retire the driver outside the application borrow. It can drain synchronously.
    Disconnected {
        rejected: bool,
        previous: Box<(super::DetachedLogin, crate::composer::SessionOutcome)>,
    },
}

#[derive(Default)]
pub struct Changes {
    pub account: AccountChange,
    pub update: Update,
    pub capabilities_changed: bool,
    pub flush_tail: bool,
    pub composer_changed: bool,
    pub active_changed: bool,
    /// Confirmed progress in the active room. Leave the opening position intact.
    pub read_through: Option<String>,
    pub restore_selection: bool,
    pub present_recovery: bool,
    pub switch: Option<SwitchOutcome>,
    pub notices: Vec<Notice>,
    pub alerts: Vec<(String, String)>,
    pub snippets_changed: bool,
    pub poll: super::PollTimer,
    pub sidebar: super::TimerAction<u64>,
    pub open: Option<super::RoomToOpen>,
}

impl Application {
    /// The host forwards completions on the owner thread. Capture committed
    /// edits first unless [`DriverEvent::preserves_editor`] returns true.
    pub fn receive(
        &mut self,
        event: DriverEvent,
        mode: AlertMode,
        now: Instant,
    ) -> Option<Changes> {
        let generation = event.generation();
        let mut changes = Changes::default();
        let login = self.login.as_mut().filter(|l| l.generation == generation);
        match event {
            DriverEvent::AuthenticationLost { .. } => {
                login?;
                return self.disconnected(true);
            }
            DriverEvent::Drained { .. } => {
                if !self.drained(generation) {
                    return None;
                }
                changes.account = AccountChange::Drained;
            }
            DriverEvent::Ready { result, .. } => {
                let login = login?;
                if let Err(failure) = result {
                    return self.disconnected(failure.is_auth());
                }
                if login.ready {
                    return None;
                }
                login.ready = true;
                changes.sidebar = login.sidebar_timer(now);
                changes.request_capabilities(login);
                changes.refresh_rooms(login, now);
            }
            DriverEvent::Capabilities { result, .. } => {
                let login = login?;
                if result.as_ref().is_err_and(Failure::is_auth) {
                    return self.disconnected(true);
                }
                if login.settings == Settings::Saving {
                    return None;
                }
                if std::mem::replace(&mut login.settings, Settings::Idle) == Settings::Invalidated {
                    // A send was denied after this read began. Only a fresh
                    // response can re-enable writes, even if this one succeeded.
                    changes.request_capabilities(login);
                    return Some(changes);
                }
                if result.is_err() {
                    load_failed(&mut changes.notices);
                }
                changes.set_capabilities(login, &mut self.authoring, result.ok());
                login.start_push();
            }
            DriverEvent::Push { status, .. } => {
                let (poll, push) = login?.push_update(status, now)?;
                changes.poll = poll;
                changes.account = AccountChange::Timers { push };
            }
            DriverEvent::Setting { result, .. } => {
                let login = login?;
                if result.as_ref().is_err_and(Failure::is_auth) {
                    return self.disconnected(true);
                }
                if login.settings != Settings::Saving {
                    return None;
                }
                login.settings = Settings::Idle;
                if result.is_err() {
                    changes.notices.push(Notice::SettingFailed);
                }
                changes.capabilities_changed = true;
                changes.request_capabilities(login);
            }
            DriverEvent::ReadMarker { handle, result } => {
                let login = login?;
                if result.as_ref().is_err_and(Failure::is_auth) {
                    return self.disconnected(true);
                }
                if !login.finish_marker(&handle, result.is_ok(), now) {
                    return None;
                }
                let manual = handle.kind() != MarkerKind::AutoRead;
                if let Ok(receipt) = result {
                    let refresh = manual || login.session().needs_unread_refresh(&handle.room);
                    if handle.kind() != MarkerKind::ManualUnread {
                        let mut core = login.session.borrow_mut();
                        changes.update.rooms = core.confirm_read(
                            &handle.room,
                            &handle.message_id,
                            receipt.last_common_read_message_id.as_deref(),
                        );
                        if core.active_room() == Some(&handle.room) {
                            changes.read_through = Some(handle.message_id);
                        }
                    }
                    if refresh {
                        // Let the server count messages that arrived during the POST.
                        changes.refresh_rooms(login, now);
                    }
                } else if manual {
                    changes.notices.push(Notice::MarkerFailed);
                }
            }
            DriverEvent::Preloaded { target, result, .. } => {
                let login = login?;
                if result.as_ref().is_err_and(Failure::is_auth) {
                    return self.disconnected(true);
                }
                let update = login.session.borrow_mut().finish_preload(target, result)?;
                return self.reconcile(generation, None, update, now);
            }
            DriverEvent::Delivery(delivery) => {
                let login = login?;
                let origin = delivery.handle().kind;
                let mut core = login.session.borrow_mut();
                let active_policy = |core: &crate::session::Session| {
                    core.active_room()
                        .and_then(|token| core.rooms().revision(token))
                };
                let policy = (origin == RequestKind::Rooms).then(|| active_policy(&core));
                let excluded = core.timeline().excluded_edits();
                let mut alerts = Alerts::candidates(&core, &delivery, mode);
                let Completion::Applied(update) = delivery.apply(&mut core) else {
                    return None;
                };
                if let Some(previous) = policy
                    && previous != active_policy(&core)
                    && let Some(token) = core.active_room()
                {
                    login.driver.cancel_transfer(token);
                }
                login.alerts.filter(&core, &mut alerts, mode);
                let snippets_changed = core.timeline().excluded_edits() != excluded;
                drop(core);
                changes = self.reconcile(generation, Some(origin), update, now)?;
                changes.alerts = alerts;
                changes.snippets_changed = snippets_changed;
            }
        }
        // Capabilities and first history can complete in either order.
        if let Some(login) = self.login.as_mut().filter(|l| l.preload_pending) {
            let core = login.session.borrow();
            if core.ready_conversation().is_some() && core.capabilities().is_some() {
                login.preload_pending = false;
                for target in core.preload_targets() {
                    let _ = login.driver.preload(target);
                }
            }
        }
        Some(changes)
    }

    pub fn saving(&self) -> bool {
        self.login
            .as_ref()
            .is_some_and(|l| l.settings == Settings::Saving)
    }

    /// Suspend permission-dependent actions until fresh capabilities arrive.
    pub fn save_setting(&mut self, key: &'static str, value: String) -> Result<Changes, Refusal> {
        let login = self.login.as_mut().ok_or(Refusal::NotReady)?;
        let allowed = login.session.borrow().capabilities().is_some_and(|caps| {
            let chat = &caps.chat;
            match key {
                "read_status_privacy" => chat.has_read_privacy,
                "typing_privacy" => chat.has_typing_privacy,
                "attachment_folder" => {
                    chat.attachments_allowed && !chat.attachments_folder.is_empty()
                }
                _ => false,
            }
        });
        if !allowed {
            return Err(Refusal::StaleHandle);
        }
        login.driver.save_setting(key, value)?;
        login.settings = Settings::Saving;
        let mut changes = Changes::default();
        changes.set_capabilities(login, &mut self.authoring, None);
        Ok(changes)
    }

    pub fn refresh(&mut self, now: Instant) -> Option<Changes> {
        let login = self
            .login
            .as_mut()
            .filter(|l| l.settings != Settings::Saving)?;
        let mut changes = Changes::default();
        changes.request_capabilities(login);
        changes.set_capabilities(login, &mut self.authoring, None);
        changes.refresh_rooms(login, now);
        if let Some(failed) = login.refresh_history() {
            load_failed(&mut changes.notices);
            changes.poll = failed.poll;
        }
        Some(changes)
    }

    fn disconnected(&mut self, rejected: bool) -> Option<Changes> {
        let (login, outcome) = self.disconnect(rejected);
        Some(Changes {
            account: AccountChange::Disconnected {
                rejected,
                previous: Box::new((login?, outcome)),
            },
            ..Changes::default()
        })
    }

    pub(crate) fn reconcile(
        &mut self,
        generation: u64,
        origin: Option<RequestKind>,
        update: Update,
        now: Instant,
    ) -> Option<Changes> {
        if !self.current(generation) {
            return None;
        }
        if update.account_rejected || update.error.as_ref().is_some_and(Failure::is_auth) {
            return self.disconnected(true);
        }
        let mut changes = Changes {
            update,
            flush_tail: matches!(origin, Some(RequestKind::History | RequestKind::Poll)),
            ..Changes::default()
        };
        let update = &mut changes.update;
        let login = self.login.as_mut()?;
        let authoring = &mut self.authoring;
        let mut core = login.session.borrow_mut();
        let active_after = core.active_room();
        changes.active_changed = authoring.room() != active_after;
        let scope = login.scope.as_str();
        let had_recovery = authoring.recovery_count(scope);
        if let Some(error) = &update.error {
            let throttled = error.has_status(429);
            if origin == Some(RequestKind::Rooms) && throttled {
                login.sidebar.throttle(now);
                changes.sidebar = login.sidebar_timer(now);
            }
            if matches!(origin, Some(RequestKind::History) | Some(RequestKind::Poll)) && throttled {
                login.poll.throttle();
            }
            if origin != Some(RequestKind::Send)
                && (!matches!(origin, Some(RequestKind::Poll)) || !core.fresh_loaded())
            {
                load_failed(&mut changes.notices);
            }
            if origin == Some(RequestKind::Send)
                && error.is_forbidden()
                && update.lost_rooms.is_empty()
            {
                changes.capabilities_changed = true;
            }
        } else if matches!(origin, Some(RequestKind::History) | Some(RequestKind::Poll)) {
            login.poll.clear_throttle();
        }
        // A new login has no previous room list. Only a full list can
        // establish that an inactive draft from that login has lost access.
        let mut revoked = update.lost_rooms.clone();
        if update.full_room_list {
            for room in authoring.inaccessible_drafts(&core) {
                if !revoked.iter().any(|r| r == room) {
                    revoked.push(room.into());
                }
            }
        }
        if changes.active_changed {
            authoring.set_writable(false);
            if let Some(old) = authoring.room()
                && (active_after.is_none() || !core.accessible(old))
                && !revoked.iter().any(|r| r == old)
            {
                revoked.push(old.into());
            }
        }
        // Scrub unauthorized quoted replies before evacuating or settling
        // revoked-room text; no quote labels survive access loss.
        if (changes.active_changed || update.full_room_list || !revoked.is_empty())
            && authoring.scrub_account_replies(scope, |room| core.accessible(room))
        {
            changes.composer_changed = true;
        }
        // Settle while the outgoing active room is still current in
        // Authoring so same-room failed sends merge above newer text
        // without ever touching a destination room's composer.
        for settlement in &update.settled_sends {
            match settlement.outcome {
                SendOutcome::Scheduled | SendOutcome::Succeeded => {
                    if authoring.send_succeeded(settlement.id)
                        && settlement.outcome == SendOutcome::Scheduled
                    {
                        changes.notices.push(Notice::Scheduled);
                    }
                }
                SendOutcome::Failed => match authoring.recover_failed_send(settlement.id, &revoked)
                {
                    Ok(RecoveryTarget::Active) => {
                        changes.restore_selection = true;
                        changes.composer_changed = true;
                        changes.notices.push(Notice::Unconfirmed);
                    }
                    Ok(RecoveryTarget::Inactive) => changes.notices.push(Notice::Unconfirmed),
                    Ok(RecoveryTarget::Recovery(_)) => changes.notices.push(Notice::UnsentSaved),
                    Err(RecoveryError::TooLarge(_)) => changes.notices.push(Notice::Lost),
                    Err(_) => {}
                },
            }
        }
        for token in &revoked {
            let eviction = authoring.evacuate_room(scope, token, RecoveryKind::Draft);
            if eviction.recovered > 0 {
                changes.notices.push(Notice::Saved);
            }
            if eviction.lost > 0 {
                changes.notices.push(Notice::Lost);
            }
            if eviction.recovered > 0 && active_after.is_none() {
                changes.present_recovery = true;
            }
        }
        if changes.active_changed {
            login.target = super::editor::binding(scope, &core);
            let outcome = authoring.switch_bound(core.active_conversation(), true);
            changes.switch = Some(outcome);
            if authoring.recovery_count(scope) > had_recovery {
                changes.present_recovery = true;
            }
            changes.restore_selection = false;
        }

        if let Some(reply) = &authoring.draft().reply {
            changes.composer_changed |= update.changed.contains(&reply.message_id);
        }
        if update.full_room_list || !revoked.is_empty() || changes.active_changed {
            login.markers.sync(&core);
        }
        if origin == Some(RequestKind::Rooms) && update.error.is_none() {
            login.needs_auto_select = core.active_room().is_none();
            changes.open = if let Some(token) = login.created.take_if(|t| core.accessible(t)) {
                Some(super::RoomToOpen {
                    token,
                    explicit: true,
                })
            } else {
                login.auto_selection(&core).map(|token| super::RoomToOpen {
                    token,
                    explicit: false,
                })
            };
        }
        let regular_running = login.poll_wake.is_some_and(|wake| {
            wake.kind == PollWakeKind::Poll && Some(wake.selection) == core.selection()
        });
        let action = PollSchedule::after_update(
            &core,
            origin,
            update,
            changes.active_changed,
            regular_running,
        );

        if changes.capabilities_changed {
            login.markers.cancel_timer();
            // A denied send is a real permission invalidation, even if a
            // voluntary settings refresh is already in flight.
            if let Some(call) = &mut login.call {
                call.refresh_permissions(None, false);
            }
            login.clear_permissions(&mut core);
        }
        changes.composer_changed |= sync_authoring(authoring, &core);
        for token in &update.lost_rooms {
            login.driver.cancel_room(token);
        }
        drop(core);
        changes.poll = match action {
            PollAction::Keep => super::PollTimer::Keep,
            PollAction::Stop => {
                login.poll_wake = None;
                super::PollTimer::Stop
            }
            PollAction::Retry => login.schedule_poll(PollWakeKind::Retry),
            PollAction::Schedule => login.schedule_poll(PollWakeKind::Poll),
        };
        // A refused follow-up history request replaces the regular timer.
        for effect in update.effects.drain(..) {
            if let Some(failed) = login.dispatch_read(effect) {
                load_failed(&mut changes.notices);
                if failed.request.kind == RequestKind::History {
                    changes.poll = failed.poll;
                }
            }
        }
        if changes.capabilities_changed {
            if login.settings == Settings::Loading {
                login.settings = Settings::Invalidated;
            }
            changes.request_capabilities(login);
        }
        if origin == Some(RequestKind::Rooms) && login.sidebar.completed(now) {
            changes.refresh_rooms(login, now);
        }
        Some(changes)
    }
}

// Background errors must never replace a send or recovery notice.
fn load_failed(notices: &mut Vec<Notice>) {
    if notices.is_empty() {
        notices.push(Notice::LoadFailed);
    }
}

impl super::Login {
    fn clear_permissions(&self, core: &mut crate::session::Session) {
        if let Some(token) = core.active_room() {
            self.driver.cancel_transfer(token);
        }
        core.clear_capabilities();
    }
}

impl Changes {
    fn set_capabilities(
        &mut self,
        login: &mut super::Login,
        authoring: &mut crate::composer::Authoring,
        caps: Option<Box<talk_api::Capabilities>>,
    ) {
        login.markers.cancel_timer();
        let mut core = login.session.borrow_mut();
        let refreshing = caps.is_none() && login.settings_pending();
        if let Some(call) = &mut login.call {
            call.refresh_permissions(core.capabilities(), refreshing);
        }
        match caps {
            Some(caps) => core.set_capabilities(caps),
            None => login.clear_permissions(&mut core),
        }
        sync_authoring(authoring, &core);
        self.capabilities_changed = true;
        self.restore_selection = true;
    }

    fn request_capabilities(&mut self, login: &mut super::Login) {
        if login.settings == Settings::Idle {
            match login.driver.fetch_capabilities() {
                Ok(()) => login.settings = Settings::Loading,
                Err(_) => load_failed(&mut self.notices),
            }
        }
    }

    // A refused room refresh has already released its request. It cannot
    // change the room list, so it only contributes a notice to this turn.
    fn refresh_rooms(&mut self, login: &mut super::Login, now: Instant) {
        if login.refresh_rooms(now).is_some() {
            load_failed(&mut self.notices);
        }
    }
}
