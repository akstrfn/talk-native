use std::time::Instant;

use super::*;
use crate::composer::{Authoring, Draft, RecoveryError, RecoveryTarget, Reply, SendId};
use crate::rooms::RoomFilter;
use crate::session::cache::{MAX_CACHE_BYTES, MAX_CACHED_ROOMS};
use crate::sync::{FireOutcome, ManualKind, READ_DELAY, ReadMarkers, ReadingView, seen_id};
use crate::timeline::ListChange;
use talk_api::{
    Capabilities, ConversationList, ErrorCategory, MessagePage, MessageParameter, MessageReference,
    Poll, PollVoteDetail,
};

fn account(generation: u64) -> AccountIdentity {
    AccountIdentity {
        profile_id: "profile-1".to_owned(),
        generation,
        user_id: "alice".to_owned(),
    }
}

fn new_session(generation: u64) -> Session {
    let mut value = Session::new(account(generation));
    value.set_capabilities(Capabilities::default());
    value
}

fn new_session_with_features(generation: u64, features: &[&str]) -> Session {
    let mut capabilities = Capabilities::default();
    for feature in features {
        capabilities.insert_feature(*feature);
    }
    let mut value = Session::new(account(generation));
    value.set_capabilities(capabilities);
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
    value.timestamp = id.parse::<i64>().ok().or(Some(1));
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

fn with_parent(mut value: Message, token: &str, id: &str, text: &str) -> Message {
    value.parent = Some(Box::new(parent(token, id, text)));
    value
}

fn tombstone(token: &str, id: &str) -> Message {
    let mut value = message(token, id, "deleted");
    value.deleted = true;
    value
}

fn edit_event(token: &str, id: &str, target: &str, text: &str, timestamp: i64) -> Message {
    let mut value = message(token, id, "");
    value.system_message = true;
    value.system_message_type = "message_edited".to_owned();
    value.timestamp = Some(timestamp);
    let mut reference = parent(token, target, text);
    reference.timestamp = Some(timestamp);
    value.parent = Some(Box::new(reference));
    value
}

fn delete_event(token: &str, id: &str, target: &str) -> Message {
    let mut value = message(token, id, "");
    value.system_message = true;
    value.system_message_type = "message_deleted".to_owned();
    value.parent = Some(Box::new(parent(token, target, "")));
    value
}

fn reaction_event(
    token: &str,
    id: &str,
    target: &str,
    parent_reactions: Option<&[(&str, i32)]>,
    self_reactions: &[&str],
) -> Message {
    let mut value = message(token, id, "");
    value.system_message = true;
    value.system_message_type = "reaction".to_owned();
    let mut reference = parent(token, target, "");
    if let Some(reactions) = parent_reactions {
        reference.reactions = Some(
            reactions
                .iter()
                .map(|(e, c)| ((*e).to_owned(), *c))
                .collect(),
        );
    }
    reference.reactions_self = self_reactions.iter().map(|e| (*e).to_owned()).collect();
    value.parent = Some(Box::new(reference));
    value
}

fn page(messages: Vec<Message>, last_given: Option<&str>) -> MessagePage {
    let mut value = MessagePage::default();
    value.messages = messages;
    value.last_given_message_id = last_given.map(ToOwned::to_owned);
    value
}

fn page_with_common(
    messages: Vec<Message>,
    last_given: Option<&str>,
    common: Option<&str>,
) -> MessagePage {
    let mut value = page(messages, last_given);
    value.last_common_read_message_id = common.map(ToOwned::to_owned);
    value
}

fn not_modified(last_given: Option<&str>) -> MessagePage {
    let mut value = page(Vec::new(), last_given);
    value.not_modified = true;
    value
}

fn not_modified_with_common(last_given: Option<&str>, common: Option<&str>) -> MessagePage {
    let mut value = page_with_common(Vec::new(), last_given, common);
    value.not_modified = true;
    value
}

fn list(rooms: Vec<Conversation>) -> ConversationList {
    let mut value = ConversationList::default();
    value.conversations = rooms;
    value
}

fn ok<T>(value: T) -> Result<T, Failure> {
    Ok(value)
}

fn err<T>(failure: Failure) -> Result<T, Failure> {
    Err(failure)
}

fn auth_failure() -> Failure {
    Failure::Http(401)
}

fn access_failure(status: u16) -> Failure {
    Failure::Http(status)
}

fn api_failure(
    http_status: Option<u16>,
    ocs_status: Option<i32>,
    category: ErrorCategory,
) -> Failure {
    let mut error = talk_api::Installation::parse("not a url").expect_err("invalid server URL");
    error.category = category;
    error.http_status = http_status;
    error.ocs_status = ocs_status;
    Failure::Api(error)
}

fn ocs_failure(status: i32) -> Failure {
    api_failure(Some(200), Some(status), ErrorCategory::ProtocolError)
}

fn network_failure() -> Failure {
    Failure::Category(ErrorCategory::Network)
}

fn set_rooms(session: &mut Session, rooms: Vec<Conversation>) -> Update {
    let effect = session.begin_rooms_refresh().expect("rooms effect");
    let handle = effect.handle().clone();
    match session.finish_rooms(&handle, ok(list(rooms))) {
        Completion::Applied(update) => update,
        Completion::Stale => panic!("current rooms request was stale"),
    }
}

fn apply_delta(mut list: Vec<String>, delta: &ListDelta) -> Vec<String> {
    assert!(!delta.reset, "unexpected reset");
    for change in &delta.changes {
        match change {
            ListChange::Remove { at, count } => {
                list.drain(*at..*at + *count);
            }
            ListChange::Insert { at, ids } => {
                list.splice(*at..*at, ids.iter().cloned());
            }
            ListChange::Update { .. } => {}
        }
    }
    list
}

fn visible(session: &Session) -> Vec<String> {
    session.rooms().visible_tokens().to_vec()
}

fn row_ids(session: &Session) -> Vec<String> {
    session
        .timeline()
        .rows()
        .iter()
        .map(|row| row.id.clone())
        .collect()
}

fn complete_page(session: &mut Session, handle: &RequestHandle, value: MessagePage) -> Update {
    applied(session.finish_page(handle, ok(value)))
}

fn finish_send(session: &mut Session, handle: &RequestHandle, value: Message) -> Update {
    match session.finish_send(handle, ok(value)) {
        Completion::Applied(update) => update,
        Completion::Stale => panic!("current send request was stale"),
    }
}

fn start_poll(session: &mut Session) -> Effect {
    session.request_poll().expect("poll effect")
}

fn start_older(session: &mut Session) -> Effect {
    session.request_older().expect("older effect")
}

fn select_loaded(
    session: &mut Session,
    token: &str,
    messages: Vec<Message>,
    last_given: Option<&str>,
) -> Selection {
    let selection = match session.select(token) {
        SelectOutcome::Selected(selection) => selection,
        other => panic!("unexpected {other:?}"),
    };
    let effect = selection.effect.clone().expect("history effect");
    complete_page(session, effect.handle(), page(messages, last_given));
    selection
}

fn authoring_on(account_id: &str, session: &Session, room: &str) -> Authoring {
    let mut value = Authoring::default();
    let _ = value.sign_in(account_id);
    let _ = value.switch_room(Some(room));
    value.set_writable(session.can_send());
    value
}

fn sync_authoring(authoring: &mut Authoring, session: &Session, room: Option<&str>) {
    let _ = authoring.switch_room(room);
    authoring.set_writable(session.can_send());
}

fn queue_text(
    authoring: &mut Authoring,
    session: &mut Session,
    text: &str,
) -> Result<(SendStarted, SendId), SendRejected> {
    authoring.set_text(text);
    let request = authoring.begin_send().expect("authoring begin_send");
    let id = request.id;
    match session.send(request) {
        Ok(started) => Ok((started, id)),
        Err(rejected) => {
            let _ = authoring.send_failed(rejected.id);
            Err(rejected)
        }
    }
}

fn settle_succeeded(authoring: &mut Authoring, update: &Update) -> Vec<SendId> {
    let mut ids = Vec::new();
    for settlement in &update.settled_sends {
        assert_eq!(settlement.outcome, SendOutcome::Succeeded);
        assert!(authoring.send_succeeded(settlement.id));
        ids.push(settlement.id);
    }
    ids
}

fn settle_failed(
    authoring: &mut Authoring,
    update: &Update,
) -> Vec<Result<RecoveryTarget, RecoveryError>> {
    let mut results = Vec::new();
    for settlement in &update.settled_sends {
        assert_eq!(settlement.outcome, SendOutcome::Failed);
        results.push(authoring.send_failed(settlement.id));
    }
    results
}

#[test]
fn context_and_confirmed_changes_do_not_restore_withdrawn_messages() {
    let mut s = new_session(1);
    set_rooms(&mut s, vec![room("a", 1)]);
    let row = message("a", "4", "old");
    let reply = with_parent(message("a", "5", "reply"), "a", "4", "old");
    select_loaded(&mut s, "a", vec![row.clone(), reply.clone()], Some("4"));
    let mut edit = row.clone();
    edit.text = "changed".into();
    edit.last_edited_timestamp = Some(6);
    s.patch_message(edit).unwrap();
    assert_eq!(
        s.message("5").unwrap().parent.as_ref().unwrap().text,
        "changed"
    );
    assert!(!s.timeline().allows_snippet("4"));
    assert_eq!(
        s.patch_message(tombstone("a", "4")).unwrap().withdrawn,
        ["4"]
    );
    assert_eq!(s.forward_cursor(), "5");
    assert!(s.message("5").unwrap().parent.is_none());
    let rows = s.timeline().context_rows(vec![
        row,
        reply,
        message("a", "2", "secret"),
        delete_event("a", "7", "2"),
        message("a", "3", "old"),
        edit_event("a", "8", "3", "new", 8),
    ]);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].text, "new");
    assert!(rows[1].parent.is_none());
}

#[test]
fn closed_poll_rejects_reopening_and_missing_settings() {
    let mut s = new_session(1);
    set_rooms(&mut s, vec![room("a", 1)]);
    let mut p = Poll::default();
    p.id = "10".into();
    p.question = "Question".into();
    p.options = vec!["a".into(), "b".into()];
    p.has_settings = true;
    p.status = 1;
    let mut row = message("a", "4", "poll");
    row.poll = Some(Box::new(p.clone()));
    select_loaded(&mut s, "a", vec![row], Some("4"));
    p.status = 0;
    assert_eq!(s.update_poll("4", p.clone()), None);
    p.status = 1;
    p.has_settings = false;
    assert_eq!(s.update_poll("4", p), None);
    assert_eq!(s.message("4").unwrap().poll.as_ref().unwrap().status, 1);
}

#[test]
fn narrowing_search_removes_disjoint_runs_and_backspace_restores_sorted_rooms() {
    let mut session = new_session(1);
    let rooms = ["a", "b", "c", "d", "e", "f"].map(|token| {
        let mut r = room(token, 1);
        r.description = if matches!(token, "b" | "e") {
            "Straße"
        } else {
            "Stadt"
        }
        .into();
        r
    });
    let _ = set_rooms(&mut session, rooms.to_vec());
    session.sort_rooms(true);
    let all = visible(&session);
    let mut current = all.clone();
    for query in ["st", " strasse ", "STRASSE", "strassen", "s", ""] {
        let delta = session.set_room_filter(RoomFilter::All, query).rooms;
        current = apply_delta(current, &delta);
        assert_eq!(current, visible(&session));
        match query {
            " strasse " | "STRASSE" => assert_eq!(current, ["b", "e"]),
            "strassen" => assert!(current.is_empty()),
            _ => assert_eq!(current, all),
        }
    }
    let _ = session.set_room_filter(RoomFilter::All, "strasse");
    let mut renamed = rooms[1].clone();
    renamed.description = "Werkstatt".into();
    let mut snapshot = rooms.to_vec();
    snapshot.push(renamed);
    let before = visible(&session);
    let update = set_rooms(&mut session, snapshot);
    assert_eq!(apply_delta(before, &update.rooms), ["e"]);
    assert_eq!(visible(&session), ["e"]);
}

#[test]
fn rooms_reconcile_sort_filter_search_and_identical_snapshot() {
    let mut session = new_session(1);
    let mut fav_old = room("fav-old", 100);
    fav_old.is_favorite = true;
    let mut fav_new = room("fav-new", 200);
    fav_new.is_favorite = true;
    let plain_latest = room("plain-latest", 500);
    let mut arch = room("arch", 900);
    arch.is_archived = true;
    arch.has_unread_mention = true;

    let effect = session.begin_rooms_refresh().expect("rooms effect");
    let request = match &effect {
        Effect::Rooms { request, .. } => request,
        _ => panic!("expected rooms effect"),
    };
    assert!(request.include_last_message);
    assert_eq!(request.modified_since, None);
    assert!(session.begin_rooms_refresh().is_none());
    let handle = effect.handle().clone();
    let mut first = room("plain-old", 100);
    first.display_name = "Plain Old".to_owned();
    let mut last = room("plain-old", 600);
    last.display_name = "Plain Final".to_owned();
    let mut outcome = match session.finish_rooms(
        &handle,
        ok(list(vec![
            fav_old.clone(),
            fav_new.clone(),
            plain_latest.clone(),
            arch.clone(),
            first,
            last.clone(),
        ])),
    ) {
        Completion::Applied(update) => update,
        Completion::Stale => panic!("current rooms request"),
    };
    assert!(!outcome.rooms.reset);
    let expected = vec![
        "fav-new".to_owned(),
        "fav-old".to_owned(),
        "plain-old".to_owned(),
        "plain-latest".to_owned(),
    ];
    assert_eq!(visible(&session), expected);
    assert_eq!(apply_delta(Vec::new(), &outcome.rooms), expected);
    assert_eq!(
        session.rooms().room("plain-old").unwrap().display_name,
        "Plain Final"
    );

    outcome = set_rooms(
        &mut session,
        vec![
            plain_latest.clone(),
            arch.clone(),
            fav_old.clone(),
            last.clone(),
            fav_new.clone(),
        ],
    );
    assert!(outcome.rooms.is_empty());
    assert!(!outcome.rows.reset);

    let mut current = visible(&session);
    let update = session.set_room_filter(RoomFilter::Favourites, "");
    assert!(!update.rooms.reset);
    current = apply_delta(current, &update.rooms);
    assert_eq!(current, vec!["fav-new".to_owned(), "fav-old".to_owned()]);
    assert_eq!(current, visible(&session));

    let mut mention = plain_latest.clone();
    mention.has_unread_mention = true;
    let mut arch_mention = arch.clone();
    arch_mention.has_unread_mention = true;
    let update = set_rooms(
        &mut session,
        vec![fav_old.clone(), mention.clone(), arch_mention],
    );
    current = apply_delta(current, &update.rooms);
    let update = session.set_room_filter(RoomFilter::Mentions, "");
    assert_eq!(visible(&session), vec!["plain-latest".to_owned()]);
    current = apply_delta(current, &update.rooms);
    assert_eq!(current, visible(&session));

    let update = session.set_room_filter(RoomFilter::All, "");
    current = apply_delta(current, &update.rooms);
    assert_eq!(current, visible(&session));

    let update = session.set_room_filter(RoomFilter::All, "plain");
    assert_eq!(visible(&session), vec!["plain-latest".to_owned()]);
    current = apply_delta(current, &update.rooms);
    assert_eq!(current, visible(&session));

    let mut description = plain_latest.clone();
    description.description = "Quarterly Docs".to_owned();
    let update = set_rooms(&mut session, vec![fav_old, description, arch]);
    current = apply_delta(current, &update.rooms);
    let update = session.set_room_filter(RoomFilter::All, "docs");
    assert_eq!(visible(&session), vec!["plain-latest".to_owned()]);
    current = apply_delta(current, &update.rooms);
    assert_eq!(current, visible(&session));

    let update = session.set_room_filter(RoomFilter::All, "missing");
    assert!(visible(&session).is_empty());
    current = apply_delta(current, &update.rooms);
    assert!(current.is_empty());

    // Switching filters and clearing search must produce one applicable delta.
    let update = session.set_room_filter(RoomFilter::Archived, "");
    assert_eq!(visible(&session), vec!["arch".to_owned()]);
    current = apply_delta(current, &update.rooms);
    assert_eq!(current, visible(&session));

    // Search matches the combined "displayName description" uppercase string.
    let mut search = new_session(1);
    let mut product = room("product", 20);
    product.display_name = "Produit".to_owned();
    product.description = "Réunion générale".to_owned();
    let _ = set_rooms(&mut search, vec![product, room("other", 10)]);
    let _ = search.set_room_filter(RoomFilter::All, "produit");
    let update = search.set_room_filter(RoomFilter::All, "PRODUIT réunion");
    assert_eq!(visible(&search), vec!["product".to_owned()]);
    assert!(update.rooms.is_empty());
    let update = search.set_room_filter(RoomFilter::All, "RÉUNION PRODUIT");
    assert!(visible(&search).is_empty());
    assert!(!update.rooms.is_empty());
    let _ = search.set_room_filter(RoomFilter::All, "réunion générale");
    assert_eq!(visible(&search), vec!["product".to_owned()]);
}

#[test]
fn live_room_updates_move_only_the_affected_row_and_keep_unread_counts() {
    let mut session = new_session(1);
    let mut favourite = room("pin", 1);
    favourite.is_favorite = true;
    favourite.unread_message_count = 2;
    let mut a = room("A", 30);
    a.unread_message_count = -1;
    let mut b = room("B", 20);
    b.unread_message_count = i32::MAX;
    set_rooms(&mut session, vec![favourite.clone(), a.clone(), b.clone()]);
    assert_eq!(session.rooms().unread_total(), i32::MAX);
    let mut tokens = visible(&session);
    // A snapshot moving A down one place must keep B's delegate alive.
    let mut lower = a.clone();
    lower.last_activity = Some(10);
    for (changed, expected) in [(lower, ["pin", "B", "A"]), (a.clone(), ["pin", "A", "B"])] {
        let delta = set_rooms(&mut session, vec![favourite.clone(), changed, b.clone()]).rooms;
        assert!(matches!(delta.changes.as_slice(),
            [ListChange::Remove { count: 1, .. }, ListChange::Insert { ids, .. }] if ids == &["A"]));
        tokens = apply_delta(tokens, &delta);
        assert_eq!(tokens, expected);
        assert_eq!(tokens, visible(&session));
    }
    for (time, expected) in [(10, ["pin", "B", "A"]), (20, ["pin", "A", "B"])] {
        let msg = message("A", &time.to_string(), "updated");
        let delta = session.rooms.update_live("A", Some(Some(&msg)), None);
        assert!(matches!(delta.changes.as_slice(),
            [ListChange::Remove { count: 1, .. }, ListChange::Insert { ids, .. }] if ids == &["A"]));
        tokens = apply_delta(tokens, &delta);
        assert_eq!(tokens, expected);
        assert_eq!(tokens, visible(&session));
    }
    let delta = session.rooms.update_common_read("A", "2");
    assert!(matches!(delta.changes.as_slice(), [ListChange::Update { at: 1, id }] if id == "A"));
    let delta = session.sort_rooms(true);
    assert_eq!(apply_delta(tokens, &delta), ["A", "B", "pin"]);
    let newer = message("B", "60", "newest");
    let delta = session.rooms.update_live("B", Some(Some(&newer)), None);
    assert!(matches!(delta.changes.as_slice(), [ListChange::Update { at: 1, id }] if id == "B"));
    assert_eq!(visible(&session), ["A", "B", "pin"]);
    session.sort_rooms(false);
    assert_eq!(visible(&session), ["pin", "B", "A"]);
    session.set_room_filter(RoomFilter::Favourites, "");
    assert_eq!(
        session
            .rooms()
            .dashboard()
            .iter()
            .map(|r| r.token.as_str())
            .collect::<Vec<_>>(),
        ["B", "pin"]
    );
    assert!(session.rooms.update_common_read("A", "3").is_empty());
    assert_eq!(session.room("A").unwrap().last_common_read_message_id, "3");
    assert_eq!(session.rooms().unread_total(), i32::MAX);
    set_rooms(&mut session, vec![favourite, a]);
    assert_eq!(session.rooms().unread_total(), 2);
}

#[test]
fn confirmed_read_only_clears_the_matching_summary_and_filter_row() {
    let mut session = new_session(1);
    let mut a = room("A", 10);
    a.last_message = Some(parent("A", "12", "new"));
    a.unread_message_count = i32::MAX;
    a.has_unread_mention = true;
    let mut b = room("B", 5);
    b.unread_message_count = 3;
    set_rooms(&mut session, vec![a.clone(), b.clone()]);
    session.set_room_filter(RoomFilter::Mentions, "");
    assert!(session.confirm_read("A", "11", None).is_empty());
    assert_eq!(visible(&session), ["A"]);
    assert_eq!(session.rooms().unread_total(), i32::MAX);
    let before = visible(&session);
    let older = session.begin_rooms_refresh().unwrap();
    let delta = session.confirm_read("A", "12", None);
    assert!(apply_delta(before, &delta).is_empty());
    assert!(visible(&session).is_empty());
    assert_eq!(session.rooms().unread_total(), 3);
    assert!(!session.room("A").unwrap().has_unread_mention);
    assert!(session.confirm_read("A", "12", None).is_empty());
    assert_eq!(session.rooms().unread_total(), 3);
    // A snapshot requested before the read must not put the badge back.
    let stale = list(vec![a.clone(), b.clone()]);
    let Completion::Applied(update) = session.finish_rooms(older.handle(), ok(stale)) else {
        panic!("current request");
    };
    assert!(update.rooms.is_empty());
    assert_eq!(session.rooms().unread_total(), 3);
    // A subsequent snapshot remains authoritative, even for a manual unread.
    let _ = set_rooms(&mut session, vec![a.clone(), b.clone()]);
    assert_eq!(visible(&session), ["A"]);
    let older = session.begin_rooms_refresh().unwrap();
    session.confirm_read("A", "12", None);
    a.last_message = Some(parent("A", "13", "another message"));
    a.unread_message_count = 1;
    let next = list(vec![a, b]);
    let _ = session.finish_rooms(older.handle(), ok(next));
    assert_eq!(visible(&session), ["A"]);
    assert_eq!(session.rooms().unread_total(), 4);
}

#[test]
fn summary_guard_only_covers_in_flight_local_changes_and_missing_clears() {
    let mut session = new_session(1);
    let mut a = room("A", 10);
    a.last_message = Some(parent("A", "11", "old"));
    a.last_message_preview = "old".to_owned();
    let _ = set_rooms(&mut session, vec![a, room("B", 5)]);
    select_loaded(
        &mut session,
        "A",
        vec![message("A", "11", "one"), message("A", "12", "two")],
        Some("10"),
    );
    assert_eq!(session.room("A").unwrap().last_message_preview, "two");

    assert!(!session.needs_unread_refresh("A"));
    // Local poll summary change while a room refresh is in flight.
    let refresh = session.begin_rooms_refresh().expect("rooms refresh");
    session.confirm_read("A", "12", None);
    let poll = start_poll(&mut session);
    complete_page(
        &mut session,
        poll.handle(),
        page(vec![message("A", "13", "live")], None),
    );
    assert_eq!(session.room("A").unwrap().last_message_preview, "live");
    assert!(session.needs_unread_refresh("A"));
    let mut stale_snapshot = room("A", 10);
    stale_snapshot.display_name = "Renamed".to_owned();
    stale_snapshot.last_message = Some(parent("A", "12", "stale"));
    stale_snapshot.last_message_preview = "stale".to_owned();
    stale_snapshot.unread_message_count = 1;
    stale_snapshot.has_unread_mention = true;
    let update = match session.finish_rooms(
        &refresh.handle().clone(),
        ok(list(vec![stale_snapshot, room("B", 5)])),
    ) {
        Completion::Applied(update) => update,
        Completion::Stale => panic!("current refresh"),
    };
    assert!(!update.rooms.reset);
    let room_a = session.room("A").unwrap();
    assert_eq!(room_a.display_name, "Renamed");
    assert_eq!(room_a.last_message_preview, "live"); // preserved only in flight
    assert_eq!(room_a.last_message.as_ref().unwrap().id, "13");
    assert_eq!(room_a.unread_message_count, 0);
    assert!(!room_a.has_unread_mention);

    // The local preview can also advance before its read completes.
    let refresh = session.begin_rooms_refresh().unwrap();
    let poll = start_poll(&mut session);
    complete_page(
        &mut session,
        poll.handle(),
        page(vec![message("A", "14", "live again")], None),
    );
    session.confirm_read("A", "14", None);
    let mut previous = room("A", 10);
    previous.last_message = Some(parent("A", "13", "live"));
    previous.unread_message_count = 1;
    let _ = session.finish_rooms(refresh.handle(), ok(list(vec![previous, room("B", 5)])));
    assert_eq!(session.rooms().unread_total(), 0);
    assert_eq!(
        session.room("A").unwrap().last_message_preview,
        "live again"
    );

    // A fresh snapshot (no local in-flight mutation) with the same message id
    // and edited preview must win, not be stuck behind a persistent watermark.
    let mut edited_snapshot = room("A", 10);
    edited_snapshot.last_message = Some(parent("A", "14", "server edit"));
    edited_snapshot.last_message_preview = "server edit".to_owned();
    let _ = set_rooms(&mut session, vec![edited_snapshot, room("B", 5)]);
    assert_eq!(
        session.room("A").unwrap().last_message_preview,
        "server edit"
    );

    // Missing last_message in a fresh authoritative snapshot clears the preview.
    let _ = set_rooms(&mut session, vec![room("A", 10), room("B", 5)]);
    assert_eq!(session.room("A").unwrap().last_message_preview, "");
    assert!(session.room("A").unwrap().last_message.is_none());
}

#[test]
fn revisiting_an_empty_chat_keeps_the_known_empty_state_until_refresh() {
    let mut session = new_session(1);
    set_rooms(&mut session, vec![room("A", 20), room("B", 10)]);
    let first = select_room(&mut session, "A");
    complete_page(
        &mut session,
        first.effect.unwrap().handle(),
        page(vec![], None),
    );
    select_room(&mut session, "B");
    let again = select_room(&mut session, "A");
    assert!(again.warm && session.cached_history() && !session.fresh_loaded());
    assert!(session.timeline().is_empty() && session.request_poll().is_none());
    complete_page(
        &mut session,
        again.effect.unwrap().handle(),
        page(vec![message("A", "1", "first")], None),
    );
    assert!(!session.cached_history() && session.fresh_loaded());
    assert_eq!(row_ids(&session), vec!["1"]);
}

#[test]
fn warm_selection_renders_before_refresh_and_preserves_cursors_on_304() {
    let mut session = new_session(1);
    set_rooms(&mut session, vec![room("A", 20), room("B", 10)]);

    let first = match session.select("A") {
        SelectOutcome::Selected(selection) => selection,
        other => panic!("unexpected {other:?}"),
    };
    assert!(!first.warm);
    assert!(first.rows.reset);
    assert!(session.timeline().is_empty());
    assert!(!session.fresh_loaded());
    let history = first.effect.clone().expect("history plan");
    let handle = history.handle().clone();
    let request = match &history {
        Effect::History { request, .. } => request,
        _ => panic!("expected history effect"),
    };
    assert_eq!(request.last_known_message_id, None);
    assert!(!request.look_into_future);
    assert_eq!(request.limit, 100);
    assert!(!request.set_read_marker);
    assert!(!request.mark_notifications_as_read);
    assert_eq!(handle.selection, Some(first.selection));
    assert_eq!(handle.room.as_deref(), Some("A"));

    let rows = vec![
        message("A", "11", "one"),
        with_parent(message("A", "12", "two"), "A", "11", "one"),
    ];
    complete_page(&mut session, &handle, page(rows.clone(), Some("10")));
    assert!(session.fresh_loaded());
    assert_eq!(row_ids(&session), vec!["11", "12"]);
    assert_eq!(session.forward_cursor(), "12");
    assert_eq!(session.older_cursor(), "10");
    assert_eq!(session.room("A").unwrap().last_message_preview, "two");

    let selected_b = match session.select("B") {
        SelectOutcome::Selected(selection) => selection,
        other => panic!("unexpected {other:?}"),
    };
    complete_page(
        &mut session,
        &selected_b.effect.unwrap().handle().clone(),
        page(vec![message("B", "20", "bee")], Some("19")),
    );

    let second = match session.select("A") {
        SelectOutcome::Selected(selection) => selection,
        other => panic!("unexpected {other:?}"),
    };
    assert!(second.warm);
    assert!(second.rows.reset);
    assert_ne!(second.selection, first.selection);
    assert_eq!(row_ids(&session), vec!["11", "12"]);
    assert_eq!(session.message("12").unwrap().text, "two");
    assert_eq!(
        session.message("12").unwrap().parent.as_ref().unwrap().text,
        "one"
    );
    assert_eq!(session.forward_cursor(), "12");
    assert_eq!(session.older_cursor(), "10");
    let refresh = second.effect.expect("refresh plan");
    assert!(!session.fresh_loaded());
    assert_eq!(session.request_poll(), None);

    // A 304 keeps both warm directional cursors and does not clear the rows.
    let unchanged = complete_page(
        &mut session,
        &refresh.handle().clone(),
        not_modified(Some("99")),
    );
    assert!(unchanged.rows.is_empty());
    assert!(!unchanged.rows.reset);
    assert_eq!(session.forward_cursor(), "12");
    assert_eq!(session.older_cursor(), "10");
    assert_eq!(row_ids(&session), vec!["11", "12"]);
    assert!(session.fresh_loaded());

    // An identical 200 refresh is silent, not a reset.
    let refresh = session.request_history().expect("refresh effect");
    let identical = complete_page(
        &mut session,
        refresh.handle(),
        page(rows.clone(), Some("10")),
    );
    assert!(identical.rows.is_empty());
    assert!(!identical.rows.reset);
    assert!(identical.rooms.is_empty());
    assert_eq!(row_ids(&session), vec!["11", "12"]);

    let refresh = session.request_history().expect("refresh effect");
    let updated = complete_page(
        &mut session,
        refresh.handle(),
        page(
            vec![
                message("A", "11", "one"),
                with_parent(message("A", "12", "two"), "A", "11", "one"),
                edit_event("A", "13", "12", "TWO", 500),
            ],
            Some("10"),
        ),
    );
    assert!(!updated.rows.reset);
    assert_eq!(updated.changed, vec!["12".to_owned()]);
    assert_eq!(session.message("12").unwrap().text, "TWO");
    assert_eq!(
        session.message("12").unwrap().last_edited_timestamp,
        Some(500)
    );
    assert_eq!(session.forward_cursor(), "13");

    let poll = start_poll(&mut session);
    assert_eq!(
        match &poll {
            Effect::Poll { request, .. } => request.last_known_message_id.as_deref(),
            _ => None,
        },
        Some("13")
    );
    let deleted = complete_page(
        &mut session,
        poll.handle(),
        page(vec![delete_event("A", "14", "11")], None),
    );
    assert_eq!(deleted.withdrawn, vec!["11".to_owned()]);
    assert_eq!(deleted.changed, vec!["12".to_owned()]);
    assert_eq!(row_ids(&session), vec!["12"]);
    assert!(session.message("12").unwrap().parent.is_none());
    assert_eq!(session.forward_cursor(), "14");
}

#[test]
fn stale_history_and_poll_orders_are_rejected_including_a_b_a() {
    let mut session = new_session(1);
    set_rooms(&mut session, vec![room("A", 20), room("B", 10)]);

    let sel_a1 = match session.select("A") {
        SelectOutcome::Selected(selection) => selection,
        other => panic!("unexpected {other:?}"),
    };
    let h1 = sel_a1.effect.clone().unwrap().handle().clone();
    let sel_b1 = match session.select("B") {
        SelectOutcome::Selected(selection) => selection,
        other => panic!("unexpected {other:?}"),
    };
    let h2 = sel_b1.effect.clone().unwrap().handle().clone();
    complete_page(
        &mut session,
        &h2,
        page(vec![message("B", "20", "bee")], Some("19")),
    );

    let sel_a2 = match session.select("A") {
        SelectOutcome::Selected(selection) => selection,
        other => panic!("unexpected {other:?}"),
    };
    assert!(!sel_a2.warm);
    assert!(session.timeline().is_empty());
    let h3 = sel_a2.effect.clone().unwrap().handle().clone();
    assert_ne!(sel_a2.selection, sel_a1.selection);

    assert_eq!(
        session.finish_page(&h1, ok(page(vec![message("A", "11", "stale")], Some("10")))),
        Completion::Stale
    );
    assert!(session.timeline().is_empty());
    assert!(!session.fresh_loaded());

    complete_page(
        &mut session,
        &h3,
        page(vec![message("A", "12", "fresh")], Some("11")),
    );
    assert_eq!(row_ids(&session), vec!["12"]);
    assert!(session.fresh_loaded());

    let mut authoring = authoring_on("profile-1", &session, "A");
    let (send, send_id) = queue_text(&mut authoring, &mut session, "hello").expect("send");
    let send_handle = send.effect.handle().clone();
    assert!(send.follow_ups.is_empty());
    let poll1 = start_poll(&mut session);
    let poll1_handle = poll1.handle().clone();
    let sel_b2 = match session.select("B") {
        SelectOutcome::Selected(selection) => selection,
        other => panic!("unexpected {other:?}"),
    };
    assert_ne!(sel_b2.selection, sel_b1.selection);
    let sel_a3 = match session.select("A") {
        SelectOutcome::Selected(selection) => selection,
        other => panic!("unexpected {other:?}"),
    };
    assert!(sel_a3.warm);
    assert_ne!(sel_a3.selection, sel_a2.selection);
    let h4 = sel_a3.effect.clone().unwrap().handle().clone();
    assert_eq!(row_ids(&session), vec!["12"]);

    assert_eq!(
        session.finish_page(
            &poll1_handle,
            ok(page(vec![message("A", "13", "late")], None))
        ),
        Completion::Stale
    );
    assert_eq!(row_ids(&session), vec!["12"]);
    assert_eq!(session.forward_cursor(), "12");

    let update = finish_send(&mut session, &send_handle, message("A", "14", "hello"));
    assert_eq!(update.ack, Some(AckOutcome::Superseded));
    assert!(update.rows.is_empty());
    assert_eq!(settle_succeeded(&mut authoring, &update), vec![send_id]);
    assert_eq!(row_ids(&session), vec!["12"]);
    assert_eq!(
        session.finish_send(&send_handle, ok(message("A", "15", "hello"))),
        Completion::Stale
    );

    let refresh_update = complete_page(
        &mut session,
        &h4,
        page(vec![message("A", "12", "fresh")], Some("11")),
    );
    assert!(refresh_update.rows.is_empty());
    assert!(!refresh_update.rows.reset);
    assert_eq!(row_ids(&session), vec!["12"]);
    assert!(session.fresh_loaded());
}

#[test]
fn initial_zero_from_history_round_trips_without_showing_a_receipt() {
    let mut a = room("A", 20);
    a.room_type = 1;
    let mut session = session_with(&["chat-read-status"], vec![a]);
    session.capabilities.as_mut().unwrap().chat.has_read_privacy = true;
    let SelectOutcome::Selected(selection) = session.select("A") else {
        panic!("initial selection");
    };
    complete_page(
        &mut session,
        selection.effect.unwrap().handle(),
        page_with_common(a_messages(), Some("10"), Some("0")),
    );
    let poll = start_poll(&mut session);
    let Effect::Poll { request, .. } = &poll else {
        unreachable!()
    };
    assert_eq!(request.last_common_read_message_id.as_deref(), Some("0"));
    assert_eq!(crate::sync::seen_id(&session, false), None);
    complete_page(
        &mut session,
        poll.handle(),
        not_modified_with_common(None, Some("11")),
    );
    assert_eq!(crate::sync::seen_id(&session, false), Some("11"));
    assert!(session.rooms.update_common_read("A", "0").is_empty());
    assert_eq!(session.last_common_read_message_id(), "11");
}

#[test]
fn directional_cursors_common_read_304_and_hidden_only_batches() {
    let mut legacy = new_session(1);
    let mut legacy_room = room("L", 20);
    legacy_room.last_common_read_message_id = "8".to_owned();
    let _ = set_rooms(&mut legacy, vec![legacy_room]);
    let legacy_selection = match legacy.select("L") {
        SelectOutcome::Selected(selection) => selection,
        other => panic!("unexpected {other:?}"),
    };
    assert_eq!(
        match legacy_selection.effect.unwrap() {
            Effect::History { request, .. } => request.last_common_read_message_id,
            _ => None,
        },
        None
    );

    let mut session = new_session_with_features(1, &["chat-read-status"]);
    let mut a = room("A", 20);
    a.last_common_read_message_id = "8".to_owned();
    let _ = set_rooms(&mut session, vec![a]);
    let selection = match session.select("A") {
        SelectOutcome::Selected(selection) => selection,
        other => panic!("unexpected {other:?}"),
    };
    let history = selection.effect.clone().unwrap();
    assert_eq!(
        match &history {
            Effect::History { request, .. } => request.last_common_read_message_id.as_deref(),
            _ => None,
        },
        Some("8")
    );
    let update = complete_page(
        &mut session,
        history.handle(),
        page_with_common(
            vec![
                message("A", "11", "one"),
                message("A", "12", "two"),
                reaction_event("A", "13", "12", Some(&[("👍", 1)]), &["👍"]),
            ],
            Some("10"),
            Some("9"),
        ),
    );
    assert!(!update.rows.reset);
    assert_eq!(row_ids(&session), vec!["11", "12"]);
    assert_eq!(session.forward_cursor(), "13");
    assert_eq!(session.older_cursor(), "10");
    assert_eq!(session.last_common_read_message_id(), "9");
    assert_eq!(session.room("A").unwrap().last_common_read_message_id, "9");
    assert!(!update.rooms.is_empty());

    // Common-read is monotonic and does not become the forward cursor.
    let older = start_older(&mut session);
    let older_req = match &older {
        Effect::Older { request, .. } => request,
        _ => panic!("expected older"),
    };
    assert_eq!(older_req.last_known_message_id.as_deref(), Some("10"));
    assert_eq!(older_req.limit, 50);
    assert!(older_req.no_status_update);
    assert_eq!(older_req.last_common_read_message_id.as_deref(), Some("9"));
    let update = complete_page(
        &mut session,
        older.handle(),
        page_with_common(
            vec![message("A", "8", "eight"), message("A", "9", "nine")],
            Some("7"),
            Some("8"),
        ),
    );
    assert_eq!(session.older_cursor(), "7");
    assert_eq!(session.forward_cursor(), "13");
    assert_eq!(session.last_common_read_message_id(), "9"); // older ignored
    assert!(!update.rows.reset);

    let poll = start_poll(&mut session);
    assert_eq!(
        match &poll {
            Effect::Poll { request, .. } => (
                request.last_known_message_id.as_deref(),
                request.last_common_read_message_id.as_deref()
            ),
            _ => (None, None),
        },
        (Some("13"), Some("9"))
    );
    let update = complete_page(
        &mut session,
        poll.handle(),
        not_modified_with_common(Some("99"), Some("10")),
    );
    assert!(update.rows.is_empty());
    assert!(!update.cursor_advanced);
    assert_eq!(session.forward_cursor(), "13");
    assert_eq!(session.last_common_read_message_id(), "10");
    assert!(!update.rooms.is_empty());
    assert_eq!(row_ids(&session), vec!["8", "9", "11", "12"]);

    let poll = start_poll(&mut session);
    let update = complete_page(
        &mut session,
        poll.handle(),
        page_with_common(
            vec![reaction_event("A", "14", "12", Some(&[("❤️", 2)]), &["❤️"])],
            None,
            Some("11"),
        ),
    );
    assert_eq!(update.changed, vec!["12".to_owned()]);
    assert_eq!(session.forward_cursor(), "14");
    assert_eq!(session.last_common_read_message_id(), "11");
    assert_eq!(session.timeline().get("12").unwrap().reactions["❤️"], 2);

    let poll = start_poll(&mut session);
    let update = complete_page(
        &mut session,
        poll.handle(),
        page_with_common(Vec::new(), Some("16"), Some("12")),
    );
    assert!(update.rows.is_empty());
    assert_eq!(session.forward_cursor(), "16");
    assert_eq!(session.last_common_read_message_id(), "12");

    // Forward poll cursor never regresses on older headers or batches.
    let poll = start_poll(&mut session);
    let update = complete_page(
        &mut session,
        poll.handle(),
        page_with_common(vec![message("A", "15", "older")], Some("15"), Some("11")),
    );
    assert!(!update.cursor_advanced);
    assert_eq!(session.forward_cursor(), "16");
    assert_eq!(session.last_common_read_message_id(), "12");
    assert!(session.timeline().get("15").is_some());
}

#[test]
fn hidden_history_mutates_warm_rows_and_preserves_pagination() {
    let mut session = loaded_ab();
    load_b(&mut session);
    let warm = select_room(&mut session, "A");
    assert!(warm.warm && !session.fresh_loaded());
    let update = complete_page(
        &mut session,
        warm.effect.unwrap().handle(),
        page(
            vec![
                edit_event("A", "13", "12", "edited", 30),
                reaction_event("A", "14", "12", Some(&[("👍", 1)]), &[]),
                delete_event("A", "15", "11"),
            ],
            Some("13"),
        ),
    );
    assert!(session.fresh_loaded() && !update.cursor_advanced);
    assert_eq!(update.changed, ["12"]);
    assert_eq!(update.withdrawn, ["11"]);
    assert_eq!(row_ids(&session), ["12"]);
    let row = session.message("12").unwrap();
    assert_eq!(row.text, "edited");
    assert_eq!(row.reactions["👍"], 1);
    assert_eq!(
        (session.forward_cursor(), session.older_cursor()),
        ("12", "10")
    );

    let refresh = session.request_history().unwrap();
    complete_page(&mut session, refresh.handle(), page(vec![], None));
    assert!(session.timeline().is_empty());
    assert_eq!((session.forward_cursor(), session.older_cursor()), ("", ""));
}

#[test]
fn filtered_hidden_history_leaves_a_possible_gap_for_the_next_poll() {
    let mut session = single_a(&[]);
    let refresh = session.request_history().unwrap();
    let mut events = vec![message("B", "100", "filtered")];
    events.extend((101..200).map(|id| edit_event("A", &id.to_string(), "11", "edited", id)));
    let update = complete_page(&mut session, refresh.handle(), page(events, Some("100")));
    assert!(!update.cursor_advanced);
    assert_eq!(session.message("11").unwrap().text, "edited");
    assert_eq!(
        (session.forward_cursor(), session.older_cursor()),
        ("11", "10")
    );
    let poll = start_poll(&mut session);
    complete_page(
        &mut session,
        poll.handle(),
        page(vec![message("A", "12", "gap")], Some("12")),
    );
    assert_eq!(row_ids(&session), ["11", "12"]);
}

#[test]
fn timeline_rows_first_scrubs_tombstones_and_preceding_events_win() {
    let batch = |token: &str| {
        vec![
            edit_event(token, "10", "11", "edited", 500),
            message(token, "11", "old"),
            message(token, "11", "duplicate old"),
            delete_event(token, "12", "13"),
            message(token, "13", "to delete"),
            tombstone(token, "8"),
            with_parent(message(token, "9", "reply"), token, "8", "old quote"),
        ]
    };
    let verify = |session: &Session| {
        assert_eq!(row_ids(session), vec!["8", "9", "11"]);
        assert_eq!(session.timeline().get("11").unwrap().text, "edited");
        assert!(session.timeline().get("8").unwrap().deleted);
        assert!(session.timeline().get("9").unwrap().parent.is_none());
        assert!(session.timeline().get("13").is_none());
        assert!(session.timeline().get("10").is_none());
        assert!(session.timeline().get("12").is_none());
    };

    for as_history in [true, false] {
        let mut session = new_session(1);
        set_rooms(&mut session, vec![room("A", 20)]);
        let selection = match session.select("A") {
            SelectOutcome::Selected(selection) => selection,
            other => panic!("unexpected {other:?}"),
        };
        let handle = selection.effect.unwrap().handle().clone();
        if as_history {
            let update = complete_page(&mut session, &handle, page(batch("A"), Some("7")));
            assert!(update.withdrawn.contains(&"8".to_owned()));
            assert!(update.withdrawn.contains(&"13".to_owned()));
            verify(&session);
        } else {
            complete_page(&mut session, &handle, page(Vec::new(), None));
            let poll = start_poll(&mut session);
            let update = complete_page(&mut session, poll.handle(), page(batch("A"), None));
            assert!(update.withdrawn.contains(&"8".to_owned()));
            assert!(update.withdrawn.contains(&"13".to_owned()));
            verify(&session);
        }
    }
}

#[test]
fn older_pages_stop_when_the_wire_cursor_stops() {
    for end in [
        not_modified(None),
        page(vec![], None),
        page(vec![], Some("5")),
        page(vec![], Some("0")),
    ] {
        let mut session = new_session(1);
        set_rooms(&mut session, vec![room("A", 20)]);
        select_loaded(
            &mut session,
            "A",
            vec![message("A", "11", "latest")],
            Some("10"),
        );
        let older = start_older(&mut session);
        assert!(session.loading_older());
        complete_page(&mut session, older.handle(), page(vec![], Some("5")));
        assert!(session.has_older() && !session.loading_older());
        assert_eq!(session.older_cursor(), "5");
        let older = start_older(&mut session);
        complete_page(&mut session, older.handle(), end);
        assert!(!session.has_older() && !session.loading_older());
        assert!(session.request_older().is_none());
        assert_eq!(session.forward_cursor(), "11");
        assert_eq!(row_ids(&session), ["11"]);
        for (id, more) in [("11", false), ("20", true)] {
            let refresh = session.request_history().unwrap();
            complete_page(
                &mut session,
                refresh.handle(),
                page(vec![message("A", id, "refreshed")], Some(id)),
            );
            assert_eq!(session.has_older(), more);
        }
    }
}

#[test]
fn older_page_edit_propagates_and_stale_overlap_is_shielded() {
    let mut session = new_session(1);
    set_rooms(&mut session, vec![room("A", 20)]);
    let selection = match session.select("A") {
        SelectOutcome::Selected(selection) => selection,
        other => panic!("unexpected {other:?}"),
    };
    complete_page(
        &mut session,
        &selection.effect.unwrap().handle().clone(),
        page(
            vec![with_parent(
                message("A", "12", "reply"),
                "A",
                "10",
                "old quote",
            )],
            Some("11"),
        ),
    );
    let older = start_older(&mut session);
    let update = complete_page(
        &mut session,
        older.handle(),
        page(
            vec![
                edit_event("A", "11", "10", "new", 700),
                with_parent(message("A", "10", "old"), "A", "8", "before"),
            ],
            Some("9"),
        ),
    );
    assert!(!update.rows.reset);
    assert_eq!(session.message("10").unwrap().text, "new");
    assert_eq!(
        session.message("12").unwrap().parent.as_ref().unwrap().text,
        "new"
    );
    assert_eq!(update.changed, vec!["12".to_owned()]);
    assert!(update.withdrawn.is_empty());

    // An edited parent can arrive as a normal history row without an edit event.
    let mut parent = message("A", "8", "after");
    parent.last_edited_timestamp = Some(650);
    let older = start_older(&mut session);
    let update = complete_page(&mut session, older.handle(), page(vec![parent], Some("7")));
    assert_eq!(update.changed, ["10"]);
    assert_eq!(
        session.message("10").unwrap().parent.as_ref().unwrap().text,
        "after"
    );

    // Replayed rows can still carry new hidden events.
    let reply = session.message("12").unwrap().clone();
    let poll = start_poll(&mut session);
    let update = complete_page(
        &mut session,
        poll.handle(),
        page(vec![reply, delete_event("A", "13", "8")], None),
    );
    assert_eq!(update.withdrawn, ["8"]);
    assert!(session.message("10").unwrap().parent.is_none());

    // Older tombstone/edit/reply overlapping a retained live row must not scrub
    // quotes, claim withdrawal, or regress live data.
    let mut live = new_session(1);
    set_rooms(&mut live, vec![room("A", 20)]);
    let selection = match live.select("A") {
        SelectOutcome::Selected(selection) => selection,
        other => panic!("unexpected {other:?}"),
    };
    complete_page(
        &mut live,
        &selection.effect.unwrap().handle().clone(),
        page(
            vec![
                message("A", "11", "live"),
                with_parent(message("A", "12", "reply"), "A", "11", "live quote"),
            ],
            Some("10"),
        ),
    );
    let older = start_older(&mut live);
    let update = complete_page(
        &mut live,
        older.handle(),
        page(
            vec![
                tombstone("A", "11"),
                edit_event("A", "10", "11", "stale edit", 100),
                with_parent(message("A", "12", "old reply"), "A", "11", "old quote"),
            ],
            Some("9"),
        ),
    );
    assert!(update.withdrawn.is_empty());
    assert!(update.changed.is_empty());
    assert!(update.rows.is_empty());
    assert_eq!(live.message("11").unwrap().text, "live");
    assert_eq!(
        live.message("12").unwrap().parent.as_ref().unwrap().text,
        "live quote"
    );
    assert_eq!(row_ids(&live), vec!["11", "12"]);
}

#[test]
fn older_page_rows_first_scrubs_tombstone_replies() {
    let mut session = new_session(1);
    set_rooms(&mut session, vec![room("A", 20)]);
    select_loaded(
        &mut session,
        "A",
        vec![message("A", "12", "newer")],
        Some("11"),
    );
    let older = start_older(&mut session);
    let update = complete_page(
        &mut session,
        older.handle(),
        page(
            vec![
                tombstone("A", "8"),
                with_parent(message("A", "9", "reply"), "A", "8", "old quote"),
                edit_event("A", "10", "7", "edited", 100),
                message("A", "7", "old"),
            ],
            Some("6"),
        ),
    );
    assert_eq!(update.withdrawn, vec!["8".to_owned()]);
    assert_eq!(row_ids(&session), vec!["7", "8", "9", "12"]);
    assert_eq!(session.message("7").unwrap().text, "edited");
    assert!(session.message("9").unwrap().parent.is_none());
    assert!(session.timeline().get("8").unwrap().deleted);
}

#[test]
fn draft_markers_follow_account_membership_and_privacy() {
    let mut session = new_session(1);
    let mut a = room("A", 10);
    set_rooms(&mut session, vec![a.clone()]);
    let mut editor = Authoring::default();
    editor.sign_in("one");
    editor.switch_conversation(&a);
    editor.set_text("  \n");
    assert_eq!(editor.draft_rooms(&session, true).count(), 0);
    editor.set_text("unfinished");
    editor.switch_conversation(&room("B", 20));
    let marked = |editor: &Authoring, session: &Session| editor.draft_rooms(session, false).count();
    assert_eq!(marked(&editor, &session), 1);
    editor.sign_in("two");
    assert_eq!(marked(&editor, &session), 0);
    editor.sign_in("one");
    assert_eq!(marked(&editor, &session), 1);
    a.is_sensitive = true;
    set_rooms(&mut session, vec![a.clone()]);
    assert_eq!(marked(&editor, &session), 0);
    a.is_sensitive = false;
    a.message_expiration = 60;
    set_rooms(&mut session, vec![a.clone()]);
    assert_eq!(marked(&editor, &session), 0);
    a.message_expiration = 0;
    a.attendee_id = "replacement".into();
    set_rooms(&mut session, vec![a]);
    assert_eq!(marked(&editor, &session), 0);
}

#[test]
fn send_failure_after_room_switch_preserves_newer_active_draft() {
    let mut session = new_session(1);
    set_rooms(&mut session, vec![room("A", 20), room("B", 10)]);
    select_loaded(
        &mut session,
        "A",
        vec![message("A", "11", "one")],
        Some("10"),
    );
    let mut authoring = authoring_on("profile-1", &session, "A");
    let (send, send_id) = queue_text(&mut authoring, &mut session, "failed A").expect("send");
    let selected_b = match session.select("B") {
        SelectOutcome::Selected(selection) => selection,
        other => panic!("unexpected {other:?}"),
    };
    complete_page(
        &mut session,
        &selected_b.effect.unwrap().handle().clone(),
        page(vec![message("B", "20", "bee")], Some("19")),
    );
    sync_authoring(&mut authoring, &session, Some("B"));
    authoring.set_text("newer B draft");
    let update = match session.finish_send(send.handle(), err::<Message>(network_failure())) {
        Completion::Applied(update) => update,
        Completion::Stale => panic!("current send"),
    };
    assert_eq!(
        update.settled_sends,
        vec![SendSettlement {
            id: send_id,
            outcome: SendOutcome::Failed,
        }]
    );
    assert_eq!(
        settle_failed(&mut authoring, &update),
        vec![Ok(RecoveryTarget::Inactive)]
    );
    assert_eq!(authoring.draft().text, "newer B draft");
    let _ = authoring.switch_room(Some("A"));
    assert_eq!(authoring.draft().text, "failed A");
}

#[test]
fn older_page_invalidates_and_cannot_resurrect_deleted_rows() {
    let mut session = new_session(1);
    set_rooms(&mut session, vec![room("A", 20)]);
    let selection = match session.select("A") {
        SelectOutcome::Selected(selection) => selection,
        other => panic!("unexpected {other:?}"),
    };
    complete_page(
        &mut session,
        &selection.effect.unwrap().handle().clone(),
        page(
            vec![message("A", "11", "one"), message("A", "12", "two")],
            Some("10"),
        ),
    );
    let older = start_older(&mut session);
    let poll = start_poll(&mut session);
    complete_page(
        &mut session,
        poll.handle(),
        page(vec![delete_event("A", "13", "11")], None),
    );
    assert!(session.message("11").is_none());
    assert_eq!(session.forward_cursor(), "13");

    // A replay cannot consume either the pending request or its invalidation.
    let mut stale = older.handle().clone();
    stale.request = poll.handle().request;
    assert_stale(session.finish_page(&stale, ok(not_modified(None))));
    let update = complete_page(
        &mut session,
        older.handle(),
        page(vec![message("A", "11", "resurrect")], Some("5")),
    );
    assert!(update.rows.is_empty());
    assert_eq!(row_ids(&session), vec!["12"]);
    assert_eq!(session.older_cursor(), "10");
    let retry = update
        .effects
        .into_iter()
        .next()
        .expect("retry older effect");
    let retry_anchor = match &retry {
        Effect::Older { request, .. } => request.last_known_message_id.clone(),
        _ => panic!("expected older retry"),
    };
    assert_eq!(retry_anchor.as_deref(), Some("10"));

    // Even a stale retry page naming the deleted id cannot resurrect it.
    let update = complete_page(
        &mut session,
        retry.handle(),
        page(
            vec![message("A", "11", "still old"), message("A", "9", "nine")],
            Some("4"),
        ),
    );
    assert!(!update.rows.reset);
    assert!(update.withdrawn.is_empty());
    assert_eq!(row_ids(&session), vec!["9", "12"]);
    assert!(session.message("11").is_none());
    assert_eq!(session.older_cursor(), "4");
}

#[test]
fn confirmed_receipts_follow_the_original_chat_and_never_advance_on_send_alone() {
    let mut session = new_session_with_features(1, &["chat-read-status"]);
    let mut caps = session.capabilities().unwrap().clone();
    caps.chat.has_read_privacy = true;
    session.set_capabilities(caps.clone());
    let mut a = room("A", 20);
    a.room_type = 1;
    a.last_common_read_message_id = "malformed".into();
    let mut b = room("B", 10);
    b.room_type = 1;
    set_rooms(&mut session, vec![a.clone(), b.clone()]);
    load_a(&mut session);
    assert!(session.last_common_read_message_id().is_empty());
    let mut authoring = authoring_on("profile-1", &session, "A");
    let (send, _) = queue_text(&mut authoring, &mut session, "hello").unwrap();
    let poll = start_poll(&mut session);
    complete_page(
        &mut session,
        poll.handle(),
        page_with_common(vec![message("A", "13", "poll")], Some("13"), Some("0012")),
    );
    assert!(session.last_common_read_message_id().is_empty());
    let update = applied(session.finish_send_with_receipt(
        send.handle(),
        Ok(message("A", "13", "ack")),
        Some("12"),
    ));
    assert_eq!(update.ack, Some(AckOutcome::Superseded));
    assert_eq!(session.message("13").unwrap().text, "poll");
    assert_eq!(crate::sync::seen_id(&session, false), Some("12"));
    settle_succeeded(&mut authoring, &update);
    // Neither a malformed snapshot nor a delayed local marker changes the check.
    set_rooms(&mut session, vec![a, b]);
    session.confirm_read("A", "13", Some("11"));
    assert_eq!(session.last_common_read_message_id(), "12");
    caps.chat.read_privacy = true;
    session.set_capabilities(caps.clone());
    session.confirm_read("A", "13", Some("13"));
    assert_eq!(session.last_common_read_message_id(), "12");
    assert!(session.common_read_request().is_none());
    caps.chat.read_privacy = false;
    session.set_capabilities(caps);
    let (late, _) = queue_text(&mut authoring, &mut session, "again").unwrap();
    select_loaded(
        &mut session,
        "B",
        vec![message("B", "14", "bee")],
        Some("10"),
    );
    let update = applied(session.finish_send_with_receipt(
        late.handle(),
        Ok(message("A", "15", "again")),
        Some("15"),
    ));
    assert_eq!(update.ack, Some(AckOutcome::Superseded));
    assert!(session.last_common_read_message_id().is_empty());
    assert_eq!(session.room("A").unwrap().last_common_read_message_id, "12");
}

#[test]
fn late_ack_after_a_hidden_poll_is_visible_unless_withdrawn() {
    for deleted in [false, true] {
        let mut session = loaded_ab();
        let mut authoring = authoring_on("profile-1", &session, "A");
        let (send, id) = queue_text(&mut authoring, &mut session, "hello").unwrap();
        let poll = start_poll(&mut session);
        let event = delete_event("A", "14", if deleted { "13" } else { "11" });
        complete_page(&mut session, poll.handle(), page(vec![event], Some("14")));
        let update = finish_send(&mut session, send.handle(), message("A", "13", "hello"));
        assert_eq!(settle_succeeded(&mut authoring, &update), vec![id]);
        assert_eq!(session.message("13").is_some(), !deleted);
        assert_eq!(update.rows.is_empty(), deleted);
        assert_eq!(session.forward_cursor(), "14");
    }
}

#[test]
fn send_ack_cursor_poll_ordering_reservation_and_invalid_acks() {
    let mut session = new_session(1);
    set_rooms(&mut session, vec![room("A", 20), room("B", 10)]);
    select_loaded(
        &mut session,
        "A",
        vec![message("A", "11", "one"), message("A", "12", "two")],
        Some("10"),
    );
    assert_eq!(session.forward_cursor(), "12");

    let mut authoring = authoring_on("profile-1", &session, "A");
    authoring.set_text("hello");
    assert!(authoring.set_reply(Some(Reply {
        message_id: "12".to_owned(),
    })));
    authoring.set_silent(true);
    let request = authoring.begin_send().expect("begin send");
    let send_id = request.id;
    let started = match session.send(request) {
        Ok(started) => started,
        Err(other) => panic!("unexpected {other:?}"),
    };
    assert!(started.follow_ups.is_empty());
    assert_eq!(started.effect.handle().selection, session.selection());
    let request = match &started.effect {
        Effect::Send { request, .. } => request,
        _ => panic!("expected send"),
    };
    assert_eq!(request.text, "hello");
    assert_eq!(request.reply_to_message_id.as_deref(), Some("12"));
    assert!(request.silent);

    // A second independent Authoring for the same room is refused by the
    // session's per-room reservation and its text is restored.
    let mut duplicate = authoring_on("profile-1", &session, "A");
    duplicate.set_text("again");
    let request = duplicate.begin_send().expect("second begin");
    let duplicate_id = request.id;
    match session.send(request) {
        Err(SendRejected {
            id,
            reason: SendRejectReason::InFlight,
        }) => assert_eq!(id, duplicate_id),
        other => panic!("unexpected {other:?}"),
    }
    assert_eq!(
        duplicate.send_failed(duplicate_id),
        Ok(RecoveryTarget::Active)
    );
    assert_eq!(duplicate.draft().text, "again");

    let ack_update = finish_send(
        &mut session,
        started.effect.handle(),
        message("A", "14", "hello"),
    );
    assert_eq!(ack_update.ack, Some(AckOutcome::Applied));
    assert!(!ack_update.rows.reset);
    assert_eq!(settle_succeeded(&mut authoring, &ack_update), vec![send_id]);
    assert_eq!(row_ids(&session), vec!["11", "12", "14"]);
    assert_eq!(session.forward_cursor(), "12");
    assert_eq!(session.older_cursor(), "10");
    assert_eq!(session.room("A").unwrap().last_message_preview, "hello");

    let poll = start_poll(&mut session);
    assert_eq!(
        match &poll {
            Effect::Poll { request, .. } => request.last_known_message_id.as_deref(),
            _ => None,
        },
        Some("12")
    );
    complete_page(
        &mut session,
        poll.handle(),
        page(vec![message("A", "13", "intervening")], None),
    );
    assert_eq!(row_ids(&session), vec!["11", "12", "13", "14"]);
    assert_eq!(session.forward_cursor(), "13");
    let poll = start_poll(&mut session);
    assert_eq!(
        match &poll {
            Effect::Poll { request, .. } => request.last_known_message_id.as_deref(),
            _ => None,
        },
        Some("13")
    );
    let update = complete_page(
        &mut session,
        poll.handle(),
        page(vec![message("A", "14", "from poll")], None),
    );
    assert_eq!(session.message("14").unwrap().text, "from poll");
    assert_eq!(update.changed, vec!["14".to_owned()]);

    let (send2, send2_id) = queue_text(&mut authoring, &mut session, "second").expect("send2");
    let poll = start_poll(&mut session);
    complete_page(
        &mut session,
        poll.handle(),
        page(vec![message("A", "16", "poll final")], None),
    );
    let update = finish_send(
        &mut session,
        send2.effect.handle(),
        message("A", "16", "from late ack"),
    );
    assert_eq!(update.ack, Some(AckOutcome::Superseded));
    assert!(update.rows.is_empty());
    assert_eq!(settle_succeeded(&mut authoring, &update), vec![send2_id]);
    assert_eq!(session.message("16").unwrap().text, "poll final");
    assert_eq!(session.forward_cursor(), "16");

    // Invalid canonical ids and conflicting tokens fail settlement and restore
    // the authored text once.
    for invalid in [
        message("A", "0", "bad"),
        message("A", "01", "bad"),
        message("A", "abc", "bad"),
        message("B", "17", "bad"),
    ] {
        authoring.set_text("bad text");
        let request = authoring.begin_send().expect("begin invalid");
        let id = request.id;
        let started = session.send(request).expect("accepted");
        let update = finish_send(&mut session, started.effect.handle(), invalid);
        assert_eq!(update.ack, None);
        assert_eq!(update.settled_sends.len(), 1);
        assert_eq!(update.settled_sends[0].id, id);
        assert_eq!(update.settled_sends[0].outcome, SendOutcome::Failed);
        assert_eq!(authoring.send_failed(id), Ok(RecoveryTarget::Active));
        assert_eq!(authoring.draft().text, "bad text");
    }

    // Wrong room is rejected before dispatch and returns the send id.
    authoring.set_text("wrong room");
    let mut request = authoring.begin_send().expect("begin wrong room");
    let wrong_id = request.id;
    request.room = "B".to_owned();
    match session.send(request) {
        Err(SendRejected {
            id,
            reason: SendRejectReason::WrongRoom,
        }) => assert_eq!(id, wrong_id),
        other => panic!("unexpected {other:?}"),
    }
    assert_eq!(authoring.send_failed(wrong_id), Ok(RecoveryTarget::Active));
    assert_eq!(authoring.draft().text, "wrong room");

    // Scheduling failure settles once; a late ACK cannot settle again.
    authoring.set_text("schedule");
    let request = authoring.begin_send().expect("begin schedule");
    let schedule_id = request.id;
    let started = session.send(request).expect("accepted");
    let update = match session.abandon_send(started.effect.handle()) {
        Completion::Applied(update) => update,
        Completion::Stale => panic!("current send"),
    };
    assert_eq!(
        update.settled_sends,
        vec![SendSettlement {
            id: schedule_id,
            outcome: SendOutcome::Failed,
        }]
    );
    assert_eq!(
        authoring.send_failed(schedule_id),
        Ok(RecoveryTarget::Active)
    );
    assert_eq!(authoring.draft().text, "schedule");
    assert_eq!(
        session.finish_send(started.effect.handle(), ok(message("A", "18", "late"))),
        Completion::Stale
    );
}

#[test]
fn send_during_background_refresh_preempts_snapshot_and_keeps_ack() {
    let mut session = new_session(1);
    set_rooms(&mut session, vec![room("A", 20)]);
    select_loaded(
        &mut session,
        "A",
        vec![message("A", "11", "one"), message("A", "12", "two")],
        Some("10"),
    );
    let background = session.request_history().expect("background history");
    assert!(matches!(background, Effect::History { .. }));
    let background_handle = background.handle().clone();
    let mut authoring = authoring_on("profile-1", &session, "A");
    let (send, send_id) = queue_text(&mut authoring, &mut session, "hello").expect("send");
    assert_eq!(send.follow_ups.len(), 1);
    let poll_request = match &send.follow_ups[0] {
        Effect::Poll { request, .. } => request,
        _ => panic!("expected follow-up poll"),
    };
    assert_eq!(poll_request.last_known_message_id.as_deref(), Some("12"));

    let ack = finish_send(
        &mut session,
        send.effect.handle(),
        message("A", "14", "hello"),
    );
    assert_eq!(ack.ack, Some(AckOutcome::Applied));
    assert_eq!(settle_succeeded(&mut authoring, &ack), vec![send_id]);
    assert_eq!(row_ids(&session), vec!["11", "12", "14"]);
    assert_eq!(session.room("A").unwrap().last_message_preview, "hello");
    assert_eq!(session.forward_cursor(), "12");

    // The preempted delayed snapshot must be stale and cannot drop the ACK.
    assert_eq!(
        session.finish_page(
            &background_handle,
            ok(page(
                vec![message("A", "11", "one"), message("A", "12", "two")],
                Some("10")
            ))
        ),
        Completion::Stale
    );
    assert_eq!(row_ids(&session), vec!["11", "12", "14"]);
    assert_eq!(session.room("A").unwrap().last_message_preview, "hello");

    complete_page(
        &mut session,
        send.follow_ups[0].handle(),
        page(vec![message("A", "13", "intervening")], None),
    );
    assert_eq!(row_ids(&session), vec!["11", "12", "13", "14"]);
    assert_eq!(session.forward_cursor(), "13");

    // A background request while a send is pending uses poll, not history.
    let (pending_send, pending_id) =
        queue_text(&mut authoring, &mut session, "pending").expect("pending send");
    let refresh = session.request_history().expect("refresh or poll");
    assert!(matches!(refresh, Effect::Poll { .. }));
    let update = finish_send(
        &mut session,
        pending_send.effect.handle(),
        message("A", "15", "pending"),
    );
    assert_eq!(settle_succeeded(&mut authoring, &update), vec![pending_id]);
    assert_eq!(session.forward_cursor(), "13");
}

#[test]
fn auth_failure_rejects_once_and_authoring_recovers_all_text() {
    let mut session = new_session(1);
    set_rooms(&mut session, vec![room("A", 20), room("B", 10)]);
    select_loaded(
        &mut session,
        "A",
        vec![message("A", "11", "one")],
        Some("10"),
    );
    let mut authoring = authoring_on("profile-1", &session, "A");
    authoring.set_text("A pending");
    assert!(authoring.set_reply(Some(Reply {
        message_id: "11".to_owned(),
    })));
    let request = authoring.begin_send().expect("A send");
    let send_a = request.id;
    let started_a = session.send(request).expect("A accepted");

    let selected_b = match session.select("B") {
        SelectOutcome::Selected(selection) => selection,
        other => panic!("unexpected {other:?}"),
    };
    complete_page(
        &mut session,
        &selected_b.effect.unwrap().handle().clone(),
        page(vec![message("B", "20", "bee")], Some("19")),
    );
    sync_authoring(&mut authoring, &session, Some("B"));
    authoring.set_text("B pending");
    assert!(authoring.set_reply(Some(Reply {
        message_id: "20".to_owned(),
    })));
    let request = authoring.begin_send().expect("B send");
    let send_b = request.id;
    let started_b = session.send(request).expect("B accepted");
    authoring.set_text("B newer");

    let update = match session.finish_send(started_a.handle(), err::<Message>(auth_failure())) {
        Completion::Applied(update) => update,
        Completion::Stale => panic!("auth failure handled"),
    };
    assert!(update.account_rejected);
    assert!(update.settled_sends.is_empty());
    assert!(update.lost_rooms.is_empty());
    assert!(update.rooms.reset);
    assert!(update.rows.reset);
    assert!(session.is_rejected());
    assert!(session.is_closed());
    assert_eq!(session.begin_rooms_refresh(), None);
    assert_eq!(session.select("A"), SelectOutcome::Unavailable);

    let outcome = authoring.auth_failed();
    assert_eq!(outcome.recovered_sends, 2);
    assert!(outcome.unrecovered_sends.is_empty());
    assert_eq!(outcome.unrestored_active, None);
    assert_eq!(authoring.draft(), &Draft::default());
    assert_eq!(authoring.send_failed(send_a), Err(RecoveryError::Stale));
    assert_eq!(authoring.send_failed(send_b), Err(RecoveryError::Stale));

    // Late callbacks for the closed generation do not settle or reject twice.
    assert_eq!(
        session.finish_send(started_b.handle(), err::<Message>(auth_failure())),
        Completion::Stale
    );
    assert_eq!(
        session.finish_send(started_b.handle(), ok(message("B", "21", "late"))),
        Completion::Stale
    );

    let _ = authoring.sign_in("profile-1");
    let _ = authoring.switch_room(Some("A"));
    assert_eq!(authoring.draft().text, "A pending");
    assert!(authoring.draft().reply.is_none());
    let _ = authoring.switch_room(Some("B"));
    assert!(authoring.draft().text.contains("B pending"));
    assert!(authoring.draft().text.contains("B newer"));
    assert!(authoring.draft().reply.is_none());

    // An old generation's failure handed to a replacement session is stale.
    let mut replacement = new_session(2);
    set_rooms(&mut replacement, vec![room("A", 20)]);
    assert_eq!(
        replacement.finish_page(started_b.handle(), err::<MessagePage>(auth_failure())),
        Completion::Stale
    );
    assert!(replacement.room("A").is_some());
    assert!(!replacement.is_rejected());
}

#[test]
fn revocation_lobby_removal_exposes_lost_rooms_and_recovers_replies() {
    let mut session = new_session(1);
    set_rooms(&mut session, vec![room("A", 20), room("B", 10)]);
    select_loaded(
        &mut session,
        "A",
        vec![message("A", "11", "one"), message("A", "12", "two")],
        Some("10"),
    );
    let mut authoring = authoring_on("profile-1", &session, "A");
    authoring.set_text("active text");
    assert!(authoring.set_reply(Some(Reply {
        message_id: "12".to_owned(),
    })));
    // Inactive draft with a quotation for another room.
    let _ = authoring.switch_room(Some("B"));
    authoring.set_writable(true);
    authoring.set_text("inactive B");
    assert!(authoring.set_reply(Some(Reply {
        message_id: "20".to_owned(),
    })));
    sync_authoring(&mut authoring, &session, Some("A"));
    assert_eq!(authoring.draft().text, "active text");

    let request = authoring.begin_send().expect("revoked send");
    let send_id = request.id;
    let started = session.send(request).expect("send accepted");
    let poll = start_poll(&mut session);
    let update = match session.finish_page(poll.handle(), err::<MessagePage>(access_failure(403))) {
        Completion::Applied(update) => update,
        Completion::Stale => panic!("current poll"),
    };
    assert_eq!(update.lost_rooms, vec!["A".to_owned()]);
    assert_eq!(
        update.settled_sends,
        vec![SendSettlement {
            id: send_id,
            outcome: SendOutcome::Failed,
        }]
    );
    assert!(update.rows.reset);
    assert_eq!(session.room("A").unwrap().last_message_preview, "");
    assert!(!session.accessible("A"));
    assert_eq!(session.last_common_read_message_id(), "");
    assert!(session.cache_stats().rooms == 0);

    // Settlement failure restores text; lost_rooms scrubs active/inactive
    // quotations, leaving authored text intact.
    let settled = settle_failed(&mut authoring, &update);
    assert_eq!(settled, vec![Ok(RecoveryTarget::Active)]);
    let lost = update.lost_rooms.clone();
    authoring.scrub_account_replies("profile-1", |room| !lost.iter().any(|entry| entry == room));
    assert_eq!(authoring.draft().text, "active text");
    assert!(authoring.draft().reply.is_none());
    assert_eq!(
        session.finish_send(started.effect.handle(), ok(message("A", "13", "late"))),
        Completion::Stale
    );

    // The still-listed revoked room can be explicitly revalidated; it stays
    // empty and non-writable until history succeeds.
    let selected = match session.select("A") {
        SelectOutcome::Selected(selection) => selection,
        other => panic!("unexpected {other:?}"),
    };
    assert!(!selected.warm);
    assert!(session.timeline().is_empty());
    assert!(!session.fresh_loaded());
    assert!(!session.can_send());
    assert_eq!(session.request_poll(), None);
    let history = selected.effect.expect("revalidation history");
    complete_page(
        &mut session,
        history.handle(),
        page(
            vec![message("A", "11", "one"), message("A", "12", "two")],
            Some("10"),
        ),
    );
    assert!(session.accessible("A"));
    assert!(session.fresh_loaded());
    assert_eq!(row_ids(&session), vec!["11", "12"]);

    // 404 also revokes.
    let poll = start_poll(&mut session);
    let update = match session.finish_page(poll.handle(), err::<MessagePage>(access_failure(404))) {
        Completion::Applied(update) => update,
        Completion::Stale => panic!("current poll"),
    };
    assert_eq!(update.lost_rooms, vec!["A".to_owned()]);
    assert!(session.active_room().is_none());
    assert!(session.room("A").is_some()); // still listed, may revalidate
    assert!(!session.accessible("A"));

    // Lobby blocks ordinary users, not moderators, and clears bodies/caches.
    let mut lobby = new_session(1);
    let mut user = room("U", 30);
    user.participant_type = "user".to_owned();
    let mut moderator = room("M", 20);
    moderator.participant_type = "2".to_owned();
    moderator.lobby_state = "1".to_owned();
    let mut owner = room("O", 10);
    owner.participant_type = "owner".to_owned();
    owner.lobby_state = "1".to_owned();
    let mut guest_mod = room("G", 5);
    guest_mod.participant_type = "6".to_owned();
    guest_mod.lobby_state = "1".to_owned();
    let _ = set_rooms(&mut lobby, vec![user.clone(), moderator, owner, guest_mod]);
    assert!(lobby.accessible("M"));
    assert!(lobby.accessible("O"));
    assert!(lobby.accessible("G"));
    select_loaded(
        &mut lobby,
        "M",
        vec![message("M", "1", "moderator lobby")],
        Some("0"),
    );
    assert!(lobby.can_send());
    let selected_u = match lobby.select("U") {
        SelectOutcome::Selected(selection) => selection,
        other => panic!("unexpected {other:?}"),
    };
    complete_page(
        &mut lobby,
        &selected_u.effect.unwrap().handle().clone(),
        page(vec![message("U", "5", "user room")], Some("4")),
    );
    let mut lobby_authoring = authoring_on("profile-1", &lobby, "U");
    lobby_authoring.set_text("lobby draft");
    assert!(lobby_authoring.set_reply(Some(Reply {
        message_id: "5".to_owned(),
    })));
    let mut blocked_user = user.clone();
    blocked_user.lobby_state = "1".to_owned();
    blocked_user.last_message = Some(parent("U", "9", "secret"));
    blocked_user.last_message_preview = "secret".to_owned();
    let update = set_rooms(&mut lobby, vec![blocked_user, room("M", 20)]);
    assert!(update.lost_rooms.contains(&"U".to_owned()));
    assert!(!lobby.accessible("U"));
    assert_eq!(lobby.select("U"), SelectOutcome::Unavailable);
    assert_eq!(lobby.room("U").unwrap().last_message_preview, "");
    let lost = update.lost_rooms.clone();
    lobby_authoring
        .scrub_account_replies("profile-1", |room| !lost.iter().any(|entry| entry == room));
    assert_eq!(lobby_authoring.draft().text, "lobby draft");
    assert!(lobby_authoring.draft().reply.is_none());

    // Snapshot removal of an inactive room reports the lost id and scrubs its
    // inactive draft quote.
    let mut removal = new_session(1);
    set_rooms(&mut removal, vec![room("A", 20), room("B", 10)]);
    select_loaded(&mut removal, "A", vec![message("A", "11", "a")], Some("10"));
    let mut authoring = authoring_on("profile-1", &removal, "A");
    authoring.set_text("A draft");
    assert!(authoring.set_reply(Some(Reply {
        message_id: "11".to_owned(),
    })));
    let _ = authoring.switch_room(Some("B"));
    authoring.set_writable(true);
    authoring.set_text("B draft");
    assert!(authoring.set_reply(Some(Reply {
        message_id: "15".to_owned(),
    })));
    let _ = authoring.switch_room(Some("A"));
    let update = set_rooms(&mut removal, vec![room("A", 20)]);
    assert_eq!(update.lost_rooms, vec!["B".to_owned()]);
    let lost = update.lost_rooms.clone();
    authoring.scrub_account_replies("profile-1", |room| !lost.iter().any(|entry| entry == room));
    assert_eq!(authoring.draft().text, "A draft");
    assert!(authoring.draft().reply.is_some());
    let _ = authoring.switch_room(Some("B"));
    assert_eq!(authoring.draft().text, "B draft");
    assert!(authoring.draft().reply.is_none());
}

#[test]
fn reaction_permission_is_independent_of_posting_on_new_servers() {
    let legacy = &["chat-permission", "reactions"][..];
    let separate = &["chat-permission", "reactions", "react-permission"][..];
    for (features, permissions, read_only, can_send, can_react) in [
        (&["chat-permission"][..], 128, 0, true, false),
        (legacy, 128, 0, true, true),
        (legacy, 256, 0, false, false),
        (separate, 128, 0, true, false),
        (separate, 256, 0, false, true),
        (separate, 384, 1, false, false),
    ] {
        let mut session = new_session_with_features(1, features);
        let mut room = room("A", 10);
        room.permissions = permissions;
        room.read_only_state = read_only;
        set_rooms(&mut session, vec![room]);
        assert!(!session.can_react());
        select_loaded(&mut session, "A", vec![message("A", "1", "hi")], Some("1"));
        assert_eq!(
            (session.can_send(), session.can_react()),
            (can_send, can_react)
        );
    }
}

#[test]
fn permissions_capabilities_expiry_and_unknown_never_write() {
    let mut unknown = Session::new(account(1));
    set_rooms(&mut unknown, vec![room("A", 20)]);
    select_loaded(
        &mut unknown,
        "A",
        vec![message("A", "11", "one")],
        Some("10"),
    );
    assert!(!unknown.can_send());
    assert!(!unknown.writable());
    let mut authoring = authoring_on("profile-1", &unknown, "A");
    authoring.set_writable(true); // misconfigured caller still cannot write
    authoring.set_text("unknown caps");
    let request = authoring.begin_send().expect("authoring allows");
    let id = request.id;
    match unknown.send(request) {
        Err(SendRejected {
            id: rejected,
            reason: SendRejectReason::UnknownCapabilities,
        }) => assert_eq!(rejected, id),
        other => panic!("unexpected {other:?}"),
    }
    assert_eq!(authoring.send_failed(id), Ok(RecoveryTarget::Active));
    assert_eq!(authoring.draft().text, "unknown caps");

    let mut permissions = new_session_with_features(1, &["chat-permission"]);
    let mut protected = room("P", 20);
    protected.permissions = 0;
    let mut open = room("O", 10);
    open.permissions = 128;
    let _ = set_rooms(&mut permissions, vec![protected, open]);
    select_loaded(
        &mut permissions,
        "P",
        vec![message("P", "11", "readable")],
        Some("10"),
    );
    assert!(!permissions.can_send());
    let mut authoring = authoring_on("profile-1", &permissions, "P");
    authoring.set_writable(true);
    authoring.set_text("nope");
    let request = authoring.begin_send().expect("authoring allows");
    let id = request.id;
    match permissions.send(request) {
        Err(SendRejected {
            reason: SendRejectReason::Forbidden,
            ..
        }) => {}
        other => panic!("unexpected {other:?}"),
    }
    assert_eq!(authoring.send_failed(id), Ok(RecoveryTarget::Active));

    let mut granted = room("P", 20);
    granted.permissions = 128;
    let _ = set_rooms(&mut permissions, vec![granted.clone(), room("O", 10)]);
    assert!(permissions.can_send());
    granted.read_only_state = 1;
    let _ = set_rooms(&mut permissions, vec![granted.clone(), room("O", 10)]);
    assert!(!permissions.can_send());
    assert!(matches!(
        permissions.send({
            authoring.set_text("readonly");
            authoring.begin_send().expect("authoring")
        }),
        Err(SendRejected {
            reason: SendRejectReason::ReadOnly,
            ..
        })
    ));

    let mut expiring = new_session(1);
    let mut room_e = room("E", 20);
    room_e.message_expiration = 60;
    let _ = set_rooms(&mut expiring, vec![room_e, room("O", 10)]);
    select_loaded(
        &mut expiring,
        "E",
        vec![message("E", "1", "soon")],
        Some("0"),
    );
    let _ = expiring.select("O");
    assert_eq!(expiring.cache_stats().rooms, 0);
}

#[test]
fn startup_preloads_respect_room_policy_and_selection() {
    let mut session = new_session(1);
    let mut rooms: Vec<_> = ["A", "B", "C", "D", "E", "F", "G"]
        .into_iter()
        .map(|token| {
            let mut r = room(token, 100 - i64::from(token.as_bytes()[0]));
            r.last_message = Some(parent(token, "7", "tail"));
            r
        })
        .collect();
    rooms[1].is_sensitive = true;
    rooms[2].message_expiration = 10;
    rooms[3].lobby_state = "1".into();
    set_rooms(&mut session, rooms.clone());
    select_loaded(&mut session, "A", vec![message("A", "7", "first")], None);
    let targets: Vec<_> = session.preload_targets().collect();
    assert_eq!(
        targets.iter().map(|t| t.room.as_str()).collect::<Vec<_>>(),
        ["E", "F"]
    );
    let mut expiring = message("E", "7", "temporary");
    expiring.expiration_timestamp = Some(42);
    session.finish_preload(targets[0].clone(), ok(page(vec![expiring], None)));
    assert_eq!(session.cache_stats().rows, 0);
    rooms[4].is_sensitive = true;
    set_rooms(&mut session, rooms);
    session.finish_preload(
        targets[0].clone(),
        ok(page(vec![message("E", "7", "secret")], None)),
    );
    assert_eq!(session.cache_stats().rows, 0);
    select_loaded(&mut session, "F", vec![message("F", "7", "fresh")], None);
    session.finish_preload(
        targets[1].clone(),
        ok(page(vec![message("F", "7", "late")], None)),
    );
    assert_eq!(session.cache_stats().rooms, 1);
    assert_eq!(session.message("7").unwrap().text, "fresh");
}

#[test]
fn cache_takes_target_before_eviction_and_drops_the_oldest_room() {
    let tokens: Vec<_> = (1..=MAX_CACHED_ROOMS + 2)
        .map(|i| format!("r{i:02}"))
        .collect();
    let mut session = session_with(&[], tokens.iter().map(|t| room(t, 10)).collect());
    for token in &tokens[..=MAX_CACHED_ROOMS] {
        select_one(&mut session, token, "1", token);
    }
    assert_eq!(session.cache_stats().rooms, MAX_CACHED_ROOMS);
    // Taking the oldest room first saves it from eviction by the outgoing one.
    assert!(select_room(&mut session, "r01").warm);
    assert_eq!(row_ids(&session), ["1"]);
    assert_eq!(session.forward_cursor(), "1");
    assert!(select_room(&mut session, "r02").warm);

    // Revisit makes r01 and r02 recent. One more room now displaces r03.
    select_one(&mut session, tokens.last().unwrap(), "1", "extra");
    assert!(select_room(&mut session, "r01").warm);
    assert_eq!(session.cache_stats().rooms, MAX_CACHED_ROOMS);
    assert!(!select_room(&mut session, "r03").warm);
}

#[test]
fn cache_tail_large_payload_nested_accounting_and_lru_trim() {
    let mut session = new_session(1);
    set_rooms(&mut session, vec![room("L", 20), room("B", 10)]);
    let selection = match session.select("L") {
        SelectOutcome::Selected(selection) => selection,
        other => panic!("unexpected {other:?}"),
    };
    let handle = selection.effect.unwrap().handle().clone();
    let mut rows = Vec::new();
    for index in 1..=150 {
        let text = format!("row-{index}-{}", "x".repeat(1024));
        rows.push(message("L", &index.to_string(), &text));
    }
    let mut big = message("L", "151", "nested tail");
    let mut quote = parent("L", "150", &"q".repeat(20 * 1024));
    quote.author_display_name = "Quoted".to_owned();
    big.parent = Some(Box::new(quote));
    let mut parameter = MessageParameter::default();
    parameter.name = "file".to_owned();
    parameter.parameter_type = "file".to_owned();
    parameter.id = "44".to_owned();
    parameter.label = "report.pdf".to_owned();
    parameter.text = "p".repeat(5 * 1024);
    parameter.link = "https://invalid.example/file".to_owned();
    big.message_parameters.push(parameter);
    let mut poll = Poll::default();
    poll.id = "7".to_owned();
    poll.question = "Question?".to_owned();
    poll.options = vec!["A".to_owned(), "B".to_owned()];
    let mut vote = PollVoteDetail::default();
    vote.actor_id = "bob".to_owned();
    vote.actor_display_name = "Bob".to_owned();
    poll.details.push(vote);
    big.poll = Some(Box::new(poll));
    // Text expansion and filtering can leave allocations larger than the
    // displayed content. Both the text and the nested list stay in the cache.
    big.text.reserve_exact(256 * 1024);
    big.message_parameters.reserve_exact(2048);
    let retained =
        big.text.capacity() + big.message_parameters.capacity() * size_of::<MessageParameter>();
    rows.push(big);
    complete_page(&mut session, &handle, page(rows, Some("0")));
    assert_eq!(session.timeline().len(), 151);
    let _ = session.select("B");
    let stats = session.cache_stats();
    assert_eq!(stats.rooms, 1);
    assert_eq!(stats.rows, 100);
    assert!(stats.bytes > retained + 64 * 1024);
    assert!(stats.bytes <= MAX_CACHE_BYTES);

    let warm = match session.select("L") {
        SelectOutcome::Selected(selection) => selection,
        other => panic!("unexpected {other:?}"),
    };
    assert!(warm.warm);
    assert_eq!(session.timeline().len(), 100);
    assert_eq!(session.timeline().first_id(), Some("52"));
    assert_eq!(session.timeline().last_id(), Some("151"));
    assert_eq!(
        session
            .timeline()
            .get("151")
            .unwrap()
            .parent
            .as_ref()
            .unwrap()
            .text
            .len(),
        20 * 1024
    );
    // A truncated warm tail uses its new head as the older anchor.
    assert_eq!(session.older_cursor(), "52");

    let mut pressure = new_session(1);
    set_rooms(&mut pressure, vec![room("big", 20), room("small", 10)]);
    let selection = match pressure.select("big") {
        SelectOutcome::Selected(selection) => selection,
        other => panic!("unexpected {other:?}"),
    };
    let handle = selection.effect.unwrap().handle().clone();
    let huge: Vec<Message> = (1..=100)
        .map(|index| {
            message(
                "big",
                &index.to_string(),
                &format!("{index}-{}", "y".repeat(100 * 1024)),
            )
        })
        .collect();
    complete_page(&mut pressure, &handle, page(huge, Some("0")));
    let sel_small = match pressure.select("small") {
        SelectOutcome::Selected(selection) => selection,
        other => panic!("unexpected {other:?}"),
    };
    let stats = pressure.cache_stats();
    assert_eq!(stats.rooms, 1);
    assert!(stats.rows > 0 && stats.rows < 100);
    assert!(stats.bytes <= MAX_CACHE_BYTES);
    complete_page(
        &mut pressure,
        &sel_small.effect.unwrap().handle().clone(),
        page(vec![message("small", "1", "tiny")], Some("0")),
    );
    let warm_big = match pressure.select("big") {
        SelectOutcome::Selected(selection) => selection,
        other => panic!("unexpected {other:?}"),
    };
    assert!(warm_big.warm);
    assert!(!pressure.timeline().is_empty());
    assert_eq!(pressure.timeline().last_id(), Some("100"));
    assert_eq!(
        pressure.timeline().first_id(),
        Some(pressure.older_cursor())
    );
    assert_eq!(pressure.forward_cursor(), "100");
    assert!(pressure.cache_stats().bytes <= MAX_CACHE_BYTES);
}

#[test]
fn cache_exclusions_and_purge_on_snapshot() {
    let mut excluded = new_session(1);
    let mut sensitive = room("S", 30);
    sensitive.is_sensitive = true;
    let mut expiring = room("E", 20);
    expiring.message_expiration = 60;
    let mut lobby = room("L", 10);
    lobby.lobby_state = "1".to_owned();
    let _ = set_rooms(
        &mut excluded,
        vec![sensitive, expiring, lobby, room("O", 5)],
    );
    assert_eq!(excluded.select("L"), SelectOutcome::Unavailable);
    for token in ["S", "E"] {
        let selection = match excluded.select(token) {
            SelectOutcome::Selected(selection) => selection,
            other => panic!("unexpected {other:?}"),
        };
        complete_page(
            &mut excluded,
            &selection.effect.unwrap().handle().clone(),
            page(vec![message(token, "1", "private")], Some("0")),
        );
        let _ = excluded.select("O");
        assert_eq!(excluded.cache_stats().rooms, 0);
        let again = match excluded.select(token) {
            SelectOutcome::Selected(selection) => selection,
            other => panic!("unexpected {other:?}"),
        };
        assert!(!again.warm);
    }

    let mut purged = new_session(1);
    let ok_room = room("K", 20);
    set_rooms(&mut purged, vec![ok_room.clone(), room("O", 10)]);
    select_loaded(
        &mut purged,
        "K",
        vec![message("K", "1", "cached")],
        Some("0"),
    );
    let _ = purged.select("O");
    assert_eq!(purged.cache_stats().rooms, 1);
    let mut changed = ok_room.clone();
    changed.is_sensitive = true;
    let _ = set_rooms(&mut purged, vec![changed, room("O", 10)]);
    assert_eq!(purged.cache_stats().rooms, 0);
    let _ = set_rooms(&mut purged, vec![ok_room.clone(), room("O", 10)]);
    let selection = match purged.select("K") {
        SelectOutcome::Selected(selection) => selection,
        other => panic!("unexpected {other:?}"),
    };
    assert!(!selection.warm);
    complete_page(
        &mut purged,
        &selection.effect.unwrap().handle().clone(),
        page(vec![message("K", "1", "cached")], Some("0")),
    );
    let _ = purged.select("O");
    assert_eq!(purged.cache_stats().rooms, 1);
    let mut expired = ok_room.clone();
    expired.message_expiration = 30;
    let _ = set_rooms(&mut purged, vec![expired, room("O", 10)]);
    assert_eq!(purged.cache_stats().rooms, 0);
}

#[test]
fn mixed_poll_reports_only_surviving_changes_in_display_order() {
    let mut session = new_session(1);
    set_rooms(&mut session, vec![room("A", 20)]);
    let rows = ["8", "10", "11", "13", "15"].map(|id| message("A", id, "old"));
    select_loaded(&mut session, "A", rows.into(), Some("7"));
    let before = row_ids(&session);
    let poll = start_poll(&mut session);
    let update = complete_page(
        &mut session,
        poll.handle(),
        page(
            vec![
                message("A", "16", "new"),
                message("A", "12", "new"),
                message("A", "9", "new"),
                message("A", "14", "never visible"),
                edit_event("A", "17", "13", "edit", 100),
                edit_event("A", "18", "8", "edit", 100),
                edit_event("A", "19", "12", "edited before display", 100),
                delete_event("A", "20", "10"),
                delete_event("A", "21", "10"),
                delete_event("A", "22", "11"),
                delete_event("A", "23", "14"),
                delete_event("A", "24", "15"),
            ],
            None,
        ),
    );
    assert_eq!(apply_delta(before, &update.rows), row_ids(&session));
    assert_eq!(row_ids(&session), ["8", "9", "12", "13", "16"]);
    assert_eq!(update.changed, ["8", "13"]);
    assert!(matches!(update.rows.changes.as_slice(), [
        ListChange::Remove { at: 4, count: 1 },
        ListChange::Remove { at: 1, count: 2 },
        ListChange::Insert { at: 1, ids },
        ListChange::Insert { at: 4, .. },
        ListChange::Update { at: 0, .. },
        ListChange::Update { at: 3, .. },
    ] if ids == &["9", "12"]));
}

#[test]
fn large_histories_incremental_and_preserve_paged_head_anchor() {
    let mut session = new_session(1);
    set_rooms(&mut session, vec![room("A", 20)]);
    let selection = match session.select("A") {
        SelectOutcome::Selected(selection) => selection,
        other => panic!("unexpected {other:?}"),
    };
    let handle = selection.effect.unwrap().handle().clone();
    let rows: Vec<Message> = (1001..=6000)
        .map(|id| message("A", &id.to_string(), "m"))
        .collect();
    let update = complete_page(&mut session, &handle, page(rows.clone(), Some("1000")));
    assert!(!update.rows.reset);
    assert_eq!(update.rows.changes.len(), 1);
    assert!(matches!(
        &update.rows.changes[0],
        ListChange::Insert { at: 0, ids } if ids.len() == 5000
    ));
    assert_eq!(session.timeline().len(), 5000);

    let refresh = session.request_history().expect("refresh effect");
    let update = complete_page(&mut session, refresh.handle(), page(rows, Some("1000")));
    assert!(update.rows.is_empty());
    assert!(!update.rows.reset);
    assert!(update.rooms.is_empty());
    assert_eq!(session.timeline().len(), 5000);

    let poll = start_poll(&mut session);
    let update = complete_page(
        &mut session,
        poll.handle(),
        page(vec![edit_event("A", "6002", "2500", "changed", 900)], None),
    );
    assert!(!update.rows.reset);
    assert_eq!(update.rows.changes.len(), 1);
    assert!(matches!(
        update.rows.changes.as_slice(),
        [ListChange::Update { at: 1499, id }] if id == "2500"
    ));
    assert_eq!(update.changed, vec!["2500".to_owned()]);
    assert_eq!(session.message("2500").unwrap().text, "changed");

    let older = start_older(&mut session);
    let older_rows: Vec<Message> = (901..=1000)
        .map(|id| message("A", &id.to_string(), "old"))
        .collect();
    let update = complete_page(&mut session, older.handle(), page(older_rows, Some("900")));
    assert!(!update.rows.reset);
    assert!(matches!(
        update.rows.changes.as_slice(),
        [ListChange::Insert { at: 0, ids }] if ids.len() == 100
    ));
    assert_eq!(session.timeline().len(), 5100);
    assert_eq!(session.timeline().rows()[0].id, "901");

    // Separate regression: preserve paged head [9,10] across [11,12] refresh
    // including the older anchor.
    let mut paged = new_session(1);
    set_rooms(&mut paged, vec![room("A", 20)]);
    select_loaded(
        &mut paged,
        "A",
        vec![message("A", "11", "one"), message("A", "12", "two")],
        Some("10"),
    );
    let older = start_older(&mut paged);
    complete_page(
        &mut paged,
        older.handle(),
        page(
            vec![message("A", "9", "nine"), message("A", "10", "ten")],
            Some("8"),
        ),
    );
    assert_eq!(row_ids(&paged), vec!["9", "10", "11", "12"]);
    assert_eq!(paged.older_cursor(), "8");

    let refresh = paged.request_history().expect("paged refresh history");
    assert!(matches!(refresh, Effect::History { .. }));
    let update = complete_page(
        &mut paged,
        refresh.handle(),
        page(
            vec![message("A", "11", "one"), message("A", "12", "two")],
            Some("10"),
        ),
    );
    assert!(update.rows.is_empty());
    assert!(!update.rows.reset);
    assert_eq!(row_ids(&paged), vec!["9", "10", "11", "12"]);
    assert_eq!(paged.older_cursor(), "8");

    let refresh = paged.request_history().expect("paged refresh history");
    let update = complete_page(
        &mut paged,
        refresh.handle(),
        page(
            vec![
                message("A", "11", "one edited"),
                message("A", "12", "two"),
                message("A", "13", "thirteen"),
            ],
            Some("10"),
        ),
    );
    assert!(!update.rows.reset);
    assert_eq!(row_ids(&paged), vec!["9", "10", "11", "12", "13"]);
    assert_eq!(paged.message("11").unwrap().text, "one edited");
    assert_eq!(paged.older_cursor(), "8");

    // Disjoint refresh replaces the old head instead of preserving stale rows.
    let refresh = paged.request_history().expect("paged refresh history");
    let update = complete_page(
        &mut paged,
        refresh.handle(),
        page(
            vec![message("A", "20", "new"), message("A", "21", "newer")],
            Some("19"),
        ),
    );
    assert!(!update.rows.reset);
    assert_eq!(row_ids(&paged), vec!["20", "21"]);
    assert_eq!(paged.older_cursor(), "19");
}

#[test]
fn foreign_only_pages_preserve_the_snapshot_and_do_not_grant_freshness() {
    let mut session = loaded_ab();
    let wrong = || page_with_common(vec![message("B", "99", "foreign")], Some("90"), Some("90"));
    for kind in [RequestKind::History, RequestKind::Older, RequestKind::Poll] {
        let effect = match kind {
            RequestKind::History => session.request_history().unwrap(),
            RequestKind::Older => start_older(&mut session),
            _ => start_poll(&mut session),
        };
        let update = complete_page(&mut session, effect.handle(), wrong());
        assert_eq!(
            update.error,
            Some(Failure::Category(ErrorCategory::ProtocolError))
        );
        assert_eq!(row_ids(&session), ["11", "12"]);
        assert_eq!(session.forward_cursor(), "12");
        assert_eq!(session.older_cursor(), "10");
        assert_eq!(session.last_common_read_message_id(), "8");
    }
    let SelectOutcome::Selected(selection) = session.select("B") else {
        panic!()
    };
    complete_page(
        &mut session,
        selection.effect.unwrap().handle(),
        page(vec![message("A", "1", "other")], None),
    );
    assert!(!session.fresh_loaded());
    assert!(matches!(
        session.request_history(),
        Some(Effect::History { .. })
    ));
}

#[test]
fn warm_revisit_keeps_hidden_deletion_and_foreign_pages_are_ignored() {
    let mut session = new_session(1);
    set_rooms(&mut session, vec![room("A", 20), room("B", 10)]);
    select_loaded(
        &mut session,
        "A",
        vec![message("A", "11", "one"), message("A", "12", "two")],
        Some("10"),
    );
    let poll = start_poll(&mut session);
    complete_page(
        &mut session,
        poll.handle(),
        page(vec![delete_event("A", "13", "11")], None),
    );
    assert!(session.message("11").is_none());
    let _ = session.select("B");
    let warm = match session.select("A") {
        SelectOutcome::Selected(selection) => selection,
        other => panic!("unexpected {other:?}"),
    };
    assert!(warm.warm);
    complete_page(
        &mut session,
        warm.effect.unwrap().handle(),
        not_modified(Some("13")),
    );
    assert_eq!(session.older_cursor(), "10");
    let older = start_older(&mut session);
    complete_page(
        &mut session,
        older.handle(),
        page(vec![message("A", "11", "resurrect")], Some("5")),
    );
    assert_eq!(row_ids(&session), vec!["12"]);
    assert!(session.message("11").is_none());

    // Foreign message/page events never enter the timeline or scrub quotes.
    let mut foreign = new_session(1);
    set_rooms(&mut foreign, vec![room("A", 20)]);
    select_loaded(
        &mut foreign,
        "A",
        vec![with_parent(message("A", "12", "reply"), "A", "11", "quote")],
        Some("10"),
    );
    let poll = start_poll(&mut foreign);
    let update = complete_page(
        &mut foreign,
        poll.handle(),
        page(
            vec![message("B", "90", "foreign"), delete_event("B", "91", "12")],
            None,
        ),
    );
    assert!(update.rows.is_empty());
    assert!(update.changed.is_empty());
    assert!(update.withdrawn.is_empty());
    assert_eq!(row_ids(&foreign), vec!["12"]);
    assert!(foreign.message("12").unwrap().parent.is_some());
}

#[test]
fn pending_overflow_excludes_stale_pages_quotes_and_acknowledgements() {
    use crate::timeline::{MAX_PENDING_BYTES, MAX_WITHDRAWALS};
    let mut timeline = Timeline::default();
    let reply = |id| with_parent(message("A", id, "reply"), "A", "8", "stale");
    timeline.apply_incremental(vec![
        reply("8000"),
        message("A", "1", "visible"),
        with_parent(message("A", "9000", "reply"), "A", "2", "stale"),
    ]);
    let report = timeline.apply_incremental(vec![edit_event(
        "A",
        "8100",
        "8",
        &"x".repeat(MAX_PENDING_BYTES),
        100,
    )]);
    assert_eq!(report.withdrawn, ["8"]);
    assert!(timeline.get("8000").unwrap().parent.is_none());
    assert!(timeline.cache_bytes() < MAX_PENDING_BYTES);
    for id in 10..=MAX_WITHDRAWALS + 10 {
        timeline.apply_incremental(vec![delete_event(
            "A",
            &(8200 + id).to_string(),
            &id.to_string(),
        )]);
    }
    assert!(timeline.cache_bytes() < MAX_PENDING_BYTES);
    assert_eq!(timeline.get("1").unwrap().text, "visible");
    assert!(timeline.get("9000").unwrap().parent.is_none());
    let edit = timeline.apply_incremental(vec![edit_event("A", "13000", "2", "updated", 200)]);
    assert_eq!(edit.withdrawn, ["2"]);
    assert!(!timeline.allows_snippet("2"));
    timeline.apply_incremental(vec![message("A", "1", "updated")]);
    assert_eq!(timeline.get("1").unwrap().text, "updated");
    for id in ["8", "10", "4096"] {
        let stale = || message("A", id, "stale");
        assert!(!timeline.allows_snippet(id));
        assert!(timeline.context_rows(vec![stale()]).is_empty());
        timeline.apply_older(vec![stale()]);
        timeline.append_ack(stale());
        timeline.apply_incremental(vec![stale()]);
        assert!(timeline.get(id).is_none());
    }
    timeline.apply_incremental(vec![reply("8300")]);
    assert!(timeline.get("8300").unwrap().parent.is_none());
    assert!(timeline.allows_snippet("8300"));

    let mut cleared = reaction_event("A", "14000", "5000", Some(&[]), &[]);
    cleared.id.reserve(MAX_PENDING_BYTES);
    timeline.apply_incremental(vec![cleared]);
    let mut stale = message("A", "5000", "older");
    stale.reactions.insert("👍".into(), 1);
    timeline.apply_older(vec![
        stale,
        reaction_event("A", "5100", "5000", Some(&[("👍", 1)]), &["👍"]),
    ]);
    assert!(timeline.get("5000").unwrap().reactions.is_empty());
    assert!(timeline.get("5000").unwrap().reactions_self.is_empty());

    let mut session = new_session(1);
    set_rooms(&mut session, vec![room("A", 20), room("B", 10)]);
    select_loaded(&mut session, "A", vec![reply("8000")], Some("7000"));
    let poll = start_poll(&mut session);
    let update = complete_page(
        &mut session,
        poll.handle(),
        page(
            vec![edit_event(
                "A",
                "8100",
                "8",
                &"x".repeat(MAX_PENDING_BYTES),
                100,
            )],
            None,
        ),
    );
    assert!(update.history_limited);
    let _ = session.select("B");
    assert!(matches!(session.select("A"), SelectOutcome::Selected(s) if !s.warm));
}

#[test]
fn pending_edit_reconciles_replies_across_batches_and_truncation() {
    let mut session = new_session(1);
    set_rooms(&mut session, vec![room("A", 20)]);
    select_loaded(
        &mut session,
        "A",
        vec![message("A", "20", "head")],
        Some("15"),
    );
    let poll = start_poll(&mut session);
    let mut edit = edit_event("A", "21", "10", "new", 500);
    edit.parent.as_mut().unwrap().text_may_be_truncated = true;
    complete_page(&mut session, poll.handle(), page(vec![edit], None));

    // Reply arrives in a different batch while target 10 is still unloaded.
    let older = start_older(&mut session);
    let update = complete_page(
        &mut session,
        older.handle(),
        page(
            vec![with_parent(
                message("A", "11", "reply"),
                "A",
                "10",
                "old quote",
            )],
            Some("10"),
        ),
    );
    assert_eq!(row_ids(&session), vec!["11", "20"]);
    assert_eq!(
        session.message("11").unwrap().parent.as_ref().unwrap().text,
        "new"
    );
    assert!(
        session
            .message("11")
            .unwrap()
            .parent
            .as_ref()
            .unwrap()
            .text_may_be_truncated
    );
    assert!(update.changed.is_empty()); // row 11 is newly inserted

    // Target arrives later with a duplicate row; pending edit completes both.
    let older = start_older(&mut session);
    let update = complete_page(
        &mut session,
        older.handle(),
        page(
            vec![
                message("A", "10", "old"),
                with_parent(message("A", "10", "duplicate old"), "A", "10", "x"),
            ],
            Some("9"),
        ),
    );
    assert_eq!(row_ids(&session), vec!["10", "11", "20"]);
    let row10 = session.message("10").unwrap();
    assert_eq!(row10.text, "new");
    assert!(row10.text_may_be_truncated);
    assert_eq!(
        session.message("11").unwrap().parent.as_ref().unwrap().text,
        "new"
    );
    assert!(!update.changed.contains(&"11".to_owned())); // already reconciled

    // A reply arriving after the edit in another batch uses the loaded parent.
    let older = start_older(&mut session);
    let update = complete_page(
        &mut session,
        older.handle(),
        page(
            vec![with_parent(
                message("A", "8", "late reply"),
                "A",
                "10",
                "stale quote",
            )],
            Some("7"),
        ),
    );
    assert_eq!(
        session.message("8").unwrap().parent.as_ref().unwrap().text,
        "new"
    );
    assert!(!update.changed.contains(&"8".to_owned()));

    // A duplicate batch with a tombstone keeps the tombstone authoritative.
    let poll = start_poll(&mut session);
    complete_page(
        &mut session,
        poll.handle(),
        page(
            vec![
                message("A", "30", "live"),
                tombstone("A", "30"),
                tombstone("A", "31"),
                message("A", "31", "deleted first"),
            ],
            None,
        ),
    );
    assert!(session.timeline().get("30").unwrap().deleted);
    assert!(session.timeline().get("31").unwrap().deleted);
    assert!(session.message("30").is_none());
    assert!(session.message("31").is_none());
}

#[test]
fn pending_edit_and_reaction_preserve_newest_order_and_quote_loaded_replies() {
    let mut session = new_session(1);
    set_rooms(&mut session, vec![room("A", 20)]);
    select_loaded(
        &mut session,
        "A",
        vec![
            with_parent(message("A", "11", "reply"), "A", "10", "old quote"),
            message("A", "200", "head"),
        ],
        Some("100"),
    );
    let poll = start_poll(&mut session);
    complete_page(
        &mut session,
        poll.handle(),
        page(
            vec![
                edit_event("A", "201", "10", "newer edit", 900),
                reaction_event("A", "202", "10", Some(&[("👍", 3)]), &["👍"]),
            ],
            None,
        ),
    );
    // Existing loaded reply is reconciled when the pending edit arrives.
    assert_eq!(
        session.message("11").unwrap().parent.as_ref().unwrap().text,
        "newer edit"
    );

    // Older page contains older hidden events without visible 10; newer
    // pending edit/reaction must survive.
    let older = start_older(&mut session);
    let update = complete_page(
        &mut session,
        older.handle(),
        page(
            vec![
                reaction_event("A", "60", "10", Some(&[("❤️", 1)]), &["❤️"]),
                edit_event("A", "61", "10", "older edit", 600),
            ],
            Some("50"),
        ),
    );
    assert!(update.changed.is_empty());
    assert_eq!(row_ids(&session), vec!["11", "200"]);
    assert_eq!(
        session.message("11").unwrap().parent.as_ref().unwrap().text,
        "newer edit"
    );

    // Later page loads duplicate old rows; pending newest edit and reaction apply.
    let older = start_older(&mut session);
    let update = complete_page(
        &mut session,
        older.handle(),
        page(
            vec![
                message("A", "10", "old"),
                message("A", "10", "duplicate old"),
            ],
            Some("9"),
        ),
    );
    assert_eq!(row_ids(&session), vec!["10", "11", "200"]);
    let row10 = session.message("10").unwrap();
    assert_eq!(row10.text, "newer edit");
    assert_eq!(row10.reactions.get("👍"), Some(&3));
    assert!(!row10.reactions.contains_key("❤️"));
    assert_eq!(
        session.message("11").unwrap().parent.as_ref().unwrap().text,
        "newer edit"
    );
    assert!(!update.changed.contains(&"11".to_owned()));

    // Prepending the parent moved the first reply. An appended reply
    // must also receive subsequent edits and withdrawals.
    let poll = start_poll(&mut session);
    let update = complete_page(
        &mut session,
        poll.handle(),
        page(
            vec![
                edit_event("A", "203", "10", "new", 901),
                with_parent(message("A", "204", "also"), "A", "10", "stale"),
            ],
            None,
        ),
    );
    assert_eq!(update.changed, ["10", "11"]);
    for id in ["11", "204"] {
        assert_eq!(
            session.message(id).unwrap().parent.as_ref().unwrap().text,
            "new"
        );
    }
    let poll = start_poll(&mut session);
    let update = complete_page(
        &mut session,
        poll.handle(),
        page(vec![edit_event("A", "205", "10", "latest", 902)], None),
    );
    assert_eq!(update.changed, ["10", "11", "204"]);
    let refresh = session.request_history().unwrap();
    let update = complete_page(
        &mut session,
        refresh.handle(),
        page(
            vec![message("A", "200", "head"), delete_event("A", "206", "10")],
            None,
        ),
    );
    assert_eq!(row_ids(&session), ["11", "200"]);
    assert!(session.message("11").unwrap().parent.is_none());
    assert_eq!(
        update.rows.changes,
        [
            ListChange::Remove { at: 3, count: 1 },
            ListChange::Remove { at: 0, count: 1 },
            ListChange::Update {
                at: 0,
                id: "11".into()
            },
        ]
    );

    // Older page with visible target and older events still loses to pending
    // newest ordering (new session so target is unloaded again).
    let mut second = new_session(1);
    set_rooms(&mut second, vec![room("A", 20)]);
    select_loaded(
        &mut second,
        "A",
        vec![message("A", "200", "head")],
        Some("100"),
    );
    let poll = start_poll(&mut second);
    complete_page(
        &mut second,
        poll.handle(),
        page(
            vec![
                edit_event("A", "201", "10", "newer edit", 900),
                reaction_event("A", "202", "10", Some(&[("👍", 3)]), &["👍"]),
            ],
            None,
        ),
    );
    let older = start_older(&mut second);
    complete_page(
        &mut second,
        older.handle(),
        page(
            vec![
                message("A", "10", "old"),
                edit_event("A", "61", "10", "older edit", 600),
                edit_event("A", "62", "10", "same time, earlier id", 900),
                reaction_event("A", "60", "10", Some(&[("❤️", 1)]), &["❤️"]),
            ],
            Some("9"),
        ),
    );
    let row10 = second.message("10").unwrap();
    assert_eq!(row10.text, "newer edit");
    assert_eq!(row10.reactions.get("👍"), Some(&3));
    assert_eq!(row10.reactions_self, ["👍"]);
    assert!(!row10.reactions.contains_key("❤️"));
}

#[test]
fn abandon_send_clears_only_its_unscheduled_followup_poll() {
    let mut session = new_session(1);
    set_rooms(&mut session, vec![room("A", 20), room("B", 10)]);
    select_loaded(
        &mut session,
        "A",
        vec![message("A", "11", "one"), message("A", "12", "two")],
        Some("10"),
    );
    let background = session.request_history().expect("background history");
    assert!(matches!(background, Effect::History { .. }));
    let mut authoring = authoring_on("profile-1", &session, "A");
    let (send, send_id) = queue_text(&mut authoring, &mut session, "cannot deliver").expect("send");
    assert_eq!(send.follow_ups.len(), 1);
    let follow_up = send.follow_ups[0].handle().clone();
    let update = match session.abandon_send(send.handle()) {
        Completion::Applied(update) => update,
        Completion::Stale => panic!("current send"),
    };
    assert_eq!(
        update.settled_sends,
        vec![SendSettlement {
            id: send_id,
            outcome: SendOutcome::Failed,
        }]
    );
    assert_eq!(authoring.send_failed(send_id), Ok(RecoveryTarget::Active));
    assert_eq!(
        session.finish_page(&follow_up, ok(page(vec![message("A", "13", "late")], None))),
        Completion::Stale
    );
    let poll = session.request_poll().expect("tail was cleared");
    assert!(matches!(poll, Effect::Poll { .. }));
    complete_page(
        &mut session,
        poll.handle(),
        page(vec![message("A", "13", "fresh")], None),
    );
    assert_eq!(session.message("13").unwrap().text, "fresh");

    // A subsequent unrelated tail request must survive abandoning an older send.
    let background = session.request_history().expect("background history");
    assert!(matches!(background, Effect::History { .. }));
    let (send, send_id) = queue_text(&mut authoring, &mut session, "second").expect("send");
    assert_eq!(send.follow_ups.len(), 1);
    let selected_b = match session.select("B") {
        SelectOutcome::Selected(selection) => selection,
        other => panic!("unexpected {other:?}"),
    };
    let b_history = selected_b.effect.clone().expect("B history");
    let update = match session.abandon_send(send.handle()) {
        Completion::Applied(update) => update,
        Completion::Stale => panic!("current old send"),
    };
    assert_eq!(update.settled_sends[0].id, send_id);
    assert_eq!(authoring.send_failed(send_id), Ok(RecoveryTarget::Active));
    let update = complete_page(
        &mut session,
        b_history.handle(),
        page(vec![message("B", "20", "bee")], Some("19")),
    );
    assert!(!update.rows.reset);
    assert_eq!(row_ids(&session), vec!["20"]);
}

#[test]
fn warm_policy_change_purges_body_and_expiring_rows_are_never_cached() {
    let mut session = new_session(1);
    let a = room("A", 20);
    let b = room("B", 10);
    set_rooms(&mut session, vec![a.clone(), b.clone()]);
    select_loaded(
        &mut session,
        "A",
        vec![message("A", "11", "one"), message("A", "12", "two")],
        Some("10"),
    );
    let selected_b = match session.select("B") {
        SelectOutcome::Selected(selection) => selection,
        other => panic!("unexpected {other:?}"),
    };
    complete_page(
        &mut session,
        &selected_b.effect.unwrap().handle().clone(),
        page(vec![message("B", "20", "bee")], Some("19")),
    );
    let warm = match session.select("A") {
        SelectOutcome::Selected(selection) => selection,
        other => panic!("unexpected {other:?}"),
    };
    assert!(warm.warm);
    let history = warm.effect.expect("revalidation history");
    assert_eq!(row_ids(&session), vec!["11", "12"]);
    assert_eq!(session.forward_cursor(), "12");
    assert_eq!(session.older_cursor(), "10");

    let mut sensitive = a.clone();
    sensitive.is_sensitive = true;
    let update = set_rooms(&mut session, vec![sensitive, b.clone()]);
    assert!(update.rows.reset);
    assert!(session.timeline().is_empty());
    assert_eq!(session.forward_cursor(), "");
    assert_eq!(session.older_cursor(), "");
    assert_eq!(session.active_room(), Some("A"));
    assert!(!session.fresh_loaded());
    assert!(session.accessible("A")); // policy purge is not access loss
    assert!(update.lost_rooms.is_empty());
    assert!(update.effects.is_empty()); // kept the in-flight revalidation plan
    // Fresh live view is still allowed after revalidation.
    complete_page(
        &mut session,
        history.handle(),
        page(vec![message("A", "13", "fresh live")], Some("12")),
    );
    assert!(session.fresh_loaded());
    assert_eq!(row_ids(&session), vec!["13"]);
    assert_eq!(session.message("13").unwrap().text, "fresh live");
    let _ = session.select("B");
    assert_eq!(session.cache_stats().rooms, 0);

    // Expiring rows outside the cached tail still disable warm storage.
    let mut expiring = new_session(1);
    set_rooms(&mut expiring, vec![room("A", 20), room("B", 10)]);
    let selection = match expiring.select("A") {
        SelectOutcome::Selected(selection) => selection,
        other => panic!("unexpected {other:?}"),
    };
    let mut rows = Vec::new();
    let mut old = message("A", "1", "expiring old");
    old.expiration_timestamp = Some(1_900_000_000);
    rows.push(old);
    for id in 6..=105 {
        rows.push(message("A", &id.to_string(), "fresh"));
    }
    complete_page(
        &mut expiring,
        &selection.effect.unwrap().handle().clone(),
        page(rows, Some("0")),
    );
    let _ = expiring.select("B");
    assert_eq!(expiring.cache_stats().rooms, 0);
    let cold = match expiring.select("A") {
        SelectOutcome::Selected(selection) => selection,
        other => panic!("unexpected {other:?}"),
    };
    assert!(!cold.warm);

    // A per-row expiration disables caching even when room retention is zero.
    let mut row_expiring = new_session(1);
    set_rooms(&mut row_expiring, vec![room("A", 20), room("B", 10)]);
    let selection = match row_expiring.select("A") {
        SelectOutcome::Selected(selection) => selection,
        other => panic!("unexpected {other:?}"),
    };
    let mut expiring_row = message("A", "11", "soon");
    expiring_row.expiration_timestamp = Some(1_900_000_000);
    complete_page(
        &mut row_expiring,
        &selection.effect.unwrap().handle().clone(),
        page(vec![expiring_row], Some("10")),
    );
    let _ = row_expiring.select("B");
    assert_eq!(row_expiring.cache_stats().rooms, 0);
}

#[test]
fn deleted_rows_and_parents_never_retain_withdrawn_text_in_cache() {
    let mut snapshot = room("A", 20);
    let mut deleted_last = parent("A", "9", "withdrawn preview");
    deleted_last.deleted = true;
    deleted_last.timestamp = Some(9);
    deleted_last.actor_type = "users".to_owned();
    deleted_last.system_message = true;
    deleted_last.message_type = "comment".to_owned();
    deleted_last.is_replyable = true;
    deleted_last.reference_id = "8".to_owned();
    deleted_last.reactions_self.push("thumbs".to_owned());
    deleted_last.text_may_be_truncated = true;
    snapshot.last_message = Some(deleted_last);
    snapshot.last_message_preview = "withdrawn preview".to_owned();
    snapshot.last_message_notifies = true;

    let mut session = new_session(1);
    let _ = set_rooms(&mut session, vec![snapshot, room("B", 10)]);
    let mut expected = MessageReference::default();
    expected.id = "9".to_owned();
    expected.deleted = true;
    let stored = session.room("A").unwrap();
    assert_eq!(stored.last_message.as_ref(), Some(&expected));
    assert_eq!(stored.last_message_preview, "");
    assert!(stored.last_message_parameters.is_empty());
    assert!(!stored.last_message_notifies);
    assert!(stored.last_message.as_ref().unwrap().text.is_empty());
    assert!(stored.last_message.as_ref().unwrap().author_id.is_empty());

    // A later missing summary clears the retained identity.
    let _ = set_rooms(&mut session, vec![room("A", 20), room("B", 10)]);
    assert!(session.room("A").unwrap().last_message.is_none());

    let selection = match session.select("A") {
        SelectOutcome::Selected(selection) => selection,
        other => panic!("unexpected {other:?}"),
    };
    let mut deleted_row = tombstone("A", "8");
    deleted_row.text = "withdrawn body".to_owned();
    let mut reply = with_parent(message("A", "9", "reply"), "A", "8", "withdrawn quote");
    reply.parent.as_mut().unwrap().deleted = true;
    reply.parent.as_mut().unwrap().text = "withdrawn quote".to_owned();
    complete_page(
        &mut session,
        &selection.effect.unwrap().handle().clone(),
        page(vec![deleted_row, reply], Some("7")),
    );
    assert_eq!(session.timeline().get("8").unwrap().text, "");
    assert!(session.timeline().get("9").unwrap().parent.is_none());

    let _ = session.select("B");
    assert_eq!(session.cache_stats().rooms, 1);
    let warm = match session.select("A") {
        SelectOutcome::Selected(selection) => selection,
        other => panic!("unexpected {other:?}"),
    };
    assert!(warm.warm);
    assert_eq!(session.timeline().get("8").unwrap().text, "");
    assert!(session.timeline().get("9").unwrap().parent.is_none());
}

#[test]
fn deleted_snapshot_tombstone_retention_fails_closed() {
    let mut session = new_session(1);

    // A mismatched room token never retains the id or outgoing summary.
    let mut mismatched = parent("B", "12", "withdrawn");
    mismatched.deleted = true;
    let mut a = room("A", 20);
    a.last_message = Some(mismatched);
    a.last_message_preview = "withdrawn".to_owned();
    a.last_message_notifies = true;
    let _ = set_rooms(&mut session, vec![a, room("B", 10)]);
    let room_a = session.room("A").unwrap();
    assert!(room_a.last_message.is_none());
    assert_eq!(room_a.last_message_preview, "");
    assert!(!room_a.last_message_notifies);

    // Missing, zero, non-decimal, leading-zero and overflowing ids fail closed.
    for id in ["", "0", "012", "12x", "999999999999999999999999"] {
        let mut a = room("A", 20);
        let mut deleted = parent("A", id, "withdrawn");
        deleted.deleted = true;
        a.last_message = Some(deleted);
        a.last_message_preview = "withdrawn".to_owned();
        let _ = set_rooms(&mut session, vec![a, room("B", 10)]);
        assert!(session.room("A").unwrap().last_message.is_none(), "{id}");
    }

    // A blocked room does not retain a deleted summary id either.
    let mut blocked = room("A", 20);
    blocked.lobby_state = "1".to_owned();
    let mut deleted = parent("A", "12", "withdrawn");
    deleted.deleted = true;
    blocked.last_message = Some(deleted);
    blocked.last_message_preview = "withdrawn".to_owned();
    blocked.last_message_notifies = true;
    let _ = set_rooms(&mut session, vec![blocked, room("B", 10)]);
    let blocked = session.room("A").unwrap();
    assert!(blocked.last_message.is_none());
    assert_eq!(blocked.last_message_preview, "");
    assert!(!blocked.last_message_notifies);
}

#[test]
fn reaction_patch_requires_authoritative_parent_summary() {
    // Loaded row: missing parent summary must not fall back to event counts.
    let mut parent_row = message("A", "10", "parent");
    parent_row.reactions.insert("👍".to_owned(), 2);
    parent_row.reactions_self.push("👍".to_owned());
    let mut session = new_session(1);
    set_rooms(&mut session, vec![room("A", 20)]);
    select_loaded(&mut session, "A", vec![parent_row], Some("9"));
    let poll = start_poll(&mut session);
    let mut no_summary = reaction_event("A", "11", "10", None, &["❤️"]);
    no_summary.reactions.insert("❤️".to_owned(), 9);
    no_summary.reactions_self = vec!["❤️".to_owned()];
    let update = complete_page(&mut session, poll.handle(), page(vec![no_summary], None));
    assert_eq!(session.message("10").unwrap().reactions.get("👍"), Some(&2));
    assert!(!session.message("10").unwrap().reactions.contains_key("❤️"));
    assert_eq!(
        session.message("10").unwrap().reactions_self,
        vec!["👍".to_owned()]
    );
    assert!(update.changed.is_empty());
    assert!(update.rows.is_empty());
    assert_eq!(session.forward_cursor(), "11"); // hidden event still advances

    // An authoritative Some(empty) summary still clears.
    let poll = start_poll(&mut session);
    let update = complete_page(
        &mut session,
        poll.handle(),
        page(vec![reaction_event("A", "12", "10", Some(&[]), &[])], None),
    );
    assert!(session.message("10").unwrap().reactions.is_empty());
    assert_eq!(update.changed, vec!["10".to_owned()]);
    assert_eq!(session.forward_cursor(), "12");

    // Unloaded pending summary is preserved by a later event without summary.
    let mut unloaded = new_session(1);
    set_rooms(&mut unloaded, vec![room("A", 20)]);
    select_loaded(&mut unloaded, "A", Vec::new(), Some("20"));
    let poll = start_poll(&mut unloaded);
    complete_page(
        &mut unloaded,
        poll.handle(),
        page(
            vec![reaction_event("A", "21", "5", Some(&[("👍", 3)]), &["👍"])],
            None,
        ),
    );
    assert_eq!(unloaded.forward_cursor(), "21");
    let poll = start_poll(&mut unloaded);
    let mut no_summary = reaction_event("A", "22", "5", None, &["❤️"]);
    no_summary.reactions.insert("❤️".to_owned(), 9);
    no_summary.reactions_self = vec!["❤️".to_owned()];
    complete_page(&mut unloaded, poll.handle(), page(vec![no_summary], None));
    assert_eq!(unloaded.forward_cursor(), "22");
    let older = start_older(&mut unloaded);
    complete_page(
        &mut unloaded,
        older.handle(),
        page(vec![message("A", "5", "parent")], Some("4")),
    );
    let row = unloaded.message("5").unwrap();
    assert_eq!(row.reactions.get("👍"), Some(&3));
    assert_eq!(row.reactions_self, vec!["👍".to_owned()]);
    assert!(!row.reactions.contains_key("❤️"));
}

#[test]
fn send_ack_normalizes_deleted_parent_and_file_payloads() {
    let mut session = new_session(1);
    set_rooms(&mut session, vec![room("A", 20), room("B", 10)]);
    select_loaded(
        &mut session,
        "A",
        vec![message("A", "11", "one")],
        Some("10"),
    );
    let mut authoring = authoring_on("profile-1", &session, "A");

    // Deleted ACK drops text/truncation, parent, params and reactions.
    let (send, send_id) = queue_text(&mut authoring, &mut session, "deleted ack").expect("send");
    let mut ack = message("A", "14", "withdrawn secret");
    ack.deleted = true;
    ack.text_may_be_truncated = true;
    ack.parent = Some(Box::new(parent("A", "9", "withdrawn quote")));
    let mut parameter = MessageParameter::default();
    parameter.name = "file".to_owned();
    parameter.parameter_type = "file".to_owned();
    parameter.id = "99".to_owned();
    parameter.label = "report.pdf".to_owned();
    ack.message_parameters.push(parameter);
    let update = finish_send(&mut session, send.handle(), ack);
    assert_eq!(settle_succeeded(&mut authoring, &update), vec![send_id]);
    let row = session.timeline().get("14").unwrap();
    assert!(row.deleted);
    assert_eq!(row.text, "");
    assert_eq!(row.text.capacity(), 0);
    assert!(!row.text_may_be_truncated);
    assert!(row.parent.is_none());
    assert!(row.message_parameters.is_empty());
    assert!(row.poll.is_none());
    assert!(row.reactions.is_empty());
    assert!(row.reactions_self.is_empty());

    // Parent marked deleted on a live ACK removes the quote without marking
    // the parent id as withdrawn.
    let (send, send_id) = queue_text(&mut authoring, &mut session, "quote ack").expect("send");
    let mut ack = message("A", "15", "reply body");
    let mut deleted_parent = parent("A", "10", "withdrawn parent quote");
    deleted_parent.deleted = true;
    ack.parent = Some(Box::new(deleted_parent));
    let update = finish_send(&mut session, send.handle(), ack);
    assert_eq!(settle_succeeded(&mut authoring, &update), vec![send_id]);
    assert!(update.withdrawn.is_empty());
    let row = session.timeline().get("15").unwrap();
    assert_eq!(row.text, "reply body");
    assert!(row.parent.is_none());

    // Raw {file} placeholder is projected like other incoming rows.
    let (send, send_id) = queue_text(&mut authoring, &mut session, "file ack").expect("send");
    let mut ack = message("A", "16", "{file}");
    let mut file = MessageParameter::default();
    file.name = "file".to_owned();
    file.parameter_type = "file".to_owned();
    file.id = "7".to_owned();
    file.label = "report.pdf".to_owned();
    file.mimetype = "application/pdf".to_owned();
    ack.message_parameters.push(file);
    let update = finish_send(&mut session, send.handle(), ack);
    assert_eq!(settle_succeeded(&mut authoring, &update), vec![send_id]);
    let row = session.timeline().get("16").unwrap();
    assert_eq!(row.text, "");
    assert_eq!(row.text.capacity(), 0);
    assert_eq!(
        session.room("A").unwrap().last_message_preview,
        "Shared a file"
    );

    // Warm revisit preserves normalized tombstones/quotes/file rows.
    let _ = session.select("B");
    let warm = match session.select("A") {
        SelectOutcome::Selected(selection) => selection,
        other => panic!("unexpected {other:?}"),
    };
    assert!(warm.warm);
    let deleted = session.timeline().get("14").unwrap();
    assert!(deleted.deleted);
    assert_eq!(deleted.text, "");
    assert!(deleted.parent.is_none());
    assert!(session.timeline().get("15").unwrap().parent.is_none());
    assert_eq!(session.timeline().get("16").unwrap().text, "");
}

#[test]
fn warm_revalidation_is_idempotent_for_tombstones_edits_reactions_and_quotes() {
    let history_page = || {
        page(
            vec![
                {
                    let mut row = tombstone("A", "8");
                    row.text = "withdrawn secret".to_owned();
                    row
                },
                message("A", "10", "old"),
                edit_event("A", "11", "10", "edited", 900),
                reaction_event("A", "12", "10", Some(&[("👍", 2)]), &["👍"]),
                with_parent(message("A", "13", "reply"), "A", "10", "old quote"),
            ],
            Some("7"),
        )
    };
    let verify_rows = |session: &Session| {
        assert_eq!(row_ids(session), vec!["8", "10", "13"]);
        let tombstone = session.timeline().get("8").unwrap();
        assert!(tombstone.deleted);
        assert_eq!(tombstone.text, "");
        let row10 = session.timeline().get("10").unwrap();
        assert_eq!(row10.text, "edited");
        assert_eq!(row10.reactions.get("👍"), Some(&2));
        assert_eq!(row10.reactions_self, vec!["👍".to_owned()]);
        assert_eq!(
            session.message("13").unwrap().parent.as_ref().unwrap().text,
            "edited"
        );
        assert!(!format!("{:?}", session.timeline()).contains("withdrawn secret"));
    };

    let mut session = new_session(1);
    set_rooms(&mut session, vec![room("A", 20), room("B", 10)]);
    let selected = match session.select("A") {
        SelectOutcome::Selected(selection) => selection,
        other => panic!("unexpected {other:?}"),
    };
    complete_page(
        &mut session,
        selected.effect.unwrap().handle(),
        history_page(),
    );
    verify_rows(&session);
    assert_eq!(session.room("A").unwrap().last_message_preview, "reply");

    for iteration in 0..200 {
        let _ = session.select("B");
        let warm = match session.select("A") {
            SelectOutcome::Selected(selection) => selection,
            other => panic!("unexpected {other:?}"),
        };
        assert!(warm.warm);
        verify_rows(&session);
        let update = complete_page(&mut session, warm.effect.unwrap().handle(), history_page());
        assert!(
            update.rows.is_empty(),
            "iteration {iteration}: {:?}",
            update.rows
        );
        assert!(!update.rows.reset);
        assert!(
            update.changed.is_empty(),
            "iteration {iteration}: {:?}",
            update.changed
        );
        assert!(
            update.withdrawn.is_empty(),
            "iteration {iteration}: {:?}",
            update.withdrawn
        );
        assert!(
            update.rooms.is_empty(),
            "iteration {iteration}: {:?}",
            update.rooms
        );
        verify_rows(&session);
    }

    // A real subsequent change still produces an update, not a reset.
    let _ = session.select("B");
    let warm = match session.select("A") {
        SelectOutcome::Selected(selection) => selection,
        other => panic!("unexpected {other:?}"),
    };
    let update = complete_page(
        &mut session,
        warm.effect.unwrap().handle(),
        page(
            vec![
                tombstone("A", "8"),
                message("A", "10", "old"),
                edit_event("A", "11", "10", "edited again", 1000),
                reaction_event("A", "12", "10", Some(&[("👍", 3)]), &["👍"]),
                with_parent(message("A", "13", "reply"), "A", "10", "old quote"),
                message("A", "14", "new tail"),
            ],
            Some("7"),
        ),
    );
    assert!(!update.rows.reset);
    assert!(!update.rows.is_empty());
    assert!(update.changed.contains(&"10".to_owned()));
    assert!(update.changed.contains(&"13".to_owned()));
    assert_eq!(session.message("10").unwrap().text, "edited again");
    assert_eq!(session.message("10").unwrap().reactions.get("👍"), Some(&3));
    assert_eq!(
        session.message("13").unwrap().parent.as_ref().unwrap().text,
        "edited again"
    );
    assert_eq!(session.message("14").unwrap().text, "new tail");
    assert!(session.timeline().get("8").unwrap().deleted);
    assert_eq!(session.timeline().get("8").unwrap().text, "");
}

#[test]
fn repeated_tombstone_delete_events_are_silent_after_first_withdrawal() {
    let paired_page = || {
        page(
            vec![
                {
                    let mut row = tombstone("A", "8");
                    row.text = "withdrawn secret".to_owned();
                    row
                },
                delete_event("A", "9", "8"),
                message("A", "10", "live"),
            ],
            Some("7"),
        )
    };
    let mut session = new_session(1);
    set_rooms(&mut session, vec![room("A", 20), room("B", 10)]);
    let selected = match session.select("A") {
        SelectOutcome::Selected(selection) => selection,
        other => panic!("unexpected {other:?}"),
    };
    let first = complete_page(
        &mut session,
        selected.effect.unwrap().handle(),
        paired_page(),
    );
    assert_eq!(first.withdrawn, vec!["8".to_owned()]);
    assert!(first.changed.is_empty());
    assert_eq!(row_ids(&session), vec!["10"]);
    assert!(session.timeline().get("8").is_none());

    for iteration in 0..50 {
        let _ = session.select("B");
        let warm = match session.select("A") {
            SelectOutcome::Selected(selection) => selection,
            other => panic!("unexpected {other:?}"),
        };
        assert!(warm.warm);
        assert_eq!(row_ids(&session), vec!["10"]);
        assert!(session.timeline().get("8").is_none());
        let update = complete_page(&mut session, warm.effect.unwrap().handle(), paired_page());
        assert!(
            update.rows.is_empty(),
            "iteration {iteration}: {:?}",
            update.rows
        );
        assert!(!update.rows.reset);
        assert!(
            update.changed.is_empty(),
            "iteration {iteration}: {:?}",
            update.changed
        );
        assert!(
            update.withdrawn.is_empty(),
            "iteration {iteration}: {:?}",
            update.withdrawn
        );
        assert!(
            update.rooms.is_empty(),
            "iteration {iteration}: {:?}",
            update.rooms
        );
        assert_eq!(row_ids(&session), vec!["10"]);
        assert!(session.timeline().get("8").is_none());
    }

    // A genuine later deletion is still reported.
    let refresh = session.request_history().expect("refresh effect");
    let update = complete_page(
        &mut session,
        refresh.handle(),
        page(
            vec![
                message("A", "10", "live"),
                delete_event("A", "11", "10"),
                message("A", "12", "newer"),
            ],
            Some("7"),
        ),
    );
    assert!(!update.rows.is_empty());
    assert_eq!(update.withdrawn, vec!["10".to_owned()]);
    assert!(session.timeline().get("10").is_none());
    assert_eq!(row_ids(&session), vec!["12"]);

    // Delete event after an already marked tombstone: removed delta suffices,
    // no duplicate withdrawal, and a repeat is silent.
    let mut marked = new_session(1);
    set_rooms(&mut marked, vec![room("A", 20)]);
    let selected = match marked.select("A") {
        SelectOutcome::Selected(selection) => selection,
        other => panic!("unexpected {other:?}"),
    };
    complete_page(
        &mut marked,
        selected.effect.unwrap().handle(),
        page(
            vec![tombstone("A", "8"), message("A", "10", "live")],
            Some("7"),
        ),
    );
    assert_eq!(row_ids(&marked), vec!["8", "10"]);
    let poll = start_poll(&mut marked);
    let update = complete_page(
        &mut marked,
        poll.handle(),
        page(vec![delete_event("A", "9", "8")], None),
    );
    assert!(!update.rows.is_empty());
    assert!(!update.rows.reset);
    assert!(update.withdrawn.is_empty());
    assert_eq!(row_ids(&marked), vec!["10"]);
    let poll = start_poll(&mut marked);
    let update = complete_page(
        &mut marked,
        poll.handle(),
        page(vec![delete_event("A", "11", "8")], None),
    );
    assert!(update.rows.is_empty());
    assert!(update.withdrawn.is_empty());
}

#[test]
fn file_placeholders_project_shared_a_file_summary_and_quotes() {
    let mut file_param = MessageParameter::default();
    file_param.name = "file".to_owned();
    file_param.parameter_type = "file".to_owned();
    file_param.id = "44".to_owned();
    file_param.label = "report.pdf".to_owned();
    let mut file_message = message("A", "14", "{file}");
    file_message.message_parameters.push(file_param);

    let mut snapshot = room("A", 12);
    snapshot.last_message = Some(parent("A", "12", ""));
    snapshot.last_message.as_mut().unwrap().system_message = true;
    snapshot.last_message.as_mut().unwrap().system_message_type = "file_shared".to_owned();
    snapshot.last_message.as_mut().unwrap().text = "{file}".to_owned();
    snapshot.last_message_preview = "{file}".to_owned();

    let mut session = new_session(1);
    set_rooms(&mut session, vec![snapshot]);
    assert_eq!(
        session.room("A").unwrap().last_message_preview,
        "Shared a file"
    );
    assert_eq!(
        session
            .room("A")
            .unwrap()
            .last_message
            .as_ref()
            .unwrap()
            .text,
        "Shared a file"
    );

    let selection = match session.select("A") {
        SelectOutcome::Selected(selection) => selection,
        other => panic!("unexpected {other:?}"),
    };
    complete_page(
        &mut session,
        &selection.effect.unwrap().handle().clone(),
        page(
            vec![file_message, {
                let mut reply = with_parent(message("A", "13", "reply"), "A", "14", "{file}");
                reply.parent.as_mut().unwrap().system_message_type = "file_shared".to_owned();
                reply
            }],
            Some("10"),
        ),
    );
    assert_eq!(
        session.room("A").unwrap().last_message_preview,
        "Shared a file"
    );
    assert_eq!(session.message("14").unwrap().text, "");
    assert_eq!(
        session.message("13").unwrap().parent.as_ref().unwrap().text,
        "Shared a file"
    );

    let mut album = message("A", "15", "{file}\n{photo}");
    album.last_edited_timestamp = Some(42);
    let mut file = session.message("14").unwrap().message_parameters[0].clone();
    album.message_parameters.push(file.clone());
    file.name = "photo".into();
    file.id = "45".into();
    album.message_parameters.push(file);
    let mut captioned = with_parent(
        message("A", "16", "Our trip {unknown}"),
        "A",
        "15",
        "{file} {photo}",
    );
    captioned
        .message_parameters
        .clone_from(&album.message_parameters);
    captioned.parent.as_mut().unwrap().file_only_count = 2;
    let poll = start_poll(&mut session);
    complete_page(&mut session, poll.handle(), page(vec![album], None));
    assert_eq!(session.message("15").unwrap().text, "");
    assert_eq!(
        session.room("A").unwrap().last_message_preview,
        "Shared files"
    );
    let poll = start_poll(&mut session);
    complete_page(&mut session, poll.handle(), page(vec![captioned], None));
    assert_eq!(session.message("16").unwrap().text, "Our trip {unknown}");
    assert_eq!(
        session.message("16").unwrap().parent.as_ref().unwrap().text,
        "Shared files"
    );
    // Removing a caption also updates replies to an unloaded album.
    let mut edits = vec![with_parent(
        message("A", "17", "Nice!"),
        "A",
        "9",
        "Old caption",
    )];
    for (event, target) in [("18", "16"), ("19", "9")] {
        let mut edit = edit_event("A", event, target, "", 51);
        edit.parent.as_mut().unwrap().file_only_count = 2;
        edits.push(edit);
    }
    let poll = start_poll(&mut session);
    complete_page(&mut session, poll.handle(), page(edits, None));
    assert_eq!(session.message("16").unwrap().text, "");
    assert_eq!(
        session.message("17").unwrap().parent.as_ref().unwrap().text,
        "Shared files"
    );
}

#[test]
fn close_invalidate_and_account_replacement_purge() {
    let mut session = new_session(1);
    set_rooms(&mut session, vec![room("A", 20), room("B", 10)]);
    select_loaded(
        &mut session,
        "A",
        vec![message("A", "11", "one")],
        Some("10"),
    );
    let mut authoring = authoring_on("profile-1", &session, "A");
    let (send, _send_id) = queue_text(&mut authoring, &mut session, "pending").expect("send");
    let handle = send.effect.handle().clone();
    let _ = session.select("B");
    let update = session.invalidate();
    assert!(update.rooms.reset);
    assert!(update.rows.reset);
    assert!(update.settled_sends.is_empty());
    assert!(update.lost_rooms.is_empty());
    assert!(session.is_closed());
    assert_eq!(session.cache_stats().rooms, 0);
    assert_eq!(session.begin_rooms_refresh(), None);
    assert_eq!(session.select("A"), SelectOutcome::Unavailable);
    assert_eq!(
        session.finish_send(&handle, err::<Message>(network_failure())),
        Completion::Stale
    );
    authoring.sign_out();
    assert_eq!(authoring.draft(), &Draft::default());

    let mut closed = new_session(1);
    set_rooms(&mut closed, vec![room("A", 20)]);
    select_loaded(
        &mut closed,
        "A",
        vec![message("A", "11", "one")],
        Some("10"),
    );
    let mut authoring = authoring_on("profile-1", &closed, "A");
    let (send, _) = queue_text(&mut authoring, &mut closed, "no recover").expect("send");
    closed.close();
    assert!(closed.is_closed());
    assert_eq!(
        closed.finish_send(send.effect.handle(), err::<Message>(network_failure())),
        Completion::Stale
    );
    assert_eq!(closed.begin_rooms_refresh(), None);
    assert_eq!(closed.select("A"), SelectOutcome::Unavailable);
    assert_eq!(closed.cache_stats().rooms, 0);

    // New generation/Session has no warm content for the same token.
    let mut replacement = new_session(2);
    set_rooms(&mut replacement, vec![room("A", 20)]);
    let selection = match replacement.select("A") {
        SelectOutcome::Selected(selection) => selection,
        other => panic!("unexpected {other:?}"),
    };
    assert!(!selection.warm);
    assert!(replacement.timeline().is_empty());
}

#[test]
fn debug_output_redacts_identifiers_tokens_and_message_text() {
    let mut session = new_session(1);
    let mut secret_room = room("secret-room", 20);
    secret_room.display_name = "Secret Room".to_owned();
    set_rooms(&mut session, vec![secret_room]);
    select_loaded(
        &mut session,
        "secret-room",
        vec![message("secret-room", "11", "secret-message")],
        Some("10"),
    );
    let mut authoring = authoring_on("profile-1", &session, "secret-room");
    let (send, _) = queue_text(&mut authoring, &mut session, "secret text").expect("send");
    let update = finish_send(
        &mut session,
        send.effect.handle(),
        message("secret-room", "12", "secret reply"),
    );
    let debug = format!(
        "{:?} {:?} {:?} {:?} {:?}",
        session, send.effect, update, update.rows, update.rooms
    );
    for secret in [
        "secret-room",
        "secret-message",
        "secret-profile",
        "profile-1",
        "secret text",
        "alice",
    ] {
        assert!(!debug.contains(secret), "leaked {secret}: {debug}");
    }
    assert!(!format!("{:?}", session.account()).contains("profile-1"));
    assert!(!format!("{:?}", session.rooms()).contains("secret-room"));
    assert!(!format!("{:?}", session.timeline()).contains("11"));
    let list = ListChange::Insert {
        at: 0,
        ids: vec!["secret-id".to_owned()],
    };
    assert!(!format!("{list:?}").contains("secret-id"));
}

fn applied(completion: Completion) -> Update {
    match completion {
        Completion::Applied(update) => update,
        Completion::Stale => panic!("current request was stale"),
    }
}

fn assert_stale(completion: Completion) {
    assert_eq!(completion, Completion::Stale);
}

fn assert_recovered(authoring: &mut Authoring, update: &Update) {
    let recovered = settle_failed(authoring, update);
    assert_eq!(recovered, vec![Ok(RecoveryTarget::Active)]);
}

fn failed_send(id: SendId) -> SendSettlement {
    SendSettlement {
        id,
        outcome: SendOutcome::Failed,
    }
}

fn select_room(session: &mut Session, token: &str) -> Selection {
    match session.select(token) {
        SelectOutcome::Selected(selection) => selection,
        other => panic!("unexpected {other:?}"),
    }
}

fn session_with(features: &[&str], rooms: Vec<Conversation>) -> Session {
    let mut session = new_session_with_features(1, features);
    let _ = set_rooms(&mut session, rooms);
    session
}

fn a_messages() -> Vec<Message> {
    vec![message("A", "11", "one"), message("A", "12", "two")]
}

fn a_page() -> MessagePage {
    page(a_messages(), Some("10"))
}

fn load_a(session: &mut Session) {
    let _ = select_loaded(session, "A", a_messages(), Some("10"));
}

fn loaded_ab() -> Session {
    let mut a = room("A", 20);
    a.last_common_read_message_id = "8".to_owned();
    let mut session = session_with(&["chat-read-status"], vec![a, room("B", 10)]);
    load_a(&mut session);
    session
}

fn select_one(session: &mut Session, token: &str, id: &str, text: &str) {
    let _ = select_loaded(session, token, vec![message(token, id, text)], Some("10"));
}

fn load_b(session: &mut Session) -> Selection {
    select_loaded(session, "B", vec![message("B", "20", "bee")], Some("19"))
}

fn single_a(features: &[&str]) -> Session {
    let mut session = session_with(features, vec![room("A", 20)]);
    select_one(&mut session, "A", "11", "one");
    session
}

fn assert_scrubbed(session: &Session, token: &str) {
    assert!(!session.accessible(token));
    let room = session.room(token).expect("revoked room stays listed");
    assert!(room.last_message_preview.is_empty() && room.last_message.is_none());
    assert_eq!(room.last_common_read_message_id, "");
}

fn assert_revoked(session: &Session, update: &Update, failure: Failure, token: &str, active: bool) {
    assert_eq!(update.error, Some(failure));
    assert_eq!(update.lost_rooms, vec![token.to_owned()]);
    assert!(update.effects.is_empty());
    assert_scrubbed(session, token);
    if active {
        assert!(update.rows.reset && session.active_room().is_none());
        assert!(session.selection().is_none() && !session.fresh_loaded());
        assert!(session.timeline().is_empty());
        assert_eq!((session.forward_cursor(), session.older_cursor()), ("", ""));
        assert!(!session.can_send() && !session.writable());
        assert_eq!(session.last_common_read_message_id(), "");
    } else {
        assert!(!update.rows.reset && update.rows.is_empty());
    }
}

fn cold_reopen(session: &mut Session, token: &str) -> RequestHandle {
    let selected = select_room(session, token);
    assert!(!selected.warm && selected.rows.reset);
    assert!(session.timeline().is_empty() && !session.fresh_loaded());
    assert!(!session.accessible(token) && !session.can_send());
    assert!(session.request_poll().is_none() && session.request_older().is_none());
    let effect = selected.effect.expect("cold revalidation history");
    let Effect::History { request, .. } = &effect else {
        panic!("expected history effect, got {effect:?}");
    };
    assert_eq!(request.last_known_message_id, None);
    assert_eq!(request.last_common_read_message_id, None);
    effect.handle().clone()
}

fn assert_cache(session: &Session, rooms: usize, rows: usize) {
    assert_eq!(session.cache_stats().rooms, rooms);
    assert_eq!(session.cache_stats().rows, rows);
}

fn assert_ready_a(session: &Session, ids: &[&str], preview: &str) {
    assert!(session.accessible("A") && session.fresh_loaded());
    assert!(session.can_send() && session.writable());
    assert_eq!(row_ids(session), ids.to_vec());
    assert_eq!(session.room("A").unwrap().last_message_preview, preview);
}

#[test]
fn read_access_loss_412_revokes_warm_poll_and_older_but_not_transient_failures() {
    let mut session = loaded_ab();
    assert_eq!(session.room("A").unwrap().last_common_read_message_id, "8");
    let _ = load_b(&mut session);
    let warm = select_room(&mut session, "A");
    assert!(warm.warm);
    assert_eq!(row_ids(&session), vec!["11", "12"]);
    let refresh = warm.effect.expect("warm revalidation history");
    let denied = access_failure(412);
    let update = applied(session.finish_page(refresh.handle(), err::<MessagePage>(denied.clone())));
    assert_revoked(&session, &update, denied, "A", true);
    assert!(update.settled_sends.is_empty() && visible(&session).contains(&"A".to_owned()));
    assert_cache(&session, 1, 1);
    let late = page(vec![message("A", "11", "late")], Some("10"));
    assert_stale(session.finish_page(refresh.handle(), ok(late)));
    assert!(session.timeline().is_empty());

    // B stays cached across A's denial; its warm body survives selection.
    let warm_b = select_room(&mut session, "B");
    assert!(warm_b.warm);
    assert_eq!(row_ids(&session), vec!["20"]);
    assert_eq!(session.message("20").unwrap().text, "bee");

    let cold = cold_reopen(&mut session, "A");
    complete_page(&mut session, &cold, a_page());
    assert_ready_a(&session, &["11", "12"], "two");
    for failure in [network_failure(), access_failure(429)] {
        let poll = start_poll(&mut session);
        let update =
            applied(session.finish_page(poll.handle(), err::<MessagePage>(failure.clone())));
        assert_eq!(update.error, Some(failure));
        assert!(update.lost_rooms.is_empty() && !update.rows.reset && update.effects.is_empty());
        assert_ready_a(&session, &["11", "12"], "two");
    }
    assert_eq!(session.cache_stats().rooms, 1);
    let poll = start_poll(&mut session);
    let denied = access_failure(412);
    let update = applied(session.finish_page(poll.handle(), err::<MessagePage>(denied.clone())));
    assert_revoked(&session, &update, denied, "A", true);
    assert_cache(&session, 1, 1);
    let cold = cold_reopen(&mut session, "A");
    complete_page(&mut session, &cold, a_page());
    let older = start_older(&mut session);
    let denied = access_failure(412);
    let update = applied(session.finish_page(older.handle(), err::<MessagePage>(denied.clone())));
    assert_revoked(&session, &update, denied, "A", true);
    assert_cache(&session, 1, 1);
    let late = page(vec![message("A", "9", "late")], Some("8"));
    assert_stale(session.finish_page(older.handle(), ok(late)));
    assert!(session.timeline().is_empty());
}

#[test]
fn send_access_loss_404_and_412_revokes_own_room_current_and_inactive_once() {
    let mut session = loaded_ab();
    let older = start_older(&mut session);
    let poll = start_poll(&mut session);
    let mut authoring = authoring_on("profile-1", &session, "A");
    let (send, send_id) = queue_text(&mut authoring, &mut session, "pending A").expect("send");
    let denied = access_failure(412);
    let update = applied(session.finish_send(send.handle(), err::<Message>(denied.clone())));
    assert_revoked(&session, &update, denied.clone(), "A", true);
    assert!(!update.rooms.is_empty());
    assert_eq!(update.settled_sends, vec![failed_send(send_id)]);
    assert_stale(session.finish_send(send.handle(), err::<Message>(denied)));
    assert_stale(session.finish_send(send.handle(), ok(message("A", "13", "late ack"))));
    let late = page(vec![message("A", "9", "late old")], Some("8"));
    assert_stale(session.finish_page(older.handle(), ok(late)));
    let late = page(vec![message("A", "13", "late poll")], None);
    assert_stale(session.finish_page(poll.handle(), ok(late)));
    assert!(session.timeline().is_empty());
    assert!(matches!(
        authoring.recover_failed_send(send_id, &update.lost_rooms),
        Ok(RecoveryTarget::Recovery(_))
    ));
    assert!(authoring.draft().text.is_empty());
    assert_eq!(authoring.send_failed(send_id), Err(RecoveryError::Stale));

    // Inactive pending send revokes its room, drops its cached body and leaves
    // the unrelated active selection and pending send intact.
    let mut session = loaded_ab();
    let mut authoring_a = authoring_on("profile-1", &session, "A");
    let (send_a, send_a_id) = queue_text(&mut authoring_a, &mut session, "A").expect("send");
    let b_selection = load_b(&mut session).selection;
    assert_cache(&session, 1, 2);
    authoring_a.switch_room(Some("B"));
    authoring_a.set_writable(true);
    let (send_b, send_b_id) = queue_text(&mut authoring_a, &mut session, "B").expect("send");
    let denied = ocs_failure(404);
    let update = applied(session.finish_send(send_a.handle(), err::<Message>(denied.clone())));
    assert_revoked(&session, &update, denied, "A", false);
    assert_eq!(update.settled_sends, vec![failed_send(send_a_id)]);
    assert!(matches!(
        authoring_a.recover_failed_send(send_a_id, &update.lost_rooms),
        Ok(RecoveryTarget::Recovery(_))
    ));
    assert_eq!(session.active_room(), Some("B"));
    assert_eq!(session.selection(), Some(b_selection));
    assert!(session.accessible("B") && session.fresh_loaded() && session.can_send());
    assert_eq!(row_ids(&session), vec!["20"]);
    assert_eq!(session.room("B").unwrap().last_message_preview, "bee");
    assert_cache(&session, 0, 0);
    assert_stale(session.finish_send(send_a.handle(), ok(message("A", "13", "late"))));
    let b_msg = message("B", "21", "B");
    let b_ack = finish_send(&mut session, send_b.handle(), b_msg);
    assert_eq!(b_ack.ack, Some(AckOutcome::Applied));
    assert_eq!(settle_succeeded(&mut authoring_a, &b_ack), vec![send_b_id]);
    assert_eq!(row_ids(&session), vec!["20", "21"]);
    let cold = cold_reopen(&mut session, "A");
    let fresh = page(vec![message("A", "21", "fresh A")], Some("20"));
    complete_page(&mut session, &cold, fresh);
    assert_ready_a(&session, &["21"], "fresh A");
}

#[test]
fn abandoned_or_revoked_send_is_not_settled_twice_by_late_failures() {
    let mut session = single_a(&[]);
    let mut authoring = authoring_on("profile-1", &session, "A");
    let (send, send_id) = queue_text(&mut authoring, &mut session, "cancel").expect("send");
    let update = applied(session.abandon_send(send.handle()));
    assert_eq!(update.settled_sends, vec![failed_send(send_id)]);
    assert_eq!(authoring.send_failed(send_id), Ok(RecoveryTarget::Active));
    assert_eq!(authoring.draft().text, "cancel");
    assert_eq!(authoring.send_failed(send_id), Err(RecoveryError::Stale));
    assert_stale(session.finish_send(send.handle(), err::<Message>(access_failure(404))));
    assert_stale(session.finish_send(send.handle(), err::<Message>(ocs_failure(412))));
    assert!(session.accessible("A") && session.fresh_loaded());
    assert_eq!(row_ids(&session), vec!["11"]);
    assert_eq!(session.room("A").unwrap().last_message_preview, "one");

    let (send, send_id) = queue_text(&mut authoring, &mut session, "revoked").expect("send");
    let poll = start_poll(&mut session);
    let update = applied(session.finish_page(poll.handle(), err::<MessagePage>(ocs_failure(412))));
    assert_revoked(&session, &update, ocs_failure(412), "A", true);
    assert_eq!(update.settled_sends, vec![failed_send(send_id)]);
    assert_stale(session.finish_send(send.handle(), err::<Message>(access_failure(412))));
    assert_stale(session.finish_send(send.handle(), ok(message("A", "12", "late"))));
    assert!(session.timeline().is_empty());
}

#[test]
fn stale_selection_and_generation_handles_are_inert_for_access_loss() {
    let mut session = session_with(&[], vec![room("A", 20), room("B", 10)]);
    select_one(&mut session, "A", "11", "one");
    let stale = start_poll(&mut session);
    let _ = load_b(&mut session);
    let denied = access_failure(412);
    assert_stale(session.finish_page(stale.handle(), err::<MessagePage>(denied.clone())));
    assert_eq!(session.active_room(), Some("B"));
    assert_eq!(row_ids(&session), vec!["20"]);
    assert!(session.accessible("A") && session.accessible("B"));
    assert_eq!(session.room("A").unwrap().last_message_preview, "one");

    let old = session.request_history().expect("B background history");
    assert!(matches!(old, Effect::History { .. }));
    let selected = select_room(&mut session, "A");
    assert!(selected.warm);
    let current = selected.effect.expect("current A history");
    assert_stale(session.finish_page(old.handle(), err::<MessagePage>(denied.clone())));
    assert_eq!(session.active_room(), Some("A"));
    assert!(session.accessible("A"));
    assert_eq!(row_ids(&session), vec!["11"]);
    complete_page(&mut session, current.handle(), not_modified(Some("10")));
    assert!(session.fresh_loaded());

    let poll = start_poll(&mut session);
    let mut foreign = poll.handle().clone();
    foreign.generation = 2;
    assert_stale(session.finish_page(&foreign, err::<MessagePage>(denied.clone())));
    assert!(session.accessible("A") && session.fresh_loaded());
    assert_eq!(row_ids(&session), vec!["11"]);

    let mut next = new_session(2);
    set_rooms(&mut next, vec![room("A", 20)]);
    select_one(&mut next, "A", "11", "new");
    assert_stale(next.finish_page(poll.handle(), err::<MessagePage>(denied)));
    assert!(next.accessible("A") && next.fresh_loaded());

    let mut authoring = authoring_on("profile-1", &session, "A");
    let (send, send_id) = queue_text(&mut authoring, &mut session, "pending").expect("send");
    let mut unmatched = send.effect.handle().clone();
    unmatched.request = RequestId(unmatched.request.0 + 1000);
    assert_stale(session.finish_send(&unmatched, err::<Message>(access_failure(412))));
    assert!(session.accessible("A"));
    assert_eq!(row_ids(&session), vec!["11"]);
    let ack = finish_send(&mut session, send.handle(), message("A", "12", "pending"));
    assert_eq!(ack.ack, Some(AckOutcome::Applied));
    assert_eq!(settle_succeeded(&mut authoring, &ack), vec![send_id]);
}

#[test]
fn send_403_http_ocs_and_category_keep_history_and_fail_once_without_fake_success() {
    for failure in [
        access_failure(403),
        ocs_failure(403),
        Failure::Category(ErrorCategory::AuthorizationFailed),
        api_failure(Some(403), None, ErrorCategory::AuthorizationFailed),
    ] {
        let mut a = room("A", 20);
        a.last_common_read_message_id = "8".to_owned();
        let mut session = session_with(&["chat-read-status"], vec![a]);
        load_a(&mut session);
        let mut authoring = authoring_on("profile-1", &session, "A");
        let (send, send_id) = queue_text(&mut authoring, &mut session, "keep").expect("send");
        let update = applied(session.finish_send(send.handle(), err::<Message>(failure.clone())));
        assert_eq!(update.error, Some(failure));
        assert!(update.lost_rooms.is_empty() && update.effects.is_empty() && update.ack.is_none());
        assert!(update.rows.is_empty() && !update.rows.reset && update.rooms.is_empty());
        assert_eq!(update.settled_sends, vec![failed_send(send_id)]);
        assert_eq!(session.active_room(), Some("A"));
        assert_ready_a(&session, &["11", "12"], "two");
        assert_eq!(session.room("A").unwrap().last_common_read_message_id, "8");
        assert!(session.message("13").is_none() && session.forward_cursor() == "12");
        assert_recovered(&mut authoring, &update);
        assert_eq!(authoring.draft().text, "keep");
        assert_eq!(authoring.send_failed(send_id), Err(RecoveryError::Stale));
        assert_stale(session.finish_send(send.handle(), ok(message("A", "13", "late"))));
        assert!(session.message("13").is_none());
    }
}

#[test]
fn ocs_status_equivalents_and_auth_first_401_handle_reads_and_sends() {
    for failure in [ocs_failure(403), ocs_failure(404), ocs_failure(412)] {
        let mut session = single_a(&[]);
        let poll = start_poll(&mut session);
        let update =
            applied(session.finish_page(poll.handle(), err::<MessagePage>(failure.clone())));
        assert_revoked(&session, &update, failure, "A", true);
        assert!(update.settled_sends.is_empty());
    }
    for failure in [
        access_failure(404),
        access_failure(412),
        ocs_failure(404),
        ocs_failure(412),
    ] {
        let mut session = single_a(&[]);
        let mut authoring = authoring_on("profile-1", &session, "A");
        let (send, send_id) = queue_text(&mut authoring, &mut session, "send").expect("send");
        let update = applied(session.finish_send(send.handle(), err::<Message>(failure.clone())));
        assert_revoked(&session, &update, failure, "A", true);
        assert_eq!(update.settled_sends, vec![failed_send(send_id)]);
        assert_recovered(&mut authoring, &update);
    }
    let mut session = single_a(&[]);
    let poll = start_poll(&mut session);
    let auth_first = api_failure(Some(412), Some(401), ErrorCategory::ProtocolError);
    let update =
        applied(session.finish_page(poll.handle(), err::<MessagePage>(auth_first.clone())));
    assert!(update.account_rejected && update.lost_rooms.is_empty());
    assert_eq!(update.error, Some(auth_first));
    assert!(update.rooms.reset && update.rows.reset);
    assert!(session.is_closed() && session.is_rejected());
}

#[test]
fn retained_text_is_bound_to_the_room_and_attendee_across_logins() {
    let a = room("A", 10);
    let mut session = session_with(&[], vec![a.clone()]);
    let mut author = Authoring::default();
    author.sign_in("account");
    session.select_with_draft("A", &mut author).unwrap();
    author.set_text("private");
    author.detach();
    author.sign_in("account");
    let mut session = session_with(&[], vec![a.clone()]);
    session.select_with_draft("A", &mut author).unwrap();
    assert_eq!(author.draft().text, "private");
    author.evacuate_room("account", "A", crate::composer::RecoveryKind::Draft);
    let id = author.recoveries("account")[0].id;

    let mut replacement = a.clone();
    replacement.attendee_id = "next".into();
    let mut session = session_with(&[], vec![replacement]);
    session.select_with_draft("A", &mut author).unwrap();
    assert_eq!(
        author.restore_recovery("account", id, "A"),
        Err(RecoveryError::Stale)
    );
    assert_eq!(author.recovery_text("account", id), Some("private"));
    assert!(author.draft().text.is_empty());
    author.set_text("second");
    author.detach();
    author.sign_in("account");
    let mut session = session_with(&[], vec![a]);
    assert!(author.inaccessible_drafts(&session).eq(["A"]));
    author.evacuate_room("account", "A", crate::composer::RecoveryKind::Draft);
    session.select_with_draft("A", &mut author).unwrap();
    assert!(author.draft().text.is_empty());
    assert_eq!(author.recovery_count("account"), 2);
    assert_eq!(
        author.restore_recovery("account", id, "A"),
        Ok(RecoveryTarget::Active)
    );
}

#[test]
fn same_token_replacement_cannot_commit_a_switch_that_loses_an_oversized_draft() {
    let mut a = room("A", 10);
    let mut session = session_with(&[], vec![a.clone()]);
    let mut author = Authoring::default();
    author.sign_in("account");
    session.select_with_draft("A", &mut author).unwrap();
    author.set_text("x".repeat(crate::composer::DRAFT_BUDGET));
    a.id = "replacement".into();
    set_rooms(&mut session, vec![a]);
    assert!(session.select_with_draft("A", &mut author).is_none());
    assert!(session.selection().is_none());
    assert_eq!(author.draft().text.len(), crate::composer::DRAFT_BUDGET);
}

#[test]
fn replacing_a_room_or_its_membership_under_the_same_token_requires_cold_history() {
    let mut session = loaded_ab();
    let mut authoring = authoring_on("account", &session, "A");
    let (send, id) = queue_text(&mut authoring, &mut session, "old membership").unwrap();
    let poll = start_poll(&mut session);
    let mut a = session.room("A").unwrap().clone();
    a.attendee_id = "new".into();
    let update = set_rooms(&mut session, vec![a.clone(), room("B", 10)]);
    assert_eq!(update.lost_rooms, ["A"]);
    assert_eq!(update.settled_sends, [failed_send(id)]);
    assert!(update.rows.reset && session.active_room().is_none());
    assert_scrubbed(&session, "A");
    assert_stale(session.finish_page(poll.handle(), ok(a_page())));
    assert_stale(session.finish_send(send.handle(), ok(message("A", "13", "late"))));
    let history = cold_reopen(&mut session, "A");
    complete_page(&mut session, &history, a_page());
    assert_ready_a(&session, &["11", "12"], "two");

    load_b(&mut session);
    assert_cache(&session, 1, 2);
    a.id = "replacement".into();
    let update = set_rooms(&mut session, vec![a, room("B", 10)]);
    assert_eq!(update.lost_rooms, ["A"]);
    assert_eq!(session.active_room(), Some("B"));
    assert_cache(&session, 0, 0);
    assert_scrubbed(&session, "A");
    cold_reopen(&mut session, "A");
}

#[test]
fn empty_room_reports_lost_and_restored_access_to_visible_rows() {
    let mut session = session_with(&["avatar"], vec![room("A", 10)]);
    select_loaded(&mut session, "A", vec![], None);
    let poll = start_poll(&mut session);
    let lost = applied(session.finish_page(poll.handle(), err::<MessagePage>(access_failure(403))));
    assert!(!session.accessible("A") && !lost.rooms.is_empty());
    let history = cold_reopen(&mut session, "A");
    let restored = complete_page(&mut session, &history, page(vec![], None));
    assert!(session.accessible("A") && !restored.rooms.is_empty());
}

#[test]
fn revoked_summary_stays_scrubbed_across_rooms_refresh_and_recovers_cold_after_lobby_access() {
    let mut session = loaded_ab();
    assert_eq!(session.room("A").unwrap().last_message_preview, "two");
    assert_eq!(session.room("A").unwrap().last_common_read_message_id, "8");
    let poll = start_poll(&mut session);
    let update =
        applied(session.finish_page(poll.handle(), err::<MessagePage>(access_failure(412))));
    assert_revoked(&session, &update, access_failure(412), "A", true);

    let mut stale_a = room("A", 12);
    stale_a.last_message = Some(parent("A", "12", "two"));
    stale_a.last_message_preview = "two".to_owned();
    stale_a.last_common_read_message_id = "8".to_owned();
    let b = room("B", 10);
    let update = set_rooms(&mut session, vec![stale_a.clone(), b.clone()]);
    assert!(update.lost_rooms.is_empty() && session.timeline().is_empty());
    assert_scrubbed(&session, "A");

    let cold = cold_reopen(&mut session, "A");
    stale_a.lobby_state = "1".to_owned();
    let update = set_rooms(&mut session, vec![stale_a.clone(), b.clone()]);
    assert_eq!(update.lost_rooms, vec!["A".to_owned()]);
    assert!(update.rows.reset);
    assert_eq!(session.select("A"), SelectOutcome::Unavailable);
    assert!(session.active_room().is_none() && session.selection().is_none());
    assert_scrubbed(&session, "A");
    let late = page(vec![message("A", "11", "late")], Some("10"));
    assert_stale(session.finish_page(&cold, ok(late)));
    assert!(session.timeline().is_empty());

    stale_a.lobby_state = "0".to_owned();
    let update = set_rooms(&mut session, vec![stale_a, b]);
    assert!(update.lost_rooms.is_empty() && session.timeline().is_empty());
    assert_scrubbed(&session, "A");

    let history = cold_reopen(&mut session, "A");
    let fresh = page_with_common(vec![message("A", "21", "fresh")], Some("20"), Some("21"));
    complete_page(&mut session, &history, fresh);
    assert_ready_a(&session, &["21"], "fresh");
    assert_eq!(session.message("21").unwrap().text, "fresh");
    assert!(session.message("12").is_none());
    assert_eq!(session.room("A").unwrap().last_common_read_message_id, "21");
}

#[test]
fn clear_capabilities_fails_closed_repeatably_preserves_state_and_pending_send() {
    let mut caps = Capabilities::default();
    for feature in ["chat-read-marker", "chat-read-status", "chat-unread"] {
        caps.insert_feature(feature);
    }
    caps.chat.has_read_privacy = true;
    caps.chat.read_privacy = false;
    let mut session = Session::new(account(1));
    session.set_capabilities(caps.clone());
    let mut a = room("A", 20);
    a.room_type = 1;
    let _ = set_rooms(&mut session, vec![a]);
    let selection = select_room(&mut session, "A");
    let history = selection.effect.clone().expect("history");
    let loaded = page_with_common(vec![message("A", "11", "one")], Some("10"), Some("11"));
    complete_page(&mut session, history.handle(), loaded);
    assert_eq!(session.last_common_read_message_id(), "11");
    assert_eq!(seen_id(&session, false), Some("11"));
    assert!(session.can_send() && session.writable() && session.supports("chat-read-marker"));
    let mut markers = ReadMarkers::new();
    markers.arm(&session);
    let view = ReadingView::ready();
    let now = Instant::now();
    let timer = markers.schedule(&session, view, now).expect("timer");
    let issued = match markers.fire(&session, view, &timer, now + READ_DELAY) {
        FireOutcome::Issue(handle) => handle,
        other => panic!("expected issued read marker, got {other:?}"),
    };
    let mut authoring = authoring_on("profile-1", &session, "A");
    let (send, send_id) = queue_text(&mut authoring, &mut session, "pending").expect("send");
    authoring.set_text("draft across clear");
    session.clear_capabilities();
    session.clear_capabilities();
    assert!(session.capabilities().is_none() && !session.can_send() && !session.writable());
    for feature in ["chat-read-marker", "chat-read-status", "chat-unread"] {
        assert!(!session.supports(feature));
    }
    assert!(!session.is_closed() && !session.is_rejected() && session.account().generation == 1);
    assert_eq!(session.account().user_id, "alice");
    assert_eq!(session.active_room(), Some("A"));
    assert_eq!(session.selection(), Some(selection.selection));
    assert!(session.fresh_loaded() && session.accessible("A"));
    assert_eq!(row_ids(&session), vec!["11"]);
    assert_eq!(session.message("11").unwrap().text, "one");
    assert_eq!(session.forward_cursor(), "11");
    assert_eq!(session.older_cursor(), "10");
    assert_eq!(session.room("A").unwrap().last_common_read_message_id, "11");
    assert_eq!(seen_id(&session, false), None);
    let later = now + 2 * READ_DELAY;
    assert!(markers.finish_read(&session, &issued, true, later));
    assert!(!markers.finish_read(&session, &issued, true, later));
    let fired = markers.fire(&session, view, &timer, later);
    assert!(matches!(fired, FireOutcome::Cancelled));
    assert!(markers.schedule(&session, view, later).is_none());
    let read = markers.begin_manual(&session, "A", ManualKind::Read, false);
    let unread = markers.begin_manual(&session, "A", ManualKind::Unread, false);
    assert!(read.is_none() && unread.is_none());
    let mut blocked = authoring_on("profile-1", &session, "A");
    blocked.set_writable(true);
    let refused = queue_text(&mut blocked, &mut session, "blocked").unwrap_err();
    assert_eq!(refused.reason, SendRejectReason::UnknownCapabilities);
    assert_eq!(blocked.draft().text, "blocked");
    assert_eq!(authoring.draft().text, "draft across clear");
    let poll = session.request_history().expect("poll without caps");
    let poll_handle = poll.handle().clone();
    let Effect::Poll { request, .. } = &poll else {
        panic!("expected poll effect, got {poll:?}");
    };
    assert_eq!(request.last_known_message_id.as_deref(), Some("11"));
    assert_eq!(request.last_common_read_message_id, None);
    complete_page(&mut session, &poll_handle, not_modified(None));
    let pending = message("A", "12", "pending");
    let ack = finish_send(&mut session, send.handle(), pending);
    assert_eq!(ack.ack, Some(AckOutcome::Applied));
    assert_eq!(settle_succeeded(&mut authoring, &ack), vec![send_id]);
    assert_eq!(row_ids(&session), vec!["11", "12"]);
    assert_eq!(authoring.draft().text, "draft across clear");
    session.set_capabilities(caps);
    assert!(session.capabilities().is_some() && session.supports("chat-read-marker"));
    assert!(session.can_send() && session.writable());
    let poll = start_poll(&mut session);
    let page = page_with_common(Vec::new(), Some("12"), Some("12"));
    complete_page(&mut session, poll.handle(), page);
    assert_eq!(session.forward_cursor(), "12");
    assert_eq!(session.last_common_read_message_id(), "12");
    assert_eq!(seen_id(&session, false), Some("12"));
    assert!(markers.schedule(&session, view, later).is_some());
    let (send, send_id) = queue_text(&mut authoring, &mut session, "refresh").expect("send");
    let refreshed = message("A", "13", "refresh");
    let ack = finish_send(&mut session, send.handle(), refreshed);
    assert_eq!(ack.ack, Some(AckOutcome::Applied));
    assert_eq!(settle_succeeded(&mut authoring, &ack), vec![send_id]);
    assert_eq!(row_ids(&session), vec!["11", "12", "13"]);
}
