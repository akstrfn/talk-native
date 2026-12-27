use super::coordinator::Inner;
use crate::{Preferences, models};
use slint::ComponentHandle;
use talk_core::sync::AlertMode;

impl Inner {
    pub(super) fn alert_mode(&self, ui: &crate::Desktop) -> AlertMode {
        if !ui.get_desktop_services() || ui.global::<Preferences>().get_temporary() {
            AlertMode::Disabled
        } else if self.reading_view().is_some_and(|view| view.readable()) {
            AlertMode::Looking
        } else {
            AlertMode::Away
        }
    }

    pub(super) fn alert(
        &self,
        generation: u64,
        from_timeline: bool,
        candidates: Vec<(String, String)>,
    ) {
        if candidates.is_empty() {
            return;
        }
        let Some(ui) = self.ui.upgrade() else { return };
        let preferences = ui.global::<Preferences>();
        for (token, id) in candidates {
            let Some(session) = self
                .session()
                .filter(|s| s.borrow().account().generation == generation)
            else {
                return;
            };
            let core = session.borrow();
            let Some(room) = core.room(&token) else {
                continue;
            };
            let active = core.active_room() == Some(token.as_str());
            // Publishing rows can change the visible room before the alert is shown.
            match self.alert_mode(&ui) {
                AlertMode::Disabled => return,
                AlertMode::Looking if active => continue,
                _ if active != from_timeline || !core.accessible(&token) => continue,
                _ => {}
            }
            let preview =
                !room.is_sensitive && preferences.get_notifications() && preferences.get_previews();
            let (name, body) = if active {
                let Some(m) = core.message(&id).filter(|m| !m.deleted && !m.silent) else {
                    continue;
                };
                (
                    &m.author_display_name,
                    preview.then(|| models::message_summary(m)),
                )
            } else {
                let Some(m) = room
                    .last_message
                    .as_ref()
                    .filter(|m| m.id == id && !m.deleted)
                else {
                    continue;
                };
                (&m.author_display_name, preview.then(|| m.text.clone()))
            };
            let (title, body) = if let Some(body) = body {
                let title = if name.is_empty() {
                    room.display_name.clone()
                } else {
                    format!("{name} • {}", room.display_name)
                };
                (
                    title,
                    if body.is_empty() {
                        "[no text]".into()
                    } else {
                        body
                    },
                )
            } else {
                ("Talk Native".into(), "New message".into())
            };
            drop(core);
            ui.invoke_alert(title.into(), body.into(), preferences.get_notifications());
            ui.invoke_message_tone(preferences.get_message_sound() && !ui.get_call_view().live);
        }
    }
}
