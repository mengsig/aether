use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;

#[path = "session_delivery.rs"]
mod live_delivery;

const ORIGINAL: &str = "original-thread";
const REPLACEMENT: &str = "replacement-thread";
const RESTART_MESSAGE: &str = "include this new request after restoring the ledger";
const RESTART_WAIT: Duration = Duration::from_secs(4);
const TINY_API: &str = r#"
[providers.tiny]
protocol = "openai-chat-completions"
base_url = "http://127.0.0.1:1"
auth = { none = true }
[[providers.tiny.models]]
id = "small"
[providers.tiny.models.capabilities]
context_window = 1024
max_output_tokens = 1024
"#;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Cut {
    ResumeRefused,
    LegacyResumeRefused,
    RetainedDispatch,
    RetainedClaudeDispatch,
    ReplacementOpened,
    ReplaySubmitting,
    LegacySubmittingWithoutThread,
    FallbackReplayUnsent,
    FallbackReplayRemoved,
    FallbackReplaySubmitting,
    FallbackTransferSubmitting,
    RestartBeforeReplayDispatch,
    RestartAfterReplayDispatch,
    ReplayPreTurnQuotaRefusal,
    ApiContextRejected,
    FallbackSyntheticRefusal,
}

impl Cut {
    fn uses_fallback(self) -> bool {
        matches!(
            self,
            Self::FallbackReplayUnsent
                | Self::FallbackReplayRemoved
                | Self::FallbackReplaySubmitting
                | Self::FallbackTransferSubmitting
                | Self::FallbackSyntheticRefusal
        )
    }

    fn verifies_replay(self) -> bool {
        matches!(
            self,
            Self::ReplaySubmitting | Self::FallbackReplaySubmitting
        )
    }

    fn codex_primary_on_restart(self) -> bool {
        matches!(
            self,
            Self::RestartBeforeReplayDispatch
                | Self::RestartAfterReplayDispatch
                | Self::ReplayPreTurnQuotaRefusal
                | Self::ApiContextRejected
        )
    }

    fn refuses_resume(self) -> bool {
        matches!(self, Self::ResumeRefused | Self::LegacyResumeRefused)
    }
}

enum Mode {
    Crash(Cut),
    Restart(Cut),
    ConfirmReplay,
    EditDuringResume(Arc<tokio::sync::Notify>),
    EditBeforeDispatch(Arc<tokio::sync::Notify>),
    RefuseRetained(live_delivery::Refusal),
}

struct RestartEngine {
    mode: Mode,
    calls: AtomicUsize,
    started: mpsc::UnboundedSender<EngineTurn>,
}

#[async_trait::async_trait]
impl Engine for RestartEngine {
    fn kind(&self) -> EngineKind {
        match self.mode {
            Mode::Crash(Cut::RetainedClaudeDispatch)
            | Mode::Restart(Cut::RetainedClaudeDispatch) => EngineKind::CLAUDE_CODE,
            _ => EngineKind::CODEX,
        }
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
            Mode::Crash(cut) if cut.uses_fallback() && call == 0 => {
                assert_eq!(turn.session, None);
                tx.try_send(EngineEvent::Done(EngineOutcome {
                    is_error: true,
                    error: Some("You've hit your Fable limit; resets tomorrow 14:00".into()),
                    ..Default::default()
                }))
                .unwrap();
                false
            }
            Mode::Crash(cut) => {
                reach_crash_cut(cut, call - usize::from(cut.uses_fallback()), &turn, &tx)
            }
            Mode::Restart(cut) => restart_events(cut, call, &turn, &tx),
            Mode::ConfirmReplay => {
                let session = turn.session.as_deref().unwrap_or(REPLACEMENT);
                if call == 0 {
                    let recorder = turn.session_recorder.as_ref().unwrap();
                    assert!(recorder.codex_replay_to_confirm().is_some());
                    recorder
                        .before_codex_prompt(Some(session), &turn.prompt)
                        .unwrap();
                }
                for event in history_with_receipt(session.into(), false) {
                    tx.try_send(event).unwrap();
                }
                false
            }
            Mode::EditDuringResume(ref release) => {
                edit_during_resume(call, &turn, &tx, release.clone());
                false
            }
            Mode::EditBeforeDispatch(ref release) => {
                edit_before_dispatch(call, &turn, &tx, release.clone());
                false
            }
            Mode::RefuseRetained(refusal) => {
                live_delivery::events(refusal, call, &turn, &tx);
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

fn restart_events(
    cut: Cut,
    call: usize,
    turn: &EngineTurn,
    tx: &mpsc::Sender<EngineEvent>,
) -> bool {
    match cut {
        Cut::FallbackTransferSubmitting => return true,
        Cut::FallbackSyntheticRefusal if call == 0 => {
            send_synthetic_refusal(tx, "API Error: request rejected before inference");
            return false;
        }
        Cut::RestartBeforeReplayDispatch | Cut::RestartAfterReplayDispatch => {
            assert!(turn.session.is_none());
            assert!(!turn.images.is_empty());
            if cut == Cut::RestartAfterReplayDispatch {
                turn.session_recorder
                    .as_ref()
                    .unwrap()
                    .before_codex_prompt(Some(REPLACEMENT), &turn.prompt)
                    .unwrap();
            }
            tx.try_send(EngineEvent::Session {
                id: REPLACEMENT.into(),
                model: None,
                tools: vec![],
            })
            .unwrap();
            return true;
        }
        Cut::ReplayPreTurnQuotaRefusal if call == 0 => {
            tx.try_send(EngineEvent::Done(EngineOutcome {
                is_error: true,
                prompt_not_submitted: true,
                error: Some("You've hit your Fable limit; resets tomorrow 14:00".into()),
                ..Default::default()
            }))
            .unwrap();
            return false;
        }
        _ => {}
    }
    if cut.verifies_replay() && turn.session.as_deref() == Some(REPLACEMENT) {
        tx.try_send(refusal()).unwrap();
    } else {
        let session = if cut == Cut::RetainedClaudeDispatch {
            ORIGINAL
        } else {
            "after-restart"
        };
        for mut event in history_with_receipt(session.into(), false) {
            if cut == Cut::FallbackReplayUnsent
                && let EngineEvent::Done(outcome) = &mut event
            {
                outcome.closing_accounting = false;
            }
            tx.try_send(event).unwrap();
        }
    }
    false
}

fn send_synthetic_refusal(events: &mpsc::Sender<EngineEvent>, message: &str) {
    let mut parser = aether_engine::claude_code::ParseState::default();
    for line in [
        serde_json::json!({"type":"assistant","message":{"model":"<synthetic>","content":[{"type":"text","text":message}]}}),
        serde_json::json!({"type":"result","subtype":"error_during_execution","is_error":true,"result":message}),
    ] {
        for event in aether_engine::claude_code::parse_line(&line.to_string(), &mut parser) {
            events.try_send(event).unwrap();
        }
    }
}

fn edit_during_resume(
    call: usize,
    turn: &EngineTurn,
    events: &mpsc::Sender<EngineEvent>,
    release: Arc<tokio::sync::Notify>,
) {
    if call == 1 {
        assert_eq!(turn.session.as_deref(), Some(ORIGINAL));
        let events = events.clone();
        tokio::spawn(async move {
            tokio::time::timeout(RESTART_WAIT, release.notified())
                .await
                .unwrap();
            events.send(refusal()).await.unwrap();
        });
        return;
    }
    assert!(turn.session.is_none());
    let session = if call == 0 { ORIGINAL } else { "after-edit" };
    for event in history_with_receipt(session.into(), false) {
        events.try_send(event).unwrap();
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

fn edit_before_dispatch(
    call: usize,
    turn: &EngineTurn,
    events: &mpsc::Sender<EngineEvent>,
    release: Arc<tokio::sync::Notify>,
) {
    if call == 2 {
        assert!(turn.session.is_none());
        assert!(turn.prompt.contains(PRIOR_OUTPUT));
        events
            .try_send(EngineEvent::Session {
                id: REPLACEMENT.into(),
                model: None,
                tools: vec![],
            })
            .unwrap();
        let events = events.clone();
        let turn = turn.clone();
        tokio::spawn(async move {
            tokio::time::timeout(RESTART_WAIT, release.notified())
                .await
                .unwrap();
            let error = turn
                .session_recorder
                .as_ref()
                .unwrap()
                .before_codex_prompt(Some(REPLACEMENT), &turn.prompt)
                .unwrap_err();
            events
                .send(EngineEvent::Done(EngineOutcome {
                    is_error: true,
                    prompt_not_submitted: true,
                    stale_replay_selection: matches!(error, EngineError::StaleReplaySelection),
                    error: Some(error.to_string()),
                    ..Default::default()
                }))
                .await
                .unwrap();
        });
    } else if call == 1 {
        assert_eq!(turn.session.as_deref(), Some(ORIGINAL));
        events.try_send(refusal()).unwrap();
    } else {
        let id = if call == 0 { ORIGINAL } else { "after-edit" };
        for event in history_with_receipt(id.into(), false) {
            events.try_send(event).unwrap();
        }
    }
}

fn reach_crash_cut(
    cut: Cut,
    call: usize,
    turn: &EngineTurn,
    events: &mpsc::Sender<EngineEvent>,
) -> bool {
    if call == 0 {
        assert!(turn.session.is_none());
        let unconfirmed = !cut.refuses_resume()
            && !matches!(cut, Cut::RetainedDispatch | Cut::RetainedClaudeDispatch);
        for event in history_with_receipt(ORIGINAL.into(), unconfirmed) {
            events.try_send(event).unwrap();
        }
        return false;
    }
    if matches!(cut, Cut::RetainedDispatch | Cut::RetainedClaudeDispatch) {
        assert_eq!(call, 1);
        assert_eq!(turn.session.as_deref(), Some(ORIGINAL));
        if cut == Cut::RetainedDispatch {
            turn.session_recorder
                .as_ref()
                .unwrap()
                .before_codex_prompt(turn.session.as_deref(), &turn.prompt)
                .unwrap();
        }
        return true;
    }
    if cut.refuses_resume() && call == 1 {
        assert_eq!(turn.session.as_deref(), Some(ORIGINAL));
        if cut == Cut::LegacyResumeRefused {
            assert!(!turn.images.is_empty());
            turn.session_recorder
                .as_ref()
                .unwrap()
                .before_codex_prompt(turn.session.as_deref(), &turn.prompt)
                .unwrap();
            for event in aether_engine::codex::parse_line(
                r#"{"type":"error","message":"stored session not found"}"#,
                &mut aether_engine::codex::ParseState::default(),
            ) {
                events.try_send(event).unwrap();
            }
        } else {
            events.try_send(refusal()).unwrap();
        }
        return false;
    }
    assert_eq!(call, if cut.refuses_resume() { 2 } else { 1 });
    assert!(turn.session.is_none());
    if cut == Cut::ReplacementOpened || cut.verifies_replay() {
        events
            .try_send(EngineEvent::Session {
                id: REPLACEMENT.into(),
                model: None,
                tools: vec![],
            })
            .unwrap();
    }
    if cut.verifies_replay() || cut == Cut::LegacySubmittingWithoutThread {
        let session = cut.verifies_replay().then_some(REPLACEMENT);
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
    restart_harness_with(store, mode, |_| {}).await
}

async fn restart_harness_with(
    store: Arc<dyn Store>,
    mode: Mode,
    configure: impl FnOnce(&mut RuntimeConfig),
) -> (Harness, mpsc::UnboundedReceiver<EngineTurn>) {
    let (started, launches) = mpsc::unbounded_channel();
    let holder = match mode {
        Mode::Crash(_) => "before-restart",
        Mode::Restart(_) => "after-restart",
        Mode::ConfirmReplay => "confirm-replay",
        Mode::EditDuringResume(_) | Mode::EditBeforeDispatch(_) => "editing-chain",
        Mode::RefuseRetained(_) => "live-refusal",
    };
    let providers = matches!(
        mode,
        Mode::Crash(Cut::ApiContextRejected) | Mode::Restart(Cut::ApiContextRejected)
    )
    .then_some(TINY_API);
    let engine = Arc::new(RestartEngine {
        mode,
        calls: AtomicUsize::new(0),
        started,
    });
    let harness = build_harness(
        engine,
        Arc::default(),
        Arc::default(),
        providers,
        None,
        Some(store),
        |config| {
            config.holder = holder.into();
            configure(config);
        },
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
    configure: impl FnOnce(&mut RuntimeConfig),
) -> (
    Harness,
    AgentId,
    mpsc::UnboundedReceiver<EngineTurn>,
    Harness,
) {
    let attachments = path.with_file_name("attachments");
    let (before, mut launches) = restart_harness_with(
        Arc::new(SqliteStore::open(path).unwrap()),
        Mode::Crash(cut),
        |config| config.attachment_dir = Some(attachments.clone()),
    )
    .await;
    let id = if cut.codex_primary_on_restart() {
        start_recovery_agent(
            &before,
            ModelRef::new("codex", "gpt-6.1-sol"),
            vec![ModelRef::new("claude-code", "haiku")],
        )
    } else if cut.uses_fallback() {
        let id = start_recovery_agent(
            &before,
            ModelRef::new("claude-code", "haiku"),
            vec![ModelRef::new("codex", "gpt-6.1-sol")],
        );
        launch(&mut launches, "the exhausted primary").await;
        id
    } else {
        start_codex_recovery_agent(&before)
    };
    launch(&mut launches, "the original turn").await;
    if cut == Cut::LegacyResumeRefused {
        crate::attachments::send_screenshot(&before, id, RESTART_MESSAGE);
    }
    if cut.refuses_resume() {
        launch(&mut launches, "the refused resume").await;
    }
    let at_cut = launch(&mut launches, "the interrupted replacement").await;
    assert!(at_cut.session.is_none());
    assert!(
        at_cut.prompt.contains(PRIOR_OUTPUT),
        "the old daemon owed a replay"
    );
    await_persisted_cut(&before, id, cut).await;
    if cut == Cut::FallbackReplayRemoved {
        before
            .runtime
            .update_agent(
                id,
                aether_runtime::AgentUpdate {
                    fallbacks: Some(vec![]),
                    ..Default::default()
                },
                Actor::user(),
            )
            .unwrap();
    }
    if cut == Cut::ApiContextRejected {
        before
            .runtime
            .update_agent(
                id,
                aether_runtime::AgentUpdate {
                    model: Some(ModelRef::new("tiny", "small")),
                    fallbacks: Some(vec![ModelRef::new("codex", "gpt-6.1-sol")]),
                    ..Default::default()
                },
                Actor::user(),
            )
            .unwrap();
    }

    // Recover a consistent copy of the database at the cut, before shutdown can settle the lease.
    let crashed = path.with_file_name("crashed.db");
    copy_crash_state(path, &crashed);
    before.runtime.shutdown().await;
    let (after, resumed) = restart_harness_with(
        Arc::new(SqliteStore::open(crashed).unwrap()),
        Mode::Restart(cut),
        |config| {
            config.attachment_dir = Some(attachments);
            configure(config);
        },
    )
    .await;
    (after, id, resumed, before)
}

async fn await_persisted_cut(before: &Harness, id: AgentId, cut: Cut) {
    let session_at_cut =
        (cut == Cut::ReplacementOpened || cut.verifies_replay()).then_some(REPLACEMENT);
    tokio::time::timeout(
        RESTART_WAIT,
        wait_for(before.store.as_ref(), id, |row| {
            row.engine_session.as_deref() == session_at_cut
        }),
    )
    .await
    .expect("the persisted row reaches the crash cut");
    if (cut.uses_fallback() && !cut.verifies_replay()) || cut.codex_primary_on_restart() {
        crate::attachments::send_screenshot(before, id, RESTART_MESSAGE);
    } else if cut.verifies_replay() || cut == Cut::LegacySubmittingWithoutThread {
        before
            .runtime
            .send_message(
                id,
                vec![ContentBlock::text("keep this unread until verified")],
                Actor::user(),
            )
            .unwrap();
    }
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
        restart_at(&database.path().join("recovery.db"), cut, |_| {}).await;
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
    assert_verifies_on_codex_after_restart(Cut::ReplaySubmitting).await;
}

#[tokio::test]
async fn restart_verifies_the_codex_fallback_before_an_available_primary() {
    assert_verifies_on_codex_after_restart(Cut::FallbackReplaySubmitting).await;
}

#[tokio::test]
async fn restart_transfers_unsent_replay_and_new_input_to_an_available_primary() {
    assert_replay_transfers_to_claude(Cut::FallbackReplayUnsent).await;
}

#[tokio::test]
async fn restart_transfers_unsent_replay_even_after_codex_is_removed() {
    assert_replay_transfers_to_claude(Cut::FallbackReplayRemoved).await;
}

async fn assert_replay_transfers_to_claude(cut: Cut) {
    let database = tempfile::tempdir().unwrap();
    let (after, id, mut resumed, _before) =
        restart_at(&database.path().join("recovery.db"), cut, |_| {}).await;
    let turn = launch(&mut resumed, "unsent fallback replay").await;
    assert_eq!(turn.model.as_deref(), Some("claude-haiku-5-5"));
    assert!(turn.session.is_none());
    assert_current_request(&turn, database.path());
    assert_completed_replay(&after, id).await;
    after.runtime.shutdown().await;
}

fn assert_current_request(turn: &EngineTurn, directory: &std::path::Path) {
    assert!(turn.prompt.contains(PRIOR_COMMAND));
    assert!(turn.prompt.contains(PRIOR_OUTPUT));
    assert_eq!(turn.prompt.matches(RESTART_MESSAGE).count(), 1);
    let (_, current) = turn
        .prompt
        .rsplit_once("--- end replay [")
        .expect("replay end marker");
    assert!(
        current.contains(RESTART_MESSAGE),
        "the request is current input"
    );
    crate::attachments::assert_is_the_screenshot(&turn.images, &directory.join("attachments"));
}

async fn assert_completed_replay(after: &Harness, id: AgentId) {
    let settled = tokio::time::timeout(
        RESTART_WAIT,
        wait_for(after.store.as_ref(), id, |row| {
            row.engine_session.as_deref() == Some("after-restart")
                && row.status.kind() == AgentStatusKind::Waiting
        }),
    )
    .await
    .expect("the replay settled");
    assert!(settled.inbox_cursor > 0);
    assert_eq!(
        after.store.meta(&format!("engine.replay.{id}")).unwrap(),
        None
    );
}

#[tokio::test]
async fn a_codex_pre_turn_refusal_passes_the_current_attachment_to_claude() {
    let database = tempfile::tempdir().unwrap();
    let (after, id, mut resumed, _before) = restart_at(
        &database.path().join("recovery.db"),
        Cut::ReplayPreTurnQuotaRefusal,
        |_| {},
    )
    .await;
    let codex = launch(&mut resumed, "Codex before its quota refusal").await;
    assert_eq!(codex.model.as_deref(), Some("gpt-6.1-sol"));
    assert_current_request(&codex, database.path());
    let claude = launch(&mut resumed, "Claude after a proven-unsent attempt").await;
    assert_eq!(claude.model.as_deref(), Some("claude-haiku-5-5"));
    assert_current_request(&claude, database.path());
    assert_completed_replay(&after, id).await;
    after.runtime.shutdown().await;
}

#[tokio::test]
async fn a_local_api_context_rejection_passes_replay_and_attachment_to_codex() {
    let database = tempfile::tempdir().unwrap();
    let (after, id, mut launches, _before) = restart_at(
        &database.path().join("recovery.db"),
        Cut::ApiContextRejected,
        |_| {},
    )
    .await;
    let replacement = launch(&mut launches, "native fallback after API context rejection").await;
    assert_eq!(replacement.model.as_deref(), Some("gpt-6.1-sol"));
    assert_current_request(&replacement, database.path());
    let events = after
        .store
        .events(0, 1000, &EventFilter::for_agent(id))
        .unwrap();
    assert!(events.iter().any(|event| matches!(&event.kind,
        EventKind::SnapshotCreated { model, .. } if model.provider == "tiny")));
    assert!(!events.iter().any(|event| matches!(&event.kind,
        EventKind::Custom { name, .. } if name == "engine.replay_abandoned")));
    assert_completed_replay(&after, id).await;
    after.runtime.shutdown().await;
}

#[tokio::test]
async fn restart_after_legacy_resume_refusal_keeps_the_current_screenshot() {
    let database = tempfile::tempdir().unwrap();
    let (after, id, mut launches, _before) = restart_at(
        &database.path().join("recovery.db"),
        Cut::LegacyResumeRefused,
        |_| {},
    )
    .await;
    let replay = launch(&mut launches, "legacy replacement after restart").await;
    assert!(replay.session.is_none());
    assert_current_request(&replay, database.path());
    assert_completed_replay(&after, id).await;
    after.runtime.shutdown().await;
}

#[tokio::test]
async fn restart_verifies_retained_codex_input_before_acknowledging_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("live.db");
    let attachments = dir.path().join("attachments");
    let (before, mut launches) = restart_harness_with(
        Arc::new(SqliteStore::open(&path).unwrap()),
        Mode::Crash(Cut::RetainedDispatch),
        |config| {
            config.default_model = Some(ModelRef::new("codex", "gpt-6.1-sol"));
            config.attachment_dir = Some(attachments.clone());
        },
    )
    .await;
    let id = chat_agent(&before);
    tokio::time::timeout(
        RESTART_WAIT,
        engine_turn(&before, id, "establish a session"),
    )
    .await
    .expect("the original thread completes its first turn");
    launch(&mut launches, "the original thread").await;
    crate::attachments::send_screenshot(&before, id, RESTART_MESSAGE);
    let dispatched = launch(&mut launches, "retained thread after turn/start").await;
    assert!(dispatched.prompt.contains(RESTART_MESSAGE));
    crate::attachments::assert_is_the_screenshot(&dispatched.images, &attachments);
    let row = before.store.agent(id).unwrap().unwrap();
    assert!(!before.store.inbox(id, row.inbox_cursor).unwrap().is_empty());
    let crashed = dir.path().join("crashed.db");
    copy_crash_state(&path, &crashed);
    before.runtime.shutdown().await;

    let (after, mut launches) = restart_harness_with(
        Arc::new(SqliteStore::open(crashed).unwrap()),
        Mode::ConfirmReplay,
        |config| config.attachment_dir = Some(attachments),
    )
    .await;
    let verifier = launch(&mut launches, "verification of the retained prompt").await;
    assert_eq!(verifier.session.as_deref(), Some(ORIGINAL));
    let digest = aether_core::agent::EngineSentLayers::digest(&dispatched.prompt);
    assert_eq!(
        verifier
            .session_recorder
            .as_ref()
            .unwrap()
            .codex_replay_to_confirm(),
        Some(digest.as_str())
    );
    assert!(!verifier.prompt.contains(RESTART_MESSAGE));
    assert!(verifier.images.is_empty());
    let settled = tokio::time::timeout(
        RESTART_WAIT,
        wait_for(after.store.as_ref(), id, |row| {
            row.status.kind() == AgentStatusKind::Waiting
        }),
    )
    .await
    .unwrap();
    assert!(
        after
            .store
            .inbox(id, settled.inbox_cursor)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        after.store.meta(&format!("engine.replay.{id}")).unwrap(),
        None
    );
    after.runtime.shutdown().await;
}

#[tokio::test]
async fn restart_does_not_resubmit_retained_claude_input_before_the_first_model_event() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("live.db");
    let attachments = dir.path().join("attachments");
    let cut = Cut::RetainedClaudeDispatch;
    let (before, mut launches) = restart_harness_with(
        Arc::new(SqliteStore::open(&path).unwrap()),
        Mode::Crash(cut),
        |config| config.attachment_dir = Some(attachments.clone()),
    )
    .await;
    let id = chat_agent(&before);
    tokio::time::timeout(
        RESTART_WAIT,
        engine_turn(&before, id, "establish a session"),
    )
    .await
    .expect("the original Claude session completes its first turn");
    launch(&mut launches, "the original session").await;

    crate::attachments::send_screenshot(&before, id, RESTART_MESSAGE);
    let dispatched = launch(&mut launches, "retained Claude after dispatch").await;
    assert_eq!(dispatched.session.as_deref(), Some(ORIGINAL));
    assert!(dispatched.prompt.contains(RESTART_MESSAGE));
    crate::attachments::assert_is_the_screenshot(&dispatched.images, &attachments);
    let row = before.store.agent(id).unwrap().unwrap();
    assert_eq!(row.status, AgentStatus::Running);
    let last = before.store.inbox_last_seq(id).unwrap();
    let crashed = dir.path().join("crashed.db");
    copy_crash_state(&path, &crashed);
    tokio::time::timeout(RESTART_WAIT, before.runtime.shutdown())
        .await
        .expect("stop the first runtime after the crash copy");

    let (after, mut launches) = restart_harness_with(
        Arc::new(SqliteStore::open(crashed).unwrap()),
        Mode::Restart(cut),
        |config| config.attachment_dir = Some(attachments),
    )
    .await;
    let resumed = launch(&mut launches, "restart of the retained Claude session").await;
    tokio::time::timeout(RESTART_WAIT, after.runtime.shutdown())
        .await
        .expect("stop the recovered runtime");
    assert_eq!(resumed.session.as_deref(), Some(ORIGINAL));
    assert_eq!(
        (
            row.inbox_cursor,
            resumed.prompt.contains(RESTART_MESSAGE),
            resumed.images.len()
        ),
        (last, false, 0),
        "the dispatched cursor must be durable before any model event, and recovery must not resend the request or image"
    );
}

#[tokio::test]
async fn a_synthetic_claude_refusal_keeps_the_attachment_for_operator_resume() {
    let database = tempfile::tempdir().unwrap();
    let (after, id, mut launches, _before) = restart_at(
        &database.path().join("recovery.db"),
        Cut::FallbackSyntheticRefusal,
        |_| {},
    )
    .await;
    let refused = launch(&mut launches, "Claude replacement before synthetic error").await;
    assert_current_request(&refused, database.path());
    let blocked = tokio::time::timeout(
        RESTART_WAIT,
        wait_for(after.store.as_ref(), id, |row| {
            row.status.kind() == AgentStatusKind::Blocked
        }),
    )
    .await
    .unwrap();
    assert!(matches!(
        blocked.status,
        AgentStatus::Blocked {
            reason: BlockReason::Inspection { .. }
        }
    ));
    assert!(
        !after
            .store
            .inbox(id, blocked.inbox_cursor)
            .unwrap()
            .is_empty()
    );
    after
        .runtime
        .resume_agent(id, false, Actor::user())
        .unwrap();
    let resumed = launch(&mut launches, "Claude after operator inspection").await;
    assert!(resumed.session.is_none());
    assert!(resumed.prompt.contains(RESTART_MESSAGE));
    crate::attachments::assert_is_the_screenshot(
        &resumed.images,
        &database.path().join("attachments"),
    );
    assert_completed_replay(&after, id).await;
    after.runtime.shutdown().await;
}

#[tokio::test]
async fn restart_before_codex_dispatch_keeps_the_current_attachment_unread() {
    let database = tempfile::tempdir().unwrap();
    let (after, id, mut resumed, _before) = restart_at(
        &database.path().join("recovery.db"),
        Cut::RestartBeforeReplayDispatch,
        |_| {},
    )
    .await;
    let codex = launch(&mut resumed, "Codex replacement before submission").await;
    assert_eq!(codex.model.as_deref(), Some("gpt-6.1-sol"));
    assert_current_request(&codex, database.path());
    await_persisted_cut(&after, id, Cut::ReplacementOpened).await;
    let restarted = database.path().join("opened.db");
    copy_crash_state(&database.path().join("crashed.db"), &restarted);
    after.runtime.shutdown().await;
    let (recovered, mut launches) = restart_harness_with(
        Arc::new(SqliteStore::open(restarted).unwrap()),
        Mode::Restart(Cut::ResumeRefused),
        |config| config.attachment_dir = Some(database.path().join("attachments")),
    )
    .await;
    let replay = launch(&mut launches, "recovered before replay submission").await;
    assert_eq!(replay.model.as_deref(), Some("gpt-6.1-sol"));
    assert_current_request(&replay, database.path());
    assert_completed_replay(&recovered, id).await;
    recovered.runtime.shutdown().await;
}

#[tokio::test]
async fn restart_verifies_submitted_input_before_consuming_it_without_resending() {
    let database = tempfile::tempdir().unwrap();
    let (after, id, mut resumed, _before) = restart_at(
        &database.path().join("recovery.db"),
        Cut::RestartAfterReplayDispatch,
        |_| {},
    )
    .await;
    let originally_submitted = launch(&mut resumed, "Codex replay submission").await;
    assert_current_request(&originally_submitted, database.path());
    let last = after.store.inbox_last_seq(id).unwrap();
    let pending = after.store.agent(id).unwrap().unwrap();
    assert!(
        pending.inbox_cursor < last,
        "submission alone cannot consume the inbox"
    );
    let restarted = database.path().join("submitted.db");
    copy_crash_state(&database.path().join("crashed.db"), &restarted);
    after.runtime.shutdown().await;

    let (recovered, mut launches) = restart_harness_with(
        Arc::new(SqliteStore::open(restarted).unwrap()),
        Mode::ConfirmReplay,
        |config| config.attachment_dir = Some(database.path().join("attachments")),
    )
    .await;
    let verification = launch(&mut launches, "verification without resending the request").await;
    assert_eq!(verification.session.as_deref(), Some(REPLACEMENT));
    assert!(!verification.prompt.contains(RESTART_MESSAGE));
    assert!(verification.images.is_empty());
    let settled = tokio::time::timeout(
        RESTART_WAIT,
        wait_for(recovered.store.as_ref(), id, |row| {
            row.status.kind() == AgentStatusKind::Waiting && row.inbox_cursor >= last
        }),
    )
    .await
    .unwrap();
    assert_eq!(settled.engine_session.as_deref(), Some(REPLACEMENT));
    while let Ok(follow_up) = launches.try_recv() {
        assert!(!follow_up.prompt.contains(RESTART_MESSAGE));
        assert!(follow_up.images.is_empty());
    }
    assert_eq!(
        recovered
            .store
            .meta(&format!("engine.replay.{id}"))
            .unwrap(),
        None
    );
    let transcript = recovered.store.transcript(id, 0).unwrap();
    assert_eq!(
        transcript
            .iter()
            .filter(|entry| entry.message.text().contains(RESTART_MESSAGE))
            .count(),
        1
    );
    recovered.runtime.shutdown().await;
}

#[tokio::test]
async fn restart_fences_a_transferred_replay_without_a_delivery_receipt() {
    let database = tempfile::tempdir().unwrap();
    let (after, id, mut resumed, _before) = restart_at(
        &database.path().join("recovery.db"),
        Cut::FallbackTransferSubmitting,
        |_| {},
    )
    .await;
    let transfer = launch(&mut resumed, "Claude transfer without a receipt").await;
    assert_eq!(transfer.model.as_deref(), Some("claude-haiku-5-5"));
    assert!(transfer.prompt.contains(PRIOR_OUTPUT));
    let key = format!("engine.replay.{id}");
    let saved = after.store.meta(&key).unwrap().unwrap();
    let pending: serde_json::Value = serde_json::from_str(&saved).unwrap();
    assert_eq!(pending["submission"]["transferred_to"], "claude-code");
    after
        .runtime
        .send_message(
            id,
            vec![ContentBlock::text("keep this unread until verified")],
            Actor::user(),
        )
        .unwrap();
    let cut = database.path().join("transferred.db");
    copy_crash_state(&database.path().join("crashed.db"), &cut);
    after.runtime.shutdown().await;

    let (recovered, mut attempts) = restart_harness(
        Arc::new(SqliteStore::open(cut).unwrap()),
        Mode::Restart(Cut::FallbackReplayUnsent),
    )
    .await;
    assert_waits_for_inspection(&recovered, id).await;
    assert!(
        attempts.try_recv().is_err(),
        "a crash must not resend an ambiguous Claude replay"
    );
    assert_eq!(
        recovered.store.meta(&key).unwrap().as_deref(),
        Some(saved.as_str())
    );
    recovered.runtime.shutdown().await;
}

#[tokio::test]
async fn restart_with_an_unusable_verifier_keeps_the_task_and_replay_for_inspection() {
    let database = tempfile::tempdir().unwrap();
    let (after, id, mut resumed, _before) = restart_at(
        &database.path().join("recovery.db"),
        Cut::FallbackReplaySubmitting,
        |config| config.bridge = None,
    )
    .await;
    assert_waits_for_inspection(&after, id).await;
    let row = after.store.agent(id).unwrap().unwrap();
    let task = after
        .store
        .task(row.current_task.unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(task.status, aether_core::task::TaskStatus::Active);
    assert!(resumed.try_recv().is_err(), "no verifier can launch");
    after.runtime.shutdown().await;
}

async fn assert_verifies_on_codex_after_restart(cut: Cut) {
    let database = tempfile::tempdir().unwrap();
    let (after, id, mut resumed, _before) =
        restart_at(&database.path().join("recovery.db"), cut, |_| {}).await;
    let turn = launch(&mut resumed, "prior-submission check").await;
    assert_eq!(turn.model.as_deref(), Some("gpt-6.1-sol"));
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
async fn a_chain_edit_during_resume_defers_replay_until_the_next_turn() {
    let release = Arc::new(tokio::sync::Notify::new());
    let (h, mut started) = restart_harness(
        Arc::new(SqliteStore::open_in_memory().unwrap()),
        Mode::EditDuringResume(release.clone()),
    )
    .await;
    let id = start_codex_recovery_agent(&h);
    launch(&mut started, "the original turn").await;
    assert_eq!(
        launch(&mut started, "resume awaiting refusal")
            .await
            .session
            .as_deref(),
        Some(ORIGINAL)
    );
    let selected = ModelRef::new("codex", "gpt-6.1-terra");
    let fallbacks = vec![ModelRef::new("codex", "gpt-6.1-sol")];
    h.runtime
        .update_agent(
            id,
            aether_runtime::AgentUpdate {
                model: Some(selected.clone()),
                fallbacks: Some(fallbacks.clone()),
                ..Default::default()
            },
            Actor::user(),
        )
        .unwrap();
    release.notify_one();
    let recovered = launch(&mut started, "replacement using the new chain").await;
    assert_eq!(recovered.model.as_deref(), Some(selected.model.as_str()));
    assert!(recovered.session.is_none());
    assert!(recovered.prompt.contains(PRIOR_OUTPUT));
    let row = tokio::time::timeout(
        RESTART_WAIT,
        wait_for(h.store.as_ref(), id, |a| {
            a.stats.turns >= 3 && a.status.kind() == AgentStatusKind::Waiting
        }),
    )
    .await
    .expect("the new chain delivered the replay");
    assert_eq!(row.model, selected);
    assert_eq!(row.fallbacks, fallbacks);
    assert_eq!(row.engine_session.as_deref(), Some("after-edit"));
    h.runtime.shutdown().await;
}

#[tokio::test]
async fn a_fallback_edit_after_thread_start_reselects_the_unsent_replay() {
    let release = Arc::new(tokio::sync::Notify::new());
    let (h, mut launches) = restart_harness(
        Arc::new(SqliteStore::open_in_memory().unwrap()),
        Mode::EditBeforeDispatch(release.clone()),
    )
    .await;
    let id = start_codex_recovery_agent(&h);
    launch(&mut launches, "original turn").await;
    launch(&mut launches, "refused resume").await;
    launch(&mut launches, "replacement before turn/start").await;
    await_persisted_cut(&h, id, Cut::ReplacementOpened).await;
    let fallbacks = vec![ModelRef::new("claude-code", "haiku")];
    h.runtime
        .update_agent(
            id,
            aether_runtime::AgentUpdate {
                fallbacks: Some(fallbacks.clone()),
                ..Default::default()
            },
            Actor::user(),
        )
        .unwrap();
    release.notify_one();
    let replay = launch(&mut launches, "fresh turn selected after the fallback edit").await;
    assert!(
        replay.session.is_none(),
        "the unused replacement must not be resumed"
    );
    assert!(replay.prompt.contains(PRIOR_OUTPUT));
    let row = tokio::time::timeout(
        RESTART_WAIT,
        wait_for(h.store.as_ref(), id, |row| {
            row.engine_session.as_deref() == Some("after-edit")
                && row.status.kind() == AgentStatusKind::Waiting
        }),
    )
    .await
    .unwrap();
    assert_eq!(row.fallbacks, fallbacks);
    assert_eq!(h.store.meta(&format!("engine.replay.{id}")).unwrap(), None);
    h.runtime.shutdown().await;
}

#[tokio::test]
async fn legacy_replay_without_a_known_thread_stays_fenced_with_unread_input() {
    let database = tempfile::tempdir().unwrap();
    let (after, id, mut resumed, _before) = restart_at(
        &database.path().join("recovery.db"),
        Cut::LegacySubmittingWithoutThread,
        |_| {},
    )
    .await;
    assert_waits_for_inspection(&after, id).await;
    assert!(
        resumed.try_recv().is_err(),
        "an unknown legacy submission must not launch again"
    );
    after.runtime.shutdown().await;
}

#[tokio::test]
async fn operator_resume_clears_an_unverifiable_legacy_replay() {
    let database = tempfile::tempdir().unwrap();
    let (after, id, mut resumed, _before) = restart_at(
        &database.path().join("recovery.db"),
        Cut::LegacySubmittingWithoutThread,
        |_| {},
    )
    .await;
    assert_waits_for_inspection(&after, id).await;
    assert!(resumed.try_recv().is_err(), "no automatic resend");

    let ready = after
        .runtime
        .resume_agent(id, false, Actor::user())
        .unwrap();
    assert_eq!(ready[0].status, AgentStatus::Ready);
    assert_eq!(
        after.store.meta(&format!("engine.replay.{id}")).unwrap(),
        None
    );
    let turn = launch(&mut resumed, "operator-cleared inspection").await;
    assert!(turn.session.is_none());
    assert!(turn.prompt.contains("keep this unread until verified"));
    assert!(!turn.prompt.contains(PRIOR_OUTPUT), "no ambiguous resend");
    tokio::time::timeout(
        RESTART_WAIT,
        wait_for(after.store.as_ref(), id, |row| {
            row.status.kind() == AgentStatusKind::Waiting
        }),
    )
    .await
    .expect("operator resume completed the turn");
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
        if detail.contains("The native prompt may have been submitted"))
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
