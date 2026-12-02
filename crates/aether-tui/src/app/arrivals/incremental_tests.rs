use aether_client::SubscriptionFrame;
use aether_core::agent::WaitCondition;
use aether_core::event::{Actor, Event, EventDraft, EventKind};
use aether_core::id::{EventId, InboxItemId, InvocationId, MessageId, ToolCallId};
use aether_core::inbox::{InboxItem, InboxKind};
use aether_core::model::{ContentBlock, MessageRole};
use aether_core::tool::{SideEffectClass, ToolCall};
use aether_protocol::Delta;

use super::*;
use crate::AppEvent;
use crate::testing::{app_with_transcript, push_message};

fn deliver(app: &mut App, agent: AgentId, kind: EventKind) {
    let seq = app.transcripts[&agent].max_seq + 1;
    let event = Event::from_draft(
        EventDraft::new(Actor::System, kind).agent(agent),
        EventId::new(),
        seq,
        app.now,
    );
    app.reduce(AppEvent::Frame(SubscriptionFrame::Event(Box::new(event))));
    assert_matches_scan(app, agent);
}

fn assert_matches_scan(app: &App, agent: AgentId) {
    let transcript = &app.transcripts[&agent];
    let live = transcript.live_state();
    let mark = &app.arrivals.marks[&agent];
    let (mut first, count) = Arrivals::scan(live, View::of(app, agent), mark);
    assert_eq!(first.is_some(), count > 0);
    if transcript.live.is_some() {
        first = None;
    }
    let expected = (count > 0).then_some(Unseen { first, count });
    assert_eq!(
        app.arrivals.unseen(agent),
        expected,
        "at seq {}",
        live.max_seq
    );
}

#[test]
fn a_live_wait_can_move_below_a_reply_and_commits_under_the_same_id() {
    let mut app = app_with_transcript(&[]);
    let agent = app.selected.unwrap();
    deliver(
        &mut app,
        agent,
        EventKind::AgentWaiting {
            condition: WaitCondition::MessageFrom {
                agent: AgentId::new(),
            },
        },
    );
    let wait = app.transcripts[&agent].active.as_ref().unwrap().id;
    assert_eq!(
        app.arrivals.unseen(agent),
        Some(Unseen {
            first: Some(wait),
            count: 1
        })
    );

    push_message(
        &mut app,
        agent,
        MessageRole::Assistant,
        "committed above the wait",
    );
    assert_matches_scan(&app, agent);
    let before_commit = app.arrivals.unseen(agent).unwrap();
    assert_eq!(before_commit.count, 2);
    assert_ne!(before_commit.first, Some(wait));

    deliver(
        &mut app,
        agent,
        EventKind::AgentResumed {
            reason: "wait ended".into(),
            via: None,
        },
    );
    let transcript = &app.transcripts[&agent];
    assert!(transcript.active.is_none());
    assert_eq!(transcript.cells.last().unwrap().id, wait);
    assert_eq!(app.arrivals.unseen(agent), Some(before_commit));
}

#[test]
fn a_live_wait_pulses_on_its_own_row_beneath_the_divider() {
    use crate::ui::theme::ColorDepth;
    use crate::ui::theme::tokens::{Rgb, TerminalPalette, Theme, ThemeMode, ThemeSpec};

    let mut app = app_with_transcript(&[]);
    app.theme = Theme::resolve(ThemeSpec {
        mode: ThemeMode::Dark,
        depth: ColorDepth::Truecolor,
        palette: Some(TerminalPalette {
            fg: Rgb(229, 231, 237),
            bg: Rgb(16, 20, 26),
        }),
        ..ThemeSpec::default()
    });
    assert_ne!(app.theme.pulse(0.0).fg, app.theme.pulse(1.0).fg);
    let agent = app.selected.unwrap();
    let phase_offset = app.now.timestamp_millis().rem_euclid(1_600);
    app.now -= chrono::Duration::milliseconds(phase_offset);
    deliver(
        &mut app,
        agent,
        EventKind::AgentWaiting {
            condition: WaitCondition::MessageFrom {
                agent: AgentId::new(),
            },
        },
    );
    assert_eq!(app.arrivals.unseen(agent).unwrap().count, 1);
    let (divider_before, wait_before) = wait_colors(&app);
    app.now += chrono::Duration::milliseconds(800);
    let (divider_after, wait_after) = wait_colors(&app);
    assert_eq!(divider_before, divider_after);
    assert_ne!(wait_before, wait_after);
}

fn wait_colors(app: &App) -> (ratatui::style::Color, ratatui::style::Color) {
    use ratatui::{Terminal, backend::TestBackend};

    let mut terminal = Terminal::new(TestBackend::new(100, 22)).unwrap();
    let mut cache = crate::ui::transcript::ViewCache::default();
    terminal
        .draw(|frame| crate::ui::render(frame, app, &mut cache))
        .unwrap();
    let color = |prefix| {
        terminal
            .backend()
            .buffer()
            .content()
            .chunks(100)
            .find_map(|row| {
                let text = row.iter().map(|cell| cell.symbol()).collect::<String>();
                text.starts_with(prefix).then(|| row[0].fg)
            })
            .unwrap_or_else(|| panic!("missing row starting with {prefix:?}"))
    };
    (color("── 1 new"), color("• Waiting for"))
}

fn request_tool(app: &mut App, agent: AgentId) -> ToolCallId {
    let id = ToolCallId::new();
    deliver(
        app,
        agent,
        EventKind::ToolRequested {
            call: ToolCall {
                id,
                provider_call_id: id.to_string(),
                name: "bash".into(),
                input: serde_json::json!({"command": "cargo fmt --check"}),
                agent_id: agent,
                task_id: None,
                invocation_id: None,
                resources: Vec::new(),
                idempotency_key: None,
                requested_at: app.now,
            },
            side_effect: SideEffectClass::ReadOnly,
        },
    );
    id
}

fn fail_tool(app: &mut App, agent: AgentId, call: ToolCallId) {
    deliver(
        app,
        agent,
        EventKind::ToolFailed {
            call,
            error: "format check failed".into(),
            retryable: false,
            duration_ms: None,
        },
    );
}

fn deliver_pending(app: &mut App, agent: AgentId) -> InboxItem {
    let item = InboxItem {
        id: InboxItemId::new(),
        agent_id: agent,
        seq: app.transcripts[&agent].max_seq + 1,
        delivered_at: app.now,
        kind: InboxKind::Message {
            from: Actor::agent(AgentId::new()),
            content: vec![ContentBlock::text("status from a peer")],
            message_id: MessageId::new(),
        },
    };
    deliver(app, agent, EventKind::InboxDelivered { item: item.clone() });
    assert_eq!(app.transcripts[&agent].pending_messages.len(), 1);
    item
}

#[test]
fn incremental_arrivals_match_a_full_scan_across_mixed_events() {
    let mut app = app_with_transcript(&[]);
    let agent = app.selected.unwrap();
    let transcript = app.transcripts.get_mut(&agent).unwrap();
    for _ in 0..1_500 {
        transcript.push_for_test(
            app.now,
            CellModel::Assistant {
                text: "older reply".into(),
            },
        );
    }
    app.track_arrivals(true);
    assert_matches_scan(&app, agent);
    assert_eq!(app.arrivals.unseen(agent), None);

    for _ in 0..32 {
        app.view_mode = "standard".into();
        let pending = deliver_pending(&mut app, agent);
        app.note_mouse_input();
        assert_matches_scan(&app, agent);
        app.view_mode = "focus".into();
        app.track_arrivals(false);
        assert_matches_scan(&app, agent);
        let first = request_tool(&mut app, agent);
        let second = request_tool(&mut app, agent);
        fail_tool(&mut app, agent, second);
        let before = app.arrivals.unseen(agent).unwrap();
        fail_tool(&mut app, agent, first);
        let folded = app.arrivals.unseen(agent).unwrap();
        assert_eq!(
            before.count, folded.count,
            "the first failure folds the second"
        );
        push_message(&mut app, agent, MessageRole::Assistant, "a later reply");
        assert_matches_scan(&app, agent);
        deliver(
            &mut app,
            agent,
            EventKind::InboxConsumed {
                items: vec![pending.id],
                up_to: pending.seq,
            },
        );
        assert!(app.transcripts[&agent].pending_messages.is_empty());
    }
}

#[test]
fn unchanged_events_visit_no_cells_and_each_append_visits_one() {
    let mut app = app_with_transcript(&[]);
    let agent = app.selected.unwrap();
    let transcript = app.transcripts.get_mut(&agent).unwrap();
    for _ in 0..4_000 {
        transcript.push_for_test(
            app.now,
            CellModel::Assistant {
                text: "older reply".into(),
            },
        );
    }
    app.track_arrivals(true);
    let before = app.arrivals.projection.visited;
    push_message(&mut app, agent, MessageRole::Assistant, "the arrival");
    assert_eq!(app.arrivals.projection.visited - before, 1);
    let invocation = InvocationId::new();
    for _ in 0..128 {
        app.reduce(AppEvent::Tick { frames: 1 });
        app.reduce(AppEvent::Frame(SubscriptionFrame::Delta {
            agent,
            invocation,
            delta: Delta::Text {
                text: "streamed".into(),
            },
        }));
    }
    assert_eq!(app.arrivals.projection.visited - before, 1);
    assert_eq!(app.arrivals.unseen(agent).unwrap().count, 1);
    assert_matches_scan(&app, agent);
}

#[test]
fn evicting_an_old_notice_updates_only_the_removed_and_added_cells() {
    let mut app = app_with_transcript(&[]);
    let agent = app.selected.unwrap();
    for i in 0..64 {
        let transcript = app.transcripts.get_mut(&agent).unwrap();
        transcript.client_error(app.now, format!("notice {i}"));
    }
    app.track_arrivals(false);
    assert_matches_scan(&app, agent);
    let before = app.arrivals.unseen(agent).unwrap();
    assert_eq!(before.count, 64);

    let visits = app.arrivals.projection.visited;
    app.transcripts
        .get_mut(&agent)
        .unwrap()
        .client_error(app.now, "replacement notice".into());
    app.track_arrivals(false);
    assert_matches_scan(&app, agent);
    let after = app.arrivals.unseen(agent).unwrap();
    assert_eq!(after.count, 64);
    assert_ne!(before.first, after.first);
    assert_eq!(app.arrivals.projection.visited - visits, 2);
}
