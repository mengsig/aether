use std::time::Duration;

use aether_core::agent::AgentConfig;
use aether_core::checkpoint::{Checkpoint, CheckpointDraft, CheckpointProvenance};
use aether_core::id::CheckpointId;
use aether_core::model::{ModelError, ModelRequest, ResponsesOutputBlock};
use aether_model::client::{ModelClient, ModelStream};
use aether_model::testing::{ScriptedClient, ScriptedResponse};
use aether_store::SqliteStore;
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
    _dir: tempfile::TempDir,
}

impl Fixture {
    async fn new(responses: impl IntoIterator<Item = ScriptedResponse>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let client = Arc::new(ResponsesFixture(ScriptedClient::with_responses(responses)));
        let runtime = Runtime::start_with_engines(
            RuntimeConfig {
                default_model: Some(ModelRef::new("openai-responses", "gpt-6-luna")),
                workspace_root: Some(dir.path().to_path_buf()),
                ..Default::default()
            },
            Arc::new(SqliteStore::open_in_memory().unwrap()),
            Arc::new(aether_model::Models::load(Some(dir.path().to_path_buf())).unwrap()),
            Arc::new(ToolRegistry::with_builtins()),
            Some(client.clone()),
            Default::default(),
        )
        .await
        .unwrap();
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
            _dir: dir,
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
