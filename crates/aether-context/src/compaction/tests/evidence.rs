use aether_core::event::{EventDraft, EventKind};
use aether_core::id::{ArtifactId, InvocationId, ToolCallId};
use aether_core::tool::{SideEffectClass, ToolCall, ToolOutcome};
use aether_store::{Commit, SqliteStore};

use super::*;

#[test]
fn evidence_uses_recorded_exit_and_retrieval_fields() {
    let agent = agent();
    let store = SqliteStore::open_in_memory().unwrap();
    let invocation = InvocationId::new();
    let artifact = ArtifactId::new();
    let call = ToolCall {
        id: ToolCallId::new(),
        provider_call_id: "fixture-call".into(),
        name: "bash".into(),
        input: serde_json::json!({"command": "check fixture"}),
        agent_id: agent.id,
        task_id: None,
        invocation_id: Some(invocation),
        resources: Vec::new(),
        idempotency_key: None,
        requested_at: now(),
    };
    let outcome = ToolOutcome {
        content: "[exit code: 99]\nerror: fixture check failed".into(),
        is_error: true,
        artifacts: vec![artifact],
        structured: Some(
            serde_json::json!({"exit_code": 7, "output_path": "/workspace/output.log"}),
        ),
        ..Default::default()
    };
    let entries = record_fixture_result(&store, &agent, call, outcome);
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
    let record = &evidence.results[0];
    assert_eq!(record.exit_code, Some(7));
    assert_eq!(record.artifact, Some(artifact));
    assert_eq!(record.output_log.as_deref(), Some("/workspace/output.log"));
    assert_eq!(
        record.key_lines,
        ["[exit code: 99]", "error: fixture check failed"]
    );
    assert_eq!(
        record.arguments_preview.as_deref(),
        Some(r#"{"command":"check fixture"}"#)
    );
}

#[tokio::test]
async fn evidence_survives_a_later_fold_without_model_input() {
    let client = Arc::new(ScriptedClient::with_responses([
        ScriptedClient::text(&good_json()),
        ScriptedClient::text(&good_json()),
    ]));
    let compactor = Compactor::new(client, ModelRef::new("mock", "m"));
    let agent = agent();
    let entries = transcript_entries(vec![tool_calls(&["first"]), tool_result("first")]);
    let inputs = CompactionInputs {
        agent: &agent,
        task: None,
        child_tasks: &[],
        previous: None,
        entries: &entries[..],
        trigger: None,
    };
    let one = compactor
        .compact(inputs, CancellationToken::new())
        .await
        .unwrap();
    let later = [entry(3, MessageRole::User, "continue")];
    let two = compactor
        .compact(
            CompactionInputs {
                agent: &agent,
                task: None,
                child_tasks: &[],
                previous: Some(&one.checkpoint),
                entries: &later,
                trigger: None,
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(
        one.checkpoint.tool_evidence.results[0].key_lines,
        ["OUTPUT-first"]
    );
    assert_eq!(two.checkpoint.tool_evidence, one.checkpoint.tool_evidence);
    assert!(!two.checkpoint.draft.render().contains("OUTPUT-first"));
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
    let entries = store.transcript(agent.id, 0).unwrap();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].invocation, invocation);
    entries
}
