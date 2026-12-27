//! Shared items come from the room index, independently of loaded chat history.
use super::{commands::Menu, coordinator::Inner};
use crate::{
    SharedTab,
    models::{self, text},
};
use std::rc::Rc;
use talk_api::Message;
use talk_core::application::operations::{self, SharedCursor, SharedPage};

#[derive(Clone, Copy)]
struct Category {
    tab: SharedTab,
    title: &'static str,
    kind: Option<&'static str>,
}

impl Inner {
    fn shared_menu(&self, room: &str, title: &str, tab: SharedTab) -> Menu {
        let mut menu = self.menu(room, title);
        menu.view.section = "shared".into();
        menu.view.shared_tab = tab;
        menu
    }

    fn category_menu(&self, room: &str, category: Category) -> Menu {
        let mut menu = self.shared_menu(room, category.title, category.tab);
        if category.tab == SharedTab::More {
            menu.view.shared_kind = category.kind.unwrap_or_default().into();
        }
        menu
    }

    fn permissions_ready(&self) -> bool {
        self.state
            .borrow()
            .app
            .login()
            .is_some_and(|login| login.ready && login.session().capabilities().is_some())
    }

    pub(super) fn browse_shared(&self, tab: SharedTab) {
        self.refresh_shared(tab, "");
    }

    pub(super) fn refresh_shared(&self, tab: SharedTab, selected_kind: &str) {
        if !self.permissions_ready() {
            return;
        }
        let (title, kind) = match tab {
            SharedTab::Recent => {
                if !self
                    .session()
                    .is_some_and(|s| s.borrow().supports("rich-object-list-media"))
                {
                    return self.local_shares();
                }
                ("Recently shared", None)
            }
            SharedTab::Files => ("Documents and files", Some("file")),
            SharedTab::Media => ("Photos and videos", Some("media")),
            SharedTab::More => {
                let Some(room) = self.current_token() else {
                    return;
                };
                let mut menu = self.shared_menu(&room, "More shared items", tab);
                for (title, kind) in [
                    ("Links", "link"),
                    ("Voice messages", "voice"),
                    ("Audio files", "audio"),
                    ("Call recordings", "recording"),
                    ("Polls", "poll"),
                    ("Pinned messages", "pinned"),
                    ("Locations", "location"),
                    ("Deck cards", "deckcard"),
                    ("Other items", "other"),
                ] {
                    let category = Category {
                        tab,
                        title,
                        kind: Some(kind),
                    };
                    if kind == selected_kind {
                        return self.shared_page(category, SharedCursor::default());
                    }
                    menu.item(title, move |i| {
                        i.shared_page(category, SharedCursor::default())
                    });
                }
                return menu.show(self);
            }
        };
        self.shared_page(Category { tab, title, kind }, SharedCursor::default());
    }

    // Older servers need no extra request. Explain the scope of this
    // fallback and keep the category tabs available for explicit lookups.
    fn local_shares(&self) {
        let Some(room) = self.current_token() else {
            return;
        };
        let mut m = self.shared_menu(&room, "Recent attachments", SharedTab::Recent);
        m.view.info = "From loaded messages only. Browse by type for older items.".into();
        {
            let state = self.state.borrow();
            let Some(login) = state.app.login() else {
                return;
            };
            let core = login.session();
            let target = state.app.target().unwrap_or_default();
            for (msg, file) in core
                .timeline()
                .rows()
                .iter()
                .rev()
                .filter(|msg| !msg.deleted)
                .flat_map(|msg| msg.file_parameters().map(move |file| (msg, file)))
                .take(25)
            {
                let image = state.app.message_picture(target, &msg.id, Some(&file.id));
                add_shared(&mut m, msg, &file.label, image);
                m.panel.results = true;
            }
        }
        m.show(self);
    }

    fn shared_page(&self, category: Category, cursor: SharedCursor) {
        if !self.permissions_ready() {
            return;
        }
        let Some(room) = self.current_token() else {
            return;
        };
        let mut loading = self.category_menu(&room, category);
        loading.view.info = "Loading…".into();
        loading.show(self);
        let work = operations::shared_items(self.destination(&room), category.kind, cursor);
        let failed = move |i: &Inner| {
            if category.tab == SharedTab::Recent {
                return i.local_shares();
            }
            let Some(room) = i.current_token() else {
                return;
            };
            let mut menu = i.category_menu(&room, category);
            menu.view.info = "Could not load shared items.".into();
            menu.item("Reload latest items", move |i| {
                i.shared_page(category, SharedCursor::default())
            });
            menu.show(i);
        };
        if !self.run_action(work, move |i, result| match result {
            Ok(page) => i.shared_batch(category, Rc::new(page), 0),
            Err(_) => failed(i),
        }) {
            failed(self);
        }
    }

    fn shared_batch(&self, category: Category, page: Rc<SharedPage>, batch: usize) {
        let Some(room) = self.current_token() else {
            return;
        };
        let mut m = self.category_menu(&room, category);
        m.panel.results = true;
        if batch > 0 {
            let previous = page.clone();
            m.item("Previous items", move |i| {
                i.shared_batch(category, previous, batch - 1)
            });
        } else if let Some(newer) = page.newer.clone() {
            m.item("Newer items", move |i| i.shared_page(category, newer));
        }
        let start = m.choices.len();
        let more = {
            let state = self.state.borrow();
            let Some(login) = state.app.login() else {
                return;
            };
            let core = login.session();
            let (items, more) = page.items(&core, batch);
            for item in items {
                match item {
                    operations::SharedItem::Message(message) => {
                        m.message_result(message, &text::preview(&models::display_body(message)))
                    }
                    operations::SharedItem::File(message, file, image) => {
                        add_shared(&mut m, message, &file.label, image)
                    }
                }
            }
            more
        };
        if m.choices.len() == start {
            m.view.info = if page.newer.is_some() && page.older.is_none() && !more {
                "No older items"
            } else {
                "No shared items on this page"
            }
            .into();
        }
        if more {
            m.item("Next items", move |i| {
                i.shared_batch(category, page, batch + 1)
            });
        } else if let Some(older) = page.older.clone() {
            m.item("Older items", move |i| i.shared_page(category, older));
        }
        m.show(self);
    }
}

fn add_shared(
    menu: &mut Menu,
    message: &Message,
    label: &str,
    image: Option<talk_core::application::Picture>,
) {
    let label = models::attachment_label(label);
    if let Some(picture) = image.filter(|p| !p.is_video() || cfg!(native_media)) {
        let hint = text::result_details(&message.author_display_name, message.timestamp);
        menu.image(label, &hint, picture);
    } else {
        menu.message_result(message, label);
    }
}
