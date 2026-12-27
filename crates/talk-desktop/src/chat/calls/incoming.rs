use super::*;
#[cfg(not(target_os = "android"))]
use crate::generated::desktop::IncomingCall;
use crate::{Preferences, models::text};
#[cfg(not(target_os = "android"))]
use slint::CloseRequestResponse;

pub(super) struct Alert {
    id: u64,
    #[cfg(not(target_os = "android"))]
    window: IncomingCall,
    #[cfg(target_os = "android")]
    window: slint::Weak<Desktop>,
    sound: Ring,
}

// A completed or failed ringtone stays silent until the user explicitly
// enables sound again. The invitation timer runs every half second.
enum Ring {
    Muted,
    Playing(Monitor),
    Finished,
}

impl Ring {
    fn refresh(&mut self, inner: &Inner, enabled: bool, start: impl FnOnce() -> Monitor) {
        if !enabled {
            *self = Self::Muted;
            return;
        }
        match self {
            Self::Muted => {
                inner.stop_audio();
                *self = Self::Playing(start());
            }
            Self::Playing(rx) => {
                // A normal end closes the channel without a final reading.
                // An error publishes Failed and may close before this tick.
                let closed = rx.has_changed().is_err();
                let failed = matches!(*rx.borrow(), Reading::Failed);
                if failed || closed {
                    *self = Self::Finished;
                    if failed {
                        crate::logging::event("incoming ringtone failed");
                        inner.notice.show("Could not play the incoming call sound.");
                    }
                }
            }
            Self::Finished => {}
        }
    }
}

impl Drop for Alert {
    fn drop(&mut self) {
        #[cfg(not(target_os = "android"))]
        let _ = self.window.hide();
        #[cfg(target_os = "android")]
        if let Some(ui) = self.window.upgrade() {
            crate::android::incoming(false);
            ui.set_incoming_caller(Default::default());
            ui.set_incoming_initials(Default::default());
            ui.invoke_focus_routing();
        }
    }
}

impl Inner {
    pub(in crate::chat) fn ringing(&self) -> bool {
        self.call
            .alert
            .borrow()
            .as_ref()
            .is_some_and(|alert| matches!(alert.sound, Ring::Playing(_)))
    }

    pub(in crate::chat) fn listen_for_calls(&self) {
        let weak = self.me.clone();
        self.call.listener.start(
            slint::TimerMode::Repeated,
            Duration::from_millis(500),
            move || {
                if let Some(inner) = weak.upgrade() {
                    inner.refresh_invitation();
                }
            },
        );
    }

    pub(in crate::chat) fn stop_listening(&self) {
        self.call.listener.stop();
        self.call.alert.take();
        self.call.hangup.take();
        self.call.joined.set(false);
    }

    fn refresh_invitation(&self) {
        let Some(ui) = self.ui.upgrade() else { return };
        let id = self.state.borrow_mut().app.incoming_call(self.now());
        let view = ui.get_call_view();
        if self.call.setup.borrow().is_some() {
            if !view.live
                && self
                    .call
                    .setup
                    .borrow()
                    .as_ref()
                    .is_some_and(|s| s.invitation.is_some() && s.invitation != id)
            {
                self.close_call();
                self.notice.show("The call invitation is no longer active.");
            }
            return;
        }
        let preferences = ui.global::<Preferences>();
        let Some(id) = id else {
            self.call.alert.take();
            return;
        };
        let state = self.state.borrow();
        let Some(login) = state.app.login() else {
            return;
        };
        let Some(setup) = login.incoming_setup(id) else {
            return;
        };
        let generation = login.generation;
        let reveal = preferences.get_previews()
            && login
                .session()
                .room(&setup.token)
                .is_some_and(|r| !r.is_sensitive);
        drop(state);
        let caller = if reveal && !setup.title.is_empty() {
            setup.title.as_str()
        } else {
            "Talk Native"
        };
        let initials = if reveal {
            text::initials(caller).into()
        } else {
            Default::default()
        };
        #[cfg(not(target_os = "android"))]
        let update = |window: &IncomingCall| {
            window.set_caller(caller.into());
            window.set_initials(initials);
        };
        #[cfg(target_os = "android")]
        let update = |_: &slint::Weak<Desktop>| {
            ui.set_incoming_caller(caller.into());
            ui.set_incoming_initials(initials);
        };
        let sound_enabled = preferences.get_call_sound();
        let ring = || {
            preview::check(
                &self.runtime,
                self.call.capture.speaker.clone(),
                self.call.last.borrow().routes.speaker.clone(),
                media::ring::incoming,
            )
        };
        if let Some(alert) = self.call.alert.borrow_mut().as_mut()
            && alert.id == id
        {
            update(&alert.window);
            alert.sound.refresh(self, sound_enabled, ring);
            return;
        }
        self.call.alert.take();
        self.call.hangup.take();
        let weak = self.me.clone();
        let respond = move |answer: bool| {
            if let Some(inner) = weak.upgrade() {
                inner.respond(generation, id, answer, !answer);
            }
        };
        #[cfg(not(target_os = "android"))]
        let window = {
            let Ok(window) = IncomingCall::new() else {
                return;
            };
            update(&window);
            window.on_respond(respond);
            let weak = self.me.clone();
            window.window().on_close_requested(move || {
                if let Some(inner) = weak.upgrade() {
                    inner.respond(generation, id, false, false);
                }
                CloseRequestResponse::HideWindow
            });
            if window.show().is_err() {
                return;
            }
            window
        };
        #[cfg(target_os = "android")]
        let window = {
            // The incoming card covers voice controls even when muted.
            if !sound_enabled {
                self.stop_audio();
            }
            let window = ui.as_weak();
            if preferences.get_notifications() {
                crate::android::incoming(true);
            }
            crate::android::hide_keyboard();
            ui.on_respond_incoming(respond);
            update(&window);
            window
        };
        let mut sound = Ring::Muted;
        sound.refresh(self, sound_enabled, ring);
        self.call.alert.replace(Some(Alert { id, window, sound }));
    }

    #[cfg(all(test, not(target_os = "android")))]
    pub(in crate::chat) fn test_answer_expired(&self, generation: u64) {
        self.test_ringtone();
        // The alert is still visible between ticks, but core no longer
        // has a live invitation. No real device or sound is involved.
        self.call.alert.replace(Some(Alert {
            id: 1,
            window: IncomingCall::new().unwrap(),
            sound: Ring::Muted,
        }));
        self.respond(generation, 1, true, false);
        assert!(self.call.alert.borrow().is_none());
        assert!(self.call.setup.borrow().is_none());
    }

    #[cfg(all(test, not(target_os = "android")))]
    fn test_ringtone(&self) {
        use tokio::sync::{oneshot, watch};
        let mut sound = Ring::Muted;
        let (stop, mut stopped) = oneshot::channel();
        self.state
            .borrow_mut()
            .panel
            .insert(Default::default())
            .stop_audio = Some(stop);
        let (tx, rx) = watch::channel(Reading::Starting);
        sound.refresh(self, true, || {
            stopped.try_recv().unwrap();
            rx
        });
        self.close_panel();
        sound.refresh(self, true, || panic!());
        sound.refresh(self, false, || panic!());
        assert!(tx.is_closed());
        let (tx, rx) = watch::channel(Reading::Starting);
        sound.refresh(self, true, || rx);
        tx.send_replace(Reading::Failed);
        drop(tx);
        sound.refresh(self, true, || panic!());
        assert!(matches!(sound, Ring::Finished));
        assert_eq!(
            self.ui.upgrade().unwrap().get_notice(),
            "Could not play the incoming call sound."
        );
        sound.refresh(self, true, || panic!());
        self.notice.dismiss();
        sound.refresh(self, false, || panic!());
        sound.refresh(self, true, || watch::channel(Reading::Starting).1);
        sound.refresh(self, true, || panic!());
        assert!(matches!(sound, Ring::Finished));
        assert!(self.ui.upgrade().unwrap().get_notice().is_empty());

        // Simulate the media worker still releasing the selected speaker.
        let _speaker = self.call.capture.speaker.try_lock().unwrap();
        self.close_call();
        assert!(self.call.hangup.borrow().is_none());
        self.call.joined.set(true);
        self.close_call();
        assert!(self.call.hangup.borrow().is_some());
        self.stop_listening();
        assert!(self.call.hangup.borrow().is_none());
    }

    fn respond(&self, generation: u64, id: u64, answer: bool, decline: bool) {
        if !self.state.borrow().current(generation)
            || self.call.alert.borrow().as_ref().is_none_or(|a| a.id != id)
        {
            return;
        }
        self.call.alert.take();
        let Some(ui) = self.ui.upgrade() else { return };
        if !answer {
            const FAILED: &str = "Silenced here. Could not dismiss the call on your other devices.";
            let weak = self.me.clone();
            let sent = self
                .state
                .borrow_mut()
                .app
                .dismiss_invitation(id, decline, move || {
                    if let Some(inner) = weak.upgrade() {
                        inner.notice.show(FAILED);
                    }
                });
            if !sent {
                self.notice.show(FAILED);
            }
            return;
        }
        if self.call.setup.borrow().is_some() {
            return;
        }
        if ui.show().is_err() {
            return;
        }
        ui.window().set_minimized(false);
        let setup = self.state.borrow_mut().app.answer_invitation(id);
        let Some(setup) = setup else {
            self.notice.show("The call invitation is no longer active.");
            return;
        };
        ui.invoke_forget_reading_focus();
        self.stop_audio();
        if !ui.get_preview_file().is_empty() {
            crate::chat::pictures::clear_preview(&ui);
        }
        self.present_setup(&ui, setup);
    }
}
