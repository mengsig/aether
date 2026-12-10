use aether_core::model::{ContentBlock, ModelRef, ResponsesReasoningItem};
use aether_core::snapshot::InvocationSnapshot;
use aether_model::adapters::openai_responses::{ADAPTER, CODEX_ADAPTER};

use super::*;

fn enabled(adapter: &str) -> bool {
    matches!(adapter, ADAPTER | CODEX_ADAPTER)
}

pub(super) fn record_snapshot(snapshot: InvocationSnapshot, model: &ModelRef) -> Mutation {
    if snapshot.adapter.as_deref().is_some_and(enabled) {
        debug_assert_eq!(snapshot.model.provider, model.provider);
        debug_assert!(!model.model.is_empty());
        Mutation::PutResponsesSnapshot {
            snapshot,
            resolved_model: model.model.clone(),
        }
    } else {
        Mutation::PutSnapshot(snapshot)
    }
}

pub(super) fn restore(
    runtime: &Runtime,
    agent: AgentId,
    link: &ModelRef,
    model: &ModelRef,
    adapter: &str,
    transcript: &mut [TranscriptEntry],
) -> Result<bool> {
    if !enabled(adapter) {
        return Ok(false);
    }
    let invocations: Vec<_> = transcript
        .iter()
        .filter_map(|entry| entry.invocation)
        .collect();
    let mut saved: BTreeMap<_, _> = runtime
        .store
        .invocation_reasoning(agent, link, &model.model, adapter, &invocations)?
        .into_iter()
        .filter(|(_, state)| state.model == *model && state.adapter == adapter)
        .collect();
    let replaying = !saved.is_empty();
    for entry in transcript {
        if let Some(id) = entry.invocation
            && let Some(state) = saved.remove(&id)
        {
            debug_assert_eq!(entry.message.role, MessageRole::Assistant);
            debug_assert!(state.snapshot_seq < entry.seq);
            insert_items(&mut entry.message.content, state.items)?;
        }
    }
    debug_assert!(saved.is_empty());
    Ok(replaying)
}

fn insert_items(
    content: &mut Vec<ContentBlock>,
    items: Vec<(usize, ResponsesReasoningItem)>,
) -> Result<()> {
    let mut blocks = std::mem::take(content).into_iter();
    content.reserve(blocks.len() + items.len());
    let mut copied = 0;
    for (at, item) in items {
        let count = at
            .checked_sub(copied)
            .filter(|count| *count <= blocks.len())
            .ok_or_else(|| {
                StoreError::Corrupt("invalid position for stored Responses reasoning".into())
            })?;
        content.extend(blocks.by_ref().take(count));
        content.push(ContentBlock::ResponsesReasoning(item));
        copied = at;
    }
    content.extend(blocks);
    Ok(())
}

pub(super) fn take_items(content: &mut Vec<ContentBlock>) -> Vec<(usize, ResponsesReasoningItem)> {
    let mut items = Vec::new();
    let mut position = 0;
    content.retain(|block| {
        if let ContentBlock::ResponsesReasoning(item) = block {
            items.push((position, item.clone()));
            return false;
        }
        position += 1;
        true
    });
    debug_assert_eq!(position, content.len());
    debug_assert!(items.last().is_none_or(|(at, _)| *at <= position));
    items
}

pub(super) fn clean_snapshot(snapshot: &mut InvocationSnapshot) {
    for message in &mut snapshot.messages {
        message
            .content
            .retain(|block| !matches!(block, ContentBlock::ResponsesReasoning(_)));
    }
}

#[cfg(test)]
mod tests;
