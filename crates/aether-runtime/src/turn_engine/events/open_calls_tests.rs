//! Which calls of a turn a parking request would end it under.
use super::*;
use aether_core::id::SnapshotId;
use aether_core::model::{BlockStart, ModelRef};
use aether_core::snapshot::InvocationParams;

struct Turn {
    runtime: Arc<Runtime>,
    ctx: TurnCtx,
    snapshot: InvocationSnapshot,
    state: StreamState,
    _dir: tempfile::TempDir,
}

impl Turn {
    async fn start() -> Self {
        let (runtime, dir) = crate::test_runtime(|_| {}).await;
        let ctx = super::super::tests::started_agent_ctx(&runtime).await;
        let model = ModelRef::new("claude-code", "haiku");
        let configured = runtime.models.registry().resolve(&model).unwrap();
        let snapshot = InvocationSnapshot {
            id: SnapshotId::new(),
            agent_id: ctx.agent.id,
            task_id: None,
            turn: 0,
            model,
            adapter: None,
            capabilities: None,
            memory_ids: vec![],
            layers: vec![],
            messages: vec![],
            tools: vec![],
            params: InvocationParams::default(),
            token_estimate: 0,
            created_at: now(),
            memory_retrieval: None,
        };
        Self {
            state: StreamState::new(TurnPricing::default(), configured),
            runtime,
            ctx,
            snapshot,
            _dir: dir,
        }
    }

    fn handle(&mut self, event: EngineEvent) {
        let (runtime, snapshot) = (&self.runtime, &self.snapshot);
        handle_event(runtime, &mut self.ctx, snapshot, event, &mut self.state).unwrap();
    }

    fn streams(&mut self, index: usize, id: &str, name: &str) {
        self.handle(EngineEvent::Delta(StreamEvent::BlockStart {
            index,
            block: BlockStart::ToolUse {
                id: id.into(),
                name: name.into(),
                input: None,
            },
        }));
    }

    fn commits(&mut self, id: &str, name: &str, input: serde_json::Value) {
        self.handle(EngineEvent::Assistant {
            content: vec![ContentBlock::ToolUse {
                id: id.into(),
                name: name.into(),
                input,
            }],
            usage: None,
            model: None,
        });
    }

    fn returns(&mut self, id: &str) {
        self.handle(EngineEvent::ToolResult {
            tool_use_id: id.into(),
            content: "ok".into(),
            is_error: false,
            exit_code: None,
        });
    }

    fn open(&self, request: &str) -> Vec<&str> {
        self.state.open_beside(request)
    }
}

const WAIT: &str = "mcp__aether__wait_for";
const DELEGATE: &str = "mcp__aether__delegate";

#[tokio::test]
async fn codex_command_exit_status_survives_an_aether_fold() {
    use aether_context::{CompactionInputs, Compactor};
    use aether_engine::codex::{ParseState, parse_line};
    use aether_model::testing::ScriptedClient;
    use tokio_util::sync::CancellationToken;

    let mut turn = Turn::start().await;
    let mut parser = ParseState::default();
    let started = json!({"type": "item.started", "item": {
        "type": "command_execution", "id": "c1", "command": "check composition"
    }});
    let oversized_footer = format!("[output log: {}]", "é".repeat(8_300));
    let finished = json!({"type": "item.completed", "item": {
        "type": "command_execution", "id": "c1", "command": "check composition",
        "status": "failed", "exit_code": 7,
        "aggregated_output": format!("[exit code 99]\nerror: composition failed\n --> src/model.rs:42:9\n{oversized_footer}")
    }});
    for message in [started, finished] {
        for event in parse_line(&message.to_string(), &mut parser) {
            turn.handle(event);
        }
    }
    let entries = turn.runtime.store.transcript(turn.ctx.agent.id, 0).unwrap();
    let response =
        ScriptedClient::text(r#"{"checkpoint":{"objective":"check","state":"in progress"}}"#);
    let client = Arc::new(ScriptedClient::with_responses([response]));
    let compactor = Compactor::new(client, ModelRef::new("mock", "m"))
        .with_tool_evidence_source(turn.runtime.store.clone(), Default::default());
    let outcome = compactor
        .compact(
            CompactionInputs {
                agent: &turn.ctx.agent,
                task: None,
                child_tasks: &[],
                previous: None,
                entries: &entries,
                trigger: None,
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let evidence = outcome.checkpoint.tool_evidence;
    assert_eq!(evidence.omitted_results, 0);
    assert_eq!(evidence.results.len(), 1);
    let record = &evidence.results[0];
    assert_eq!(record.exit_code, Some(7));
    assert_eq!(record.output_log, None);
    assert_eq!(record.key_lines.len(), 3);
    assert_eq!(
        record.key_lines[..2],
        ["error: composition failed", " --> src/model.rs:42:9"]
    );
    let excerpt = &record.key_lines[2];
    assert!(excerpt.len() <= 256 && oversized_footer.starts_with(excerpt));
    assert!(excerpt.starts_with("[output log: "));
    turn.runtime.shutdown().await;
}

#[tokio::test]
async fn a_streamed_start_is_open_until_its_own_result() {
    let mut turn = Turn::start().await;
    turn.streams(0, "toolu_bash", "Bash");
    assert_eq!(turn.open("wait_for"), ["Bash"], "open before its message");
    turn.commits("toolu_bash", "Bash", json!({"command": "make"}));
    assert_eq!(turn.open("wait_for"), ["Bash"], "one call, counted once");
    turn.returns("toolu_other");
    assert_eq!(turn.open("wait_for"), ["Bash"], "another call's result");
    turn.returns("toolu_bash");
    assert!(turn.open("wait_for").is_empty());
    turn.runtime.shutdown().await;
}

#[tokio::test]
async fn a_bridge_reply_settles_no_call() {
    let mut turn = Turn::start().await;
    let input = json!({"agent": "agt_x", "content": "hi"});
    turn.commits("toolu_send", "mcp__aether__send_message", input.clone());
    turn.state
        .remember_bridge_reply("send_message".into(), input, ("sent".into(), false));
    assert_eq!(turn.open("wait_for"), ["mcp__aether__send_message"]);
    turn.returns("toolu_send");
    assert!(turn.open("wait_for").is_empty());
    turn.runtime.shutdown().await;
}

#[tokio::test]
async fn only_one_call_of_its_own_tool_is_the_request() {
    let mut turn = Turn::start().await;
    turn.streams(0, "toolu_wait", WAIT);
    assert!(turn.open("wait_for").is_empty(), "its own streamed start");
    assert_eq!(turn.open("ask_user"), [WAIT], "another tool's call");
    turn.commits("toolu_wait", WAIT, json!({"timeout_seconds": 60}));
    assert!(turn.open("wait_for").is_empty(), "its own committed call");
    turn.streams(1, "toolu_wait_2", WAIT);
    assert_eq!(turn.open("wait_for"), [WAIT], "one of two is another call");
    turn.returns("toolu_wait");
    assert!(turn.open("wait_for").is_empty());
    turn.runtime.shutdown().await;
}

#[tokio::test]
async fn a_delegate_that_does_not_wait_is_never_the_parking_request() {
    let mut turn = Turn::start().await;
    turn.commits("toolu_spawn", DELEGATE, json!({"wait": false}));
    assert_eq!(turn.open("delegate"), [DELEGATE]);
    turn.commits("toolu_wait", DELEGATE, json!({"objective": "x"}));
    assert_eq!(turn.open("delegate"), [DELEGATE], "the waiting one is own");
    turn.returns("toolu_spawn");
    assert!(turn.open("delegate").is_empty());
    turn.runtime.shutdown().await;
}

/// A stream the engine gave up mid-block never commits or settles that
/// block. Its start must not refuse every later wait of the turn.
#[tokio::test]
async fn a_start_its_message_abandoned_is_dropped_by_the_next_message() {
    let mut turn = Turn::start().await;
    turn.streams(1, "toolu_lost", "Bash");
    turn.streams(2, "toolu_later", "Read");
    assert_eq!(turn.open("wait_for"), ["Bash", "Read"]);
    turn.handle(EngineEvent::Delta(StreamEvent::BlockStart {
        index: 1,
        block: BlockStart::Text {
            text: String::new(),
        },
    }));
    assert!(turn.open("wait_for").is_empty(), "a new message began");

    turn.streams(0, "toolu_kept", "Bash");
    turn.commits("toolu_kept", "Bash", json!({}));
    turn.streams(0, "toolu_next", "Read");
    assert_eq!(
        turn.open("wait_for"),
        ["Bash", "Read"],
        "a committed call stays open whatever streams next"
    );
    turn.runtime.shutdown().await;
}

/// A block the adapter does not report can hide that a new message began.
/// The next call's own commit still shows it: blocks commit in order.
#[tokio::test]
async fn a_commit_drops_abandoned_starts_below_its_block() {
    let mut turn = Turn::start().await;
    turn.streams(0, "toolu_lost", "Bash");
    turn.streams(1, "toolu_wait", WAIT);
    assert_eq!(turn.open("wait_for"), ["Bash"]);
    turn.commits("toolu_wait", WAIT, json!({"timeout_seconds": 60}));
    assert!(turn.open("wait_for").is_empty(), "a lost start outlived it");
    turn.streams(2, "toolu_next", "Read");
    assert_eq!(turn.open("wait_for"), ["Read"], "a later block stays open");
    turn.runtime.shutdown().await;
}
