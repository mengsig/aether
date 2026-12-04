//! A call that would park the turn is refused while another call of the turn
//! is announced and has no result of its own yet: parking ends the engine's
//! session, which would drop that call.
use std::future::Future;
use std::pin::{Pin, pin};
use std::task::Poll;

use super::background::{held_call, reply_of};
use super::stream_cancel::emit;
use super::*;

fn wait() -> Value {
    json!({"timeout_seconds": 3600})
}

/// Rounds of a test whose ordering an unfixed loop gets right by chance.
const ROUNDS: usize = 12;

fn sibling_call() -> EngineEvent {
    EngineEvent::Assistant {
        content: vec![ContentBlock::ToolUse {
            id: "sibling-1".into(),
            name: "Bash".into(),
            input: json!({"command": "make test"}),
        }],
        usage: None,
        model: None,
    }
}

fn sibling_result() -> EngineEvent {
    EngineEvent::ToolResult {
        tool_use_id: "sibling-1".into(),
        content: "ok".into(),
        is_error: false,
        exit_code: None,
    }
}

fn assert_refused(tool: &str, open: &str, (reply, is_error): &(String, bool)) {
    assert!(*is_error, "{tool} was served beside {open}: {reply}");
    assert!(
        reply.starts_with(&format!("{tool} refused:"))
            && reply.contains("have not returned yet")
            && reply.contains(open),
        "{reply}"
    );
}

/// Still the engine's turn: a parked one would answer that it is over.
async fn assert_not_parked(h: &Harness, turn: &TurnStarted) {
    let (reply, is_error) = raw_call(h, turn, "list_agents", json!({})).await;
    assert!(!is_error && !reply.contains(TURN_IS_OVER), "{reply}");
    assert!(!turn.observed.stopped() && !turn.observed.cancelled());
}

/// A harness tool that keeps the drive loop inside one bridge call until the
/// test lets it go, so everything the test queues meanwhile is pending at
/// once when the loop next chooses what to handle.
#[derive(Debug)]
struct Gate {
    entered: tokio::sync::Semaphore,
    release: tokio::sync::Semaphore,
}

#[derive(Debug)]
struct GateTool(Arc<Gate>);

#[async_trait::async_trait]
impl Tool for GateTool {
    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            spec: ToolSpec {
                name: "list_tasks".into(),
                description: "a call the test holds open".into(),
                input_schema: json!({"type": "object", "properties": {}}),
                strict: false,
            },
            side_effect: SideEffectClass::ReadOnly,
            needs_network: false,
        }
    }

    fn resources(&self, _: &Value, _: &ToolContext) -> Vec<ResourceKey> {
        vec![]
    }

    async fn execute(
        &self,
        _: Value,
        _: &ToolContext,
        _: CancellationToken,
    ) -> Result<ToolExecution, ToolError> {
        self.0.entered.add_permits(1);
        self.0.release.acquire().await.expect("gate").forget();
        Ok(ToolExecution::Outcome(ToolOutcome::ok("released")))
    }
}

/// Put a bridge call on the turn's channel without waiting for its answer:
/// the call's first poll sends it.
async fn queue<F: Future>(mut call: Pin<&mut F>) {
    let first = std::future::poll_fn(|cx| Poll::Ready(call.as_mut().poll(cx).is_pending()));
    assert!(first.await, "the call was answered before it was queued");
}

/// While the drive loop is held inside a bridge call, queue `event` on the
/// engine's stream and then a `wait_for` on the bridge; the wait's answer.
async fn wait_queued_behind(
    h: &Harness,
    turn: &TurnStarted,
    gate: &Gate,
    event: EngineEvent,
) -> (String, bool) {
    let mut held = pin!(raw_call(h, turn, "list_tasks", json!({})));
    queue(held.as_mut()).await;
    gate.entered.acquire().await.expect("gate").forget();
    emit(turn, event).await;
    let mut asked = pin!(raw_call(h, turn, "wait_for", wait()));
    queue(asked.as_mut()).await;
    gate.release.add_permits(1);
    let (reply, is_error) = held.await;
    assert!(!is_error, "{reply}");
    asked.await
}

fn new_gate() -> Arc<Gate> {
    Arc::new(Gate {
        entered: tokio::sync::Semaphore::new(0),
        release: tokio::sync::Semaphore::new(0),
    })
}

async fn gated_turn() -> (Harness, TurnStarted, Arc<Gate>) {
    let gate = new_gate();
    let tool = Arc::new(GateTool(gate.clone()));
    let mut h = harness_with_tool(Duration::from_secs(30), tool).await;
    let parent = start_coordinator(&h);
    let turn = turn_of(&mut h, parent).await;
    (h, turn, gate)
}

/// The existing ordering: the sibling's message is on the record, its result
/// is not. The wait is refused and nothing parks; once the result is in, the
/// same wait parks as usual.
#[tokio::test]
async fn wait_for_beside_an_unresolved_sibling_call_does_not_park() {
    let mut h = harness(Duration::from_secs(30)).await;
    let parent = start_coordinator(&h);
    let turn = turn_of(&mut h, parent).await;
    emit(&turn, sibling_call()).await;
    let refused = raw_call(&h, &turn, "wait_for", wait()).await;
    assert_refused("wait_for", "Bash", &refused);
    assert_not_parked(&h, &turn).await;

    emit(&turn, sibling_result()).await;
    let (reply, is_error) = call(&h, &turn, "wait_for", wait()).await;
    assert!(!is_error, "{reply}");
    let _ = turn.end.send(());
    wait_for_park(&h, parent).await;
    h.runtime.shutdown().await;
}

/// Claude streams a tool's start before the message that commits it. A wait
/// arriving in between must already see that call.
#[tokio::test]
async fn a_claude_call_streamed_but_not_yet_committed_refuses_the_wait() {
    const START: &str = r#"{"type":"stream_event","event":{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_sibling","name":"Bash","input":{}}}}"#;
    const MESSAGE: &str = r#"{"type":"assistant","message":{"id":"msg_1","role":"assistant","model":"claude-haiku","content":[{"type":"tool_use","id":"toolu_sibling","name":"Bash","input":{"command":"make test"}}]}}"#;
    const RESULT: &str = r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_sibling","content":"ok"}]}}"#;
    let mut h = harness(Duration::from_secs(30)).await;
    let parent = start_coordinator(&h);
    let turn = turn_of(&mut h, parent).await;
    let mut claude = aether_engine::claude_code::ParseState::default();
    for line in [START, MESSAGE] {
        for event in aether_engine::claude_code::parse_line(line, &mut claude) {
            emit(&turn, event).await;
        }
        let refused = raw_call(&h, &turn, "wait_for", wait()).await;
        assert_refused("wait_for", "Bash", &refused);
        assert_not_parked(&h, &turn).await;
    }
    for event in aether_engine::claude_code::parse_line(RESULT, &mut claude) {
        emit(&turn, event).await;
    }
    let (reply, is_error) = call(&h, &turn, "wait_for", wait()).await;
    assert!(!is_error, "{reply}");
    let _ = turn.end.send(());
    wait_for_park(&h, parent).await;
    h.runtime.shutdown().await;
}

/// Codex exec reports an MCP call when it starts and again when it completes.
/// A wait arriving in between must see the call the start announced.
#[tokio::test]
async fn a_codex_mcp_call_started_but_not_completed_refuses_the_wait() {
    const STARTED: &str = r#"{"type":"item.started","item":{"id":"item_7","type":"mcp_tool_call","server":"docs","tool":"search","arguments":{"query":"park"},"status":"in_progress"}}"#;
    const COMPLETED: &str = r#"{"type":"item.completed","item":{"id":"item_7","type":"mcp_tool_call","server":"docs","tool":"search","arguments":{"query":"park"},"result":{"content":[{"type":"text","text":"found"}]},"status":"completed"}}"#;
    let mut h = harness(Duration::from_secs(30)).await;
    let parent = start_agent(
        &h,
        CreateAgentSpec {
            model: Some(ModelRef::new("codex", "default")),
            ..coordinator_spec()
        },
    );
    let turn = turn_of(&mut h, parent).await;
    let mut codex = aether_engine::codex::ParseState::default();
    for event in aether_engine::codex::parse_line(STARTED, &mut codex) {
        emit(&turn, event).await;
    }
    let refused = raw_call(&h, &turn, "wait_for", wait()).await;
    assert_refused("wait_for", "mcp__docs__search", &refused);
    assert_not_parked(&h, &turn).await;

    for event in aether_engine::codex::parse_line(COMPLETED, &mut codex) {
        emit(&turn, event).await;
    }
    let (reply, is_error) = call(&h, &turn, "wait_for", wait()).await;
    assert!(!is_error, "{reply}");
    let _ = turn.end.send(());
    wait_for_park(&h, parent).await;
    h.runtime.shutdown().await;
}

/// The engine announced the sibling before it asked to wait, but the loop
/// finds both pending at once. Whichever channel it reads first, the wait is
/// decided after the announcement.
#[tokio::test]
async fn a_wait_queued_with_its_siblings_announcement_never_parks_over_it() {
    for round in 0..ROUNDS {
        let (h, turn, gate) = gated_turn().await;
        let answer = wait_queued_behind(&h, &turn, &gate, sibling_call()).await;
        assert!(
            answer.1,
            "round {round}: the wait parked over the sibling: {}",
            answer.0
        );
        assert_refused("wait_for", "Bash", &answer);
        assert_not_parked(&h, &turn).await;
        let _ = turn.end.send(());
        h.runtime.shutdown().await;
    }
}

/// The sibling's result was on the stream before the wait was asked, so the
/// wait is decided after it and parks: no refusal for a call already settled.
#[tokio::test]
async fn a_wait_queued_with_its_siblings_result_is_not_refused() {
    for round in 0..ROUNDS {
        let (h, turn, gate) = gated_turn().await;
        emit(&turn, sibling_call()).await;
        let refused = raw_call(&h, &turn, "wait_for", wait()).await;
        assert_refused("wait_for", "Bash", &refused);

        let (reply, is_error) = wait_queued_behind(&h, &turn, &gate, sibling_result()).await;
        assert!(
            !is_error,
            "round {round}: refused after the result: {reply}"
        );
        // The turn parked: any further call is told it is over.
        let (reply, _) = raw_call(&h, &turn, "list_agents", json!({})).await;
        assert!(reply.contains(TURN_IS_OVER), "round {round}: {reply}");
        let _ = turn.end.send(());
        h.runtime.shutdown().await;
    }
}

/// Every call that parks the turn is refused beside an open call, not only
/// `wait_for`; a delegate that does not wait parks nothing and is served.
#[tokio::test]
async fn every_parking_call_is_refused_beside_an_open_call() {
    let mut h = harness(Duration::from_secs(30)).await;
    let parent = start_coordinator(&h);
    let turn = turn_of(&mut h, parent).await;
    emit(&turn, sibling_call()).await;
    let delegate = |waits: bool| {
        json!({"model": "claude-code/haiku", "effort": "low", "role": "worker",
            "objective": "write the tests", "wait": waits})
    };
    for (name, input) in [
        ("ask_user", json!({"question": "which half?"})),
        ("delegate", delegate(true)),
        ("wait_for", wait()),
    ] {
        let refused = raw_call(&h, &turn, name, input).await;
        assert_refused(name, "Bash", &refused);
        assert_not_parked(&h, &turn).await;
    }
    let (reply, is_error) = raw_call(&h, &turn, "delegate", delegate(false)).await;
    assert!(
        !is_error,
        "a delegate that does not wait was refused: {reply}"
    );
    assert_not_parked(&h, &turn).await;
    let _ = turn.end.send(());
    h.runtime.shutdown().await;
}

/// A crossed grant ends the turn whatever else is open: the wait is answered
/// with the grant, not told to collect results and wait again.
#[tokio::test]
async fn a_wait_past_the_grant_ends_the_turn_despite_an_open_call() {
    let mut h = harness(Duration::from_secs(3600)).await;
    let coordinator = start_agent(&h, budgeted_spec(40_000));
    let child = idle_child(&h, coordinator);
    let turn = turn_of(&mut h, coordinator).await;
    emit(&turn, sibling_call()).await;
    spend_over_budget(&h, child, 41_000);

    let (reply, is_error) = raw_call(&h, &turn, "wait_for", wait()).await;
    assert!(is_error, "a wait past the grant was served: {reply}");
    assert!(
        reply.contains("token budget of 40000") && !reply.contains("have not returned yet"),
        "{reply}"
    );
    wait_until_asked_to_stop(&turn.observed, Duration::from_secs(5)).await;
    let stopped = wait_until(h.store.as_ref(), coordinator, |a| !a.is_live()).await;
    assert!(
        failed_with(&stopped).contains("token budget of 40000"),
        "{:?}",
        stopped.status
    );
    h.runtime.shutdown().await;
}

/// A held question parks once its last native job finishes, but not over a
/// call the engine started meanwhile, though the loop reads the job's end
/// first. It parks when that call has returned too.
#[tokio::test]
async fn a_held_wait_parks_only_once_a_call_started_beside_its_last_job_returns() {
    let gate = new_gate();
    let jobs = Script {
        background: Some("build".into()),
        ..Default::default()
    };
    let on_kill = OnKill::Report(vec![cancelled_with(Usage::default())]);
    let tool: Arc<dyn Tool> = Arc::new(GateTool(gate.clone()));
    let grace = Duration::from_millis(100);
    let h = build(grace, on_kill, jobs, Some(tool), ("", |_| {})).await;
    let question = json!({"question": "which half?"});
    let (h, turn, pending) = held_call(h, "ask_user", question).await;

    {
        let mut held = pin!(raw_call(&h, &turn, "list_tasks", json!({})));
        queue(held.as_mut()).await;
        gate.entered.acquire().await.expect("gate").forget();
        let finished = EngineEvent::BackgroundTask {
            id: "build".into(),
            running: false,
        };
        emit(&turn, finished).await;
        emit(&turn, sibling_call()).await;
        gate.release.add_permits(1);
        let (reply, is_error) = held.await;
        assert!(!is_error, "{reply}");
    }
    // Decided after both events: a parked turn would answer that it is over.
    let (reply, is_error) = raw_call(&h, &turn, "wait_for", wait()).await;
    assert!(is_error && reply.contains("pending"), "{reply}");
    assert!(!pending.is_finished(), "the question parked over the call");
    assert!(!turn.observed.stopped() && !turn.observed.cancelled());

    emit(&turn, sibling_result()).await;
    let reply = reply_of(pending).await;
    assert!(
        reply.contains("Question recorded") && reply.contains("Your turn ends here"),
        "{reply}"
    );
    let _ = turn.end.send(());
    h.runtime.shutdown().await;
}

/// A stream the engine gave up leaves a start that no message commits. Behind
/// a block the adapter does not report, the next message does not show it is
/// stale; the wait's own commit does, so later waits are not refused for it.
#[tokio::test]
async fn a_start_from_an_abandoned_claude_stream_does_not_refuse_later_waits() {
    const LOST: &str = r#"{"type":"stream_event","event":{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_lost","name":"Bash","input":{}}}}"#;
    const UNREPORTED: &str = r#"{"type":"stream_event","event":{"type":"content_block_start","index":0,"content_block":{"type":"redacted_thinking","data":"opaque"}}}"#;
    const WAIT_START: &str = r#"{"type":"stream_event","event":{"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"toolu_wait","name":"mcp__aether__wait_for","input":{}}}}"#;
    const WAIT_MESSAGE: &str = r#"{"type":"assistant","message":{"id":"msg_2","role":"assistant","model":"claude-haiku","content":[{"type":"tool_use","id":"toolu_wait","name":"mcp__aether__wait_for","input":{"timeout_seconds":3600}}]}}"#;
    let mut h = harness(Duration::from_secs(30)).await;
    let parent = start_coordinator(&h);
    let turn = turn_of(&mut h, parent).await;
    let mut claude = aether_engine::claude_code::ParseState::default();
    for event in aether_engine::claude_code::parse_line(LOST, &mut claude) {
        emit(&turn, event).await;
    }
    let refused = raw_call(&h, &turn, "wait_for", wait()).await;
    assert_refused("wait_for", "Bash", &refused);
    for line in [UNREPORTED, WAIT_START, WAIT_MESSAGE] {
        for event in aether_engine::claude_code::parse_line(line, &mut claude) {
            emit(&turn, event).await;
        }
    }
    let (reply, is_error) = raw_call(&h, &turn, "wait_for", wait()).await;
    assert!(
        !is_error,
        "refused for a start no message committed: {reply}"
    );
    let (reply, _) = raw_call(&h, &turn, "list_agents", json!({})).await;
    assert!(reply.contains(TURN_IS_OVER), "{reply}");
    let _ = turn.end.send(());
    h.runtime.shutdown().await;
}

/// What the engine goes on emitting cannot hold a wait back for good: the
/// wait is decided after the events buffered when it arrived, not after all.
#[tokio::test]
async fn a_wait_is_decided_though_the_engine_keeps_emitting() {
    let mut h = harness(Duration::from_secs(30)).await;
    let parent = start_coordinator(&h);
    let turn = turn_of(&mut h, parent).await;
    emit(&turn, sibling_call()).await;
    let emitting = Arc::new(AtomicBool::new(true));
    let events = turn.events.upgrade().expect("running engine");
    let flood = tokio::spawn({
        let emitting = emitting.clone();
        async move {
            while emitting.load(Ordering::Relaxed) {
                let delta = aether_core::model::StreamEvent::TextDelta {
                    index: 0,
                    text: "more".into(),
                };
                events
                    .send(EngineEvent::Delta(delta))
                    .await
                    .expect("open stream");
                tokio::task::yield_now().await;
            }
        }
    });
    let refused = raw_call(&h, &turn, "wait_for", wait()).await;
    emitting.store(false, Ordering::Relaxed);
    flood.await.expect("flood");
    assert_refused("wait_for", "Bash", &refused);
    assert_not_parked(&h, &turn).await;
    let _ = turn.end.send(());
    h.runtime.shutdown().await;
}
