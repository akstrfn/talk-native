use super::{commands::Menu, coordinator::Inner};
use crate::{
    Choice, Desktop, EmojiChoice,
    models::{self, text},
};
use slint::{Model, ModelRc, TimerMode, VecModel};
use std::{rc::Rc, time::Duration};
use talk_api::{CreatePoll, Message, Poll};
use talk_core::application::DraftEdit;
use talk_core::application::operations::{self, MessageActions};

impl Inner {
    pub(super) fn emoji_options(&self, key: &str) -> ModelRc<EmojiChoice> {
        const EMOJI: [&str; 18] = [
            "😀", "👍", "❤️", "😂", "🎉", "👏", "🙏", "😍", "😇", "🤔", "😅", "😢", "👋", "✅",
            "🚀", "🔥", "💡", "👀",
        ];
        let choices = |mine: &[String]| {
            ModelRc::from(EMOJI.map(|symbol| EmojiChoice {
                symbol: symbol.into(),
                mine: mine.iter().any(|e| e == symbol),
            }))
        };
        if key.is_empty() {
            return choices(&[]);
        }
        self.with_message(key, |row| {
            row.can_react.then(|| choices(&row.message.reactions_self))
        })
        .flatten()
        .unwrap_or_default()
    }

    pub(super) fn toggle_reaction(&self, key: &str, emoji: &str, expected: Option<bool>) {
        if emoji.is_empty() || emoji.len() > 128 {
            return;
        }
        let Some(Some(op)) = self.with_message(key, |row| {
            let mine = row.message.reactions_self.iter().any(|e| e == emoji);
            (row.can_react && expected.is_none_or(|value| value == mine)).then(|| {
                operations::react(self.destination(&row.room.token), key.into(), emoji.into())
            })
        }) else {
            self.notice.show("Reaction unavailable or changed.");
            return;
        };
        self.api(op, Inner::confirmed);
    }

    fn confirmed(&self, change: operations::Confirmed) {
        let Some(ui) = self.ui.upgrade() else { return };
        let _ = self.sync_draft_from_ui(&ui);
        let result = self.state.borrow_mut().app.confirm(change, self.now());
        if let Some((generation, changes)) = result {
            self.publish_changes(generation, changes, false);
        }
    }

    pub(super) fn message_menu(&self, key: &str, kind: &str, detail: &str) {
        match kind {
            "file" | "preview" | "view-image" | "video" => self.file_card(key, kind, detail),
            "quote" => {
                if let Some(id) = self.quoted_id(key).filter(|id| !id.is_empty()) {
                    self.context_for(id);
                }
            }
            "reaction" => self.toggle_reaction(key, detail, None),
            "react" => {
                if let Some(ui) = self.ui.upgrade() {
                    ui.invoke_show_reactions(key.into(), 0.);
                }
            }
            "option" | "poll" => {
                let Some(Some(poll)) = self.with_message(key, |row| row.poll.cloned()) else {
                    return;
                };
                if !poll.has_settings || poll.options.is_empty() {
                    self.load_poll(key, &poll.id);
                    return;
                }
                let votes = poll.voted_self.clone();
                let toggle = (kind == "option").then(|| detail.parse().ok()).flatten();
                self.ballot(key.into(), Rc::new(poll), votes, toggle);
            }
            _ => {
                if let Some(Some(menu)) = self.with_message(key, |row| self.row_menu(row, kind)) {
                    menu.show(self);
                }
            }
        }
    }

    fn row_menu(&self, row: MessageActions<'_>, kind: &str) -> Option<Menu> {
        let msg = row.message;
        let room = &row.room.token;
        let id = &msg.id;
        let menu = match kind {
            "edit" if row.can_edit => {
                let mut m = self.menu(room, "Edit message");
                m.view.multiline = true;
                let id = id.clone();
                let original = msg.text.clone();
                let target = self.destination(room);
                m.input("Message", &msg.text, "Save", move |i, value| {
                    if value.trim().is_empty()
                        || i.with_message(&id, |live| {
                            live.can_edit && live.message.text == original
                        }) != Some(true)
                    {
                        i.notice.show("Message changed or cannot be edited.");
                        return;
                    }
                    i.api(
                        operations::edit(target, id, original, value),
                        Inner::confirmed,
                    );
                });
                m
            }
            "more" => {
                let mut m = self.menu(room, "Reactions");
                m.panel.message = Some(id.clone());
                let counts = msg.reactions.iter().filter(|(_, n)| **n > 0).take(64);
                if !row.can_react {
                    m.view.info = counts
                        .map(|(emoji, count)| format!("{emoji}\u{a0}{count}"))
                        .collect::<Vec<_>>()
                        .join("     ")
                        .into();
                    return Some(m);
                }
                for (emoji, count) in counts {
                    let id = id.clone();
                    let remove = msg.reactions_self.contains(emoji);
                    let hint = if remove { "Remove reaction" } else { "React" };
                    let emoji = emoji.clone();
                    m.choice(format!("{emoji}  {count}"), hint, false, move |i| {
                        i.toggle_reaction(&id, &emoji, Some(remove));
                    });
                }
                if m.choices.is_empty() {
                    m.view.info = "No reactions available".into();
                }
                m
            }
            "menu" => {
                let mut m = self.menu(room, "Message");
                m.panel.message = Some(id.clone());
                if !models::copy_body(msg).trim().is_empty() {
                    let key = id.clone();
                    m.item("Copy text", move |i| {
                        if let Some(body) =
                            i.with_message(&key, |row| models::copy_body(row.message).to_owned())
                            && !body.trim().is_empty()
                        {
                            i.copy_text(&body)
                        }
                    });
                }
                if let Some(link) = self.conversation_url(room) {
                    let id = id.clone();
                    m.item("Copy message link", move |i| {
                        if i.row_action_available(&id) {
                            i.copy_text(&format!("{link}#message_{id}"))
                        }
                    });
                }
                for (title, action, allowed) in [
                    ("Reply", "reply", row.can_reply),
                    ("React", "react", row.can_react),
                    ("Edit", "edit", row.can_edit),
                    ("Remind me", "reminder", row.can_remind),
                    ("Delete", "delete", row.can_delete),
                ] {
                    if allowed {
                        let id = id.clone();
                        m.choice(title, "", action == "delete", move |i| {
                            i.on_activate(&id, action, "")
                        });
                    }
                }
                m
            }
            "delete" if row.can_delete => {
                let mut m = self.menu(room, "Delete message?");
                m.panel.message = Some(id.clone());
                m.view.info = deletion_preview(msg).into();
                let op = operations::delete(
                    self.destination(room),
                    id.clone(),
                    msg.author_id.clone(),
                    msg.text.clone(),
                );
                let id = id.clone();
                m.choice("Delete", "", true, move |i| {
                    if i.row_action_available(&id) {
                        i.api(op, Inner::confirmed);
                    }
                });
                m.item("Cancel", |_| {});
                m
            }
            "reminder" if row.can_remind => {
                let mut m = self.menu(room, "Remind me");
                for (label, seconds) in [
                    ("In 15 minutes", 900),
                    ("In one hour", 3600),
                    ("In three hours", 10800),
                    ("In one day", 86400),
                    ("Remove reminder", 0),
                ] {
                    let id = id.clone();
                    let target = self.destination(room);
                    m.item(label, move |i| {
                        if i.with_message(&id, |live| live.can_remind) != Some(true) {
                            return;
                        }
                        let when = if seconds == 0 {
                            0
                        } else {
                            text::now_timestamp() + seconds
                        };
                        i.api(operations::reminder(target, id, when), |i, _| {
                            i.notice.show("Reminder updated.")
                        });
                    });
                }
                m
            }
            _ => return None,
        };
        Some(menu)
    }

    pub(super) fn edit_last(&self) {
        if let Some(id) = self
            .session()
            .and_then(|s| s.borrow().last_editable().map(String::from))
        {
            self.message_menu(&id, "edit", "");
        }
    }

    pub(super) fn thread_menu(&self, room: Option<&str>, title: &str) -> Menu {
        let mut menu = Menu::new(title);
        // Invalidate pending lookups as well as visible content on edits or withdrawals.
        menu.panel.results = true;
        menu.panel.thread_rooms = Some(Vec::new());
        menu.panel.guard = room.map(|token| self.destination(token));
        menu
    }

    fn thread_lookup<T: Send + 'static>(
        &self,
        room: Option<&str>,
        work: operations::Operation<T>,
        show: impl FnOnce(&Inner, T) + 'static,
    ) {
        let mut menu = self.thread_menu(room, "Threads");
        menu.view.info = "Loading…".into();
        menu.show(self);
        if !self.run_action(work, move |i, result| {
            i.close_panel();
            match result {
                Ok(data) => show(i, data),
                Err(_) => i.notice.show("Could not load threads."),
            }
        }) {
            self.close_panel();
        }
    }

    pub(super) fn threads(&self, room: Option<String>) {
        let Some(work) = self.state.borrow().app.threads(room.as_deref()) else {
            return;
        };
        let recent = room.is_some();
        self.thread_lookup(room.as_deref(), work, move |i, list| {
            let Some(session) = i.session() else { return };
            let core = session.borrow();
            if !core.supports("threads") {
                return;
            }
            let mut menu = i.thread_menu(
                None,
                if recent {
                    "Recent threads"
                } else {
                    "Subscribed threads"
                },
            );
            if recent {
                menu.item("All subscriptions", |i| i.threads(None));
            } else if let Some(active) = core.ready_conversation() {
                let token = active.token.clone();
                menu.choice(
                    "Recent threads",
                    active.display_name.as_str(),
                    false,
                    move |i| i.threads(Some(token)),
                );
            }
            let mut guards = Vec::new();
            for thread in list.available(&core) {
                let Some(chat) = core.room(&thread.room) else {
                    continue;
                };
                guards.push(i.destination(&thread.room));
                let unit = if thread.replies == 1 {
                    "reply"
                } else {
                    "replies"
                };
                let hint = format!("{} · {} {unit}", chat.display_name, thread.replies);
                let label = if thread.title.trim().is_empty() {
                    "Untitled thread"
                } else {
                    &thread.title
                };
                menu.choice(label.to_owned(), hint, false, move |i| {
                    i.read_thread(thread.room, thread.id, thread.title, recent)
                });
            }
            if guards.is_empty() {
                menu.view.info = "No threads here yet".into();
            }
            menu.panel.thread_rooms = Some(guards);
            drop(core);
            menu.show(i);
        });
    }

    fn read_thread(&self, token: String, id: u64, title: String, recent: bool) {
        let work = operations::thread_messages(self.destination(&token), id);
        let room = token.clone();
        self.thread_lookup(Some(&token), work, move |i, page| {
            let Some(session) = i.session() else { return };
            let core = session.borrow();
            let Some(chat) = core.room(&room).filter(|_| core.supports("threads")) else {
                return;
            };
            let mut menu = i.thread_menu(
                Some(&room),
                if title.is_empty() { "Thread" } else { &title },
            );
            menu.view.info =
                format!("{} · Latest 50 messages · Read only", chat.display_name).into();
            let mut body = String::new();
            for message in page.rows(&core) {
                if !body.is_empty() {
                    body.push_str("\n\n");
                }
                body.push_str(&message.author_display_name);
                body.push('\n');
                body.push_str(&models::message_summary(&message));
            }
            if body.is_empty() {
                body.push_str("No messages available.");
            }
            menu.initial = body.into();
            menu.view.thread = true;
            menu.view.multiline = true;
            menu.view.read_only = true;
            menu.item("Back to threads", move |i| {
                i.threads(recent.then_some(room))
            });
            drop(core);
            menu.show(i);
        });
    }

    fn quoted_id(&self, key: &str) -> Option<String> {
        let ui = self.ui.upgrade()?;
        if ui.get_context() {
            let (_, post) = self.context_post(&ui, key)?;
            return Some(post.quote_key.to_string());
        }
        self.with_message(key, |row| {
            row.message
                .parent
                .as_ref()
                .filter(|p| !p.deleted)
                .map(|p| p.id.clone())
        })?
    }

    pub(super) fn queue_mentions(&self, ui: &Desktop) {
        self.mention_timer.stop();
        if ui.get_suggestions().row_count() != 0 {
            ui.set_suggestions(ModelRc::default());
        }
        if !self.sync_draft_from_ui(ui) || !ui.get_writable() || !ui.get_composing() {
            return;
        }
        if self.state.borrow().app.mention_query().is_none() {
            return;
        }
        let target = ui.get_room_scope().target;
        let weak = self.me.clone();
        self.mention_timer.start(
            TimerMode::SingleShot,
            Duration::from_millis(180),
            move || {
                let Some(i) = weak.upgrade() else { return };
                let Some(ui) = i.ui.upgrade() else { return };
                if !ui.get_composing() || ui.get_room_scope().target != target {
                    return;
                }
                let Some(op) = i.state.borrow_mut().app.mentions(&target) else {
                    return;
                };
                i.api(op, |i, result| {
                    let Some(ui) = i.ui.upgrade() else { return };
                    if !ui.get_composing() || !i.sync_draft_from_ui(&ui) {
                        return;
                    }
                    let mut state = i.state.borrow_mut();
                    let Some(entries) = state.app.accept_mentions(result) else {
                        return;
                    };
                    let suggestions = entries
                        .iter()
                        .map(|s| Choice {
                            label: s.label.as_str().into(),
                            hint: s.id.as_str().into(),
                            ..Default::default()
                        })
                        .collect::<Vec<_>>();
                    drop(state);
                    ui.set_selected_mention(0);
                    ui.set_suggestions(ModelRc::new(VecModel::from(suggestions)));
                });
            },
        );
    }

    pub(super) fn complete_mention(&self, index: i32) {
        let Some(ui) = self.ui.upgrade() else { return };
        self.mention_timer.stop();
        if let Ok(index) = usize::try_from(index) {
            self.edit_draft(DraftEdit::Complete(index));
        }
        let target = ui.get_room_scope().target;
        self.state.borrow_mut().app.clear_mentions(&target);
        ui.set_suggestions(ModelRc::default());
    }

    pub(super) fn create_poll(&self) {
        let Some(r) = self.current_token() else {
            return;
        };
        if !self.session().is_some_and(|s| s.borrow().can_create_poll()) {
            self.notice.show("Polls unavailable here.");
            return;
        }
        let mut menu = self.menu(&r, "Create poll");
        menu.view.info =
            "Enter the question on the first line and each option on its own line.".into();
        menu.view.multiline = true;
        menu.input("Question and options", "", "Continue", |i, value| {
            let mut lines = value
                .lines()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from);
            let question = lines.next().unwrap_or_default();
            let options: Vec<_> = lines.collect();
            if options.len() < 2 {
                i.notice.show("Enter a question and at least two options.");
                return;
            }
            let Some(r) = i.current_token() else { return };
            let mut m = i.menu(&r, question.clone());
            let mut request = CreatePoll::default();
            request.question = question;
            request.options = options;
            let request = Rc::new(request);
            for (label, max_votes, result_mode) in [
                ("Single vote", 1, 0),
                ("Multiple votes", 0, 0),
                ("Single vote · hidden", 1, 1),
                ("Multiple votes · hidden", 0, 1),
            ] {
                let request = request.clone();
                let target = i.destination(&r);
                m.item(label, move |i| {
                    let mut request = Rc::unwrap_or_clone(request);
                    request.max_votes = max_votes;
                    request.result_mode = result_mode;
                    i.api(operations::create_poll(target, request), |i, _| i.changed());
                });
            }
            m.show(i);
        });
        menu.show(self);
    }

    pub(super) fn load_poll(&self, key: &str, id: &str) {
        if !self.row_action_available(key) {
            return;
        }
        let weak = self.me.clone();
        let (retry_key, retry_id) = (key.to_owned(), id.to_owned());
        let op = self.state.borrow().app.ballot(key, id, move || {
            if let Some(i) = weak.upgrade() {
                i.load_poll(&retry_key, &retry_id);
            }
        });
        if let Some(op) = op {
            self.api(op, Inner::apply_poll);
        }
    }

    fn apply_poll(&self, change: operations::BallotChange) {
        use operations::BallotUpdate;
        let result = self.state.borrow_mut().app.apply_ballot(change);
        match result {
            Some(BallotUpdate::Changed(index)) => {
                let models = self.state.borrow().view.models();
                models.changed_row(index);
            }
            Some(BallotUpdate::Refresh { key, id }) => self.load_poll(&key, &id),
            Some(BallotUpdate::CloseUnconfirmed) => {
                self.notice.show("Closing the poll was not confirmed.")
            }
            None => {}
        }
    }

    fn ballot(&self, key: String, p: Rc<Poll>, mut votes: Vec<i32>, toggle: Option<i32>) {
        let Some(Some((room, open, can_close))) = self.with_message(&key, |row| {
            (row.poll == Some(p.as_ref()))
                .then(|| (row.room.token.clone(), row.can_vote, row.can_close_poll))
        }) else {
            return;
        };
        if open
            && let Some(n) = toggle
            && (0..p.options.len() as i32).contains(&n)
        {
            if votes.contains(&n) {
                votes.retain(|v| *v != n)
            } else {
                if p.max_votes == 1 {
                    votes.clear()
                }
                if p.max_votes == 0 || votes.len() < p.max_votes as usize {
                    votes.push(n)
                }
            }
        }
        let mut m = self.menu(&room, &p.question);
        m.view.info = format!("{} voters", p.num_voters).into();
        let selected = Rc::new(votes);
        for (n, title) in p.options.iter().enumerate() {
            let n = n as i32;
            let count = p.votes.get(&n).copied().unwrap_or(0);
            let hint = if p.status != 1 && p.result_mode == 1 {
                "Hidden".into()
            } else {
                format!(
                    "{count} votes · {}%",
                    i64::from(count) * 100 / i64::from(p.num_voters.max(1))
                )
            };
            let (id, pick, ballot) = (key.clone(), selected.clone(), p.clone());
            let title = if selected.contains(&n) {
                format!("✓ {title}")
            } else {
                title.clone()
            };
            m.choice(title, hint, false, move |i| {
                i.ballot(id, ballot, Rc::unwrap_or_clone(pick), Some(n))
            });
        }
        if open {
            let (id, ballot) = (key.clone(), p.clone());
            m.item(
                if selected.is_empty() {
                    "Withdraw vote"
                } else {
                    "Submit vote"
                },
                move |i| i.send_vote(id, ballot, Some(Rc::unwrap_or_clone(selected))),
            );
            if can_close {
                let (id, poll) = (key.clone(), p.clone());
                m.item("Close poll", move |i| {
                    if let Some(room) = i.current_token() {
                        i.confirm(
                            &room,
                            "Close poll?",
                            poll.question.clone(),
                            "Close poll",
                            move |i| i.send_vote(id, poll, None),
                        );
                    }
                });
            }
        }
        m.item("Refresh", move |i| i.load_poll(&key, &p.id));
        m.show(self);
    }
    fn send_vote(&self, key: String, p: Rc<Poll>, votes: Option<Vec<i32>>) {
        let Some(room) = self.current_token() else {
            return;
        };
        if self.with_message(&key, |row| row.poll == Some(p.as_ref())) != Some(true) {
            self.notice.show("Poll changed. Reopen it before voting.");
            return;
        }
        self.api(
            operations::vote(self.destination(&room), key, p, votes),
            Inner::apply_poll,
        );
    }
}

fn deletion_preview(message: &Message) -> String {
    let mut body = models::message_body(message);
    let mut files = message.file_parameters();
    for file in files.by_ref().take(3) {
        if !body.is_empty() {
            body.push('\n');
        }
        body.push_str(models::attachment_label(&file.label));
    }
    let more = files.count();
    if more > 0 {
        body.push_str(&format!("\n+{more} more"));
    }
    body
}
