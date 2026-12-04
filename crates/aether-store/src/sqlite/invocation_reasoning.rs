use aether_core::{
    id::{AgentId, InvocationId},
    model::ModelRef,
    snapshot::Invocation,
};
use rusqlite::{Transaction, params};
use serde::Serialize;

use super::{SqliteStore, write_tally::WriteTally};
use crate::{InvocationReasoning, Result};

#[derive(Serialize)]
struct StoredInvocation<'a> {
    #[serde(flatten)]
    invocation: &'a Invocation,
    #[serde(skip_serializing_if = "Option::is_none")]
    responses_reasoning: Option<&'a InvocationReasoning>,
}

pub(super) fn put(
    tx: &Transaction<'_>,
    invocation: &Invocation,
    reasoning: Option<&InvocationReasoning>,
    tally: &mut WriteTally,
) -> Result<()> {
    if let Some(saved) = reasoning {
        debug_assert!(saved.snapshot_seq > 0 && !saved.items.is_empty());
        debug_assert!(
            saved
                .items
                .iter()
                .all(|(at, _)| *at <= invocation.content.len())
        );
    }
    let body = tally.json(
        "invocations",
        &StoredInvocation {
            invocation,
            responses_reasoning: reasoning,
        },
    )?;
    tx.execute(
        "INSERT OR REPLACE INTO invocations(id, snapshot_id, agent_id, turn, started_at, body)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            invocation.id.to_string(),
            invocation.snapshot_id.to_string(),
            invocation.agent_id.to_string(),
            i64::from(invocation.turn),
            invocation.started_at.to_rfc3339(),
            body,
        ],
    )?;
    Ok(())
}

pub(super) fn read(
    store: &SqliteStore,
    agent: AgentId,
    link: &ModelRef,
    invocations: &[InvocationId],
) -> Result<Vec<(InvocationId, InvocationReasoning)>> {
    if invocations.is_empty() {
        return Ok(Vec::new());
    }
    // Snapshot sequence also excludes a turn that finished after a model switch.
    let sql = "
        WITH reasoning AS MATERIALIZED (
            SELECT i.id, json_extract(i.body, '$.responses_reasoning') AS body
            FROM json_each(?1) AS wanted JOIN invocations AS i ON i.id = wanted.value
            WHERE i.agent_id = ?2 AND json_type(i.body, '$.responses_reasoning') = 'object'
        ), switch AS (
            SELECT MAX(seq) AS seq FROM events
            WHERE agent_id = ?2 AND type IN ('snapshot.created', 'agent.config_updated')
              AND seq > (SELECT MIN(json_extract(body, '$.snapshot_seq')) FROM reasoning)
              AND (json_extract(body, '$.kind.model.provider') <> ?3
                OR json_extract(body, '$.kind.model.model') <> ?4)
        )
        SELECT json_array(id, json(body)) FROM reasoning
        WHERE json_extract(body, '$.snapshot_seq') > COALESCE((SELECT seq FROM switch), 0)";
    let found: Vec<(InvocationId, InvocationReasoning)> = SqliteStore::read_many(
        &*store.read_conn()?,
        sql,
        &[
            &serde_json::to_string(invocations)?,
            &agent.to_string(),
            &link.provider,
            &link.model,
        ],
    )?;
    debug_assert!(found.len() <= invocations.len());
    debug_assert!(found.iter().all(|(_, saved)| saved.snapshot_seq > 0));
    Ok(found)
}
