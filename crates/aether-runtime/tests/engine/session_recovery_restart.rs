use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;

const ORIGINAL: &str = "original-thread";
const REPLACEMENT: &str = "replacement-thread";
const RESTART_WAIT: Duration = Duration::from_secs(4);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Cut {
    ResumeRefused,
    ReplacementOpened,
    ReplaySubmitting,
    LegacySubmittingWithoutThread,
}

enum Mode {
    Crash(Cut),
    Restart(Cut),
}

struct RestartEngine {
    mode: Mode,
    calls: AtomicUsize,
    started: mpsc::UnboundedSender<EngineTurn>,
}

#[async_trait::async_trait]
impl Engine for RestartEngine {
    fn kind(&self) -> EngineKind {
        EngineKind::CODEX
    }

    fn adapter(&self) -> String {
        "codex-restart-probe/1".into()
    }

    async fn run(
        &self,
        turn: EngineTurn,
        cancel: CancellationToken,
    ) -> Result<EngineRun, EngineError> {
        let call = self.calls.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel(4);
        let stopped_at_cut = match self.mode {
            Mode::Crash(cut) => reach_crash_cut(cut, call, &turn, &tx),
            Mode::Restart(cut) => {
                if cut == Cut::ReplaySubmitting && turn.session.as_deref() == Some(REPLACEMENT) {
                    tx.try_send(refusal()).unwrap();
                } else {
                    for event in history_with_receipt("after-restart".into(), false) {
                        tx.try_send(event).unwrap();
                    }
                }
                false
            }
        };
        self.started.send(turn).expect("the probe is listening");
        if stopped_at_cut {
            tokio::spawn(async move {
                cancel.cancelled().await;
                drop(tx);
            });
        }
        Ok(EngineRun {
            events: rx,
            input: None,
            decisions: None,
            stop: None,
        })
    }
}

fn refusal() -> EngineEvent {
    EngineEvent::Done(EngineOutcome {
        session_lost: true,
        prompt_not_submitted: true,
        is_error: true,
        error: Some("could not resume thread: active writer".into()),
        ..Default::default()
    })
}

fn reach_crash_cut(
    cut: Cut,
    call: usize,
    turn: &EngineTurn,
    events: &mpsc::Sender<EngineEvent>,
) -> bool {
    if call == 0 {
        assert!(turn.session.is_none());
        for event in history_with_receipt(ORIGINAL.into(), cut != Cut::ResumeRefused) {
            events.try_send(event).unwrap();
        }
        return false;
    }
    if cut == Cut::ResumeRefused && call == 1 {
        assert_eq!(turn.session.as_deref(), Some(ORIGINAL));
        events.try_send(refusal()).unwrap();
        return false;
    }
    assert_eq!(call, if cut == Cut::ResumeRefused { 2 } else { 1 });
    assert!(turn.session.is_none());
    if matches!(cut, Cut::ReplacementOpened | Cut::ReplaySubmitting) {
        events
            .try_send(EngineEvent::Session {
                id: REPLACEMENT.into(),
                model: None,
                tools: vec![],
            })
            .unwrap();
    }
    if matches!(
        cut,
        Cut::ReplaySubmitting | Cut::LegacySubmittingWithoutThread
    ) {
        let session = (cut == Cut::ReplaySubmitting).then_some(REPLACEMENT);
        turn.session_recorder
            .as_ref()
            .unwrap()
            .before_codex_prompt(session, &turn.prompt)
            .unwrap();
    }
    true
}

async fn restart_harness(
    store: Arc<dyn Store>,
    mode: Mode,
) -> (Harness, mpsc::UnboundedReceiver<EngineTurn>) {
    let (started, launches) = mpsc::unbounded_channel();
    let holder = match mode {
        Mode::Crash(_) => "before-restart",
        Mode::Restart(_) => "after-restart",
    };
    let engine = Arc::new(RestartEngine {
        mode,
        calls: AtomicUsize::new(0),
        started,
    });
    let harness = build_harness(
        engine,
        Arc::default(),
        Arc::default(),
        None,
        None,
        Some(store),
        |config| config.holder = holder.into(),
    )
    .await;
    (harness, launches)
}

async fn launch(rx: &mut mpsc::UnboundedReceiver<EngineTurn>, phase: &str) -> EngineTurn {
    tokio::time::timeout(RESTART_WAIT, rx.recv())
        .await
        .unwrap_or_else(|_| panic!("no engine launch for {phase}"))
        .expect("engine launch")
}

async fn restart_at(
    path: &std::path::Path,
    cut: Cut,
) -> (
    Harness,
    AgentId,
    mpsc::UnboundedReceiver<EngineTurn>,
    Harness,
) {
    let (before, mut launches) =
        restart_harness(Arc::new(SqliteStore::open(path).unwrap()), Mode::Crash(cut)).await;
    let id = start_codex_recovery_agent(&before);
    launch(&mut launches, "the original turn").await;
    if cut == Cut::ResumeRefused {
        launch(&mut launches, "the refused resume").await;
    }
    let at_cut = launch(&mut launches, "the interrupted replacement").await;
    assert!(at_cut.session.is_none());
    assert!(
        at_cut.prompt.contains(PRIOR_OUTPUT),
        "the old daemon owed a replay"
    );
    let session_at_cut =
        matches!(cut, Cut::ReplacementOpened | Cut::ReplaySubmitting).then_some(REPLACEMENT);
    tokio::time::timeout(
        RESTART_WAIT,
        wait_for(before.store.as_ref(), id, |row| {
            row.engine_session.as_deref() == session_at_cut
        }),
    )
    .await
    .expect("the persisted row reaches the crash cut");
    if matches!(
        cut,
        Cut::ReplaySubmitting | Cut::LegacySubmittingWithoutThread
    ) {
        before
            .runtime
            .send_message(
                id,
                vec![ContentBlock::text("keep this unread until verified")],
                Actor::user(),
            )
            .unwrap();
    }

    // Recover a consistent copy of the database at the cut, before shutdown can settle the lease.
    let crashed = path.with_file_name("crashed.db");
    copy_crash_state(path, &crashed);
    before.runtime.shutdown().await;
    let (after, resumed) = restart_harness(
        Arc::new(SqliteStore::open(crashed).unwrap()),
        Mode::Restart(cut),
    )
    .await;
    (after, id, resumed, before)
}

fn copy_crash_state(source: &std::path::Path, destination: &std::path::Path) {
    assert_ne!(source, destination);
    let source =
        rusqlite::Connection::open_with_flags(source, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
    let mut destination = rusqlite::Connection::open(destination).unwrap();
    let backup = rusqlite::backup::Backup::new(&source, &mut destination).unwrap();
    assert_eq!(backup.step(-1).unwrap(), rusqlite::backup::StepResult::Done);
    assert_eq!(backup.progress().remaining, 0);
}

async fn assert_replay_survives_restart(cut: Cut) {
    let database = tempfile::tempdir().unwrap();
    let (after, id, mut resumed, _before) =
        restart_at(&database.path().join("recovery.db"), cut).await;
    let turn = launch(&mut resumed, "restart recovery").await;
    assert!(
        turn.session.is_none(),
        "only a fresh thread may get the replay"
    );
    assert!(
        turn.prompt.contains(PRIOR_OUTPUT),
        "recovery lost the transcript"
    );
    assert!(turn.prompt.contains(PRIOR_COMMAND));
    tokio::time::timeout(
        RESTART_WAIT,
        wait_for(after.store.as_ref(), id, |a| {
            a.engine_session.as_deref() == Some("after-restart")
                && a.status.kind() == AgentStatusKind::Waiting
        }),
    )
    .await
    .expect("replay settled");
    after
        .runtime
        .send_message(
            id,
            vec![ContentBlock::text("check the settled replay")],
            Actor::user(),
        )
        .unwrap();
    let follow_up = launch(&mut resumed, "follow-up after delivery").await;
    assert_eq!(follow_up.session.as_deref(), Some("after-restart"));
    assert!(
        !follow_up.prompt.contains(PRIOR_OUTPUT),
        "settled replay sent twice"
    );
    after.runtime.shutdown().await;
}

#[tokio::test]
async fn replay_survives_restart_after_resume_refusal() {
    assert_replay_survives_restart(Cut::ResumeRefused).await;
}

#[tokio::test]
async fn replay_survives_restart_after_replacement_opens_before_prompt_submission() {
    assert_replay_survives_restart(Cut::ReplacementOpened).await;
}

#[tokio::test]
async fn ambiguous_replay_is_never_resent_after_restart() {
    let database = tempfile::tempdir().unwrap();
    let (after, id, mut resumed, _before) =
        restart_at(&database.path().join("recovery.db"), Cut::ReplaySubmitting).await;
    let turn = launch(&mut resumed, "prior-submission check").await;
    assert_eq!(turn.session.as_deref(), Some(REPLACEMENT));
    assert!(
        turn.session_recorder
            .unwrap()
            .codex_replay_to_confirm()
            .is_some()
    );
    assert!(!turn.prompt.contains(PRIOR_OUTPUT));
    assert!(!turn.prompt.contains("keep this unread until verified"));
    assert_waits_for_inspection(&after, id).await;
    assert!(
        resumed.try_recv().is_err(),
        "the runtime launched an unsafe retry"
    );
    after.runtime.shutdown().await;
}

#[tokio::test]
async fn legacy_replay_without_a_known_thread_stays_fenced_with_unread_input() {
    let database = tempfile::tempdir().unwrap();
    let (after, id, mut resumed, _before) = restart_at(
        &database.path().join("recovery.db"),
        Cut::LegacySubmittingWithoutThread,
    )
    .await;
    assert_waits_for_inspection(&after, id).await;
    assert!(
        resumed.try_recv().is_err(),
        "an unknown legacy submission must not launch again"
    );
    after.runtime.shutdown().await;
}

async fn assert_waits_for_inspection(after: &Harness, id: AgentId) {
    let blocked = tokio::time::timeout(
        RESTART_WAIT,
        wait_for(after.store.as_ref(), id, |a| {
            a.status.is_terminal() || a.status.kind() == AgentStatusKind::Blocked
        }),
    )
    .await
    .expect("uncertain submission is surfaced");
    assert!(
        matches!(blocked.status, AgentStatus::Blocked { reason: BlockReason::Inspection { ref detail } }
        if detail.contains("Codex transcript replay"))
    );
    assert!(after.store.inbox(id, blocked.inbox_cursor).unwrap().iter().any(|item| {
        matches!(&item.kind, aether_core::inbox::InboxKind::Message { content, .. }
            if content.iter().any(|block| matches!(block, ContentBlock::Text { text } if text == "keep this unread until verified")))
    }));
    assert!(
        after
            .store
            .meta(&format!("engine.replay.{id}"))
            .unwrap()
            .is_some()
    );
}
