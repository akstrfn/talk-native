use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

use i_slint_backend_testing::{TestingBackend, TestingBackendOptions, mock_elapsed_time};
use slint::platform::{Key, PointerEventButton, WindowEvent};
use slint::{
    ComponentHandle, LogicalPosition, LogicalSize, Model, ModelRc, SharedString, StyledText,
    VecModel,
};

use super::{Anchor, SavedPosition, Target, Viewport};
use crate::{Desktop, Post};

const FRAME: Duration = Duration::from_millis(16);

struct Frame(slint::SharedPixelBuffer<slint::Rgba8Pixel>);

impl Frame {
    fn take(ui: &Desktop) -> Self {
        Self(ui.window().take_snapshot().expect("software snapshot"))
    }

    fn diff_where(&self, other: &Self, include: impl Fn(usize) -> bool) -> usize {
        assert_eq!(self.0.size(), other.0.size());
        let left = self.0.as_slice();
        let right = other.0.as_slice();
        left.iter()
            .zip(right)
            .enumerate()
            .filter(|(index, (a, b))| a != b && include(*index))
            .count()
    }

    fn diff(&self, other: &Self) -> usize {
        self.diff_where(other, |_| true)
    }
    fn content_diff(&self, other: &Self) -> usize {
        let width = self.0.width() as usize;
        self.diff_where(other, |i| i % width < width.saturating_sub(24))
    }
    fn diff_below(&self, other: &Self, first_row: usize) -> usize {
        self.diff_where(other, |i| i / self.0.width() as usize >= first_row)
    }
}

fn assert_frames_same(left: &Frame, right: &Frame, label: &str) {
    let diff = left.diff(right);
    assert_eq!(diff, 0, "{label}: {diff} pixels changed");
}

fn assert_content_same(left: &Frame, right: &Frame, label: &str) {
    let diff = left.content_diff(right);
    assert_eq!(diff, 0, "{label}: {diff} content pixels changed");
}

fn init_platform() {
    let platform = TestingBackend::new(TestingBackendOptions {
        mock_time: true,
        threading: false,
        renderer_name: Some("software".into()),
    });
    slint::platform::set_platform(Box::new(platform)).expect("install software testing platform");
}

fn post(id: &str, lines: usize) -> Post {
    post_body(id, format!("{id} {}", "wrapped words ".repeat(lines * 8)))
}

fn post_labelled(id: &str, lines: usize, label: &str) -> Post {
    post_body(
        id,
        format!("{label} {id} {}", "wrapped words ".repeat(lines * 8)),
    )
}

fn post_body(id: &str, body: String) -> Post {
    Post {
        key: id.into(),
        author: format!("user-{id}").into(),
        initials: "U".into(),
        body: body.as_str().into(),
        stamp: "12:00".into(),
        quote: "".into(),
        quote_key: "".into(),
        reactions: ModelRc::default(),
        cards: ModelRc::default(),
        pending_poll: "".into(),
        day: "".into(),
        own: false,
        system: false,
        grouped: false,
        unread: false,
        actionable: false,
        replyable: false,
        editable: false,
    }
}

/// Variable-height synthetic rows (`lines` cycles through 1..=5).
fn rows(prefix: &str, count: usize, variant: usize) -> Vec<Post> {
    (0..count)
        .map(|i| post(&format!("{prefix}{i}"), 1 + ((i * 3 + variant) % 5)))
        .collect()
}

fn set_rows(ui: &Desktop, rows: Vec<Post>) {
    ui.set_messages(ModelRc::new(VecModel::from(rows)));
}

fn step(ui: &Desktop, duration: Duration) -> Frame {
    mock_elapsed_time(duration);
    Frame::take(ui)
}

fn desktop() -> Desktop {
    let ui = Desktop::new().expect("testing backend Desktop");
    ui.on_render_body(|body| StyledText::from_plain_text(&body));
    ui
}

fn desktop_with_model(room: &str, messages: Rc<VecModel<Post>>) -> (Desktop, Viewport) {
    let ui = desktop();
    ui.window().set_size(LogicalSize::new(1000.0, 700.0));
    ui.set_native_host(false);
    ui.set_test_active(room.into());
    ui.set_messages(ModelRc::from(messages));
    ui.show().expect("show Desktop");
    step(&ui, Duration::ZERO);
    mock_elapsed_time(FRAME);
    let viewport = Viewport::new(&ui);
    (ui, viewport)
}

fn desktop_with(room: &str, messages: Vec<Post>) -> (Desktop, Viewport) {
    desktop_with_model(room, Rc::new(VecModel::from(messages)))
}

fn after_scroll() {
    // Exercise both settle timers at frame cadence, then check the final 400ms position.
    for _ in 0..6 {
        mock_elapsed_time(FRAME);
    }
    mock_elapsed_time(FRAME * 19);
}

fn settle(viewport: &Viewport, label: &str) {
    for _ in 0..16 {
        if !viewport.pending() {
            break;
        }
        mock_elapsed_time(FRAME);
    }
    assert!(
        !viewport.pending(),
        "{label}: viewport settle did not finish"
    );
    mock_elapsed_time(Duration::ZERO);
    mock_elapsed_time(FRAME);
}

fn rendered_row_diff(ui: &Desktop, id: &str) -> usize {
    let previous = ui.get_focus_id();
    ui.set_focus_id(SharedString::new());
    let plain = Frame::take(ui);
    ui.set_focus_id(id.into());
    let marked = Frame::take(ui);
    ui.set_focus_id(previous);
    plain.diff(&marked)
}

fn type_text(ui: &Desktop, text: &str) {
    for character in text.chars() {
        let value: SharedString = character.to_string().into();
        ui.window().dispatch_event(WindowEvent::KeyPressed {
            text: value.clone(),
        });
        ui.window()
            .dispatch_event(WindowEvent::KeyReleased { text: value });
    }
}

fn row_of(id: &str) -> usize {
    id.strip_prefix('a')
        .and_then(|value| value.parse().ok())
        .expect("synthetic a row id")
}

fn wheel_at(ui: &Desktop, x: f32, y: f32, delta_y: f32) {
    let position = LogicalPosition::new(x, y);
    ui.window()
        .dispatch_event(WindowEvent::PointerMoved { position });
    ui.window().dispatch_event(WindowEvent::PointerScrolled {
        position,
        delta_x: 0.0,
        delta_y,
    });
}

fn wheel(ui: &Desktop, delta_y: f32) {
    wheel_at(ui, 500.0, 400.0, delta_y);
}

fn scrollbar_wheel(ui: &Desktop, delta_y: f32) {
    // Centre of the visible Fluent vertical scrollbar strip at a 1000px window.
    wheel_at(ui, 977.0, 400.0, delta_y);
}

fn click(ui: &Desktop, x: f32, y: f32) {
    let position = LogicalPosition::new(x, y);
    ui.window()
        .dispatch_event(WindowEvent::PointerMoved { position });
    ui.window().dispatch_event(WindowEvent::PointerPressed {
        position,
        button: PointerEventButton::Left,
    });
    mock_elapsed_time(Duration::from_millis(50));
    ui.window().dispatch_event(WindowEvent::PointerReleased {
        position,
        button: PointerEventButton::Left,
    });
}

fn assert_idle_strip_margin_noop(ui: &Desktop, label: &str) {
    let sequence = ui.get_viewport_scroll_sequence();
    let id = ui.get_viewport_anchor_id();
    let offset = ui.get_viewport_anchor_offset();
    click(ui, 978.0, 110.0);
    mock_elapsed_time(FRAME);
    assert_eq!(
        ui.get_viewport_scroll_sequence(),
        sequence,
        "{label}: idle strip margin click must not signal scroll"
    );
    assert_eq!(
        ui.get_viewport_anchor_id(),
        id,
        "{label}: idle strip margin click must not change anchor id"
    );
    assert_eq!(
        ui.get_viewport_anchor_offset(),
        offset,
        "{label}: idle strip margin click must not move geometry"
    );
}

fn message(id: &str, offset: f32) -> SavedPosition {
    SavedPosition::Message(Anchor {
        id: id.into(),
        offset,
    })
}

fn assert_anchor(ui: &Desktop, viewport: &Viewport, expected: &SavedPosition, label: &str) {
    assert_eq!(&viewport.capture(), &Some(expected.clone()), "{label}");
    if let SavedPosition::Message(anchor) = expected {
        assert!(
            rendered_row_diff(ui, &anchor.id) > 100,
            "{label}: {} must be rendered in the frame",
            anchor.id
        );
    }
}

fn scenario_warm_return_and_scrolled_anchor() {
    let (ui, viewport) = desktop_with("a", rows("a", 40, 0));

    // Different wrapped heights must produce different rendered row extents.
    let short_row = rendered_row_diff(&ui, "a0");
    let tall_row = rendered_row_diff(&ui, "a1");
    assert!(
        short_row > 100 && tall_row > short_row,
        "row heights must differ in the frame"
    );

    // Real wheel scroll leaves a partially visible, variable-height anchor.
    let sequence = ui.get_viewport_scroll_sequence();
    wheel(&ui, -500.0);
    mock_elapsed_time(Duration::from_millis(600));
    mock_elapsed_time(Duration::from_millis(600));
    mock_elapsed_time(Duration::from_millis(600));
    assert!(ui.get_viewport_scroll_sequence() > sequence);
    assert!(!ui.get_at_end());
    let Some(SavedPosition::Message(saved)) = viewport.capture() else {
        panic!("scrolled timeline must capture a visible message");
    };
    assert_ne!(saved.id, "a0");
    assert!(
        saved.offset < -0.5 && saved.offset > -1000.0,
        "wheel scroll should leave a partial offset, got {}",
        saved.offset
    );
    assert!(rendered_row_diff(&ui, &saved.id) > 100);
    let saved = SavedPosition::Message(saved);
    let row = row_of(match &saved {
        SavedPosition::Message(anchor) => anchor.id.as_str(),
        SavedPosition::Bottom => unreachable!(),
    });

    // A -> B replaces the warm model and cancels old selection work.
    ui.set_test_active("b".into());
    set_rows(&ui, rows("b", 15, 2));
    viewport.cancel();
    settle(&viewport, "room b");
    let Some(SavedPosition::Message(b_anchor)) = viewport.capture() else {
        panic!("room b must render its own rows");
    };
    assert!(b_anchor.id.starts_with('b'));

    // B -> A warm return before any response: first frame renders the anchor
    // row from the warm model, then settles on the exact captured offset.
    ui.set_test_active("a".into());
    set_rows(&ui, rows("a", 40, 0));
    let target = Target::message(saved_anchor_id(&saved), row, saved_anchor_offset(&saved));
    assert!(viewport.restore(target.clone()));
    assert!(viewport.pending());
    let first_frame = rendered_row_diff(&ui, saved_anchor_id(&saved));
    assert!(
        first_frame > 100,
        "warm return first frame must not be blank"
    );
    settle(&viewport, "warm return a");
    assert_anchor(&ui, &viewport, &saved, "warm return anchor");
    assert!(!ui.get_at_end(), "warm return must not jump to bottom");

    // Repeating the unchanged warm target is a visual no-op at every tick.
    let before = Frame::take(&ui);
    assert!(viewport.restore(target));
    for _ in 0..12 {
        let frame = step(&ui, FRAME);
        assert_content_same(&frame, &before, "unchanged refresh");
        if !viewport.pending() {
            break;
        }
    }
    assert!(!viewport.pending());
    assert_anchor(&ui, &viewport, &saved, "unchanged refresh keeps anchor");

    // Pinned warm return uses latest() and keeps the last message rendered.
    assert!(viewport.latest());
    settle(&viewport, "pin bottom");
    assert!(ui.get_at_end());
    assert_eq!(viewport.capture(), Some(SavedPosition::Bottom));
    assert!(rendered_row_diff(&ui, "a39") > 100);

    ui.set_test_active("b".into());
    set_rows(&ui, rows("b", 9, 1));
    viewport.cancel();
    settle(&viewport, "room b pinned");
    ui.set_test_active("a".into());
    set_rows(&ui, rows("a", 40, 0));
    assert!(viewport.latest());
    settle(&viewport, "warm pinned return");
    assert!(ui.get_at_end());
    assert!(rendered_row_diff(&ui, "a39") > 100);
}

fn saved_anchor_id(position: &SavedPosition) -> &str {
    match position {
        SavedPosition::Message(anchor) => anchor.id.as_str(),
        SavedPosition::Bottom => unreachable!(),
    }
}

fn saved_anchor_offset(position: &SavedPosition) -> f32 {
    match position {
        SavedPosition::Message(anchor) => anchor.offset,
        SavedPosition::Bottom => unreachable!(),
    }
}

fn scenario_oversized_pinned_row() {
    let mut messages = rows("a", 20, 0);
    messages.push(post("huge", 30));
    let (ui, viewport) = desktop_with("a", messages);
    assert!(viewport.latest());
    settle(&viewport, "oversized latest");
    assert!(
        ui.get_at_end(),
        "latest must align the oversized row bottom"
    );
    assert_eq!(viewport.capture(), Some(SavedPosition::Bottom));
    assert_eq!(ui.get_viewport_anchor_id().as_str(), "huge");
    assert!(
        ui.get_viewport_anchor_offset() < -100.0,
        "oversized row top must be above the viewport, got {}",
        ui.get_viewport_anchor_offset()
    );
    assert!(rendered_row_diff(&ui, "huge") > 1000);

    let before = Frame::take(&ui);
    assert!(viewport.latest());
    for _ in 0..12 {
        let frame = step(&ui, FRAME);
        assert_content_same(&frame, &before, "unchanged pinned refresh");
        if !viewport.pending() {
            break;
        }
    }
    assert!(!viewport.pending());
    assert!(ui.get_at_end());
}

fn scenario_prepend_edit_and_shrunk_anchor() {
    let base = rows("a", 40, 0);
    let (ui, viewport) = desktop_with("a", base.clone());
    let saved = message("a13", -137.0);
    let target = Target::message("a13", 13, -137.0);
    assert!(viewport.restore(target.clone()));
    settle(&viewport, "initial anchor");
    assert_anchor(&ui, &viewport, &saved, "initial tall anchor");
    assert!(!ui.get_at_end());

    // Prepend older rows: the presenter supplies the shifted row index.
    let mut prepended = rows("old", 10, 4);
    prepended.extend(base.clone());
    set_rows(&ui, prepended.clone());
    let prepended_target = Target::message("a13", 23, -137.0);
    assert!(viewport.restore(prepended_target.clone()));
    settle(&viewport, "prepend");
    assert_anchor(&ui, &viewport, &saved, "prepend keeps anchor");
    assert!(!ui.get_at_end());

    // Edit a row above the anchor: its height changes, anchor stays exact.
    let mut edited = prepended.clone();
    edited[15] = post("a5", 8);
    set_rows(&ui, edited.clone());
    assert!(viewport.restore(prepended_target.clone()));
    settle(&viewport, "edit above");
    assert_anchor(&ui, &viewport, &saved, "edit above keeps anchor");

    // Shrink the anchor row: the old offset no longer fits safely. The same
    // message must remain visible (clamped to at least one pixel).
    let mut shrunk = edited.clone();
    shrunk[23] = post("a13", 1);
    set_rows(&ui, shrunk.clone());
    assert!(viewport.restore(Target::message("a13", 23, -137.0)));
    settle(&viewport, "edit anchor shrink");
    let Some(SavedPosition::Message(shrunk_anchor)) = viewport.capture() else {
        panic!("shrunk anchor must remain captured");
    };
    assert_eq!(shrunk_anchor.id.as_str(), "a13");
    assert!(
        shrunk_anchor.offset > -137.0 && shrunk_anchor.offset <= 0.0,
        "shrunk row offset must clamp, got {}",
        shrunk_anchor.offset
    );
    assert!(rendered_row_diff(&ui, "a13") > 100);

    // An old key that no longer matches the supplied row is rejected.
    let mut without_a13 = shrunk;
    without_a13.remove(23);
    set_rows(&ui, without_a13);
    mock_elapsed_time(FRAME);
    mock_elapsed_time(FRAME);
    let before = viewport.capture();
    let frame_before = Frame::take(&ui);
    assert!(!viewport.restore(Target::message("a13", 23, -50.0)));
    assert!(!viewport.pending());
    assert_eq!(viewport.capture(), before);
    mock_elapsed_time(FRAME);
    assert_eq!(viewport.capture(), before);
    assert_content_same(&Frame::take(&ui), &frame_before, "rejected old key");
}

fn scenario_stale_callbacks_scroll_cancel_clear_and_detach() {
    let base = rows("a", 40, 0);
    let (ui, viewport) = desktop_with("a", base.clone());
    let target = Target::message("a13", 13, -137.0);
    assert!(viewport.restore(target.clone()));
    settle(&viewport, "stale setup");
    let saved = message("a13", -137.0);
    assert_anchor(&ui, &viewport, &saved, "stale setup anchor");

    // A pending restore must not undo a newer user scroll.
    assert!(viewport.restore(target.clone()));
    let sequence = ui.get_viewport_scroll_sequence();
    wheel(&ui, 120.0);
    assert!(ui.get_viewport_scroll_sequence() > sequence);
    settle(&viewport, "scroll supersedes restore");
    assert!(!viewport.pending());
    let after_scroll = viewport.capture();
    assert_ne!(
        after_scroll,
        Some(saved.clone()),
        "stale restore reset user scroll"
    );

    // A pending pinned-bottom restore must not steal a later user scroll either.
    assert!(viewport.restore(Target::message("a13", 13, -137.0)));
    settle(&viewport, "re-anchor before latest scroll");
    assert_anchor(&ui, &viewport, &saved, "re-anchor before latest scroll");
    assert!(viewport.latest());
    assert!(viewport.pending());
    let sequence = ui.get_viewport_scroll_sequence();
    wheel(&ui, 120.0);
    assert!(ui.get_viewport_scroll_sequence() > sequence);
    settle(&viewport, "latest superseded by scroll");
    assert!(!viewport.pending());
    assert!(
        !ui.get_at_end(),
        "stale latest restored bottom over user scroll"
    );

    // Re-anchor, then cancel on selection/account replacement.
    assert!(viewport.restore(Target::message("a13", 13, -137.0)));
    settle(&viewport, "re-anchor before cancel");
    assert_anchor(&ui, &viewport, &saved, "re-anchor");
    assert!(viewport.restore(Target::message("a10", 10, -20.0)));
    assert!(viewport.pending());
    viewport.cancel();
    assert!(!viewport.pending());
    let after_cancel = viewport.capture();
    mock_elapsed_time(FRAME);
    assert_eq!(viewport.capture(), after_cancel);
    assert_eq!(after_cancel, Some(saved.clone()));

    // A newer selection target supersedes an older pending callback.
    assert!(viewport.restore(Target::message("a10", 10, -20.0)));
    assert!(viewport.pending());
    let mut b = rows("b", 20, 1);
    b[5] = post("b5", 4);
    ui.set_test_active("b".into());
    set_rows(&ui, b.clone());
    let b_target = Target::message("b5", 5, -20.0);
    assert!(viewport.restore(b_target.clone()));
    settle(&viewport, "newer selection");
    assert_anchor(
        &ui,
        &viewport,
        &message("b5", -20.0),
        "newer selection anchor",
    );
    assert!(!viewport.restore(Target::message("a13", 13, -137.0)));
    assert_eq!(viewport.capture(), Some(message("b5", -20.0)));

    // Clearing the model aborts a pending old-key restore; capture is empty.
    assert!(viewport.restore(Target::message("b5", 5, -20.0)));
    let _ = viewport.restore(Target::message("b6", 6, -10.0));
    set_rows(&ui, Vec::new());
    settle(&viewport, "clear model");
    assert!(!viewport.pending());
    assert_eq!(viewport.capture(), None);

    // Replacement model with the same row count but different ids aborts a
    // stale pending anchor instead of scrolling to the wrong message.
    set_rows(&ui, b.clone());
    settle(&viewport, "restore room b after clear");
    assert!(viewport.restore(b_target.clone()));
    settle(&viewport, "anchor b before replacement");
    assert_anchor(
        &ui,
        &viewport,
        &message("b5", -20.0),
        "b anchor before replacement",
    );
    assert!(viewport.restore(Target::message("b5", 5, -20.0)));
    assert!(viewport.pending());
    let mut c = rows("c", 20, 2);
    c[5] = post("c5", 4);
    set_rows(&ui, c);
    settle(&viewport, "replace model without cancel");
    let Some(SavedPosition::Message(anchor)) = viewport.capture() else {
        panic!("replacement rows must render");
    };
    assert!(anchor.id.starts_with('c'), "stale b anchor won: {anchor:?}");
    assert!(!viewport.pending());

    // A cold restore immediately brings a clipped row into view. Establish
    // that geometry first so this check isolates the pending alignment timer.
    ui.invoke_reveal_row(6);
    mock_elapsed_time(FRAME);
    mock_elapsed_time(FRAME);
    let before_id = ui.get_viewport_anchor_id();
    let before_offset = ui.get_viewport_anchor_offset();
    assert_ne!(viewport.capture(), Some(message("c6", -30.0)));
    assert!(viewport.restore(Target::message("c6", 6, -30.0)));
    assert!(viewport.pending());
    drop(viewport);
    mock_elapsed_time(FRAME);
    mock_elapsed_time(FRAME);
    assert_eq!(ui.get_viewport_anchor_id(), before_id);
    assert_eq!(ui.get_viewport_anchor_offset(), before_offset);

    // Detaching the window/controller while work is pending must be safe and
    // stop further timer callbacks.
    let (ui2, viewport2) = desktop_with("d", rows("d", 12, 0));
    let _ = viewport2.latest();
    settle(&viewport2, "detach setup");
    assert!(viewport2.restore(Target::message("d5", 5, -20.0)));
    assert!(viewport2.pending());
    viewport2.cancel();
    drop(ui2);
    mock_elapsed_time(Duration::from_millis(100));
    assert!(!viewport2.pending());
}

fn scenario_live_model_mutations_and_latent_reveal() {
    let model = Rc::new(VecModel::from(rows("a", 40, 0)));
    let (ui, viewport) = desktop_with_model("a", model.clone());
    let anchor = message("a13", -137.0);
    let target = Target::message("a13", 13, -137.0);
    assert!(viewport.restore(target.clone()));
    settle(&viewport, "live model setup");
    assert_anchor(&ui, &viewport, &anchor, "live model setup anchor");
    let baseline = Frame::take(&ui);

    // In-place prepend through the same model: row_added notifications.
    for (index, row) in rows("old", 10, 4).into_iter().enumerate() {
        model.insert(index, row);
    }
    assert_eq!(model.row_count(), 50);
    let prepended_frame = step(&ui, FRAME);
    assert!(
        prepended_frame.diff(&baseline) > 100,
        "prepend must render shifted rows before the anchor is restored"
    );
    let prepended_target = Target::message("a13", 23, -137.0);
    assert!(viewport.restore(prepended_target.clone()));
    settle(&viewport, "live prepend");
    assert_anchor(&ui, &viewport, &anchor, "live prepend anchor");
    assert_content_same(&Frame::take(&ui), &baseline, "live prepend frame");

    // In-place row_changed above the anchor changes the rendered geometry.
    model.set_row_data(22, post_labelled("a12", 9, "edited-above"));
    mock_elapsed_time(FRAME);
    let edited_frame = step(&ui, FRAME);
    assert!(
        edited_frame.diff(&baseline) > 100,
        "an edited row above the anchor must shift the rendered anchor"
    );
    assert!(viewport.restore(prepended_target.clone()));
    settle(&viewport, "live update above");
    assert_anchor(&ui, &viewport, &anchor, "live update above anchor");
    assert_content_same(&Frame::take(&ui), &baseline, "live update above frame");

    // In-place row_removed near the anchor shifts its row index.
    model.remove(22);
    model.remove(21);
    assert_eq!(model.row_count(), 48);
    mock_elapsed_time(FRAME);
    let removed_frame = step(&ui, FRAME);
    assert!(
        removed_frame.diff(&baseline) > 100,
        "removing rows near the anchor must shift the rendered anchor"
    );
    let removed_target = Target::message("a13", 21, -137.0);
    assert!(viewport.restore(removed_target.clone()));
    settle(&viewport, "live removal");
    assert_anchor(&ui, &viewport, &anchor, "live removal anchor");
    assert_content_same(&Frame::take(&ui), &baseline, "live removal frame");

    // Clear the same model to empty (reset) and repopulate it (row_added).
    model.clear();
    mock_elapsed_time(FRAME);
    let empty_frame = Frame::take(&ui);
    assert_eq!(ui.get_messages().row_count(), 0);
    assert_eq!(
        viewport.capture(),
        None,
        "empty timeline captures no anchor"
    );
    assert!(!viewport.restore(removed_target.clone()));
    assert!(!viewport.pending());
    assert!(
        empty_frame.diff(&baseline) > 100,
        "cleared timeline must render an empty frame"
    );
    model.extend(rows("a", 40, 0));
    mock_elapsed_time(FRAME);
    assert!(
        viewport.capture().is_some(),
        "repopulated model must render rows again"
    );
    let repopulated_target = Target::message("a13", 13, -137.0);
    assert!(viewport.restore(repopulated_target.clone()));
    settle(&viewport, "live repopulate");
    assert_anchor(&ui, &viewport, &anchor, "live repopulate anchor");
    assert_content_same(&Frame::take(&ui), &baseline, "live repopulate frame");

    // Same-model reset with coincident ids but different row sizes and text,
    // while a previous restore is pending; presenter cancels then reveals.
    assert!(viewport.restore(repopulated_target.clone()));
    assert!(viewport.pending());
    let reset_rows: Vec<Post> = (0..40)
        .map(|i| post_labelled(&format!("a{i}"), 1 + ((i * 2 + 1) % 7), "reset"))
        .collect();
    model.set_vec(reset_rows);
    viewport.cancel();
    assert!(!viewport.pending());
    let reset_target = Target::message("a13", 13, -137.0);
    assert!(viewport.restore(reset_target.clone()));
    settle(&viewport, "live reset coincident ids");
    assert_anchor(&ui, &viewport, &anchor, "live reset coincident ids anchor");
    let reset_frame = Frame::take(&ui);
    assert!(rendered_row_diff(&ui, "a13") > 100);
    assert!(
        reset_frame.diff(&baseline) > 1000,
        "same-model reset with coincident ids must render new text and sizes"
    );

    // Pending Slint align while the target delegate is absent. The align
    // request must wait without moving the current view, then settle the
    // exact offset once the delegate returns.
    ui.invoke_align_anchor("a30".into(), -73.0);
    mock_elapsed_time(FRAME);
    assert_anchor(
        &ui,
        &viewport,
        &anchor,
        "pending align waits while its delegate is absent",
    );
    ui.invoke_reveal_row(30);
    mock_elapsed_time(FRAME);
    mock_elapsed_time(FRAME);
    assert_anchor(
        &ui,
        &viewport,
        &message("a30", -73.0),
        "pending align applied when its delegate returns",
    );

    // A pending align must not hijack a later user scroll when the target
    // delegate appears while scrolling.
    assert!(viewport.restore(reset_target.clone()));
    settle(&viewport, "before user scroll stale reveal");
    assert_anchor(&ui, &viewport, &anchor, "before user scroll anchor");
    ui.invoke_align_anchor("a4".into(), -20.0);
    mock_elapsed_time(FRAME);
    assert_anchor(&ui, &viewport, &anchor, "absent align waits before scroll");
    let sequence = ui.get_viewport_scroll_sequence();
    wheel(&ui, 2000.0);
    assert!(ui.get_viewport_scroll_sequence() > sequence);
    mock_elapsed_time(FRAME);
    mock_elapsed_time(FRAME);
    let after_scroll = viewport.capture();
    assert!(
        rendered_row_diff(&ui, "a4") > 0,
        "user scroll must bring the pending align target into the frame"
    );
    assert_ne!(
        after_scroll,
        Some(message("a4", -20.0)),
        "stale pending align hijacked the user scroll: {after_scroll:?}"
    );

    // Cancel clears a pending align; a delegate returning afterwards must
    // not scroll to the cancelled target offset.
    assert!(viewport.restore(reset_target.clone()));
    settle(&viewport, "before cancel stale reveal");
    assert_anchor(&ui, &viewport, &anchor, "before cancel stale reveal anchor");
    ui.invoke_align_anchor("a5".into(), -55.0);
    viewport.cancel();
    assert!(!viewport.pending());
    ui.invoke_reveal_row(5);
    mock_elapsed_time(FRAME);
    mock_elapsed_time(FRAME);
    let after_cancel = viewport.capture();
    assert!(
        rendered_row_diff(&ui, "a5") > 0,
        "cancelled target delegate must render after return"
    );
    assert_ne!(
        after_cancel,
        Some(message("a5", -55.0)),
        "cancelled pending align hijacked the returned delegate: {after_cancel:?}"
    );
    let Some(SavedPosition::Message(after_cancel_anchor)) = &after_cancel else {
        panic!("cancelled target must be visible: {after_cancel:?}");
    };
    assert_eq!(after_cancel_anchor.id, "a5");
    assert!(
        after_cancel_anchor.offset > -1.0,
        "cancelled reveal must leave the natural top position: {after_cancel_anchor:?}"
    );

    // Dropping the controller clears a pending align; a delegate returning
    // afterwards must not scroll to the abandoned target offset.
    assert!(viewport.restore(reset_target.clone()));
    settle(&viewport, "before drop stale reveal");
    assert_anchor(&ui, &viewport, &anchor, "before drop stale reveal anchor");
    ui.invoke_align_anchor("a5".into(), -55.0);
    drop(viewport);
    ui.invoke_reveal_row(5);
    mock_elapsed_time(FRAME);
    mock_elapsed_time(FRAME);
    let probe = Viewport::new(&ui);
    let after_drop = probe.capture();
    assert!(
        rendered_row_diff(&ui, "a5") > 0,
        "abandoned target delegate must render after return"
    );
    assert_ne!(
        after_drop,
        Some(message("a5", -55.0)),
        "dropped controller pending align hijacked the returned delegate: {after_drop:?}"
    );
    let Some(SavedPosition::Message(after_drop_anchor)) = &after_drop else {
        panic!("abandoned target must be visible: {after_drop:?}");
    };
    assert_eq!(after_drop_anchor.id, "a5");
    assert!(
        after_drop_anchor.offset > -1.0,
        "dropped reveal must leave the natural top position: {after_drop_anchor:?}"
    );
}

fn scenario_pinned_first_frame_and_stale_geometry() {
    // A short 9-row B -> 40 variable-height A switch must show A's last row on
    // the very first frame after latest(), before any timer advance. The first
    // Frame::take inside rendered_row_diff is the first render; no step runs
    // before it.
    let (ui, viewport) = desktop_with("b", rows("b", 9, 2));
    ui.set_test_active("a".into());
    set_rows(&ui, rows("a", 40, 0));
    assert!(viewport.latest());
    let first = rendered_row_diff(&ui, "a39");
    assert!(
        first > 100,
        "short B -> A latest first frame must render a39, got {first} pixels"
    );
    assert!(
        ui.get_at_end(),
        "short B -> A latest first frame must already be at the bottom"
    );
    assert_eq!(viewport.capture(), Some(SavedPosition::Bottom));
    settle(&viewport, "short B -> A pinned first frame");
    assert!(ui.get_at_end());
    assert_eq!(viewport.capture(), Some(SavedPosition::Bottom));
    assert!(rendered_row_diff(&ui, "a39") > 100);

    // Warm draft preview appears at the same time as the room switch, so the
    // visible timeline height differs from the previous layout.
    let (ui, viewport) = desktop_with("b", rows("b", 9, 2));
    ui.set_test_active("a".into());
    ui.set_test_writable(false);
    ui.set_draft("warm preview draft".into());
    ui.set_warm_draft_preview(true);
    set_rows(&ui, rows("a", 40, 0));
    assert!(viewport.latest());
    let first = rendered_row_diff(&ui, "a39");
    assert!(
        first > 100,
        "B -> warm-preview A latest first frame must render a39, got {first} pixels"
    );
    assert!(
        ui.get_at_end(),
        "B -> warm-preview A latest first frame must be at the bottom"
    );
    settle(&viewport, "warm preview pinned first frame");
    assert!(ui.get_at_end());
    assert_eq!(viewport.capture(), Some(SavedPosition::Bottom));
    assert!(rendered_row_diff(&ui, "a39") > 100);

    // Empty B -> warm-preview A must not start at top because content-height
    // was zero when latest() ran before layout.
    let (ui, viewport) = desktop_with("b", Vec::new());
    ui.set_test_active("a".into());
    ui.set_test_writable(false);
    ui.set_draft("warm preview draft".into());
    ui.set_warm_draft_preview(true);
    set_rows(&ui, rows("a", 40, 0));
    assert!(viewport.latest());
    let first = rendered_row_diff(&ui, "a39");
    assert!(
        first > 100,
        "empty B -> warm-preview A latest first frame must render a39, got {first} pixels"
    );
    assert!(
        ui.get_at_end(),
        "empty B -> warm-preview A latest first frame must be at the bottom"
    );
    settle(&viewport, "empty B pinned first frame");
    assert!(ui.get_at_end());
    assert_eq!(viewport.capture(), Some(SavedPosition::Bottom));
    assert!(rendered_row_diff(&ui, "a39") > 100);

    // Same-model reset from 9 rows to 40 variable-height rows with ready=false.
    let model = Rc::new(VecModel::from(rows("a", 9, 1)));
    let (ui, viewport) = desktop_with_model("a", model.clone());
    assert!(viewport.latest());
    settle(&viewport, "reset setup");
    assert!(ui.get_at_end());
    viewport.cancel();
    model.set_vec(rows("a", 40, 0));
    assert!(viewport.latest());
    let first = rendered_row_diff(&ui, "a39");
    assert!(
        first > 100,
        "same-model reset latest first frame must render a39, got {first} pixels"
    );
    assert!(
        ui.get_at_end(),
        "same-model reset latest first frame must be at the bottom"
    );
    settle(&viewport, "same-model reset pinned first frame");
    assert!(ui.get_at_end());
    assert_eq!(viewport.capture(), Some(SavedPosition::Bottom));
    assert!(rendered_row_diff(&ui, "a39") > 100);

    // Same-model reset while the warm draft preview changes timeline height.
    viewport.cancel();
    ui.set_test_writable(false);
    ui.set_draft("warm preview draft".into());
    ui.set_warm_draft_preview(true);
    model.set_vec(rows("a", 40, 2));
    assert!(viewport.latest());
    let first = rendered_row_diff(&ui, "a39");
    assert!(
        first > 100,
        "reset + warm preview latest first frame must render a39, got {first} pixels"
    );
    assert!(
        ui.get_at_end(),
        "reset + warm preview latest first frame must be at the bottom"
    );
    settle(&viewport, "reset warm preview pinned first frame");
    assert!(ui.get_at_end());
    assert_eq!(viewport.capture(), Some(SavedPosition::Bottom));
    assert!(rendered_row_diff(&ui, "a39") > 100);

    // Top -> latest on an already laid-out model is a control: it must render
    // the last row without jumping through another room.
    let (ui, viewport) = desktop_with("a", rows("a", 40, 0));
    viewport.cancel();
    assert!(viewport.latest());
    let first = rendered_row_diff(&ui, "a39");
    assert!(
        first > 100,
        "top -> latest first frame must render a39, got {first} pixels"
    );
    assert!(ui.get_at_end());
    settle(&viewport, "top pinned first frame");
    assert_eq!(viewport.capture(), Some(SavedPosition::Bottom));

    // Oversized last row: the first frame must reveal it, then settle on its
    // true bottom (top above the viewport).
    let mut long = rows("a", 40, 0);
    long.push(post("huge", 30));
    let (ui, viewport) = desktop_with("b", rows("b", 9, 1));
    ui.set_test_active("a".into());
    set_rows(&ui, long);
    assert!(viewport.latest());
    let first = rendered_row_diff(&ui, "huge");
    assert!(
        first > 1000,
        "latest first frame must reveal an oversized last row, got {first} pixels"
    );
    settle(&viewport, "oversized pinned first frame");
    assert!(ui.get_at_end());
    assert_eq!(viewport.capture(), Some(SavedPosition::Bottom));
    assert_eq!(ui.get_viewport_anchor_id().as_str(), "huge");
    assert!(
        ui.get_viewport_anchor_offset() < -100.0,
        "oversized last row must settle on its bottom, got {}",
        ui.get_viewport_anchor_offset()
    );
    assert!(rendered_row_diff(&ui, "huge") > 1000);
}

fn scenario_wheel_handoff_and_post_pin() {
    // Attempt the reported in-flight wheel handoff: start a wheel at centre,
    // switch immediately to B with a long tail, pin, then pump ~400 ms without
    // any 600 ms settling wait. The stock backend maps PointerScrolled to a
    // direct wheel mutation (no Flickable kinetic simulation), so this guards
    // the handoff and later direction checks; see log for the negative result.
    let (ui, viewport) = desktop_with("a", rows("a", 40, 0));
    let sequence = ui.get_viewport_scroll_sequence();
    wheel(&ui, -500.0);
    assert!(ui.get_viewport_scroll_sequence() > sequence);
    assert!(!ui.get_at_end());
    ui.set_test_active("b".into());
    set_rows(&ui, rows("b", 40, 3));
    assert!(viewport.latest());
    after_scroll();
    assert!(
        ui.get_at_end(),
        "handoff pin must stay at bottom after 400 ms"
    );
    assert_eq!(viewport.capture(), Some(SavedPosition::Bottom));
    assert!(rendered_row_diff(&ui, "b39") > 100);

    // Same-room latest while the wheel is still in flight.
    let (ui, viewport) = desktop_with("a", rows("a", 40, 0));
    let sequence = ui.get_viewport_scroll_sequence();
    wheel(&ui, -500.0);
    assert!(ui.get_viewport_scroll_sequence() > sequence);
    assert!(viewport.latest());
    after_scroll();
    assert!(
        ui.get_at_end(),
        "same-room pin must stay at bottom after 400 ms"
    );
    assert_eq!(viewport.capture(), Some(SavedPosition::Bottom));
    assert!(rendered_row_diff(&ui, "a39") > 100);

    // Confirm the wheel direction used for genuine post-restore scrolling
    // actually moves away from the pinned bottom, and is not fought by restore.
    assert!(viewport.latest());
    settle(&viewport, "post-pin setup");
    assert!(ui.get_at_end());
    wheel(&ui, 500.0);
    mock_elapsed_time(FRAME);
    assert!(
        !ui.get_at_end(),
        "wheel direction must actually move away from the bottom"
    );
    after_scroll();
    assert!(
        !ui.get_at_end(),
        "restore must not fight a genuine post-restore user scroll"
    );
}

fn scenario_user_jump_supersedes() {
    let (ui, viewport) = desktop_with("a", rows("a", 40, 0));
    let anchor = message("a13", -137.0);
    let target = Target::message("a13", 13, -137.0);
    assert!(viewport.restore(target.clone()));
    settle(&viewport, "jump setup");
    assert_anchor(&ui, &viewport, &anchor, "jump setup anchor");

    // User jump via public latest supersedes a pending message restore.
    assert!(viewport.restore(target.clone()));
    assert!(viewport.pending());
    ui.invoke_latest();
    let first = rendered_row_diff(&ui, "a39");
    assert!(
        first > 100,
        "user jump must reveal a39 on the first frame, got {first} pixels"
    );
    assert!(
        ui.get_at_end(),
        "user jump first frame must already be at the bottom"
    );
    settle(&viewport, "user jump supersedes pending restore");
    assert!(
        ui.get_at_end(),
        "pending restore snapped back after the user jump"
    );
    assert_eq!(viewport.capture(), Some(SavedPosition::Bottom));
    assert!(rendered_row_diff(&ui, "a39") > 100);

    // User jump cancels latent align; a delegate returning later must not
    // snap to the abandoned anchor offset.
    assert!(viewport.restore(target.clone()));
    settle(&viewport, "jump align setup");
    assert_anchor(&ui, &viewport, &anchor, "jump align setup anchor");
    ui.invoke_align_anchor("a5".into(), -55.0);
    mock_elapsed_time(FRAME);
    assert_anchor(
        &ui,
        &viewport,
        &anchor,
        "absent align waits before user jump",
    );
    ui.invoke_latest();
    mock_elapsed_time(FRAME);
    assert_eq!(viewport.capture(), Some(SavedPosition::Bottom));
    assert!(rendered_row_diff(&ui, "a39") > 100);
    ui.invoke_reveal_row(5);
    mock_elapsed_time(FRAME);
    mock_elapsed_time(FRAME);
    let after = viewport.capture();
    assert!(
        rendered_row_diff(&ui, "a5") > 0,
        "returned target delegate must render"
    );
    assert_ne!(
        after,
        Some(message("a5", -55.0)),
        "user jump did not cancel latent align: {after:?}"
    );
}

fn scenario_scrollbar_strip_supersedes() {
    let (ui, viewport) = desktop_with("a", rows("a", 40, 0));
    let anchor = message("a13", -137.0);
    let target = Target::message("a13", 13, -137.0);
    assert!(viewport.restore(target.clone()));
    settle(&viewport, "scrollbar setup");
    assert_anchor(&ui, &viewport, &anchor, "scrollbar setup anchor");

    // A wheel over the visible scrollbar strip must supersede a pending
    // message restore even though the Fluent ScrollBar does not emit scrolled.
    assert!(viewport.restore(target.clone()));
    assert!(viewport.pending());
    scrollbar_wheel(&ui, 120.0);
    mock_elapsed_time(FRAME);
    mock_elapsed_time(FRAME);
    let moved = viewport.capture();
    assert_ne!(
        moved,
        Some(anchor.clone()),
        "scrollbar strip wheel must move the viewport"
    );
    if let Some(SavedPosition::Message(moved_anchor)) = &moved {
        assert!(
            rendered_row_diff(&ui, &moved_anchor.id) > 100,
            "moved anchor must be rendered"
        );
    }
    settle(&viewport, "scrollbar strip supersedes pending restore");
    let after = viewport.capture();
    assert_ne!(
        after,
        Some(anchor.clone()),
        "pending restore snapped back after scrollbar strip scrolling: {after:?}"
    );
    assert!(!ui.get_at_end());

    // A wheel over the scrollbar strip must cancel a latent align so the
    // delegate returning while scrolling is not hijacked.
    assert!(viewport.restore(target.clone()));
    settle(&viewport, "scrollbar align setup");
    assert_anchor(&ui, &viewport, &anchor, "scrollbar align setup anchor");
    // Reach the first screen independent of row wrapping and composer height.
    ui.invoke_align_anchor("a1".into(), -73.0);
    mock_elapsed_time(FRAME);
    assert_anchor(
        &ui,
        &viewport,
        &anchor,
        "absent align waits before scrollbar scroll",
    );
    scrollbar_wheel(&ui, 100_000.0);
    mock_elapsed_time(FRAME);
    mock_elapsed_time(FRAME);
    let after = viewport.capture();
    assert!(
        rendered_row_diff(&ui, "a1") > 0,
        "scrollbar scrolling must bring the pending align target into frame"
    );
    assert_ne!(
        after,
        Some(message("a1", -73.0)),
        "scrollbar scroll did not cancel latent align: {after:?}"
    );
}

fn scenario_live_author_photos() {
    let mut first = post_body("1", "OK".into());
    first.day = "Today".into();
    first.own = true;
    let posts = Rc::new(VecModel::from(vec![
        first.clone(),
        post_body("2", String::new()),
        post_body("3", "Tomorrow".into()),
    ]));
    let (ui, viewport) = desktop_with_model("a", posts.clone());
    let lookups = Rc::new(Cell::new(0));
    let calls = lookups.clone();
    const PHOTO: [u8; 4] = [21, 217, 51, 255];
    let pixel = slint::SharedPixelBuffer::clone_from_slice(&PHOTO, 1, 1);
    let photo = ModelRc::new(VecModel::from(vec![slint::Image::from_rgba8(pixel)]));
    ui.on_message_photo(move |_, _, _, _| {
        calls.set(calls.get() + 1);
        photo.clone()
    });
    ui.set_test_writable(true);
    ui.set_room_scope(crate::RoomScope {
        media_ready: true,
        ..ui.get_room_scope()
    });
    assert!(viewport.latest());
    settle(&viewport, "ready chat");
    // Changing only the delivery status can change pixels in the right
    // margin. The clock must stay put and short rows must clear the avatar.
    let before = Frame::take(&ui);
    first.actionable = true;
    posts.set_row_data(0, first);
    let sent = Frame::take(&ui);
    let width = sent.0.width() as usize;
    assert!(sent.diff(&before) > 0, "missing receipt");
    assert_eq!(sent.diff_where(&before, |i| i % width < width - 64), 0);
    let portraits = |frame: Frame| {
        let (pixels, _) = frame.0.as_bytes().as_chunks::<4>();
        pixels
            .chunks_exact(width)
            .enumerate()
            .filter_map(|(y, row)| row.contains(&PHOTO).then_some(y))
            .collect::<Vec<_>>()
    };
    let visible = portraits(sent);
    let gaps = visible
        .windows(2)
        .filter(|pair| pair[1] - pair[0] > 8)
        .count();
    assert_eq!(gaps, 2, "three avatars need two gaps");
    let settled = lookups.get();
    ui.set_draft("Draft".into());
    ui.set_room_scope(ui.get_room_scope());
    ui.set_room_view(crate::RoomView {
        can_send: true,
        ..ui.get_room_view()
    });
    assert_eq!(portraits(step(&ui, FRAME)), visible);
    let after_draft = lookups.get();
    assert!(viewport.latest());
    assert!(viewport.latest());
    assert_eq!(portraits(Frame::take(&ui)), visible);
    assert_eq!(after_draft, settled, "send state reloaded the avatars");
    assert_eq!(
        lookups.get(),
        settled,
        "overlapping scroll requests reloaded the avatars"
    );
    ui.set_room_scope(crate::RoomScope {
        media_ready: false,
        ..ui.get_room_scope()
    });
    assert!(
        portraits(Frame::take(&ui)).is_empty(),
        "room access changed"
    );
}

fn scenario_scrolled_initial_restore_keeps_media_visible() {
    const PHOTO: [u8; 4] = [21, 217, 51, 255];
    let portraits = |frame: Frame| {
        frame
            .0
            .as_bytes()
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|pixel| **pixel == PHOTO)
            .count()
    };

    // A row update can arrive on either side of the first settle timer.
    for timer_first in [false, true] {
        let (ui, viewport) = desktop_with(
            "a",
            vec![
                post_body("1", "OK".into()),
                post_body("2", "Yes".into()),
                post_body("3", "Tomorrow".into()),
            ],
        );
        let pixel = slint::SharedPixelBuffer::clone_from_slice(&PHOTO, 1, 1);
        let photo = ModelRc::new(VecModel::from(vec![slint::Image::from_rgba8(pixel)]));
        ui.on_message_photo(move |_, _, _, _| photo.clone());
        ui.set_test_writable(true);
        ui.set_room_scope(crate::RoomScope {
            media_ready: true,
            ..ui.get_room_scope()
        });

        assert!(viewport.latest());
        assert_eq!(
            portraits(Frame::take(&ui)),
            0,
            "initial restore hides photos"
        );
        ui.invoke_latest();
        let visible = portraits(Frame::take(&ui));
        assert!(visible > 0, "the user scroll reveals the photos");
        if timer_first {
            mock_elapsed_time(FRAME);
            assert_eq!(portraits(Frame::take(&ui)), visible);
        }
        assert!(viewport.restore(Target::Bottom));
        assert_eq!(
            portraits(Frame::take(&ui)),
            visible,
            "a row update must keep photos visible (timer_first={timer_first})"
        );
        settle(&viewport, "scroll-cancelled initial restore");
        assert_eq!(portraits(Frame::take(&ui)), visible);
    }
}

fn scenario_layout_only_model_updates_preserve_restore() {
    // Ready=true pinned bottom, then a retained-model row_changed edit makes
    // the last row taller; restore Bottom must not look like user scrolling.
    let model = Rc::new(VecModel::from(rows("a", 40, 0)));
    let (ui, viewport) = desktop_with_model("a", model.clone());
    assert!(viewport.latest());
    settle(&viewport, "layout edit latest setup");
    assert!(ui.get_at_end());
    let sequence = ui.get_viewport_scroll_sequence();
    model.set_row_data(39, post("a39", 9));
    assert!(viewport.restore(Target::Bottom));
    settle(&viewport, "layout edit immediate Bottom");
    assert_eq!(
        ui.get_viewport_scroll_sequence(),
        sequence,
        "layout-only edit must not increment user intent"
    );
    assert!(
        ui.get_at_end(),
        "layout-only edit must not abort immediate Bottom restore"
    );
    assert_eq!(viewport.capture(), Some(SavedPosition::Bottom));
    assert!(rendered_row_diff(&ui, "a39") > 100);

    // A refresh with unchanged geometry must leave the bottom pinned when
    // typing a multiline message reduces the space available for history.
    ui.set_test_writable(true);
    assert!(viewport.latest());
    settle(&viewport, "unchanged tail");
    let before = ui.get_timeline_visible_height();
    ui.set_draft("one\ntwo\nthree\nfour".into());
    step(&ui, FRAME);
    step(&ui, FRAME);
    assert!(ui.get_timeline_visible_height() < before);
    assert!(ui.get_at_end(), "a growing composer obscured the last post");

    // Ready=true anchor at a13/-137, then same-model reset prepends 3 rows.
    // Immediately restore the shifted row 16 without cancel or pre-step.
    let model = Rc::new(VecModel::from(rows("a", 40, 0)));
    let (ui, viewport) = desktop_with_model("a", model.clone());
    let anchor = message("a13", -137.0);
    assert!(viewport.restore(Target::message("a13", 13, -137.0)));
    settle(&viewport, "layout reset setup");
    assert_anchor(&ui, &viewport, &anchor, "layout reset setup anchor");
    let sequence = ui.get_viewport_scroll_sequence();
    let mut prepended = rows("p", 3, 4);
    prepended.extend(rows("a", 40, 0));
    model.set_vec(prepended);
    assert!(viewport.restore(Target::message("a13", 16, -137.0)));
    settle(&viewport, "layout reset immediate message restore");
    assert_eq!(
        ui.get_viewport_scroll_sequence(),
        sequence,
        "retained-model reset layout must not increment user intent"
    );
    assert!(!ui.get_at_end());
    assert_anchor(
        &ui,
        &viewport,
        &anchor,
        "layout reset immediate target must restore",
    );

    // A new retained-model edit while a Slint align is latent must not abort
    // the pending alignment or increment user intent.
    let model = Rc::new(VecModel::from(rows("a", 40, 0)));
    let (ui, viewport) = desktop_with_model("a", model.clone());
    assert!(viewport.latest());
    settle(&viewport, "latent edit setup");
    assert!(ui.get_at_end());
    ui.invoke_align_anchor("a5".into(), -20.0);
    mock_elapsed_time(FRAME);
    let sequence = ui.get_viewport_scroll_sequence();
    model.set_row_data(39, post("a39", 9));
    mock_elapsed_time(FRAME);
    assert_eq!(
        ui.get_viewport_scroll_sequence(),
        sequence,
        "layout edit while latent align must not increment user intent"
    );
    ui.invoke_reveal_row(5);
    mock_elapsed_time(FRAME);
    mock_elapsed_time(FRAME);
    assert_anchor(
        &ui,
        &viewport,
        &message("a5", -20.0),
        "latent align survives layout edit",
    );
}

fn scenario_fresh_wheel_and_controller_latent_reveal() {
    // Fresh ready=false restore immediately followed by a scrollbar-strip
    // wheel before any step/snapshot/timer advance.
    let (ui, viewport) = desktop_with("a", rows("a", 40, 0));
    let anchor = message("a13", -137.0);
    let target = Target::message("a13", 13, -137.0);
    let sequence = ui.get_viewport_scroll_sequence();
    assert!(viewport.restore(target.clone()));
    assert!(viewport.pending());
    scrollbar_wheel(&ui, 120.0);
    assert!(
        ui.get_viewport_scroll_sequence() > sequence,
        "fresh pending restore must observe explicit scrollbar wheel intent"
    );
    mock_elapsed_time(FRAME);
    let moved = viewport.capture();
    assert!(moved.is_some(), "wheel must leave a rendered anchor");
    assert_ne!(
        moved,
        Some(anchor.clone()),
        "scrollbar wheel must move away from the forced anchor"
    );
    settle(&viewport, "fresh message wheel");
    let after = viewport.capture();
    assert_ne!(
        after,
        Some(anchor.clone()),
        "scrollbar wheel must survive fresh pending restore: {after:?}"
    );

    // With no pending restore/align/pin, the strip overlay yields to the
    // native scrollbar scroll path.
    let (ui, viewport) = desktop_with("a", rows("a", 40, 0));
    assert!(viewport.restore(Target::message("a13", 13, -137.0)));
    settle(&viewport, "strip control setup");
    assert_anchor(&ui, &viewport, &anchor, "strip control setup anchor");
    scrollbar_wheel(&ui, 120.0);
    mock_elapsed_time(FRAME);
    let moved = viewport.capture();
    assert!(moved.is_some());
    assert_ne!(
        moved,
        Some(anchor.clone()),
        "scrollbar strip must work when no restore is pending"
    );

    // Genuine controller-path latent reveal: timers reach Decide/reveal-row
    // before AnchorAlign, with no snapshot first; a scrollbar-strip wheel then
    // arrives while the controller reveal is pending. When the delegate appears
    // it must not snap back to the target offset.
    let (ui, viewport) = desktop_with("a", rows("a", 40, 0));
    assert!(viewport.restore(Target::message("a13", 13, -137.0)));
    settle(&viewport, "controller latent setup");
    assert_anchor(
        &ui,
        &viewport,
        &message("a13", -137.0),
        "controller latent setup anchor",
    );
    let target = Target::message("a28", 28, -73.0);
    let sequence = ui.get_viewport_scroll_sequence();
    assert!(viewport.restore(target));
    mock_elapsed_time(Duration::from_millis(1));
    mock_elapsed_time(Duration::from_millis(32));
    scrollbar_wheel(&ui, 120.0);
    assert!(
        ui.get_viewport_scroll_sequence() > sequence,
        "scrollbar wheel must register while controller reveal is latent"
    );
    mock_elapsed_time(Duration::from_millis(16));
    mock_elapsed_time(FRAME);
    mock_elapsed_time(FRAME);
    assert!(!viewport.pending());
    let after = viewport.capture();
    assert!(
        rendered_row_diff(&ui, "a28") > 0,
        "controller reveal target delegate must appear"
    );
    assert_ne!(
        after,
        Some(message("a28", -73.0)),
        "controller latent reveal must not snap back after scrollbar wheel: {after:?}"
    );
}

fn scenario_public_latest_oversized_and_deferred_controller_pin() {
    let mut messages = rows("a", 40, 0);
    messages.push(post("huge", 30));
    let (ui, viewport) = desktop_with("a", messages);
    assert!(!ui.get_at_end());
    ui.invoke_latest();
    let _ = Frame::take(&ui);
    assert!(
        ui.get_at_end(),
        "public latest first frame must pin oversized last row bottom without a top flash"
    );
    assert_eq!(ui.get_viewport_anchor_id().as_str(), "huge");
    assert!(
        ui.get_viewport_anchor_offset() < -100.0,
        "public latest must align oversized row bottom, got {}",
        ui.get_viewport_anchor_offset()
    );
    after_scroll();
    assert!(ui.get_at_end(), "public latest must finish at bottom");
    assert_eq!(viewport.capture(), Some(SavedPosition::Bottom));
    assert_eq!(ui.get_viewport_anchor_id().as_str(), "huge");
    assert!(
        ui.get_viewport_anchor_offset() < -100.0,
        "public latest pinned offset drifted to {}",
        ui.get_viewport_anchor_offset()
    );
    assert!(rendered_row_diff(&ui, "huge") > 1000);
    assert_idle_strip_margin_noop(&ui, "public latest oversized idle");

    // Controller latest whose layout is deferred past the LatestFinal timer:
    // no window render/snapshot exists until after the timers, yet the first
    // frame must already be pinned bottom (no top-to-bottom flash).
    let ui = desktop();
    ui.set_native_host(false);
    ui.set_test_active("a".into());
    let mut messages = rows("a", 40, 0);
    messages.push(post("huge", 30));
    ui.set_messages(ModelRc::new(VecModel::from(messages)));
    let viewport = Viewport::new(&ui);
    assert!(viewport.latest());
    assert!(viewport.pending());
    mock_elapsed_time(Duration::from_millis(1));
    mock_elapsed_time(Duration::from_millis(16));
    assert!(
        !viewport.pending(),
        "controller timers finished before layout"
    );
    ui.window().set_size(LogicalSize::new(1000.0, 700.0));
    ui.show().expect("show Desktop");
    let _ = Frame::take(&ui);
    assert!(
        ui.get_at_end(),
        "deferred layout controller latest first frame must be at bottom"
    );
    assert_eq!(viewport.capture(), Some(SavedPosition::Bottom));
    assert_eq!(ui.get_viewport_anchor_id().as_str(), "huge");
    assert!(
        ui.get_viewport_anchor_offset() < -100.0,
        "deferred layout controller latest must align bottom, got {}",
        ui.get_viewport_anchor_offset()
    );
    assert!(rendered_row_diff(&ui, "huge") > 1000);
    assert_idle_strip_margin_noop(&ui, "deferred controller latest idle");
}

fn scenario_idle_overlay_and_native_passthrough() {
    // Content fits: the first right-edge click after controller and public
    // latest must reach the native row without signaling scroll intent.
    let (ui, viewport) = desktop_with("a", vec![post("short0", 1)]);
    let messages = Rc::new(Cell::new(0usize));
    {
        let messages = messages.clone();
        ui.on_message(move |_| messages.set(messages.get() + 1));
    }
    assert!(viewport.latest());
    settle(&viewport, "short latest idle");
    assert!(ui.get_at_end());
    let sequence = ui.get_viewport_scroll_sequence();
    click(&ui, 978.0, 135.0);
    mock_elapsed_time(FRAME);
    assert_eq!(
        messages.get(),
        1,
        "first right-edge click after controller latest must reach native row"
    );
    assert_eq!(
        ui.get_viewport_scroll_sequence(),
        sequence,
        "idle right-edge click must not signal scroll intent"
    );
    ui.invoke_latest();
    let sequence = ui.get_viewport_scroll_sequence();
    click(&ui, 978.0, 135.0);
    mock_elapsed_time(FRAME);
    assert_eq!(
        messages.get(),
        2,
        "first right-edge click after public latest must reach native row"
    );
    assert_eq!(
        ui.get_viewport_scroll_sequence(),
        sequence,
        "public latest idle click must not signal scroll intent"
    );

    // While a controller restore is genuinely pending, a real pointer down
    // disables the intent overlay synchronously so native delivery still
    // happens, while recording explicit user intent and cancelling restore.
    assert!(viewport.restore(Target::message("short0", 0, 0.0)));
    assert!(viewport.pending());
    let sequence = ui.get_viewport_scroll_sequence();
    click(&ui, 978.0, 135.0);
    mock_elapsed_time(FRAME);
    settle(&viewport, "pending click passthrough");
    assert_eq!(
        messages.get(),
        3,
        "pointer down while pending must still reach native row"
    );
    assert!(
        ui.get_viewport_scroll_sequence() > sequence,
        "real pointer down while pending must report explicit intent"
    );
    assert_eq!(viewport.capture(), Some(SavedPosition::Bottom));

    // Pinned long content: idle native strip margin does nothing (no fake
    // arrow/thumb math), and native scrollbar hover renders normally.
    let (ui, viewport) = desktop_with("a", rows("a", 40, 2));
    assert!(viewport.latest());
    settle(&viewport, "long pinned idle");
    assert!(ui.get_at_end());
    assert_idle_strip_margin_noop(&ui, "controller latest long idle");
    let away = LogicalPosition::new(500.0, 50.0);
    ui.window()
        .dispatch_event(WindowEvent::PointerMoved { position: away });
    mock_elapsed_time(Duration::from_millis(200));
    let baseline = Frame::take(&ui);
    let strip = LogicalPosition::new(977.0, 400.0);
    ui.window()
        .dispatch_event(WindowEvent::PointerMoved { position: strip });
    let hovered = step(&ui, Duration::from_millis(200));
    assert!(
        hovered.diff(&baseline) > 0,
        "native scrollbar hover must render on idle pinned content"
    );
    assert!(ui.get_at_end());

    // Retained same-model empty reset clears pin/overlay before repopulate.
    let model = Rc::new(VecModel::from(rows("a", 40, 2)));
    let (ui, viewport) = desktop_with_model("a", model.clone());
    assert!(viewport.latest());
    settle(&viewport, "empty reset setup");
    assert!(ui.get_at_end());
    model.set_vec(Vec::<Post>::new());
    mock_elapsed_time(FRAME);
    model.set_vec(vec![post("after", 1)]);
    mock_elapsed_time(FRAME);
    let messages = Rc::new(Cell::new(0usize));
    {
        let messages = messages.clone();
        ui.on_message(move |_| messages.set(messages.get() + 1));
    }
    let sequence = ui.get_viewport_scroll_sequence();
    click(&ui, 978.0, 135.0);
    mock_elapsed_time(FRAME);
    assert_eq!(
        messages.get(),
        1,
        "retained empty reset must not leave overlay intercepting first click"
    );
    assert_eq!(
        ui.get_viewport_scroll_sequence(),
        sequence,
        "retained empty reset idle click must not signal scroll intent"
    );
}

fn scenario_dialog_focus() {
    let (ui, _) = desktop_with("A", vec![post("1", 1)]);
    ui.set_native_host(true);
    ui.set_test_writable(true);
    ui.set_call_mini(true);
    ui.set_call_view(crate::CallView {
        title: "Test".into(),
        live: true,
        mic: true,
        ..Default::default()
    });
    ui.set_panel_view(crate::PanelView {
        title: "New conversation".into(),
        ..Default::default()
    });
    mock_elapsed_time(FRAME);
    ui.invoke_focus_routing();
    let closed = Rc::new(Cell::new(0));
    let count = closed.clone();
    ui.on_action(move |command| {
        assert_eq!(command, "close");
        count.set(count.get() + 1);
    });
    // Close is the only tab stop. A second Tab in either direction must
    // wrap to it, never activating a covered rail or composer control.
    for direction in [Key::Tab, Key::Tab, Key::Backtab] {
        type_text(&ui, &SharedString::from(direction));
        type_text(&ui, " ");
    }
    assert_eq!(closed.get(), 3);

    // A reverse Tab from the directory editor gives Close priority over
    // the previously highlighted row, which can start a direct chat.
    ui.set_panel_view(crate::PanelView {
        prompt: "Search people".into(),
        people_search: true,
        choices: ModelRc::new(VecModel::from(vec![crate::Choice::default()])),
        ..ui.get_panel_view()
    });
    mock_elapsed_time(FRAME);
    type_text(&ui, &SharedString::from(Key::DownArrow));
    assert_eq!(ui.get_current_choice(), 0);
    ui.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::Shift.into(),
    });
    type_text(&ui, &SharedString::from(Key::Tab));
    ui.window().dispatch_event(WindowEvent::KeyReleased {
        text: Key::Shift.into(),
    });
    type_text(&ui, &SharedString::from(Key::Return));
    assert_eq!(closed.get(), 4);
    assert_eq!(ui.get_current_choice(), -1);
}

fn scenario_keyboard_help() {
    let (ui, _) = desktop_with("A", vec![]);
    ui.window().set_size(LogicalSize::new(425., 290.));
    ui.set_native_host(true);
    ui.set_test_writable(true);
    ui.set_room_scope(crate::RoomScope {
        target: "test-A".into(),
        ..ui.get_room_scope()
    });
    ui.invoke_focus_composer();
    type_text(&ui, "Draft");
    type_text(&ui, &SharedString::from(Key::F1));
    let top = step(&ui, FRAME);
    let prefs = ui.global::<crate::Preferences>();
    assert!(prefs.get_open() && ui.get_shortcuts());
    type_text(&ui, &SharedString::from(Key::End));
    assert!(top.diff_below(&step(&ui, FRAME), 100) > 500);
    type_text(&ui, &SharedString::from(Key::Escape));
    mock_elapsed_time(FRAME);
    assert!(!prefs.get_open() && !ui.get_shortcuts());
    assert_eq!(ui.get_draft(), "Draft");
    assert!(ui.get_reading_focus(), "Escape was a foreground keystroke");
    type_text(&ui, "!");
    assert_eq!(
        ui.get_draft(),
        "Draft!",
        "Escape restores the focused editor"
    );

    type_text(&ui, &SharedString::from(Key::F1));
    mock_elapsed_time(FRAME);
    ui.set_room_scope(crate::RoomScope {
        target: "test-B".into(),
        ..ui.get_room_scope()
    });
    type_text(&ui, &SharedString::from(Key::Escape));
    mock_elapsed_time(FRAME);
    type_text(&ui, "?");
    assert_eq!(ui.get_draft(), "Draft!", "Do not focus another chat");

    ui.invoke_focus_search();
    type_text(&ui, "te");
    type_text(&ui, &SharedString::from(Key::F1));
    mock_elapsed_time(FRAME);
    type_text(&ui, &SharedString::from(Key::Escape));
    mock_elapsed_time(FRAME);
    type_text(&ui, "am");
    assert_eq!(ui.get_query(), "team");
}

fn scenario_compact_mentions() {
    let (ui, _) = desktop_with("A", vec![]);
    ui.window().set_size(LogicalSize::new(425., 290.));
    ui.set_test_writable(true);
    ui.set_draft("Hi\n@b".into());
    ui.invoke_focus_composer();
    let before = step(&ui, FRAME);
    ui.set_suggestions(ModelRc::new(VecModel::from(vec![
        crate::Choice::default();
        5
    ])));
    mock_elapsed_time(FRAME);
    type_text(&ui, &SharedString::from(Key::UpArrow));
    let after = step(&ui, FRAME);
    let top = 290. - 12. - ui.get_composer_height();
    assert_eq!(before.diff_below(&after, top as usize), 0);
    let picked = Rc::new(Cell::new(-1));
    let result = picked.clone();
    ui.on_complete_mention(move |index| result.set(index));
    click(&ui, 100., top - 30.);
    assert_eq!(picked.get(), 4, "Up wraps and reveals the last suggestion");
}

fn scenario_photo_zoom() {
    let (ui, _) = desktop_with("A", vec![]);
    ui.set_native_host(true);
    ui.invoke_focus_routing();
    let mut pixels = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(480, 1200);
    pixels
        .make_mut_slice()
        .fill(slint::Rgba8Pixel::new(0, 255, 0, 255));
    let image = slint::Image::from_rgba8(pixels);
    let open = || {
        ui.set_preview_file("15".into());
        ui.set_preview_photo(ModelRc::new(VecModel::from(vec![image.clone()])));
    };
    let width = || {
        let frame = step(&ui, FRAME);
        let pixels = frame.0.as_slice();
        let width = frame.0.width() as usize;
        let row = width * (frame.0.height() as usize / 2);
        pixels[row..row + width]
            .iter()
            .filter(|pixel| pixel.g == 255)
            .count()
    };
    open();
    let fit = width();
    assert!((200..300).contains(&fit));
    type_text(&ui, " ");
    assert_eq!(width(), 480);
    ui.set_preview_photo(Default::default());
    ui.set_preview_file("".into());
    mock_elapsed_time(FRAME);
    open();
    assert_eq!(width(), fit, "new photo opens fitted");
    let closed = Rc::new(Cell::new(0));
    let count = closed.clone();
    ui.on_action(move |command| {
        assert_eq!(command, "close-preview");
        count.set(count.get() + 1);
    });
    click(&ui, 300., 350.);
    assert_eq!(closed.get(), 1, "letterbox is part of the backdrop");
    for _ in 0..2 {
        type_text(&ui, &SharedString::from(Key::Tab));
    }
    type_text(&ui, " ");
    assert_eq!(closed.get(), 2, "Space activates the focused Close button");
}

#[test]
fn warm_draft_preview_and_editor_hooks() {
    init_platform();
    let ui = desktop();
    ui.window().set_size(LogicalSize::new(1000.0, 700.0));
    ui.set_native_host(true);
    ui.set_test_active("room".into());
    set_rows(&ui, rows("r", 24, 0));
    ui.show().expect("show Desktop");
    step(&ui, Duration::ZERO);
    mock_elapsed_time(FRAME);

    let send_count = Rc::new(Cell::new(0usize));
    let action_count = Rc::new(Cell::new(0usize));
    let message_count = Rc::new(Cell::new(0usize));
    {
        let send_count = send_count.clone();
        ui.on_send(move |_| send_count.set(send_count.get() + 1));
        let action_count = action_count.clone();
        ui.on_action(move |_| action_count.set(action_count.get() + 1));
        let message_count = message_count.clone();
        ui.on_message(move |_| message_count.set(message_count.get() + 1));
    }

    // Byte selection can be restored while the composer is enabled without
    // focusing it or reporting a preedit.
    ui.set_test_writable(true);
    ui.set_draft("hello world".into());
    ui.invoke_focus_routing();
    ui.invoke_restore_draft_selection(2, 7);
    assert_eq!(ui.get_anchor(), 2);
    assert_eq!(ui.get_cursor(), 7);
    assert!(
        !ui.get_composing(),
        "restore-draft-selection must not request focus"
    );
    assert!(!ui.get_has_preedit());

    ui.set_test_writable(false);
    ui.set_draft("".into());
    ui.set_replying("".into());
    let baseline = Frame::take(&ui);
    let disabled_height = ui.get_timeline_visible_height();
    ui.set_test_writable(true);
    let _ = Frame::take(&ui);
    assert_eq!(
        ui.get_timeline_visible_height(),
        disabled_height,
        "rechecking write access must not move the message history"
    );
    ui.set_test_writable(false);
    assert!(
        !ui.get_warm_draft_preview(),
        "warm preview must default off"
    );

    ui.set_draft("warm draft text".into());
    ui.set_replying("Replying to stale server quote".into());
    let hidden = Frame::take(&ui);
    assert_frames_same(&hidden, &baseline, "default-off warm preview");

    // Opt-in preview renders the existing draft in the disabled editor.
    ui.set_warm_draft_preview(true);
    ui.invoke_restore_draft_selection(2, 7);
    assert_eq!(ui.get_anchor(), 2);
    assert_eq!(ui.get_cursor(), 7);
    assert!(!ui.get_composing());
    let preview = Frame::take(&ui);
    let visible_diff = preview.diff(&hidden);
    assert!(
        visible_diff > 100,
        "warm preview must render the nonempty draft"
    );
    let bottom = preview.0.height() as usize - 150;
    assert_eq!(visible_diff, preview.diff_below(&hidden, bottom));
    assert!(
        rendered_row_diff(&ui, "r0") > 100,
        "warm rows must stay visible"
    );

    // No stale server quote while writable=false.
    ui.set_replying("".into());
    let no_quote = Frame::take(&ui);
    assert_frames_same(&preview, &no_quote, "stale reply quote hidden");

    // No editing, send, selection or reply actions while preview is read-only.
    ui.invoke_focus_routing();
    ui.invoke_focus_composer();
    ui.invoke_select_draft(0, 2);
    assert_eq!(ui.get_anchor(), 2);
    assert_eq!(ui.get_cursor(), 7);
    type_text(&ui, "x");
    let return_key: SharedString = Key::Return.into();
    ui.window().dispatch_event(WindowEvent::KeyPressed {
        text: return_key.clone(),
    });
    ui.window()
        .dispatch_event(WindowEvent::KeyReleased { text: return_key });
    let escape: SharedString = Key::Escape.into();
    ui.window().dispatch_event(WindowEvent::KeyPressed {
        text: escape.clone(),
    });
    ui.window()
        .dispatch_event(WindowEvent::KeyReleased { text: escape });
    assert_eq!(ui.get_draft().as_str(), "warm draft text");
    assert_eq!(send_count.get(), 0);
    assert_eq!(action_count.get(), 0);
    assert_eq!(message_count.get(), 0);

    // Once writable, the same existing editor edits again and replies show.
    ui.set_test_writable(true);
    ui.set_replying("Replying to warm message".into());
    let with_quote = Frame::take(&ui);
    ui.set_replying("".into());
    assert!(
        with_quote.diff(&Frame::take(&ui)) > 100,
        "reply banner returns when unblocked"
    );
    ui.invoke_restore_draft_selection(15, 15);
    ui.invoke_focus_composer();
    type_text(&ui, "x");
    assert_eq!(ui.get_draft().as_str(), "warm draft textx");
    assert_eq!(send_count.get(), 0);
}

#[test]
fn visible_poll_reacts_to_permission_change() {
    init_platform();
    // A delegate already visible on a warm return must react to fresh
    // permissions without a model reset or change to the poll ID.
    let mut row = post("42", 1);
    row.pending_poll = "7".into();
    let (ui, _) = desktop_with("A", vec![row]);
    let loads = Rc::new(Cell::new(0));
    let observed = loads.clone();
    ui.on_visible_poll(move |key, poll| {
        assert_eq!((key.as_str(), poll.as_str()), ("42", "7"));
        observed.set(observed.get() + 1);
    });
    mock_elapsed_time(FRAME);
    assert_eq!(loads.get(), 0);
    ui.set_room_view(crate::RoomView {
        poll_details: true,
        ..ui.get_room_view()
    });
    mock_elapsed_time(FRAME);
    mock_elapsed_time(FRAME);
    assert_eq!(loads.get(), 1);
}

#[test]
fn keep_position_on_return_and_model_changes() {
    init_platform();
    scenario_warm_return_and_scrolled_anchor();
    scenario_oversized_pinned_row();
    scenario_prepend_edit_and_shrunk_anchor();
    scenario_live_model_mutations_and_latent_reveal();
}

#[test]
fn pending_restore_respects_user_input() {
    init_platform();
    scenario_stale_callbacks_scroll_cancel_clear_and_detach();
    scenario_wheel_handoff_and_post_pin();
    scenario_user_jump_supersedes();
    scenario_scrollbar_strip_supersedes();
}

#[test]
fn first_paint_and_deferred_layout() {
    init_platform();
    scenario_pinned_first_frame_and_stale_geometry();
    scenario_layout_only_model_updates_preserve_restore();
    scenario_live_author_photos();
    scenario_scrolled_initial_restore_keeps_media_visible();
    scenario_fresh_wheel_and_controller_latent_reveal();
    scenario_public_latest_oversized_and_deferred_controller_pin();
}

#[test]
fn overlays_and_navigation() {
    init_platform();
    scenario_idle_overlay_and_native_passthrough();
    scenario_dialog_focus();
    scenario_keyboard_help();
    scenario_compact_mentions();
    scenario_photo_zoom();
}
