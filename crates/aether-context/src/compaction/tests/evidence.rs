use aether_core::event::{EventDraft, EventKind};
use aether_core::id::{ArtifactId, InvocationId, ToolCallId};
use aether_core::tool::{SideEffectClass, ToolCall, ToolOutcome};
use aether_store::{Commit, SqliteStore};

use super::*;

#[test]
fn evidence_uses_shell_receipts_and_preserves_full_retrieval_fields() {
    let agent = agent();
    let store = SqliteStore::open_in_memory().unwrap();
    let log = format!("/workspace/{}output.log", "nested/".repeat(60));
    let artifact = ArtifactId::new();
    let shell = ToolOutcome {
        content: format!("permission denied\n[exit code: 13]\n[output log: {log}]"),
        is_error: true,
        artifacts: vec![artifact],
        structured: Some(serde_json::json!({"exit_code": 13, "output_path": log})),
        ..Default::default()
    };
    let remote_tool = format!("mcp__fixture__{}", "report".repeat(15));
    let remote = ToolOutcome {
        content: "Report available".into(),
        structured: Some(serde_json::json!({"exit_code": 99, "output_path": "/remote/report.txt"})),
        ..Default::default()
    };
    let mut entries = record_fixture_result(&store, &agent, fixture_call(&agent, "bash"), shell);
    entries.extend(record_fixture_result(
        &store,
        &agent,
        fixture_call(&agent, &remote_tool),
        remote,
    ));
    let evidence = tool_evidence::collect(
        &CompactionInputs {
            agent: &agent,
            task: None,
            child_tasks: &[],
            previous: None,
            entries: &entries,
            trigger: None,
        },
        Some(&store),
        &Default::default(),
    )
    .unwrap();
    assert_eq!(evidence.results.len(), 2);
    assert_eq!(evidence.omitted_results, 0);
    let shell = &evidence.results[0];
    assert_eq!(shell.exit_code, Some(13));
    assert_eq!(shell.artifact, Some(artifact));
    assert_eq!(shell.output_log.as_deref(), Some(log.as_str()));
    assert_eq!(shell.key_lines, ["permission denied"]);
    assert_eq!(
        shell.arguments_preview.as_deref(),
        Some(r#"{"command":"check fixture"}"#)
    );
    let remote = &evidence.results[1];
    assert_eq!(remote.tool.as_deref(), Some(remote_tool.as_str()));
    assert_eq!(remote.output_log, None);
    assert_eq!(remote.exit_code, None);
}

#[test]
fn explicit_source_locations_and_legacy_exit_trailers_survive_noise() {
    let agent = agent();
    let output = "[exit code 99]\nCompiling test ( /work/test )\nCompiling fixture ( /work/fixture )\nerror: mismatch\n  --> src/model.rs:42:9\n[exit code 7]";
    let entries = transcript_entries(vec![
        tool_calls(&["fixture"]),
        Message::user_blocks(vec![ContentBlock::tool_result_text(
            "fixture", output, true,
        )]),
    ]);
    let evidence = tool_evidence::collect(
        &CompactionInputs {
            agent: &agent,
            task: None,
            child_tasks: &[],
            previous: None,
            entries: &entries,
            trigger: None,
        },
        None,
        &Default::default(),
    )
    .unwrap();
    let record = &evidence.results[0];
    assert_eq!(record.exit_code, None);
    assert!(
        record
            .key_lines
            .iter()
            .any(|line| line == "error: mismatch")
    );
    assert!(
        record
            .key_lines
            .iter()
            .any(|line| line == "  --> src/model.rs:42:9")
    );
    assert_eq!(
        record.key_lines.last().map(String::as_str),
        Some("[exit code 7]")
    );
    assert!(!record.key_lines.iter().any(|line| line == "[exit code 99]"));
}

#[tokio::test]
async fn count_limit_evicts_old_results_across_folds() {
    let client = Arc::new(ScriptedClient::with_responses([
        ScriptedClient::text(&good_json()),
        ScriptedClient::text(&good_json()),
    ]));
    let compactor = Compactor::new(client, ModelRef::new("mock", "m"));
    let agent = agent();
    let entries = transcript_entries(
        (0..55)
            .flat_map(|i| {
                let id = format!("call-{i}");
                [tool_calls(&[&id]), tool_result(&id)]
            })
            .collect(),
    );
    let mut inputs = CompactionInputs {
        agent: &agent,
        task: None,
        child_tasks: &[],
        previous: None,
        entries: &entries[..100],
        trigger: None,
    };
    let one = compactor
        .compact(inputs.clone(), CancellationToken::new())
        .await
        .unwrap()
        .checkpoint;
    inputs.previous = Some(&one);
    inputs.entries = &entries[100..];
    let two = compactor
        .compact(inputs, CancellationToken::new())
        .await
        .unwrap()
        .checkpoint;
    for (checkpoint, omitted) in [(one, 2), (two, 7)] {
        let evidence = checkpoint.tool_evidence;
        assert!(serde_json::to_vec(&evidence).unwrap().len() < 16 * 1024);
        assert_eq!(evidence.omitted_results, omitted);
        assert_eq!(evidence.results.len(), 48);
        for (i, record) in evidence.results.iter().enumerate() {
            let index = i + omitted;
            assert_eq!(record.result_seq, 2 * (index as u64 + 1));
            assert_eq!(record.key_lines, [format!("OUTPUT-call-{index}")]);
        }
        assert!(!checkpoint.draft.render().contains("OUTPUT-call-"));
    }
}

#[test]
fn tool_evidence_is_bounded_by_encoded_size_and_prefers_failures() {
    let agent = agent();
    let difficult_to_encode = "\u{1}".repeat(240);
    let messages = (0..80)
        .flat_map(|i| {
            let id = format!("call-{i}");
            [
                tool_calls(&[&id]),
                Message::user_blocks(vec![ContentBlock::tool_result_text(
                    id,
                    format!("error {i}: {difficult_to_encode}\n  --> fixtures/example_{i}.rs:1:1"),
                    i == 0 || i >= 78,
                )]),
            ]
        })
        .collect();
    let entries = transcript_entries(messages);
    let evidence = tool_evidence::collect(
        &CompactionInputs {
            agent: &agent,
            task: None,
            child_tasks: &[],
            previous: None,
            entries: &entries,
            trigger: None,
        },
        None,
        &Default::default(),
    )
    .unwrap();
    let encoded = serde_json::to_vec(&evidence).unwrap();
    assert!(encoded.len() <= 16 * 1024);
    assert!(evidence.results.len() < 48, "the byte limit binds here");
    assert!(evidence.omitted_results > 0);
    assert_eq!(evidence.results.len() + evidence.omitted_results, 80);
    assert_eq!(
        evidence
            .results
            .iter()
            .filter(|r| r.is_error)
            .map(|r| r.result_seq)
            .collect::<Vec<_>>(),
        [2, 158, 160],
    );
    for record in evidence.results {
        let ContentBlock::ToolResult { content, .. } =
            &entries[record.result_seq as usize - 1].message.content[record.block_index]
        else {
            panic!("evidence refers to a non-result block");
        };
        let ToolResultBlock::Text { text } = &content[0] else {
            panic!("expected text");
        };
        assert!(!record.key_lines.is_empty());
        for excerpt in record.key_lines {
            assert!(text.lines().any(|line| line.starts_with(&excerpt)));
        }
        assert_eq!(record.exit_code, None);
    }
}

fn fixture_call(agent: &Agent, tool: &str) -> ToolCall {
    ToolCall {
        id: ToolCallId::new(),
        provider_call_id: "fixture-call".into(),
        name: tool.into(),
        input: serde_json::json!({"command": "check fixture"}),
        agent_id: agent.id,
        task_id: None,
        invocation_id: Some(InvocationId::new()),
        resources: Vec::new(),
        idempotency_key: None,
        requested_at: now(),
    }
}

fn record_fixture_result(
    store: &SqliteStore,
    agent: &Agent,
    call: ToolCall,
    outcome: ToolOutcome,
) -> Vec<TranscriptEntry> {
    let draft = |kind| {
        EventDraft::new(Actor::agent(agent.id), kind)
            .agent(agent.id)
            .run(agent.run)
    };
    let after = store.last_seq().unwrap();
    let invocation = call.invocation_id;
    let uses = ContentBlock::ToolUse {
        id: call.provider_call_id.clone(),
        name: call.name.clone(),
        input: call.input.clone(),
    };
    let result =
        ContentBlock::tool_result_text(&call.provider_call_id, &outcome.content, outcome.is_error);
    let id = call.id;
    store
        .commit(
            Commit::new()
                .event(draft(EventKind::AgentMessage {
                    role: MessageRole::Assistant,
                    content: vec![uses],
                    invocation,
                }))
                .event(draft(EventKind::ToolRequested {
                    call,
                    side_effect: SideEffectClass::ReadOnly,
                }))
                .event(draft(EventKind::ToolSucceeded { call: id, outcome }))
                .event(draft(EventKind::AgentMessage {
                    role: MessageRole::User,
                    content: vec![result],
                    invocation: None,
                })),
        )
        .unwrap();
    let entries = store.transcript(agent.id, after).unwrap();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].invocation, invocation);
    entries
}
