//! Context assembly: turning authoritative state into the prompt a model
//! sees on one turn, frozen as an immutable snapshot.
//!
//! The prompt is a projection of what the model needs now, built from
//! ordered layers with a budget per layer. When the recent tail would not
//! fit, the assembler drops from the oldest end and asks for compaction; it
//! never truncates silently.

pub mod budget;
pub mod compaction;
pub mod estimate;
pub mod references;
pub mod render;
pub mod transcript;

use aether_core::agent::Agent;
use aether_core::checkpoint::Checkpoint;
use aether_core::id::{InboxItemId, MemoryId, SnapshotId};
use aether_core::inbox::InboxItem;
use aether_core::memory::MemoryRecord;
use aether_core::model::{
    CapabilityProfile, Message, ModelRequest, SystemBlock, ThinkingMode, ThinkingSupport,
    ToolChoice, ToolSpec,
};
use aether_core::snapshot::{
    ContextLayer, InvocationParams, InvocationSnapshot, LayerKind, LayerPlacement,
};
use aether_core::task::Task;
use aether_core::time::Timestamp;
use aether_core::tool::ApprovalRequest;
use aether_store::TranscriptEntry;

pub use budget::ContextBudget;
pub use compaction::{
    Compacted, CompactionAttempt, CompactionError, CompactionInputs, CompactionReport, Compactor,
    fold_range,
};
pub use estimate::TokenEstimator;

/// Everything the assembler reads. All of it comes from authoritative state;
/// nothing here is remembered by the model.
#[derive(Debug, Clone)]
pub struct ContextInputs<'a> {
    pub agent: &'a Agent,
    pub task: Option<&'a Task>,
    /// The stored record of `agent.parent`; `None` when it has no parent or
    /// the record is gone.
    pub parent: Option<&'a Agent>,
    pub children: &'a [Agent],
    /// Tasks owned by children or created by this agent.
    pub child_tasks: &'a [Task],
    /// Unconsumed inbox items, ascending by seq.
    pub pending_inbox: &'a [InboxItem],
    pub pending_approvals: &'a [ApprovalRequest],
    pub checkpoint: Option<&'a Checkpoint>,
    /// Transcript entries after the checkpoint (or all, when none).
    pub transcript: &'a [TranscriptEntry],
    pub memories: &'a [MemoryRecord],
    /// `digest` notes appended since the previous turn started, oldest first.
    pub notes: &'a [aether_core::note::Note],
    /// Older such notes left out of `notes`.
    pub notes_omitted: usize,
    /// Durable interruption context awaiting a successful model response.
    pub interruption_notes: &'a str,
    pub tools: Vec<ToolSpec>,
    /// Model-family instructions from the registry, if any.
    pub model_profile: Option<&'a str>,
    /// Extra policy for the engine driving this turn, if any. Appended to the
    /// shared policy so it stays in the static, cacheable head of the system
    /// prompt rather than becoming another layer.
    pub engine_policy: Option<&'a str>,
    pub capabilities: &'a CapabilityProfile,
    pub adapter: &'a str,
    /// Where the daemon stores message images, so the user turn can name
    /// each file. `None` when this daemon keeps none.
    pub attachment_dir: Option<&'a std::path::Path>,
    pub turn: u32,
    pub now: Timestamp,
}

/// The result of assembly.
#[derive(Debug, Clone)]
pub struct Assembled {
    pub snapshot: InvocationSnapshot,
    pub request: ModelRequest,
    /// The user message this turn introduces (inbox items rendered), which
    /// the runtime persists as a transcript entry when it consumes the inbox.
    pub new_user_message: Option<Message>,
    /// The assembler generated this message from the task because no input
    /// existed. Native engines can omit its duplicate text when hoisting the
    /// role/task layer; API requests and durable transcripts still retain it.
    pub synthesized_task_message: bool,
    /// Inbox items rendered into `new_user_message`.
    pub consumed_inbox: Vec<InboxItemId>,
    pub consumed_up_to: Option<u64>,
    /// Index in `request.messages` of the task's reference-image turn, which
    /// the image budget charges first; `None` when the request has none.
    pub reference_turn: Option<usize>,
    /// Native replay fits individual records, preserving the tail before exchange trimming.
    pub native_history_before_trim: Option<Vec<Message>>,
    /// The tail exceeded its budget or the context is near the threshold.
    pub needs_compaction: bool,
    /// The size at which this model's context is compacted.
    pub threshold_tokens: u32,
    pub dropped_messages: usize,
}

/// Builds snapshots. Stateless apart from the policy text and estimator.
#[derive(Debug, Clone)]
pub struct ContextManager {
    policy: String,
    estimator: TokenEstimator,
}

impl Default for ContextManager {
    fn default() -> Self {
        Self::new()
    }
}

impl ContextManager {
    pub fn new() -> Self {
        Self {
            policy: String::new(),
            estimator: TokenEstimator,
        }
    }

    /// Replace the harness policy text (tests, experiments).
    pub fn with_policy(mut self, policy: impl Into<String>) -> Self {
        self.policy = policy.into();
        self
    }

    /// The ids of `records` that [`Self::assemble`] would render for this
    /// model and output cap: the only memories a turn could inject.
    pub fn memories_that_fit(
        &self,
        records: &[MemoryRecord],
        capabilities: &CapabilityProfile,
        max_output_tokens: Option<u32>,
    ) -> Vec<aether_core::id::MemoryId> {
        let budget = ContextBudget::for_profile(capabilities, max_output_tokens);
        let (_, ids) = memory_layer(records, &self.estimator, budget.memory_max);
        debug_assert!(ids.len() <= records.len());
        debug_assert!(ids.iter().all(|id| records.iter().any(|r| r.id == *id)));
        ids
    }

    fn policy_text(&self, engine_policy: Option<&str>) -> Option<String> {
        let parts: Vec<_> = [Some(self.policy.as_str()), engine_policy]
            .into_iter()
            .flatten()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .collect();
        (!parts.is_empty()).then(|| parts.join("\n\n"))
    }

    pub fn assemble(&self, inputs: ContextInputs<'_>) -> Assembled {
        self.assemble_with_placement(inputs, false)
    }

    /// Native sessions hoist the original assignment and status into their user turn.
    pub fn assemble_for_engine(&self, inputs: ContextInputs<'_>) -> Assembled {
        self.assemble_with_placement(inputs, true)
    }

    fn assemble_with_placement(&self, mut inputs: ContextInputs<'_>, native: bool) -> Assembled {
        let mut budget =
            ContextBudget::for_profile(inputs.capabilities, inputs.agent.config.max_output_tokens);
        inputs.tools.sort_by(|a, b| a.name.cmp(&b.name));
        let (mut layers, memory_ids) = self.prompt_layers(&inputs, &budget, native);
        let tool_tokens = self.estimator.tools(&inputs.tools);
        let fixed = layers.iter().map(|layer| layer.tokens).sum::<u32>() + tool_tokens;
        let tail = self.fit_transcript(&inputs, &mut budget, fixed, native);
        let evidence_tokens = add_checkpoint_evidence(
            &mut layers,
            inputs.checkpoint,
            budget.tail_budget(fixed).saturating_sub(tail.tokens),
            &self.estimator,
            native,
        );
        layers.push(tail.layer());
        layers.push(ContextLayer {
            kind: LayerKind::ToolSchemas,
            text: None,
            tokens: tool_tokens,
            items: inputs.tools.len() as u32,
            placement: LayerPlacement::System,
            memories: Vec::new(),
        });
        let used = fixed
            .saturating_add(tail.tokens)
            .saturating_add(evidence_tokens);
        let snapshot = InvocationSnapshot {
            id: SnapshotId::new(),
            agent_id: inputs.agent.id,
            task_id: inputs.task.map(|t| t.id),
            turn: inputs.turn,
            model: inputs.agent.model.clone(),
            adapter: Some(inputs.adapter.to_owned()),
            capabilities: Some(inputs.capabilities.clone()),
            memory_ids,
            layers,
            messages: tail.messages,
            params: self.params(&inputs, &budget),
            tools: inputs.tools,
            token_estimate: used,
            created_at: inputs.now,
            memory_retrieval: None,
        };
        let request = build_request(&snapshot);
        debug_assert_eq!(snapshot.layers.len(), LayerKind::ALL.len());
        debug_assert!(
            tail.reference_turn
                .is_none_or(|at| at < request.messages.len())
        );
        Assembled {
            snapshot,
            request,
            new_user_message: tail.new_user_message,
            synthesized_task_message: tail.synthesized_task_message,
            consumed_inbox: tail.consumed_inbox,
            consumed_up_to: tail.consumed_up_to,
            reference_turn: tail.reference_turn,
            native_history_before_trim: tail.native_history_before_trim,
            needs_compaction: tail.dropped > 0 || budget.over_threshold(used),
            threshold_tokens: budget.threshold_tokens(),
            dropped_messages: tail.dropped,
        }
    }

    fn prompt_layers(
        &self,
        inputs: &ContextInputs<'_>,
        budget: &ContextBudget,
        native: bool,
    ) -> (Vec<ContextLayer>, Vec<MemoryId>) {
        let policy = self.policy_text(inputs.engine_policy);
        let policy_items = u32::from(policy.is_some());
        let role = if native {
            render::role_task(inputs.agent, inputs.task, inputs.parent)
        } else {
            render::role_task_prefix(inputs.agent, inputs.task)
        };
        let checkpoint = if native {
            render::checkpoint_summary
        } else {
            render::checkpoint_prefix
        };
        let checkpoint = self.text_layer(
            LayerKind::Checkpoint,
            inputs.checkpoint.map(checkpoint),
            u32::from(inputs.checkpoint.is_some()),
        );
        let mut status = if native {
            render::runtime_state(inputs)
        } else {
            render::api_runtime_state(inputs)
        };
        status.push_str(inputs.interruption_notes);
        let status = self.text_layer(
            LayerKind::RuntimeState,
            Some(status),
            (inputs.children.len() + inputs.child_tasks.len()) as u32,
        );

        let mut layers = Vec::with_capacity(LayerKind::ALL.len());
        layers.extend([
            self.text_layer(LayerKind::HarnessPolicy, policy, policy_items),
            self.text_layer(
                LayerKind::ModelProfile,
                inputs
                    .model_profile
                    .filter(|p| !p.trim().is_empty())
                    .map(str::to_owned),
                u32::from(inputs.model_profile.is_some()),
            ),
            self.text_layer(LayerKind::RoleTask, Some(role), 1),
        ]);
        layers.extend(if native {
            [status, checkpoint]
        } else {
            [checkpoint, status]
        });

        // Inbox-based retrieval can change which memories fit on each turn.
        let (text, memory_ids) = memory_layer(inputs.memories, &self.estimator, budget.memory_max);
        let mut memory = self.text_layer(LayerKind::RetrievedMemory, text, memory_ids.len() as u32);
        memory.memories.clone_from(&memory_ids);
        layers.push(memory);
        debug_assert_eq!(layers.len(), LayerKind::ALL.len() - 2);
        debug_assert!(memory_ids.len() <= inputs.memories.len());
        (layers, memory_ids)
    }

    fn text_layer(&self, kind: LayerKind, text: Option<String>, items: u32) -> ContextLayer {
        ContextLayer {
            kind,
            tokens: text.as_deref().map_or(0, |text| self.estimator.text(text)),
            text,
            items,
            placement: LayerPlacement::System,
            memories: Vec::new(),
        }
    }

    fn fit_transcript(
        &self,
        inputs: &ContextInputs<'_>,
        budget: &mut ContextBudget,
        fixed_tokens: u32,
        native: bool,
    ) -> FittedTail {
        let mut messages: Vec<_> = inputs
            .transcript
            .iter()
            .map(|e| e.message.clone())
            .collect();
        let (mut new_user_message, consumed_inbox, consumed_up_to) =
            render::inbox_message(inputs.pending_inbox, inputs.attachment_dir);
        if !native && let Some(message) = &new_user_message {
            messages.push(message.clone());
        }
        let signed = inputs.capabilities.compacts_on_server()
            && transcript::retain_signed_compaction(&mut messages);
        if signed {
            budget.server_compaction = false;
        }
        let mut messages = transcript::sanitize_with_overlap(messages, native);
        if native && let Some(message) = &new_user_message {
            // History repairs belong before the new input so native replay can strip it.
            transcript::append_current_user(&mut messages, message);
        }
        let objective = inputs.task.map(|task| task.objective.as_str());
        let synthesized_task_message = new_user_message.is_none()
            && messages.is_empty()
            && objective.is_some_and(|text| !text.trim().is_empty());
        let nudged = transcript::ensure_ends_with_user(&mut messages, objective);

        let count = |messages: &[Message]| match inputs.capabilities.compacts_on_server() {
            true => self.estimator.messages_after_compaction(messages),
            false => self.estimator.messages(messages),
        };
        let (dropped, mut tokens, native_history_before_trim) = trim_transcript(
            &mut messages,
            count,
            budget.tail_budget(fixed_tokens),
            signed,
            native,
        );
        let reference_turn = references::attach_reference_images(
            &mut messages,
            inputs.task,
            inputs.capabilities.vision,
        );
        if reference_turn.is_some() {
            tokens = count(&messages);
        }
        if nudged && new_user_message.is_none() {
            new_user_message = messages.last().cloned();
        }
        debug_assert!(consumed_up_to.is_some() || consumed_inbox.is_empty());
        debug_assert!(reference_turn.is_none_or(|at| at < messages.len()));
        FittedTail {
            messages,
            new_user_message,
            synthesized_task_message,
            consumed_inbox,
            consumed_up_to,
            reference_turn,
            native_history_before_trim,
            dropped,
            tokens,
        }
    }

    fn params(&self, inputs: &ContextInputs<'_>, budget: &ContextBudget) -> InvocationParams {
        let caps = inputs.capabilities;
        let effort = if caps.effort {
            inputs.agent.config.effort
        } else {
            None
        };
        let thinking = match caps.thinking {
            ThinkingSupport::None => None,
            ThinkingSupport::Adaptive => Some(ThinkingMode::Adaptive),
            ThinkingSupport::Budget => Some(ThinkingMode::Budget {
                tokens: budget.thinking_budget(),
            }),
        };
        let mut extensions = std::collections::BTreeMap::new();
        if matches!(thinking, Some(ThinkingMode::Adaptive)) {
            // Ask for readable thinking so the TUI's thinking window has text;
            // providers that do not know the key ignore it.
            extensions.insert(
                "anthropic.thinking_display".to_owned(),
                serde_json::Value::String("summarized".to_owned()),
            );
        }
        // The adapter knows only the model's threshold; an agent's own rides here.
        if let Some(tokens) = budget.compaction_tokens.filter(|_| {
            caps.compacts_on_server() && inputs.agent.config.compaction_tokens.is_some()
        }) {
            extensions.insert(
                aether_core::model::SERVER_COMPACTION_TOKENS_KEY.to_owned(),
                serde_json::Value::from(tokens),
            );
        }
        InvocationParams {
            effort,
            thinking,
            max_output_tokens: Some(budget.reserve_output),
            temperature: None,
            extensions,
            ..Default::default()
        }
    }
}

fn add_checkpoint_evidence(
    layers: &mut [ContextLayer],
    checkpoint: Option<&Checkpoint>,
    tokens: u32,
    estimator: &TokenEstimator,
    native: bool,
) -> u32 {
    let Some(checkpoint) = checkpoint else {
        return 0;
    };
    // The excerpt budget can change every turn, so keep it outside the API cache prefix.
    let kind = if native {
        LayerKind::Checkpoint
    } else {
        LayerKind::RuntimeState
    };
    let layer = layers.iter_mut().find(|layer| layer.kind == kind);
    debug_assert!(layer.as_ref().is_some_and(|l| l.text.is_some()));
    let Some(layer) = layer else {
        return 0;
    };
    let Some(text) = &mut layer.text else {
        return 0;
    };
    text.push_str(&render::checkpoint_evidence(
        &checkpoint.tool_evidence,
        tokens,
    ));
    let old_tokens = layer.tokens;
    layer.tokens = estimator.text(text);
    debug_assert!(layer.tokens >= old_tokens && layer.tokens - old_tokens <= tokens);
    layer.tokens - old_tokens
}

struct FittedTail {
    messages: Vec<Message>,
    new_user_message: Option<Message>,
    synthesized_task_message: bool,
    consumed_inbox: Vec<InboxItemId>,
    consumed_up_to: Option<u64>,
    reference_turn: Option<usize>,
    native_history_before_trim: Option<Vec<Message>>,
    dropped: usize,
    tokens: u32,
}

impl FittedTail {
    fn layer(&self) -> ContextLayer {
        ContextLayer {
            kind: LayerKind::RecentTail,
            text: None,
            tokens: self.tokens,
            items: self.messages.len() as u32,
            placement: LayerPlacement::UserTurn,
            memories: Vec::new(),
        }
    }
}

fn trim_transcript(
    messages: &mut Vec<Message>,
    count: impl Fn(&[Message]) -> u32,
    budget: u32,
    signed: bool,
    native: bool,
) -> (usize, u32, Option<Vec<Message>>) {
    let mut dropped = 0;
    let mut tokens = count(messages);
    let before_trim =
        (native && !signed && tokens > budget && messages.len() > 1).then(|| messages.clone());
    while tokens > budget && messages.len() > 1 && !signed {
        // Drop whole exchanges so the tail still starts at a user turn.
        let before = messages.len();
        dropped += transcript::drop_oldest_exchange(messages);
        debug_assert!(messages.len() < before);
        let before_sanitize = messages.len();
        *messages = transcript::sanitize_with_overlap(std::mem::take(messages), native);
        debug_assert!(messages.len() <= before_sanitize);
        tokens = count(messages);
    }
    debug_assert!(before_trim.is_none() || dropped > 0);
    (dropped, tokens, before_trim)
}

/// Build the model request from a snapshot. Stable layers come first and
/// carry the cache breakpoint; per-turn layers follow.
pub fn build_request(snapshot: &InvocationSnapshot) -> ModelRequest {
    let mut stable_blocks = 0;
    let mut in_prefix = true;
    let mut system = Vec::new();
    for layer in &snapshot.layers {
        let Some(text) = layer.text.as_ref().filter(|text| !text.is_empty()) else {
            continue;
        };
        in_prefix &= matches!(
            layer.kind,
            LayerKind::HarnessPolicy
                | LayerKind::ModelProfile
                | LayerKind::RoleTask
                | LayerKind::Checkpoint
        );
        stable_blocks += usize::from(in_prefix);
        system.push(SystemBlock {
            text: text.clone(),
            cache: false,
        });
    }
    debug_assert!(stable_blocks <= system.len());
    if stable_blocks > 0 {
        system[stable_blocks - 1].cache = true;
    }
    debug_assert_eq!(
        system.iter().filter(|block| block.cache).count(),
        usize::from(stable_blocks > 0)
    );
    let mut request = ModelRequest::new(snapshot.model.clone(), snapshot.messages.clone());
    request.system = system;
    request.tools = snapshot.tools.clone();
    request.tool_choice = ToolChoice::Auto;
    request.max_output_tokens = snapshot.params.max_output_tokens;
    request.effort = snapshot.params.effort;
    request.thinking = snapshot.params.thinking;
    request.temperature = snapshot.params.temperature;
    request.extensions = snapshot.params.extensions.clone();
    request
}

/// The memory layer's text and the ids it renders, in render order: own
/// memories first, then repository notes, as the text lists them. Public so
/// the memory benchmark measures the layer a model is actually sent.
pub fn memory_layer(
    records: &[MemoryRecord],
    estimator: &TokenEstimator,
    maximum: u32,
) -> (Option<String>, Vec<aether_core::id::MemoryId>) {
    let (mut own, mut from_files) = (Vec::new(), Vec::new());
    let (mut own_ids, mut file_ids) = (Vec::new(), Vec::new());
    let mut text = None;
    for record in records.iter().filter(|record| record.is_current()) {
        let line = render::memory_line(record);
        let from_file = record.provenance.source.is_some();
        if from_file {
            from_files.push(line);
        } else {
            own.push(line);
        }
        let candidate = render::memory_layer(&own, &from_files);
        if estimator.text(&candidate) > maximum {
            break;
        }
        if from_file {
            file_ids.push(record.id);
        } else {
            own_ids.push(record.id);
        }
        text = Some(candidate);
    }
    debug_assert!(
        text.as_ref()
            .is_none_or(|text| estimator.text(text) <= maximum)
    );
    own_ids.append(&mut file_ids);
    debug_assert_eq!(text.is_some(), !own_ids.is_empty());
    (text, own_ids)
}

#[cfg(test)]
mod tests;
