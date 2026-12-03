//! schedules reducer regressions.
use super::*;
use crate::ui::views::ViewKind;

#[test]
fn schedules_view_requests_history_and_confirms_cancellation() {
    use aether_core::schedule::ScheduleAction;
    let (mut app, target) = app_with_agent();
    for c in "/schedules".chars() {
        app.reduce(key(KeyCode::Char(c)));
    }
    let effects = app.reduce(key(KeyCode::Enter));
    assert!(app.bottom.showing(ViewKind::Schedules));
    assert!(effects.iter().any(|effect| matches!(
        effect,
        Effect::Request {
            command: Command::ListSchedules { .. },
            ..
        }
    )));
    let job = crate::testing::schedule(target);
    let effects = app.on_reply(Then::Schedules, Ok(Reply::Schedules(vec![job.clone()])));
    assert!(effects.iter().any(|effect| matches!(effect, Effect::Request { command: Command::ScheduleHistory { id, .. }, .. } if *id == job.id)));
    let effects = app.reduce(key(KeyCode::Char('p')));
    assert!(effects.iter().any(|effect| matches!(effect, Effect::Request { command: Command::UpdateSchedule { id, action: ScheduleAction::Pause , idempotency_key: None, }, .. } if *id == job.id)));

    let armed = "c again to cancel";
    assert!(app.reduce(key(KeyCode::Char('c'))).is_empty());
    let text = crate::testing::render_to(&app, 120, 40);
    assert!(text.contains(armed), "the first c must ask:\n{text}");
    app.reduce(key(KeyCode::PageDown));
    let text = crate::testing::render_to(&app, 120, 40);
    assert!(!text.contains(armed), "any other key disarms:\n{text}");
    assert!(app.reduce(key(KeyCode::Char('c'))).is_empty());
    let effects = app.reduce(key(KeyCode::Char('c')));
    assert!(effects.iter().any(|effect| matches!(effect, Effect::Request { command: Command::UpdateSchedule { id, action: ScheduleAction::Cancel , idempotency_key: None, }, .. } if *id == job.id)));
}

#[test]
fn late_schedule_replies_feed_the_view_without_moving_another() {
    let (mut app, target) = app_with_agent();
    app.open_view(ViewKind::Usage);
    let job = crate::testing::schedule(target);
    let effects = app.on_reply(Then::Schedules, Ok(Reply::Schedules(vec![job.clone()])));
    assert_eq!(app.bottom.view_stack.len(), 1, "the open view stays alone");
    assert!(!app.bottom.showing(ViewKind::Schedules));
    // The `/schedules` view shows the first job's history until its cursor moves.
    assert!(matches!(
        &effects[..],
        [Effect::Request { command: Command::ScheduleHistory { id, .. }, .. }] if *id == job.id
    ));
    app.on_reply(
        Then::ScheduleHistory(job.id),
        Ok(Reply::ScheduleHistory(vec![])),
    );
    assert_eq!(app.schedules.history, Some((job.id, vec![])));
    // History for a job no longer listed is dropped.
    let gone = crate::testing::schedule(target);
    app.on_reply(
        Then::ScheduleHistory(gone.id),
        Ok(Reply::ScheduleHistory(vec![])),
    );
    assert_eq!(
        app.schedules.history.as_ref().map(|(id, _)| *id),
        Some(job.id)
    );
}

#[test]
fn stale_schedule_history_errors_leave_the_selected_job_unchanged() {
    let (mut app, target) = app_with_agent();
    app.open_view(ViewKind::Schedules);
    app.schedules.jobs = vec![crate::testing::schedule(target)];
    app.schedules.error = Some("current job error".into());
    let stale = crate::testing::schedule(target);
    let effects = app.on_reply(
        Then::ScheduleHistory(stale.id),
        Err(ClientError::Malformed("stale history error".into())),
    );
    assert!(effects.is_empty());
    assert_eq!(app.schedules.error.as_deref(), Some("current job error"));
}

/// `/providers` opens the usage view: it asks on open, and `r` asks again
/// once the first answer is in.
#[test]
fn the_providers_view_asks_on_open_and_on_r() {
    let (mut app, _) = app_with_agent();
    for c in "/providers".chars() {
        app.reduce(key(KeyCode::Char(c)));
    }
    app.dirty = false;
    let effects = app.reduce(key(KeyCode::Enter));
    assert_eq!(app.bottom.view_stack.len(), 1);
    assert!(
        effects.iter().any(|e| matches!(
            e,
            Effect::Request {
                command: Command::Providers,
                then: Then::Usage
            }
        )),
        "opening the view asks the daemon: {effects:?}"
    );
    assert!(app.dirty, "the render gate must see the view open");

    app.reduce(AppEvent::Reply {
        then: Then::Usage,
        result: Ok(Reply::Providers(vec![])),
    });
    assert!(app.providers.is_empty());
    app.dirty = false;
    let effects = app.reduce(key(KeyCode::Char('r')));
    assert!(
        effects.iter().any(|e| matches!(
            e,
            Effect::Request {
                command: Command::Providers,
                ..
            }
        )),
        "r refreshes: {effects:?}"
    );
    assert!(app.dirty);
    app.reduce(key(KeyCode::Esc));
    assert!(app.bottom.view_stack.is_empty());
}

/// R6b: a delivery names its schedule once the TUI lists it; Ctrl+T keeps the id.
#[test]
fn a_schedule_delivery_names_its_schedule_and_details_keep_the_id() {
    use aether_core::inbox::{InboxItem, InboxKind};
    let (mut app, target) = app_with_agent();
    let mut job = crate::testing::schedule(target);
    job.name = "bf4-tick".into();
    let delivered = |seq: u64| {
        let item = InboxItem {
            id: aether_core::id::InboxItemId::new(),
            agent_id: target,
            seq,
            kind: InboxKind::ExternalTrigger {
                source: format!("schedule:{}", job.id),
                payload: serde_json::json!("hello tick"),
                operator: false,
            },
            delivered_at: now(),
        };
        let event = event(seq, target, EventKind::InboxDelivered { item });
        AppEvent::Frame(SubscriptionFrame::Event(Box::new(event)))
    };
    let lists = |effects: &[Effect]| {
        effects.iter().any(|effect| {
            matches!(
                effect,
                Effect::Request {
                    command: Command::ListSchedules { .. },
                    ..
                }
            )
        })
    };
    let mut cache = crate::ui::transcript::ViewCache::default();
    let mut screen = |app: &App| crate::testing::render_with(app, &mut cache, 120, 30);

    assert!(
        lists(&app.reduce(delivered(10))),
        "an unlisted schedule is looked up"
    );
    let unknown = format!("Trigger · schedule:{}", job.id);
    assert!(screen(&app).contains(&unknown), "{}", screen(&app));

    app.on_reply(Then::Schedules, Ok(Reply::Schedules(vec![job.clone()])));
    let named = screen(&app);
    assert!(named.contains("Trigger · schedule bf4-tick"), "{named}");
    assert!(named.contains("│ hello tick"), "{named}");
    assert!(!named.contains(&job.id.to_string()), "{named}");

    app.reduce(ctrl_key(KeyCode::Char('t')));
    let details = screen(&app);
    let with_id = format!("Trigger · schedule bf4-tick ({})", job.id);
    assert!(details.contains(&with_id), "{details}");
    assert!(details.contains("│ hello tick"), "{details}");

    assert!(
        !lists(&app.reduce(delivered(11))),
        "a listed schedule asks nothing"
    );

    app.reduce(ctrl_key(KeyCode::Char('t')));
    let mut renamed = job.clone();
    renamed.name = "renamed-tick".into();
    app.on_reply(Then::Schedules, Ok(Reply::Schedules(vec![renamed])));
    let text = screen(&app);
    assert!(text.contains("Trigger · schedule renamed-tick"), "{text}");
    assert!(!text.contains("bf4-tick"), "{text}");
    app.on_reply(Then::Schedules, Ok(Reply::Schedules(vec![])));
    assert!(screen(&app).contains(&unknown));
}

#[test]
fn a_titled_schedule_delivery_still_identifies_the_schedule() {
    let (mut app, target) = app_with_agent();
    let mut job = crate::testing::schedule(target);
    job.name = "nightly-build".into();
    let delivery = schedule_delivery_with_payload(
        target,
        job.id,
        1,
        serde_json::json!("Outcome (build-42): shipped"),
    );
    app.on_reply(Then::Schedules, Ok(Reply::Schedules(vec![job.clone()])));
    app.reduce(AppEvent::Frame(SubscriptionFrame::Event(Box::new(
        delivery,
    ))));
    let compact = crate::testing::render_to(&app, 120, 30);
    assert!(
        compact.contains("Outcome · schedule nightly-build / build-42"),
        "{compact}"
    );
    assert!(compact.contains("│ shipped"), "{compact}");
    assert!(!compact.contains(&job.id.to_string()), "{compact}");

    app.reduce(ctrl_key(KeyCode::Char('t')));
    let details = crate::testing::render_to(&app, 120, 30);
    let source = format!("schedule nightly-build ({}) / build-42", job.id);
    assert!(details.contains(&source), "{details}");
    assert!(details.contains("│ shipped"), "{details}");
}

#[test]
fn find_searches_a_titled_delivery_under_its_listed_schedule_name() {
    let (mut app, target) = app_with_agent();
    app.board.open = false;
    app.reduce(AppEvent::Resize(80, 30));
    let mut job = crate::testing::schedule(target);
    job.name = "nightly-integration-build-for-the-whole-release-train-unique-tail".into();
    let delivery = schedule_delivery_with_payload(
        target,
        job.id,
        1,
        serde_json::json!("Outcome (build-42): shipped"),
    );
    app.on_reply(Then::Schedules, Ok(Reply::Schedules(vec![job])));
    app.reduce(AppEvent::Frame(SubscriptionFrame::Event(Box::new(
        delivery,
    ))));
    let compact = crate::testing::render_to(&app, 80, 30);
    assert!(compact.contains("Outcome · schedule nightly-"), "{compact}");
    assert!(
        !compact.contains("unique-tail") && !compact.contains("build-42"),
        "the listed name cuts the header: {compact}"
    );

    app.reduce(ctrl_key(KeyCode::Char('f')));
    app.reduce(AppEvent::Paste("unique-tail".into()));
    assert_eq!(
        app.bottom.find.as_ref().map(|bar| bar.matches.len()),
        Some(1),
        "find searches the name the transcript draws"
    );
    app.reduce(key(KeyCode::Enter));
    assert!(!app.details, "find opens the row, not every row");
    let details = crate::testing::render_to(&app, 80, 30);
    let row = details
        .lines()
        .find(|row| row.contains("unique-tail") && !row.contains("find "))
        .unwrap_or_else(|| panic!("the match is on screen:\n{details}"));
    assert!(row.starts_with("│ "), "{details}");
    assert!(details.contains("build-42"), "{details}");
}

/// An app showing a titled delivery from the listed schedule `nightly`,
/// under a listing whose compact preview hides `ux-file-03`.
fn nightly_delivery() -> (App, aether_core::id::ScheduleId) {
    nightly_delivery_of(serde_json::json!("Outcome (build-42): shipped"))
}

fn nightly_delivery_of(payload: serde_json::Value) -> (App, aether_core::id::ScheduleId) {
    use crate::app::transcript::{CallStatus, CellModel};
    let (mut app, target) = app_with_agent();
    app.board.open = false;
    app.reduce(AppEvent::Resize(120, 40));
    let output = (1..=20)
        .map(|i| format!("ux-file-{i:02}.txt"))
        .collect::<Vec<_>>()
        .join("\n");
    let listing = CellModel::Exec {
        call: None,
        command: "ls".into(),
        status: CallStatus::Succeeded,
        output,
        exit: Some(0),
        duration_ms: Some(10),
        is_search: false,
        artifacts: Vec::new(),
    };
    let transcript = app
        .transcripts
        .get_mut(&target)
        .expect("the agent's transcript");
    transcript.push_for_test(now(), listing);
    let mut job = crate::testing::schedule(target);
    job.name = "nightly".into();
    let schedule = job.id;
    let delivery = schedule_delivery_with_payload(target, schedule, 1, payload);
    app.on_reply(Then::Schedules, Ok(Reply::Schedules(vec![job])));
    app.reduce(AppEvent::Frame(SubscriptionFrame::Event(Box::new(
        delivery,
    ))));
    (app, schedule)
}

fn find_count(app: &mut App, query: &str) -> Option<usize> {
    app.reduce(ctrl_key(KeyCode::Char('f')));
    app.reduce(AppEvent::Paste(query.into()));
    app.bottom.find.as_ref().map(|bar| bar.matches.len())
}

fn find_reveal(app: &App) -> Option<crate::app::transcript::CellId> {
    app.bottom.find.as_ref().and_then(|bar| bar.reveal)
}

/// Whether the transcript draws `phrase` as the current find hit; `None`
/// when no transcript row holds it.
fn drawn_as_current_hit(app: &App, phrase: &str) -> Option<bool> {
    let (shown, current) = super::notices::frame(app, 120, 40);
    let (row, text) = shown
        .lines()
        .enumerate()
        .find(|(_, row)| row.contains(phrase) && !row.contains("find "))?;
    let col = text[..text.find(phrase)?].chars().count();
    let cells = &current[row][col..col + phrase.chars().count()];
    Some(cells.iter().all(|&on| on))
}

#[test]
fn find_by_schedule_id_opens_only_that_row_with_details_off() {
    let (mut app, schedule) = nightly_delivery();
    let id = schedule.to_string();
    assert_eq!(
        drawn_as_current_hit(&app, &id),
        None,
        "compact leaves it out"
    );
    assert_eq!(find_count(&mut app, &id), Some(1));
    app.reduce(key(KeyCode::Enter));
    assert!(!app.details, "find leaves the details setting alone");
    assert!(find_reveal(&app).is_some());
    assert_eq!(drawn_as_current_hit(&app, &id), Some(true));
    let shown = crate::testing::render_to(&app, 120, 40);
    assert!(shown.contains("ux-file-02"), "{shown}");
    assert!(
        !shown.contains("ux-file-03"),
        "other rows stay compact: {shown}"
    );

    app.reduce(key(KeyCode::Esc));
    assert_eq!(drawn_as_current_hit(&app, &id), None, "compact again");
}

#[test]
fn find_by_schedule_id_matches_with_details_on() {
    let (mut app, schedule) = nightly_delivery();
    app.reduce(ctrl_key(KeyCode::Char('t')));
    let id = schedule.to_string();
    assert_eq!(find_count(&mut app, &id), Some(1));
    app.reduce(key(KeyCode::Enter));
    assert!(app.details, "find leaves the details setting alone");
    assert_eq!(drawn_as_current_hit(&app, &id), Some(true));
}

#[test]
fn find_on_a_visible_schedule_name_opens_nothing() {
    for details in [false, true] {
        let (mut app, schedule) = nightly_delivery();
        if details {
            app.reduce(ctrl_key(KeyCode::Char('t')));
        }
        assert_eq!(
            find_count(&mut app, "nightly"),
            Some(1),
            "details {details}"
        );
        app.reduce(key(KeyCode::Enter));
        assert_eq!(app.details, details, "find never toggles details");
        assert_eq!(find_reveal(&app), None, "the match is already on screen");
        assert_eq!(drawn_as_current_hit(&app, "nightly"), Some(true));
        let id_shown = drawn_as_current_hit(&app, &schedule.to_string()).is_some();
        assert_eq!(id_shown, details, "the row keeps the form it had");
    }
}

/// `nightly / build-42` is drawn only without the id that details put between.
#[test]
fn find_counts_a_compact_only_phrase_whatever_the_details_setting() {
    let phrase = "nightly / build-42";
    for details in [false, true] {
        let (mut app, _) = nightly_delivery();
        if details {
            app.reduce(ctrl_key(KeyCode::Char('t')));
        }
        assert_eq!(find_count(&mut app, phrase), Some(1), "details {details}");
        app.reduce(key(KeyCode::Enter));
        assert_eq!(app.details, details, "find never toggles details");
        assert_eq!(find_reveal(&app), None, "no detail holds the phrase");
        let drawn = drawn_as_current_hit(&app, phrase);
        assert_eq!(drawn, (!details).then_some(true), "details {details}");
    }
}

/// At 60 columns the id leaves the open header no room for the subject, which
/// moves to the row below; the closed header shows it all the same.
#[test]
fn find_on_a_subject_the_closed_header_shows_opens_nothing_where_details_move_it() {
    let (mut app, _) = nightly_delivery();
    app.reduce(AppEvent::Resize(60, 40));
    let closed = crate::testing::render_to(&app, 60, 40);
    assert!(closed.contains("nightly / build-42 ╌"), "{closed}");
    app.reduce(ctrl_key(KeyCode::Char('t')));
    let open = crate::testing::render_to(&app, 60, 40);
    let moved = open.lines().find(|row| row.contains("build-42"));
    let moved = moved.unwrap_or_else(|| panic!("details give the subject:\n{open}"));
    assert!(moved.starts_with("│ "), "below the header: {open}");
    app.reduce(ctrl_key(KeyCode::Char('t')));
    assert!(!app.details);

    assert_eq!(find_count(&mut app, "build-42"), Some(1));
    assert_eq!(find_reveal(&app), None, "the closed header shows the hit");
    app.reduce(key(KeyCode::Enter));
    assert_eq!(find_reveal(&app), None, "the closed header shows the hit");
    assert!(!app.details, "find leaves the details setting alone");
}

/// A phrase that starts in the blank before the id details add.
#[test]
fn find_on_a_phrase_that_begins_where_details_add_the_id_opens_nothing() {
    for details in [false, true] {
        let (mut app, _) = nightly_delivery();
        if details {
            app.reduce(ctrl_key(KeyCode::Char('t')));
        }
        assert_eq!(find_count(&mut app, " / build-42"), Some(1));
        assert_eq!(find_reveal(&app), None, "both forms show the hit");
        assert_eq!(drawn_as_current_hit(&app, " / build-42"), Some(true));
        assert_eq!(app.details, details, "find never toggles details");
    }
}

/// The closed header and the payload details add hold the phrase once each:
/// two hits, and only the second opens the row. The long summary is cut in
/// the closed row, so no line the two forms share parts header from payload.
#[test]
fn find_counts_a_header_phrase_and_the_same_phrase_in_the_payload_apart() {
    let phrase = "nightly / build-42";
    let long = format!("Outcome (build-42): {}done", "shipped ".repeat(24));
    for (summary, details) in [
        ("Outcome (build-42): shipped", false),
        ("Outcome (build-42): shipped", true),
        (long.as_str(), false),
        (long.as_str(), true),
        ("Outcome (build-42)", false),
        ("Outcome (build-42)", true),
    ] {
        let payload = serde_json::json!({
            "summary": summary,
            "memo": format!("see {phrase} today"),
        });
        let (mut app, _) = nightly_delivery_of(payload);
        if details {
            app.reduce(ctrl_key(KeyCode::Char('t')));
        }
        assert_eq!(find_count(&mut app, phrase), Some(2), "details {details}");
        assert_eq!(find_reveal(&app), None, "the closed header shows the first");
        // With details on the header holds the id, so only the payload draws the phrase.
        let first = drawn_as_current_hit(&app, phrase);
        assert_eq!(first, Some(!details), "details {details}");

        app.reduce(key(KeyCode::Enter));
        assert!(
            find_reveal(&app).is_some(),
            "only the payload holds the second"
        );
        assert_eq!(app.details, details, "find never toggles details");
        assert_eq!(drawn_as_current_hit(&app, phrase), Some(true));
    }
}

/// A hit the listing's preview hides opens the listing, and the next hit closes it.
#[test]
fn find_moves_the_opened_row_with_the_current_hit() {
    let (mut app, _) = nightly_delivery();
    assert_eq!(find_count(&mut app, "ux-file-03"), Some(1));
    let listing = find_reveal(&app).expect("only the listing's detail holds the hit");
    assert_eq!(drawn_as_current_hit(&app, "ux-file-03"), Some(true));

    app.reduce(ctrl_key(KeyCode::Char('u')));
    app.reduce(AppEvent::Paste("build-42".into()));
    assert_eq!(find_reveal(&app), None, "the header shows this hit");
    assert_ne!(
        app.bottom.find.as_ref().map(|bar| bar.matches.clone()),
        Some(vec![listing])
    );
    assert_eq!(drawn_as_current_hit(&app, "build-42"), Some(true));
    assert_eq!(drawn_as_current_hit(&app, "ux-file-03"), None);
}

fn schedule_delivery(target: AgentId, schedule: aether_core::id::ScheduleId, seq: u64) -> Event {
    schedule_delivery_with_payload(target, schedule, seq, serde_json::Value::Null)
}

fn schedule_delivery_with_payload(
    target: AgentId,
    schedule: aether_core::id::ScheduleId,
    seq: u64,
    payload: serde_json::Value,
) -> Event {
    use aether_core::inbox::{InboxItem, InboxKind};
    event(
        seq,
        target,
        EventKind::InboxDelivered {
            item: InboxItem {
                id: aether_core::id::InboxItemId::new(),
                agent_id: target,
                seq,
                kind: InboxKind::ExternalTrigger {
                    source: format!("schedule:{schedule}"),
                    payload,
                    operator: false,
                },
                delivered_at: now(),
            },
        },
    )
}

fn schedule_lists(effects: &[Effect]) -> usize {
    effects
        .iter()
        .filter(|effect| {
            matches!(
                effect,
                Effect::Request {
                    command: Command::ListSchedules { .. },
                    ..
                }
            )
        })
        .count()
}

#[test]
fn missing_schedule_lookups_are_not_repeated_after_replies_or_errors() {
    for failed in [false, true] {
        let (mut app, target) = app_with_agent();
        let schedule = crate::testing::schedule(target).id;
        assert_eq!(
            schedule_lists(&app.on_event(schedule_delivery(target, schedule, 10))),
            1
        );
        for seq in 11..30 {
            assert_eq!(
                schedule_lists(&app.on_event(schedule_delivery(target, schedule, seq))),
                0
            );
        }
        let reply = if failed {
            Err(ClientError::Disconnected)
        } else {
            Ok(Reply::Schedules(vec![]))
        };
        app.on_reply(Then::Schedules, reply);
        if failed {
            assert!(app.schedules.error.is_some());
        }
        for seq in 30..60 {
            assert_eq!(
                schedule_lists(&app.on_event(schedule_delivery(target, schedule, seq))),
                0,
                "a missing name must not poll on every delivery (failed={failed})"
            );
        }
        let next = crate::testing::schedule(target).id;
        assert_eq!(
            schedule_lists(&app.on_event(schedule_delivery(target, next, 60))),
            1
        );
    }
}

#[test]
fn backfill_remembers_every_missing_schedule_lookup() {
    let (mut app, target) = app_with_agent();
    let first = crate::testing::schedule(target).id;
    let second = crate::testing::schedule(target).id;
    let history: Vec<_> = (1..100)
        .map(|seq| schedule_delivery(target, if seq % 2 == 0 { first } else { second }, seq))
        .collect();
    for pass in 0..2 {
        app.transcripts.get_mut(&target).unwrap().loaded = false;
        app.select(target);
        let effects = app.on_reply(
            crate::testing::backfill_then(&app, target),
            Ok(Reply::Events(history.clone())),
        );
        assert_eq!(schedule_lists(&effects), usize::from(pass == 0));
        app.on_reply(Then::Schedules, Ok(Reply::Schedules(vec![])));
    }
    for (seq, schedule) in [(100, first), (101, second)] {
        assert_eq!(
            schedule_lists(&app.on_event(schedule_delivery(target, schedule, seq))),
            0
        );
    }
}
