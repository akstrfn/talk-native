use std::cell::RefCell;
use std::pin::Pin;
use std::rc::Rc;

use chrono::{Local, NaiveDate, TimeZone};
use i_slint_backend_testing::init_no_event_loop;
use slint::private_unstable_api::re_exports::{ModelChangeListener, ModelChangeListenerBox};
use slint::{ComponentHandle, Model, StyledText};
use talk_api::{
    Conversation, ConversationList, Message, MessagePage, MessageParameter, MessageReference,
    NotificationLevel, Poll,
};
use talk_core::rooms::RoomFilter;
use talk_core::session::{
    AccountIdentity, Completion, Failure, RequestHandle, SelectOutcome, Session, Update,
};
use talk_core::timeline::ListDelta;

use super::*;

type SessionRef = Rc<RefCell<Session>>;

fn session_ref(user: &str) -> SessionRef {
    Rc::new(RefCell::new(Session::new(AccountIdentity {
        profile_id: "profile-models".to_owned(),
        generation: 1,
        user_id: user.to_owned(),
    })))
}

fn local_ts(year: i32, month: u32, day: u32, hour: u32, minute: u32) -> i64 {
    Local
        .with_ymd_and_hms(year, month, day, hour, minute, 0)
        .single()
        .expect("synthetic local time")
        .timestamp()
}

fn room(token: &str, activity: i64) -> Conversation {
    let mut value = Conversation::default();
    value.token = token.to_owned();
    value.id = token.to_owned();
    value.display_name = token.to_owned();
    value.last_activity = Some(activity);
    value.can_leave_conversation = true;
    value.permissions = 128;
    value.lobby_state = "0".to_owned();
    value.is_sensitive = false;
    value
}

fn base_message(token: &str, id: &str, text: &str, timestamp: i64) -> Message {
    let mut value = Message::default();
    value.id = id.to_owned();
    value.conversation_token = token.to_owned();
    value.text = text.to_owned();
    value.actor_type = "users".to_owned();
    value.author_id = "alice".to_owned();
    value.author_display_name = "Alice".to_owned();
    value.message_type = "comment".to_owned();
    value.is_replyable = true;
    value.timestamp = Some(timestamp);
    value
}

fn parent(id: &str, author: &str, text: &str) -> Box<MessageReference> {
    let mut value = MessageReference::default();
    value.id = id.to_owned();
    value.author_display_name = author.to_owned();
    value.text = text.to_owned();
    Box::new(value)
}

fn file_parameter(
    name: &str,
    label: &str,
    id: &str,
    mimetype: &str,
    size: Option<i64>,
) -> MessageParameter {
    let mut value = MessageParameter::default();
    value.name = name.to_owned();
    value.parameter_type = "file".to_owned();
    value.id = id.to_owned();
    value.label = label.to_owned();
    value.mimetype = mimetype.to_owned();
    value.size = size;
    value
}

fn poll(id: &str, question: &str) -> Poll {
    let mut value = Poll::default();
    value.id = id.to_owned();
    value.question = question.to_owned();
    value
}

fn rooms_snapshot(session: &mut Session, rooms: Vec<Conversation>) -> Update {
    let effect = session.begin_rooms_refresh().expect("rooms effect");
    let handle = effect.handle().clone();
    let mut list = ConversationList::default();
    list.conversations = rooms;
    match session.finish_rooms(&handle, Ok::<_, Failure>(list)) {
        Completion::Applied(update) => update,
        Completion::Stale => panic!("rooms request was stale"),
    }
}

fn select_room(session: &mut Session, token: &str) -> RequestHandle {
    select_room_warm(session, token).0
}

fn select_room_warm(session: &mut Session, token: &str) -> (RequestHandle, bool) {
    match session.select(token) {
        SelectOutcome::Selected(selection) => (
            selection.effect.expect("history effect").handle().clone(),
            selection.warm,
        ),
        SelectOutcome::AlreadyActive => panic!("room was already active"),
        SelectOutcome::Unavailable => panic!("room was unavailable"),
    }
}

fn finish_history(session: &mut Session, handle: &RequestHandle, messages: Vec<Message>) -> Update {
    let mut page = MessagePage::default();
    page.messages = messages;
    match session.finish_page(handle, Ok::<_, Failure>(page)) {
        Completion::Applied(update) => update,
        Completion::Stale => panic!("history request was stale"),
    }
}

fn apply_poll(session: &SessionRef, messages: Vec<Message>) -> Update {
    let mut core = session.borrow_mut();
    let handle = poll_handle(&mut core);
    finish_poll(&mut core, &handle, messages)
}

fn poll_handle(session: &mut Session) -> RequestHandle {
    session
        .request_poll()
        .expect("poll effect")
        .handle()
        .clone()
}

fn finish_poll(session: &mut Session, handle: &RequestHandle, messages: Vec<Message>) -> Update {
    let mut page = MessagePage::default();
    page.messages = messages;
    match session.finish_page(handle, Ok::<_, Failure>(page)) {
        Completion::Applied(update) => update,
        Completion::Stale => panic!("poll request was stale"),
    }
}

fn older_handle(session: &mut Session) -> RequestHandle {
    session
        .request_older()
        .expect("older effect")
        .handle()
        .clone()
}

fn finish_older(session: &mut Session, handle: &RequestHandle, messages: Vec<Message>) -> Update {
    let mut page = MessagePage::default();
    page.messages = messages;
    match session.finish_page(handle, Ok::<_, Failure>(page)) {
        Completion::Applied(update) => update,
        Completion::Stale => panic!("older request was stale"),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Change {
    Reset,
    Added(usize, usize),
    Removed(usize, usize),
    Changed(usize),
}

#[derive(Clone)]
struct Recorder {
    log: Rc<RefCell<Vec<Change>>>,
    session: Option<SessionRef>,
    probe: Option<Rc<dyn Fn()>>,
}

impl Recorder {
    fn record(&self, change: Change) {
        if let Some(probe) = &self.probe {
            probe();
        }
        if let Some(session) = &self.session {
            let _ = session.borrow().timeline().len();
        }
        self.log.borrow_mut().push(change);
    }
}

impl ModelChangeListener for Recorder {
    fn row_changed(self: Pin<&Self>, row: usize) {
        self.record(Change::Changed(row));
    }

    fn row_added(self: Pin<&Self>, index: usize, count: usize) {
        self.record(Change::Added(index, count));
    }

    fn row_removed(self: Pin<&Self>, index: usize, count: usize) {
        self.record(Change::Removed(index, count));
    }

    fn reset(self: Pin<&Self>) {
        self.record(Change::Reset);
    }
}

struct Watch {
    log: Rc<RefCell<Vec<Change>>>,
    _listener: ModelChangeListenerBox<Recorder>,
}

impl Watch {
    fn take(&self) -> Vec<Change> {
        std::mem::take(&mut *self.log.borrow_mut())
    }
}

fn watch_with_probe<M: Model>(
    model: &M,
    session: Option<SessionRef>,
    probe: Option<Rc<dyn Fn()>>,
) -> Watch {
    let log = Rc::new(RefCell::new(Vec::new()));
    let listener = ModelChangeListenerBox::new(Recorder {
        log: log.clone(),
        session,
        probe,
    });
    let peer = listener.as_ref().model_peer();
    model.model_tracker().attach_peer(peer);
    Watch {
        log,
        _listener: listener,
    }
}

fn watch<M: Model>(model: &M, session: Option<SessionRef>) -> Watch {
    watch_with_probe(model, session, None)
}

fn room_probe(model: &Rc<RoomModel>) -> Rc<dyn Fn()> {
    let model = model.clone();
    Rc::new(move || {
        let count = model.row_count();
        assert!(model.row_data(count).is_none());
        for row in 0..count {
            let channel = model
                .row_data(row)
                .expect("every advertised room row must be readable");
            if channel.token.is_empty() {
                assert!(channel.title.is_empty());
                assert!(channel.initials.is_empty());
                assert!(channel.preview.is_empty());
                assert_eq!(channel.unread, 0);
                assert!(!channel.favourite);
                assert!(!channel.mention);
                assert!(!channel.in_call);
                assert!(!channel.muted);
            }
        }
    })
}

fn message_probe(model: &Rc<MessageModel>) -> Rc<dyn Fn()> {
    let model = model.clone();
    Rc::new(move || {
        let count = model.row_count();
        assert!(model.row_data(count).is_none());
        for row in 0..count {
            let post = model
                .row_data(row)
                .expect("every advertised message row must be readable");
            if post.key.is_empty() {
                assert!(post.body.is_empty());
                assert!(post.quote.is_empty());
                assert!(!post.actionable);
                assert!(!post.editable);
                assert!(!post.own);
                assert_eq!(post.cards.row_count(), 0);
                assert_eq!(post.reactions.row_count(), 0);
                assert_eq!(post.pending_poll.as_str(), "");
            }
        }
    })
}

fn room_events(delta: &ListDelta) -> Vec<Change> {
    assert!(!delta.reset);
    delta
        .changes
        .iter()
        .map(|change| match change {
            ListChange::Remove { at, count } => Change::Removed(*at, *count),
            ListChange::Insert { at, ids } => Change::Added(*at, ids.len()),
            ListChange::Update { at, .. } => Change::Changed(*at),
        })
        .collect()
}

#[test]
fn text_and_date_helpers_match_reference() {
    assert_eq!(text::initials("  élise   de  la   forêt "), "ÉF");
    assert_eq!(text::initials("😃　room"), "😃R");
    assert_eq!(text::initials(" \t "), "");
    assert_eq!(
        text::simplified(" \t space\n\n in\u{00a0}between\u{3000}"),
        "space in between"
    );
    assert_eq!(text::size_label(-1), "");
    assert_eq!(text::size_label(0), "0 bytes");
    assert_eq!(text::size_label(1), "1 byte");
    assert_eq!(text::size_label(1023), "1023 bytes");
    assert_eq!(text::size_label(1024), "1.00 KiB");
    assert_eq!(text::size_label(1536), "1.50 KiB");
    assert_eq!(text::size_label(1024 * 1024), "1.00 MiB");
    assert_eq!(text::size_label(1024 * 1024 * 1024), "1.00 GiB");

    let now = local_ts(2025, 1, 5, 10, 0);
    let same_day = local_ts(2025, 1, 5, 9, 30);
    assert_eq!(text::stamp(Some(same_day), now), "09:30");
    let previous_day = local_ts(2025, 1, 4, 10, 0);
    assert_eq!(text::stamp(Some(previous_day), now), "04 Jan");
    assert_eq!(text::stamp(None, now), "");
    assert_eq!(
        text::local_date(Some(same_day)),
        Some(NaiveDate::from_ymd_opt(2025, 1, 5).expect("valid date"))
    );
    assert_eq!(text::local_date(None), None);

    let summer = NaiveDate::from_ymd_opt(2025, 6, 8).expect("valid date");
    let new_year = NaiveDate::from_ymd_opt(2026, 1, 1).expect("valid date");
    assert_eq!(text::day_label(summer, new_year), "Sunday, 08 June 2025");
    assert_eq!(text::day_label(new_year, new_year), "Today");
    assert_eq!(
        text::day_label(
            NaiveDate::from_ymd_opt(2025, 12, 31).expect("valid date"),
            new_year
        ),
        "Yesterday"
    );

    assert_eq!(
        text::rich_text("**hello**"),
        StyledText::from_markdown("**hello**").expect("valid markdown")
    );
    assert_eq!(
        text::rich_text("plain"),
        StyledText::from_plain_text("plain")
    );
    assert!(StyledText::from_markdown("<u>*</u>*").is_err());
    assert_eq!(
        text::rich_text("<u>*</u>*"),
        StyledText::from_plain_text("<u>*</u>*")
    );
}

#[test]
fn chat_markdown_preserves_spacing_lists_and_link_boundaries() {
    for code in [
        "    https://example.test",
        "```\nhttps://example.test\n  ```",
        "`a\n> b\n# c\n---\nd`",
        "Unmatched `\n```\n[open](https://code.test)\n```",
    ] {
        assert_eq!(text::rich_text(code), StyledText::from_plain_text(code));
    }
    for (body, expected) in [
        (
            "See [\n```\nsample\n```\n](https://example.test)",
            "See [\n\n\u{a0}\u{a0}` sample `\n\n](<https://example.test>)",
        ),
        (
            "## Notes\n\n> See https://docs.test",
            "**Notes**\n\u{a0}\n▎ See <https://docs.test>",
        ),
        (
            "Before\n\n---\n\nAfter",
            "Before\n\u{a0}\n────────\n\u{a0}\nAfter",
        ),
        (
            "First\r\n~~~text\r\n  a\r\nb\r\n~~~\r\n_end_",
            "First\n\u{a0}\u{a0}`   a `\n\u{a0}\u{a0}` b `\n_end_",
        ),
        (
            "See https://docs.test\n\n```rust\nlet a = `url`;\n  https://code.test\n```\n\n**end**",
            "See <https://docs.test>\n\u{a0}\n\u{a0}\u{a0}`` let a = `url`; ``\n\u{a0}\u{a0}`   https://code.test `\n\u{a0}\n**end**",
        ),
        (
            "    https://code.test\n\nSee https://docs.test",
            "\u{a0}\u{a0}` https://code.test `\n\u{a0}\nSee <https://docs.test>",
        ),
        ("**Plan**\n\n  Next", "**Plan**\n\u{a0}\n\u{a0} Next"),
        ("- one\n  - two", "- one\n  - two"),
        ("**https://example.test/a**", "**<https://example.test/a>**"),
        ("<https://example.test/>", "<https://example.test/>"),
        ("https://example.test/~", "<https://example.test/~>"),
        ("www.chat.test", "<https://www.chat.test>"),
        ("{www.chat.test/path}", "{<https://www.chat.test/path>}"),
        (
            "Read (www.example.test/a_(b)), then https://www.other.test.",
            "Read (<https://www.example.test/a_(b)>), then <https://www.other.test>.",
        ),
        (
            "`www.code.test` a@www.mail.test ftp://www.files.test www.test@other.test",
            "`www.code.test` a@www.mail.test ftp://www.files.test www.test@other.test",
        ),
        ("1. first\n2. next", "1. first\n2. next"),
        (
            "See (https://example.test/a_(b)), HTTP://other.test/x_y?q=1&b=2.",
            "See (<https://example.test/a_(b)>), <HTTP://other.test/x_y?q=1&b=2>.",
        ),
        (
            "`https://code.test` [docs](https://docs.test) https://chat.test",
            "`https://code.test` [docs](https://docs.test) <https://chat.test>",
        ),
        (
            "https://user:pass@example.test file:///tmp/x nothttps://example.test",
            "https://user:pass@example.test file:///tmp/x nothttps://example.test",
        ),
    ] {
        assert_eq!(
            text::rich_text(body),
            StyledText::from_markdown(expected).unwrap(),
            "{body}"
        );
    }
}

#[test]
fn channel_projection_sensitive_preview_and_room_deltas() {
    let session = session_ref("alice");
    let models = Models::new(session.clone());
    let watch = watch(&*models.rooms, Some(session.clone()));

    let activity = local_ts(2001, 2, 3, 10, 0);
    let mut one = room("one", activity);
    one.display_name = "Équipe produit".to_owned();
    one.description = "Réunion".to_owned();
    one.room_type = 1;
    one.status = "dnd".into();
    one.status_message = "In a meeting".into();
    one.status_clear_at = Some(activity);
    assert_eq!(
        room_subtitle(&one, activity - 1),
        "Do not disturb · In a meeting"
    );
    assert_eq!(room_subtitle(&one, activity), "Do not disturb");
    assert_eq!(
        status_text("away", "☕", "Back\nsoon"),
        "Away · ☕ Back soon"
    );
    assert_eq!(status_text("", "", "Working"), "Working");
    one.room_type = 2;
    assert_eq!(room_subtitle(&one, activity - 1), "Réunion");
    one.last_message_preview = format!("  Hello\n {}!", "😃".repeat(10_000));
    let preview = channel_row(&session.borrow(), &one, activity).preview;
    assert_eq!(preview.chars().count(), 180);
    assert!(preview.starts_with("Hello 😃") && preview.ends_with('…'));
    one.last_message_preview = "  Hello\n world ".to_owned();
    one.is_favorite = true;
    one.has_active_call = true;
    one.has_unread_mention = true;
    one.notification_level = NotificationLevel::Never;
    let mut two = room("two", local_ts(2001, 2, 3, 11, 0));
    two.display_name = "Team".to_owned();
    two.unread_message_count = 2;
    let mut secret = room("secret", local_ts(2001, 2, 3, 12, 0));
    secret.is_sensitive = true;
    secret.last_message_preview = "private".to_owned();

    let update = rooms_snapshot(
        &mut session.borrow_mut(),
        vec![two.clone(), one.clone(), secret.clone()],
    );
    assert_eq!(room_events(&update.rooms), vec![Change::Added(0, 3)]);
    models.apply_rooms(update.rooms);
    assert_eq!(watch.take(), vec![Change::Added(0, 3)]);

    assert_eq!(models.rooms.row_count(), 3);
    let favorite = models.rooms.row_data(0).expect("favorite row");
    assert_eq!(favorite.token.as_str(), "one");
    assert_eq!(favorite.title.as_str(), "Équipe produit");
    assert_eq!(favorite.initials.as_str(), "ÉP");
    assert_eq!(favorite.preview.as_str(), "Hello world");
    assert_eq!(favorite.stamp.as_str(), "03 Feb");
    assert_eq!(favorite.unread, 0);
    assert!(!models.rooms.unread_at(0));
    assert!(models.rooms.unread_at(2));
    assert!(!models.rooms.unread_at(3));
    assert!(favorite.favourite);
    assert!(favorite.mention);
    assert!(favorite.in_call);
    assert!(favorite.muted);
    assert_eq!(models.rooms.row_data(2).expect("two row").unread, 2);
    let sensitive = models.rooms.row_data(1).expect("secret row");
    assert_eq!(sensitive.token.as_str(), "secret");
    assert_eq!(sensitive.preview.as_str(), "");

    let history_handle = select_room(&mut session.borrow_mut(), "secret");
    let update = finish_history(
        &mut session.borrow_mut(),
        &history_handle,
        vec![base_message(
            "secret",
            "20",
            "still private",
            local_ts(2001, 2, 3, 13, 0),
        )],
    );
    assert!(!update.rooms.is_empty());
    models.apply_update(&update);
    assert_eq!(
        watch.take(),
        room_events(&update.rooms),
        "sensitive summary update should still notify the room row"
    );
    let sensitive = models.rooms.row_data(1).expect("secret row after summary");
    assert_eq!(sensitive.preview.as_str(), "");
    assert_eq!(sensitive.unread, 0);

    let update = session.borrow_mut().set_room_filter(RoomFilter::Unread, "");
    assert_eq!(watch.take(), vec![]);
    models.apply_rooms(update.rooms);
    assert_eq!(watch.take(), vec![Change::Removed(0, 2)]);
    assert_eq!(models.rooms.row_count(), 1);
    assert_eq!(
        models
            .rooms
            .row_data(0)
            .expect("unread room")
            .token
            .as_str(),
        "two"
    );

    let update = session.borrow_mut().set_room_filter(RoomFilter::All, "");
    models.apply_rooms(update.rooms);
    assert_eq!(watch.take(), vec![Change::Added(0, 2)]);

    let update = session
        .borrow_mut()
        .set_room_filter(RoomFilter::All, "ÉQUIPE");
    models.apply_rooms(update.rooms);
    assert_eq!(watch.take(), vec![Change::Removed(1, 2)]);
    assert_eq!(models.rooms.row_count(), 1);
    assert_eq!(
        models
            .rooms
            .row_data(0)
            .expect("searched row")
            .token
            .as_str(),
        "one"
    );
    let update = session.borrow_mut().set_room_filter(RoomFilter::All, "");
    models.apply_rooms(update.rooms);
    assert_eq!(watch.take(), vec![Change::Added(1, 2)]);

    let current_rooms: Vec<_> = {
        let session = session.borrow();
        ["one", "two", "secret"]
            .iter()
            .filter_map(|token| session.room(token).cloned())
            .collect()
    };
    assert_eq!(current_rooms.len(), 3);
    let update = rooms_snapshot(&mut session.borrow_mut(), current_rooms);
    assert!(update.rooms.is_empty());
    models.apply_rooms(update.rooms);
    assert_eq!(watch.take(), vec![]);
}

#[test]
fn room_deltas_mixed_and_reset_notify_in_order() {
    let session = session_ref("alice");
    let models = Models::new(session.clone());
    let watch = watch(&*models.rooms, Some(session.clone()));

    let mut b = room("b", 200);
    b.is_favorite = true;
    let mut a = room("a", 100);
    a.is_favorite = true;
    let c = room("c", 300);
    let mut d = room("d", 400);
    d.display_name = "D original".to_owned();
    d.last_message_preview = "old".to_owned();

    let update = rooms_snapshot(
        &mut session.borrow_mut(),
        vec![c.clone(), a.clone(), d.clone(), b.clone()],
    );
    models.apply_rooms(update.rooms);
    assert_eq!(watch.take(), vec![Change::Added(0, 4)]);

    let update = session
        .borrow_mut()
        .set_room_filter(RoomFilter::Favourites, "");
    models.apply_rooms(update.rooms);
    assert_eq!(watch.take(), vec![Change::Removed(2, 2)]);
    assert_eq!(models.rooms.row_count(), 2);

    let update = session.borrow_mut().set_room_filter(RoomFilter::All, "");
    models.apply_rooms(update.rooms);
    assert_eq!(watch.take(), vec![Change::Added(2, 2)]);

    let mut changed_d = d.clone();
    changed_d.display_name = "D changed".to_owned();
    changed_d.last_message_preview = "new".to_owned();
    let e = room("e", 500);
    let update = rooms_snapshot(
        &mut session.borrow_mut(),
        vec![e.clone(), changed_d.clone(), c.clone(), b.clone()],
    );
    assert_eq!(
        room_events(&update.rooms),
        vec![
            Change::Removed(1, 1),
            Change::Added(1, 1),
            Change::Changed(2)
        ]
    );
    models.apply_rooms(update.rooms);
    assert_eq!(
        watch.take(),
        vec![
            Change::Removed(1, 1),
            Change::Added(1, 1),
            Change::Changed(2)
        ]
    );
    assert_eq!(models.rooms.row_count(), 4);
    let rows: Vec<_> = (0..4)
        .map(|row| models.rooms.row_data(row).expect("row"))
        .collect();
    assert_eq!(rows[0].token.as_str(), "b");
    assert_eq!(rows[1].token.as_str(), "e");
    assert_eq!(rows[2].title.as_str(), "D changed");
    assert_eq!(rows[2].preview.as_str(), "new");
    assert_eq!(rows[3].token.as_str(), "c");

    let update = rooms_snapshot(
        &mut session.borrow_mut(),
        vec![c.clone(), changed_d.clone(), e.clone(), b.clone()],
    );
    assert!(update.rooms.is_empty());
    models.apply_rooms(update.rooms);
    assert_eq!(watch.take(), vec![]);

    models.apply_rooms(ListDelta {
        reset: true,
        changes: Vec::new(),
    });
    assert_eq!(
        watch.take(),
        vec![Change::Reset],
        "explicit nonempty room reset reloads content"
    );

    let _ignored = session
        .borrow_mut()
        .set_room_filter(RoomFilter::Favourites, "");
    models.apply_rooms(ListDelta {
        reset: true,
        changes: Vec::new(),
    });
    assert_eq!(watch.take(), vec![Change::Reset]);
    assert_eq!(models.rooms.row_count(), 1);
    assert_eq!(
        models
            .rooms
            .row_data(0)
            .expect("favorite after reset")
            .token
            .as_str(),
        "b"
    );

    let update = session.borrow_mut().set_room_filter(RoomFilter::All, "");
    models.apply_rooms(update.rooms);
    assert_eq!(watch.take(), vec![Change::Added(1, 3)]);
    models.clear();
    assert_eq!(watch.take(), vec![Change::Reset]);
    assert_eq!(models.rooms.row_count(), 0);
    models.clear();
    assert_eq!(watch.take(), vec![], "clearing an empty model is silent");
}

#[test]
fn message_deltas_mixed_and_identical_refresh_notify_in_order() {
    let session = session_ref("alice");
    let models = Models::new(session.clone());
    let watch = watch(&*models.messages, Some(session.clone()));

    let update = rooms_snapshot(&mut session.borrow_mut(), vec![room("R", 100)]);
    models.apply_rooms(update.rooms);

    let base = local_ts(2025, 6, 8, 10, 0);
    let mut one = base_message("R", "1", "one", base);
    one.author_id = "alice".to_owned();
    let two = base_message("R", "2", "two", base + 60);
    let three = base_message("R", "3", "three", base + 120);
    let history_handle = select_room(&mut session.borrow_mut(), "R");
    let update = finish_history(
        &mut session.borrow_mut(),
        &history_handle,
        vec![one, two, three],
    );
    models.apply_rows(update.rows);
    watch.take();

    let mut edit = base_message("R", "7", "", base + 300);
    edit.system_message = true;
    edit.system_message_type = "message_edited".to_owned();
    let mut edit_parent = parent("2", "Alice", "edited 2");
    edit_parent.timestamp = Some(base + 300);
    edit.parent = Some(edit_parent);
    let mut delete = base_message("R", "8", "", base + 300);
    delete.system_message = true;
    delete.system_message_type = "message_deleted".to_owned();
    delete.parent = Some(parent("1", "Alice", ""));
    let six = base_message("R", "6", "six", base + 180);

    let update = apply_poll(&session, vec![edit, delete, six]);
    assert!(!update.rows.reset);
    assert_eq!(
        update
            .rows
            .changes
            .iter()
            .map(|change| match change {
                ListChange::Remove { .. } => "remove",
                ListChange::Insert { .. } => "insert",
                ListChange::Update { .. } => "update",
            })
            .collect::<Vec<_>>(),
        vec!["remove", "insert", "update"]
    );
    models.apply_rows(update.rows);
    assert_eq!(
        watch.take(),
        vec![
            Change::Removed(0, 1),
            Change::Changed(0),
            Change::Added(2, 1),
            Change::Changed(0),
            Change::Changed(1),
        ]
    );
    assert_eq!(models.messages.row_count(), 3);
    let first = models.messages.row_data(0).expect("first row");
    assert_eq!(first.key.as_str(), "2");
    assert_eq!(first.body.as_str(), "edited 2 (edited)");
    assert_eq!(
        models.messages.row_data(1).expect("row 1").key.as_str(),
        "3"
    );
    let last = models.messages.row_data(2).expect("last row");
    assert_eq!(last.key.as_str(), "6");
    assert_eq!(last.body.as_str(), "six");
    assert_eq!(models.messages.row_data(3), None);

    let current = {
        let session = session.borrow();
        session.timeline().rows().to_vec()
    };
    let repeated = {
        let mut session = session.borrow_mut();
        let handle = session
            .request_history()
            .expect("history effect")
            .handle()
            .clone();
        finish_history(&mut session, &handle, current)
    };
    assert!(repeated.rows.is_empty());
    models.apply_rows(repeated.rows);
    assert_eq!(watch.take(), vec![], "identical refresh stays silent");

    models.apply_rows(ListDelta::default());
    assert_eq!(watch.take(), vec![]);
    models.apply_rows(ListDelta {
        reset: true,
        changes: Vec::new(),
    });
    assert_eq!(
        watch.take(),
        vec![Change::Reset],
        "explicit nonempty reset reloads rows"
    );
    assert_eq!(models.messages.row_count(), 3);

    let update = session.borrow_mut().invalidate();
    assert!(update.rows.reset);
    models.apply_rows(update.rows);
    assert_eq!(watch.take(), vec![Change::Reset]);
    assert_eq!(models.messages.row_count(), 0);
}

#[test]
fn message_grouping_unread_and_adjacent_invalidation() {
    let session = session_ref("reader");
    let models = Models::new(session.clone());
    let watch = watch(&*models.messages, Some(session.clone()));

    let update = rooms_snapshot(&mut session.borrow_mut(), vec![room("R", 100)]);
    models.apply_rooms(update.rooms);
    models.set_read_at_open("2");

    let day_one = local_ts(2025, 6, 8, 10, 0);
    let a = base_message("R", "1", "**hello**", day_one);
    let b = base_message("R", "2", "**hello**", day_one + 5 * 60);
    let c = base_message("R", "3", "**hello**", day_one + 6 * 60);
    let d = base_message("R", "4", "**hello**", day_one + 24 * 60 * 60);

    let history_handle = select_room(&mut session.borrow_mut(), "R");
    let update = finish_history(
        &mut session.borrow_mut(),
        &history_handle,
        vec![b.clone(), c.clone(), d.clone()],
    );
    models.apply_rows(update.rows);
    watch.take();

    assert_eq!(models.messages.row_count(), 3);
    let first = models.messages.row_data(0).expect("b");
    assert_eq!(first.key.as_str(), "2");
    assert!(!first.day.is_empty());
    assert_eq!(first.stamp.as_str(), "10:05");
    assert!(!first.own);
    assert!(!first.editable);
    assert!(first.actionable);
    let unread = models.messages.row_data(1).expect("c");
    assert_eq!(unread.key.as_str(), "3");
    assert!(unread.unread);
    assert!(!unread.grouped);
    let next_day = models.messages.row_data(2).expect("d");
    assert!(!next_day.day.is_empty());
    assert_eq!(models.messages.row_data(3), None);
    assert_eq!(
        (0..models.messages.row_count())
            .filter(|&row| models
                .messages
                .row_data(row)
                .is_some_and(|post| post.grouped))
            .count(),
        0
    );

    let older = older_handle(&mut session.borrow_mut());
    let update = finish_older(&mut session.borrow_mut(), &older, vec![a.clone()]);
    models.apply_rows(update.rows);
    assert_eq!(watch.take(), vec![Change::Added(0, 1), Change::Changed(1)]);
    assert_eq!(models.messages.row_count(), 4);
    let middle = models.messages.row_data(1).expect("b after prepend");
    assert_eq!(middle.key.as_str(), "2");
    assert!(middle.grouped);
    assert_eq!(middle.day.as_str(), "");
    assert!(models.messages.row_data(2).expect("c after prepend").unread);
    assert!(
        !models
            .messages
            .row_data(2)
            .expect("c after prepend")
            .grouped
    );
    assert!(
        !models
            .messages
            .row_data(3)
            .expect("d after prepend")
            .day
            .is_empty()
    );

    let mut delete = base_message("R", "8", "", day_one + 30 * 60);
    delete.system_message = true;
    delete.system_message_type = "message_deleted".to_owned();
    delete.parent = Some(parent("2", "Alice", ""));
    let update = apply_poll(&session, vec![delete]);
    models.apply_rows(update.rows);
    assert_eq!(
        watch.take(),
        vec![Change::Removed(1, 1), Change::Changed(1)]
    );
    assert_eq!(models.messages.row_count(), 3);
    let shifted = models.messages.row_data(1).expect("c after delete");
    assert_eq!(shifted.key.as_str(), "3");
    assert!(!shifted.unread);
    assert!(!shifted.grouped);
    assert_eq!(
        (0..models.messages.row_count())
            .filter(|&row| models
                .messages
                .row_data(row)
                .is_some_and(|post| post.grouped))
            .count(),
        0
    );

    let mut moved_a = a.clone();
    moved_a.timestamp = Some(day_one + 2 * 60);
    let update = apply_poll(&session, vec![moved_a]);
    models.apply_rows(update.rows);
    assert_eq!(watch.take(), vec![Change::Changed(0), Change::Changed(1)]);
    assert_eq!(
        models.messages.row_data(0).expect("a").stamp.as_str(),
        "10:02"
    );
    let grouped = models.messages.row_data(1).expect("c after update");
    assert_eq!(grouped.key.as_str(), "3");
    assert!(grouped.grouped);
    assert!(!grouped.unread);
    assert_eq!(
        (0..models.messages.row_count())
            .filter(|&row| models
                .messages
                .row_data(row)
                .is_some_and(|post| post.grouped))
            .count(),
        1
    );

    let update = session.borrow_mut().invalidate();
    models.apply_rows(update.rows);
    assert_eq!(watch.take(), vec![Change::Reset]);
    assert_eq!(models.messages.row_count(), 0);
}

#[test]
fn unread_divider_skips_outgoing_posts_before_and_after_loading() {
    let session = session_ref("alice");
    let models = Models::new(session.clone());
    let update = rooms_snapshot(&mut session.borrow_mut(), vec![room("R", 100)]);
    models.apply_rooms(update.rooms);
    let handle = select_room(&mut session.borrow_mut(), "R");
    models.reload_rows("1");
    let base = local_ts(2025, 6, 8, 10, 0);
    let history = vec![
        base_message("R", "1", "one", base),
        base_message("R", "2", "my reply", base + 60),
    ];
    let update = finish_history(&mut session.borrow_mut(), &handle, history);
    models.apply_rows(update.rows);
    let own = models.messages.row_data(1).unwrap();
    assert!(own.own && own.editable && !own.unread && own.grouped);
    let next = |delay| sending_group(&session.borrow(), base + 60 + delay);
    assert_eq!(next(300), MessageGroup::Continued);
    assert_eq!(next(301), MessageGroup::Separate);
    assert_eq!(next(86_400), MessageGroup::NewDay);

    let mut incoming = base_message("R", "4", "next", base + 180);
    incoming.author_id = "bob".into();
    let update = apply_poll(
        &session,
        vec![base_message("R", "3", "also mine", base + 120), incoming],
    );
    models.apply_rows(update.rows);
    assert!(!models.messages.row_data(2).unwrap().unread);
    assert!(models.messages.row_data(3).unwrap().unread);
    models.set_read_at_open("4");
    assert!(!models.messages.row_data(3).unwrap().unread);
    models.set_read_at_open("1");
    assert!(models.messages.row_data(3).unwrap().unread);

    // Removing the original marker affects the visible divider three rows away.
    let changes = watch(&*models.messages, Some(session.clone()));
    let mut delete = base_message("R", "5", "", base + 240);
    delete.system_message = true;
    delete.system_message_type = "message_deleted".into();
    delete.parent = Some(parent("1", "Alice", ""));
    models.apply_rows(apply_poll(&session, vec![delete]).rows);
    assert!(changes.take().contains(&Change::Changed(3)));
    assert!(!models.messages.row_data(2).unwrap().unread);
}

#[test]
fn read_at_open_invalidates_only_adjacent_rows_and_persists_until_clear() {
    let session = session_ref("reader");
    let models = Models::new(session.clone());
    let watch = watch(&*models.messages, Some(session.clone()));
    let update = rooms_snapshot(&mut session.borrow_mut(), vec![room("R", 100)]);
    models.apply_rooms(update.rooms);
    let base = local_ts(2025, 6, 8, 10, 0);
    let messages = (1..=4)
        .map(|id| base_message("R", &id.to_string(), "msg", base + id * 60))
        .collect();
    let handle = select_room(&mut session.borrow_mut(), "R");
    let update = finish_history(&mut session.borrow_mut(), &handle, messages);
    models.apply_rows(update.rows);
    watch.take();

    models.set_read_at_open("2");
    assert_eq!(watch.take(), vec![Change::Changed(2)]);
    assert!(models.messages.row_data(2).expect("row 2").unread);
    assert!(!models.messages.row_data(2).expect("row 2").grouped);

    models.set_read_at_open("2");
    assert_eq!(watch.take(), vec![]);

    // A newer post arrived during the read. Only move to the confirmed ID.
    models.confirm_read("3");
    assert_eq!(watch.take(), vec![Change::Changed(2), Change::Changed(3)]);
    assert!(!models.messages.row_data(2).expect("row 2").unread);
    assert!(models.messages.row_data(3).expect("row 3").unread);
    models.confirm_read("2");
    assert_eq!(watch.take(), vec![]);

    models.confirm_read("4");
    assert_eq!(watch.take(), vec![Change::Changed(3)]);
    models.set_read_at_open("missing");
    assert_eq!(watch.take(), vec![]);
    models.set_read_at_open("1");
    assert_eq!(watch.take(), vec![Change::Changed(1)]);

    models.clear();
    assert_eq!(watch.take(), vec![Change::Reset]);
    assert_eq!(models.messages.row_count(), 0);
    models.apply_rows(ListDelta {
        reset: true,
        changes: Vec::new(),
    });
    assert_eq!(watch.take(), vec![Change::Reset]);
    assert_eq!(models.messages.row_count(), 4);
    for row in 0..4 {
        assert!(!models.messages.row_data(row).expect("reloaded row").unread);
    }
}

#[test]
fn post_cards_reactions_poll_and_deleted_projection() {
    let session = session_ref("me");
    let models = Models::new(session.clone());
    let update = rooms_snapshot(&mut session.borrow_mut(), vec![room("R", 100)]);
    models.apply_rooms(update.rooms);
    let stamp = local_ts(2025, 6, 8, 10, 20);
    let mut msg = base_message("R", "10", "body", stamp);
    msg.author_id = "me".to_owned();
    msg.author_display_name = "Ada Lovelace".to_owned();
    msg.parent = Some(parent("9", "Bob", "reply\n  text"));
    msg.reactions.insert("A".to_owned(), 3);
    msg.reactions.insert("B".to_owned(), 2);
    msg.reactions.insert("C".to_owned(), 1);
    msg.reactions.insert("D".to_owned(), 1);
    msg.reactions.insert("E".to_owned(), 1);
    msg.reactions_self = vec!["A".to_owned(), "C".to_owned()];
    msg.message_parameters = vec![
        file_parameter("photo", "photo.png", "11", "image/png", Some(1024)),
        file_parameter("report", "report", "12", "application/pdf", None),
    ];
    let handle = select_room(&mut session.borrow_mut(), "R");
    let update = finish_history(&mut session.borrow_mut(), &handle, vec![msg]);
    models.apply_rows(update.rows);

    let row = models.messages.row_data(0).expect("message row");
    assert_eq!(row.key.as_str(), "10");
    assert_eq!(row.author.as_str(), "Ada Lovelace");
    assert_eq!(row.initials.as_str(), "AL");
    assert_eq!(row.body.as_str(), "body");
    assert_eq!(row.stamp.as_str(), "10:20");
    assert_eq!(row.quote.as_str(), "Bob: reply text");
    assert!(row.own);
    assert!(row.actionable);
    assert!(!row.editable);
    assert!(!row.system);
    assert_eq!(row.reactions.row_count(), 4);
    let first_reaction = row.reactions.row_data(0).expect("A");
    assert_eq!(first_reaction.kind.as_str(), "reaction");
    assert_eq!(first_reaction.key.as_str(), "A");
    assert_eq!(first_reaction.title.as_str(), "A 3");
    assert_eq!(first_reaction.hint.as_str(), "");
    assert!(first_reaction.selected);
    assert!(!row.reactions.row_data(1).expect("B").selected);
    assert!(row.reactions.row_data(2).expect("C").selected);
    let more = row.reactions.row_data(3).expect("more");
    assert_eq!(more.kind.as_str(), "more");
    assert_eq!(more.key.as_str(), "");
    assert_eq!(more.title.as_str(), "+2");
    assert_eq!(more.hint.as_str(), "");
    assert!(!more.selected);
    assert_eq!(row.cards.row_count(), 2);
    let photo = row.cards.row_data(0).expect("photo card");
    assert_eq!(photo.kind.as_str(), "preview");
    assert_eq!(photo.key.as_str(), "11");
    assert_eq!(photo.title.as_str(), "photo.png");
    assert_eq!(photo.hint.as_str(), "image/png · 1.00 KiB");
    assert!(!photo.selected);
    let report = row.cards.row_data(1).expect("report card");
    assert_eq!(report.kind.as_str(), "file");
    assert_eq!(report.key.as_str(), "12");
    assert_eq!(report.title.as_str(), "report");
    assert_eq!(report.hint.as_str(), "application/pdf");

    let mut poll_message = base_message("R", "10", "body", stamp);
    poll_message.author_id = "me".to_owned();
    poll_message.author_display_name = "Ada Lovelace".to_owned();
    let mut lunch = poll("77", "Lunch?");
    lunch.result_mode = 1;
    lunch.max_votes = 1;
    lunch.num_voters = 4;
    poll_message.poll = Some(Box::new(lunch));
    let update = apply_poll(&session, vec![poll_message]);
    models.apply_rows(update.rows);
    let row = models.messages.row_data(0).expect("poll message");
    assert_eq!(row.body.as_str(), "Lunch?");
    assert_eq!(row.pending_poll.as_str(), "77");
    assert!(!row.editable);
    assert_eq!(row.cards.row_count(), 1);
    let pending = row.cards.row_data(0).expect("poll card");
    assert_eq!(pending.kind.as_str(), "poll");
    assert_eq!(pending.key.as_str(), "77");
    assert_eq!(pending.title.as_str(), "Single answer");
    assert_eq!(pending.hint.as_str(), "Load poll");
    assert!(!pending.selected);

    let mut with_options = base_message("R", "10", "body", stamp);
    with_options.author_id = "me".to_owned();
    with_options.author_display_name = "Ada Lovelace".to_owned();
    let mut lunch = poll("77", "Lunch?");
    lunch.result_mode = 1;
    lunch.max_votes = 1;
    lunch.num_voters = 4;
    lunch.options = vec!["Pizza".to_owned(), "Salad".to_owned()];
    lunch.votes.insert(0, 1);
    lunch.votes.insert(1, 3);
    lunch.voted_self = vec![0];
    with_options.poll = Some(Box::new(lunch));
    let update = apply_poll(&session, vec![with_options.clone()]);
    models.apply_rows(update.rows);
    let row = models.messages.row_data(0).expect("poll with options");
    assert_eq!(row.pending_poll.as_str(), "");
    assert_eq!(row.cards.row_count(), 3);
    let poll_card = row.cards.row_data(0).expect("poll card");
    assert_eq!(poll_card.title.as_str(), "Single answer");
    assert_eq!(poll_card.hint.as_str(), "Results hidden");
    let pizza = row.cards.row_data(1).expect("option 0");
    assert_eq!(pizza.kind.as_str(), "option");
    assert_eq!(pizza.key.as_str(), "0");
    assert_eq!(pizza.title.as_str(), "Pizza");
    assert_eq!(pizza.hint.as_str(), "");
    assert!(pizza.selected);
    let salad = row.cards.row_data(2).expect("option 1");
    assert_eq!(salad.key.as_str(), "1");
    assert_eq!(salad.hint.as_str(), "");
    assert!(!salad.selected);

    let mut closed = with_options.clone();
    closed.poll.as_mut().expect("poll").status = 1;
    let update = apply_poll(&session, vec![closed]);
    models.apply_rows(update.rows);
    let row = models.messages.row_data(0).expect("closed poll");
    let poll_card = row.cards.row_data(0).expect("closed poll card");
    assert_eq!(poll_card.title.as_str(), "Closed");
    assert_eq!(poll_card.hint.as_str(), "4 voters");
    assert_eq!(
        row.cards.row_data(1).expect("option 0").hint.as_str(),
        "1 vote"
    );
    assert_eq!(
        row.cards.row_data(2).expect("option 1").hint.as_str(),
        "3 votes"
    );

    let mut deleted = with_options;
    deleted.deleted = true;
    let update = apply_poll(&session, vec![deleted]);
    models.apply_rows(update.rows);
    let row = models.messages.row_data(0).expect("deleted row");
    assert_eq!(row.body.as_str(), "Message deleted");
    assert!(!row.actionable);
    assert!(!row.editable);
    assert_eq!(row.quote.as_str(), "");
    assert_eq!(row.cards.row_count(), 0);
    assert_eq!(row.reactions.row_count(), 0);
    assert_eq!(row.pending_poll.as_str(), "");
    assert!(!row.system);
}

#[test]
fn search_uses_current_filenames_and_only_unloaded_snippets() {
    let session = session_ref("me");
    let mut core = session.borrow_mut();
    rooms_snapshot(&mut core, vec![room("R", 1)]);
    let handle = select_room(&mut core, "R");
    let mut photo = base_message("R", "2", "{file}", 2);
    photo.message_parameters.push(file_parameter(
        "file",
        "Winter.png",
        "15",
        "image/png",
        None,
    ));
    finish_history(&mut core, &handle, vec![photo]);
    let hits = [
        base_message("R", "2", "Autumn.png", 2),
        base_message("R", "1", "Autumn trip.png", 1),
    ];
    let labels = |term| {
        let local = loaded_matches(core.timeline(), term).collect::<Vec<_>>();
        let ids = local.iter().map(|(msg, _)| msg.id.clone()).collect();
        local
            .into_iter()
            .chain(additional_matches(core.timeline(), &hits, term, ids))
            .map(|(_, label)| label)
            .collect::<Vec<_>>()
    };
    assert_eq!(labels("autumn"), ["Autumn trip.png"]);
    assert_eq!(labels("png"), ["Winter.png", "Autumn trip.png"]);
    // This row became available after the local results were displayed.
    let mut later = additional_matches(core.timeline(), &hits, "winter", HashSet::new());
    assert_eq!(later.next().unwrap().1, "Winter.png");
    let long = format!("{}İstanbul\nNEEDLE {}", "💬".repeat(90), "x".repeat(1000));
    let preview = text::search_preview(&long, "needle");
    assert!(preview.starts_with('…') && preview.ends_with('…'));
    assert!(preview.contains("İstanbul NEEDLE"));
}

#[test]
fn post_projection_edges_and_deleted_fields_are_suppressed() {
    let now = local_ts(2025, 6, 8, 12, 0);

    let mut deleted = base_message("R", "51", "secret", now);
    deleted.author_id = "me".to_owned();
    deleted.author_display_name = "Ada Lovelace".to_owned();
    deleted.deleted = true;
    deleted.last_edited_timestamp = Some(now);
    deleted.parent = Some(parent("9", "Bob", "hidden"));
    deleted.message_parameters = vec![file_parameter(
        "photo",
        "photo",
        "15",
        "image/png",
        Some(10),
    )];
    deleted.reactions.insert("X".to_owned(), 2);
    deleted.reactions_self = vec!["X".to_owned()];
    let mut deleted_poll = poll("77", "Hidden?");
    deleted_poll.options = vec!["A".to_owned()];
    deleted.poll = Some(Box::new(deleted_poll));
    let row = super::post_row(0, &deleted, None, "", "me", now);
    assert_eq!(row.body.as_str(), "Message deleted (edited)");
    assert_eq!(super::search_match(&deleted, "photo"), None);
    assert!(!row.actionable);
    assert!(!row.editable);
    assert_eq!(row.quote.as_str(), "");
    assert_eq!(row.cards.row_count(), 0);
    assert_eq!(row.reactions.row_count(), 0);
    assert_eq!(row.pending_poll.as_str(), "");
    assert!(row.own);

    let mut file_message = base_message("R", "52", "{file}", now);
    file_message.system_message = true;
    file_message.author_id = "me".to_owned();
    file_message.message_parameters = vec![file_parameter(
        "file",
        "photo.png",
        "15",
        "image/png",
        Some(2048),
    )];
    let row = super::post_row(0, &file_message, None, "", "me", now);
    assert_eq!(row.body.as_str(), "");
    assert!(!row.system);
    assert!(row.actionable);
    assert!(!row.editable);
    assert_eq!(row.cards.row_count(), 1);
    let card = row.cards.row_data(0).expect("file card");
    assert_eq!(card.kind.as_str(), "preview");
    assert_eq!(card.key.as_str(), "15");
    assert_eq!(card.title.as_str(), "photo.png");
    assert_eq!(card.hint.as_str(), "image/png · 2.00 KiB");
    assert!(file_message.file("15").unwrap().is_image());
    file_message.message_parameters.push(file_parameter(
        "other",
        "ambiguous",
        "15",
        "text/plain",
        None,
    ));
    assert!(file_message.file("15").is_none());
    assert_eq!(super::message_summary(&file_message), "Shared files");
    assert_eq!(
        super::search_match(&file_message, "bigu"),
        Some("ambiguous")
    );
    file_message.text = "Summer trip".into();
    assert_eq!(
        super::search_match(&file_message, "trip"),
        Some("Summer trip")
    );
    assert_eq!(super::search_match(&file_message, "png"), Some("photo.png"));
    assert_eq!(super::copy_body(&file_message), "Summer trip");

    let mut reply = base_message("R", "53", "thanks", now);
    let mut file_parent = parent("52", "Alice", "{file}");
    file_parent.system_message_type = "file_shared".to_owned();
    reply.parent = Some(file_parent);
    let row = super::post_row(0, &reply, None, "", "me", now);
    assert_eq!(row.quote.as_str(), "Alice: Shared a file");

    let mut deleted_parent_reply = base_message("R", "54", "thanks", now);
    let mut hidden_parent = parent("52", "Alice", "secret quote");
    hidden_parent.deleted = true;
    deleted_parent_reply.parent = Some(hidden_parent);
    assert_eq!(
        super::post_row(0, &deleted_parent_reply, None, "", "me", now)
            .quote
            .as_str(),
        ""
    );

    let mut mine = base_message("R", "54", "mine", now);
    mine.author_id = "me".to_owned();
    for actor_type in ["bots", "bridges", "guests"] {
        let mut foreign = base_message("R", "55", "hello", now);
        foreign.author_id = "me".to_owned();
        foreign.actor_type = actor_type.to_owned();
        let row = super::post_row(1, &foreign, Some(&mine), "", "me", now);
        assert!(!row.grouped, "missing sender label for {actor_type}");
        assert!(!super::post_row(1, &mine, Some(&foreign), "", "me", now).grouped);
        assert!(!row.own);
        assert!(!row.editable);
        assert!(row.actionable);
    }
    let mut empty_actor = base_message("R", "56", "hello", now);
    empty_actor.author_id = "me".to_owned();
    empty_actor.actor_type = String::new();
    let row = super::post_row(1, &empty_actor, Some(&mine), "", "me", now);
    assert!(row.grouped);
    assert!(row.own);
    assert!(row.editable);

    let mut truncated = base_message("R", "57", "long", now);
    truncated.author_id = "me".to_owned();
    truncated.text_may_be_truncated = true;
    let row = super::post_row(0, &truncated, None, "", "me", now);
    assert!(row.own);
    assert!(!row.editable);
    assert!(row.actionable);

    let mut system = base_message("R", "58", "joined", now);
    system.author_id = "me".to_owned();
    system.system_message = true;
    let row = super::post_row(0, &system, None, "", "me", now);
    assert!(row.system);
    assert!(!row.actionable);
    assert!(!row.editable);

    let clipped = base_message("R", "59", "**hello** \u{FFFD}", now);
    let row = super::post_row(0, &clipped, None, "", "me", now);
    assert_eq!(row.body.as_str(), "**hello** \u{FFFD}");
    assert_eq!(
        text::rich_text(&row.body),
        StyledText::from_markdown("**hello** \u{FFFD}").expect("repaired markdown")
    );

    let mut poll_message = base_message("R", "60", "", now);
    let mut draft = poll("78", "Draft?");
    draft.result_mode = 0;
    draft.max_votes = 0;
    draft.status = 1;
    draft.draft = true;
    poll_message.poll = Some(Box::new(draft));
    let row = super::post_row(0, &poll_message, None, "", "me", now);
    assert_eq!(row.body.as_str(), "Draft?");
    assert_eq!(row.pending_poll.as_str(), "78");
    assert_eq!(
        row.cards.row_data(0).expect("draft card").title.as_str(),
        "Draft"
    );
    assert_eq!(
        row.cards.row_data(0).expect("draft card").hint.as_str(),
        "Load poll"
    );

    let mut multiple = poll("79", "Pick?");
    multiple.result_mode = 0;
    multiple.max_votes = 0;
    multiple.num_voters = 2;
    multiple.options = vec!["One".to_owned(), "Two".to_owned()];
    poll_message.poll = Some(Box::new(multiple));
    let row = super::post_row(0, &poll_message, None, "", "me", now);
    let card = row.cards.row_data(0).expect("multiple card");
    assert_eq!(card.title.as_str(), "Multiple answers");
    assert_eq!(card.hint.as_str(), "2 voters");
    assert_eq!(
        row.cards.row_data(1).expect("option 0").hint.as_str(),
        "0 votes"
    );
    assert_eq!(
        row.cards.row_data(2).expect("option 1").hint.as_str(),
        "0 votes"
    );

    let mut one_voter = poll("80", "One?");
    one_voter.result_mode = 0;
    one_voter.max_votes = 1;
    one_voter.num_voters = 1;
    one_voter.options = vec!["Only".to_owned()];
    one_voter.votes.insert(0, 1);
    one_voter.status = 1;
    poll_message.poll = Some(Box::new(one_voter));
    let row = super::post_row(0, &poll_message, None, "", "me", now);
    let card = row.cards.row_data(0).expect("one voter card");
    assert_eq!(card.title.as_str(), "Closed");
    assert_eq!(card.hint.as_str(), "1 voter");
    assert_eq!(
        row.cards.row_data(1).expect("only option").hint.as_str(),
        "1 vote"
    );

    // System message with no author grouping information and empty timestamps.
    let mut unnamed = base_message("R", "61", "system", now);
    unnamed.author_id = String::new();
    unnamed.system_message = true;
    assert!(super::projected_system_message(&unnamed));
    let mut plain = base_message("R", "62", "plain", now);
    plain.author_id = String::new();
    assert!(!post_row(0, &plain, None, "", "me", now).grouped);
    assert!(!post_row(1, &plain, Some(&plain), "", "me", now).grouped);
    let mut missing_time = base_message("R", "63", "plain", now);
    missing_time.timestamp = None;
    assert!(post_row(1, &missing_time, Some(&missing_time), "", "me", now).grouped);
}

#[test]
fn room_transfer_removal_probe_preserves_notifications_and_reentrant_reads() {
    let session = session_ref("alice");
    let models = Models::new(session.clone());
    let watch = watch_with_probe(
        &*models.rooms,
        Some(session.clone()),
        Some(room_probe(&models.rooms)),
    );
    let a = room("a", 100);
    let b = room("b", 100);
    let c = room("c", 100);
    let d = room("d", 100);
    let e = room("e", 100);
    let update = rooms_snapshot(
        &mut session.borrow_mut(),
        vec![e.clone(), d.clone(), c.clone(), b.clone(), a.clone()],
    );
    models.apply_rooms(update.rooms);
    assert_eq!(watch.take(), vec![Change::Added(0, 5)]);

    let mut changed_c = c.clone();
    changed_c.display_name = "C changed".to_owned();
    let mut favorite_e = e.clone();
    favorite_e.is_favorite = true;
    let update = rooms_snapshot(&mut session.borrow_mut(), vec![changed_c, favorite_e, a]);
    let expected = vec![
        Change::Removed(3, 2),
        Change::Removed(1, 1),
        Change::Added(0, 1),
        Change::Changed(2),
    ];
    assert_eq!(room_events(&update.rooms), expected);
    models.apply_rooms(update.rooms);
    assert_eq!(watch.take(), expected);
    assert_eq!(models.rooms.row_count(), 3);
    let tokens: Vec<_> = (0..3)
        .map(|row| {
            models
                .rooms
                .row_data(row)
                .expect("final room row")
                .token
                .to_string()
        })
        .collect();
    assert_eq!(tokens, vec!["e", "a", "c"]);
    assert_eq!(
        models.rooms.row_data(2).expect("changed c").title.as_str(),
        "C changed"
    );
}

#[test]
fn room_reset_same_tokens_changed_content_notifies() {
    let session = session_ref("alice");
    let models = Models::new(session.clone());
    let watch = watch(&*models.rooms, Some(session.clone()));
    let a = room("a", 100);
    let mut b = room("b", 100);
    let update = rooms_snapshot(&mut session.borrow_mut(), vec![b.clone(), a.clone()]);
    models.apply_rooms(update.rooms);
    watch.take();
    b.display_name = "B changed".to_owned();
    let update = rooms_snapshot(&mut session.borrow_mut(), vec![b, a]);
    assert!(!update.rooms.is_empty());
    models.apply_rooms(ListDelta {
        reset: true,
        changes: Vec::new(),
    });
    assert_eq!(watch.take(), vec![Change::Reset]);
    assert_eq!(
        models.rooms.row_data(1).expect("changed b").title.as_str(),
        "B changed"
    );
}

#[test]
fn message_multi_remove_probe_and_deleted_tombstone() {
    let session = session_ref("alice");
    let models = Models::new(session.clone());
    let watch = watch_with_probe(
        &*models.messages,
        Some(session.clone()),
        Some(message_probe(&models.messages)),
    );
    let update = rooms_snapshot(&mut session.borrow_mut(), vec![room("R", 100)]);
    models.apply_rooms(update.rooms);
    let base = local_ts(2025, 6, 8, 10, 0);
    let messages = (1..=5)
        .map(|id| base_message("R", &id.to_string(), &format!("msg {id}"), base + id * 60))
        .collect();
    let handle = select_room(&mut session.borrow_mut(), "R");
    let update = finish_history(&mut session.borrow_mut(), &handle, messages);
    models.apply_rows(update.rows);
    watch.take();

    let mut delete_two = base_message("R", "8", "", base + 600);
    delete_two.system_message = true;
    delete_two.system_message_type = "message_deleted".to_owned();
    delete_two.parent = Some(parent("2", "Alice", ""));
    let mut delete_four = base_message("R", "9", "", base + 600);
    delete_four.system_message = true;
    delete_four.system_message_type = "message_deleted".to_owned();
    delete_four.parent = Some(parent("4", "Alice", ""));
    let mut tombstone = base_message("R", "5", "secret", base + 5 * 60);
    tombstone.deleted = true;
    let update = apply_poll(&session, vec![delete_two, delete_four, tombstone]);
    assert!(!update.rows.reset);
    let expected = vec![
        Change::Removed(3, 1),
        Change::Changed(3),
        Change::Removed(1, 1),
        Change::Changed(1),
        Change::Changed(2),
    ];
    models.apply_rows(update.rows);
    assert_eq!(watch.take(), expected);
    assert_eq!(models.messages.row_count(), 3);
    let keys: Vec<_> = (0..3)
        .map(|row| {
            models
                .messages
                .row_data(row)
                .expect("final post row")
                .key
                .to_string()
        })
        .collect();
    assert_eq!(keys, vec!["1", "3", "5"]);
    let deleted = models.messages.row_data(2).expect("deleted tombstone");
    assert_eq!(deleted.body.as_str(), "Message deleted");
    assert!(!deleted.actionable);
    assert!(!deleted.editable);
    assert_eq!(deleted.quote.as_str(), "");
    assert_eq!(deleted.cards.row_count(), 0);
    assert_eq!(deleted.reactions.row_count(), 0);
    assert_eq!(deleted.pending_poll.as_str(), "");
}

#[test]
fn message_short_removal_probe_and_adjacent_boundary() {
    let session = session_ref("alice");
    let models = Models::new(session.clone());
    let base_probe = message_probe(&models.messages);
    let messages_handle = models.messages.clone();
    let transition_probe = Rc::new(move || {
        base_probe();
        if messages_handle.row_count() == 2 {
            for row in 0..2 {
                let post = messages_handle
                    .row_data(row)
                    .expect("advertised transition row");
                assert!(post.key.is_empty());
                assert!(post.body.is_empty());
                assert!(post.day.is_empty());
                assert!(post.quote.is_empty());
                assert!(!post.actionable);
                assert!(!post.editable);
                assert!(!post.unread);
                assert!(!post.grouped);
                assert_eq!(post.cards.row_count(), 0);
                assert_eq!(post.reactions.row_count(), 0);
            }
        }
    });
    let watch = watch_with_probe(
        &*models.messages,
        Some(session.clone()),
        Some(transition_probe),
    );
    let update = rooms_snapshot(&mut session.borrow_mut(), vec![room("R", 100)]);
    models.apply_rooms(update.rooms);
    let base = local_ts(2025, 6, 8, 10, 0);
    let messages = vec![
        base_message("R", "1", "one", base),
        base_message("R", "2", "two", base + 60),
        base_message("R", "3", "three", base + 120),
    ];
    let handle = select_room(&mut session.borrow_mut(), "R");
    let update = finish_history(&mut session.borrow_mut(), &handle, messages);
    models.apply_rows(update.rows);
    models.set_read_at_open("1");
    watch.take();

    let mut delete_one = base_message("R", "8", "", base + 300);
    delete_one.system_message = true;
    delete_one.system_message_type = "message_deleted".to_owned();
    delete_one.parent = Some(parent("1", "Alice", ""));
    let mut delete_three = base_message("R", "9", "", base + 300);
    delete_three.system_message = true;
    delete_three.system_message_type = "message_deleted".to_owned();
    delete_three.parent = Some(parent("3", "Alice", ""));
    let update = apply_poll(&session, vec![delete_one, delete_three]);
    assert!(!update.rows.reset);
    let expected = vec![
        Change::Removed(2, 1),
        Change::Removed(0, 1),
        Change::Changed(0),
    ];
    models.apply_rows(update.rows);
    assert_eq!(watch.take(), expected);
    assert_eq!(models.messages.row_count(), 1);
    let row = models.messages.row_data(0).expect("retained two");
    assert_eq!(row.key.as_str(), "2");
    assert_eq!(row.body.as_str(), "two");
    assert!(!row.day.is_empty());
    assert!(!row.grouped);
    assert!(!row.unread);
    assert_eq!(row.stamp.as_str(), "10:01");
}

#[test]
fn message_noncontiguous_removal_recomputes_grouping_and_unread() {
    let session = session_ref("reader");
    let models = Models::new(session.clone());
    let base_probe = message_probe(&models.messages);
    let messages_handle = models.messages.clone();
    let transition_probe = Rc::new(move || {
        base_probe();
        if messages_handle.row_count() == 4 {
            let first = messages_handle.row_data(0).expect("transition first");
            assert_eq!(first.key.as_str(), "1");
            for row in [1, 2] {
                let post = messages_handle
                    .row_data(row)
                    .expect("advertised transition row");
                assert!(post.key.is_empty());
                assert!(post.body.is_empty());
                assert!(post.day.is_empty());
                assert!(post.quote.is_empty());
                assert!(!post.actionable);
                assert!(!post.editable);
                assert!(!post.unread);
                assert!(!post.grouped);
                assert_eq!(post.cards.row_count(), 0);
                assert_eq!(post.reactions.row_count(), 0);
            }
            let fifth = messages_handle.row_data(3).expect("transition fifth");
            assert_eq!(fifth.key.as_str(), "5");
        }
    });
    let watch = watch_with_probe(
        &*models.messages,
        Some(session.clone()),
        Some(transition_probe),
    );
    let update = rooms_snapshot(&mut session.borrow_mut(), vec![room("R", 100)]);
    models.apply_rooms(update.rooms);
    let base = local_ts(2025, 6, 8, 10, 0);
    let stamps = [0, 60, 180, 240, 360];
    let messages = stamps
        .iter()
        .enumerate()
        .map(|(index, offset)| {
            base_message(
                "R",
                &(index + 1).to_string(),
                &format!("msg {}", index + 1),
                base + offset,
            )
        })
        .collect();
    let handle = select_room(&mut session.borrow_mut(), "R");
    let update = finish_history(&mut session.borrow_mut(), &handle, messages);
    models.apply_rows(update.rows);
    models.set_read_at_open("1");
    watch.take();

    let mut delete_two = base_message("R", "8", "", base + 600);
    delete_two.system_message = true;
    delete_two.system_message_type = "message_deleted".to_owned();
    delete_two.parent = Some(parent("2", "Alice", ""));
    let mut delete_four = base_message("R", "9", "", base + 600);
    delete_four.system_message = true;
    delete_four.system_message_type = "message_deleted".to_owned();
    delete_four.parent = Some(parent("4", "Alice", ""));
    let update = apply_poll(&session, vec![delete_two, delete_four]);
    assert!(!update.rows.reset);
    let expected = vec![
        Change::Removed(3, 1),
        Change::Changed(3),
        Change::Removed(1, 1),
        Change::Changed(1),
    ];
    models.apply_rows(update.rows);
    assert_eq!(watch.take(), expected);
    assert_eq!(models.messages.row_count(), 3);
    let first = models.messages.row_data(0).expect("one");
    assert_eq!(first.key.as_str(), "1");
    assert!(!first.day.is_empty());
    assert!(!first.grouped);
    assert!(!first.unread);
    let third = models.messages.row_data(1).expect("three");
    assert_eq!(third.key.as_str(), "3");
    assert!(third.unread);
    assert!(!third.grouped);
    assert_eq!(third.day.as_str(), "");
    let fifth = models.messages.row_data(2).expect("five");
    assert_eq!(fifth.key.as_str(), "5");
    assert!(!fifth.unread);
    assert!(fifth.grouped);
    assert_eq!(fifth.day.as_str(), "");
}

#[test]
fn selection_change_same_ids_warm_rooms_resets_and_marks_atomically() {
    let session = session_ref("reader");
    let models = Models::new(session.clone());
    let watch = watch_with_probe(
        &*models.messages,
        Some(session.clone()),
        Some(message_probe(&models.messages)),
    );
    let update = rooms_snapshot(
        &mut session.borrow_mut(),
        vec![room("A", 100), room("B", 90)],
    );
    models.apply_rooms(update.rooms);
    let base = local_ts(2025, 6, 8, 10, 0);
    let a_messages = vec![
        base_message("A", "1", "alpha one", base),
        base_message("A", "2", "alpha two", base + 60),
    ];
    let mut b_one = base_message("B", "1", "beta one", base);
    b_one.author_id = "bob".to_owned();
    b_one.author_display_name = "Bob".to_owned();
    let mut b_two = base_message("B", "2", "beta two", base + 60);
    b_two.author_id = "bob".to_owned();
    b_two.author_display_name = "Bob".to_owned();
    let b_messages = vec![b_one, b_two];

    let (handle, warm) = select_room_warm(&mut session.borrow_mut(), "A");
    assert!(!warm);
    models.apply_rows(ListDelta {
        reset: true,
        changes: Vec::new(),
    });
    let update = finish_history(&mut session.borrow_mut(), &handle, a_messages);
    models.apply_rows(update.rows);
    watch.take();

    let (handle, warm) = select_room_warm(&mut session.borrow_mut(), "B");
    assert!(!warm);
    models.apply_rows(ListDelta {
        reset: true,
        changes: Vec::new(),
    });
    let update = finish_history(&mut session.borrow_mut(), &handle, b_messages);
    models.apply_rows(update.rows);
    watch.take();

    let (_, warm) = select_room_warm(&mut session.borrow_mut(), "A");
    assert!(warm, "A must be a genuinely loaded warm room");
    models.apply_rows(ListDelta {
        reset: true,
        changes: Vec::new(),
    });
    assert_eq!(watch.take(), vec![Change::Reset]);
    assert_eq!(
        models
            .messages
            .row_data(0)
            .expect("A one warm")
            .body
            .as_str(),
        "alpha one"
    );
    assert_eq!(
        models
            .messages
            .row_data(1)
            .expect("A two warm")
            .body
            .as_str(),
        "alpha two"
    );
    models.set_read_at_open("1");
    watch.take();

    let (_, warm) = select_room_warm(&mut session.borrow_mut(), "B");
    assert!(warm, "B must be a genuinely loaded warm room");
    models.apply_rows(ListDelta {
        reset: true,
        changes: Vec::new(),
    });
    assert_eq!(watch.take(), vec![Change::Reset]);
    let first_b = models.messages.row_data(0).expect("B one warm");
    assert_eq!(first_b.body.as_str(), "beta one");
    assert_eq!(first_b.author.as_str(), "Bob");
    let second_b = models.messages.row_data(1).expect("B two warm");
    assert_eq!(second_b.body.as_str(), "beta two");
    assert!(!second_b.unread, "previous room marker must not leak");
    models.set_read_at_open("1");
    assert_eq!(watch.take(), vec![Change::Changed(1)]);
    assert!(models.messages.row_data(1).expect("B two marked").unread);

    let (_, warm) = select_room_warm(&mut session.borrow_mut(), "A");
    assert!(warm);
    models.reload_rows("2");
    assert_eq!(watch.take(), vec![Change::Reset]);
    assert_eq!(
        models
            .messages
            .row_data(0)
            .expect("A one atomic")
            .body
            .as_str(),
        "alpha one"
    );
    assert_eq!(
        models
            .messages
            .row_data(1)
            .expect("A two atomic")
            .body
            .as_str(),
        "alpha two"
    );
    assert!(
        !models.messages.row_data(1).expect("A two marker").unread,
        "old marker 1 must not apply to A rows"
    );
    models.reload_rows("2");
    assert_eq!(watch.take(), vec![]);

    let (handle, warm) = select_room_warm(&mut session.borrow_mut(), "B");
    assert!(warm);
    models.reload_rows("1");
    assert_eq!(watch.take(), vec![Change::Reset]);
    let first_b = models.messages.row_data(0).expect("B one atomic");
    assert_eq!(first_b.body.as_str(), "beta one");
    assert_eq!(first_b.author.as_str(), "Bob");
    assert!(models.messages.row_data(1).expect("B two atomic").unread);

    let current = {
        let session = session.borrow();
        session.timeline().rows().to_vec()
    };
    let update = finish_history(&mut session.borrow_mut(), &handle, current);
    assert!(update.rows.is_empty());
    models.apply_rows(update.rows);
    assert_eq!(watch.take(), vec![]);

    let poll = poll_handle(&mut session.borrow_mut());
    let mut edited = base_message("B", "1", "beta edited", base);
    edited.author_id = "bob".to_owned();
    edited.author_display_name = "Bob".to_owned();
    let update = finish_poll(&mut session.borrow_mut(), &poll, vec![edited]);
    assert!(!update.rows.is_empty());
    models.apply_rows(ListDelta {
        reset: true,
        changes: Vec::new(),
    });
    assert_eq!(watch.take(), vec![Change::Reset]);
    assert_eq!(
        models
            .messages
            .row_data(0)
            .expect("edited same id")
            .body
            .as_str(),
        "beta edited"
    );
    assert_eq!(
        models
            .messages
            .row_data(1)
            .expect("unchanged row")
            .body
            .as_str(),
        "beta two"
    );
}

#[test]
fn empty_selection_transitions_and_empty_reset_stay_silent() {
    let session = session_ref("alice");
    let models = Models::new(session.clone());
    let watch = watch(&*models.messages, Some(session.clone()));
    let update = rooms_snapshot(
        &mut session.borrow_mut(),
        vec![room("E", 100), room("F", 90)],
    );
    models.apply_rooms(update.rooms);
    let _ = select_room(&mut session.borrow_mut(), "E");
    models.apply_rows(ListDelta {
        reset: true,
        changes: Vec::new(),
    });
    assert_eq!(watch.take(), vec![]);
    let _ = select_room(&mut session.borrow_mut(), "F");
    models.apply_rows(ListDelta {
        reset: true,
        changes: Vec::new(),
    });
    assert_eq!(watch.take(), vec![]);
    models.apply_rows(ListDelta {
        reset: true,
        changes: Vec::new(),
    });
    models.apply_rows(ListDelta::default());
    assert_eq!(watch.take(), vec![]);
    assert_eq!(models.messages.row_count(), 0);
}

#[test]
fn live_desktop_models_attach_apply_and_detach() {
    init_no_event_loop();
    let desktop = Desktop::new().expect("testing backend must create Desktop");
    let session = session_ref("reader");
    let models = Models::new(session.clone());
    let room_watch = watch(&*models.rooms, Some(session.clone()));
    let message_watch = watch(&*models.messages, Some(session.clone()));
    models.attach(&desktop);
    assert_eq!(
        desktop.invoke_render_body("**hello**".into()),
        StyledText::from_markdown("**hello**").unwrap()
    );
    assert_eq!(desktop.get_rooms().row_count(), 0);
    assert_eq!(desktop.get_messages().row_count(), 0);
    let room_handle = desktop.get_rooms();
    let message_handle = desktop.get_messages();
    assert!(room_handle.as_any().downcast_ref::<RoomModel>().is_some());
    assert!(
        message_handle
            .as_any()
            .downcast_ref::<MessageModel>()
            .is_some()
    );
    desktop.show().expect("testing backend must show Desktop");

    let mut one = room("R", local_ts(2025, 6, 8, 10, 0));
    one.display_name = "Room".to_owned();
    one.last_message_preview = "hello".to_owned();
    let update = rooms_snapshot(&mut session.borrow_mut(), vec![one]);
    models.apply_rooms(update.rooms);
    assert_eq!(desktop.get_rooms().row_count(), 1);
    assert_eq!(
        desktop
            .get_rooms()
            .row_data(0)
            .expect("channel")
            .token
            .as_str(),
        "R"
    );

    let handle = select_room(&mut session.borrow_mut(), "R");
    let update = finish_history(
        &mut session.borrow_mut(),
        &handle,
        vec![base_message("R", "1", "hello", local_ts(2025, 6, 8, 10, 0))],
    );
    models.apply_rooms(update.rooms);
    models.apply_rows(update.rows);
    assert_eq!(desktop.get_messages().row_count(), 1);
    assert_eq!(
        desktop
            .get_messages()
            .row_data(0)
            .expect("post")
            .body
            .as_str(),
        "hello"
    );

    let update = apply_poll(
        &session,
        vec![base_message("R", "2", "two", local_ts(2025, 6, 8, 10, 1))],
    );
    models.apply_rows(update.rows);
    assert_eq!(desktop.get_messages().row_count(), 2);
    assert_eq!(
        desktop
            .get_messages()
            .row_data(1)
            .expect("second post")
            .body
            .as_str(),
        "two"
    );
    assert_eq!(room_handle.row_count(), 1);
    assert_eq!(message_handle.row_count(), 2);

    let _ = message_watch.take();
    models.set_read_at_open("1");
    assert!(
        desktop
            .get_messages()
            .row_data(1)
            .expect("unread post")
            .unread
    );
    assert_eq!(message_watch.take(), vec![Change::Changed(1)]);

    let _ = room_watch.take();
    let _ = message_watch.take();
    models.detach(&desktop);
    assert_eq!(desktop.get_rooms().row_count(), 0);
    assert_eq!(desktop.get_messages().row_count(), 0);
    assert_eq!(room_handle.row_count(), 0);
    assert_eq!(message_handle.row_count(), 0);
    assert_eq!(room_watch.take(), vec![Change::Reset]);
    assert_eq!(message_watch.take(), vec![Change::Reset]);
    models.clear();
    assert_eq!(room_watch.take(), vec![]);
    assert_eq!(message_watch.take(), vec![]);
}
