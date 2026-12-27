//! Synthetic setup and inspection for the desktop test harness only.
use super::*;

impl From<SessionRef> for SessionView {
    fn from(session: SessionRef) -> Self {
        Self(session)
    }
}

impl Application {
    pub fn install_test_login(
        &mut self,
        session: SessionRef,
        scope: String,
        driver: NetworkDriver,
        now: Instant,
    ) {
        let mut login = Login::new(session, scope, driver, now);
        NEXT_LOGIN.fetch_max(login.generation.saturating_add(1), Relaxed);
        login.ready = true;
        self.authoring.sign_in(login.scope.clone());
        {
            let core = login.session();
            if let Some(room) = core.active_conversation() {
                self.authoring.switch_conversation(room);
            }
            self.authoring.set_writable(core.writable());
        }
        self.login = Some(login);
    }

    pub fn test_authoring(&mut self) -> &mut Authoring {
        &mut self.authoring
    }

    pub fn test_drafts(&self) -> &Authoring {
        &self.authoring
    }

    pub fn test_pending(&self) -> Option<&PendingLaunch> {
        self.pending.as_ref()
    }

    pub fn test_retiring(&self) -> Option<u64> {
        self.retiring.as_ref().map(NetworkDriver::generation)
    }

    pub fn apply_test_update(
        &mut self,
        generation: u64,
        origin: Option<crate::session::RequestKind>,
        update: crate::session::Update,
        now: Instant,
    ) -> Option<Changes> {
        self.reconcile(generation, origin, update, now)
    }

    pub fn arm_test_read(&mut self) {
        let login = self.login.as_mut().unwrap();
        login.markers.arm(&login.session.borrow());
    }
}

impl Login {
    pub fn test_session(&self) -> SessionRef {
        self.session.clone()
    }

    pub fn test_scope(&self) -> &str {
        &self.scope
    }

    pub fn test_markers(&self) -> &ReadMarkers {
        &self.markers
    }

    pub fn test_poll(&self) -> &PollSchedule {
        &self.poll
    }

    pub fn test_wake(&self) -> Option<PollWake> {
        self.poll_wake
    }

    pub fn test_sidebar(&self) -> &SidebarRefresh {
        &self.sidebar
    }
}
