use std::time::{Duration, Instant};

use talk_api::{
    Capabilities, Conversation, ConversationList, Message, MessagePage, MessageReference,
};

use super::*;
use crate::composer::Authoring;
use crate::session::AccountIdentity;
use crate::session::{Completion, Failure, SelectOutcome, Selection, Session};

fn identity(generation: u64) -> AccountIdentity {
    AccountIdentity {
        profile_id: "profile-1".to_owned(),
        generation,
        user_id: "alice".to_owned(),
    }
}

fn capabilities() -> Capabilities {
    let mut value = Capabilities::default();
    for feature in ["chat-read-marker", "chat-unread", "chat-read-status"] {
        value.insert_feature(feature);
    }
    value
}

fn new_session(generation: u64) -> Session {
    let mut value = Session::new(identity(generation));
    value.set_capabilities(capabilities());
    value
}

fn room(token: &str, activity: i64) -> Conversation {
    let mut value = Conversation::default();
    value.token = token.to_owned();
    value.id = token.to_owned();
    value.display_name = token.to_owned();
    value.last_activity = Some(activity);
    value.can_leave_conversation = true;
    value.permissions = 128;
    value.participant_type = "3".to_owned();
    value.lobby_state = "0".to_owned();
    value.is_sensitive = false;
    value
}

fn message(token: &str, id: &str, text: &str) -> Message {
    let mut value = Message::default();
    value.id = id.to_owned();
    value.conversation_token = token.to_owned();
    value.text = text.to_owned();
    value.actor_type = "users".to_owned();
    value.author_id = "alice".to_owned();
    value.author_display_name = "Alice".to_owned();
    value.message_type = "comment".to_owned();
    value.is_replyable = true;
    value.timestamp = Some(1);
    value
}

fn message_by(token: &str, id: &str, author: &str, actor_type: &str) -> Message {
    let mut value = message(token, id, "body");
    value.author_id = author.to_owned();
    value.actor_type = actor_type.to_owned();
    value
}

fn parent(token: &str, id: &str, text: &str) -> MessageReference {
    let mut value = MessageReference::default();
    value.id = id.to_owned();
    value.conversation_token = token.to_owned();
    value.text = text.to_owned();
    value.author_id = "alice".to_owned();
    value.author_display_name = "Alice".to_owned();
    value
}

fn edit_event(token: &str, id: &str, target: &str, text: &str) -> Message {
    let mut value = message(token, id, "");
    value.system_message = true;
    value.system_message_type = "message_edited".to_owned();
    value.parent = Some(Box::new(parent(token, target, text)));
    value
}

fn set_rooms(session: &mut Session, rooms: Vec<Conversation>) {
    let effect = session.begin_rooms_refresh().expect("rooms effect");
    let handle = effect.handle().clone();
    let mut list = ConversationList::default();
    list.conversations = rooms;
    match session.finish_rooms(&handle, Ok::<_, Failure>(list)) {
        Completion::Applied(_) => {}
        Completion::Stale => panic!("current rooms request was stale"),
    }
}

fn select(session: &mut Session, token: &str) -> Selection {
    match session.select(token) {
        SelectOutcome::Selected(selection) => selection,
        other => panic!("unexpected select outcome: {other:?}"),
    }
}

fn finish_history(
    session: &mut Session,
    selection: &Selection,
    messages: Vec<Message>,
    last_given: Option<&str>,
    not_modified: bool,
) {
    let handle = selection
        .effect
        .as_ref()
        .expect("history effect")
        .handle()
        .clone();
    let mut page = MessagePage::default();
    page.messages = messages;
    page.last_given_message_id = last_given.map(ToOwned::to_owned);
    page.not_modified = not_modified;
    match session.finish_page(&handle, Ok::<_, Failure>(page)) {
        Completion::Applied(_) => {}
        Completion::Stale => panic!("current history request was stale"),
    }
}

fn load_room(session: &mut Session, token: &str, messages: Vec<Message>, last_given: Option<&str>) {
    let selection = select(session, token);
    finish_history(session, &selection, messages, last_given, false);
}

fn poll_messages(session: &mut Session, messages: Vec<Message>, last_given: Option<&str>) {
    let effect = session.request_poll().expect("poll effect");
    let handle = effect.handle().clone();
    let mut page = MessagePage::default();
    page.messages = messages;
    page.last_given_message_id = last_given.map(ToOwned::to_owned);
    match session.finish_page(&handle, Ok::<_, Failure>(page)) {
        Completion::Applied(_) => {}
        Completion::Stale => panic!("current poll request was stale"),
    }
}

fn issue_at(
    markers: &mut ReadMarkers,
    session: &Session,
    view: ReadingView,
    now: Instant,
) -> MarkerHandle {
    let timer = markers
        .schedule(session, view, now)
        .expect("scheduled automatic marker");
    match markers.fire(session, view, &timer, now + timer.delay(now)) {
        FireOutcome::Issue(handle) => handle,
        other => panic!("unexpected fire outcome: {other:?}"),
    }
}

#[test]
fn automatic_marker_needs_explicit_arm_and_serializes_one_pending() {
    let mut session = new_session(1);
    let mut a = room("A", 10);
    a.last_read_message_id = "10".to_owned();
    set_rooms(&mut session, vec![a, room("B", 5)]);
    load_room(
        &mut session,
        "A",
        vec![message("A", "11", "one"), message("A", "12", "two")],
        Some("10"),
    );
    let view = ReadingView::ready();
    let now = Instant::now();
    let mut markers = ReadMarkers::new();

    // Session auto-selection is not explicit intent to read.
    assert_eq!(markers.read_at_open(&session), Some("10"));
    assert!(markers.schedule(&session, view, now).is_none());

    markers.arm(&session);
    let timer = markers.schedule(&session, view, now).expect("timer");
    assert_eq!(timer.delay(now), READ_DELAY);
    assert!(markers.schedule(&session, view, now + READ_DELAY).is_some());

    // Exact recheck: gate failure cancels; a restored gate does not revive it.
    let mut blocked = view;
    blocked.focused = false;
    assert!(markers.schedule(&session, blocked, now).is_none());
    assert_eq!(
        markers.fire(&session, blocked, &timer, now + READ_DELAY),
        FireOutcome::Cancelled
    );
    assert_eq!(markers.read_at_open(&session), Some("10"));

    let replacement = markers
        .schedule(&session, view, now)
        .expect("focus returned");
    assert_ne!(replacement, timer);
    assert_eq!(
        markers.fire(&session, view, &timer, now + READ_DELAY),
        FireOutcome::Cancelled
    );
    let timer = replacement;
    assert_eq!(
        markers.fire(&session, view, &timer, now + READ_DELAY / 2),
        FireOutcome::Reschedule(timer)
    );
    let handle = match markers.fire(&session, view, &timer, now + READ_DELAY) {
        FireOutcome::Issue(handle) => handle,
        other => panic!("unexpected {other:?}"),
    };
    assert_eq!(handle.kind(), MarkerKind::AutoRead);
    assert_eq!(
        (
            handle.generation,
            handle.room.as_str(),
            handle.message_id.as_str()
        ),
        (1, "A", "12")
    );
    assert!(markers.schedule(&session, view, now).is_none());
    assert_eq!(
        markers.fire(&session, view, &timer, now + READ_DELAY),
        FireOutcome::Cancelled
    );

    assert!(markers.finish_read(&session, &handle, true, now + READ_DELAY));
    assert!(!markers.finish_read(&session, &handle, true, now + READ_DELAY));
    assert!(
        markers
            .schedule(&session, view, now + Duration::from_secs(2))
            .is_none()
    );
    assert_eq!(markers.rooms["A"].marked, "12");
    assert_eq!(markers.read_at_open(&session), Some("10"));
}

#[test]
fn read_marker_gates_cover_view_selection_capability_and_manual_busy() {
    let mut session = new_session(1);
    set_rooms(&mut session, vec![room("A", 10), room("B", 5)]);
    load_room(
        &mut session,
        "A",
        vec![message("A", "11", "one")],
        Some("10"),
    );
    let view = ReadingView::ready();
    let now = Instant::now();
    let mut markers = ReadMarkers::new();
    markers.arm(&session);

    let variants = [
        ReadingView {
            window_visible: false,
            ..view
        },
        ReadingView {
            focused: false,
            ..view
        },
        ReadingView {
            chat_visible: false,
            ..view
        },
        ReadingView {
            at_bottom: false,
            ..view
        },
        ReadingView {
            modal: true,
            ..view
        },
        ReadingView {
            preferences: true,
            ..view
        },
        ReadingView {
            context: true,
            ..view
        },
    ];
    for variant in variants {
        assert!(markers.schedule(&session, variant, now).is_none());
    }

    // No chat-read-marker capability.
    let mut no_marker = new_session(2);
    no_marker.set_capabilities({
        let mut caps = Capabilities::default();
        caps.insert_feature("chat-unread");
        caps
    });
    set_rooms(&mut no_marker, vec![room("A", 10)]);
    load_room(
        &mut no_marker,
        "A",
        vec![message("A", "11", "one")],
        Some("10"),
    );
    markers.arm(&no_marker);
    assert!(markers.schedule(&no_marker, view, now).is_none());

    // Restore current session; a warm selection is not fresh yet.
    markers.sync(&session);
    markers.arm(&session);
    assert!(markers.schedule(&session, view, now).is_some());
    load_room(
        &mut session,
        "B",
        vec![message("B", "21", "bee")],
        Some("20"),
    );
    let warm = select(&mut session, "A");
    assert!(warm.warm);
    assert!(!session.fresh_loaded());
    markers.arm(&session);
    assert!(markers.schedule(&session, view, now).is_none());
    finish_history(&mut session, &warm, Vec::new(), Some("99"), true);
    assert!(session.fresh_loaded());
    assert!(markers.schedule(&session, view, now).is_some());

    // Manual marker operation blocks automatic reads for that room.
    let manual = markers
        .begin_manual(&session, "A", ManualKind::Unread, false)
        .unwrap();
    assert!(markers.schedule(&session, view, now).is_none());
    assert!(markers.finish_manual(&session, &manual, false));
    assert!(markers.schedule(&session, view, now).is_some());

    // A blocked lobby room is inaccessible.
    let mut blocked = new_session(3);
    let mut blocked_room = room("A", 10);
    blocked_room.lobby_state = "1".to_owned();
    set_rooms(&mut blocked, vec![blocked_room]);
    assert!(matches!(blocked.select("A"), SelectOutcome::Unavailable));
    markers.sync(&blocked);
    assert!(markers.schedule(&blocked, view, now).is_none());
}

#[test]
fn warm_and_auto_selection_never_leak_arming_or_old_timers() {
    let mut session = new_session(1);
    set_rooms(&mut session, vec![room("A", 20), room("B", 10)]);
    let view = ReadingView::ready();
    let now = Instant::now();
    let mut markers = ReadMarkers::new();

    // load_room selects A automatically; that alone does not arm auto-read.
    let selection = select(&mut session, "A");
    finish_history(
        &mut session,
        &selection,
        vec![message("A", "12", "a")],
        Some("11"),
        false,
    );
    assert!(markers.schedule(&session, view, now).is_none());

    markers.arm(&session);
    let old_timer = markers.schedule(&session, view, now).expect("A timer");
    let old_handle = match markers.fire(&session, view, &old_timer, now + Duration::from_secs(1)) {
        FireOutcome::Issue(handle) => handle,
        other => panic!("unexpected {other:?}"),
    };

    // A -> B -> A yields a new selection, so old arming and old timers are stale.
    load_room(&mut session, "B", vec![message("B", "22", "b")], Some("21"));
    let reselected = select(&mut session, "A");
    assert!(reselected.warm);
    assert!(markers.schedule(&session, view, now).is_none());
    finish_history(&mut session, &reselected, Vec::new(), Some("99"), true);
    assert!(markers.schedule(&session, view, now).is_none());
    assert_eq!(
        markers.fire(&session, view, &old_timer, now + Duration::from_secs(1)),
        FireOutcome::Cancelled
    );

    // The old in-flight receipt still settles its own room monotonically.
    assert!(markers.finish_read(&session, &old_handle, true, now + Duration::from_secs(1)));
    assert!(markers.schedule(&session, view, now).is_none());
    poll_messages(&mut session, vec![message("A", "13", "next")], None);
    assert!(markers.schedule(&session, view, now).is_none());

    // Sending or reselecting explicitly arms the current selection again.
    markers.arm(&session);
    let next = issue_at(&mut markers, &session, view, now + Duration::from_secs(2));
    assert_eq!(next.message_id, "13");
}

#[test]
fn retry_waits_thirty_seconds_and_duplicate_ids_cannot_settle_new_work() {
    let mut session = new_session(1);
    set_rooms(&mut session, vec![room("A", 10)]);
    load_room(
        &mut session,
        "A",
        vec![message("A", "12", "two")],
        Some("11"),
    );
    let view = ReadingView::ready();
    let base = Instant::now();
    let mut markers = ReadMarkers::new();
    markers.arm(&session);

    let first = issue_at(&mut markers, &session, view, base);
    assert!(markers.finish_read(&session, &first, false, base + Duration::from_secs(1)));
    let failed_at = base + Duration::from_secs(1);
    let timer = markers
        .schedule(&session, view, failed_at)
        .expect("retry timer");
    assert_eq!(timer.delay(failed_at), READ_RETRY);
    let later = markers
        .schedule(&session, view, failed_at + Duration::from_secs(12))
        .expect("remaining retry");
    assert_eq!(
        later.delay(failed_at + Duration::from_secs(12)),
        Duration::from_secs(18)
    );
    assert_eq!(
        markers.fire(&session, view, &timer, failed_at + Duration::from_secs(29)),
        FireOutcome::Reschedule(timer)
    );
    let ready = markers
        .schedule(&session, view, failed_at + Duration::from_secs(30))
        .expect("retry expires");
    let second = match markers.fire(&session, view, &ready, failed_at + Duration::from_secs(30)) {
        FireOutcome::Issue(handle) => handle,
        other => panic!("unexpected {other:?}"),
    };
    assert!(second.id > first.id);
    assert_eq!(second.message_id, first.message_id);
    assert!(!markers.finish_read(&session, &first, true, failed_at + Duration::from_secs(30)));
    assert!(markers.finish_read(&session, &second, true, failed_at + Duration::from_secs(31)));
    assert!(!markers.finish_read(&session, &first, true, failed_at + Duration::from_secs(31)));

    // A newer row can be read with a brand-new identity; a stale duplicate
    // receipt for the same message id cannot settle it.
    poll_messages(&mut session, vec![message("A", "13", "three")], None);
    let third = issue_at(
        &mut markers,
        &session,
        view,
        failed_at + Duration::from_secs(32),
    );
    assert!(third.id > second.id);
    assert_eq!(third.message_id, "13");
}

#[test]
fn fire_reschedules_on_newer_readable_tail_and_keeps_retry_backoff() {
    let mut session = new_session(1);
    set_rooms(&mut session, vec![room("A", 10)]);
    load_room(
        &mut session,
        "A",
        vec![message("A", "12", "two")],
        Some("11"),
    );
    let view = ReadingView::ready();
    let base = Instant::now();
    let mut markers = ReadMarkers::new();
    markers.arm(&session);

    let timer = markers.schedule(&session, view, base).expect("timer 12");
    assert_eq!(timer.delay(base), READ_DELAY);
    poll_messages(&mut session, vec![message("A", "13", "three")], None);
    let rescheduled = match markers.fire(&session, view, &timer, base + READ_DELAY) {
        FireOutcome::Reschedule(timer) => timer,
        other => panic!("unexpected {other:?}"),
    };
    assert_ne!(rescheduled, timer);
    assert_eq!(rescheduled.delay(base + READ_DELAY), READ_DELAY);

    let failed_at = base + READ_DELAY * 2;
    let handle = match markers.fire(&session, view, &rescheduled, failed_at) {
        FireOutcome::Issue(handle) => handle,
        other => panic!("unexpected {other:?}"),
    };
    assert_eq!(handle.message_id, "13");
    assert!(markers.finish_read(&session, &handle, false, failed_at));

    // Wait on the actual retry timer, advance the tail without settling it,
    // then recheck exactly at the backoff deadline.
    let retry = markers
        .schedule(&session, view, failed_at)
        .expect("30 s retry timer");
    assert_eq!(retry.delay(failed_at), READ_RETRY);
    poll_messages(&mut session, vec![message("A", "14", "four")], None);
    let retry_at = failed_at + READ_RETRY;
    let fresh = match markers.fire(&session, view, &retry, retry_at) {
        FireOutcome::Reschedule(timer) => timer,
        other => panic!("unexpected {other:?}"),
    };
    assert_ne!(fresh, retry);
    assert_eq!(fresh.delay(retry_at), READ_DELAY);
    let handle = match markers.fire(&session, view, &fresh, retry_at + fresh.delay(retry_at)) {
        FireOutcome::Issue(handle) => handle,
        other => panic!("unexpected {other:?}"),
    };
    assert_eq!(handle.message_id, "14");
}

#[test]
fn inactive_completion_observes_marker_without_marking_newer_rows() {
    let mut session = new_session(1);
    set_rooms(&mut session, vec![room("A", 20), room("B", 10)]);
    let view = ReadingView::ready();
    let base = Instant::now();

    load_room(
        &mut session,
        "A",
        vec![message("A", "11", "one"), message("A", "12", "two")],
        Some("10"),
    );
    let mut markers = ReadMarkers::new();
    markers.arm(&session);
    let old = issue_at(&mut markers, &session, view, base);

    load_room(
        &mut session,
        "B",
        vec![message("B", "21", "bee")],
        Some("20"),
    );
    markers.arm(&session);
    // The old A completion settles while A is inactive.
    assert!(markers.finish_read(&session, &old, true, base + Duration::from_secs(1)));
    assert_eq!(markers.rooms["A"].marked, "12");
    assert!(markers.rooms["A"].pending.is_none());
    assert_eq!(markers.rooms["B"].marked, "");

    // Returning to A with newer rows does not auto-mark them without intent.
    let selected = select(&mut session, "A");
    finish_history(&mut session, &selected, Vec::new(), Some("99"), true);
    assert!(
        markers
            .schedule(&session, view, base + Duration::from_secs(2))
            .is_none()
    );
    assert_eq!(markers.rooms["A"].marked, "12");

    // Polling a new row then explicitly arming reads the newer row, not 12 again.
    poll_messages(&mut session, vec![message("A", "13", "three")], None);
    markers.arm(&session);
    let next = issue_at(&mut markers, &session, view, base + Duration::from_secs(3));
    assert_eq!(next.message_id, "13");
    assert!(next.id > old.id);

    // A stale room snapshot cannot regress the confirmed watermark.
    let mut stale = room("A", 20);
    stale.last_read_message_id = "11".to_owned();
    set_rooms(&mut session, vec![stale]);
    markers.sync(&session);
    assert_eq!(markers.rooms["A"].marked, "12");
}

#[test]
fn manual_read_unread_races_suppress_and_reselect_arms_again() {
    let mut session = new_session(1);
    let mut a = room("A", 10);
    a.last_read_message_id = "10".to_owned();
    a.last_message = Some(parent("A", "12", "two"));
    set_rooms(&mut session, vec![a.clone(), room("B", 5)]);
    load_room(
        &mut session,
        "A",
        vec![message("A", "11", "one"), message("A", "12", "two")],
        Some("10"),
    );
    let view = ReadingView::ready();
    let base = Instant::now();
    let mut markers = ReadMarkers::new();
    markers.arm(&session);

    // Automatic pending prevents manual unread/read from racing it.
    let auto = issue_at(&mut markers, &session, view, base);
    assert!(
        markers
            .begin_manual(&session, "A", ManualKind::Unread, false)
            .is_none()
    );
    assert!(
        markers
            .begin_manual(&session, "A", ManualKind::Read, false)
            .is_none()
    );
    assert!(markers.finish_read(&session, &auto, true, base + Duration::from_secs(1)));

    // Unread success resets the watermark and suppresses until newer intent.
    let unread = markers
        .begin_manual(&session, "A", ManualKind::Unread, false)
        .expect("unread starts");
    assert_eq!(unread.kind(), MarkerKind::ManualUnread);
    assert!(unread.message_id.is_empty());
    assert!(
        markers
            .begin_manual(&session, "A", ManualKind::Read, false)
            .is_none()
    );
    assert!(
        markers
            .schedule(&session, view, base + Duration::from_secs(2))
            .is_none()
    );
    assert!(markers.finish_manual(&session, &unread, true));
    assert_eq!(markers.rooms["A"].marked, "");
    assert!(
        markers
            .schedule(&session, view, base + Duration::from_secs(2))
            .is_none()
    );

    // Newer explicit selection/send after unread success arms and reprocesses
    // the same visible tail with a fresh operation identity.
    markers.arm(&session);
    let after_unread = issue_at(&mut markers, &session, view, base + Duration::from_secs(3));
    assert_eq!(after_unread.message_id, "12");
    assert_ne!(after_unread.id, auto.id);
    assert!(!markers.finish_read(&session, &auto, true, base + Duration::from_secs(3)));
    assert!(markers.finish_read(&session, &after_unread, true, base + Duration::from_secs(4)));

    // A newer selection/send while manual unread is in flight supersedes the
    // pause, but unread still resets the watermark.
    let racing = markers
        .begin_manual(&session, "A", ManualKind::Unread, false)
        .expect("racing unread");
    markers.arm(&session);
    assert!(markers.finish_manual(&session, &racing, true));
    assert_eq!(markers.rooms["A"].marked, "");
    assert!(
        markers
            .schedule(&session, view, base + Duration::from_secs(5))
            .is_some()
    );

    // Explicit manual read observes its captured target monotonically.
    let manual_read = markers
        .begin_manual(&session, "A", ManualKind::Read, false)
        .expect("manual read");
    assert_eq!(manual_read.message_id, "12");
    assert!(markers.finish_manual(&session, &manual_read, true));
    assert!(
        markers
            .schedule(&session, view, base + Duration::from_secs(6))
            .is_none()
    );
    assert_eq!(markers.rooms["A"].marked, "12");

    // Inactive manual read uses the room's last message id.
    load_room(
        &mut session,
        "B",
        vec![message("B", "21", "bee")],
        Some("20"),
    );
    let inactive = markers
        .begin_manual(&session, "A", ManualKind::Read, false)
        .expect("inactive manual read");
    assert_eq!(inactive.room, "A");
    assert_eq!(inactive.message_id, "12");
    assert!(markers.finish_manual(&session, &inactive, true));
    assert_eq!(markers.rooms["A"].marked, "12");

    // Even with no pre-existing marker entry, an inactive manual read observes
    // its captured target when it settles.
    let mut isolated = ReadMarkers::new();
    let manual = isolated
        .begin_manual(&session, "A", ManualKind::Read, false)
        .expect("isolated inactive read");
    assert!(isolated.finish_manual(&session, &manual, true));
    assert_eq!(isolated.rooms["A"].marked, "12");
}

#[test]
fn manual_read_prefers_newer_sidebar_summary_over_warm_cached_tail() {
    let mut session = new_session(1);
    let mut a = room("A", 20);
    a.last_read_message_id = "10".to_owned();
    a.last_message = Some(parent("A", "12", "two"));
    let mut b = room("B", 10);
    b.last_read_message_id = "20".to_owned();
    b.last_message = Some(parent("B", "21", "bee"));
    set_rooms(&mut session, vec![a, b]);
    load_room(
        &mut session,
        "A",
        vec![message("A", "11", "one"), message("A", "12", "two")],
        Some("10"),
    );
    load_room(
        &mut session,
        "B",
        vec![message("B", "21", "bee")],
        Some("20"),
    );

    let mut a = room("A", 20);
    a.last_read_message_id = "10".to_owned();
    a.last_message = Some(parent("A", "15", "five"));
    let mut b = room("B", 10);
    b.last_read_message_id = "20".to_owned();
    b.last_message = Some(parent("B", "21", "bee"));
    set_rooms(&mut session, vec![a, b]);
    let warm = select(&mut session, "A");
    assert!(warm.warm);
    assert!(!session.fresh_loaded());

    let mut markers = ReadMarkers::new();
    let manual = markers
        .begin_manual(&session, "A", ManualKind::Read, false)
        .expect("warm sidebar read");
    assert_eq!(manual.message_id, "15");
    assert!(markers.finish_manual(&session, &manual, true));
    assert_eq!(markers.rooms["A"].marked, "15");
}

#[test]
fn manual_read_does_not_use_unconfirmed_warm_tail_above_summary() {
    let mut session = new_session(2);
    let mut a = room("A", 20);
    a.last_read_message_id = "10".to_owned();
    a.last_message = Some(parent("A", "15", "five"));
    let mut b = room("B", 10);
    b.last_read_message_id = "20".to_owned();
    b.last_message = Some(parent("B", "21", "bee"));
    set_rooms(&mut session, vec![a, b]);
    load_room(
        &mut session,
        "A",
        vec![message("A", "15", "five"), message("A", "16", "six")],
        Some("14"),
    );
    load_room(
        &mut session,
        "B",
        vec![message("B", "21", "bee")],
        Some("20"),
    );

    let mut a = room("A", 20);
    a.last_read_message_id = "10".to_owned();
    a.last_message = Some(parent("A", "15", "five"));
    let mut b = room("B", 10);
    b.last_read_message_id = "20".to_owned();
    b.last_message = Some(parent("B", "21", "bee"));
    set_rooms(&mut session, vec![a, b]);
    let warm = select(&mut session, "A");
    assert!(warm.warm);
    assert!(!session.fresh_loaded());

    let mut markers = ReadMarkers::new();
    let manual = markers
        .begin_manual(&session, "A", ManualKind::Read, false)
        .expect("warm summary read");
    assert_eq!(manual.message_id, "15");
}

#[test]
fn manual_read_uses_fresh_active_tail_but_context_uses_summary() {
    let mut session = new_session(1);
    let mut a = room("A", 10);
    a.last_read_message_id = "10".to_owned();
    a.last_message = Some(parent("A", "12", "two"));
    set_rooms(&mut session, vec![a, room("B", 5)]);
    load_room(
        &mut session,
        "A",
        vec![
            message("A", "11", "one"),
            message("A", "12", "two"),
            message("A", "13", "three"),
        ],
        Some("10"),
    );
    let mut a = room("A", 10);
    a.last_read_message_id = "10".to_owned();
    a.last_message = Some(parent("A", "12", "two"));
    set_rooms(&mut session, vec![a, room("B", 5)]);
    assert!(session.fresh_loaded());

    let mut markers = ReadMarkers::new();
    let fresh = markers
        .begin_manual(&session, "A", ManualKind::Read, false)
        .expect("fresh tail read");
    assert_eq!(fresh.message_id, "13");
    assert!(markers.finish_manual(&session, &fresh, true));
    let context = markers
        .begin_manual(&session, "A", ManualKind::Read, true)
        .expect("context summary read");
    assert_eq!(context.message_id, "12");
    assert!(markers.finish_manual(&session, &context, true));
    assert_eq!(markers.rooms["A"].marked, "13");
}

#[test]
fn manual_read_uses_inactive_deleted_snapshot_id_and_rejects_invalid_summaries() {
    let mut session = new_session(1);
    let mut a = room("A", 10);
    let mut deleted = parent("A", "12", "withdrawn preview");
    deleted.deleted = true;
    deleted.actor_type = "users".to_owned();
    deleted.system_message = true;
    deleted.reference_id = "11".to_owned();
    deleted.reactions_self.push("thumbs".to_owned());
    a.last_message = Some(deleted);
    a.last_message_preview = "withdrawn preview".to_owned();
    a.last_message_notifies = true;
    let mut b = room("B", 5);
    b.last_read_message_id = "20".to_owned();
    b.last_message = Some(parent("B", "21", "bee"));
    set_rooms(&mut session, vec![a, b]);
    load_room(
        &mut session,
        "B",
        vec![message("B", "21", "bee")],
        Some("20"),
    );

    let stored = session.room("A").unwrap().last_message.as_ref().unwrap();
    assert_eq!((stored.id.as_str(), stored.deleted), ("12", true));
    assert!(stored.text.is_empty());
    assert!(stored.author_id.is_empty());
    assert!(session.room("A").unwrap().last_message_preview.is_empty());
    assert!(!session.room("A").unwrap().last_message_notifies);

    let mut markers = ReadMarkers::new();
    let read = markers
        .begin_manual(&session, "A", ManualKind::Read, false)
        .expect("deleted snapshot read");
    assert_eq!(read.message_id, "12");
    assert!(markers.finish_manual(&session, &read, true));
    assert_eq!(markers.rooms["A"].marked, "12");

    // Invalid snapshots fail closed and expose no manual read target.
    for (token, id) in [
        ("B", "13"),
        ("A", ""),
        ("A", "0"),
        ("A", "012"),
        ("A", "13x"),
        ("A", "999999999999999999999999"),
    ] {
        let mut invalid = new_session(2);
        let mut a = room("A", 10);
        let mut deleted = parent(token, id, "withdrawn");
        deleted.deleted = true;
        a.last_message = Some(deleted);
        a.last_message_preview = "withdrawn".to_owned();
        let mut b = room("B", 5);
        b.last_read_message_id = "20".to_owned();
        b.last_message = Some(parent("B", "21", "bee"));
        set_rooms(&mut invalid, vec![a, b]);
        load_room(
            &mut invalid,
            "B",
            vec![message("B", "21", "bee")],
            Some("20"),
        );
        assert!(
            invalid.room("A").unwrap().last_message.is_none(),
            "{token}/{id}"
        );
        let mut markers = ReadMarkers::new();
        assert!(
            markers
                .begin_manual(&invalid, "A", ManualKind::Read, false)
                .is_none(),
            "{token}/{id}"
        );
    }

    // Missing summary data has no identity or manual target either.
    let mut missing = new_session(3);
    set_rooms(&mut missing, vec![room("A", 10), room("B", 5)]);
    load_room(
        &mut missing,
        "B",
        vec![message("B", "21", "bee")],
        Some("20"),
    );
    assert!(missing.room("A").unwrap().last_message.is_none());
    let mut markers = ReadMarkers::new();
    assert!(
        markers
            .begin_manual(&missing, "A", ManualKind::Read, false)
            .is_none()
    );
}

#[test]
fn manual_unread_ignores_consumed_room_watermark_until_newer_ack_or_explicit_read() {
    let mut session = new_session(1);
    let mut a = room("A", 10);
    a.last_read_message_id = "10".to_owned();
    a.last_message = Some(parent("A", "12", "two"));
    set_rooms(&mut session, vec![a, room("B", 5)]);
    load_room(
        &mut session,
        "A",
        vec![message("A", "11", "one"), message("A", "12", "two")],
        Some("10"),
    );
    let view = ReadingView::ready();
    let base = Instant::now();
    let mut markers = ReadMarkers::new();
    assert_eq!(markers.read_at_open(&session), Some("10"));
    markers.arm(&session);
    let initial = issue_at(&mut markers, &session, view, base);
    assert_eq!(initial.message_id, "12");
    assert!(markers.finish_read(&session, &initial, true, base));
    assert_eq!(markers.rooms["A"].marked, "12");

    // The snapshot now confirms lastRead=12. After unread success that stale
    // snapshot must not re-mark 12; a same-room rearm reads it again.
    let mut a = room("A", 10);
    a.last_read_message_id = "12".to_owned();
    a.last_message = Some(parent("A", "12", "two"));
    set_rooms(&mut session, vec![a, room("B", 5)]);
    markers.sync(&session);
    assert_eq!(markers.read_at_open(&session), Some("10"));
    let unread = markers
        .begin_manual(&session, "A", ManualKind::Unread, false)
        .expect("unread");
    assert!(markers.finish_manual(&session, &unread, true));
    assert_eq!(markers.rooms["A"].marked, "");
    assert_eq!(markers.rooms["A"].stale_read, "12");
    assert_eq!(markers.read_at_open(&session), Some("10"));
    markers.sync(&session);
    assert_eq!(markers.rooms["A"].marked, "");
    assert_eq!(markers.read_at_open(&session), Some("10"));
    markers.arm(&session);
    let reread = issue_at(&mut markers, &session, view, base + Duration::from_secs(1));
    assert_eq!(reread.message_id, "12");
    assert!(reread.id > initial.id);
    assert!(markers.finish_read(&session, &reread, true, base + Duration::from_secs(1)));
    assert_eq!(markers.rooms["A"].marked, "12");
    assert!(markers.rooms["A"].stale_read.is_empty());

    // Re-arm while unread is in flight supersedes the pause; the stale
    // snapshot still has to be ignored until the new read confirms 12.
    let racing = markers
        .begin_manual(&session, "A", ManualKind::Unread, false)
        .expect("racing unread");
    markers.arm(&session);
    assert!(markers.finish_manual(&session, &racing, true));
    assert_eq!(markers.rooms["A"].marked, "");
    assert_eq!(markers.rooms["A"].stale_read, "12");
    markers.sync(&session);
    assert_eq!(markers.rooms["A"].marked, "");
    let racing_read = issue_at(&mut markers, &session, view, base + Duration::from_secs(2));
    assert_eq!(racing_read.message_id, "12");
    assert!(racing_read.id > reread.id);
    assert!(markers.finish_read(&session, &racing_read, true, base + Duration::from_secs(2)));
    assert_eq!(markers.rooms["A"].marked, "12");
    assert!(markers.rooms["A"].stale_read.is_empty());

    // A newer room snapshot is a fresh server acknowledgement and is observed.
    let another_unread = markers
        .begin_manual(&session, "A", ManualKind::Unread, false)
        .expect("unread again");
    assert!(markers.finish_manual(&session, &another_unread, true));
    assert_eq!(markers.rooms["A"].marked, "");
    assert_eq!(markers.rooms["A"].stale_read, "12");
    let mut updated = room("A", 10);
    updated.last_read_message_id = "13".to_owned();
    updated.last_message = Some(parent("A", "13", "three"));
    let mut b = room("B", 5);
    b.last_read_message_id = "20".to_owned();
    b.last_message = Some(parent("B", "25", "bee"));
    set_rooms(&mut session, vec![updated, b]);
    markers.sync(&session);
    assert_eq!(markers.rooms["A"].marked, "13");
    assert!(markers.rooms["A"].stale_read.is_empty());
    assert_eq!(markers.read_at_open(&session), Some("10"));

    // An explicit read confirmation also clears the consumed watermark.
    let mut second = markers
        .begin_manual(&session, "A", ManualKind::Unread, false)
        .expect("another unread");
    assert!(markers.finish_manual(&session, &second, true));
    assert_eq!(markers.rooms["A"].stale_read, "13");

    // A read in another room doesn't clear A; an explicit read for A does.
    let _ = select(&mut session, "B");
    let other = markers
        .begin_manual(&session, "B", ManualKind::Read, true)
        .expect("read another room");
    assert_eq!(other.message_id, "25");
    assert!(markers.finish_manual(&session, &other, true));
    markers.sync(&session);
    assert_eq!(markers.rooms["A"].stale_read, "13");
    second = markers
        .begin_manual(&session, "A", ManualKind::Read, true)
        .expect("explicit read");
    assert_eq!(second.message_id, "13");
    assert!(markers.finish_manual(&session, &second, true));
    assert_eq!(markers.rooms["A"].marked, "13");
    assert!(markers.rooms["A"].stale_read.is_empty());
}

#[test]
fn repeated_manual_unread_preserves_consumed_watermark_and_read_at_open() {
    let mut session = new_session(1);
    let mut a = room("A", 10);
    a.last_read_message_id = "12".to_owned();
    a.last_message = Some(parent("A", "12", "two"));
    set_rooms(&mut session, vec![a, room("B", 5)]);
    load_room(
        &mut session,
        "A",
        vec![message("A", "11", "one"), message("A", "12", "two")],
        Some("10"),
    );
    let view = ReadingView::ready();
    let base = Instant::now();
    let mut markers = ReadMarkers::new();
    assert_eq!(markers.read_at_open(&session), Some("12"));
    assert_eq!(markers.rooms["A"].marked, "12");

    let first = markers
        .begin_manual(&session, "A", ManualKind::Unread, false)
        .expect("first unread");
    assert!(markers.finish_manual(&session, &first, true));
    assert_eq!(markers.rooms["A"].marked, "");
    assert_eq!(markers.rooms["A"].stale_read, "12");
    assert_eq!(markers.read_at_open(&session), Some("12"));

    // An empty or lower snapshot cannot erase the consumed watermark.
    let mut empty = room("A", 10);
    empty.last_message = Some(parent("A", "12", "two"));
    set_rooms(&mut session, vec![empty, room("B", 5)]);
    markers.sync(&session);
    assert_eq!(markers.rooms["A"].stale_read, "12");
    let second = markers
        .begin_manual(&session, "A", ManualKind::Unread, false)
        .expect("second unread");
    assert!(markers.finish_manual(&session, &second, true));
    assert_eq!(markers.rooms["A"].marked, "");
    assert_eq!(markers.rooms["A"].stale_read, "12");
    assert_eq!(markers.read_at_open(&session), Some("12"));

    let mut lower = room("A", 10);
    lower.last_read_message_id = "10".to_owned();
    lower.last_message = Some(parent("A", "12", "two"));
    set_rooms(&mut session, vec![lower, room("B", 5)]);
    markers.sync(&session);
    assert_eq!(markers.rooms["A"].marked, "");
    assert_eq!(markers.rooms["A"].stale_read, "12");
    assert_eq!(markers.read_at_open(&session), Some("12"));

    // A late pre-unread snapshot must still be ignored.
    let mut late = room("A", 10);
    late.last_read_message_id = "12".to_owned();
    late.last_message = Some(parent("A", "12", "two"));
    set_rooms(&mut session, vec![late, room("B", 5)]);
    markers.sync(&session);
    assert_eq!(markers.rooms["A"].marked, "");
    assert_eq!(markers.rooms["A"].stale_read, "12");
    assert_eq!(markers.read_at_open(&session), Some("12"));

    // Explicit re-arm reads the same tail and clears the consumed watermark.
    markers.arm(&session);
    let reread = issue_at(&mut markers, &session, view, base + Duration::from_secs(1));
    assert_eq!(reread.message_id, "12");
    assert!(markers.finish_read(&session, &reread, true, base + Duration::from_secs(1)));
    assert_eq!(markers.rooms["A"].marked, "12");
    assert!(markers.rooms["A"].stale_read.is_empty());
    assert_eq!(markers.read_at_open(&session), Some("12"));
}

#[test]
fn manual_operation_on_unselected_room_tracks_confirmation_and_purges_removed_room() {
    let mut session = new_session(1);
    let mut a = room("A", 10);
    a.last_message = Some(parent("A", "12", "two"));
    set_rooms(&mut session, vec![a, room("B", 5)]);
    load_room(
        &mut session,
        "B",
        vec![message("B", "21", "bee")],
        Some("20"),
    );
    let mut markers = ReadMarkers::new();
    assert!(!markers.rooms.contains_key("A"));

    // Successful manual read for an inactive never-selected room creates and
    // updates the marker entry even though none existed yet.
    let manual = markers
        .begin_manual(&session, "A", ManualKind::Read, false)
        .expect("manual read");
    assert!(!markers.rooms.contains_key("A"));
    assert!(markers.finish_manual(&session, &manual, true));
    assert_eq!(markers.rooms["A"].marked, "12");

    // Removing a room mid-operation must clear the manual state even when the
    // room had no marker entry, otherwise the next manual operation is blocked.
    let mut fresh = ReadMarkers::new();
    let inflight = fresh
        .begin_manual(&session, "A", ManualKind::Read, false)
        .expect("inactive manual read");
    assert!(!fresh.rooms.contains_key("A"));
    set_rooms(&mut session, vec![room("B", 5)]);
    assert!(!fresh.finish_manual(&session, &inflight, true));
    assert!(fresh.manual.is_none());
    let b_unread = fresh
        .begin_manual(&session, "B", ManualKind::Unread, false)
        .expect("next manual operation");
    assert!(fresh.finish_manual(&session, &b_unread, false));

    // Re-adding the same token starts fresh and rejects the old receipt/id.
    let mut a_again = room("A", 10);
    a_again.last_message = Some(parent("A", "12", "two"));
    set_rooms(&mut session, vec![a_again, room("B", 5)]);
    fresh.sync(&session);
    let replacement = fresh
        .begin_manual(&session, "A", ManualKind::Read, false)
        .expect("replacement manual read");
    assert_eq!(replacement.message_id, "12");
    assert!(replacement.id > inflight.id);
    assert!(!fresh.finish_manual(&session, &inflight, true));
    assert!(fresh.finish_manual(&session, &replacement, true));
    assert_eq!(fresh.rooms["A"].marked, "12");
}

#[test]
fn manual_unread_succeeds_for_inactive_never_selected_room() {
    let mut session = new_session(1);
    let mut a = room("A", 10);
    a.last_read_message_id = "12".to_owned();
    a.last_message = Some(parent("A", "12", "two"));
    let mut b = room("B", 5);
    b.last_read_message_id = "20".to_owned();
    b.last_message = Some(parent("B", "21", "bee"));
    set_rooms(&mut session, vec![a, b]);
    load_room(
        &mut session,
        "B",
        vec![message("B", "21", "bee")],
        Some("20"),
    );
    let mut markers = ReadMarkers::new();
    assert!(!markers.rooms.contains_key("A"));

    let unread = markers
        .begin_manual(&session, "A", ManualKind::Unread, false)
        .expect("inactive unread");
    assert_eq!(unread.kind(), MarkerKind::ManualUnread);
    assert_eq!(unread.room, "A");
    assert!(unread.message_id.is_empty());
    assert!(!markers.rooms.contains_key("A"));
    assert!(markers.finish_manual(&session, &unread, true));
    assert!(markers.manual.is_none());
    assert_eq!(markers.rooms["A"].marked, "");
    assert_eq!(markers.rooms["A"].stale_read, "12");

    let next = markers
        .begin_manual(&session, "A", ManualKind::Unread, false)
        .expect("second inactive unread");
    assert!(next.id > unread.id);
    assert!(markers.finish_manual(&session, &next, false));
}

#[test]
fn room_removal_and_account_rollover_purge_markers_and_reject_late_receipts() {
    let view = ReadingView::ready();
    let base = Instant::now();
    let mut session = new_session(1);
    set_rooms(&mut session, vec![room("A", 10), room("B", 5)]);
    load_room(
        &mut session,
        "A",
        vec![message("A", "12", "two")],
        Some("11"),
    );
    let mut markers = ReadMarkers::new();
    markers.arm(&session);
    let old = issue_at(&mut markers, &session, view, base);

    // Removing the room purges its marker and its pending operation.
    set_rooms(&mut session, vec![room("B", 5)]);
    markers.sync(&session);
    assert!(!markers.rooms.contains_key("A"));
    assert!(markers.read_at_open(&session).is_none());
    assert!(!markers.finish_read(&session, &old, true, base + Duration::from_secs(1)));

    // Re-adding the same token gets a fresh marker and unique operation id.
    set_rooms(&mut session, vec![room("A", 10), room("B", 5)]);
    load_room(
        &mut session,
        "A",
        vec![message("A", "12", "two")],
        Some("11"),
    );
    markers.arm(&session);
    let readded = issue_at(&mut markers, &session, view, base + Duration::from_secs(2));
    assert!(readded.id > old.id);
    assert_eq!(readded.message_id, "12");
    assert!(!markers.finish_read(&session, &old, true, base + Duration::from_secs(3)));
    assert!(markers.finish_read(&session, &readded, true, base + Duration::from_secs(3)));

    // An in-flight manual operation also belongs to the old generation.
    let stale_manual = markers
        .begin_manual(&session, "B", ManualKind::Unread, false)
        .expect("manual before generation switch");
    assert!(markers.manual.is_some());

    // A new login generation purges everything; old generation receipts fail.
    let mut replacement = new_session(2);
    set_rooms(&mut replacement, vec![room("A", 20)]);
    load_room(
        &mut replacement,
        "A",
        vec![message("A", "12", "two")],
        Some("11"),
    );
    markers.sync(&replacement);
    assert!(
        markers
            .rooms
            .get("A")
            .is_none_or(|marker| marker.marked.is_empty() && marker.pending.is_none())
    );
    assert!(markers.read_at_open(&replacement).is_none());
    assert!(markers.manual.is_none());
    assert!(!markers.finish_manual(&replacement, &stale_manual, true));
    assert!(!markers.finish_read(&replacement, &readded, true, base + Duration::from_secs(4)));

    markers.arm(&replacement);
    let fresh = issue_at(
        &mut markers,
        &replacement,
        view,
        base + Duration::from_secs(5),
    );
    assert_eq!(fresh.generation, 2);
    assert!(fresh.id > readded.id);
    assert!(!markers.finish_read(&replacement, &readded, true, base + Duration::from_secs(6)));
    assert!(markers.finish_read(&replacement, &fresh, true, base + Duration::from_secs(6)));
}

#[test]
fn clear_purges_state_and_keeps_operation_ids_monotonic() {
    let view = ReadingView::ready();
    let base = Instant::now();
    let mut session = new_session(1);
    set_rooms(&mut session, vec![room("A", 10), room("B", 5)]);
    load_room(
        &mut session,
        "A",
        vec![message("A", "12", "two")],
        Some("11"),
    );
    let mut markers = ReadMarkers::new();
    markers.arm(&session);
    let old_read = issue_at(&mut markers, &session, view, base);
    let old_manual = markers
        .begin_manual(&session, "B", ManualKind::Unread, false)
        .expect("manual before clear");

    markers.clear();
    assert!(markers.rooms.is_empty());
    assert!(markers.manual.is_none());
    assert!(!markers.finish_read(&session, &old_read, true, base));
    assert!(!markers.finish_manual(&session, &old_manual, true));

    markers.arm(&session);
    let fresh_read = issue_at(&mut markers, &session, view, base + Duration::from_secs(1));
    assert!(fresh_read.id > old_manual.id);
    assert!(!markers.finish_read(&session, &old_read, true, base + Duration::from_secs(1)));
    assert!(markers.finish_read(&session, &fresh_read, true, base + Duration::from_secs(1)));
    let fresh_manual = markers
        .begin_manual(&session, "B", ManualKind::Unread, false)
        .expect("manual after clear");
    assert!(fresh_manual.id > fresh_read.id);
    assert!(!markers.finish_manual(&session, &old_manual, true));
    assert!(markers.finish_manual(&session, &fresh_manual, false));
}

#[test]
fn readable_tail_ignores_hidden_events_blocks_send_ahead_and_rejects_malformed_ids() {
    let view = ReadingView::ready();
    let base = Instant::now();
    let mut session = new_session(1);
    set_rooms(&mut session, vec![room("A", 10)]);
    load_room(
        &mut session,
        "A",
        vec![message("A", "11", "one"), message("A", "12", "two")],
        Some("10"),
    );
    let mut markers = ReadMarkers::new();
    markers.arm(&session);

    let timer = markers.schedule(&session, view, base).expect("timer 12");
    // A hidden edit event advances the wire cursor to 13 but is not visible.
    poll_messages(&mut session, vec![edit_event("A", "13", "12", "TWO")], None);
    assert_eq!(session.forward_cursor(), "13");
    assert_eq!(session.timeline().last_id(), Some("12"));
    let handle = match markers.fire(&session, view, &timer, base + Duration::from_secs(1)) {
        FireOutcome::Issue(handle) => handle,
        other => panic!("unexpected {other:?}"),
    };
    assert_eq!(handle.message_id, "12");
    assert!(markers.finish_read(&session, &handle, true, base + Duration::from_secs(1)));

    // Send ack appends 14 ahead of the confirmed wire cursor (still 13).
    let mut authoring = Authoring::default();
    let _ = authoring.sign_in("profile-1");
    let _ = authoring.switch_room(Some("A"));
    authoring.set_writable(true);
    authoring.set_text("hello");
    let request = authoring.begin_send().expect("send request");
    let started = session.send(request).expect("send accepted");
    let send_handle = started.effect.handle().clone();
    let ack = message("A", "14", "hello");
    match session.finish_send(&send_handle, Ok::<_, Failure>(ack)) {
        Completion::Applied(_) => {}
        Completion::Stale => panic!("send stale"),
    }
    assert_eq!(session.timeline().last_id(), Some("14"));
    assert_eq!(session.forward_cursor(), "13");
    assert!(
        markers
            .schedule(&session, view, base + Duration::from_secs(2))
            .is_none()
    );
    let manual = markers
        .begin_manual(&session, "A", ManualKind::Read, false)
        .expect("fresh ACK target");
    assert_eq!(manual.message_id, "14");
    // Settle as failed so the existing automatic cursor-gate assertions below
    // remain unchanged; the explicit target above is the contract under test.
    assert!(markers.finish_manual(&session, &manual, false));
    assert!(
        markers
            .schedule(&session, view, base + Duration::from_secs(2))
            .is_none()
    );

    // Cursor confirmation of 14 unblocks the read.
    poll_messages(&mut session, Vec::new(), Some("14"));
    let timer = markers
        .schedule(&session, view, base + Duration::from_secs(3))
        .expect("timer 14");
    let handle = match markers.fire(&session, view, &timer, base + Duration::from_secs(4)) {
        FireOutcome::Issue(handle) => handle,
        other => panic!("unexpected {other:?}"),
    };
    assert_eq!(handle.message_id, "14");
    assert!(markers.finish_read(&session, &handle, true, base + Duration::from_secs(4)));

    // Numeric ordering: 15 follows 14; malformed IDs never become readable.
    poll_messages(&mut session, vec![message("A", "15", "next")], None);
    let timer = markers
        .schedule(&session, view, base + Duration::from_secs(5))
        .expect("timer 15");
    let handle = match markers.fire(&session, view, &timer, base + Duration::from_secs(6)) {
        FireOutcome::Issue(handle) => handle,
        other => panic!("unexpected {other:?}"),
    };
    assert_eq!(handle.message_id, "15");
    assert!(markers.finish_read(&session, &handle, true, base + Duration::from_secs(6)));

    // Malformed visible id or cursor fails closed.
    let mut bad = new_session(2);
    set_rooms(&mut bad, vec![room("A", 10)]);
    load_room(&mut bad, "A", vec![message("A", "12", "two")], Some("11"));
    poll_messages(&mut bad, Vec::new(), Some("12x"));
    markers.arm(&bad);
    assert!(markers.schedule(&bad, view, base).is_none());

    let mut bad_tail = new_session(3);
    set_rooms(&mut bad_tail, vec![room("A", 10)]);
    load_room(
        &mut bad_tail,
        "A",
        vec![message("A", "012", "leading zero")],
        Some("11"),
    );
    markers.arm(&bad_tail);
    assert!(markers.schedule(&bad_tail, view, base).is_none());

    let mut bad_read = new_session(5);
    let mut malformed_read_room = room("A", 10);
    malformed_read_room.last_read_message_id = "12x".to_owned();
    set_rooms(&mut bad_read, vec![malformed_read_room]);
    load_room(
        &mut bad_read,
        "A",
        vec![message("A", "12", "two")],
        Some("11"),
    );
    assert_eq!(markers.read_at_open(&bad_read), None);
    markers.arm(&bad_read);
    assert!(markers.schedule(&bad_read, view, base).is_some());

    // Numeric order is not lexicographic: 9 then 10, and stale snapshots do not regress.
    let mut numeric = new_session(4);
    let mut numeric_room = room("A", 10);
    numeric_room.last_read_message_id = "9".to_owned();
    set_rooms(&mut numeric, vec![numeric_room]);
    load_room(
        &mut numeric,
        "A",
        vec![message("A", "9", "nine"), message("A", "10", "ten")],
        Some("8"),
    );
    assert_eq!(markers.read_at_open(&numeric), Some("9"));
    markers.arm(&numeric);
    let handle = issue_at(&mut markers, &numeric, view, base);
    assert_eq!(handle.message_id, "10");
    assert!(markers.finish_read(&numeric, &handle, true, base));
    assert_eq!(markers.rooms["A"].marked, "10");
}

#[test]
fn read_at_open_is_stable_for_same_selection_and_refreshes_on_new_selection() {
    let mut session = new_session(1);
    let mut a = room("A", 20);
    a.last_read_message_id = "10".to_owned();
    let mut b = room("B", 10);
    b.last_read_message_id = "20".to_owned();
    set_rooms(&mut session, vec![a, b]);
    load_room(
        &mut session,
        "A",
        vec![message("A", "11", "one"), message("A", "12", "two")],
        Some("10"),
    );
    let mut markers = ReadMarkers::new();
    assert_eq!(markers.read_at_open(&session), Some("10"));
    markers.arm(&session);
    let handle = issue_at(&mut markers, &session, ReadingView::ready(), Instant::now());
    assert!(markers.finish_read(&session, &handle, true, Instant::now()));
    assert_eq!(markers.read_at_open(&session), Some("10"));

    // A room snapshot advancing lastRead during the same selection does not
    // move the read-at-open boundary, though it observes the marker.
    let mut updated = room("A", 20);
    updated.last_read_message_id = "12".to_owned();
    let mut b_updated = room("B", 10);
    b_updated.last_read_message_id = "20".to_owned();
    set_rooms(&mut session, vec![updated, b_updated]);
    markers.sync(&session);
    assert_eq!(markers.rooms["A"].marked, "12");
    assert_eq!(markers.read_at_open(&session), Some("10"));

    // New selection gets its own boundary; returning to A sees the new selection.
    load_room(
        &mut session,
        "B",
        vec![message("B", "21", "bee")],
        Some("20"),
    );
    assert_eq!(markers.read_at_open(&session), Some("20"));
    let _ = select(&mut session, "A");
    // Reconcile happens through read_at_open.
    assert_eq!(markers.read_at_open(&session), Some("12"));
}

#[test]
fn sidebar_refresh_45s_coalesces_pending_and_throttles_independently_for_30s() {
    let base = Instant::now();
    let mut sidebar = SidebarRefresh::new(base);
    assert_eq!(SIDEBAR_REFRESH, Duration::from_secs(45));
    assert_eq!(SIDEBAR_BACKOFF, Duration::from_secs(30));
    assert!(!sidebar.pending());
    assert!(!sidebar.tick(base));
    assert!(!sidebar.tick(base + Duration::from_secs(44)));
    assert!(sidebar.tick(base + Duration::from_secs(45)));
    assert!(sidebar.pending());
    assert!(!sidebar.tick(base + Duration::from_secs(45)));

    // Pending work coalesces while the core session owns the in-flight check.
    sidebar.started(false);
    assert!(sidebar.pending());
    assert!(sidebar.completed(base + Duration::from_secs(45)));
    sidebar.started(true);
    assert!(!sidebar.pending());
    assert!(!sidebar.completed(base + Duration::from_secs(45)));

    assert!(sidebar.request(base + Duration::from_secs(46)));
    assert!(sidebar.request(base + Duration::from_secs(46)));
    assert!(sidebar.pending());
    assert!(sidebar.completed(base + Duration::from_secs(46)));
    sidebar.started(true);
    assert!(!sidebar.pending());

    // Sidebar 429 starts an independent 30 s backoff and drops pending work.
    let mut throttled = SidebarRefresh::new(base);
    assert!(throttled.request(base + Duration::from_secs(1)));
    assert!(throttled.pending());
    let throttle_at = base + Duration::from_secs(20);
    throttled.throttle(throttle_at);
    assert!(!throttled.pending());
    assert_eq!(
        throttled.backoff_until(),
        Some(throttle_at + Duration::from_secs(30))
    );
    assert!(!throttled.request(throttle_at + Duration::from_secs(5)));
    assert!(!throttled.pending());
    // The 45 s periodic tick at base+45 falls inside backoff (until base+50).
    assert!(!throttled.tick(base + Duration::from_secs(45)));
    assert!(!throttled.pending());
    assert_eq!(
        throttled.delay(base + Duration::from_secs(45)),
        Duration::from_secs(5)
    );
    assert!(!throttled.tick(base + Duration::from_secs(49)));
    assert!(!throttled.pending());
    assert!(throttled.tick(base + Duration::from_secs(50)));
    assert!(throttled.pending());
    assert!(throttled.completed(base + Duration::from_secs(50)));
    throttled.started(true);
    assert!(!throttled.tick(base + Duration::from_secs(50)));
    // The periodic schedule advanced independently despite the skipped tick.
    assert!(throttled.tick(base + Duration::from_secs(90)));

    // A user refresh that wins the race to the retry deadline consumes it.
    let now = base + Duration::from_secs(90);
    throttled.throttle(now);
    let deadline = now + SIDEBAR_BACKOFF;
    assert!(throttled.request(deadline));
    throttled.started(true);
    assert!(!throttled.tick(deadline));
    assert_eq!(throttled.delay(deadline), Duration::from_secs(15));

    // The periodic and retry deadlines may also coincide.
    let mut coincident = SidebarRefresh::new(base);
    coincident.throttle(base + SIDEBAR_REFRESH - SIDEBAR_BACKOFF);
    assert!(coincident.request(base + SIDEBAR_REFRESH));
    coincident.started(true);
    assert!(!coincident.tick(base + SIDEBAR_REFRESH));
    assert!(!coincident.pending());
}

#[test]
fn poll_fallback_switches_between_1s_and_30s_with_push_or_429_and_coalesces_reloads() {
    let mut poll = PollSchedule::new();
    assert_eq!(POLL_REGULAR, Duration::from_secs(1));
    assert_eq!(POLL_SLOW, Duration::from_secs(30));
    assert_eq!(poll.interval(), Duration::from_secs(1));
    assert!(!poll.push_connected());
    assert!(!poll.throttled());

    assert!(poll.set_push_connected(true));
    assert_eq!(poll.interval(), Duration::from_secs(30));
    assert!(!poll.set_push_connected(true));
    assert!(poll.throttle());
    assert_eq!(poll.interval(), Duration::from_secs(30));
    assert!(poll.clear_throttle());
    assert!(!poll.clear_throttle());
    assert_eq!(poll.interval(), Duration::from_secs(30));

    assert!(poll.set_push_connected(false));
    assert_eq!(poll.interval(), Duration::from_secs(1));
    assert!(poll.throttle());
    assert_eq!(poll.interval(), Duration::from_secs(30));
    assert!(!poll.throttle());
    assert!(poll.clear_throttle());
    assert_eq!(poll.interval(), Duration::from_secs(1));

    poll.set_push_connected(true);
    poll.throttle();
    poll.reset();
    assert_eq!(poll.interval(), Duration::from_secs(1));
    assert!(!poll.push_connected());
    assert!(!poll.throttled());
    assert!(poll.invalidated.is_none());
}

#[test]
fn push_tail_reload_respects_session_inflight_and_selection() {
    assert_eq!(PUSH_DELAY, Duration::from_millis(100));
    let mut session = new_session(1);
    set_rooms(&mut session, vec![room("A", 10), room("B", 5)]);
    load_room(
        &mut session,
        "A",
        vec![message("A", "12", "two")],
        Some("11"),
    );
    let mut poll = PollSchedule::new();
    assert!(poll.invalidate(&session, Some("B")));
    assert!(poll.push_due());
    assert!(poll.take_reload(&mut session, false).is_none());
    assert!(poll.invalidate(&session, Some("A")));
    assert!(!poll.invalidate(&session, None));
    assert!(poll.take_reload(&mut session, false).is_none());
    let held = session.request_poll().unwrap();
    assert!(poll.push_due());
    assert!(!poll.push_due());
    assert!(poll.take_reload(&mut session, false).is_none());
    assert!(matches!(
        session.finish_page(held.handle(), Ok::<_, Failure>(MessagePage::default())),
        Completion::Applied(_)
    ));
    let retry = poll.take_reload(&mut session, false).unwrap();
    assert!(matches!(
        session.finish_page(retry.handle(), Ok::<_, Failure>(MessagePage::default())),
        Completion::Applied(_)
    ));
    assert!(poll.take_reload(&mut session, false).is_none());
    assert!(poll.invalidate(&session, None));
    load_room(
        &mut session,
        "B",
        vec![message("B", "13", "other")],
        Some("12"),
    );
    assert!(poll.push_due());
    assert!(poll.take_reload(&mut session, false).is_none());
}

#[test]
fn local_input_activity_thresholds_are_local_and_resume_immediately() {
    let start = Instant::now();
    let mut activity = InputActivity::new(start);
    assert_eq!(ACTIVITY_CHECK, Duration::from_secs(30));
    assert_eq!(activity.state(), ActivityState::Active);
    assert!(!activity.check(start + Duration::from_secs(300) - Duration::from_millis(1)));
    assert!(activity.check(start + Duration::from_secs(300)));
    assert_eq!(activity.state(), ActivityState::Idle);
    assert!(!activity.check(start + Duration::from_secs(900) - Duration::from_millis(1)));
    assert!(activity.check(start + Duration::from_secs(900)));
    assert_eq!(activity.state(), ActivityState::Away);
    assert!(!activity.check(start + Duration::from_secs(1200)));
    assert!(activity.input(start + Duration::from_secs(1260)));
    assert_eq!(activity.state(), ActivityState::Active);
    assert!(!activity.input(start + Duration::from_secs(1320)));
    assert!(!activity.check(start + Duration::from_secs(1560)));
    assert!(activity.check(start + Duration::from_secs(1620)));
    assert_eq!(activity.state(), ActivityState::Idle);
    assert!(activity.input(start + Duration::from_secs(1680)));
    assert!(activity.check(start + Duration::from_secs(3600)));
    assert_eq!(activity.state(), ActivityState::Away);
}

fn seen_session(room_type: i32, common: &str, messages: Vec<Message>) -> Session {
    let mut capabilities = Capabilities::default();
    capabilities.chat.has_read_privacy = true;
    capabilities.chat.read_privacy = false;
    capabilities.insert_feature("chat-read-status");
    let mut session = Session::new(identity(1));
    session.set_capabilities(capabilities);
    let mut a = room("A", 10);
    a.room_type = room_type;
    a.last_common_read_message_id = common.to_owned();
    set_rooms(&mut session, vec![a]);
    load_room(&mut session, "A", messages, Some("8"));
    session
}

#[test]
fn seen_indicator_requires_direct_room_enabled_privacy_common_progress_and_own_user_row() {
    assert_eq!(
        seen_id(
            &seen_session(
                1,
                "10",
                vec![message("A", "9", "nine"), message("A", "10", "ten")]
            ),
            false
        ),
        Some("10")
    );
    assert_eq!(
        seen_id(
            &seen_session(1, "10", vec![message("A", "9", "nine")]),
            false
        ),
        Some("9")
    );
    assert_eq!(
        seen_id(
            &seen_session(1, "9", vec![message("A", "10", "ten")]),
            false
        ),
        None
    );
    assert!(seen_through("9", "10"));
    assert!(seen_through("10", "10"));
    assert!(!seen_through("10", "9"));
    assert!(!seen_through("0", "10"));
    // A newer, unseen send must not make the earlier receipt disappear.
    assert_eq!(
        seen_id(
            &seen_session(
                1,
                "9",
                vec![message("A", "9", "nine"), message("A", "10", "ten")]
            ),
            false
        ),
        Some("9")
    );
    // Group rooms never show a direct-message seen marker.
    assert_eq!(
        seen_id(
            &seen_session(2, "10", vec![message("A", "10", "ten")]),
            false
        ),
        None
    );
    // Saving a preference hides the indicator immediately.
    assert_eq!(
        seen_id(
            &seen_session(1, "10", vec![message("A", "10", "ten")]),
            true
        ),
        None
    );
    // Read privacy disabled or unadvertised hides it.
    let mut no_advert = seen_session(1, "10", vec![message("A", "10", "ten")]);
    let mut caps = no_advert.capabilities().cloned().unwrap_or_default();
    caps.chat.has_read_privacy = false;
    no_advert.set_capabilities(caps);
    assert_eq!(seen_id(&no_advert, false), None);
    let mut hidden = seen_session(1, "10", vec![message("A", "10", "ten")]);
    let mut caps = hidden.capabilities().cloned().unwrap_or_default();
    caps.chat.read_privacy = true;
    hidden.set_capabilities(caps);
    assert_eq!(seen_id(&hidden, false), None);

    // Malformed common-read/own ids fail closed.
    for malformed in ["", "abc", "0", "010", "12x", "999999999999999999999999"] {
        assert_eq!(
            seen_id(
                &seen_session(1, malformed, vec![message("A", "10", "ten")]),
                false
            ),
            None
        );
        assert_eq!(
            seen_id(
                &seen_session(1, "10", vec![message("A", malformed, "bad")]),
                false
            ),
            None
        );
    }

    // Another user's message, bot/bridge actors and deleted rows are not seen.
    assert_eq!(
        seen_id(
            &seen_session(1, "10", vec![message_by("A", "10", "bob", "users")]),
            false
        ),
        None
    );
    assert_eq!(
        seen_id(
            &seen_session(1, "10", vec![message_by("A", "10", "alice", "bots")]),
            false
        ),
        None
    );
    assert_eq!(
        seen_id(
            &seen_session(1, "10", vec![message_by("A", "10", "alice", "bridges")]),
            false
        ),
        None
    );
    let mut deleted = message("A", "10", "gone");
    deleted.deleted = true;
    assert_eq!(
        seen_id(
            &seen_session(1, "10", vec![message("A", "9", "old"), deleted]),
            false
        ),
        Some("9")
    );
    let mut system = message("A", "10", "system");
    system.system_message = true;
    // Talk also uses system events for user-authored file and poll cards.
    // Both have a normal receipt in the chat view.
    let mut shared_file = system.clone();
    shared_file.system_message_type = "file_shared".into();
    let mut file = talk_api::MessageParameter::default();
    file.parameter_type = "file".into();
    shared_file.message_parameters.push(file);
    let mut poll = system.clone();
    poll.system_message_type = "poll_created".into();
    poll.poll = Some(Box::default());
    for card in [shared_file, poll] {
        let session = seen_session(1, "10", vec![card, message("A", "11", "later")]);
        assert_eq!(seen_id(&session, false), Some("10"));
    }
    assert_eq!(
        seen_id(
            &seen_session(1, "10", vec![message("A", "9", "old"), system]),
            false
        ),
        Some("9")
    );

    // A local send ACK is not seen until the known common-read marker reaches it.
    let mut ack_session = seen_session(1, "11", vec![message_by("A", "11", "bob", "users")]);
    let mut authoring = Authoring::default();
    let _ = authoring.sign_in("profile-1");
    let _ = authoring.switch_room(Some("A"));
    authoring.set_writable(true);
    authoring.set_text("mine");
    let request = authoring.begin_send().expect("send request");
    let started = ack_session.send(request).expect("send accepted");
    let send_handle = started.effect.handle().clone();
    let ack = message("A", "12", "mine");
    match ack_session.finish_send(&send_handle, Ok::<_, Failure>(ack)) {
        Completion::Applied(_) => {}
        Completion::Stale => panic!("send stale"),
    }
    assert_eq!(seen_id(&ack_session, false), None);
    let mut seen_after = seen_session(
        1,
        "12",
        vec![
            message_by("A", "11", "bob", "users"),
            message("A", "12", "mine"),
        ],
    );
    assert_eq!(seen_id(&seen_after, false), Some("12"));
    seen_after.invalidate();
    assert_eq!(seen_id(&seen_after, false), None);
}

#[test]
fn debug_output_does_not_leak_room_or_message_identifiers() {
    let handle = MarkerHandle {
        generation: 1,
        id: 7,
        room: "secret-room".to_owned(),
        message_id: "secret-message".to_owned(),
        kind: MarkerKind::AutoRead,
    };
    let timer = ReadTimer {
        generation: 1,
        id: 8,
        deadline: Instant::now() + READ_DELAY,
    };
    let mut markers = ReadMarkers::new();
    markers.rooms.insert(
        "secret-room".to_owned(),
        RoomMarker {
            marked: "secret-message".to_owned(),
            pending: Some(handle.clone()),
            retry_at: None,
            stale_read: "secret-message".to_owned(),
        },
    );
    for debug in [
        format!("{handle:?}"),
        format!("{timer:?}"),
        format!("{:?}", FireOutcome::Issue(handle)),
        format!("{markers:?}"),
    ] {
        assert!(!debug.contains("secret-room"), "{debug}");
        assert!(!debug.contains("secret-message"), "{debug}");
    }
}

#[test]
fn alerts_use_the_accepted_room_and_remember_suppressed_messages() {
    use crate::driver::{Delivery, Payload};
    let mut core = new_session(1);
    let mut a = room("A", 1);
    a.notification_level = NotificationLevel::Always;
    let mut b = room("B", 2);
    b.notification_level = NotificationLevel::Always;
    set_rooms(&mut core, vec![a.clone(), b.clone()]);
    load_room(
        &mut core,
        "A",
        vec![message_by("A", "1", "bob", "users")],
        Some("1"),
    );
    let mut alerts = Alerts::default();
    assert!(!alerts.accept(&core, "A", "1", true));
    assert!(!alerts.accept(&core, "A", "1", false));

    let mut last = parent("B", "1", "hi");
    last.author_id = "bob".into();
    last.message_type = "comment".into();
    b.last_message = Some(last);
    b.last_message_notifies = true;
    b.unread_message_count = 1;
    let mut list = ConversationList::default();
    // A burst of system summaries must not consume the candidate limit.
    let mut system = b.clone();
    system.last_message.as_mut().unwrap().system_message = true;
    list.conversations = vec![system; 256];
    list.conversations.extend([a, b]);
    let delivery = Delivery {
        handle: core.begin_rooms_refresh().unwrap().handle().clone(),
        result: Ok(Payload::Rooms(list)),
    };
    let mut candidates = Alerts::candidates(&core, &delivery, AlertMode::Looking);
    assert_eq!(candidates.len(), 1);
    assert!(matches!(delivery.apply(&mut core), Completion::Applied(_)));
    alerts.filter(&core, &mut candidates, AlertMode::Looking);
    assert_eq!(candidates, [("B".into(), "1".into())]);
}
