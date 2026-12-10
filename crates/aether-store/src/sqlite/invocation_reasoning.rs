use aether_core::{
    id::{AgentId, InvocationId},
    model::ModelRef,
    snapshot::{Invocation, InvocationSnapshot},
};
use rusqlite::{Transaction, params};
use serde::{Deserialize, Serialize};

use super::{SqliteStore, write_tally::WriteTally};
use crate::{InvocationReasoning, Result};

#[derive(Serialize)]
struct StoredSnapshot<'a> {
    #[serde(flatten)]
    snapshot: &'a InvocationSnapshot,
    #[serde(skip_serializing_if = "Option::is_none")]
    responses_model: Option<&'a str>,
}

pub(super) fn put_snapshot(
    tx: &Transaction<'_>,
    snapshot: &InvocationSnapshot,
    resolved_model: Option<&str>,
    tally: &mut WriteTally,
) -> Result<()> {
    debug_assert!(resolved_model.is_none_or(|id| !id.is_empty()));
    debug_assert!(resolved_model.is_none() || snapshot.adapter.is_some());
    let body = tally.json(
        "snapshots",
        &StoredSnapshot {
            snapshot,
            responses_model: resolved_model,
        },
    )?;
    tx.execute(
        "INSERT OR REPLACE INTO snapshots(id, agent_id, turn, created_at, body)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            snapshot.id.to_string(),
            snapshot.agent_id.to_string(),
            i64::from(snapshot.turn),
            snapshot.created_at.to_rfc3339(),
            body,
        ],
    )?;
    Ok(())
}

#[derive(Serialize)]
struct StoredInvocation<'a> {
    #[serde(flatten)]
    invocation: &'a Invocation,
    #[serde(skip_serializing_if = "Option::is_none")]
    responses_reasoning: Option<StoredReasoning<&'a InvocationReasoning>>,
}

#[derive(Serialize, Deserialize)]
struct StoredReasoning<T> {
    #[serde(flatten)]
    reasoning: T,
    #[serde(default)]
    completions_verified: bool,
}

impl StoredReasoning<InvocationReasoning> {
    fn into_replay(mut self) -> Option<InvocationReasoning> {
        if !self.completions_verified {
            self.reasoning
                .items
                .retain(|(_, item)| item.wire_item()["status"] == "completed");
        }
        (!self.reasoning.items.is_empty()).then_some(self.reasoning)
    }
}

pub(super) fn put_invocation(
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
            responses_reasoning: reasoning.map(|reasoning| StoredReasoning {
                reasoning,
                completions_verified: true,
            }),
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

// Start at the oldest origin, which can itself belong to a different link.
// Snapshot sequence excludes late completions, and missing identity also fences replay.
const READ_SQL: &str = "
        WITH reasoning AS MATERIALIZED (
            SELECT i.id, json_extract(i.body, '$.responses_reasoning') AS body,
                -- SQLite reads a count above i64::MAX as REAL; clamp to the u32 hint range.
                CAST(MAX(0, MIN(json_extract(i.body, '$.usage.reasoning_tokens'), 4294967295))
                    AS INTEGER) AS reported
            -- CROSS JOIN keeps the wanted IDs outermost: one primary-key lookup each.
            FROM json_each(?1) AS wanted CROSS JOIN invocations AS i ON i.id = wanted.value
            WHERE i.agent_id = ?2 AND json_type(i.body, '$.responses_reasoning') = 'object'
        ), switch AS (
            SELECT MAX(e.seq) AS seq FROM events AS e
            LEFT JOIN snapshots AS s ON
                e.type = 'snapshot.created' AND s.id = json_extract(e.body, '$.kind.snapshot')
            WHERE e.agent_id = ?2 AND e.type IN ('snapshot.created', 'agent.config_updated')
              AND e.seq >= (SELECT MIN(json_extract(body, '$.snapshot_seq')) FROM reasoning)
              AND (json_extract(e.body, '$.kind.model.provider') <> ?3
                OR json_extract(e.body, '$.kind.model.model') <> ?4
                OR (e.type = 'snapshot.created' AND (
                    json_extract(s.body, '$.responses_model') IS NOT ?5
                    OR json_extract(s.body, '$.adapter') IS NOT ?6)))
        )
        SELECT json_array(id, json(body), reported) FROM reasoning
        WHERE json_extract(body, '$.snapshot_seq') > COALESCE((SELECT seq FROM switch), 0)";

pub(super) fn read(
    store: &SqliteStore,
    agent: AgentId,
    link: &ModelRef,
    resolved_model: &str,
    adapter: &str,
    invocations: &[InvocationId],
) -> Result<Vec<(InvocationId, InvocationReasoning)>> {
    if invocations.is_empty() {
        return Ok(Vec::new());
    }
    let found: Vec<(
        InvocationId,
        StoredReasoning<InvocationReasoning>,
        Option<u64>,
    )> = SqliteStore::read_many(
        &*store.read_conn()?,
        READ_SQL,
        &[
            &serde_json::to_string(invocations)?,
            &agent.to_string(),
            &link.provider,
            &link.model,
            &resolved_model,
            &adapter,
        ],
    )?;
    debug_assert!(found.len() <= invocations.len());
    debug_assert!(
        found
            .iter()
            .all(|(_, saved, _)| saved.reasoning.snapshot_seq > 0)
    );
    Ok(found
        .into_iter()
        .filter_map(|(id, saved, reported)| {
            let reasoning = saved.into_replay()?;
            Some((id, share_reported_tokens(reasoning, reported)))
        })
        .collect())
}

/// Spread the response's reported reasoning tokens over its replayed items,
/// rounding up, so context fitting counts what the next request carries.
fn share_reported_tokens(
    mut reasoning: InvocationReasoning,
    reported: Option<u64>,
) -> InvocationReasoning {
    let Some(total) = reported else {
        return reasoning;
    };
    let count = reasoning.items.len() as u64;
    debug_assert!(count > 0, "into_replay keeps only non-empty reasoning");
    let share = u32::try_from(total.div_ceil(count.max(1))).unwrap_or(u32::MAX);
    for (_, item) in &mut reasoning.items {
        item.set_reported_tokens(share);
    }
    debug_assert!(u64::from(share) * count >= total || share == u32::MAX);
    reasoning
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn query_plan(sql: &str) -> Vec<String> {
        let store = SqliteStore::open_in_memory().unwrap();
        let conn = store.read_conn().unwrap();
        let mut statement = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
        statement
            .query_map(params!["[]", "agent", "p", "m", "r", "a"], |row| {
                row.get::<_, String>(3)
            })
            .unwrap()
            .collect::<std::result::Result<_, _>>()
            .unwrap()
    }

    #[test]
    fn the_reasoning_read_looks_up_each_wanted_id_by_primary_key() {
        let plan = query_plan(READ_SQL);
        let wanted = plan.iter().position(|step| step.starts_with("SCAN wanted"));
        let lookup = plan.iter().position(|step| {
            step.starts_with("SEARCH i USING INDEX sqlite_autoindex_invocations_1 (id=?)")
        });
        assert!(wanted.is_some() && lookup.is_some(), "{plan:#?}");
        assert!(wanted < lookup, "{plan:#?}");
        assert!(
            !plan.iter().any(|step| step.starts_with("SCAN i")),
            "{plan:#?}"
        );
    }

    #[test]
    fn reading_legacy_responses_reasoning_keeps_only_explicitly_completed_items() {
        let completed = json!({
            "type": "reasoning", "id": "rs_done", "encrypted_content": "opaque_done",
            "status": "completed"
        });
        let mut row = json!({
            "snapshot_seq": 1, "model": {"provider": "fixture", "model": "fixture"},
            "adapter": "openai-responses/1",
            "items": [
                [0, {"type": "reasoning", "id": "rs_incomplete", "encrypted_content": "opaque_1",
                     "status": "incomplete"}],
                [1, completed],
                [2, {"type": "reasoning", "id": "rs_in_progress", "encrypted_content": "opaque_2",
                     "status": "in_progress"}],
                [3, {"type": "reasoning", "id": "rs_unknown", "encrypted_content": "opaque_3"}]
            ]
        });
        let saved: StoredReasoning<InvocationReasoning> =
            serde_json::from_value(row.clone()).unwrap();
        let saved = saved.into_replay().unwrap();
        assert_eq!(saved.items.len(), 1);
        assert_eq!(saved.items[0].0, 1);
        assert_eq!(saved.items[0].1.wire_item(), &completed);

        row["items"].as_array_mut().unwrap().remove(1);
        let saved: StoredReasoning<InvocationReasoning> = serde_json::from_value(row).unwrap();
        assert!(saved.into_replay().is_none());
    }
}
