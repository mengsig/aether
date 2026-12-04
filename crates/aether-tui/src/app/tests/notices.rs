//! Posted notices through the renderer: a titled trigger keeps its source,
//! a note's level reads without colour, and find reveals a clipped subject.
use super::*;
use aether_core::id::InboxItemId;
use aether_core::inbox::{InboxItem, InboxKind};
use aether_core::note::{NOTE_EVENT, Note, NoteContext, NoteLevel};
use ratatui::Terminal;
use ratatui::backend::TestBackend;

fn deliver(app: &mut App, seq: u64, id: AgentId, kind: EventKind) {
    app.reduce(AppEvent::Frame(SubscriptionFrame::Event(Box::new(event(
        seq, id, kind,
    )))));
}

fn trigger(id: AgentId, seq: u64, source: &str, payload: serde_json::Value) -> EventKind {
    EventKind::InboxDelivered {
        item: InboxItem {
            id: InboxItemId::new(),
            agent_id: id,
            seq,
            kind: InboxKind::ExternalTrigger {
                source: source.into(),
                payload,
                operator: false,
            },
            delivered_at: now(),
        },
    }
}

fn note(level: NoteLevel, text: &str) -> EventKind {
    note_marked(level, text, false)
}

fn note_marked(level: NoteLevel, text: &str, important: bool) -> EventKind {
    let note = Note {
        text: text.into(),
        links: Vec::new(),
        context: NoteContext::None,
        level,
        important,
    };
    EventKind::Custom {
        name: NOTE_EVENT.into(),
        payload: serde_json::to_value(note).expect("a note serializes"),
    }
}

#[test]
fn a_titled_external_trigger_keeps_its_source_in_both_display_modes() {
    let (mut app, id) = app_with_agent();
    let payload = serde_json::json!("Outcome (build-42): shipped");
    deliver(&mut app, 1, id, trigger(id, 1, "github", payload));
    let compact = crate::testing::render_to(&app, 120, 30);
    assert!(compact.contains("Outcome · github / build-42"), "{compact}");
    assert!(compact.contains("│ shipped"), "{compact}");

    app.reduce(ctrl_key(KeyCode::Char('t')));
    assert!(app.details);
    let details = crate::testing::render_to(&app, 120, 30);
    assert!(details.contains("Outcome · github / build-42"), "{details}");
    assert!(details.contains("│ shipped"), "{details}");
}

#[test]
fn titled_applied_and_refused_notes_name_their_level_without_colour() {
    for (level, header) in [
        (NoteLevel::Applied, "Applied: Outcome · qi_01EXAMPLE"),
        (NoteLevel::Refused, "Refused: Outcome · qi_01EXAMPLE"),
        (NoteLevel::Info, "Outcome · qi_01EXAMPLE"),
    ] {
        let (mut app, id) = app_with_agent();
        deliver(
            &mut app,
            1,
            id,
            note(level, "Outcome (qi_01EXAMPLE): Done: merged"),
        );
        // The rendered symbols alone: no hue tells the levels apart.
        let shown = crate::testing::render_to(&app, 120, 30);
        assert!(shown.contains(header), "{level:?}: {shown}");
        assert!(shown.contains("│ Done: merged"), "{level:?}: {shown}");
    }
    let (mut app, id) = app_with_agent();
    deliver(
        &mut app,
        1,
        id,
        note(NoteLevel::Refused, "Refused (qi_01EXAMPLE): stale"),
    );
    let shown = crate::testing::render_to(&app, 120, 30);
    assert!(shown.contains("Refused · qi_01EXAMPLE"), "{shown}");
    assert!(
        !shown.contains("Refused: "),
        "the title already names it: {shown}"
    );
}

#[test]
fn an_important_note_names_its_level_in_its_post_header() {
    for (level, header) in [
        (NoteLevel::Applied, "Applied: Outcome · i "),
        (NoteLevel::Refused, "Refused: Outcome · i "),
        (NoteLevel::Info, "╌╌ Outcome · i "),
    ] {
        let (mut app, id) = app_with_agent();
        deliver(
            &mut app,
            1,
            id,
            note_marked(level, "Outcome (i): denied", true),
        );
        for details in [false, true] {
            if details {
                app.reduce(ctrl_key(KeyCode::Char('t')));
            }
            assert_eq!(app.details, details);
            let shown = crate::testing::render_to(&app, 120, 30);
            assert!(shown.contains(header), "{level:?}: {shown}");
            assert!(shown.contains("│ denied"), "{level:?}: {shown}");
        }
    }
    let (mut app, id) = app_with_agent();
    deliver(
        &mut app,
        1,
        id,
        note_marked(NoteLevel::Refused, "The deploy was declined", true),
    );
    let shown = crate::testing::render_to(&app, 120, 30);
    assert!(shown.contains("╌╌ Refused ╌"), "{shown}");
}

#[test]
fn a_header_cut_at_a_narrow_width_still_names_the_note_level() {
    let text = "Deployment Authorization (i): merged";
    for (level, word) in [
        (NoteLevel::Applied, "Applied"),
        (NoteLevel::Refused, "Refused"),
    ] {
        let (mut app, id) = app_with_agent();
        app.board.open = false;
        app.reduce(AppEvent::Resize(28, 30));
        deliver(&mut app, 1, id, note(level, text));
        let shown = crate::testing::render_to(&app, 28, 30);
        let header = shown
            .lines()
            .find(|row| row.contains("Deploy"))
            .unwrap_or_else(|| panic!("the header is drawn:\n{shown}"));
        assert!(header.contains(&format!("{word}: Deploy")), "{header}");
        assert!(
            header.trim_end().ends_with('…'),
            "the title is cut: {header}"
        );
        assert!(shown.contains("│ merged"), "{shown}");
        assert!(!shown.contains("Authorization"), "{shown}");

        app.reduce(ctrl_key(KeyCode::Char('t')));
        let details = crate::testing::render_to(&app, 28, 30);
        let whole = details
            .lines()
            .find(|row| row.contains("Authorization"))
            .unwrap_or_else(|| panic!("details give the cut title whole:\n{details}"));
        assert!(whole.starts_with("│ "), "{details}");
    }
}

/// The rendered rows, and whether each cell is drawn as the current find hit.
pub(super) fn frame(app: &App, w: u16, h: u16) -> (String, Vec<Vec<bool>>) {
    let mut terminal = Terminal::new(TestBackend::new(w, h)).expect("a test terminal");
    let mut cache = crate::ui::transcript::ViewCache::default();
    terminal
        .draw(|frame| crate::ui::render(frame, app, &mut cache))
        .expect("draw");
    let buffer = terminal.backend().buffer();
    let rows = buffer.content().chunks(usize::from(w));
    let text = rows
        .clone()
        .map(|row| row.iter().map(|c| c.symbol()).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n");
    let hit = app.theme.find_hit(true).add_modifier;
    assert!(!hit.is_empty(), "the current hit has a weight of its own");
    let current = rows
        .map(|row| row.iter().map(|c| c.modifier.contains(hit)).collect())
        .collect();
    (text, current)
}

#[test]
fn find_reveals_a_match_in_a_clipped_notice_subject() {
    let (mut app, id) = app_with_agent();
    app.board.open = false;
    app.reduce(AppEvent::Resize(60, 30));
    let subject = "qi_01M8VW48B1WG7E9RNGNSQCVPNB-release-candidate-tail";
    deliver(
        &mut app,
        1,
        id,
        note(NoteLevel::Info, &format!("Outcome ({subject}): Done")),
    );
    let (compact, _) = frame(&app, 60, 30);
    assert!(compact.contains("Outcome · qi_01M8"), "{compact}");
    assert!(
        !compact.contains("candidate-tail"),
        "the header cuts it: {compact}"
    );

    app.reduce(ctrl_key(KeyCode::Char('f')));
    app.reduce(AppEvent::Paste("candidate-tail".into()));
    assert_eq!(
        app.bottom.find.as_ref().map(|bar| bar.matches.len()),
        Some(1)
    );
    app.reduce(key(KeyCode::Enter));
    assert!(!app.details, "find opens the row, not every row");

    let (shown, current) = frame(&app, 60, 30);
    let (row, text) = shown
        .lines()
        .enumerate()
        .find(|(_, row)| row.contains("candidate-tail") && !row.contains("find "))
        .unwrap_or_else(|| panic!("the match is on screen:\n{shown}"));
    assert!(
        text.starts_with("│ "),
        "details give the subject whole: {shown}"
    );
    let col = text[..text.find("candidate-tail").expect("the match")]
        .chars()
        .count();
    let hit = &current[row][col..col + "candidate-tail".len()];
    assert!(
        hit.iter().all(|&on| on),
        "the current hit is drawn: {shown}"
    );
}

/// The viewer takes half the columns, so a header whole at 120 is cut at 60.
#[test]
fn find_reveals_a_subject_the_file_viewer_narrows_the_header_past() {
    let (mut app, id) = app_with_agent();
    app.board.open = false;
    app.reduce(AppEvent::Resize(120, 30));
    let subject = "qi_01M8VW48B1WG7E9RNGNSQCVPNB-release-candidate-tail";
    deliver(
        &mut app,
        1,
        id,
        note(NoteLevel::Info, &format!("Outcome ({subject}): Done")),
    );
    app.reduce(ctrl_key(KeyCode::Char('f')));
    app.reduce(AppEvent::Paste("candidate-tail".into()));
    assert!(
        frame(&app, 120, 30)
            .0
            .lines()
            .any(|row| row.contains("Outcome ·") && row.contains("candidate-tail"))
    );
    let scans = crate::ui::bottom::find::scans(app.bottom.find.as_ref().unwrap());
    app.viewer.open = true;
    assert!(crate::viewer::visible(&app));
    app.reduce(AppEvent::Resize(120, 30));
    assert_eq!(
        crate::ui::bottom::find::scans(app.bottom.find.as_ref().unwrap()),
        scans,
        "source fields do not depend on pane width"
    );
    assert!(!app.details, "find opens the row, not every row");
    let (shown, current) = frame(&app, 120, 30);
    let (row, text) = shown
        .lines()
        .enumerate()
        .find(|(_, row)| row.contains("candidate-tail") && !row.contains("find "))
        .unwrap_or_else(|| panic!("the match is on screen:\n{shown}"));
    assert!(text.starts_with("│ "), "the row gives it whole: {shown}");
    let col = text[..text.find("candidate-tail").expect("the match")]
        .chars()
        .count();
    let hit = &current[row][col..col + "candidate-tail".len()];
    assert!(hit.iter().all(|&on| on), "the hit is drawn: {shown}");
}

#[test]
fn a_clipped_title_and_its_detail_copy_count_as_one_occurrence() {
    for details in [false, true] {
        let (mut app, id) = app_with_agent();
        app.board.open = false;
        app.reduce(AppEvent::Resize(60, 30));
        let subject = format!("{}echo-tail", "echo-".repeat(8));
        deliver(
            &mut app,
            1,
            id,
            note(NoteLevel::Info, &format!("Outcome ({subject}): echo-tail")),
        );
        if details {
            app.reduce(ctrl_key(KeyCode::Char('t')));
        }
        app.reduce(ctrl_key(KeyCode::Char('f')));
        app.reduce(AppEvent::Paste("echo-tail".into()));
        for in_subject in [true, false] {
            let bar = app.bottom.find.as_ref().unwrap();
            assert_eq!(bar.matches.len(), 2, "one subject and one body");
            let (text, marked) = frame(&app, 60, 30);
            let selected: Vec<_> = text
                .lines()
                .zip(marked)
                .filter(|(row, _)| !row.contains("find "))
                .filter(|(row, styles)| {
                    row.match_indices("echo-tail").any(|(at, _)| {
                        let col = row[..at].chars().count();
                        styles[col..col + 9].iter().all(|on| *on)
                    })
                })
                .map(|(row, _)| row)
                .collect();
            assert_eq!(selected.len(), 1, "{text}");
            assert_eq!(selected[0].contains("echo-echo-"), in_subject, "{text}");
            assert_eq!(app.details, details);
            app.reduce(key(KeyCode::Enter));
        }
    }
}
