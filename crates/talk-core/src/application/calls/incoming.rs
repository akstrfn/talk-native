//! Poll the authenticated user's live Talk invitations. Push hints shorten
//! the wait but cannot identify an invitation or authorize answering one.
use super::{Application, Login, Setup};
use crate::{driver::Action, session::Failure};
use std::time::{Duration, Instant};
use talk_api::{Conversation, ErrorCategory, client::calls::Invitation};
use tokio::sync::oneshot;

#[derive(Default)]
pub(crate) struct Inbox {
    active: Option<Invitation>,
    dismissed: u64,
    answering: Option<u64>,
    pending: Option<oneshot::Receiver<Result<Vec<Invitation>, Failure>>>,
    next: Option<Instant>,
    next_room_refresh: Option<Instant>,
    pub(crate) hinted: bool,
}

impl Inbox {
    fn fresh(&self, i: &Invitation, timestamp: i64) -> bool {
        let age = timestamp.saturating_sub(i.timestamp);
        let limit = if self.answering == Some(i.id) {
            120
        } else {
            30
        };
        (-5..limit).contains(&age)
    }

    fn update(&mut self, rows: Vec<Invitation>, timestamp: i64) {
        let next = rows
            .into_iter()
            .filter(|i| i.id > self.dismissed && self.fresh(i, timestamp))
            .max_by_key(|i| (Some(i.id) == self.answering, i.id));
        if self.active.as_ref().is_some_and(|old| {
            !next
                .as_ref()
                .is_some_and(|i| i.id == old.id && i.token == old.token)
        }) {
            self.dismiss();
        }
        self.active = next.filter(|i| i.id > self.dismissed);
    }

    fn interrupt_answer(&mut self, id: u64) {
        if self.answering == Some(id) {
            // Go back to the original ringing deadline. Only an explicit
            // dismissal or an expired invitation advances the watermark.
            self.answering = None;
        }
    }

    fn room_refresh_due(&mut self, now: Instant) -> bool {
        if self.next_room_refresh.is_some_and(|due| now < due) {
            return false;
        }
        // Keep polling the invitation every two seconds, but limit full
        // sidebar requests for one stale snapshot to the idle poll cadence.
        self.next_room_refresh = Some(now + Duration::from_secs(6));
        true
    }

    fn dismiss(&mut self) {
        self.next_room_refresh = None;
        self.answering = None;
        if let Some(i) = self.active.take() {
            self.dismissed = self.dismissed.max(i.id);
        }
    }

    fn received(&mut self, result: Result<Vec<Invitation>, Failure>, now: Instant, timestamp: i64) {
        let delay = match result {
            Ok(rows) => {
                self.update(rows, timestamp);
                if self.active.is_some() { 2 } else { 6 }
            }
            Err(error) => {
                // A failed read does not prove that another device answered.
                // Keep the original deadline and recheck before joining.
                let transient = error.has_status(429)
                    || matches!(&error, Failure::Api(e) if e.retryable)
                    || matches!(error, Failure::Category(ErrorCategory::Timeout));
                if !transient || error.is_auth() || error.is_forbidden() {
                    self.dismiss();
                }
                30
            }
        };
        self.next = Some(now + Duration::from_secs(delay));
    }
}

fn unix_time() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

// A room refresh during our last call can still show this user as joined
// after Leave. Revalidate that snapshot instead of ignoring a new invitation
// until the next periodic refresh, which can outlast the invitation.
fn needs_call_refresh(room: &Conversation) -> bool {
    !room.has_active_call || room.participant_flags & 1 != 0
}

impl Login {
    pub fn incoming_setup(&self, id: u64) -> Option<Setup> {
        let invitation = self.inbox.active.as_ref().filter(|i| i.id == id)?;
        if !self.inbox.fresh(invitation, unix_time()) {
            return None;
        }
        let s = self.session();
        let r = s.rooms().authorized(&invitation.token)?;
        if needs_call_refresh(r)
            || r.call_start_time
                .is_some_and(|start| start > invitation.timestamp + 2)
        {
            return None;
        }
        self.setup_for(r, Some(id))
    }

    fn check_invitations(&mut self, now: Instant, timestamp: i64) {
        let inbox = &mut self.inbox;
        if let Some(rx) = &mut inbox.pending {
            match rx.try_recv() {
                Ok(result) => inbox.received(result, now, timestamp),
                Err(oneshot::error::TryRecvError::Empty) => return,
                Err(oneshot::error::TryRecvError::Closed) => inbox.received(
                    Err(Failure::Category(ErrorCategory::Cancelled)),
                    now,
                    timestamp,
                ),
            }
            inbox.pending = None;
            if let Some(i) = &inbox.active
                && self
                    .session
                    .borrow()
                    .room(&i.token)
                    .is_none_or(needs_call_refresh)
                && inbox.room_refresh_due(now)
            {
                self.refresh_rooms(now);
            }
            return;
        }
        if !inbox.hinted && inbox.next.is_some_and(|due| now < due) {
            return;
        }
        inbox.hinted = false;
        let Some(client) = self.driver.client() else {
            return;
        };
        let (tx, rx) = oneshot::channel();
        if self
            .driver
            .action(
                None,
                Action::Notification,
                async move {
                    tokio::time::timeout(Duration::from_secs(5), client.call_invitations())
                        .await
                        .map_err(|_| Failure::Category(ErrorCategory::Timeout))?
                        .map_err(Into::into)
                },
                move |result| {
                    let _ = tx.send(result);
                },
            )
            .is_ok()
        {
            inbox.pending = Some(rx);
        }
    }
}

impl Application {
    pub fn incoming_call(&mut self, now: Instant) -> Option<u64> {
        let timestamp = unix_time();
        let login = self.login.as_mut()?;
        if !login.ready
            || login.call.is_some()
            || login
                .session()
                .capabilities()
                .and_then(super::call_mode)
                .is_none()
        {
            return None;
        }
        login.check_invitations(now, timestamp);
        let i = login.inbox.active.as_ref()?;
        if !login.inbox.fresh(i, timestamp) {
            login.inbox.dismiss();
            return None;
        }
        let id = i.id;
        login.incoming_setup(id).map(|_| id)
    }

    pub fn answer_invitation(&mut self, id: u64) -> Option<Setup> {
        let login = self.login.as_mut()?;
        let setup = login.incoming_setup(id)?;
        login.inbox.answering = Some(id);
        login.inbox.hinted = true;
        Some(setup)
    }

    /// Device setup was interrupted before the user joined or declined.
    pub fn interrupt_answer(&mut self, id: u64) {
        if let Some(login) = self.login.as_mut() {
            login.inbox.interrupt_answer(id);
        }
    }

    pub fn dismiss_invitation(
        &mut self,
        id: u64,
        decline: bool,
        failed: impl FnOnce() + 'static,
    ) -> bool {
        let Some(login) = self
            .login
            .as_mut()
            .filter(|l| l.inbox.active.as_ref().is_some_and(|i| i.id == id))
        else {
            return false;
        };
        login.inbox.dismiss();
        if !decline {
            return true;
        }
        let Some(client) = login.driver.client() else {
            return false;
        };
        login
            .driver
            .action(
                None,
                Action::Notification,
                async move { client.dismiss_call_invitation(id).await.map_err(Into::into) },
                move |result| {
                    if result.is_err() {
                        failed();
                    }
                },
            )
            .is_ok()
    }
}

#[test]
fn new_invitation_refreshes_a_stale_joined_room_before_ringing() {
    let mut room = Conversation::default();
    room.has_active_call = true;
    room.participant_flags = 7;
    assert!(needs_call_refresh(&room));
    room.participant_flags = 1;
    assert!(needs_call_refresh(&room));
    room.participant_flags = 0;
    assert!(!needs_call_refresh(&room));
    room.has_active_call = false;
    assert!(needs_call_refresh(&room));
}

#[test]
fn interrupted_setup_keeps_the_invitation_until_its_original_deadline() {
    let mut inbox = Inbox::default();
    let now = Instant::now();
    let invite = |id| Invitation {
        id,
        token: "room".into(),
        timestamp: 100,
    };
    inbox.update(vec![invite(1)], 101);
    assert!(inbox.room_refresh_due(now));
    inbox.answering = Some(1);
    inbox.interrupt_answer(2);
    assert_eq!(inbox.answering, Some(1));
    inbox.interrupt_answer(1);
    inbox.update(vec![invite(1)], 103);
    assert_eq!(inbox.active.as_ref().unwrap().id, 1);
    assert!(!inbox.room_refresh_due(now + Duration::from_secs(2)));
    assert!(inbox.room_refresh_due(now + Duration::from_secs(6)));
    // A different invitation gets an immediate check, even for the same room.
    inbox.update(vec![invite(2)], 108);
    assert!(inbox.room_refresh_due(now + Duration::from_secs(7)));
    inbox.answering = Some(2);
    inbox.interrupt_answer(2);
    inbox.update(vec![invite(2)], 130);
    assert!(inbox.active.is_none());
}

#[test]
fn invitation_timeout_preserves_the_original_deadline_but_denial_dismisses() {
    let mut inbox = Inbox::default();
    let now = Instant::now();
    let invite = || Invitation {
        id: 8,
        token: "room".into(),
        timestamp: 100,
    };
    inbox.received(Ok(vec![invite()]), now, 101);
    inbox.received(Err(Failure::Category(ErrorCategory::Timeout)), now, 103);
    assert_eq!(inbox.next, Some(now + Duration::from_secs(30)));
    let current = inbox.active.as_ref().unwrap();
    assert!(inbox.fresh(current, 129));
    assert!(!inbox.fresh(current, 130));
    inbox.received(Err(Failure::Http(403)), now, 105);
    inbox.received(Ok(vec![invite()]), now, 106);
    assert!(inbox.active.is_none());
}

#[test]
fn invitations_expire_and_do_not_replay_after_dismissal() {
    let mut inbox = Inbox::default();
    let invite = |id, timestamp| Invitation {
        id,
        timestamp,
        token: "room".into(),
    };
    inbox.update(vec![invite(1, 70), invite(2, 106)], 100);
    assert!(inbox.active.is_none());
    inbox.update(vec![invite(3, 95)], 100);
    assert_eq!(inbox.active.as_ref().unwrap().id, 3);
    inbox.dismiss();
    inbox.update(vec![invite(3, 95)], 101);
    assert!(inbox.active.is_none());
    inbox.update(vec![invite(4, 101)], 102);
    assert!(inbox.active.is_some());
    inbox.answering = Some(4);
    inbox.update(vec![invite(4, 101)], 144);
    assert!(inbox.active.is_some());
    inbox.update(vec![], 146);
    assert!(inbox.active.is_none());
    inbox.update(vec![invite(4, 101)], 147);
    assert!(inbox.active.is_none());
    inbox.update(vec![invite(5, 148)], 149);
    assert_eq!(inbox.active.as_ref().unwrap().id, 5);
}
