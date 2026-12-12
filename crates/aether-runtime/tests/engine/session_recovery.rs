//! Lost sessions and context-collapse recovery.
use super::*;

#[path = "session_recovery_restart.rs"]
mod restart;
enum SessionFailure {
    ResumeRefused {
        reason: &'static str,
        follow_up: &'static str,
        teardown_unconfirmed: bool,
    },
    TeardownUnconfirmed,
}

/// Reports a session and runs a tool so the next turn has history to replay.
struct LostSessionEngine {
    kind: EngineKind,
    failure: SessionFailure,
    prompts: Arc<Mutex<Vec<String>>>,
    fresh_wire_input: Option<Arc<Mutex<serde_json::Value>>>,
}

impl LostSessionEngine {
    fn new(kind: EngineKind, failure: SessionFailure, prompts: Arc<Mutex<Vec<String>>>) -> Self {
        Self {
            kind,
            failure,
            prompts,
            fresh_wire_input: None,
        }
    }
}

const PRIOR_COMMAND: &str = "grep -c sentinel ledger.csv";
pub(super) const PRIOR_OUTPUT: &str = "41 sentinel rows";
const OVERLAPPING_OUTPUT: &str = "9 processed entries";

#[async_trait::async_trait]
impl Engine for LostSessionEngine {
    fn kind(&self) -> EngineKind {
        self.kind
    }

    fn adapter(&self) -> String {
        "lost-session/1".into()
    }

    async fn run(
        &self,
        turn: EngineTurn,
        _cancel: CancellationToken,
    ) -> Result<EngineRun, EngineError> {
        if turn.session.is_none()
            && let Some(input) = &self.fresh_wire_input
        {
            *input.lock().unwrap() = if self.kind == EngineKind::CODEX {
                aether_engine::codex_app::turn_params(&turn, "fresh", false)["input"].take()
            } else {
                serde_json::from_str(&aether_engine::claude_code::user_message_line(
                    &turn.prompt,
                    &turn.images,
                ))
                .unwrap()
            };
        }
        let (first_launch, refusal) = {
            let mut prompts = self.prompts.lock().unwrap();
            let first_launch = prompts.is_empty();
            let refusal = match self.failure {
                SessionFailure::ResumeRefused {
                    reason,
                    follow_up,
                    teardown_unconfirmed,
                } if turn.session.is_some()
                    && turn.prompt.contains(follow_up)
                    && !prompts.iter().any(|prompt| prompt.contains(follow_up)) =>
                {
                    Some((reason, teardown_unconfirmed))
                }
                _ => None,
            };
            prompts.push(turn.prompt);
            (first_launch, refusal)
        };
        let teardown_unconfirmed =
            matches!(self.failure, SessionFailure::TeardownUnconfirmed) && first_launch;
        let (events, rx) = mpsc::channel(6);
        if let Some((refusal, teardown_unconfirmed)) = refusal {
            events
                .try_send(EngineEvent::Done(EngineOutcome {
                    is_error: true,
                    error: Some(refusal.into()),
                    session_lost: true,
                    prompt_not_submitted: true,
                    teardown_unconfirmed,
                    ..Default::default()
                }))
                .expect("refused resume receipt");
        } else {
            let session = turn
                .session
                .unwrap_or_else(|| format!("s{}", ulid::Ulid::generate()));
            let [call, result, session, done] = history_with_receipt(session, teardown_unconfirmed);
            events.try_send(call).unwrap();
            if first_launch {
                let [call, result] = overlapping_tool();
                events.try_send(call).unwrap();
                events.try_send(result).unwrap();
            }
            for event in [result, session, done] {
                events.try_send(event).unwrap();
            }
        }
        Ok(EngineRun {
            events: rx,
            input: None,
            decisions: None,
            stop: None,
        })
    }
}

fn overlapping_tool() -> [EngineEvent; 2] {
    [
        EngineEvent::Assistant {
            content: vec![ContentBlock::ToolUse {
                id: "overlapping-call".into(),
                name: "shell".into(),
                input: serde_json::json!({"command": "grep -c processed ledger.csv"}),
            }],
            usage: None,
            model: None,
        },
        EngineEvent::ToolResult {
            tool_use_id: "overlapping-call".into(),
            content: OVERLAPPING_OUTPUT.into(),
            is_error: false,
            exit_code: Some(0),
        },
    ]
}

pub(super) fn history_with_receipt(
    session: String,
    teardown_unconfirmed: bool,
) -> [EngineEvent; 4] {
    assert!(!session.is_empty());
    let call = format!("call-{}", ulid::Ulid::generate());
    [
        EngineEvent::Assistant {
            content: vec![ContentBlock::ToolUse {
                id: call.clone(),
                name: "shell".into(),
                input: serde_json::json!({"command": PRIOR_COMMAND}),
            }],
            usage: None,
            model: None,
        },
        EngineEvent::ToolResult {
            tool_use_id: call,
            content: PRIOR_OUTPUT.into(),
            is_error: false,
            exit_code: Some(0),
        },
        EngineEvent::Session {
            id: session,
            model: None,
            tools: vec![],
        },
        EngineEvent::Done(EngineOutcome {
            text: Some("done".into()),
            closing_accounting: true,
            teardown_unconfirmed,
            ..Default::default()
        }),
    ]
}

/// The gate leaves a layer out because the session holds it. A session the
/// engine then refuses to resume holds nothing, so the retry must carry the
/// whole assignment - not the trimmed turn the gate built for the old one.
#[tokio::test]
async fn a_refused_session_is_re_sent_everything_the_gate_left_out() {
    let prompts = Arc::new(Mutex::new(Vec::new()));
    let engine: Arc<dyn Engine> = Arc::new(LostSessionEngine::new(
        EngineKind::CLAUDE_CODE,
        SessionFailure::ResumeRefused {
            reason: "No conversation found with session ID: s1",
            follow_up: "carry on",
            teardown_unconfirmed: false,
        },
        prompts.clone(),
    ));
    let h = harness_with_engine(engine, prompts.clone(), Arc::default()).await;
    let (agent, _) = h
        .runtime
        .create_agent(
            CreateAgentSpec {
                role: "assistant".into(),
                name: Some("delta-worker".into()),
                objective: Some("migrate the ledger sentinel".into()),
                model: Some(ModelRef::new("claude-code", "haiku")),
                start: true,
                config: Some(AgentConfig {
                    long_lived: true,
                    approval: ApprovalPolicy::none(),
                    ..Default::default()
                }),
                ..Default::default()
            },
            Actor::user(),
        )
        .expect("create");
    let id = agent.id;
    let started = wait_for(h.store.as_ref(), id, |a| {
        a.stats.turns >= 1 && a.status.kind() == AgentStatusKind::Waiting
    })
    .await;
    assert!(started.engine_session.is_some());

    h.runtime
        .send_message(id, vec![ContentBlock::text("carry on")], Actor::user())
        .expect("send");
    wait_for(h.store.as_ref(), id, |a| {
        a.stats.turns > started.stats.turns && a.status.kind() == AgentStatusKind::Waiting
    })
    .await;

    let sent = prompts.lock().unwrap().clone();
    assert_eq!(
        sent.len(),
        4,
        "one fresh turn, one reminder, one refused resume, one retry"
    );
    assert!(sent[1].contains("you have not completed it"));
    assert!(
        !sent[2].contains("migrate the ledger sentinel"),
        "the gate trimmed the resumed turn: {}",
        sent[2]
    );
    assert!(
        sent[3].contains("migrate the ledger sentinel") && sent[3].contains("Scope:"),
        "the retry runs on a session that retains nothing: {}",
        sent[3]
    );
    assert!(
        sent[3].contains(PRIOR_OUTPUT),
        "the first parallel result survived"
    );
    assert!(sent[3].contains(&format!(
        r#"(tool result id="overlapping-call") {OVERLAPPING_OUTPUT}"#
    )));
    // A fresh turn hoists the role/task assignment, which
    // carries authority - it must be fenced, with the shortened markers.
    assert!(
        sent[0].contains("--- Aether [") && sent[0].contains("--- end Aether ["),
        "an authoritative hoist must be fenced: {}",
        sent[0]
    );
    let events = h
        .store
        .events(0, 10_000, &EventFilter::for_agent(id))
        .expect("events");
    let recorded: Vec<String> = events
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::SnapshotCreated { snapshot, .. } => Some(*snapshot),
            _ => None,
        })
        .filter_map(|sid| h.store.snapshot(sid).expect("snapshot"))
        .filter_map(|s| s.messages.last().map(|m| m.text()))
        .collect();
    assert!(
        recorded
            .iter()
            .any(|text| text.contains("Scope:") && text.contains("carry on")),
        "the snapshot must record what was really sent, not the trimmed turn: {recorded:?}"
    );

    // The resend re-announces `SnapshotCreated` for the same
    // snapshot id, so the LAST announcement per id is what a store rebuilt
    // from the event log would end up with - it must match the stored row,
    // the same two invariants `an_engine_turns_snapshot_reconstructs_too`
    // checks on the non-refused path.
    let last_announced: std::collections::BTreeMap<
        aether_core::id::SnapshotId,
        (u32, Vec<aether_core::snapshot::ContextLayer>),
    > = events
        .into_iter()
        .filter_map(|e| match e.kind {
            EventKind::SnapshotCreated {
                snapshot,
                token_estimate,
                layers,
                ..
            } => Some((snapshot, (token_estimate, layers))),
            _ => None,
        })
        .collect();
    assert!(
        !last_announced.is_empty(),
        "the refused-session turn recorded no snapshot"
    );
    for (sid, (token_estimate, layers)) in last_announced {
        let stored = h
            .store
            .snapshot(sid)
            .expect("snapshot")
            .expect("every announced snapshot is stored");
        assert_eq!(
            stored.layers, layers,
            "the stored snapshot must match the last announcement, not a pre-resend one"
        );
        assert_eq!(
            stored.token_estimate, token_estimate,
            "the announced token_estimate must match what is actually stored"
        );
        let tail = stored
            .layers
            .iter()
            .find(|layer| layer.kind == aether_core::snapshot::LayerKind::RecentTail)
            .expect("tail layer");
        assert_eq!(
            tail.tokens,
            aether_context::estimate::TokenEstimator.messages(&stored.messages),
            "the tail's token count must be recomputed over what was really sent, \
             not sized to the trimmed prompt the gate built before the refusal"
        );
    }
    h.runtime.shutdown().await;
}

fn start_codex_recovery_agent(h: &Harness) -> AgentId {
    start_recovery_agent(h, ModelRef::new("codex", "gpt-6.1-sol"), Vec::new())
}

fn start_recovery_agent(h: &Harness, model: ModelRef, fallbacks: Vec<ModelRef>) -> AgentId {
    let (agent, _) = h
        .runtime
        .create_agent(
            CreateAgentSpec {
                role: "assistant".into(),
                objective: Some("count the ledger sentinels".into()),
                model: Some(model),
                fallbacks,
                start: true,
                config: Some(AgentConfig {
                    long_lived: true,
                    approval: ApprovalPolicy::none(),
                    ..Default::default()
                }),
                ..Default::default()
            },
            Actor::user(),
        )
        .expect("create");
    agent.id
}

/// Issue #565: Codex refused `thread/resume` and the fresh thread got the task
/// alone. The refusal must be on record, and the fresh thread must get the
/// transcript - the tool already run and what it printed - not start over.
#[tokio::test]
async fn a_lost_codex_thread_is_recorded_and_its_transcript_replayed() {
    assert_codex_replays_after_refusal(false).await;
}

#[tokio::test]
async fn a_refused_codex_resume_with_unconfirmed_teardown_retries_fresh() {
    assert_codex_replays_after_refusal(true).await;
}

async fn assert_codex_replays_after_refusal(teardown_unconfirmed: bool) {
    const REFUSAL: &str = "could not resume thread: thread t1 already has an active writer";
    let prompts = Arc::new(Mutex::new(Vec::new()));
    let engine: Arc<dyn Engine> = Arc::new(LostSessionEngine::new(
        EngineKind::CODEX,
        SessionFailure::ResumeRefused {
            reason: REFUSAL,
            follow_up: "now report it",
            teardown_unconfirmed,
        },
        prompts.clone(),
    ));
    let h = harness_with_engine(engine, prompts.clone(), Arc::default()).await;
    let id = start_codex_recovery_agent(&h);
    let started = wait_for(h.store.as_ref(), id, |a| {
        a.stats.turns >= 1 && a.status.kind() == AgentStatusKind::Waiting
    })
    .await;
    let lost_session = started
        .engine_session
        .clone()
        .expect("turn 1 opened a thread");

    h.runtime
        .send_message(id, vec![ContentBlock::text("now report it")], Actor::user())
        .expect("send");
    let recovered = tokio::time::timeout(
        Duration::from_secs(4),
        wait_for(h.store.as_ref(), id, |a| {
            a.status.is_terminal()
                || (a.stats.turns > started.stats.turns
                    && a.status.kind() == AgentStatusKind::Waiting)
        }),
    )
    .await
    .expect("the resume or replacement finished");
    assert_eq!(recovered.status.kind(), AgentStatusKind::Waiting);
    assert_ne!(
        recovered.engine_session.as_deref(),
        Some(lost_session.as_str())
    );
    if teardown_unconfirmed {
        assert_eq!(
            recovery_event(&h, id, "engine.teardown_unconfirmed")["session"],
            lost_session
        );
    }

    assert_codex_retry_prompts(&prompts.lock().unwrap());
    let recorded = recovery_event(&h, id, "engine.session_lost");
    let events = h
        .store
        .events(0, 10_000, &EventFilter::for_agent(id))
        .unwrap();
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(
                &e.kind, EventKind::Custom { name, .. } if name == "engine.session_lost"
            ))
            .count(),
        1
    );
    assert_eq!(recorded["error"], REFUSAL);
    assert_eq!(recorded["engine"], "codex");
    assert_eq!(recorded["session"], lost_session.as_str());
    assert!(recorded["replayed_messages"].as_u64() > Some(0));
    h.runtime.shutdown().await;
}

fn assert_codex_retry_prompts(sent: &[String]) {
    assert_eq!(
        sent.len(),
        4,
        "one fresh turn, one reminder, one refused resume, one retry"
    );
    assert!(sent[1].contains("you have not completed it"));
    assert!(
        !sent[2].contains(PRIOR_OUTPUT),
        "the resumed thread holds the transcript, so it is not repeated: {}",
        sent[2]
    );
    let fresh = &sent[3];
    for prior in [
        PRIOR_COMMAND,
        PRIOR_OUTPUT,
        OVERLAPPING_OUTPUT,
        "count the ledger sentinels",
    ] {
        assert!(
            fresh.contains(prior),
            "the fresh thread lacks {prior:?}: {fresh}"
        );
    }
    assert!(
        fresh.find(PRIOR_OUTPUT) < fresh.rfind("now report it"),
        "the replayed work comes before the message that wakes the agent: {fresh}"
    );
    assert_eq!(fresh.matches("now report it").count(), 1, "{fresh}");
    assert!(
        !fresh.contains("Interrupted before this tool ran"),
        "{fresh}"
    );
}

#[tokio::test]
async fn codex_replay_fits_a_merged_run_of_historical_user_messages() {
    const WAKE: &str = "report the recent notes";
    let prompts = Arc::new(Mutex::new(Vec::new()));
    let wire_input = Arc::new(Mutex::new(serde_json::Value::Null));
    let mut engine = LostSessionEngine::new(
        EngineKind::CODEX,
        SessionFailure::ResumeRefused {
            reason: "could not resume thread: active writer",
            follow_up: WAKE,
            teardown_unconfirmed: false,
        },
        prompts.clone(),
    );
    engine.fresh_wire_input = Some(wire_input.clone());
    let h = harness_with_engine(Arc::new(engine), prompts.clone(), Arc::default()).await;
    let id = start_codex_recovery_agent(&h);
    let waiting = |row: &aether_core::agent::Agent, turns| {
        row.stats.turns >= turns && row.status.kind() == AgentStatusKind::Waiting
    };
    tokio::time::timeout(
        Duration::from_secs(4),
        wait_for(h.store.as_ref(), id, |row| waiting(row, 2)),
    )
    .await
    .expect("the completion reminder settled");
    h.runtime
        .update_agent(
            id,
            aether_runtime::AgentUpdate {
                approval: Some(ApprovalPolicy::default()),
                ..Default::default()
            },
            Actor::user(),
        )
        .unwrap();
    add_large_user_history(h.store.as_ref(), id, 64);
    h.runtime
        .send_message(id, vec![ContentBlock::text(WAKE)], Actor::user())
        .unwrap();
    tokio::time::timeout(
        Duration::from_secs(4),
        wait_for(h.store.as_ref(), id, |row| waiting(row, 3)),
    )
    .await
    .expect("the replacement settled");

    let sent = prompts.lock().unwrap().clone();
    let wire_input = wire_input.lock().unwrap().take();
    assert_fitted_codex_replay(&h, id, &sent, WAKE, &wire_input);
    h.runtime.shutdown().await;
}

fn assert_fitted_codex_replay(
    h: &Harness,
    id: AgentId,
    sent: &[String],
    wake: &str,
    wire_input: &serde_json::Value,
) {
    use aether_context::estimate::TokenEstimator;

    assert_eq!(
        sent.len(),
        4,
        "a reminder, a refused resume, and one replacement"
    );
    let fresh = &sent[3];
    let snapshot = replacement_snapshot(h, id);
    assert_eq!(snapshot.messages[0].text(), *fresh);
    let window = snapshot.capabilities.unwrap().context_window;
    let [note, user] = wire_input.as_array().unwrap().as_slice() else {
        panic!("gated Codex should receive a network note and the replay prompt");
    };
    assert_eq!(user["text"].as_str(), Some(fresh.as_str()));
    let note = note["text"].as_str().unwrap();
    assert!(note.starts_with("Network for this turn:"));
    let input = snapshot.token_estimate + TokenEstimator.text(note) + 4;
    assert!(
        input + snapshot.params.max_output_tokens.unwrap() <= window,
        "{input} input tokens exceed the {window}-token window with output reserved"
    );
    assert!(fresh.contains("Earlier records were omitted"));
    assert!(fresh.contains("historical note 63:"));
    assert!(!fresh.contains("historical note 0:"));
    assert!(fresh.ends_with(wake));
}

fn replacement_snapshot(h: &Harness, id: AgentId) -> aether_core::snapshot::InvocationSnapshot {
    let events = h
        .store
        .latest_events(
            1,
            &EventFilter {
                types: vec!["snapshot.created".into()],
                ..EventFilter::own_events(id)
            },
        )
        .unwrap();
    let EventKind::SnapshotCreated { snapshot, .. } = events[0].kind else {
        panic!("expected the replacement snapshot");
    };
    let snapshot = h.store.snapshot(snapshot).unwrap().unwrap();
    assert_eq!(snapshot.agent_id, id);
    assert_eq!(snapshot.messages.len(), 1);
    snapshot
}

#[tokio::test]
async fn claude_replay_fits_a_merged_run_of_historical_user_messages() {
    const WAKE: &str = "report the recent Claude notes";
    let prompts = Arc::new(Mutex::new(Vec::new()));
    let wire_input = Arc::new(Mutex::new(serde_json::Value::Null));
    let mut engine = LostSessionEngine::new(
        EngineKind::CLAUDE_CODE,
        SessionFailure::ResumeRefused {
            reason: "No conversation found",
            follow_up: WAKE,
            teardown_unconfirmed: false,
        },
        prompts.clone(),
    );
    engine.fresh_wire_input = Some(wire_input.clone());
    let h = harness_with_engine(Arc::new(engine), prompts.clone(), Arc::default()).await;
    let id = start_recovery_agent(&h, ModelRef::new("claude-code", "haiku"), vec![]);
    for turns in 2..=3 {
        tokio::time::timeout(
            Duration::from_secs(5),
            wait_for(h.store.as_ref(), id, |row| {
                row.stats.turns >= turns && row.status.kind() == AgentStatusKind::Waiting
            }),
        )
        .await
        .expect("the Claude turn settled");
        if turns == 2 {
            add_large_user_history(h.store.as_ref(), id, 256);
            h.runtime
                .send_message(id, vec![ContentBlock::text(WAKE)], Actor::user())
                .unwrap();
        }
    }
    let sent = prompts.lock().unwrap().clone();
    assert_eq!(
        sent.len(),
        4,
        "expected one refused resume and one replacement"
    );
    let wire = wire_input.lock().unwrap().take();
    let fresh = wire["message"]["content"][0]["text"].as_str().unwrap();
    assert_eq!(fresh, sent[3]);
    assert_fitted_claude_replay(&h, id, fresh, WAKE);
    h.runtime.shutdown().await;
}

fn assert_fitted_claude_replay(h: &Harness, id: AgentId, fresh: &str, wake: &str) {
    use aether_context::estimate::TokenEstimator;

    let snapshot = replacement_snapshot(h, id);
    assert_eq!(snapshot.messages[0].text(), fresh);
    let window = snapshot.capabilities.unwrap().context_window;
    let fixed_tokens: u32 = snapshot
        .layers
        .iter()
        .filter(|layer| layer.kind != aether_core::snapshot::LayerKind::RecentTail)
        .map(|layer| layer.tokens)
        .sum();
    let total =
        fixed_tokens + TokenEstimator.text(fresh) + 4 + snapshot.params.max_output_tokens.unwrap();
    assert!(
        total <= window,
        "Claude received {total} tokens for a {window}-token window"
    );
    assert!(fresh.contains("Earlier records were omitted"));
    assert!(fresh.contains("historical note 255:"));
    assert!(!fresh.contains("historical note 0:"));
    assert!(fresh.ends_with(wake));
}

#[tokio::test]
async fn claude_replay_keeps_the_current_request_outside_history_after_an_interrupted_tool() {
    const WAKE: &str = "deliver the updated ledger request";
    let prompts = Arc::new(Mutex::new(Vec::new()));
    let engine = LostSessionEngine::new(
        EngineKind::CLAUDE_CODE,
        SessionFailure::ResumeRefused {
            reason: "No conversation found",
            follow_up: WAKE,
            teardown_unconfirmed: false,
        },
        prompts.clone(),
    );
    let h = harness_with_engine(Arc::new(engine), prompts.clone(), Arc::default()).await;
    let id = start_recovery_agent(&h, ModelRef::new("claude-code", "haiku"), vec![]);
    let waiting = |turns| {
        let store = h.store.as_ref();
        async move {
            tokio::time::timeout(
                Duration::from_secs(5),
                wait_for(store, id, |row| {
                    row.stats.turns >= turns && row.status.kind() == AgentStatusKind::Waiting
                }),
            )
            .await
            .unwrap();
        }
    };
    waiting(2).await;
    h.store
        .commit(
            aether_store::Commit::new().event(
                aether_core::event::EventDraft::new(
                    Actor::agent(id),
                    EventKind::AgentMessage {
                        role: MessageRole::Assistant,
                        content: vec![ContentBlock::ToolUse {
                            id: "unfinished".into(),
                            name: "shell".into(),
                            input: serde_json::json!({}),
                        }],
                        invocation: None,
                    },
                )
                .agent(id),
            ),
        )
        .unwrap();
    h.runtime
        .send_message(
            id,
            vec![ContentBlock::text(format!(
                "{}{WAKE}",
                "old ".repeat(475_000)
            ))],
            Actor::user(),
        )
        .unwrap();
    waiting(3).await;

    let sent = prompts.lock().unwrap().clone();
    assert_eq!(sent.len(), 4);
    let replacement = &sent[3];
    assert_eq!(
        replacement.matches(WAKE).count(),
        1,
        "current input was replayed as history"
    );
    assert!(
        replacement.contains(PRIOR_OUTPUT),
        "duplicate input displaced the earlier result"
    );
    assert!(replacement.ends_with(WAKE));
    h.runtime.shutdown().await;
}

fn add_large_user_history(store: &dyn Store, id: AgentId, notes: usize) {
    use aether_core::event::EventDraft;
    use aether_store::Commit;

    let mut commit = Commit::new();
    let paragraph = ContentBlock::text("details ".repeat(16));
    for i in 0..notes {
        let mut content = vec![ContentBlock::text(format!("historical note {i}:"))];
        content.extend(std::iter::repeat_n(paragraph.clone(), 128));
        commit.push_event(
            EventDraft::new(
                Actor::user(),
                EventKind::AgentMessage {
                    role: MessageRole::User,
                    content,
                    invocation: None,
                },
            )
            .agent(id),
        );
    }
    let applied = store.commit(commit).unwrap();
    assert_eq!(applied.len(), notes);
    let last = applied.last().unwrap();
    assert_eq!(last.agent_id, Some(id));
}

#[tokio::test]
async fn unconfirmed_codex_teardown_fences_the_thread_and_replays_on_wake() {
    let prompts = Arc::new(Mutex::new(Vec::new()));
    let engine = Arc::new(LostSessionEngine::new(
        EngineKind::CODEX,
        SessionFailure::TeardownUnconfirmed,
        prompts.clone(),
    ));
    let h = harness_with_engine(engine, prompts.clone(), Arc::default()).await;
    let id = start_codex_recovery_agent(&h);
    let reminded = wait_for(h.store.as_ref(), id, |a| {
        a.stats.turns == 2 && a.status.kind() == AgentStatusKind::Waiting
    })
    .await;
    let fence = recovery_event(&h, id, "engine.teardown_unconfirmed");
    let replacement = reminded
        .engine_session
        .expect("the reminder opened a replacement");
    assert_ne!(Some(replacement.as_str()), fence["session"].as_str());
    h.runtime
        .send_message(
            id,
            vec![ContentBlock::text("check the new thread")],
            Actor::user(),
        )
        .expect("send");
    let parked = wait_for(h.store.as_ref(), id, |a| {
        a.stats.turns == 3 && a.status.kind() == AgentStatusKind::Waiting
    })
    .await;
    assert_eq!(parked.engine_session.as_deref(), Some(replacement.as_str()));
    let sent = prompts.lock().unwrap().clone();
    assert_eq!(sent.len(), 3, "one launch per turn");
    let replay = sent[1]
        .find(PRIOR_OUTPUT)
        .expect("tool output was replayed");
    let wake = sent[1]
        .find("you have not completed it")
        .expect("completion reminder was sent");
    assert!(replay < wake);
    assert!(
        !sent[2].contains(PRIOR_OUTPUT),
        "the replacement already holds the replay"
    );
    let payload = recovery_event(&h, id, "engine.session_lost");
    assert_eq!(
        payload["error"],
        "could not confirm codex app-server group exit"
    );
    assert_eq!(payload["session"], fence["session"]);
    assert!(payload["replayed_messages"].as_u64() > Some(0));
    h.runtime.shutdown().await;
}

fn recovery_event(h: &Harness, id: AgentId, name: &str) -> serde_json::Value {
    let event = h
        .store
        .latest_agent_custom_event(id, name)
        .expect("events")
        .expect(name);
    assert_eq!(event.agent_id, Some(id));
    let EventKind::Custom {
        name: recorded,
        payload,
    } = event.kind
    else {
        panic!("expected a recovery event");
    };
    assert_eq!(recorded, name);
    payload
}

/// A resumed session, reporting a shrinking context on every ordinary turn.
struct ContextCollapseEngine {
    prompts: Arc<Mutex<Vec<String>>>,
    /// Reported context size for call N (1-indexed); the last value repeats
    /// for any call past the end.
    reported_context: Vec<u64>,
    call: Arc<Mutex<usize>>,
}

#[async_trait::async_trait]
impl Engine for ContextCollapseEngine {
    fn kind(&self) -> EngineKind {
        EngineKind::CLAUDE_CODE
    }

    fn adapter(&self) -> String {
        "context-collapse/1".into()
    }

    async fn run(
        &self,
        turn: EngineTurn,
        _cancel: CancellationToken,
    ) -> Result<EngineRun, EngineError> {
        use aether_core::model::Usage;
        self.prompts.lock().unwrap().push(turn.prompt.clone());
        let mut call = self.call.lock().unwrap();
        let index = *call;
        *call += 1;
        drop(call);
        let context_tokens = self
            .reported_context
            .get(index)
            .or_else(|| self.reported_context.last())
            .copied()
            .expect("at least one reported context figure");
        let (tx, rx) = mpsc::channel(8);
        tokio::spawn(async move {
            // Same id every turn: an ordinary resumed session, no refusal.
            let _ = tx
                .send(EngineEvent::Session {
                    id: "sess_never_refused".into(),
                    model: None,
                    tools: vec![],
                })
                .await;
            let _ = tx
                .send(EngineEvent::Assistant {
                    content: vec![ContentBlock::text("done")],
                    usage: Some(Usage {
                        input_tokens: context_tokens,
                        ..Default::default()
                    }),
                    model: None,
                })
                .await;
            let _ = tx
                .send(EngineEvent::Done(EngineOutcome {
                    text: Some("done".into()),
                    ..Default::default()
                }))
                .await;
        });
        Ok(EngineRun {
            events: rx,
            input: None,
            decisions: None,
            stop: None,
        })
    }
}

/// `engine_sent` promises the session still holds what it was
/// sent, but Claude Code's own compaction can replace a retained turn with a
/// summary - invisibly to Aether. A sharp drop in the engine's reported
/// context between two ordinary (non-refused) turns is the cheap signal that
/// this happened, and must force the very next turn to resend everything,
/// exactly as a refused session would.
#[tokio::test]
async fn a_sharp_context_drop_forces_the_next_turn_to_resend_everything() {
    let prompts = Arc::new(Mutex::new(Vec::new()));
    let engine: Arc<dyn Engine> = Arc::new(ContextCollapseEngine {
        prompts: prompts.clone(),
        // The first requested follow-up drops below half of the reminder turn's context.
        reported_context: vec![20_000, 20_000, 8_000, 8_000],
        call: Arc::new(Mutex::new(0)),
    });
    let h = harness_with_engine(engine, prompts.clone(), Arc::default()).await;
    let (agent, _) = h
        .runtime
        .create_agent(
            CreateAgentSpec {
                role: "assistant".into(),
                name: Some("echo-worker".into()),
                objective: Some("reconcile the audit ledger".into()),
                model: Some(ModelRef::new("claude-code", "haiku")),
                start: true,
                config: Some(AgentConfig {
                    long_lived: true,
                    approval: ApprovalPolicy::none(),
                    ..Default::default()
                }),
                ..Default::default()
            },
            Actor::user(),
        )
        .expect("create");
    let id = agent.id;
    let reminded = wait_for(h.store.as_ref(), id, |a| {
        a.stats.turns >= 1 && a.status.kind() == AgentStatusKind::Waiting
    })
    .await;

    h.runtime
        .send_message(id, vec![ContentBlock::text("keep going")], Actor::user())
        .expect("send first follow-up");
    let collapsed = wait_for(h.store.as_ref(), id, |a| {
        a.stats.turns > reminded.stats.turns && a.status.kind() == AgentStatusKind::Waiting
    })
    .await;

    h.runtime
        .send_message(id, vec![ContentBlock::text("still going")], Actor::user())
        .expect("send second follow-up");
    wait_for(h.store.as_ref(), id, |a| {
        a.stats.turns > collapsed.stats.turns && a.status.kind() == AgentStatusKind::Waiting
    })
    .await;

    let sent = prompts.lock().unwrap().clone();
    assert_eq!(
        sent.len(),
        4,
        "the fresh turn, reminder, first follow-up, and resend"
    );
    assert!(
        sent[0].contains("reconcile the audit ledger"),
        "turn 1 is fresh: the whole assignment goes out: {}",
        sent[0]
    );
    assert!(
        !sent[2].contains("reconcile the audit ledger"),
        "the first follow-up's task text is unchanged and the session holds it, so the gate \
         must leave it out: {}",
        sent[2]
    );
    assert!(
        sent[3].contains("reconcile the audit ledger"),
        "the first follow-up reported a context collapse, so the next turn must resend everything \
         rather than trust a session that may have compacted it away: {}",
        sent[3]
    );
    h.runtime.shutdown().await;
}
