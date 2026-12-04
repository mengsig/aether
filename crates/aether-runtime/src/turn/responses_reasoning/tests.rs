use std::time::Duration;

use aether_core::agent::AgentConfig;
use aether_core::checkpoint::{Checkpoint, CheckpointDraft, CheckpointProvenance};
use aether_core::id::CheckpointId;
use aether_core::model::{ModelError, ModelRequest, ResponsesOutputBlock};
use aether_model::client::{ModelClient, ModelStream};
use aether_model::testing::{ScriptedClient, ScriptedResponse};
use aether_store::{SqliteStore, Store};
use aether_tools::ToolRegistry;
use serde_json::{Value, json};

use super::*;
use crate::{AgentUpdate, RuntimeConfig};

struct ResponsesFixture(ScriptedClient);

#[async_trait::async_trait]
impl ModelClient for ResponsesFixture {
    fn adapter(&self) -> &str {
        ADAPTER
    }

    async fn stream(
        &self,
        req: ModelRequest,
        cancel: CancellationToken,
    ) -> std::result::Result<ModelStream, ModelError> {
        self.0.stream(req, cancel).await
    }
}

struct Fixture {
    runtime: Arc<Runtime>,
    client: Arc<ResponsesFixture>,
    agent: AgentId,
    dir: tempfile::TempDir,
}

impl Fixture {
    async fn new(responses: impl IntoIterator<Item = ScriptedResponse>) -> Self {
        Self::create(
            tempfile::tempdir().unwrap(),
            ModelRef::new("openai-responses", "gpt-6-luna"),
            responses,
        )
        .await
    }

    async fn boot(
        dir: &std::path::Path,
        store: Arc<dyn Store>,
        model: ModelRef,
        responses: impl IntoIterator<Item = ScriptedResponse>,
    ) -> (Arc<Runtime>, Arc<ResponsesFixture>) {
        let client = Arc::new(ResponsesFixture(ScriptedClient::with_responses(responses)));
        let runtime = Runtime::start_with_engines(
            RuntimeConfig {
                default_model: Some(model),
                workspace_root: Some(dir.to_path_buf()),
                ..Default::default()
            },
            store,
            Arc::new(aether_model::Models::load(Some(dir.to_path_buf())).unwrap()),
            Arc::new(ToolRegistry::with_builtins()),
            Some(client.clone()),
            Default::default(),
        )
        .await
        .unwrap();
        (runtime, client)
    }

    async fn create(
        dir: tempfile::TempDir,
        model: ModelRef,
        responses: impl IntoIterator<Item = ScriptedResponse>,
    ) -> Self {
        let store = Arc::new(SqliteStore::open_in_memory().unwrap());
        let (runtime, client) = Self::boot(dir.path(), store, model, responses).await;
        let (agent, _) = runtime
            .create_agent(
                CreateAgentSpec {
                    role: "assistant".into(),
                    start: true,
                    config: Some(AgentConfig {
                        long_lived: true,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                Actor::user(),
            )
            .unwrap();
        Self {
            runtime,
            client,
            agent: agent.id,
            dir,
        }
    }

    async fn say(&self, text: &str) -> ModelRequest {
        let expected = self.client.0.requests().len() + 1;
        self.runtime
            .send_message(self.agent, vec![ContentBlock::text(text)], Actor::user())
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let agent = self.runtime.store().agent(self.agent).unwrap().unwrap();
                if self.client.0.requests().len() >= expected
                    && agent.status.kind() == AgentStatusKind::Waiting
                {
                    break;
                }
                assert!(!agent.status.is_terminal(), "{:?}", agent.status);
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the fixture should reply and return to waiting");
        let requests = self.client.0.requests();
        assert_eq!(requests.len(), expected);
        requests.into_iter().last().unwrap()
    }

    fn change_model(&self, model: ModelRef) {
        let agent = self
            .runtime
            .update_agent(
                self.agent,
                AgentUpdate {
                    model: Some(model.clone()),
                    ..Default::default()
                },
                Actor::user(),
            )
            .unwrap();
        assert_eq!(agent.model, model);
    }
}

fn write_alias(dir: &std::path::Path, canonical: &str) {
    std::fs::write(
        dir.join("providers.toml"),
        format!(
            r#"
[[providers.openai-responses.add_models]]
id = "{canonical}"
aliases = ["fixture-fast"]
capabilities_from = "gpt-6-luna"
"#
        ),
    )
    .unwrap();
}

#[tokio::test]
async fn returning_to_an_alias_target_does_not_resurrect_its_reasoning() {
    assert_no_replay_after_alias_switch(false).await;
}

#[tokio::test]
async fn returning_to_an_alias_target_drops_reasoning_after_a_legacy_snapshot() {
    assert_no_replay_after_alias_switch(true).await;
}

async fn assert_no_replay_after_alias_switch(legacy_snapshot: bool) {
    let dir = tempfile::tempdir().unwrap();
    let alias = ModelRef::new("openai-responses", "fixture-fast");
    write_alias(dir.path(), "fixture-a");
    let (one, _) = reply("First answer", "one");
    let mut fixture = Fixture::create(dir, alias.clone(), [one]).await;
    let first = fixture.say("First question").await;
    assert_eq!(first.model.model, "fixture-a");
    assert!(replay(&first).is_empty());

    for (canonical, text) in [("fixture-b", "Second"), ("fixture-a", "Third")] {
        fixture.runtime.shutdown().await;
        write_alias(fixture.dir.path(), canonical);
        let (runtime, client) = Fixture::boot(
            fixture.dir.path(),
            fixture.runtime.store().clone(),
            alias.clone(),
            [ScriptedClient::text(&format!("{text} answer"))],
        )
        .await;
        fixture.runtime = runtime;
        fixture.client = client;
        let next = fixture.say(&format!("{text} question")).await;
        let agent = fixture
            .runtime
            .store()
            .agent(fixture.agent)
            .unwrap()
            .unwrap();
        assert_eq!(agent.model, alias);
        assert_eq!(next.model.model, canonical);
        assert!(next.messages.iter().any(|m| m.text() == "First answer"));
        assert!(replay(&next).is_empty());
        if legacy_snapshot && canonical == "fixture-b" {
            rewrite_as_legacy_snapshot(&fixture);
        }
    }
    fixture.runtime.shutdown().await;
}

fn rewrite_as_legacy_snapshot(fixture: &Fixture) {
    let store = fixture.runtime.store();
    let invocations = store.invocations_for_agent(fixture.agent).unwrap();
    assert_eq!(invocations.len(), 2);
    assert_eq!(invocations[1].model.model, "fixture-fast");
    let snapshot = store.snapshot(invocations[1].snapshot_id).unwrap().unwrap();
    fixture
        .runtime
        .apply(Commit::new().mutate(Mutation::PutSnapshot(snapshot)))
        .unwrap();
}

fn reply(visible: &str, id: &str) -> (ScriptedResponse, Value) {
    let item = json!({
        "type": "reasoning",
        "id": format!("rs_private_{id}"),
        "encrypted_content": format!("opaque_fixture_{id}"),
        "summary": [],
    });
    let mut events = ScriptedClient::text(visible).unwrap();
    let end = events
        .iter()
        .position(|event| matches!(event, StreamEvent::Stop { .. }))
        .unwrap();
    events.insert(
        end,
        StreamEvent::ResponsesOutputOrder {
            blocks: vec![
                ResponsesOutputBlock::Reasoning(ResponsesReasoningItem::new(item.clone()).unwrap()),
                ResponsesOutputBlock::Streamed(0),
            ],
        },
    );
    (Ok(events), item)
}

fn replay(req: &ModelRequest) -> Vec<&Value> {
    req.messages
        .iter()
        .flat_map(|m| m.content.iter())
        .filter_map(|block| match block {
            ContentBlock::ResponsesReasoning(item) => Some(item.wire_item()),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn reasoning_follows_the_retained_transcript_and_stays_out_of_events() {
    let (one, first) = reply("First answer", "one");
    let (two, second) = reply("Second answer", "two");
    let fixture = Fixture::new([one, two, ScriptedClient::text("Third answer")]).await;
    assert!(replay(&fixture.say("First question").await).is_empty());
    assert_eq!(replay(&fixture.say("Second question").await), vec![&first]);
    let store = fixture.runtime.store();
    let first_turn = store
        .transcript(fixture.agent, 0)
        .unwrap()
        .into_iter()
        .find(|e| e.message.text() == "First answer")
        .unwrap();
    fixture
        .runtime
        .apply(Commit::new().mutate(Mutation::PutCheckpoint(Checkpoint {
            id: CheckpointId::new(),
            agent_id: fixture.agent,
            version: 1,
            draft: CheckpointDraft {
                objective: "Answer questions.".into(),
                state: "Already answered the first question.".into(),
                ..Default::default()
            },
            tool_evidence: Default::default(),
            provenance: CheckpointProvenance {
                from_seq: 1,
                to_seq: first_turn.seq,
                source_snapshot: None,
                compactor_model: None,
                previous: None,
                trigger: None,
            },
            created_at: now(),
        })))
        .unwrap();
    assert_eq!(replay(&fixture.say("Third question").await), vec![&second]);

    let events = store
        .events(0, 1_000, &EventFilter::own_events(fixture.agent))
        .unwrap();
    let invocations = store.invocations_for_agent(fixture.agent).unwrap();
    assert_eq!(invocations.len(), 3);
    let snapshots: Vec<_> = invocations
        .iter()
        .map(|invocation| store.snapshot(invocation.snapshot_id).unwrap().unwrap())
        .collect();
    let exported = serde_json::to_string(&(&events, &invocations, &snapshots)).unwrap();
    assert!(!exported.contains("rs_private_"));
    assert!(!exported.contains("opaque_fixture_"));
    assert!(exported.contains("Third answer"));
    fixture.runtime.shutdown().await;
}

#[tokio::test]
async fn a_model_or_provider_switch_discards_old_reasoning_even_after_switching_back() {
    let original = ModelRef::new("openai-responses", "gpt-6-luna");
    for other in [
        ModelRef::new("openai-responses", "gpt-6.2-sol"),
        ModelRef::new("openai", "gpt-6-luna"),
    ] {
        let (one, _) = reply("First answer", "one");
        let (two, _) = reply("Second answer", "two");
        let fixture = Fixture::new([one, two, ScriptedClient::text("Third answer")]).await;
        assert!(replay(&fixture.say("First question").await).is_empty());
        fixture.change_model(other);
        let changed = fixture.say("Second question").await;
        assert!(changed.messages.iter().any(|m| m.text() == "First answer"));
        assert!(replay(&changed).is_empty());
        fixture.change_model(original.clone());
        let back = fixture.say("Third question").await;
        assert!(back.messages.iter().any(|m| m.text() == "First answer"));
        assert!(replay(&back).is_empty());
        fixture.runtime.shutdown().await;
    }
}
