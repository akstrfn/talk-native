use super::{commands::Menu, coordinator::Inner};
use crate::models::status_text;
use slint::SharedString;
use std::rc::Rc;
use talk_api::{Conversation, CreateConversation, Participant};
use talk_core::{
    application::operations::{self, Change, Destination, manages, moderator},
    sync::ManualKind,
};

fn people_menu(query: SharedString, invite: Option<Destination>) -> Menu {
    let mut menu = Menu::new(if invite.is_some() {
        "Invite participant"
    } else {
        "New conversation"
    });
    menu.panel.guard = invite;
    menu.view.people_search = true;
    menu.view.prompt = "Search by name or username".into();
    menu.initial = query;
    menu
}

fn exact_id(menu: &mut Menu) {
    let query = menu.initial.clone();
    let target = menu.panel.guard.clone();
    menu.item("Use an exact user ID", move |i| {
        let (title, submit) = if target.is_some() {
            ("Invite participant", "Review invitation")
        } else {
            ("Direct message", "Start chat")
        };
        let mut form = Menu::new(title);
        form.panel.guard = target.clone();
        form.input("Exact user ID", query.trim(), submit, move |i, id| {
            i.select_person(target, id.trim().to_owned())
        });
        form.show(i);
    });
}

impl Inner {
    pub(super) fn room_menu(&self, token: Option<&str>) {
        let Some(session) = self.session() else {
            return;
        };
        let core = session.borrow();
        let Some(t) = token.or_else(|| core.active_room()) else {
            return;
        };
        let active = core.active_room() == Some(t);
        if !core.accessible(t) || active && !core.fresh_loaded() {
            return;
        }
        let Some(room) = core.room(t) else { return };
        let mut menu = self.menu(t, &room.display_name);
        if active {
            menu.view.section = "details".into();
        }
        menu.view.info = if room.room_type == 1 {
            crate::models::room_subtitle(room, crate::models::text::now_timestamp())
        } else {
            (&room.description).into()
        };
        let t = t.to_owned();
        if active && core.supports("conversation-v4") && manages(room) {
            menu.item("Invite participant", Inner::invite);
            menu.item("Manage conversation", Inner::manage);
        }
        let mut toggle = |label: &str, change: Change| {
            if change.allowed(&core, room) {
                let t = t.clone();
                menu.item(label, move |i| i.change_room(&t, change, String::new()));
            }
        };
        toggle(
            if room.is_favorite {
                "Remove favourite"
            } else {
                "Add favourite"
            },
            Change::Favourite(!room.is_favorite),
        );
        toggle(
            if room.is_archived {
                "Unarchive"
            } else {
                "Archive"
            },
            Change::Archive(!room.is_archived),
        );
        for (feature, label, kind) in [
            ("chat-read-marker", "Mark as read", ManualKind::Read),
            ("chat-unread", "Mark as unread", ManualKind::Unread),
        ] {
            if core.supports(feature) && (kind == ManualKind::Unread || room.last_message.is_some())
            {
                let t = t.clone();
                menu.item(label, move |i| i.manual_marker(&t, kind));
            }
        }
        if Change::Notify(0).allowed(&core, room) {
            let t = t.clone();
            menu.item("Notifications", move |i| {
                let Some(level) = i
                    .session()
                    .and_then(|s| s.borrow().room(&t).map(|r| r.notification_level.as_i32()))
                else {
                    return;
                };
                let mut m = i.menu(&t, "Notifications");
                for (n, label) in ["Default", "Always", "Mentions", "Never"]
                    .into_iter()
                    .enumerate()
                {
                    let token = t.clone();
                    m.choice(
                        label,
                        if level == n as i32 { "Selected" } else { "" },
                        false,
                        move |i| i.change_room(&token, Change::Notify(n as i32), String::new()),
                    );
                }
                m.show(i);
            });
        }
        if let Some(link) = self.conversation_url(&t) {
            menu.item("Copy conversation link", move |i| i.copy_text(&link));
        }
        if Change::Leave.allowed(&core, room) {
            let name = room.display_name.clone();
            menu.choice("Leave conversation", "", true, move |i| {
                let token = t.clone();
                i.confirm(&t, "Leave conversation?", name, "Leave", move |i| {
                    i.change_room(&token, Change::Leave, String::new())
                });
            });
        }
        drop(core);
        menu.show(self);
    }

    pub(super) fn with_room<T>(&self, read: impl FnOnce(&Conversation) -> T) -> Option<T> {
        let session = self.session()?;
        let core = session.borrow();
        core.ready_conversation().map(read)
    }

    pub(super) fn current_token(&self) -> Option<String> {
        self.with_room(|r| r.token.clone())
    }

    pub(super) fn submit_marker(
        &self,
        token: &str,
        kind: ManualKind,
    ) -> Option<talk_core::sync::MarkerHandle> {
        let context = self.ui.upgrade()?.get_context();
        self.state
            .borrow_mut()
            .app
            .manual_marker(token, kind, context)
    }

    fn manual_marker(&self, token: &str, kind: ManualKind) {
        if self.submit_marker(token, kind).is_some() {
            self.notice.show("Read status could not be updated.");
        }
        self.schedule_read();
    }

    fn change_room(&self, token: &str, op: Change, value: String) {
        self.apply_change(self.destination(token), op, value);
    }

    fn apply_change(&self, target: Destination, op: Change, value: String) {
        self.api(op.apply(target, value), |i, ok| {
            if !ok {
                i.notice
                    .show("Participant changed. Please reopen the list.");
            }
            i.changed()
        });
    }

    fn manage(&self) {
        let Some(session) = self.session() else {
            return;
        };
        let core = session.borrow();
        let Some(r) = core.ready_conversation().filter(|r| manages(r)) else {
            return;
        };
        let mut m = self.menu(&r.token, "Manage conversation");
        m.view.info = (&r.display_name).into();
        let mut add = |label: &'static str, op: Change| {
            if op.allowed(&core, r) {
                m.choice(label, "", matches!(op, Change::Delete), move |i| {
                    i.room_form(label, op)
                });
            }
        };
        add("Rename", Change::Rename);
        add("Description", Change::Description);
        add(
            if r.is_public {
                "Make private"
            } else {
                "Make public"
            },
            Change::Public(!r.is_public),
        );
        add("Change password", Change::Password);
        for (n, label) in ["Participants only", "Logged-in users", "Everyone"]
            .into_iter()
            .enumerate()
        {
            add(label, Change::Visibility(n as i32));
        }
        let enable = r.read_only_state == 0;
        add(
            if enable {
                "Make read-only"
            } else {
                "Allow messages"
            },
            Change::ReadOnly(enable),
        );
        let enable = matches!(r.lobby_state.as_str(), "" | "0" | "none");
        add(
            if enable {
                "Enable lobby"
            } else {
                "Disable lobby"
            },
            Change::Lobby(enable),
        );
        for (seconds, label) in [
            (0, "Keep messages"),
            (3600, "Expire after one hour"),
            (86400, "Expire after one day"),
            (604800, "Expire after one week"),
            (2592000, "Expire after 30 days"),
        ] {
            add(label, Change::Expire(seconds));
        }
        add("Delete conversation", Change::Delete);
        drop(core);
        m.show(self);
    }

    fn room_form(&self, label: &str, op: Change) {
        let Some(session) = self.session() else {
            return;
        };
        let core = session.borrow();
        let Some(r) = core.ready_conversation().filter(|r| manages(r)) else {
            return;
        };
        let token = r.token.clone();
        let force = core
            .capabilities()
            .is_some_and(|c| c.conversations.force_passwords);
        let mut m = self.menu(&token, label);
        m.view.info = (&r.display_name).into();
        let initial = match op {
            Change::Rename => Some(
                if r.name.is_empty() {
                    &r.display_name
                } else {
                    &r.name
                }
                .as_str(),
            ),
            Change::Description => {
                m.view.multiline = true;
                Some(r.description.as_str())
            }
            Change::Invite(_) => Some(""),
            Change::Password => {
                m.view.secret = true;
                Some("")
            }
            Change::Public(true) if core.supports("conversation-creation-password") => {
                m.view.secret = true;
                Some("")
            }
            Change::Public(true) if force => {
                drop(core);
                self.notice.show("The server requires a password.");
                return;
            }
            _ => None,
        };
        if let Some(initial) = initial {
            let optional = matches!(op, Change::Description) || !force && m.view.secret;
            m.input(
                if m.view.secret { "Password" } else { label },
                initial,
                "Save",
                move |i, value| {
                    if !optional && value.trim().is_empty() {
                        i.notice.show("A value is required.");
                        return;
                    }
                    i.change_room(&token, op, value);
                },
            );
        } else {
            m.choice("Confirm", "", true, move |i| {
                i.change_room(&token, op, String::new())
            });
        }
        drop(core);
        m.show(self);
    }

    fn invite(&self) {
        let Some(session) = self.session() else {
            return;
        };
        let core = session.borrow();
        let Some(r) = core
            .ready_conversation()
            .filter(|r| Change::Invite("users").allowed(&core, r))
        else {
            return;
        };
        let mut m = people_menu(SharedString::default(), Some(self.destination(&r.token)));
        m.view.info = format!("Choose someone to invite to {}.", r.display_name).into();
        exact_id(&mut m);
        for (source, label) in [("groups", "Group ID"), ("emails", "Email address")] {
            let op = Change::Invite(source);
            if op.allowed(&core, r) {
                m.item(label, move |i| i.room_form(label, op));
            }
        }
        drop(core);
        m.show(self);
    }

    pub(super) fn participants(&self) {
        if !self
            .session()
            .is_some_and(|s| s.borrow().supports("conversation-v4"))
        {
            return;
        }
        let Some(room) = self.current_token() else {
            return;
        };
        self.sidebar_lookup(
            &room,
            "participants",
            "Participants",
            operations::participants(self.destination(&room)),
            |i, people| {
                let Some(r) = i.current_token() else { return };
                let mut m = i.menu(&r, format!("Participants ({})", people.len()));
                m.view.section = "participants".into();
                for p in people {
                    let status = status_text(&p.status, &p.status_icon, &p.status_message);
                    let hint = [
                        moderator(&p.participant_type).then_some("Moderator"),
                        (p.in_call_flags > 0).then_some("In call"),
                        (!status.is_empty()).then_some(&status),
                    ]
                    .into_iter()
                    .flatten()
                    .collect::<Vec<_>>()
                    .join(" · ");
                    m.choice(SharedString::from(&p.display_name), hint, false, move |i| {
                        i.person(p)
                    });
                }
                m.show(i);
            },
        );
    }
    fn person(&self, p: Participant) {
        let Some(session) = self.session() else {
            return;
        };
        let core = session.borrow();
        let Some(room) = core.ready_conversation() else {
            return;
        };
        let mut m = self.menu(&room.token, &p.display_name);
        m.view.section = "participants".into();
        let status = status_text(&p.status, &p.status_icon, &p.status_message);
        m.view.info = format!("{}\n{status}", p.actor_id).trim().into();
        if operations::manageable_participant(room, &p, &core.account().user_id) {
            let p = Rc::new(p);
            let promote = !moderator(&p.participant_type);
            for (label, role) in [
                (
                    if promote {
                        "Promote to moderator"
                    } else {
                        "Demote moderator"
                    },
                    Some(promote),
                ),
                ("Remove participant", None),
            ] {
                let person = p.clone();
                m.item(label, move |i| {
                    let Some(room) = i.current_token() else {
                        return;
                    };
                    let token = room.clone();
                    i.confirm(
                        &room,
                        label,
                        SharedString::from(&person.display_name),
                        "Confirm",
                        move |i| {
                            i.change_room(
                                &token,
                                Change::Participant(Box::new(Rc::unwrap_or_clone(person)), role),
                                String::new(),
                            )
                        },
                    );
                });
            }
        }
        drop(core);
        m.show(self);
    }

    pub(super) fn new_room(&self) {
        let Some(session) = self.session() else {
            return;
        };
        let core = session.borrow();
        if !core.can_create_room(1) {
            self.notice.show("Conversation creation unavailable.");
            return;
        }
        let mut menu = people_menu(SharedString::default(), None);
        menu.view.info = "Select a person to start a direct message.".into();
        if core.can_create_room(2) {
            menu.choice(
                "New group conversation",
                "Invite people to a private chat",
                false,
                |i| i.group_form(false),
            );
            if core.can_create_room(3) {
                menu.choice(
                    "New public conversation",
                    "Share a link so others can join",
                    false,
                    |i| i.group_form(true),
                );
            }
        }
        drop(core);
        exact_id(&mut menu);
        menu.show(self);
    }

    pub(super) fn people_query(&self) {
        let Some(ui) = self.ui.upgrade() else { return };
        let query = ui.get_value();
        let Some((previous, target)) = self.people_picker() else {
            return;
        };
        if query == previous {
            return;
        }
        if query.trim().is_empty() {
            return if target.is_some() {
                self.invite()
            } else {
                self.new_room()
            };
        }
        let mut menu = people_menu(query, target);
        if menu.initial.trim().len() > 255 {
            menu.view.info = "Enter a shorter name.".into();
            return menu.show(self);
        }
        menu.view.info = "Searching for people…".into();
        // Replacing or closing the picker drops its pending search.
        let weak = self.me.clone();
        menu.panel.search_timer.start(
            slint::TimerMode::SingleShot,
            std::time::Duration::from_millis(220),
            move || {
                let Some(i) = weak.upgrade() else { return };
                let Some((query, _)) = i.current_people_query() else {
                    return;
                };
                let work = i.state.borrow().app.search_users(query.to_string());
                if !work.is_some_and(|op| i.run_action(op, |i, r| i.people_results(r.ok()))) {
                    i.people_results(None);
                }
            },
        );
        menu.show(self);
    }

    fn current_people_query(&self) -> Option<(SharedString, Option<Destination>)> {
        let input = self.ui.upgrade()?.get_value();
        self.people_picker().filter(|(query, _)| query == &input)
    }

    fn people_picker(&self) -> Option<(SharedString, Option<Destination>)> {
        let state = self.state.borrow();
        let panel = state.panel.as_ref()?;
        let query = panel.people_query.as_ref()?;
        panel
            .current(state.app.login()?)
            .then(|| (query.clone(), panel.guard.clone()))
    }

    fn people_results(&self, people: Option<Vec<talk_api::UserSuggestion>>) {
        // run_action checks the lookup ticket, even for the same term in a
        // reopened picker. Text edits may still precede the Slint callback.
        let Some((query, target)) = self.current_people_query() else {
            return;
        };
        let mut menu = people_menu(query, target);
        let available = people.is_some();
        if let Some(matches) = people.filter(|p| !p.is_empty()) {
            menu.view.info = if menu.panel.guard.is_some() {
                "Select a person to review the invitation."
            } else {
                "Select a person to start a direct message."
            }
            .into();
            for person in matches {
                let id = person.id;
                let target = menu.panel.guard.clone();
                menu.choice(person.label, format!("@{id}"), false, move |i| {
                    i.select_person(target, id)
                });
            }
        } else {
            menu.view.info = if available {
                "No matching people found."
            } else {
                "People search is unavailable."
            }
            .into();
        }
        exact_id(&mut menu);
        menu.show(self);
    }

    fn select_person(&self, target: Option<Destination>, id: String) {
        if id.is_empty() {
            return;
        }
        if let Some(target) = target {
            let Some(name) = self.with_room(|r| r.display_name.clone()) else {
                return;
            };
            let mut menu = Menu::new("Invite participant?");
            menu.panel.guard = Some(target.clone());
            menu.view.info = format!("Invite @{id} to {name}?").into();
            menu.item("Invite", move |i| {
                i.apply_change(target, Change::Invite("users"), id)
            });
            menu.item("Cancel", |_| {});
            return menu.show(self);
        }
        let mut request = CreateConversation::default();
        request.room_type = 1;
        request.invite = id;
        request.source = "users".into();
        self.create_room(request);
    }

    fn group_form(&self, public: bool) {
        let Some(session) = self.session() else {
            return;
        };
        let core = session.borrow();
        let Some(caps) = core
            .capabilities()
            .filter(|_| core.can_create_room(if public { 3 } else { 2 }))
        else {
            return;
        };
        let password = caps.supports("conversation-creation-password");
        let force = caps.conversations.force_passwords;
        drop(core);
        let mut form = Menu::new(if public {
            "New public conversation"
        } else {
            "New group conversation"
        });
        form.view.info = if public {
            "Anyone with the link can join, subject to your server settings."
        } else {
            "Only people you invite can join."
        }
        .into();
        form.input(
            "Conversation name",
            "",
            if public { "Continue" } else { "Create group" },
            move |i, name| {
                if name.trim().is_empty() {
                    return;
                }
                let mut request = CreateConversation::default();
                request.room_type = if public { 3 } else { 2 };
                request.room_name = name.trim().to_owned();
                if !public {
                    return i.create_room(request);
                }
                let mut confirm = Menu::new("Create a public conversation?");
                confirm.view.info = (&request.room_name).into();
                if password {
                    confirm.view.secret = true;
                    confirm.input(
                        if force {
                            "Password required"
                        } else {
                            "Password (optional)"
                        },
                        "",
                        "Create",
                        move |i, value| {
                            if force && value.is_empty() {
                                i.notice.show("Password required.");
                                return;
                            }
                            request.password = value;
                            i.create_room(request)
                        },
                    );
                } else {
                    confirm.item("Create", move |i| i.create_room(request));
                }
                confirm.show(i);
            },
        );
        form.show(self);
    }

    fn create_room(&self, request: CreateConversation) {
        let Some(work) = self.state.borrow_mut().app.create_room(request) else {
            return;
        };
        self.api(work, |i, room| {
            let failure = i.state.borrow_mut().app.room_created(room, i.now());
            i.read_result(failure);
        });
    }

    pub(super) fn browser_call(&self) {
        if let Some(token) = self
            .with_room(|r| (r.can_start_call || r.has_active_call).then(|| r.token.clone()))
            .flatten()
            && let Some(url) = self.conversation_url(&token)
            && !self.browser.open(&url)
        {
            self.notice.show("Could not open the call in your browser.");
        }
    }
}
