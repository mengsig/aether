//! A wake past the resume window starts a new native session, which must
//! still be told what the old one did.
use super::*;

/// Said only in the failed turn, so only the dropped session ever held it.
const FINDING: &str = "ledger batch D944 had a pending adjustment";

/// Fails its first turn after stating `FINDING`, folds whatever transcript it
/// is shown into a checkpoint, and answers every later turn.
struct FailOnceEngine {
    prompts: Arc<Mutex<Vec<String>>>,
}

impl FailOnceEngine {
    fn reply(&self, turn: &EngineTurn) -> (String, EngineOutcome) {
        if turn.summary_only {
            let state = match turn.prompt.contains(FINDING) {
                true => FINDING,
                false => "nothing was found",
            };
            let checkpoint = serde_json::json!({"checkpoint": {"objective": "reconcile",
                "state": state, "decisions": [], "constraints": [], "open_loops": [],
                "artifacts": []}});
            let text = checkpoint.to_string();
            let outcome = EngineOutcome {
                text: Some(text.clone()),
                ..Default::default()
            };
            return (text, outcome);
        }
        let first = {
            let mut prompts = self.prompts.lock().unwrap();
            prompts.push(turn.prompt.clone());
            prompts.len() == 1
        };
        if first {
            let outcome = EngineOutcome {
                is_error: true,
                error: Some("provider request failed".into()),
                ..Default::default()
            };
            return (FINDING.into(), outcome);
        }
        let outcome = EngineOutcome {
            text: Some("finished".into()),
            ..Default::default()
        };
        ("finished".into(), outcome)
    }
}

#[async_trait::async_trait]
impl Engine for FailOnceEngine {
    fn kind(&self) -> EngineKind {
        EngineKind::CLAUDE_CODE
    }
    fn adapter(&self) -> String {
        "cold-wake-test/1".into()
    }
    async fn run(
        &self,
        turn: EngineTurn,
        _cancel: CancellationToken,
    ) -> Result<EngineRun, EngineError> {
        let (text, outcome) = self.reply(&turn);
        let (tx, rx) = mpsc::channel(4);
        tx.send(EngineEvent::Session {
            id: turn.new_session_id,
            model: None,
            tools: vec![],
        })
        .await
        .unwrap();
        tx.send(EngineEvent::Assistant {
            content: vec![ContentBlock::text(&text)],
            usage: None,
            model: None,
        })
        .await
        .unwrap();
        tx.send(EngineEvent::Done(EngineOutcome {
            closing_accounting: true,
            ..outcome
        }))
        .await
        .unwrap();
        Ok(EngineRun {
            events: rx,
            input: None,
            decisions: None,
            stop: None,
        })
    }
}

/// R3, with no checkpoint yet: the failed turn's finding reaches the new
/// session through the fold the wake requests, not just the wake's note.
#[tokio::test]
async fn a_cold_wake_tells_the_new_session_what_the_old_one_found() {
    let prompts = Arc::new(Mutex::new(Vec::new()));
    let engine = Arc::new(FailOnceEngine {
        prompts: prompts.clone(),
    });
    let h = build_harness(
        engine,
        prompts.clone(),
        Arc::default(),
        None,
        Some("[retention]\nresume_window_days = 0\n"),
        None,
        |config| config.max_consecutive_failures = 1,
    )
    .await;
    let (agent, _) = h
        .runtime
        .create_agent(
            CreateAgentSpec {
                objective: Some("reconcile invoice G729".into()),
                start: true,
                config: Some(AgentConfig {
                    approval: ApprovalPolicy::none(),
                    ..Default::default()
                }),
                ..Default::default()
            },
            Actor::user(),
        )
        .expect("create");
    let ended = wait_for(h.store.as_ref(), agent.id, |a| a.status.is_terminal()).await;
    assert_eq!(ended.status.kind(), AgentStatusKind::Failed, "{ended:?}");
    assert!(h.store.latest_checkpoint(agent.id).unwrap().is_none());

    let woken = h
        .runtime
        .wake_agent_with(agent.id, Actor::user(), Some("continue".into()))
        .expect("woken");
    assert_eq!(woken.agent.engine_session, None, "past the window");
    wait_until("the woken turn ran", || {
        (prompts.lock().unwrap().len() >= 2).then_some(())
    })
    .await;

    let prompt = prompts.lock().unwrap()[1].clone();
    assert!(prompt.contains("resume window"), "the note: {prompt}");
    assert!(
        prompt.contains(FINDING),
        "the old session's finding: {prompt}"
    );
}
