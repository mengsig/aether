//! Native permission/question reply channel semantics.
use super::*;
#[derive(Clone, Copy, Debug)]
enum QuestionChannel {
    Open,
    Full,
    Closed,
    Missing,
}

struct QuestionEngine(QuestionChannel);

#[async_trait::async_trait]
impl Engine for QuestionEngine {
    fn kind(&self) -> EngineKind {
        EngineKind::CLAUDE_CODE
    }

    fn adapter(&self) -> String {
        "question-test/1".into()
    }

    async fn run(
        &self,
        _turn: EngineTurn,
        cancel: CancellationToken,
    ) -> Result<EngineRun, EngineError> {
        let (events, rx) = mpsc::channel(8);
        let full = matches!(self.0, QuestionChannel::Full);
        let (decisions, answers) = if full {
            full_question_channel()
        } else {
            mpsc::channel(1)
        };
        let mut answers = if matches!(self.0, QuestionChannel::Open | QuestionChannel::Full) {
            Some(answers)
        } else {
            drop(answers);
            None
        };
        tokio::spawn(async move {
            events
                .send(EngineEvent::Question {
                    request_id: "question-1".into(),
                    prompt: "Which colour?".into(),
                })
                .await
                .expect("question delivered");
            if full {
                cancel.cancelled().await;
                drop(answers);
                return;
            }
            if let Some(answers) = answers.as_mut() {
                let answer = tokio::select! {
                    answer = answers.recv() => answer.expect("answer delivered"),
                    () = cancel.cancelled() => return,
                };
                assert_eq!(answer.request_id, "question-1");
                assert_eq!(answer.allow, answer.message.is_none());
                let action = if answer.allow { "Selected" } else { "Refused" };
                let text = format!("{action}: {}", answer.answer.expect("answer text"));
                events
                    .send(EngineEvent::Assistant {
                        content: vec![ContentBlock::text(&text)],
                        usage: None,
                        model: None,
                    })
                    .await
                    .expect("assistant delivered");
                events
                    .send(EngineEvent::Done(EngineOutcome {
                        text: Some(text),
                        ..Default::default()
                    }))
                    .await
                    .expect("outcome delivered");
            } else {
                cancel.cancelled().await;
            }
        });
        Ok(EngineRun {
            events: rx,
            input: None,
            decisions: (!matches!(self.0, QuestionChannel::Missing)).then_some(decisions),
            stop: None,
        })
    }
}

#[tokio::test]
async fn a_native_question_in_a_headless_tree_continues_without_operator_input() {
    let h = harness_with_engine(
        Arc::new(QuestionEngine(QuestionChannel::Open)),
        Arc::new(Mutex::new(Vec::new())),
        Arc::new(Mutex::new(Vec::new())),
    )
    .await;
    let mut parent = None;
    for interactive in [false, true] {
        let (agent, _) = h
            .runtime
            .create_agent(
                CreateAgentSpec {
                    role: "assistant".into(),
                    parent,
                    start: true,
                    config: Some(AgentConfig {
                        long_lived: true,
                        interactive: Some(interactive),
                        effort: Some(Effort::Medium),
                        approval: ApprovalPolicy::none(),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                Actor::user(),
            )
            .expect("create");
        assert_eq!(agent.config.interactive, Some(interactive));
        tokio::time::timeout(
            Duration::from_secs(3),
            engine_turn(&h, agent.id, "Choose a colour"),
        )
        .await
        .expect("headless questions do not wait for an answer");
        let messages = spoken(h.store.as_ref(), agent.id);
        assert!(messages.iter().any(|(role, text)| {
            *role == MessageRole::Assistant
                && text.starts_with("Refused: Nobody can answer")
                && text.contains("state the assumption")
        }));
        assert!(!messages.iter().any(|(_, text)| text == "Which colour?"));
        parent = Some(agent.id);
    }
    h.runtime.shutdown().await;
}

fn legacy_browser_child(h: &Harness) -> (AgentId, Actor) {
    use aether_core::event::{DeviceRole, OperatorOrigin};
    let operator = Actor::connected_user(OperatorOrigin::Device {
        device: aether_core::id::DeviceId::new(),
        name: "Browser".into(),
        connection: "paired".into(),
        role: Some(DeviceRole::Operator),
    });
    let (root, _) = h
        .runtime
        .create_agent(
            CreateAgentSpec {
                role: "worker".into(),
                start: true,
                ..Default::default()
            },
            operator.clone(),
        )
        .expect("legacy browser root");
    let (child, _) = h
        .runtime
        .create_agent(
            CreateAgentSpec {
                role: "worker".into(),
                parent: Some(root.id),
                objective: Some("Choose a colour".into()),
                start: true,
                config: Some(AgentConfig {
                    effort: Some(Effort::Medium),
                    ..Default::default()
                }),
                ..Default::default()
            },
            Actor::agent(root.id),
        )
        .expect("child");
    assert_eq!(root.config.interactive, Some(false));
    assert_eq!(child.config.interactive, Some(false));
    (child.id, operator)
}

#[tokio::test]
async fn a_native_question_from_a_legacy_browser_roots_child_reaches_the_operator() {
    let h = harness_with_engine(
        Arc::new(QuestionEngine(QuestionChannel::Open)),
        Arc::default(),
        Arc::default(),
    )
    .await;
    let (child, operator) = legacy_browser_child(&h);
    let prompt = tokio::time::timeout(
        Duration::from_secs(5),
        wait_until("native question", || {
            spoken(h.store.as_ref(), child)
                .into_iter()
                .find_map(|(role, text)| (role == MessageRole::Assistant).then_some(text))
        }),
    )
    .await
    .expect("question or refusal arrived");
    assert_eq!(prompt, "Which colour?");
    h.runtime
        .send_message(child, vec![ContentBlock::text("blue")], operator)
        .expect("answer");
    let done = tokio::time::timeout(
        Duration::from_secs(5),
        wait_for(h.store.as_ref(), child, |a| a.status.is_terminal()),
    )
    .await
    .expect("native turn settled");
    let AgentStatus::Completed {
        summary: Some(summary),
    } = done.status
    else {
        panic!("native question did not complete: {:?}", done.status);
    };
    assert!(summary.starts_with("Selected: "), "{summary}");
    assert_eq!(summary.lines().last(), Some("blue"));
    h.runtime.shutdown().await;
}

#[tokio::test]
async fn a_full_native_question_reply_channel_cannot_stall_a_headless_turn() {
    let h = harness_with_engine(
        Arc::new(QuestionEngine(QuestionChannel::Full)),
        Arc::new(Mutex::new(Vec::new())),
        Arc::new(Mutex::new(Vec::new())),
    )
    .await;
    let (agent, _) = h
        .runtime
        .create_agent(
            CreateAgentSpec {
                role: "assistant".into(),
                objective: Some("Choose a colour".into()),
                start: true,
                ..Default::default()
            },
            Actor::user(),
        )
        .expect("create headless root");
    assert_eq!(agent.config.interactive, Some(false));
    let failed = tokio::time::timeout(
        Duration::from_secs(3),
        wait_for(h.store.as_ref(), agent.id, |a| {
            a.status.kind() == AgentStatusKind::Failed
        }),
    )
    .await
    .expect("a full decision channel must not hold the turn open");
    assert!(format!("{:?}", failed.status).contains("declining a headless engine question"));
    h.runtime.shutdown().await;
}

struct ParkedQuestionEngine {
    handover: Mutex<Option<BridgeHandover>>,
    run: Mutex<Option<EngineRun>>,
}

#[async_trait::async_trait]
impl Engine for ParkedQuestionEngine {
    fn kind(&self) -> EngineKind {
        EngineKind::CLAUDE_CODE
    }

    fn adapter(&self) -> String {
        "parked-question-test/1".into()
    }

    async fn run(
        &self,
        turn: EngineTurn,
        _cancel: CancellationToken,
    ) -> Result<EngineRun, EngineError> {
        let args = &turn.mcp.as_ref().expect("the turn carries a bridge").args;
        let after = |flag: &str| {
            let at = args
                .iter()
                .position(|arg| arg == flag)
                .expect("bridge flag");
            args[at + 1].clone()
        };
        let agent = after("--agent").parse().expect("agent ID");
        let handover = self.handover.lock().unwrap().take().expect("one turn");
        handover
            .send((agent, after("--token")))
            .expect("bridge credentials");
        Ok(self.run.lock().unwrap().take().expect("one engine run"))
    }
}

fn full_question_channel() -> (
    mpsc::Sender<aether_engine::PermissionDecision>,
    mpsc::Receiver<aether_engine::PermissionDecision>,
) {
    let (decisions, answers) = mpsc::channel(1);
    decisions
        .try_send(aether_engine::PermissionDecision {
            request_id: "earlier-question".into(),
            allow: false,
            message: None,
            answer: None,
        })
        .expect("prefill the decision channel");
    (decisions, answers)
}

async fn complete_parked_question_task(
    h: &Harness,
    expected: AgentId,
    credentials: (AgentId, String),
) {
    let (id, token) = credentials;
    assert_eq!(id, expected);
    let (reply, is_error) = h
        .runtime
        .engine_tool(
            id,
            &token,
            "complete_task".into(),
            serde_json::json!({"summary": "done"}),
        )
        .await
        .unwrap();
    assert!(!is_error, "{reply}");
}

#[tokio::test]
async fn a_full_question_channel_during_park_preserves_the_committed_task_outcome() {
    let (decisions, mut answers) = full_question_channel();
    let (handover, ready) = tokio::sync::oneshot::channel();
    let (input, mut inputs) = mpsc::channel(1);
    let (events, rx) = mpsc::channel(1);
    let engine = Arc::new(ParkedQuestionEngine {
        handover: Mutex::new(Some(handover)),
        run: Mutex::new(Some(EngineRun {
            events: rx,
            input: Some(input),
            decisions: Some(decisions),
            stop: None,
        })),
    });
    let h = harness_with_engine(engine, Arc::default(), Arc::default()).await;
    let (agent, task) = h
        .runtime
        .create_agent(
            CreateAgentSpec {
                role: "worker".into(),
                objective: Some("complete before the question".into()),
                start: true,
                ..Default::default()
            },
            Actor::user(),
        )
        .unwrap();
    let task = task.expect("worker task").id;
    tokio::time::timeout(Duration::from_secs(3), async {
        complete_parked_question_task(&h, agent.id, ready.await.expect("bridge credentials")).await;
        // The driver closes engine input when it starts parking.
        assert!(inputs.recv().await.is_none(), "unexpected steered input");
        events
            .send(EngineEvent::Question {
                request_id: "late-question".into(),
                prompt: "Which colour?".into(),
            })
            .await
            .expect("question delivered");
        drop(events);
        let ended = wait_for(h.store.as_ref(), agent.id, |agent| {
            agent.status.is_terminal()
        })
        .await;
        assert_eq!(ended.status.kind(), AgentStatusKind::Completed);
        h.runtime.shutdown().await;
    })
    .await
    .expect("wind-down must finish while the decision channel remains full");
    let stored_task = h.store.task(task).unwrap().unwrap();
    let aether_core::task::TaskStatus::Completed { result } = stored_task.status else {
        panic!("expected completed task, got {:?}", stored_task.status);
    };
    assert_eq!(result.summary, "done");
    assert_eq!(answers.try_recv().unwrap().request_id, "earlier-question");
}

#[tokio::test]
async fn question_answers_without_steering_are_delivered_or_retained_on_channel_failure() {
    for channel in [
        QuestionChannel::Open,
        QuestionChannel::Closed,
        QuestionChannel::Missing,
    ] {
        let h = harness_with_engine(
            Arc::new(QuestionEngine(channel)),
            Arc::new(Mutex::new(Vec::new())),
            Arc::new(Mutex::new(Vec::new())),
        )
        .await;
        let id = chat_agent(&h);
        h.runtime
            .send_message(
                id,
                vec![ContentBlock::text("Choose a colour")],
                Actor::user(),
            )
            .expect("start");
        wait_for(h.store.as_ref(), id, |_| {
            spoken(h.store.as_ref(), id)
                .iter()
                .any(|(role, text)| *role == MessageRole::Assistant && text == "Which colour?")
        })
        .await;
        h.runtime
            .send_message(id, vec![ContentBlock::text("blue")], Actor::user())
            .expect("answer");
        let agent = wait_for(h.store.as_ref(), id, |a| match channel {
            QuestionChannel::Open => {
                a.status.kind() == AgentStatusKind::Waiting && a.stats.turns == 1
            }
            _ => a.status.kind() == AgentStatusKind::Failed,
        })
        .await;
        let last = h.store.inbox_last_seq(id).expect("last inbox seq");
        match channel {
            QuestionChannel::Open => {
                assert_eq!(agent.inbox_cursor, last);
                assert!(spoken(h.store.as_ref(), id).iter().any(|(role, text)| {
                    *role == MessageRole::Assistant && text.contains("blue")
                }));
            }
            _ => {
                assert!(agent.inbox_cursor < last, "{channel:?}: answer was lost");
                assert!(format!("{:?}", agent.status).contains("answer remains queued"));
                assert_eq!(
                    h.store
                        .inbox(id, agent.inbox_cursor)
                        .expect("pending")
                        .len(),
                    1
                );
            }
        }
        h.runtime.shutdown().await;
    }
}

/// Takes one steered message without acknowledging it, asks a question,
/// reads what follows the answer, then refuses the steered message (#306).
/// Every later turn just answers.
#[derive(Default)]
struct SteerThenQuestion {
    prompts: Arc<Mutex<Vec<String>>>,
    answers: Arc<Mutex<Vec<String>>>,
    inputs: Arc<Mutex<Vec<String>>>,
}

const STEER: &str = "also update the changelog";

#[async_trait::async_trait]
impl Engine for SteerThenQuestion {
    fn kind(&self) -> EngineKind {
        EngineKind::CLAUDE_CODE
    }

    fn adapter(&self) -> String {
        "steer-then-question-test/1".into()
    }

    async fn run(
        &self,
        turn: EngineTurn,
        cancel: CancellationToken,
    ) -> Result<EngineRun, EngineError> {
        let first = {
            let mut prompts = self.prompts.lock().unwrap();
            prompts.push(turn.prompt.clone());
            prompts.len() == 1
        };
        let (events, rx) = mpsc::channel(16);
        let say = |text: &str| EngineEvent::Assistant {
            content: vec![ContentBlock::text(text)],
            usage: None,
            model: None,
        };
        let done = || {
            EngineEvent::Done(EngineOutcome {
                closing_accounting: true,
                text: Some("done".into()),
                ..Default::default()
            })
        };
        if !first {
            events.send(say("done")).await.expect("reply");
            events.send(done()).await.expect("outcome");
            return Ok(EngineRun {
                events: rx,
                input: None,
                decisions: None,
                stop: None,
            });
        }
        let (input_tx, mut input) = mpsc::channel::<aether_engine::EngineInput>(16);
        let (decisions, mut answers_rx) = mpsc::channel::<aether_engine::PermissionDecision>(1);
        let (answers, inputs) = (self.answers.clone(), self.inputs.clone());
        tokio::spawn(async move {
            events.send(say("working")).await.expect("working");
            let steered = tokio::select! {
                steered = input.recv() => steered.expect("the steered message"),
                () = cancel.cancelled() => return,
            };
            inputs.lock().unwrap().push(steered.text);
            events
                .send(EngineEvent::Question {
                    request_id: "question-1".into(),
                    prompt: "Which colour?".into(),
                })
                .await
                .expect("question");
            let answer = tokio::select! {
                answer = answers_rx.recv() => answer.expect("the answer"),
                () = cancel.cancelled() => return,
            };
            answers
                .lock()
                .unwrap()
                .push(answer.answer.expect("answer text"));
            // The reply, when it follows as input; bounded so a reply that
            // never comes fails the assertions instead of hanging.
            if let Ok(Some(next)) = tokio::time::timeout(Duration::from_secs(2), input.recv()).await
            {
                inputs.lock().unwrap().push(next.text);
            }
            events
                .send(EngineEvent::InputRejected {
                    reason: "turn is over".into(),
                })
                .await
                .expect("rejection");
            events.send(say("done")).await.expect("reply");
            events.send(done()).await.expect("outcome");
        });
        Ok(EngineRun {
            events: rx,
            input: Some(input_tx),
            decisions: Some(decisions),
            stop: None,
        })
    }
}

#[tokio::test]
async fn an_answer_never_consumes_past_a_steered_message_the_engine_then_refuses() {
    let engine = Arc::new(SteerThenQuestion::default());
    let h = harness_with_engine(
        engine.clone(),
        Arc::new(Mutex::new(Vec::new())),
        Arc::new(Mutex::new(Vec::new())),
    )
    .await;
    let id = chat_agent(&h);
    let store = h.store.clone();
    let said = |text: &'static str| {
        let store = store.clone();
        move |_: &aether_core::agent::Agent| {
            spoken(store.as_ref(), id)
                .iter()
                .any(|(role, t)| *role == MessageRole::Assistant && t == text)
        }
    };
    h.runtime
        .send_message(id, vec![ContentBlock::text("start")], Actor::user())
        .expect("start");
    wait_for(h.store.as_ref(), id, said("working")).await;
    h.runtime
        .send_message(id, vec![ContentBlock::text(STEER)], Actor::user())
        .expect("steer");
    wait_for(h.store.as_ref(), id, said("Which colour?")).await;
    h.runtime
        .send_message(id, vec![ContentBlock::text("blue")], Actor::user())
        .expect("answer");

    // The refused steer and the reply that followed it open the next turn.
    let agent = wait_for(h.store.as_ref(), id, |a| {
        a.status.kind() == AgentStatusKind::Waiting && a.stats.turns >= 2
    })
    .await;
    assert_eq!(agent.inbox_cursor, h.store.inbox_last_seq(id).expect("seq"));
    let answers = engine.answers.lock().unwrap().clone();
    assert_eq!(answers.len(), 1, "{answers:?}");
    assert!(!answers[0].contains("blue"), "{answers:?}");
    let inputs = engine.inputs.lock().unwrap().clone();
    assert_eq!(inputs.len(), 2, "the reply followed the steer: {inputs:?}");
    assert!(
        inputs[0].contains(STEER) && inputs[1].contains("blue"),
        "{inputs:?}"
    );
    let prompts = engine.prompts.lock().unwrap().clone();
    assert_eq!(prompts.len(), 2, "{prompts:?}");
    assert!(
        prompts[1].contains(STEER) && prompts[1].contains("blue"),
        "{prompts:?}"
    );

    // The cursor never passed the steer without recording it consumed.
    let steer = h
        .store
        .inbox(id, 0)
        .expect("inbox")
        .into_iter()
        .find(|item| format!("{:?}", item.kind).contains(STEER))
        .expect("the steered item");
    let events = h
        .store
        .events(0, 10_000, &EventFilter::for_agent(id))
        .expect("events");
    let consumed: Vec<_> = events
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::InboxConsumed { up_to, items } => Some((*up_to, items.clone())),
            _ => None,
        })
        .collect();
    assert!(
        consumed
            .iter()
            .all(|(up_to, items)| *up_to < steer.seq || items.contains(&steer.id)),
        "{consumed:?}"
    );
    assert!(
        consumed.iter().any(|(_, items)| items.contains(&steer.id)),
        "the steer is consumed by the next turn: {consumed:?}"
    );
    h.runtime.shutdown().await;
}
