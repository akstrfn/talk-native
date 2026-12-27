use super::*;

fn sel(anchor: usize, cursor: usize) -> Selection {
    Selection { anchor, cursor }
}

fn candidate(id: &str) -> MentionCandidate {
    MentionCandidate {
        id: id.into(),
        mention_id: None,
        label: None,
    }
}

fn reply(id: &str) -> Reply {
    Reply {
        message_id: id.into(),
    }
}

fn authoring(account: &str, room: &str) -> Authoring {
    let mut state = Authoring::default();
    state.sign_in(account);
    state.switch_room(Some(room));
    state.set_writable(true);
    state
}

fn send(state: &mut Authoring) -> SendId {
    state.begin_send().expect("send accepted").id
}

fn request_and_accept(
    state: &mut Authoring,
    candidates: impl IntoIterator<Item = MentionCandidate>,
) -> bool {
    let request = state.begin_mention_request().expect("active query");
    state.accept_mention_response(&request, candidates)
}

#[test]
fn edit_selection_uses_utf8_byte_offsets_and_reversed_selection() {
    let edited = edit_selection("🙂 café tail", sel(10, 5), "**", true, 0).unwrap();
    assert_eq!(edited.text, "🙂 **café** tail");
    assert_eq!(edited.selection, sel(7, 12));
    assert_eq!(
        edit_selection("🙂 café tail", sel(5, 10), "**", true, 0).unwrap(),
        edited
    );

    let replaced = edit_selection("🙂 café tail", sel(10, 5), "thé", false, 0).unwrap();
    assert_eq!(replaced.text, "🙂 thé tail");
    assert_eq!(replaced.selection, Selection::collapsed(9));

    assert_eq!(
        edit_selection("abc", Selection::collapsed(0), "x", false, 0)
            .unwrap()
            .text,
        "xabc"
    );
    assert_eq!(
        edit_selection("abc", Selection::collapsed(3), "x", false, 0)
            .unwrap()
            .text,
        "abcx"
    );
    let deleted = edit_selection("🙂 abc", sel(5, 8), "", false, 0).unwrap();
    assert_eq!(
        (deleted.text.as_str(), deleted.selection),
        ("🙂 ", Selection::collapsed(5))
    );
    let wrapped = edit_selection("ab", Selection::collapsed(1), "**", true, 0).unwrap();
    let word = edit_selection("foo_bar_baz", sel(4, 7), "_", true, 0).unwrap();
    assert_eq!(word.text, "foo_*bar*_baz");
    let plain = edit_selection(&word.text, word.selection, "_", true, 0).unwrap();
    assert_eq!(plain.text, "foo_bar_baz");
    assert_eq!(
        (wrapped.text.as_str(), wrapped.selection),
        ("a****b", Selection::collapsed(3))
    );
}

#[test]
fn edit_selection_handles_mention_prefix_and_reuses_trailing_space() {
    let edited = edit_selection(
        "🙂 @bé tail",
        Selection::collapsed(9),
        &mention_text("team/Blue").unwrap(),
        false,
        4,
    )
    .unwrap();
    assert_eq!(edited.text, "🙂 @\"team/Blue\" tail");
    assert_eq!(edited.selection, Selection::collapsed(18));

    let reused =
        edit_selection("🙂 @bé  tail", Selection::collapsed(9), "@bob ", false, 4).unwrap();
    assert_eq!(
        (reused.text.as_str(), reused.selection),
        ("🙂 @bob  tail", Selection::collapsed(10))
    );

    let inserted = edit_selection("a b", Selection::collapsed(1), "@bob ", false, 0).unwrap();
    assert_eq!(
        (inserted.text.as_str(), inserted.selection),
        ("a@bob  b", Selection::collapsed(6))
    );
}

#[test]
fn edit_selection_rejects_stale_offsets_and_overflow() {
    // Exercise the editor's offset boundary without creating a 2 GiB draft.
    assert_eq!(checked_text_len(MAX_TEXT_BYTES), Ok(MAX_TEXT_BYTES));
    assert_eq!(
        checked_text_len(MAX_TEXT_BYTES + 1),
        Err(EditError::TooLarge)
    );
    for selection in [
        sel(0, 1),
        sel(1, 1),
        sel(0, 2),
        sel(99, 99),
        sel(0, usize::MAX),
    ] {
        assert_eq!(
            edit_selection("🙂", selection, "x", false, 0),
            Err(EditError::InvalidSelection)
        );
    }
    assert_eq!(
        edit_selection("🙂", Selection::collapsed(0), "x", false, 1),
        Err(EditError::InvalidSelection)
    );
    assert_eq!(
        edit_selection("🙂", sel(4, 0), "x", false, 1),
        Err(EditError::InvalidSelection)
    );
    assert_eq!(
        edit_selection("aé", Selection::collapsed(3), "x", false, 1),
        Err(EditError::InvalidSelection)
    );
    assert_eq!(
        edit_selection("abc", Selection::collapsed(3), "x", false, usize::MAX),
        Err(EditError::InvalidSelection)
    );
}

#[test]
fn mention_query_matches_reference_unicode_boundaries_and_bounds() {
    assert_eq!(mention_query("🙂 @bé tail", 9), Some("bé"));
    assert_eq!(mention_query("@é", 2), None);
    assert_eq!(mention_query("@abc", usize::MAX), None);
    assert_eq!(mention_query("@abc", 5), None);
    assert_eq!(mention_query("name@host", 9), None);
    assert_eq!(mention_query("one\u{2003}@two", 10), Some("two"));
    assert_eq!(mention_query(" @a", 3), Some("a"));
    assert_eq!(mention_query("@\"quoted", 8), None);
    assert_eq!(mention_query("@a b", 4), None);
    assert_eq!(mention_query("@", 1), None);
    assert_eq!(mention_query("", 0), None);
    assert_eq!(mention_query("@abc", 0), None);

    let name = "🙂".repeat(64);
    let pasted = format!("{}\u{3000}@{name}", "a".repeat(4096));
    assert_eq!(mention_query(&pasted, pasted.len()), Some(name.as_str()));
    assert_eq!(
        mention_query(&format!("@{name}🙂"), 1 + name.len() + 4),
        None
    );
    assert_eq!(mention_query(&format!("x@{name}"), 2 + name.len()), None);
    assert_eq!(mention_query("@\u{feff}alice", 9), Some("\u{feff}alice"));
    assert_eq!(mention_query("@\"bad foo @ok", 13), Some("ok"));
}

#[test]
fn mention_syntax_validates_and_quotes_identifiers() {
    assert_eq!(mention_text("alice").as_deref(), Some("@alice "));
    assert_eq!(
        mention_text("team/Blue").as_deref(),
        Some("@\"team/Blue\" ")
    );
    assert_eq!(
        mention_text("Ada\u{a0}L").as_deref(),
        Some("@\"Ada\u{a0}L\" ")
    );
    assert_eq!(mention_text("tab\tid").as_deref(), Some("@\"tab\tid\" "));
    assert_eq!(
        mention_text("\u{feff}alice").as_deref(),
        Some("@\u{feff}alice ")
    );
    for invalid in ["", "broken\n", "live\r", "bad\"id", "nul\0id"] {
        assert_eq!(mention_text(invalid), None);
        assert!(!valid_mention_id(invalid));
    }
    assert!(valid_mention_id("team/Blue"));
    assert!(valid_mention_id("tab\tid"));
}

#[test]
fn mention_responses_filter_dedupe_and_scope_candidates() {
    let mut state = authoring("a", "room");
    state.set_focus(true);
    state
        .set_text_and_selection("hi @bé", Selection::collapsed(7))
        .unwrap();
    assert_eq!(state.mention_query(), Some("bé"));
    let candidates = vec![
        candidate("invalid\"id"),
        MentionCandidate {
            id: "bob".into(),
            mention_id: None,
            label: Some("Bob".into()),
        },
        MentionCandidate {
            id: "fallback".into(),
            mention_id: Some("team/Blue".into()),
            label: Some("Blue".into()),
        },
        MentionCandidate {
            id: "ignored-empty-mention".into(),
            mention_id: Some(String::new()),
            label: Some(String::new()),
        },
        MentionCandidate {
            id: "bob".into(),
            mention_id: None,
            label: Some("Duplicate".into()),
        },
        candidate("c"),
        candidate("d"),
        candidate("e"),
    ];
    assert!(request_and_accept(&mut state, candidates));
    let suggestions = state.mention_suggestions();
    assert_eq!(suggestions.len(), MAX_MENTION_SUGGESTIONS);
    assert_eq!(
        (suggestions[0].id.as_str(), suggestions[0].label.as_str()),
        ("bob", "Bob")
    );
    assert_eq!(
        (suggestions[1].id.as_str(), suggestions[1].label.as_str()),
        ("team/Blue", "Blue")
    );
    assert_eq!(
        (suggestions[2].id.as_str(), suggestions[2].label.as_str()),
        ("ignored-empty-mention", "ignored-empty-mention")
    );
    assert_eq!(suggestions[4].id, "d");

    assert!(state.complete_mention(1));
    assert_eq!(state.draft.text, "hi @\"team/Blue\" ");
    assert_eq!(state.draft.selection, Selection::collapsed(16));
    assert!(state.mention_suggestions().is_empty());
    assert_eq!(state.mention_query(), None);
}

#[test]
fn draft_actions_reject_growth_atomically_at_the_byte_limit() {
    let mut state = authoring("a", "room");
    let text = format!("@a {}", "x".repeat(DRAFT_BUDGET - 3));
    state
        .set_text_and_selection(&text, Selection::collapsed(2))
        .unwrap();
    state.set_focus(true);
    assert!(request_and_accept(&mut state, [candidate("bob")]));
    assert_eq!(state.try_complete_mention(0), Err(EditError::TooLarge));
    assert_eq!(state.mention_suggestions().len(), 1);
    assert_eq!(state.insert("é"), Err(EditError::TooLarge));
    assert_eq!(state.wrap_selection("**"), Err(EditError::TooLarge));
    assert_eq!(state.insert_link(), Err(EditError::TooLarge));
    assert_eq!(state.insert_mention_marker(), Err(EditError::TooLarge));
    assert_eq!(state.draft.text, text);
    assert_eq!(state.draft.selection, Selection::collapsed(2));
    state.set_selection(sel(0, 2)).unwrap();
    state.insert("é").unwrap();
    assert_eq!(state.draft.text.len(), DRAFT_BUDGET);
}

#[test]
fn mention_completion_consumes_bom_bytes_and_preserves_suffix() {
    let mut state = authoring("a", "room");
    state
        .set_text_and_selection("@\u{feff}alice tail", Selection::collapsed(9))
        .unwrap();
    state.set_focus(true);
    assert!(request_and_accept(&mut state, [candidate("bob")]));
    assert!(state.complete_mention(0));
    assert_eq!(state.draft.text, "@bob tail");
    assert_eq!(state.draft.selection, Selection::collapsed(5));
    assert!(state.mention_suggestions().is_empty());
}

#[test]
fn mention_query_requires_focus_caret_and_no_preedit() {
    let mut state = authoring("a", "room");
    state
        .set_text_and_selection("@bob", Selection::collapsed(4))
        .unwrap();
    assert_eq!(state.mention_query(), None);
    state.set_focus(true);
    assert_eq!(state.mention_query(), Some("bob"));

    state.set_selection(sel(0, 4)).unwrap();
    assert_eq!(state.mention_query(), None);
    state.set_selection(Selection::collapsed(4)).unwrap();
    assert_eq!(state.mention_query(), Some("bob"));

    state.set_preedit(true);
    assert_eq!(state.mention_query(), None);
    assert!(state.begin_mention_request().is_none());
    state.set_preedit(false);
    assert_eq!(state.mention_query(), Some("bob"));

    state.set_focus(false);
    state.set_focus(true);
    assert_eq!(state.mention_query(), Some("bob"));
    state.set_writable(false);
    assert_eq!(state.mention_query(), None);
    state.set_writable(true);

    let request = state.begin_mention_request().unwrap();
    state.set_preedit(true);
    assert!(!state.accept_mention_response(&request, [candidate("x")]));
    assert!(!state.complete_mention(0));
    assert_eq!(state.draft.text, "@bob");
    assert!(state.mention_suggestions().is_empty());
}

#[test]
fn mention_requests_are_stale_rejected_and_single_use() {
    let mut state = authoring("a", "room");
    state.set_focus(true);
    state
        .set_text_and_selection("hi @bé", Selection::collapsed(7))
        .unwrap();
    let request = state.begin_mention_request().unwrap();
    assert_eq!(
        (request.query.as_str(), request.room.as_str()),
        ("bé", "room")
    );

    for bad in [
        MentionRequest {
            id: request.id,
            room: "other".into(),
            query: "bé".into(),
        },
        MentionRequest {
            id: request.id,
            room: "room".into(),
            query: "b".into(),
        },
        MentionRequest {
            id: request.id + 1,
            room: "room".into(),
            query: "bé".into(),
        },
    ] {
        assert!(!state.accept_mention_response(&bad, [candidate("x")]));
    }
    assert!(state.accept_mention_response(&request, [candidate("bob")]));
    assert_eq!(state.mention_suggestions().len(), 1);
    assert!(!state.accept_mention_response(&request, [candidate("other")]));
    assert_eq!(state.mention_suggestions()[0].id, "bob");

    let request = state.begin_mention_request().unwrap();
    state
        .set_text_and_selection("hi @béx", Selection::collapsed(8))
        .unwrap();
    assert_eq!(state.mention_query(), Some("béx"));
    assert!(!state.accept_mention_response(&request, [candidate("old")]));
    assert!(state.mention_suggestions().is_empty());

    let request = state.begin_mention_request().unwrap();
    state.switch_room(Some("second"));
    assert!(!state.accept_mention_response(&request, [candidate("old")]));
    state.switch_room(Some("room"));
    state.set_writable(true);
    state.set_focus(true);
    state
        .set_text_and_selection("hi @bé", Selection::collapsed(7))
        .unwrap();
    let request = state.begin_mention_request().unwrap();
    state.sign_in("different-account");
    assert!(!state.accept_mention_response(&request, [candidate("old")]));

    let mut state = authoring("a", "room");
    state.set_focus(true);
    state
        .set_text_and_selection("@bé", Selection::collapsed(4))
        .unwrap();
    let first = state.begin_mention_request().unwrap();
    let second = state.begin_mention_request().unwrap();
    assert_ne!(first.id, second.id);
    assert!(!state.accept_mention_response(&first, [candidate("old")]));
    assert!(state.accept_mention_response(&second, [candidate("new")]));
}

#[test]
fn mention_completion_clears_on_escape_invalid_index_and_selection_change() {
    let mut state = authoring("a", "room");
    state.set_focus(true);
    state
        .set_text_and_selection("@bob", Selection::collapsed(4))
        .unwrap();
    assert!(request_and_accept(&mut state, [candidate("bob")]));
    state.clear_mentions();
    assert!(state.mention_suggestions().is_empty());
    assert_eq!(state.mention_query(), None);
    assert_eq!(state.draft.text, "@bob");
    assert!(state.begin_mention_request().is_none());

    state.set_selection(Selection::collapsed(3)).unwrap();
    assert_eq!(state.mention_query(), Some("bo"));
    assert!(request_and_accept(&mut state, [candidate("bob")]));
    assert!(!state.complete_mention(9));
    assert_eq!(state.draft.text, "@bob");
    assert!(state.mention_suggestions().is_empty());
    assert_eq!(state.mention_query(), None);
    state.set_focus(false);
    state.set_focus(true);
    assert_eq!(state.mention_query(), Some("bo"));
    assert!(request_and_accept(&mut state, []));
    assert!(state.mention_suggestions().is_empty());
}

#[test]
fn mention_marker_inserts_space_and_never_focuses_on_refusal() {
    let mut state = authoring("a", "room");
    assert!(state.insert_mention_marker().is_ok());
    assert_eq!(
        (state.draft.text.as_str(), state.draft.selection),
        ("@", Selection::collapsed(1))
    );
    assert!(state.focused);

    for (text, expected) in [("hello", "hello @"), ("hello ", "hello @"), ("a\n", "a\n@")] {
        state
            .set_text_and_selection(text, Selection::collapsed(text.len()))
            .unwrap();
        assert!(state.insert_mention_marker().is_ok());
        assert_eq!(state.draft.text, expected);
    }
    state
        .set_text_and_selection("hello world", sel(11, 6))
        .unwrap();
    assert!(state.insert_mention_marker().is_ok());
    assert_eq!(state.draft.text, "hello @");
    assert_eq!(state.draft.selection, Selection::collapsed(7));

    let mut refused = Authoring::default();
    assert!(refused.insert_mention_marker().is_err());
    assert!(!refused.focused);
    refused.sign_in("a");
    refused.switch_room(Some("r"));
    assert_eq!(refused.insert_mention_marker(), Err(EditError::NotWritable));
    assert!(!refused.focused);
    refused.set_writable(true);
    refused.set_text("🙂");
    refused.draft.selection = Selection::collapsed(1);
    assert_eq!(
        refused.insert_mention_marker(),
        Err(EditError::InvalidSelection)
    );
    assert!(!refused.focused);
}

#[test]
fn shortening_a_large_paste_releases_storage_during_editing_and_recovery() {
    let mut state = authoring("a", "r");
    let large = "x".repeat(16 * MIN_DRAFT_COST);
    state.set_text(large.as_str());
    state.set_text("tiny");
    assert!(state.draft.text.capacity() <= MIN_DRAFT_COST);

    state
        .set_text_and_selection(large.as_str(), sel(large.len(), 0))
        .unwrap();
    state.insert("tiny").unwrap();
    assert!(state.draft.text.capacity() <= MIN_DRAFT_COST);

    // A normal edit can keep slack for typing. Pending and recovery charges
    // cover the text length, so neither should hold onto that spare capacity.
    state.set_text("x".repeat(MIN_DRAFT_COST));
    state.set_text("tiny");
    let id = send(&mut state);
    state.undo_send(id, Selection::collapsed(4), None);
    assert_eq!(state.draft.text, "tiny");
    assert_eq!(state.draft.text.capacity(), 4);
    state.set_text("x".repeat(MIN_DRAFT_COST));
    state.set_text("tiny");
    assert_eq!(
        state.evacuate_room("a", "r", RecoveryKind::Draft).recovered,
        1
    );
    state.switch_room(Some("r"));
    state.set_writable(true);
    let saved = state.recoveries("a")[0].id;
    state.restore_recovery("a", saved, "r").unwrap();
    assert_eq!(state.draft.text, "tiny");
    assert_eq!(state.draft.text.capacity(), 4);
}

#[test]
fn room_switch_restores_draft_and_starts_nonwritable() {
    let mut state = authoring("a", "r1");
    state.set_focus(true);
    state.set_text_and_selection("r1 text", sel(0, 7)).unwrap();
    assert!(state.set_reply(Some(reply("1"))));
    state.set_silent(true);

    let outcome = state.switch_room(Some("r2"));
    assert!(outcome.changed);
    assert!(!outcome.dropped_oversized_draft);
    assert!(!outcome.discarded_inactive_drafts);
    assert_eq!(state.draft, Draft::default());
    assert!(!state.writable);
    assert_eq!(state.insert("x"), Err(EditError::NotWritable));
    assert_eq!(state.mention_query(), None);
    state.set_writable(true);
    state
        .set_text_and_selection("r2 text", Selection::collapsed(7))
        .unwrap();
    assert!(!state.switch_room(Some("r2")).changed);
    assert_eq!(state.draft.text, "r2 text");

    state.switch_room(Some("r1"));
    state.set_writable(true);
    assert_eq!(state.draft.text, "r1 text");
    assert_eq!(state.draft.selection, sel(0, 7));
    assert_eq!(state.draft.reply, Some(reply("1")));
    assert!(state.draft.silent);
    state.switch_room(Some("r2"));
    assert_eq!(state.draft.text, "r2 text");
}

#[test]
fn room_switch_reevaluates_mentions_only_after_explicit_permissions() {
    let mut state = authoring("a", "r2");
    state.set_focus(true);
    state
        .set_text_and_selection("@bo", Selection::collapsed(3))
        .unwrap();
    state.switch_room(Some("r1"));
    assert_eq!(state.mention_query(), None);
    state.switch_room(Some("r2"));
    assert_eq!(state.draft.text, "@bo");
    assert!(!state.writable);
    assert_eq!(state.mention_query(), None);
    state.set_writable(true);
    assert_eq!(state.mention_query(), Some("bo"));
    state.set_preedit(true);
    assert_eq!(state.mention_query(), None);
    state.set_preedit(false);
    state.set_focus(false);
    state.set_writable(false);
    state.set_writable(true);
    assert_eq!(state.mention_query(), None);
    state.set_focus(true);
    assert_eq!(state.mention_query(), Some("bo"));
}

#[test]
fn room_switch_takes_destination_before_saving_outgoing_at_full_budget() {
    let mut state = authoring("a", "r1");
    state
        .set_text_and_selection("outgoing", Selection::collapsed(8))
        .unwrap();
    let destination = Draft {
        text: "destination".into(),
        selection: Selection::collapsed(11),
        reply: None,
        silent: false,
    };
    state
        .drafts
        .put(DraftKey::new("a", "r2"), destination.clone());
    for index in 0..255 {
        assert!(state.drafts.put(
            DraftKey::new("a", format!("f{index}")),
            Draft {
                text: "f".into(),
                ..Default::default()
            },
        ));
    }
    assert_eq!(state.drafts.entries.len(), 256);
    assert_eq!(state.drafts.cost, DRAFT_BUDGET);

    let outcome = state.switch_room(Some("r2"));
    assert!(outcome.changed);
    assert!(!outcome.dropped_oversized_draft);
    assert!(!outcome.discarded_inactive_drafts);
    assert_eq!(state.draft, destination);
    assert_eq!(
        state.drafts.find(&DraftKey::new("a", "r1")).unwrap().text,
        "outgoing"
    );
    // 255 fillers plus the outgoing r1 draft; destination is active, not evicted.
    assert_eq!(state.drafts.entries.len(), 256);
    assert_eq!(state.drafts.cost, DRAFT_BUDGET);
}

#[test]
fn room_switch_surfaces_discarded_inactive_drafts_at_full_budget() {
    let mut state = authoring("a", "r1");
    state
        .set_text_and_selection("outgoing", Selection::collapsed(8))
        .unwrap();
    for index in 0..256 {
        assert!(state.drafts.put(
            DraftKey::new("a", format!("f{index}")),
            Draft {
                text: "f".into(),
                ..Default::default()
            },
        ));
    }
    assert_eq!(state.drafts.entries.len(), 256);
    let outcome = state.switch_room(Some("r2"));
    assert!(outcome.changed);
    assert!(!outcome.dropped_oversized_draft);
    assert!(outcome.discarded_inactive_drafts);
    assert_eq!(
        state.drafts.find(&DraftKey::new("a", "r1")).unwrap().text,
        "outgoing"
    );
    assert_eq!(state.drafts.entries.len(), 256);
}

#[test]
fn excessive_active_draft_refuses_voluntary_switch_and_keeps_text_intact() {
    let mut state = authoring("a", "r1");
    let oversized = "x".repeat(DRAFT_BUDGET + 1);
    state
        .set_text_and_selection(oversized.clone(), Selection::collapsed(5))
        .unwrap();
    assert!(!state.can_switch_room(Some("r2")));
    let outcome = state.switch_room(Some("r2"));
    assert!(!outcome.changed);
    assert!(outcome.refused_oversized_draft);
    assert!(!outcome.dropped_oversized_draft);
    assert!(!outcome.discarded_inactive_drafts);
    assert_eq!(state.room(), Some("r1"));
    assert_eq!(state.draft.text, oversized);
    assert_eq!(state.draft.selection, Selection::collapsed(5));
    assert!(state.drafts.entries.is_empty());
    // Forced host-side switch cannot fit the bounded 4 MiB recovery either and
    // reports explicit loss instead of silently discarding.
    let forced = state.switch_room_forced(Some("r2"));
    assert!(forced.changed);
    assert!(forced.dropped_oversized_draft);
    assert!(forced.lost_oversized);
    assert!(forced.lost_oversized_bytes > DRAFT_BUDGET);
    assert!(!forced.recovered_oversized);
    assert_eq!(state.room(), Some("r2"));
    assert_eq!(state.draft, Draft::default());
    assert_eq!(state.recovery_usage(), (0, 0));
}

#[test]
fn inactive_drafts_are_scoped_bounded_and_preserve_selection_and_metadata() {
    let mut cache = DraftCache::default();
    let key_a = DraftKey::new("a", "r");
    let key_b = DraftKey::new("b", "r");
    let draft = Draft {
        text: "café 🙂".into(),
        selection: sel(10, 3),
        reply: Some(reply("7")),
        silent: true,
    };
    assert!(cache.put(key_a.clone(), draft.clone()));
    assert!(cache.put(
        key_b.clone(),
        Draft {
            text: "other".into(),
            selection: Selection::collapsed(5),
            ..Default::default()
        }
    ));
    let oversized = Draft {
        text: "x".repeat(DRAFT_BUDGET),
        ..Default::default()
    };
    assert!(!cache.put(key_a.clone(), oversized));
    assert_eq!(cache.find(&key_a), Some(&draft));

    cache.retain_accounts(|account| account == "a");
    assert_eq!(cache.find(&key_b), None);
    assert_eq!(cache.take(&key_a), Some(draft));
    assert!(cache.entries.is_empty());

    for index in 0..257 {
        assert!(cache.put(
            DraftKey::new("a", index.to_string()),
            Draft {
                text: "small".into(),
                ..Default::default()
            },
        ));
    }
    assert_eq!(cache.entries.len(), 256);
    assert!(cache.find(&DraftKey::new("a", "0")).is_none());
    assert!(cache.find(&DraftKey::new("a", "1")).is_some());
    assert!(cache.put(DraftKey::new("a", "1"), Draft::default()));
    assert!(cache.find(&DraftKey::new("a", "1")).is_none());

    let exact_text = "x".repeat(DRAFT_BUDGET - 2);
    let exact = Draft {
        text: exact_text.clone(),
        selection: Selection::collapsed(exact_text.len()),
        ..Default::default()
    };
    let key_small = DraftKey::new("a", "r");
    assert!(cache.store(key_small.clone(), exact.clone(), true).unwrap());
    assert_eq!(cache.cost, DRAFT_BUDGET);
    let mut full = exact.clone();
    assert!(!DraftCache::recover(&key_small, &mut full, "failed"));
    assert_eq!(full, exact);
    assert_eq!(cache.take(&key_small), Some(exact));
}

#[test]
fn draft_put_sanitizes_stale_selection_and_reports_cost() {
    let mut cache = DraftCache::default();
    let key = DraftKey::new("a", "r");
    assert!(cache.put(
        key.clone(),
        Draft {
            text: "🙂".into(),
            selection: sel(99, 2),
            reply: Some(reply("1")),
            ..Default::default()
        }
    ));
    let stored = cache.find(&key).unwrap();
    assert_eq!(stored.selection, sel(4, 0));
    assert_eq!(cache.cost, entry_cost(1 + 1 + 4 + 1));
}

#[test]
fn failed_send_merge_is_bounded_preserves_newer_state_and_scrubs_replies() {
    let key = DraftKey::new("a", "r");
    let mut draft = Draft {
        text: "new".into(),
        selection: sel(1, 3),
        reply: Some(reply("8")),
        silent: true,
    };
    assert!(DraftCache::recover(&key, &mut draft, "old"));
    assert_eq!(
        (draft.text.as_str(), draft.selection),
        ("old\nnew", sel(5, 7))
    );
    assert_eq!(draft.reply, Some(reply("8")));
    assert!(draft.silent);

    let mut empty = Draft::default();
    assert!(DraftCache::recover(&key, &mut empty, "hi"));
    assert_eq!(
        (empty.text.as_str(), empty.selection),
        ("hi", Selection::collapsed(2))
    );

    let mut huge = Draft {
        text: "x".repeat(DRAFT_BUDGET - 2),
        selection: sel(1, 1),
        ..Default::default()
    };
    let before = huge.clone();
    assert!(!DraftCache::recover(&key, &mut huge, "failed"));
    assert_eq!(huge, before);

    let mut cache = DraftCache::default();
    let key_a1 = DraftKey::new("a", "r1");
    let key_a2 = DraftKey::new("a", "r2");
    let key_b = DraftKey::new("b", "r1");
    for (key, text, reply) in [
        (&key_a1, "authored", reply("8")),
        (&key_a2, "keep", reply("9")),
        (&key_b, "other", reply("9")),
    ] {
        assert!(cache.put(
            key.clone(),
            Draft {
                text: text.into(),
                selection: sel(1, 8),
                reply: Some(reply),
                silent: true
            },
        ));
    }
    let before = cache.cost;
    cache.scrub_replies("a", |room| room == "r2");
    let sanitized = cache.take(&key_a1).unwrap();
    assert_eq!(
        (sanitized.text.as_str(), sanitized.selection),
        ("authored", sel(1, 8))
    );
    assert!(sanitized.silent);
    assert_eq!(sanitized.reply, None);
    assert_eq!(cache.find(&key_a2).unwrap().reply, Some(reply("9")));
    assert_eq!(cache.find(&key_b).unwrap().reply, Some(reply("9")));
    assert!(cache.cost <= before);
}

#[test]
fn authoring_restores_drafts_across_accounts_and_scrubs_on_access_loss() {
    let mut state = authoring("a", "r1");
    state.set_text_and_selection("r1 text", sel(0, 7)).unwrap();
    assert!(state.set_reply(Some(reply("1"))));
    state.set_silent(true);
    state.switch_room(Some("r2"));
    state.set_writable(true);
    state
        .set_text_and_selection("r2 text", Selection::collapsed(7))
        .unwrap();
    state.switch_room(Some("r1"));
    state.set_writable(true);
    assert!(state.scrub_account_replies("a", |room| room == "r2"));
    assert_eq!(state.draft.reply, None);
    assert_eq!(state.draft.text, "r1 text");
    assert!(state.draft.silent);
    assert!(!state.scrub_account_replies("a", |_| true));

    state.switch_room(Some("r2"));
    state.set_writable(true);
    assert_eq!(state.draft.text, "r2 text");
    assert_eq!(state.draft.reply, None);

    state.sign_in("b");
    assert_eq!(state.account.as_deref(), Some("b"));
    assert_eq!(state.room(), None);
    assert_eq!(state.draft, Draft::default());
    assert!(!state.writable);
    state.switch_room(Some("r1"));
    assert_eq!(state.draft, Draft::default());
    state.set_writable(true);
    state
        .set_text_and_selection("b draft", Selection::collapsed(7))
        .unwrap();
    state.switch_room(Some("r2"));
    state.sign_in("a");
    state.switch_room(Some("r1"));
    state.set_writable(true);
    assert_eq!(state.draft.text, "r1 text");
    assert_eq!(state.draft.reply, None);
}

#[test]
fn authoring_edits_gate_writable_and_room_and_respect_utf8() {
    let mut state = Authoring::default();
    assert_eq!(state.insert("x"), Err(EditError::NotWritable));
    state.sign_in("a");
    state.set_writable(true);
    assert_eq!(state.insert("x"), Err(EditError::InactiveRoom));
    state.switch_room(Some("r"));
    assert_eq!(state.insert("x"), Err(EditError::NotWritable));
    state.set_writable(true);
    state
        .set_text_and_selection("🙂 café tail", sel(5, 10))
        .unwrap();
    assert_eq!(
        state.set_selection(sel(1, 1)),
        Err(EditError::InvalidSelection)
    );
    assert_eq!(state.draft.selection, sel(5, 10));
    assert!(state.wrap_selection("**").is_ok());
    assert_eq!(
        (state.draft.text.as_str(), state.draft.selection),
        ("🙂 **café** tail", sel(7, 12))
    );
    state.wrap_selection("**").unwrap();
    assert_eq!(
        (state.draft.text.as_str(), state.draft.selection),
        ("🙂 café tail", sel(5, 10))
    );
    state.set_selection(sel(11, 5)).unwrap();
    state.wrap_selection("**").unwrap();
    assert_eq!(state.draft.text, "🙂 **café** tail");
    state.set_selection(Selection::collapsed(12)).unwrap();
    assert!(state.insert("!").is_ok());
    assert_eq!(state.draft.text, "🙂 **café!** tail");
    state.set_preedit(true);
    assert!(
        state
            .set_selection(Selection::collapsed(state.draft.text.len()))
            .is_ok()
    );
    assert!(state.insert(".").is_ok());
    assert_eq!(state.draft.text, "🙂 **café!** tail.");
    state
        .set_text_and_selection(
            "😀 https://chat.test/a(b)",
            sel(5, "😀 https://chat.test/a(b)".len()),
        )
        .unwrap();
    state.insert_link().unwrap();
    assert_eq!(state.draft.text, "😀 [text](<https://chat.test/a(b)>)");
    assert_eq!(state.draft.selection, sel(6, 10));
    let address = "www.chat.test/path";
    state
        .set_text_and_selection(address, sel(0, address.len()))
        .unwrap();
    state.insert_link().unwrap();
    assert_eq!(state.draft.text, "[text](<https://www.chat.test/path>)");
    assert_eq!(state.draft.selection, sel(1, 5));
}

#[test]
fn retain_accounts_purges_removed_scopes_fail_closed() {
    let mut state = authoring("a", "r1");
    state
        .set_text_and_selection("keep me", Selection::collapsed(7))
        .unwrap();
    state.switch_room(Some("r2"));
    state.set_writable(true);
    state
        .set_text_and_selection("active", Selection::collapsed(6))
        .unwrap();
    state.switch_room(Some("r1"));
    state.set_writable(true);
    state.retain_accounts(|account| account == "a");
    assert_eq!(state.account.as_deref(), Some("a"));
    assert_eq!(state.draft.text, "keep me");
    state.switch_room(Some("r2"));
    state.retain_accounts(|account| account != "a");
    assert_eq!(state.account, None);
    assert_eq!(state.room(), None);
    assert_eq!(state.draft, Draft::default());
    assert!(!state.writable);
    assert!(state.drafts.entries.is_empty());
    assert!(!state.switch_room(Some("r1")).changed);
}

#[test]
fn begin_send_validates_and_clears_only_on_success() {
    let mut state = Authoring::default();
    assert_eq!(state.begin_send().err(), Some(SendError::NotWritable));
    state.sign_in("a");
    state.set_writable(true);
    assert_eq!(state.begin_send().err(), Some(SendError::InactiveRoom));
    state.switch_room(Some("r"));
    state.set_writable(true);
    state.set_text("   \t\u{3000}\n");
    assert_eq!(state.begin_send().err(), Some(SendError::EmptyDraft));
    state.set_text("\u{feff}");
    let id = state.begin_send().unwrap().id;
    assert!(state.send_succeeded(id));
    state.draft = Draft::default();

    state
        .set_text_and_selection("hello @bob", sel(5, 10))
        .unwrap();
    assert!(state.set_reply(Some(reply("42"))));
    assert!(!state.set_reply(Some(reply(""))));
    state.set_silent(true);
    state.set_preedit(true);
    assert_eq!(state.begin_send().err(), Some(SendError::PreeditActive));
    assert_eq!(state.draft.text, "hello @bob");
    state.set_preedit(false);
    let request = state.begin_send().unwrap();
    assert_eq!(request.room, "r");
    assert_eq!(request.text, "hello @bob");
    assert_eq!(request.reply_to.as_deref(), Some("42"));
    assert!(request.silent);
    assert_eq!(state.draft, Draft::default());
    assert!(state.mention_suggestions().is_empty());

    state
        .set_text_and_selection("bad", Selection::collapsed(3))
        .unwrap();
    state.draft.reply = Some(reply(""));
    assert_eq!(state.begin_send().err(), Some(SendError::EmptyIdentifier));
    assert_eq!(state.draft.text, "bad");
}

#[test]
fn send_is_serialized_per_room_not_globally_across_quick_switches() {
    let mut state = authoring("a", "r1");
    state.set_text("first");
    let first = send(&mut state);
    state.set_text("newer r1 draft");
    assert_eq!(state.begin_send().err(), Some(SendError::RoomBusy));
    assert_eq!(state.draft.text, "newer r1 draft");

    state.switch_room(Some("r2"));
    state.set_writable(true);
    state.set_text("r2 pending");
    let second = send(&mut state);
    state.switch_room(Some("r1"));
    state.set_writable(true);
    assert_eq!(state.draft.text, "newer r1 draft");
    assert_eq!(state.begin_send().err(), Some(SendError::RoomBusy));
    state.switch_room(Some("r2"));
    state.set_writable(true);
    state.set_text("r2 newer");
    assert_eq!(state.begin_send().err(), Some(SendError::RoomBusy));
    assert_eq!(state.draft.text, "r2 newer");

    assert!(state.send_succeeded(second));
    assert!(!state.send_succeeded(second));
    state.set_text("r2 again");
    assert!(state.begin_send().is_ok());
    assert!(state.send_failed(first).is_ok());
}

#[test]
fn begin_send_refuses_when_recovery_capacity_or_budget_is_exhausted() {
    let mut state = authoring("a", "r0");
    let mut ids = Vec::new();
    for index in 0..MAX_PENDING_SENDS {
        state.switch_room(Some(&format!("r{index}")));
        state.set_writable(true);
        state.set_text(format!("message {index}"));
        ids.push(send(&mut state));
    }
    state.switch_room(Some("full"));
    state.set_writable(true);
    state.set_text("must stay");
    assert_eq!(state.begin_send().err(), Some(SendError::Capacity));
    assert_eq!(state.draft.text, "must stay");
    assert_eq!(state.pending.len(), MAX_PENDING_SENDS);
    assert_eq!(state.send_failed(ids[0]), Ok(RecoveryTarget::Inactive));

    let mut state = authoring("a", "big");
    let first = "a".repeat(3 * 1024 * 1024);
    state.set_text(first.clone());
    let first_id = send(&mut state);
    state.switch_room(Some("big2"));
    state.set_writable(true);
    state.set_text("b".repeat(2 * 1024 * 1024));
    assert_eq!(state.begin_send().err(), Some(SendError::RecoveryBudget));
    assert_eq!(state.draft.text.len(), 2 * 1024 * 1024);
    assert_eq!(state.send_failed(first_id), Ok(RecoveryTarget::Inactive));
    state.switch_room(Some("big"));
    assert_eq!(state.draft.text, first);
}

#[test]
fn begin_send_refuses_oversized_recovery_before_dispatch() {
    let mut state = authoring("a", "r");
    let huge = "z".repeat(DRAFT_BUDGET + 1);
    state
        .set_text_and_selection(huge.clone(), Selection::collapsed(1))
        .unwrap();
    assert_eq!(state.begin_send().err(), Some(SendError::RecoveryBudget));
    assert_eq!(state.draft.text, huge);
    assert!(state.pending.is_empty());
}

#[test]
fn failed_schedule_never_merges_into_an_immediate_send() {
    let mut state = authoring("a", "r");
    state.set_text("private until tomorrow");
    let id = state.reserve_send(true).unwrap().id;
    assert!(state.pending_text().is_none());
    state.set_text("today");
    assert_eq!(state.begin_send().err(), Some(SendError::RoomBusy));
    let Ok(RecoveryTarget::Recovery(saved)) = state.send_failed(id) else {
        panic!()
    };
    assert_eq!(
        state.recovery_text("a", saved),
        Some("private until tomorrow")
    );
    assert_eq!(state.begin_send().unwrap().text, "today");
}

#[test]
fn failed_active_send_recovers_once_and_preserves_newer_draft() {
    let mut state = authoring("a", "r");
    state.set_text("failed text");
    let id = send(&mut state);
    assert_eq!(state.draft, Draft::default());
    state
        .set_text_and_selection("newer", Selection::collapsed(2))
        .unwrap();
    let newer_reply = reply("9");
    assert!(state.set_reply(Some(newer_reply.clone())));
    state.set_silent(true);
    assert_eq!(state.send_failed(id), Ok(RecoveryTarget::Active));
    assert_eq!(state.draft.text, "failed text\nnewer");
    assert_eq!(state.draft.selection, Selection::collapsed(14));
    assert_eq!(state.draft.reply, Some(newer_reply));
    assert!(state.draft.silent);
    assert_eq!(state.send_failed(id), Err(RecoveryError::Stale));
    assert_eq!(state.draft.text, "failed text\nnewer");
}

#[test]
fn failed_send_without_newer_draft_restores_text_at_end_and_keeps_no_reply() {
    let mut state = authoring("a", "r");
    assert!(state.set_reply(Some(reply("7"))));
    state.set_text("hi");
    let id = send(&mut state);
    assert_eq!(state.send_failed(id), Ok(RecoveryTarget::Active));
    assert_eq!(
        (state.draft.text.as_str(), state.draft.selection),
        ("hi", Selection::collapsed(2))
    );
    assert_eq!(state.draft.reply, None);
    assert!(!state.draft.silent);
    assert_eq!(state.send_failed(id), Err(RecoveryError::Stale));
}

#[test]
fn failed_send_in_inactive_room_merges_with_that_draft_only() {
    let mut state = authoring("a", "r1");
    state.set_text("first");
    let first = send(&mut state);
    state.switch_room(Some("r2"));
    state.set_writable(true);
    state
        .set_text_and_selection("r2 draft", Selection::collapsed(4))
        .unwrap();
    assert!(state.set_reply(Some(reply("2"))));
    state.switch_room(Some("r1"));
    state.set_writable(true);
    state.set_text_and_selection("newer", sel(1, 3)).unwrap();
    assert!(state.set_reply(Some(reply("5"))));
    state.set_silent(true);
    state.switch_room(Some("r2"));
    state.set_writable(true);
    assert_eq!(state.send_failed(first), Ok(RecoveryTarget::Inactive));
    assert_eq!(state.draft.text, "r2 draft");
    assert_eq!(state.draft.reply, Some(reply("2")));
    state.switch_room(Some("r1"));
    state.set_writable(true);
    assert_eq!(state.draft.text, "first\nnewer");
    assert_eq!(state.draft.selection, sel(7, 9));
    assert_eq!(state.draft.reply, Some(reply("5")));
    assert!(state.draft.silent);
    assert_eq!(state.send_failed(first), Err(RecoveryError::Stale));
}

#[test]
fn revoked_send_keeps_its_reservation_even_when_the_new_draft_will_not_fit() {
    let mut state = authoring("a", "r");
    state
        .insert_recovery(
            &DraftKey::new("a", "lost"),
            "x".repeat(3 * 1024 * 1024),
            sel(0, 0),
            false,
            RecoveryKind::Draft,
        )
        .unwrap();
    state.set_text("unconfirmed");
    let id = send(&mut state);
    state.set_text("n".repeat(2 * 1024 * 1024));
    let Ok(RecoveryTarget::Recovery(saved)) = state.recover_failed_send(id, &["r".to_owned()])
    else {
        panic!()
    };
    assert_eq!(state.evacuate_room("a", "r", RecoveryKind::Draft).lost, 1);
    assert_eq!(state.recovery_text("a", saved), Some("unconfirmed"));
    assert!(!state.discard_recovery("b", saved));
    assert!(state.discard_recovery("a", saved));
    assert!(!state.discard_recovery("a", saved));
    assert_eq!(state.recovery_count("a"), 1);
}

#[test]
fn inactive_recovery_checks_total_cache_cost_before_merging() {
    let mut cache = DraftCache::default();
    let key = DraftKey::new("a", "r");
    for r in ["r", "s"] {
        assert!(cache.put(
            DraftKey::new("a", r),
            Draft {
                text: "x".repeat(DRAFT_BUDGET / 2 - 10),
                ..Default::default()
            }
        ));
    }
    let before = cache.cost;
    assert!(
        cache
            .recover_in_place(&key, &"z".repeat(30), false)
            .is_err()
    );
    assert_eq!(cache.cost, before);
    assert_eq!(cache.take(&key).unwrap().text.len(), DRAFT_BUDGET / 2 - 10);
}

#[test]
fn failed_send_recovery_is_bounded_without_overwriting_newer_draft() {
    let mut state = authoring("a", "r");
    state.set_text("small");
    let id = send(&mut state);
    let larger_than_budget = "y".repeat(DRAFT_BUDGET);
    state
        .set_text_and_selection(larger_than_budget.clone(), Selection::collapsed(3))
        .unwrap();
    let recovery = match state.send_failed(id) {
        Ok(RecoveryTarget::Recovery(id)) => id,
        other => panic!("unexpected recovery result: {other:?}"),
    };
    let info = state
        .recovery_info("a", recovery)
        .expect("recovery metadata");
    assert_eq!(
        (info.room.as_str(), info.kind),
        ("r", RecoveryKind::FailedSend)
    );
    assert_eq!(state.recovery_text("a", recovery), Some("small"));
    assert_eq!(state.draft.text, larger_than_budget);
    assert_eq!(state.draft.selection, Selection::collapsed(3));
    assert_eq!(
        state.restore_recovery("a", recovery, "r"),
        Err(RecoveryError::CannotRestore)
    );
    assert_eq!(state.recovery_text("a", recovery), Some("small"));
    assert_eq!(state.send_failed(id), Err(RecoveryError::Stale));

    let mut state = authoring("a", "r1");
    state.set_text("failed");
    let id = send(&mut state);
    state.switch_room(Some("r2"));
    state.switch_room(Some("r1"));
    state.set_writable(true);
    let almost_full = "n".repeat(DRAFT_BUDGET - 3);
    state
        .set_text_and_selection(almost_full.clone(), Selection::collapsed(4))
        .unwrap();
    state.switch_room(Some("r2"));
    let recovery = match state.send_failed(id) {
        Ok(RecoveryTarget::Recovery(id)) => id,
        other => panic!("unexpected recovery result: {other:?}"),
    };
    let info = state
        .recovery_info("a", recovery)
        .expect("recovery metadata");
    assert_eq!(
        (info.room.as_str(), info.kind),
        ("r1", RecoveryKind::FailedSend)
    );
    assert_eq!(state.recovery_text("a", recovery), Some("failed"));
    state.switch_room(Some("r1"));
    state.set_writable(true);
    assert_eq!(state.draft.text, almost_full);
    assert_eq!(state.draft.selection, Selection::collapsed(4));
    assert_eq!(state.send_failed(id), Err(RecoveryError::Stale));
}

#[test]
fn account_switch_preserves_outgoing_pending_text() {
    let mut state = authoring("a", "r1");
    state.set_text("a pending");
    let id = send(&mut state);
    let outcome = state.sign_in("b");
    assert_eq!(outcome.recovered_sends, 1);
    assert!(outcome.unrecovered_sends.is_empty());
    assert_eq!(state.account.as_deref(), Some("b"));
    assert_eq!(state.send_failed(id), Err(RecoveryError::Stale));
    state.sign_in("a");
    state.switch_room(Some("r1"));
    state.set_writable(true);
    assert_eq!(state.draft.text, "a pending");
    assert_eq!(state.draft.selection, Selection::collapsed(9));
}

#[test]
fn auth_failure_restores_all_unconfirmed_text_merges_newer_and_scrubs_quotes() {
    let mut state = authoring("a", "r1");
    state.set_focus(true);
    state
        .set_text_and_selection("r1 first @bo", Selection::collapsed(12))
        .unwrap();
    assert!(state.set_reply(Some(reply("7"))));
    state.set_silent(true);
    let first = send(&mut state);
    state.set_text_and_selection("r1 newer", sel(0, 3)).unwrap();
    assert!(state.set_reply(Some(reply("8"))));
    state.set_silent(true);

    state.switch_room(Some("r2"));
    state.set_writable(true);
    state.set_focus(true);
    state
        .set_text_and_selection("r2 pending", Selection::collapsed(10))
        .unwrap();
    assert!(state.set_reply(Some(reply("9"))));
    let second = send(&mut state);
    state
        .set_text_and_selection("r2 newer @bo", Selection::collapsed(12))
        .unwrap();
    let request = state.begin_mention_request().unwrap();

    let outcome = state.auth_failed();
    assert_eq!(outcome.recovered_sends, 2);
    assert!(outcome.unrecovered_sends.is_empty());
    assert_eq!(outcome.unrestored_active, None);
    assert_eq!(state.account, None);
    assert_eq!(state.room(), None);
    assert_eq!(state.draft, Draft::default());
    assert!(!state.writable && !state.focused);
    assert!(state.pending.is_empty());
    assert!(!state.accept_mention_response(&request, [candidate("bob")]));
    assert_eq!(state.send_failed(first), Err(RecoveryError::Stale));
    assert_eq!(state.send_failed(second), Err(RecoveryError::Stale));
    assert_eq!(state.auth_failed(), SessionOutcome::default());

    state.sign_in("a");
    state.switch_room(Some("r1"));
    state.set_writable(true);
    assert_eq!(state.draft.text, "r1 first @bo\nr1 newer");
    assert_eq!(state.draft.selection, sel(13, 16));
    assert_eq!(state.draft.reply, None);
    assert!(state.draft.silent);

    state.switch_room(Some("r2"));
    state.set_writable(true);
    assert_eq!(state.draft.text, "r2 pending\nr2 newer @bo");
    assert_eq!(state.draft.selection, Selection::collapsed(23));
    assert_eq!(state.draft.reply, None);
}

#[test]
fn auth_failure_surfaces_size_failures_without_evicting_newer_drafts() {
    let mut state = authoring("a", "r2");
    state.set_text("old");
    let pending = send(&mut state);
    state.switch_room(Some("r1"));
    state.switch_room(Some("r2"));
    state.set_writable(true);
    let newer = "n".repeat(DRAFT_BUDGET - 3);
    state
        .set_text_and_selection(newer.clone(), Selection::collapsed(4))
        .unwrap();
    state.switch_room(Some("r1"));
    state.set_writable(true);
    state
        .set_text_and_selection("r1 active", Selection::collapsed(2))
        .unwrap();

    let outcome = state.auth_failed();
    assert_eq!(outcome.recovered_sends, 1);
    assert!(outcome.unrecovered_sends.is_empty());
    assert_eq!(outcome.unrestored_active, None);
    assert_eq!(outcome.exceptional, 2);
    assert_eq!(state.recovery_usage().1, 2);
    let _ = pending;

    state.sign_in("a");
    state.switch_room(Some("r2"));
    state.set_writable(true);
    assert_eq!(state.draft.text, newer);
    assert_eq!(state.draft.selection, Selection::collapsed(4));
    let r2_entry = state
        .recoveries("a")
        .into_iter()
        .find(|info| info.room == "r2")
        .expect("r2 pending preserved in recovery");
    assert_eq!(state.recovery_text("a", r2_entry.id), Some("old"));
    assert_eq!(
        state.restore_recovery("a", r2_entry.id, "r2"),
        Err(RecoveryError::CannotRestore)
    );
    state.switch_room(Some("r1"));
    state.set_writable(true);
    assert_eq!(state.draft, Draft::default());
    let r1_entry = state
        .recoveries("a")
        .into_iter()
        .find(|info| info.room == "r1")
        .expect("active draft preserved in recovery");
    assert_eq!(state.recovery_text("a", r1_entry.id), Some("r1 active"));
    assert_eq!(
        state.restore_recovery("a", r1_entry.id, "r1"),
        Ok(RecoveryTarget::Active)
    );
    assert_eq!(state.draft.text, "r1 active");
    assert_eq!(state.draft.selection, Selection::collapsed(2));
    assert!(state.recoveries("a").iter().all(|info| info.room != "r1"));
    assert_eq!(
        state.restore_recovery("a", r1_entry.id, "r1"),
        Err(RecoveryError::Stale)
    );
}

#[test]
fn failed_send_inactive_full_cache_does_not_evict_and_returns_payload_once() {
    let mut state = authoring("a", "r1");
    state.set_text("pending payload");
    let id = send(&mut state);
    state.switch_room(Some("r2"));
    state.set_writable(true);
    state.set_text("r2 newer");
    for index in 0..256 {
        assert!(state.drafts.put(
            DraftKey::new("a", format!("f{index}")),
            Draft {
                text: "f".into(),
                ..Default::default()
            },
        ));
    }
    assert_eq!(state.drafts.entries.len(), 256);
    assert_eq!(state.drafts.cost, DRAFT_BUDGET);

    let recovery = match state.send_failed(id) {
        Ok(RecoveryTarget::Recovery(id)) => id,
        other => panic!("unexpected recovery result: {other:?}"),
    };
    assert_eq!(state.recovery_text("a", recovery), Some("pending payload"));
    assert_eq!(state.draft.text, "r2 newer");
    assert_eq!(state.drafts.entries.len(), 256);
    assert_eq!(state.drafts.cost, DRAFT_BUDGET);
    for index in [0, 1, 128, 255] {
        assert!(
            state
                .drafts
                .find(&DraftKey::new("a", format!("f{index}")))
                .is_some()
        );
    }
    assert!(state.drafts.find(&DraftKey::new("a", "r1")).is_none());
    assert_eq!(state.send_failed(id), Err(RecoveryError::Stale));
    assert_eq!(
        state.restore_recovery("a", recovery, "r2"),
        Err(RecoveryError::Stale)
    );
}

#[test]
fn debug_output_redacts_user_text_and_identifiers() {
    let mut state = authoring("acct-SENTINEL", "room-SENTINEL");
    state.set_focus(true);
    let mention_text = "@query-SENTINEL";
    state
        .set_text_and_selection(mention_text, Selection::collapsed(mention_text.len()))
        .unwrap();
    let mention_request = state.begin_mention_request().expect("mention query");
    state
        .set_text_and_selection("body-SENTINEL", Selection::collapsed(1))
        .unwrap();
    assert!(state.set_reply(Some(reply("reply-SENTINEL"))));
    let send_request = state.begin_send().expect("send accepted");

    let draft_value = Draft {
        text: "body-SENTINEL".into(),
        selection: Selection::collapsed(1),
        reply: Some(reply("reply-SENTINEL")),
        silent: true,
    };
    let reply_value = reply("reply-SENTINEL");
    let edited = EditedText {
        text: "body-SENTINEL".into(),
        selection: Selection::default(),
    };
    let unrecovered = UnrecoveredSend {
        id: send_request.id,
        room: "room-SENTINEL".into(),
        text: "body-SENTINEL".into(),
    };
    let candidate_value = MentionCandidate {
        id: "mention-SENTINEL".into(),
        mention_id: Some("mid-SENTINEL".into()),
        label: Some("label-SENTINEL".into()),
    };
    let suggestion_value = MentionSuggestion {
        id: "mention-SENTINEL".into(),
        label: "label-SENTINEL".into(),
    };
    let key_value = DraftKey::new("acct-SENTINEL", "room-SENTINEL");
    let mut cache_value = DraftCache::default();
    assert!(cache_value.put(key_value.clone(), draft_value.clone()));
    let outcome_value = SessionOutcome {
        recovered_sends: 1,
        unrecovered_sends: vec![unrecovered.clone()],
        unrestored_active: Some(draft_value.clone()),
        ..Default::default()
    };
    let error_value = RecoveryError::TooLarge(unrecovered.clone());
    let combined = format!(
        "{state:?} {mention_request:?} {send_request:?} {draft_value:?} {reply_value:?} \
         {edited:?} {unrecovered:?} {candidate_value:?} {suggestion_value:?} {key_value:?} \
         {cache_value:?} {outcome_value:?} {error_value:?}"
    );
    for leak in [
        "SENTINEL", "acct-", "room-", "body-", "reply-", "label-", "query-", "mention-", "mid-",
    ] {
        assert!(!combined.contains(leak), "debug leaked {leak}: {combined}");
    }
}

#[test]
fn sign_out_purges_only_that_account_and_cancels_work() {
    let mut state = authoring("a", "r1");
    state.set_text("draft a");
    state.switch_room(Some("r2"));
    state.set_writable(true);
    state.set_text("pending a");
    let id = send(&mut state);
    state.drafts.put(
        DraftKey::new("b", "keep"),
        Draft {
            text: "keep b".into(),
            ..Default::default()
        },
    );
    state.sign_out();
    assert_eq!(state.account, None);
    assert_eq!(state.room(), None);
    assert_eq!(state.draft, Draft::default());
    assert!(!state.writable && !state.focused);
    assert!(state.pending.is_empty());
    assert!(
        state
            .drafts
            .entries
            .iter()
            .all(|entry| entry.key.account == "b")
    );
    assert_eq!(state.send_failed(id), Err(RecoveryError::Stale));
    state.sign_in("a");
    state.switch_room(Some("r1"));
    assert_eq!(state.draft, Draft::default());
    state.switch_room(Some("r2"));
    assert_eq!(state.draft, Draft::default());
}

#[test]
fn silent_failed_send_restores_choice_only_without_newer_draft() {
    let mut state = authoring("a", "r");
    state.set_text("quiet");
    state.set_silent(true);
    let id = send(&mut state);
    assert_eq!(state.send_failed(id), Ok(RecoveryTarget::Active));
    assert_eq!(state.draft.text, "quiet");
    assert!(state.draft.silent);

    state.set_text("quiet two");
    state.set_silent(true);
    let id = send(&mut state);
    state.set_text("newer loud");
    state.set_silent(false);
    assert!(state.set_reply(Some(reply("9"))));
    assert_eq!(state.send_failed(id), Ok(RecoveryTarget::Active));
    assert_eq!(state.draft.text, "quiet two\nnewer loud");
    assert!(!state.draft.silent);
    assert_eq!(state.draft.reply, Some(reply("9")));
}

#[test]
fn preedit_send_failure_diverts_to_recovery_and_defers_restore() {
    let mut state = authoring("a", "r");
    state.set_text("sent during ime");
    state.set_silent(true);
    let id = send(&mut state);
    state
        .set_text_and_selection("committed newer", sel(2, 5))
        .unwrap();
    state.set_silent(false);
    assert!(state.set_reply(Some(reply("7"))));
    state.set_preedit(true);
    let recovery = match state.send_failed(id) {
        Ok(RecoveryTarget::Recovery(id)) => id,
        other => panic!("expected preedit diversion to recovery, got {other:?}"),
    };
    assert_eq!(state.draft.text, "committed newer");
    assert_eq!(state.draft.selection, sel(2, 5));
    assert!(!state.draft.silent);
    assert_eq!(state.draft.reply, Some(reply("7")));
    assert_eq!(state.recovery_text("a", recovery), Some("sent during ime"));
    assert_eq!(
        state.restore_recovery("a", recovery, "r"),
        Err(RecoveryError::PreeditActive)
    );
    assert_eq!(state.recovery_text("a", recovery), Some("sent during ime"));
    state.set_preedit(false);
    assert_eq!(
        state.restore_recovery("a", recovery, "r"),
        Ok(RecoveryTarget::Active)
    );
    assert_eq!(state.draft.text, "sent during ime\ncommitted newer");
    assert_eq!(state.draft.reply, Some(reply("7")));
    assert!(!state.draft.silent);
    assert_eq!(
        state.restore_recovery("a", recovery, "r"),
        Err(RecoveryError::Stale)
    );

    // A preedit failure with no newer draft adopts the failed send's silent
    // choice when later restored into an empty draft.
    let mut quiet = authoring("a", "r");
    quiet.set_text("quiet preedit");
    quiet.set_silent(true);
    let id = send(&mut quiet);
    quiet.set_preedit(true);
    let recovery = match quiet.send_failed(id) {
        Ok(RecoveryTarget::Recovery(id)) => id,
        other => panic!("expected recovery, got {other:?}"),
    };
    assert_eq!(quiet.draft, Draft::default());
    quiet.set_preedit(false);
    assert_eq!(
        quiet.restore_recovery("a", recovery, "r"),
        Ok(RecoveryTarget::Active)
    );
    assert_eq!(quiet.draft.text, "quiet preedit");
    assert!(quiet.draft.silent);
    assert_eq!(quiet.draft.reply, None);
}

#[test]
fn lru_eviction_moves_displaced_draft_to_recovery_and_accounts_loss() {
    let mut state = authoring("a", "r1");
    state.set_text("outgoing");
    for index in 0..256 {
        assert!(state.drafts.put(
            DraftKey::new("a", format!("f{index}")),
            Draft {
                text: format!("filler-{index}"),
                ..Default::default()
            },
        ));
    }
    assert_eq!(state.drafts.entries.len(), 256);
    let outcome = state.switch_room(Some("r2"));
    assert!(outcome.changed);
    assert!(outcome.discarded_inactive_drafts);
    assert_eq!(outcome.displaced_drafts, 1);
    assert!(outcome.displaced_bytes > 0);
    assert_eq!(outcome.displaced_recovered, 1);
    assert_eq!(outcome.displaced_lost, 0);
    let recoveries = state.recoveries("a");
    assert_eq!(recoveries.len(), 1);
    assert_eq!(recoveries[0].kind, RecoveryKind::DisplacedDraft);
    let text = state
        .recovery_text("a", recoveries[0].id)
        .expect("displaced text");
    assert!(text.starts_with("filler-"));
    assert_eq!(state.draft.text, "");
}

#[test]
fn bounded_recovery_never_evicts_and_reserves_pending_send_capacity() {
    let mut state = authoring("a", "r");
    let large = "x".repeat(DRAFT_BUDGET - 4);
    state.set_text(large.clone());
    let id = send(&mut state);
    state.set_preedit(true);
    let recovery = match state.send_failed(id) {
        Ok(RecoveryTarget::Recovery(id)) => id,
        other => panic!("expected recovery, got {other:?}"),
    };
    state.set_preedit(false);
    assert_eq!(state.recovery_text("a", recovery), Some(large.as_str()));
    let (bytes, entries) = state.recovery_usage();
    assert!(bytes <= RECOVERY_BUDGET);
    assert_eq!(entries, 1);
    state.set_text("second message");
    assert_eq!(state.begin_send().err(), Some(SendError::RecoveryBudget));
    assert_eq!(state.draft.text, "second message");
    assert_eq!(state.recovery_text("a", recovery), Some(large.as_str()));

    let mut entries_state = authoring("a", "r");
    let mut expected_bytes = 0;
    for index in 0..MAX_RECOVERY_ENTRIES {
        let room = format!("room{index}");
        let text = format!("message {index}");
        expected_bytes += "a".len() + room.len() + text.len();
        entries_state
            .insert_recovery(
                &DraftKey::new("a", &room),
                text,
                Selection::collapsed(4),
                false,
                RecoveryKind::FailedSend,
            )
            .expect("entry fits bound");
    }
    assert_eq!(
        entries_state.insert_recovery(
            &DraftKey::new("a", "overflow"),
            "no room".to_owned(),
            Selection::default(),
            false,
            RecoveryKind::FailedSend,
        ),
        Err("no room".to_owned())
    );
    assert_eq!(
        entries_state.recovery_usage(),
        (expected_bytes, MAX_RECOVERY_ENTRIES)
    );
    assert_eq!(entries_state.recoveries("a").len(), MAX_RECOVERY_ENTRIES);
    entries_state.set_text("blocked by reserved entry count");
    assert_eq!(entries_state.begin_send().err(), Some(SendError::Capacity));
    assert_eq!(entries_state.draft.text, "blocked by reserved entry count");
}

#[test]
fn recovery_preserves_identical_texts_separately_and_restores_each_once() {
    let mut state = authoring("a", "r");
    let first = state
        .insert_recovery(
            &DraftKey::new("a", "r"),
            "same text".to_owned(),
            sel(1, 4),
            true,
            RecoveryKind::FailedSend,
        )
        .unwrap();
    let second = state
        .insert_recovery(
            &DraftKey::new("a", "r"),
            "same text".to_owned(),
            sel(0, 0),
            false,
            RecoveryKind::FailedSend,
        )
        .unwrap();
    assert_ne!(first, second);
    assert_eq!(state.recovery_count("a"), 2);
    assert_eq!(
        state.restore_recovery("a", first, "r"),
        Ok(RecoveryTarget::Active)
    );
    assert_eq!(state.draft.text, "same text");
    assert_eq!(state.draft.selection, sel(1, 4));
    assert!(state.draft.silent);
    assert_eq!(state.recovery_count("a"), 1);
    assert_eq!(
        state.restore_recovery("a", first, "r"),
        Err(RecoveryError::Stale)
    );
    assert_eq!(
        state.restore_recovery("a", second, "r"),
        Ok(RecoveryTarget::Active)
    );
    assert_eq!(state.draft.text, "same text\nsame text");
    assert!(state.draft.silent);
    assert_eq!(state.recovery_count("a"), 0);
    assert_eq!(
        state.restore_recovery("a", second, "r"),
        Err(RecoveryError::Stale)
    );
}

#[test]
fn revoked_room_evacuates_active_and_cached_text_without_quotes() {
    // Active revoked room B with pending X and newer draft Y: the failed send
    // merges within B, then forced evacuation moves one quote-free payload.
    let mut state = authoring("a", "B");
    state.set_text("pending X");
    let id = send(&mut state);
    state.set_text("newer Y");
    state.set_silent(true);
    assert!(state.set_reply(Some(reply("reply-SENTINEL"))));
    assert!(state.scrub_account_replies("a", |_| false));
    assert_eq!(state.send_failed(id), Ok(RecoveryTarget::Active));
    assert_eq!(state.draft.text, "pending X\nnewer Y");
    let eviction = state.evacuate_room("a", "B", RecoveryKind::Draft);
    assert_eq!(eviction.recovered, 1);
    assert_eq!(eviction.lost, 0);
    assert_eq!(state.room(), None);
    assert_eq!(state.draft, Draft::default());
    let recoveries = state.recoveries("a");
    assert_eq!(recoveries.len(), 1);
    assert_eq!(recoveries[0].room, "B");
    let text = state.recovery_text("a", recoveries[0].id).unwrap();
    assert_eq!(text, "pending X\nnewer Y");
    let combined = format!("{state:?} {recoveries:?}");
    for leak in ["SENTINEL", "quote-", "reply-"] {
        assert!(
            !combined.contains(leak),
            "recovery leaked {leak}: {combined}"
        );
    }

    // Cached revoked room B while active A: only B's cached text is evacuated
    // and A's newer draft is never auto-merged or modified.
    state.sign_in("a");
    state.switch_room(Some("B"));
    state.set_writable(true);
    state.set_text("older cached");
    state.set_reply(Some(reply("cached-SENTINEL")));
    state.switch_room(Some("A"));
    state.set_writable(true);
    state
        .set_text_and_selection("current A text", sel(2, 8))
        .unwrap();
    let eviction = state.evacuate_room("a", "B", RecoveryKind::DisplacedDraft);
    assert_eq!(eviction.recovered, 1);
    assert_eq!(eviction.lost, 0);
    assert_eq!(state.room(), Some("A"));
    assert_eq!(state.draft.text, "current A text");
    assert_eq!(state.draft.selection, sel(2, 8));
    let list: Vec<_> = state
        .recoveries("a")
        .into_iter()
        .filter(|info| info.room == "B")
        .collect();
    let texts: Vec<&str> = list
        .iter()
        .filter_map(|info| state.recovery_text("a", info.id))
        .collect();
    assert!(texts.contains(&"older cached"));
    let combined = format!("{state:?} {list:?}");
    for leak in ["cached-SENTINEL", "cached label"] {
        assert!(
            !combined.contains(leak),
            "recovery leaked {leak}: {combined}"
        );
    }
}

#[test]
fn recovery_is_account_scoped_and_pruned_on_logout_and_retain() {
    let mut state = authoring("a", "r");
    let a_entry = state
        .insert_recovery(
            &DraftKey::new("a", "r"),
            "account a text".to_owned(),
            Selection::default(),
            false,
            RecoveryKind::FailedSend,
        )
        .unwrap();
    let b_entry = state
        .insert_recovery(
            &DraftKey::new("b", "r"),
            "account b text".to_owned(),
            Selection::default(),
            false,
            RecoveryKind::FailedSend,
        )
        .unwrap();
    assert_eq!(state.recoveries("a").len(), 1);
    assert_eq!(state.recoveries("b").len(), 1);
    assert!(state.recovery_info("a", b_entry).is_none());
    assert!(state.recovery_text("b", a_entry).is_none());

    // Auth failure retains the same account's recovery for reauthentication.
    let _ = state.auth_failed();
    assert_eq!(state.recovery_count("a"), 1);
    assert_eq!(state.recovery_count("b"), 1);
    state.sign_in("a");
    state.switch_room(Some("r"));
    assert_eq!(
        state.restore_recovery("a", a_entry, "r"),
        Ok(RecoveryTarget::Active)
    );
    assert_eq!(state.draft.text, "account a text");

    // Removing scope "b" purges only b's recovery; account a survives.
    state.sign_in("b");
    state.retain_accounts(|account| account == "a");
    assert_eq!(state.recovery_count("b"), 0);
    assert_eq!(state.recovery_count("a"), 0);

    let keep = state
        .insert_recovery(
            &DraftKey::new("a", "r"),
            "kept a".to_owned(),
            Selection::default(),
            false,
            RecoveryKind::Draft,
        )
        .unwrap();
    let drop_b = state
        .insert_recovery(
            &DraftKey::new("b", "r"),
            "dropped b".to_owned(),
            Selection::default(),
            false,
            RecoveryKind::Draft,
        )
        .unwrap();
    assert_ne!(keep, drop_b);
    state.sign_in("b");
    state.sign_out();
    assert!(state.recoveries("b").is_empty());
    assert_eq!(state.recoveries("a").len(), 1);
    assert_eq!(state.recovery_text("a", keep), Some("kept a"));
}
