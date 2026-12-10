//! The `N new` count through real events: loads, history pages, reordered
//! cells, hidden and pending entries, and the wheel.
use super::*;
use aether_core::id::{ApprovalId, InboxItemId, MessageId};
use aether_core::inbox::{InboxItem, InboxKind};
use aether_core::model::{ContentBlock, MessageRole};
use crossterm::event::{MouseEvent, MouseEventKind};

use crate::ui::transcript::ViewCache;

fn deliver(app: &mut App, seq: u64, id: AgentId, kind: EventKind) {
    app.reduce(AppEvent::Frame(SubscriptionFrame::Event(Box::new(event(
        seq, id, kind,
    )))));
}

fn answer(text: &str) -> EventKind {
    EventKind::AgentMessage {
        role: MessageRole::Assistant,
        content: vec![ContentBlock::text(text)],
        invocation: Some(InvocationId::new()),
    }
}

fn count(app: &App, id: AgentId) -> usize {
    app.arrivals.unseen(id).map_or(0, |unseen| unseen.count)
}

fn screen(app: &App) -> String {
    crate::testing::render_with(app, &mut ViewCache::default(), 100, 30)
}

/// The first rendered row below the `N new` divider.
fn below_divider(app: &App) -> Option<String> {
    let screen = screen(app);
    let mut rows = screen.lines().map(str::trim);
    rows.find(|row| row.contains(" new ──"))?;
    rows.find(|row| !row.is_empty()).map(str::to_owned)
}

fn message(id: AgentId, seq: u64, text: &str) -> InboxItem {
    InboxItem {
        id: InboxItemId::new(),
        agent_id: id,
        delivered_at: now(),
        seq,
        kind: InboxKind::Message {
            from: Actor::agent(AgentId::new()),
            content: vec![ContentBlock::text(text)],
            message_id: MessageId::new(),
        },
    }
}

fn consumed(item: &InboxItem) -> EventKind {
    EventKind::InboxConsumed {
        items: vec![item.id],
        up_to: item.seq,
    }
}

#[test]
fn the_first_entry_after_an_empty_load_is_new() {
    // `app_with_agent` loads an empty history.
    let (mut app, id) = app_with_agent();
    assert!(app.transcripts[&id].loaded && app.transcripts[&id].cells.is_empty());
    deliver(&mut app, 1, id, answer("first reply"));
    assert_eq!(count(&app, id), 1);
    assert_eq!(below_divider(&app).as_deref(), Some("• first reply"));
}

#[test]
fn an_older_history_page_is_not_new_and_live_arrivals_still_count() {
    let (mut app, id) = app_with_agent();
    for seq in 10..13 {
        deliver(&mut app, seq, id, answer(&format!("recent {seq}")));
    }
    app.track_arrivals(true);
    app.transcripts.get_mut(&id).unwrap().older_available = true;
    app.older_history_request(id).unwrap();
    app.reduce(AppEvent::Reply {
        then: crate::testing::backfill_then(&app, id),
        result: Ok(Reply::Events(
            (1..4)
                .rev()
                .map(|seq| event(seq, id, answer(&format!("old {seq}"))))
                .collect(),
        )),
    });
    assert!(app.reading_history());
    assert_eq!(count(&app, id), 0, "a re-minted history page is not news");

    deliver(&mut app, 13, id, answer("live while reading"));
    let unseen = app.arrivals.unseen(id).expect("the live arrival");
    assert_eq!(unseen.count, 1);
    // The arrival lies below the window, so no divider lands on an old cell.
    assert_eq!(unseen.first, None);
    assert_eq!(below_divider(&app), None);
    let visible = screen(&app);
    assert!(visible.contains("1 new ↓"), "{visible}");
}

#[test]
fn an_approval_record_inserted_above_seen_cells_is_new() {
    let (mut app, id) = app_with_agent();
    let call = ToolCall {
        id: ToolCallId::new(),
        provider_call_id: "toolu_1".into(),
        name: "bash".into(),
        input: serde_json::json!({"cmd": "git push"}),
        agent_id: id,
        task_id: None,
        invocation_id: None,
        resources: vec![],
        idempotency_key: None,
        requested_at: now(),
    };
    let call_id = call.id;
    deliver(
        &mut app,
        1,
        id,
        EventKind::ToolRequested {
            call,
            side_effect: SideEffectClass::External,
        },
    );
    let approval = ApprovalId::new();
    deliver(
        &mut app,
        2,
        id,
        EventKind::ApprovalRequested {
            approval,
            call: call_id,
            tool: "bash".into(),
            description: "Run a command".into(),
            argument: Some("git push".into()),
            side_effect: SideEffectClass::External,
        },
    );
    app.track_arrivals(true);
    // Approved from another client: the record reads above the call it let through.
    deliver(
        &mut app,
        3,
        id,
        EventKind::ApprovalResolved {
            approval,
            decision: ApprovalDecision::Approved,
            by: Actor::user(),
            note: None,
        },
    );
    let t = &app.transcripts[&id];
    let record = t
        .cells
        .iter()
        .position(|c| matches!(c.model, CellModel::ApprovalRecord { .. }))
        .expect("an approval record");
    assert!(
        record + 1 < t.cells.len(),
        "the record is not the last cell"
    );
    assert_eq!(count(&app, id), 1);
    let below = below_divider(&app).expect("a divider");
    assert!(below.contains("git push"), "{below}");
}

fn read_call(id: AgentId, path: &str) -> EventKind {
    EventKind::ToolRequested {
        call: ToolCall {
            id: ToolCallId::new(),
            provider_call_id: "toolu_read".into(),
            name: "read_file".into(),
            input: serde_json::json!({ "path": path }),
            agent_id: id,
            task_id: None,
            invocation_id: None,
            resources: vec![],
            idempotency_key: None,
            requested_at: now(),
        },
        side_effect: SideEffectClass::ReadOnly,
    }
}

#[test]
fn a_live_exploration_is_new_and_counts_once_when_it_commits() {
    let (mut app, id) = app_with_agent();
    deliver(&mut app, 1, id, answer("working"));
    app.track_arrivals(true);
    // An exploration opens as the live cell, uncommitted.
    deliver(&mut app, 2, id, read_call(id, "src/lib.rs"));
    let live = app.transcripts[&id]
        .active
        .as_ref()
        .expect("an open explore group");
    assert!(matches!(live.model, CellModel::Explored { .. }));
    let explored = live.id;
    let unseen = app.arrivals.unseen(id).expect("the live exploration");
    assert_eq!(unseen.count, 1);
    assert_eq!(unseen.first, Some(explored));
    let below = below_divider(&app).expect("a divider above the live cell");
    assert!(below.contains("Exploring"), "{below}");
    // A reply commits the group under the same id: counted once, still first.
    deliver(&mut app, 3, id, answer("found it"));
    assert!(app.transcripts[&id].active.is_none());
    let unseen = app.arrivals.unseen(id).expect("both arrivals");
    assert_eq!(unseen.count, 2);
    assert_eq!(unseen.first, Some(explored));
}

#[test]
fn a_promoted_message_counts_beside_newer_arrivals() {
    let (mut app, id) = app_with_agent();
    deliver(&mut app, 1, id, answer("working"));
    let item = message(id, 1, "status from a peer");
    deliver(
        &mut app,
        2,
        id,
        EventKind::InboxDelivered { item: item.clone() },
    );
    // The standard view hides the pending message, so the operator has not seen it.
    app.track_arrivals(true);
    deliver(&mut app, 3, id, answer("a newer reply"));
    // Promotion appends the message under its older id.
    deliver(&mut app, 4, id, consumed(&item));
    assert!(matches!(
        &app.transcripts[&id].cells.last().unwrap().model,
        CellModel::User { text, .. } if text == "status from a peer"
    ));
    assert_eq!(count(&app, id), 2);
    assert_eq!(below_divider(&app).as_deref(), Some("• a newer reply"));
}

#[test]
fn a_message_promoted_below_a_seen_reply_is_new_and_keeps_later_arrivals() {
    let (mut app, id) = app_with_agent();
    deliver(&mut app, 1, id, answer("working"));
    let item = message(id, 1, "status from a peer");
    deliver(
        &mut app,
        2,
        id,
        EventKind::InboxDelivered { item: item.clone() },
    );
    deliver(&mut app, 3, id, answer("a seen reply"));
    // The operator has seen the reply, newer than the hidden pending message.
    app.track_arrivals(true);
    // Promotion appends the message under an id older than the seen reply.
    deliver(&mut app, 4, id, consumed(&item));
    let promoted = app.transcripts[&id].cells.last().unwrap().id;
    let unseen = app.arrivals.unseen(id).expect("the promoted message");
    assert_eq!(unseen.count, 1);
    assert_eq!(unseen.first, Some(promoted));
    // A later arrival adds to the count instead of hiding the promoted one.
    deliver(&mut app, 5, id, answer("a later reply"));
    let unseen = app.arrivals.unseen(id).expect("both arrivals");
    assert_eq!(unseen.count, 2);
    assert_eq!(unseen.first, Some(promoted));
}

#[test]
fn a_message_seen_while_pending_is_not_new_once_promoted() {
    let (mut app, id) = app_with_agent();
    app.view_mode = "focus".into();
    app.details = true;
    let item = message(id, 1, "status from a peer");
    deliver(
        &mut app,
        1,
        id,
        EventKind::InboxDelivered { item: item.clone() },
    );
    app.track_arrivals(true);
    deliver(&mut app, 2, id, consumed(&item));
    assert_eq!(count(&app, id), 0);
}

#[test]
fn named_only_entries_are_not_counted_in_the_standard_view() {
    let (mut app, id) = app_with_agent();
    deliver(&mut app, 1, id, answer("working"));
    app.track_arrivals(true);
    let t = app.transcripts.get_mut(&id).unwrap();
    let hidden = t.push(
        now(),
        CellModel::Assistant {
            text: "supplemental".into(),
        },
    );
    t.named_only.insert(hidden);
    app.track_arrivals(false);
    assert_eq!(count(&app, id), 0);
    // The named presentation shows it, so it counts there.
    app.view_mode = "focus".into();
    app.details = true;
    app.track_arrivals(false);
    assert_eq!(count(&app, id), 1);
}

#[test]
fn a_pending_message_the_view_shows_is_counted_and_carries_the_divider() {
    let (mut app, id) = app_with_agent();
    app.view_mode = "focus".into();
    app.details = true;
    deliver(&mut app, 1, id, answer("working"));
    app.track_arrivals(true);
    deliver(
        &mut app,
        2,
        id,
        EventKind::InboxDelivered {
            item: message(id, 1, "status from a peer"),
        },
    );
    assert_eq!(app.transcripts[&id].pending_messages.len(), 1);
    assert_eq!(count(&app, id), 1);
    let below = below_divider(&app).expect("a divider");
    assert!(below.contains("status from a peer"), "{below}");
}

fn wheel(column: u16, row: u16) -> MouseEvent {
    MouseEvent {
        kind: MouseEventKind::ScrollDown,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    }
}

fn with_arrival() -> (App, AgentId) {
    let (mut app, id) = app_with_agent();
    deliver(&mut app, 1, id, answer("working"));
    app.track_arrivals(true);
    deliver(&mut app, 2, id, answer("news"));
    assert_eq!(count(&app, id), 1);
    (app, id)
}

#[test]
fn the_wheel_over_the_file_viewer_clears_what_was_new() {
    let (mut app, id) = with_arrival();
    app.viewer.open = true;
    let mut cache = ViewCache::default();
    cache.viewer_area = ratatui::layout::Rect::new(0, 0, 50, 20);
    app.dispatch_mouse_at(wheel(5, 5), &mut cache, std::time::Instant::now());
    assert_eq!(app.arrivals.unseen(id), None);
}

#[test]
fn the_wheel_over_an_unhandled_area_clears_what_was_new_and_redraws() {
    let (mut app, id) = with_arrival();
    // No pane was painted, so nothing handles the wheel.
    let mut cache = ViewCache::default();
    app.dirty = false;
    app.dispatch_mouse_at(wheel(5, 5), &mut cache, std::time::Instant::now());
    assert_eq!(app.arrivals.unseen(id), None);
    assert!(app.dirty, "clearing the divider must repaint the frame");
}

fn mouse_at(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
    MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    }
}

#[test]
fn the_wheel_during_a_drag_keeps_the_divider_under_the_selection() {
    use crossterm::event::MouseButton;
    let (mut app, id) = app_with_agent();
    deliver(&mut app, 1, id, answer("working"));
    app.track_arrivals(true);
    deliver(&mut app, 2, id, answer("news line one\n\nnews line two"));
    app.size = (100, 30);
    let mut cache = ViewCache::default();
    let painted = crate::testing::render_with(&app, &mut cache, 100, 30);
    let row = painted
        .lines()
        .position(|l| l.contains("news line one"))
        .expect("the first body row is painted") as u16;
    assert!(painted.contains(" new ──"), "{painted}");
    let x = cache.regions.transcript.x;
    let t = std::time::Instant::now();
    let left = MouseButton::Left;
    app.dispatch_mouse_at(mouse_at(MouseEventKind::Down(left), x, row), &mut cache, t);
    app.dispatch_mouse_at(mouse_at(MouseEventKind::Drag(left), 60, row), &mut cache, t);
    app.dispatch_mouse_at(mouse_at(MouseEventKind::ScrollDown, 60, row), &mut cache, t);
    assert_eq!(count(&app, id), 1, "a wheel inside a drag is not input");
    let effects = app.dispatch_mouse_at(mouse_at(MouseEventKind::Up(left), 60, row), &mut cache, t);
    let copied = effects.iter().find_map(|e| match e {
        Effect::Copy(text) => Some(text.as_str()),
        _ => None,
    });
    assert!(
        copied.is_some_and(|c| c.contains("news line one")),
        "{copied:?}"
    );
}

#[test]
fn only_typed_keys_clear_arrivals_after_a_terminal_reply() {
    let (mut app, id) = with_arrival();
    let reply = std::iter::once(KeyEvent::new(KeyCode::Char(']'), KeyModifiers::ALT))
        .chain(
            "10;rgb:d0d0/d0d0/d0d0"
                .chars()
                .map(|c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)),
        )
        .chain(std::iter::once(KeyEvent::new(
            KeyCode::Char('\\'),
            KeyModifiers::ALT,
        )));
    for key in reply {
        assert!(app.reduce(AppEvent::Key(key)).is_empty());
        assert_eq!(count(&app, id), 1, "{key:?}");
    }
    assert!(app.input.text.is_empty());
    app.reduce(key(KeyCode::Char('x')));
    assert_eq!(count(&app, id), 0);
    assert_eq!(app.input.text, "x");
}

#[test]
fn a_held_key_clears_arrivals_when_it_is_dispatched_on_a_tick() {
    let (mut app, id) = with_arrival();
    app.now -= chrono::Duration::seconds(1);
    let opener = KeyEvent::new(KeyCode::Char(']'), KeyModifiers::ALT);
    app.reduce(AppEvent::Key(opener));
    assert_eq!(count(&app, id), 1);
    assert!(app.terminal_replies.deadline().is_some());

    app.reduce(AppEvent::Tick { frames: 1 });
    assert!(app.terminal_replies.deadline().is_none());
    assert_eq!(count(&app, id), 0);
}

#[test]
fn typing_on_an_unchanged_transcript_keeps_the_pending_watermark() {
    let (mut app, id) = app_with_agent();
    deliver(&mut app, 1, id, answer("working"));
    let item = message(id, 1, "status from a peer");
    deliver(
        &mut app,
        2,
        id,
        EventKind::InboxDelivered { item: item.clone() },
    );
    app.reduce(key(KeyCode::Char('a')));
    let rebases = app.arrivals.rebases;
    for c in "bcdef".chars() {
        app.reduce(key(KeyCode::Char(c)));
        assert!(!screen(&app).contains(" new ──"), "{}", screen(&app));
    }
    assert_eq!(app.input.text, "abcdef");
    assert_eq!(
        app.arrivals.rebases, rebases,
        "nothing changed under the input"
    );

    // The watermark kept still holds the message the view hid.
    deliver(&mut app, 3, id, consumed(&item));
    assert_eq!(count(&app, id), 1);
    let below = below_divider(&app).expect("a divider");
    assert!(below.contains("status from a peer"), "{below}");
    app.reduce(key(KeyCode::Char('g')));
    assert_eq!(
        app.arrivals.rebases,
        rebases + 1,
        "a new cell moves the mark"
    );
    assert_eq!(count(&app, id), 0);
    assert!(!screen(&app).contains(" new ──"), "{}", screen(&app));

    // A view that filters pending messages differently takes a fresh mark.
    app.view_mode = "focus".into();
    app.details = true;
    app.reduce(key(KeyCode::Char('h')));
    assert_eq!(app.arrivals.rebases, rebases + 2);
}
