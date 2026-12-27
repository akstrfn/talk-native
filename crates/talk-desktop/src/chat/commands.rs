//! One-shot panel actions and bounded asynchronous commands.
use super::coordinator::Inner;
use crate::driver::Action;
use crate::{Choice, PanelView};
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};
use talk_core::application::Picture;
use talk_core::application::operations::{self, Operation};
use talk_core::session::Failure;

type Handler = Box<dyn FnOnce(&Inner, String)>;

enum ChoiceAction {
    Run(Handler),
    Image(Picture),
}

#[derive(Default)]
pub(super) struct Panel {
    actions: Vec<ChoiceAction>,
    submit: Option<Handler>,
    pub results: bool,
    pub thread_rooms: Option<Vec<operations::Destination>>,
    pub voice: bool,
    #[cfg(any(target_os = "linux", windows))]
    pub pasted: Option<std::rc::Rc<super::paste::Batch>>,
    #[cfg(native_media)]
    pub stop_audio: Option<tokio::sync::oneshot::Sender<()>>,
    pub people_query: Option<SharedString>,
    pub search_timer: slint::Timer,
    pub message: Option<String>,
    pub link_confirmation: bool,
    pub(super) guard: Option<operations::Destination>,
}

impl Panel {
    pub(super) fn image(&self, index: i32) -> Option<&Picture> {
        match self.actions.get(index as usize)? {
            ChoiceAction::Image(image) => Some(image),
            _ => None,
        }
    }

    pub(super) fn keep_open(&self, login: &talk_core::application::Login) -> bool {
        self.current(login)
            || (self.link_confirmation
                && login.settings_pending()
                && self
                    .guard
                    .as_ref()
                    .is_some_and(|target| target.same_room(login)))
    }

    pub(super) fn current(&self, login: &talk_core::application::Login) -> bool {
        (!self.voice
            || (login.ready
                && login.session().writable()
                && login.session().supports("voice-message-sharing")
                && login
                    .session()
                    .capabilities()
                    .is_some_and(|c| c.chat.attachments_allowed)))
            && self.thread_rooms.as_ref().is_none_or(|rooms| {
                login.session().supports("threads")
                    && rooms.iter().all(|target| target.current(login))
            })
            && (self.people_query.is_none() || login.session().can_create_room(1))
            && self
                .guard
                .as_ref()
                .is_none_or(|target| target.current(login))
            && (!self.results
                || self.actions.iter().all(|action| match action {
                    ChoiceAction::Image(image) => image.attachment(login).is_some(),
                    ChoiceAction::Run(_) => true,
                }))
    }
}

#[derive(Default)]
pub(crate) struct Menu {
    pub view: PanelView,
    pub initial: SharedString,
    pub choices: Vec<Choice>,
    pub(super) panel: Panel,
}

impl Menu {
    pub fn new(title: impl Into<SharedString>) -> Self {
        Self {
            view: PanelView {
                title: title.into(),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    pub fn item(&mut self, label: impl Into<SharedString>, action: impl FnOnce(&Inner) + 'static) {
        self.choice(label, "", false, action)
    }
    pub fn choice(
        &mut self,
        label: impl Into<SharedString>,
        hint: impl Into<SharedString>,
        danger: bool,
        action: impl FnOnce(&Inner) + 'static,
    ) {
        let hint = hint.into();
        self.view.choice_hints += i32::from(!hint.is_empty());
        self.choices.push(Choice {
            label: label.into(),
            hint,
            danger,
            ..Default::default()
        });
        self.panel
            .actions
            .push(ChoiceAction::Run(Box::new(move |i, _| action(i))));
    }

    pub(super) fn image(&mut self, label: &str, hint: &str, picture: Picture) {
        self.view.choice_hints += 1;
        self.view.choice_previews += 1;
        self.choices.push(Choice {
            label: label.into(),
            hint: hint.into(),
            preview: true,
            ..Default::default()
        });
        self.panel.actions.push(ChoiceAction::Image(picture));
    }
    pub fn input(
        &mut self,
        prompt: &str,
        initial: &str,
        submit: &str,
        action: impl FnOnce(&Inner, String) + 'static,
    ) {
        self.view.prompt = prompt.into();
        self.initial = initial.into();
        self.view.submit_label = submit.into();
        self.panel.submit = Some(Box::new(action));
    }
    pub fn show(mut self, inner: &Inner) {
        // Bind directory choices to the exact input they were returned for.
        if self.view.people_search {
            self.panel.people_query = Some(self.initial.clone());
        }
        if !self.choices.is_empty() {
            self.view.choices = ModelRc::new(VecModel::from(self.choices));
        }
        inner.state.borrow_mut().panel = Some(self.panel);
        inner.publish_panel(self.view, self.initial);
    }

    /// Append without moving a result under the pointer or resetting the input.
    pub(super) fn append_search(self, inner: &Inner, available: bool) {
        let Some(ui) = inner.ui.upgrade() else { return };
        let mut view = ui.get_panel_view();
        if view.search_term.is_empty() {
            return;
        }
        if !self.choices.is_empty() {
            let Some(panel) = &mut inner.state.borrow_mut().panel else {
                return;
            };
            panel.actions.extend(self.panel.actions);
            view.choice_hints += self.view.choice_hints;
            view.choice_previews += self.view.choice_previews;
            let choices = view.choices.iter().chain(self.choices).collect::<Vec<_>>();
            view.choices = ModelRc::new(VecModel::from(choices));
        }
        view.info = match (available, view.choices.row_count()) {
            (false, 0) => "No loaded matches. Server search unavailable.".into(),
            (false, _) => "Showing loaded messages. Server search unavailable.".into(),
            (true, 0) => "No messages found. Try a different phrase.".into(),
            (true, 1) => "1 result".into(),
            (true, n) => format!("{n} results").into(),
        };
        ui.set_panel_view(view);
    }
}

impl Inner {
    pub(super) fn submit_menu(&self) {
        self.invoke_menu(None);
    }

    pub(super) fn invoke_menu(&self, index: Option<i32>) {
        if self.is_closing() || self.applying.get() {
            return;
        }
        let Some(ui) = self.ui.upgrade() else { return };
        if index == Some(0) && ui.get_paste_pending() && ui.get_panel_view().pasted.row_count() > 0
        {
            return;
        }
        if index.is_some() && ui.get_choices().row_count() == 0 {
            return;
        }
        let input = if index.is_none() {
            ui.get_value().to_string()
        } else {
            String::new()
        };
        let (panel, action) = {
            let mut state = self.state.borrow_mut();
            let Some(panel) = state.panel.as_mut() else {
                return;
            };
            if panel
                .people_query
                .as_deref()
                .is_some_and(|query| ui.get_value() != query)
            {
                return;
            }
            let action = match index {
                Some(i) if (0..panel.actions.len() as i32).contains(&i) => {
                    if let Some(image) = panel.image(i).cloned() {
                        drop(state);
                        self.open_preview(image, false);
                        return;
                    }
                    let ChoiceAction::Run(action) = panel.actions.swap_remove(i as usize) else {
                        unreachable!()
                    };
                    action
                }
                None => {
                    let Some(submit) = panel.submit.take() else {
                        return;
                    };
                    submit
                }
                _ => return,
            };
            (state.panel.take().unwrap(), action)
        };
        self.close_panel();
        if !self
            .state
            .borrow()
            .app
            .login()
            .is_some_and(|login| panel.current(login))
        {
            self.notice
                .show("Conversation changed. Open the menu again.");
            return;
        }
        // Release unchosen handlers before the selected one takes shared input.
        drop(panel);
        action(self, input);
    }

    pub(super) fn menu(&self, token: &str, title: impl Into<SharedString>) -> Menu {
        let mut menu = Menu::new(title);
        menu.panel.guard = Some(self.destination(token));
        menu
    }

    pub(super) fn confirm(
        &self,
        token: &str,
        title: &str,
        info: impl Into<SharedString>,
        label: &str,
        action: impl FnOnce(&Inner) + 'static,
    ) {
        let mut menu = self.menu(token, title);
        menu.view.info = info.into();
        menu.choice(label, "", true, action);
        menu.item("Cancel", |_| {});
        menu.show(self);
    }

    pub(super) fn destination(&self, token: &str) -> operations::Destination {
        self.state.borrow().app.destination(token)
    }

    pub(super) fn sidebar_lookup<T: Send + 'static>(
        &self,
        room: &str,
        section: &str,
        title: &str,
        work: Operation<T>,
        done: impl FnOnce(&Inner, T) + 'static,
    ) {
        let mut loading = self.menu(room, title);
        loading.view.section = section.into();
        loading.view.info = "Loading…".into();
        loading.show(self);
        if !self.run_action(work, move |i, result| match result {
            Ok(value) => done(i, value),
            Err(_) => {
                i.room_menu(None);
                i.notice.show("Could not load conversation details.");
            }
        }) {
            self.room_menu(None);
        }
    }

    pub(super) fn api<T: Send + 'static>(
        &self,
        work: Operation<T>,
        done: impl FnOnce(&Inner, T) + 'static,
    ) {
        self.run_action(work, move |i, result| match result {
            Ok(value) => done(i, value),
            Err(_) => i
                .notice
                .show("Talk could not confirm the action. Refresh before trying again."),
        });
    }

    // A local jump or closing a view also supersedes an in-flight lookup.
    pub(super) fn next_lookup(&self) -> u64 {
        let ticket = self.lookup.get().wrapping_add(1);
        self.lookup.set(ticket);
        ticket
    }

    pub(super) fn run_action<T: Send + 'static>(
        &self,
        work: Operation<T>,
        done: impl FnOnce(&Inner, Result<T, Failure>) + 'static,
    ) -> bool {
        let action = work.action();
        let state = self.state.borrow();
        let Some(login) = state.app.login().filter(|_| !state.closing) else {
            return false;
        };
        let generation = login.generation;
        let lookup = matches!(action, Action::Lookup).then(|| self.next_lookup());
        let uploading = matches!(action, Action::Transfer(_));
        let transfer =
            (uploading || matches!(action, Action::FileRead(_))).then(|| self.transfer.get());
        let weak = self.me.clone();
        let refresh = move || {
            if let Some(inner) = weak.upgrade()
                && inner.state.borrow().current(generation)
            {
                inner.changed();
            }
        };
        let weak = self.me.clone();
        let finished = move |result: Result<T, Failure>| {
            let Some(inner) = weak.upgrade() else { return };
            if !inner.state.borrow().current(generation) {
                return;
            };
            if result.as_ref().is_err_and(Failure::is_auth) {
                inner.reject_login(generation);
                return;
            }
            if transfer.is_some_and(|ticket| ticket != inner.transfer.get()) {
                if uploading {
                    inner.changed();
                }
            } else if lookup.is_none_or(|ticket| ticket == inner.lookup.get()) {
                done(&inner, result);
            }
        };
        let started = login.run(work, refresh, finished);
        drop(state);
        if started.is_err() {
            if transfer.is_some()
                && let Some(ui) = self.ui.upgrade()
            {
                ui.set_attaching(false);
            }
            self.notice.show("Talk is busy. Please try again.");
        }
        started.is_ok()
    }

    pub(super) fn changed(&self) {
        let result = self.state.borrow_mut().app.refresh_after_write(self.now());
        self.read_result(result);
    }

    pub(super) fn save_setting(&self, key: &'static str, value: String) {
        let Some(ui) = self.ui.upgrade() else { return };
        let preferences = ui.global::<crate::Preferences>();
        if self.applying.get() || self.is_closing() || preferences.get_saving() {
            return;
        }
        let _ = self.sync_draft_from_ui(&ui);
        let mut state = self.state.borrow_mut();
        let Some(generation) = state.app.login().map(|l| l.generation) else {
            return;
        };
        let started = state.app.save_setting(key, value);
        drop(state);
        match started {
            Ok(changes) => {
                preferences.set_save_error(Default::default());
                self.publish_changes(generation, changes, false);
            }
            Err(error) => {
                self.publish_capabilities();
                if error != crate::driver::Refusal::StaleHandle {
                    self.notice.show("Could not save Talk settings.");
                }
            }
        }
    }

    pub(super) fn diagnostics(&self) {
        let Some(ui) = self.ui.upgrade() else { return };
        let state = self.state.borrow();
        let Some(login) = state.app.login().filter(|_| !state.closing) else {
            return;
        };
        let core = login.session();
        // Only fixed labels, build metadata, flags and durations are copyable.
        let revision = crate::logging::revision();
        let log = crate::logging::location();
        let media = cfg!(native_media);
        let push = if login.push_connected() {
            "connected"
        } else if core
            .capabilities()
            .is_some_and(|c| c.push_websocket_endpoint.is_some())
        {
            "disconnected"
        } else {
            "unavailable"
        };
        let post = login.last_post().map_or_else(
            || "none".into(),
            |(elapsed, ok)| {
                format!(
                    "{} ms ({})",
                    elapsed.as_millis(),
                    if ok { "OK" } else { "failed" }
                )
            },
        );
        let info = format!(
            "Talk Native {} ({revision}) · {} / {}\nStorage: {} · ready: {} · fresh history: {}\nPush: {push} · hint received: {}\nPoll interval: {} s · retry: {}\nLast message POST: {post}\nNative media: {media} · Log: {log}",
            env!("CARGO_PKG_VERSION"),
            std::env::consts::OS,
            std::env::consts::ARCH,
            if ui.global::<crate::Preferences>().get_temporary() {
                "memory only"
            } else {
                "saved profile"
            },
            login.ready,
            core.fresh_loaded(),
            login.push_received(),
            login.poll_interval().as_secs(),
            login.retry_active()
        );
        drop(core);
        drop(state);
        let mut panel = Menu::new("Diagnostics");
        panel.view.info = (&info).into();
        panel.item("Copy diagnostics", move |i| i.copy_text(&info));
        if crate::logging::detailed() {
            panel.item("Mark issue time", |i| {
                i.notice.show(if crate::logging::mark_issue() {
                    "Issue time queued in the local log."
                } else {
                    "Could not mark the issue. Check the local log and try again."
                });
            });
        }
        panel.show(self);
    }

    pub(super) fn copy_text(&self, value: &str) {
        if let Some(ui) = self.ui.upgrade()
            && ui.window().is_visible()
            && !ui.get_backgrounded()
        {
            ui.invoke_copy_text(value.into());
        }
    }
}
