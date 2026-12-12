//! Lost sessions and context-collapse recovery.
use super::*;
enum SessionFailure {
    ResumeRefused(&'static str),
    TeardownUnconfirmed,
}

/// Reports a session and runs a tool so the next turn has history to replay.
struct LostSessionEngine {
    kind: EngineKind,
    failure: SessionFailure,
    prompts: Arc<Mutex<Vec<String>>>,
}

impl LostSessionEngine {
    fn new(kind: EngineKind, failure: SessionFailure, prompts: Arc<Mutex<Vec<String>>>) -> Self {
        Self {
            kind,
            failure,
            prompts,
        }
    }
}

const PRIOR_COMMAND: &str = "grep -c sentinel ledger.csv";
const PRIOR_OUTPUT: &str = "41 sentinel rows";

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
        let launches = {
            let mut prompts = self.prompts.lock().unwrap();
            prompts.push(turn.prompt);
            prompts.len()
        };
        let refusal = match self.failure {
            SessionFailure::ResumeRefused(reason) if launches == 2 && turn.session.is_some() => {
                Some(reason)
            }
            _ => None,
        };
        let teardown_unconfirmed =
            matches!(self.failure, SessionFailure::TeardownUnconfirmed) && launches == 1;
        let (events, rx) = mpsc::channel(4);
        if let Some(refusal) = refusal {
            events
                .try_send(EngineEvent::Done(EngineOutcome {
                    is_error: true,
                    error: Some(refusal.into()),
                    session_lost: true,
                    ..Default::default()
                }))
                .expect("refused resume receipt");
        } else {
            let session = turn
                .session
                .unwrap_or_else(|| format!("s{}", ulid::Ulid::generate()));
            for event in history_with_receipt(session, teardown_unconfirmed) {
                events
                    .try_send(event)
                    .expect("one tool, one session, one receipt");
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

fn history_with_receipt(session: String, teardown_unconfirmed: bool) -> [EngineEvent; 4] {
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
        SessionFailure::ResumeRefused("No conversation found with session ID: s1"),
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
        3,
        "one fresh turn, one refused resume, one retry"
    );
    assert!(
        !sent[1].contains("migrate the ledger sentinel"),
        "the gate trimmed the resumed turn: {}",
        sent[1]
    );
    assert!(
        sent[2].contains("migrate the ledger sentinel") && sent[2].contains("Scope:"),
        "the retry runs on a session that retains nothing: {}",
        sent[2]
    );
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
    let (agent, _) = h
        .runtime
        .create_agent(
            CreateAgentSpec {
                role: "assistant".into(),
                objective: Some("count the ledger sentinels".into()),
                model: Some(ModelRef::new("codex", "gpt-6.1-sol")),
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
    const REFUSAL: &str = "could not resume thread: thread t1 already has an active writer";
    let prompts = Arc::new(Mutex::new(Vec::new()));
    let engine: Arc<dyn Engine> = Arc::new(LostSessionEngine::new(
        EngineKind::CODEX,
        SessionFailure::ResumeRefused(REFUSAL),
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
    wait_for(h.store.as_ref(), id, |a| {
        a.stats.turns > started.stats.turns && a.status.kind() == AgentStatusKind::Waiting
    })
    .await;

    let sent = prompts.lock().unwrap().clone();
    assert_eq!(
        sent.len(),
        3,
        "one fresh turn, one refused resume, one retry"
    );
    assert!(
        !sent[1].contains(PRIOR_OUTPUT),
        "the resumed thread holds the transcript, so it is not repeated: {}",
        sent[1]
    );
    let fresh = &sent[2];
    for prior in [PRIOR_COMMAND, PRIOR_OUTPUT, "count the ledger sentinels"] {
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

    let events = h
        .store
        .events(0, 10_000, &EventFilter::for_agent(id))
        .expect("events");
    let recorded: Vec<&serde_json::Value> = events
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::Custom { name, payload } if name == "engine.session_lost" => Some(payload),
            _ => None,
        })
        .collect();
    assert_eq!(recorded.len(), 1, "one lost thread, one record");
    assert_eq!(recorded[0]["error"], REFUSAL);
    assert_eq!(recorded[0]["engine"], "codex");
    assert_eq!(recorded[0]["session"], lost_session.as_str());
    assert!(recorded[0]["replayed_messages"].as_u64() > Some(0));
    h.runtime.shutdown().await;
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
    let parked = wait_for(h.store.as_ref(), id, |a| {
        a.stats.turns == 1 && a.status.kind() == AgentStatusKind::Waiting
    })
    .await;
    assert!(
        parked.engine_session.is_none(),
        "the old session can still be resumed"
    );
    let fence = recovery_event(&h, id, "engine.teardown_unconfirmed");
    for wake in 1..=2 {
        h.runtime
            .send_message(
                id,
                vec![ContentBlock::text(format!("wake {wake}"))],
                Actor::user(),
            )
            .expect("send");
        let parked = wait_for(h.store.as_ref(), id, |a| {
            a.stats.turns == wake + 1 && a.status.kind() == AgentStatusKind::Waiting
        })
        .await;
        assert!(
            parked.engine_session.is_some(),
            "the replacement must remain resumable"
        );
    }
    let sent = prompts.lock().unwrap().clone();
    assert_eq!(sent.len(), 3, "one launch per turn");
    let replay = sent[1]
        .find(PRIOR_OUTPUT)
        .expect("tool output was replayed");
    let wake = sent[1].find("wake 1").expect("wake message was sent");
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
        // Turn 2 reports under half of turn 1's figure - the drop.
        reported_context: vec![20_000, 8_000, 8_000],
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
    let turn1 = wait_for(h.store.as_ref(), id, |a| {
        a.stats.turns >= 1 && a.status.kind() == AgentStatusKind::Waiting
    })
    .await;

    h.runtime
        .send_message(id, vec![ContentBlock::text("keep going")], Actor::user())
        .expect("send turn 2");
    let turn2 = wait_for(h.store.as_ref(), id, |a| {
        a.stats.turns > turn1.stats.turns && a.status.kind() == AgentStatusKind::Waiting
    })
    .await;

    h.runtime
        .send_message(id, vec![ContentBlock::text("still going")], Actor::user())
        .expect("send turn 3");
    wait_for(h.store.as_ref(), id, |a| {
        a.stats.turns > turn2.stats.turns && a.status.kind() == AgentStatusKind::Waiting
    })
    .await;

    let sent = prompts.lock().unwrap().clone();
    assert_eq!(
        sent.len(),
        3,
        "one fresh turn, one ordinary turn, one retry"
    );
    assert!(
        sent[0].contains("reconcile the audit ledger"),
        "turn 1 is fresh: the whole assignment goes out: {}",
        sent[0]
    );
    assert!(
        !sent[1].contains("reconcile the audit ledger"),
        "turn 2's task text is unchanged and the session holds it, so the gate \
         must leave it out: {}",
        sent[1]
    );
    assert!(
        sent[2].contains("reconcile the audit ledger"),
        "turn 2 reported a context collapse, so turn 3 must resend everything \
         rather than trust a session that may have compacted it away: {}",
        sent[2]
    );
    h.runtime.shutdown().await;
}
