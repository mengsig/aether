use super::write_tally::WriteTally;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

use aether_core::agent::{Agent, AgentStatusKind};
use aether_core::approval::ApprovalRule;
use aether_core::artifact::Artifact;
use aether_core::checkpoint::Checkpoint;
use aether_core::event::{Event, EventKind};
use aether_core::id::ScheduleId;
use aether_core::id::{
    AgentId, ApprovalId, ApprovalRuleId, ArtifactId, CheckpointId, DeviceId, EventId, InvocationId,
    MemoryId, NotificationId, SnapshotId, TaskId, ToolCallId,
};
use aether_core::idempotency::{
    IdempotencyKey, RecordedOutcome, RecordedSubmission, SubmissionLedger,
};
use aether_core::inbox::InboxItem;
use aether_core::lease::Lease;
use aether_core::memory::MemoryRecord;
use aether_core::memory_admission::MemoryAdmission;
use aether_core::model::{Message, Usage};
use aether_core::notification::Notification;
use aether_core::repository::RepositoryAlias;
use aether_core::schedule::{Schedule, ScheduleOccurrence, StoredSchedule};
use aether_core::snapshot::{Invocation, InvocationSnapshot, SnapshotMemories};
use aether_core::task::Task;
use aether_core::time::{Timestamp, now};
use aether_core::tool::ApprovalRequest;
use rusqlite::{OptionalExtension, TransactionBehavior, params};

use crate::{
    AgentFilter, ArtifactFilter, Commit, DeviceRow, EventFilter, ImportedEvent, MemoryQuery,
    Mutation, NotificationFilter, RepositoryAliasMove, Result, Store, StoreError, TaskFilter,
    TranscriptEntry,
};

use super::event_queries::Arguments;
use super::{SqliteStore, schedule_time};

impl Store for SqliteStore {
    fn quarantines(&self) -> Result<Vec<crate::RecordQuarantine>> {
        self.list_quarantines()
    }

    fn engine_session_ownerships(&self) -> Result<Vec<crate::EngineSessionOwnership>> {
        Self::read_many(
            &*self.read_conn()?,
            "SELECT body FROM engine_session_ownership ORDER BY engine, session_id",
            &[],
        )
    }

    fn retention_snapshot(&self) -> Result<Box<dyn Store>> {
        SqliteStore::retention_snapshot(self)
    }

    fn preview_run_history(
        &self,
        run: aether_core::id::RunId,
        before: Timestamp,
    ) -> Result<Option<aether_core::retention::RunRetentionPreview>> {
        SqliteStore::preview_run_history(self, run, before)
    }

    fn pending_artifact_cleanup(&self) -> Result<aether_core::retention::PendingArtifactCleanup> {
        SqliteStore::pending_artifact_cleanup(self)
    }

    fn expire_run_history(
        &self,
        run: aether_core::id::RunId,
        before: Timestamp,
        hold: &crate::Hold<'_>,
    ) -> Result<crate::RunExpiry> {
        SqliteStore::expire_run_history(self, run, before, hold)
    }

    fn screen_run_expiry(
        &self,
        run: aether_core::id::RunId,
        before: Timestamp,
    ) -> Result<crate::HistoryScreen> {
        SqliteStore::screen_run_expiry(self, run, before)
    }

    fn expire_screened_run(
        &self,
        screen: &crate::HistoryScreen,
        hold: &crate::Hold<'_>,
    ) -> Result<crate::RunExpiry> {
        SqliteStore::expire_screened_run(self, screen, hold)
    }

    fn commit(&self, commit: Commit) -> Result<Vec<Event>> {
        let mut conn = self.write_conn();
        // Immediate: a deferred transaction that reads first gets SQLITE_BUSY,
        // with no busy wait, when a WAL truncate lands before its first write.
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut seq = Self::last_seq_in(&tx)?;
        let at = now();
        let mut tally = WriteTally::default();
        let mut committed = Self::write_events(
            &tx,
            &mut seq,
            commit.events.into_iter().map(|d| (EventId::new(), d, at)),
            &mut tally,
        )?;
        let records_submission = commit
            .mutations
            .iter()
            .any(|m| matches!(m, Mutation::RecordSubmission(_)));
        for mutation in commit.mutations {
            Self::apply(&tx, mutation, &mut tally)?;
        }
        // Swept here rather than inside the mutation so the eviction can be
        // written to the ledger in the same transaction as the record that
        // caused it.
        if records_submission
            && let Some(draft) = self.sweep_submissions(&tx)?.report(self.max_submissions)
        {
            committed.extend(Self::write_events(
                &tx,
                &mut seq,
                std::iter::once((EventId::new(), draft, at)),
                &mut tally,
            )?);
        }
        tx.execute(
            "UPDATE meta SET value = ?1 WHERE key = 'last_seq'",
            [seq.to_string()],
        )?;
        tx.commit()?;
        self.writes.merge(tally);
        self.commits.fetch_add(1, Ordering::Relaxed);
        Ok(committed)
    }

    fn write_stats(&self) -> aether_core::write_stats::WriteStats {
        self.write_stats_with_files()
    }

    fn reclaim_free_pages(&self) -> Result<u64> {
        SqliteStore::reclaim_free_pages(self)
    }

    fn commits(&self) -> u64 {
        self.commits.load(Ordering::Relaxed)
    }

    fn import(&self, events: Vec<ImportedEvent>, mutations: Vec<Mutation>) -> Result<Vec<Event>> {
        let mut conn = self.write_conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut seq = Self::last_seq_in(&tx)?;
        let mut tally = WriteTally::default();
        let committed = Self::write_events(
            &tx,
            &mut seq,
            events.into_iter().map(|e| (e.id, e.draft, e.at)),
            &mut tally,
        )?;
        for mutation in mutations {
            Self::apply(&tx, mutation, &mut tally)?;
        }
        tx.execute(
            "UPDATE meta SET value = ?1 WHERE key = 'last_seq'",
            [seq.to_string()],
        )?;
        tx.commit()?;
        self.writes.merge(tally);
        self.commits.fetch_add(1, Ordering::Relaxed);
        Ok(committed)
    }

    fn last_seq(&self) -> Result<u64> {
        let conn = self.read_conn()?;
        let v: String =
            conn.query_row("SELECT value FROM meta WHERE key = 'last_seq'", [], |r| {
                r.get(0)
            })?;
        v.parse()
            .map_err(|_| StoreError::Corrupt("meta.last_seq is not a number".into()))
    }

    fn events(&self, after: u64, limit: usize, filter: &EventFilter) -> Result<Vec<Event>> {
        self.query_events(Some(after), None, limit, filter, true)
    }

    fn latest_events(&self, limit: usize, filter: &EventFilter) -> Result<Vec<Event>> {
        self.query_events(None, None, limit, filter, false)
    }

    fn events_before(&self, before: u64, limit: usize, filter: &EventFilter) -> Result<Vec<Event>> {
        self.query_events(None, Some(before), limit, filter, false)
    }

    fn tool_events(&self, agent: AgentId, scope: crate::ToolEventScope<'_>) -> Result<Vec<Event>> {
        let (predicate, parameter) = match scope {
            crate::ToolEventScope::Invocation(invocation) => (
                "json_extract(body, '$.kind.call.invocation_id') = ?2",
                invocation.to_string(),
            ),
            crate::ToolEventScope::Calls(calls) => {
                if calls.is_empty() {
                    return Ok(Vec::new());
                }
                (
                    "json_extract(body, '$.kind.call.id') IN (SELECT value FROM json_each(?2))",
                    serde_json::to_string(calls)?,
                )
            }
        };
        let conn = self.read_conn()?;
        // API invocations commit their response before dispatching tools.
        let lower = if matches!(scope, crate::ToolEventScope::Invocation(_)) {
            let sql = "SELECT seq FROM events WHERE agent_id = ?1 \
                       AND type = 'invocation.completed' \
                       AND json_extract(body, '$.kind.invocation') = ?2 \
                       ORDER BY seq DESC LIMIT 1";
            conn.query_row(sql, params![agent.to_string(), parameter], |row| {
                row.get::<_, i64>(0)
            })
            .optional()?
            .unwrap_or(0)
        } else {
            0
        };
        let first_sql = format!(
            "SELECT MIN(seq) FROM events WHERE agent_id = ?1 AND seq >= ?3 \
             AND type = 'tool.requested' AND {predicate}"
        );
        let first: Option<i64> = conn.query_row(
            &first_sql,
            params![agent.to_string(), parameter, lower],
            |row| row.get(0),
        )?;
        let Some(first) = first else {
            return Ok(Vec::new());
        };
        let ids = format!(
            "SELECT json_extract(body, '$.kind.call.id') FROM events \
             WHERE agent_id = ?1 AND seq >= ?3 AND type = 'tool.requested' AND {predicate}"
        );
        let sql = format!(
            "SELECT body FROM events WHERE agent_id = ?1 AND seq >= ?3 AND \
            ((type = 'tool.requested' AND json_extract(body, '$.kind.call.id') IN ({ids})) OR \
             (type IN ('tool.succeeded', 'tool.failed', 'tool.cancelled', 'tool.denied') \
              AND json_extract(body, '$.kind.call') IN ({ids}))) ORDER BY seq DESC"
        );
        super::event_blobs::read_events(&conn, &sql, &[&agent.to_string(), &parameter, &first])
    }

    fn event_by_id(&self, id: EventId) -> Result<Option<Event>> {
        let conn = self.read_conn()?;
        let mut events = super::event_blobs::read_events(
            &conn,
            "SELECT body FROM events WHERE id = ?1",
            &[&id.to_string()],
        )?;
        debug_assert!(events.len() <= 1, "event ids are unique");
        Ok(events.pop())
    }

    fn latest_exhaustion_incident(
        &self,
        agent: AgentId,
        model: &aether_core::model::ModelRef,
    ) -> Result<Option<Event>> {
        let conn = self.read_conn()?;
        let sql = "SELECT body FROM events WHERE agent_id = ?1 AND type = 'custom' \
                   AND json_extract(body, '$.kind.name') \
                       IN ('exhaustion.reported', 'exhaustion.provider_recovered') \
                   AND json_extract(body, '$.kind.payload.provider') = ?2 \
                   AND json_extract(body, '$.kind.payload.model') = ?3 \
                   ORDER BY seq DESC LIMIT 1";
        let mut events = super::event_blobs::read_events(
            &conn,
            sql,
            &[&agent.to_string(), &model.provider, &model.model],
        )?;
        debug_assert!(events.len() <= 1, "the query is limited to one row");
        Ok(events.pop())
    }

    fn latest_custom_event(&self, names: &[&str]) -> Result<Option<Event>> {
        if names.is_empty() {
            return Ok(None);
        }
        let conn = self.read_conn()?;
        // The `(type, seq)` index walks custom events newest first.
        let sql = "SELECT body FROM events WHERE type = 'custom' \
                   AND json_extract(body, '$.kind.name') IN (SELECT value FROM json_each(?1)) \
                   ORDER BY seq DESC LIMIT 1";
        let mut events =
            super::event_blobs::read_events(&conn, sql, &[&serde_json::to_string(names)?])?;
        debug_assert!(events.len() <= 1, "the query is limited to one row");
        let event = events.pop();
        debug_assert!(
            event.as_ref().is_none_or(|event| matches!(
                &event.kind,
                aether_core::event::EventKind::Custom { name, .. } if names.contains(&name.as_str())
            )),
            "the query matches only the names asked for"
        );
        Ok(event)
    }

    fn latest_agent_custom_event(&self, agent: AgentId, name: &str) -> Result<Option<Event>> {
        let conn = self.read_conn()?;
        // The `(agent_id, type, seq)` index walks the agent's custom events
        // newest first.
        let sql = "SELECT body FROM events WHERE agent_id = ?1 AND type = 'custom' \
                   AND json_extract(body, '$.kind.name') = ?2 \
                   ORDER BY seq DESC LIMIT 1";
        let mut events = super::event_blobs::read_events(&conn, sql, &[&agent.to_string(), &name])?;
        debug_assert!(events.len() <= 1, "the query is limited to one row");
        let event = events.pop();
        debug_assert!(
            event.as_ref().is_none_or(|event| event.agent_id == Some(agent)
                && matches!(&event.kind, aether_core::event::EventKind::Custom { name: found, .. } if found == name)),
            "the query matches only the agent and name asked for"
        );
        Ok(event)
    }

    fn event_by_seq(&self, seq: u64) -> Result<Option<Event>> {
        if seq == 0 || seq > i64::MAX as u64 {
            return Ok(None);
        }
        let conn = self.read_conn()?;
        let mut events = super::event_blobs::read_events(
            &conn,
            "SELECT body FROM events WHERE seq = ?1",
            &[&(seq as i64)],
        )?;
        debug_assert!(events.len() <= 1, "seq is the primary key");
        let event = events.pop();
        if event.is_none() {
            let expired: Option<(i64, i64)> = conn.query_row(
                "SELECT first_seq,last_seq FROM expired_event_spans WHERE first_seq <= ?1 AND last_seq >= ?1 LIMIT 1",
                [seq as i64], |row| Ok((row.get(0)?, row.get(1)?))
            ).optional()?;
            if let Some((first_seq, last_seq)) = expired {
                return Err(StoreError::HistoryExpired {
                    first_seq: first_seq as u64,
                    last_seq: last_seq as u64,
                });
            }
        }
        Ok(event)
    }

    fn agent(&self, id: AgentId) -> Result<Option<Agent>> {
        self.record_one(
            "agents",
            "SELECT body FROM agents WHERE id = ?1",
            &id.to_string(),
            |record: &Agent| record.id.to_string(),
        )
    }

    fn any_agent_in_repository(&self, repository: &str) -> Result<bool> {
        Ok(self
            .agents(&AgentFilter::default())?
            .iter()
            .any(|agent| agent.scope.repository.as_deref() == Some(repository)))
    }

    fn resolve_repository(&self, repository: &str) -> Result<String> {
        self.resolve_repository_id(repository)
    }

    fn repository_aliases(&self) -> Result<Vec<RepositoryAlias>> {
        self.list_repository_aliases()
    }

    fn preview_repository_alias(&self, alias: &RepositoryAlias) -> Result<RepositoryAliasMove> {
        self.preview_alias(alias)
    }

    fn alias_repository(
        &self,
        alias: &RepositoryAlias,
        by: aether_core::event::Actor,
        _hold: &crate::Hold<'_>,
    ) -> Result<RepositoryAliasMove> {
        self.register_alias(alias, by)
    }

    fn agents(&self, filter: &AgentFilter) -> Result<Vec<Agent>> {
        let mut args: Arguments = Vec::new();
        let sql = agent_list_sql(filter, &mut args);
        let refs: Vec<&dyn rusqlite::ToSql> = args.iter().map(|a| a.as_ref()).collect();
        let mut agents: Vec<Agent> =
            self.record_list("agents", &sql, &refs, |agent: &Agent| agent.id.to_string())?;
        // `archived` lives in the JSON body, not a column: it is a view
        // filter on a bounded set, so it is cheaper to drop here than to
        // migrate the table for it.
        if filter.exclude_archived {
            agents.retain(|a| !a.archived);
        }
        if filter.budgeted_only {
            agents.retain(|a| a.config.token_budget.is_some() || a.config.cost_budget.is_some());
        }
        Ok(agents)
    }

    fn agents_page(
        &self,
        filter: &AgentFilter,
        after: Option<AgentId>,
        limit: usize,
    ) -> Result<crate::AgentPage> {
        self.page_agents(filter, after, limit)
    }

    fn agent_subsystem(&self, id: AgentId) -> Result<Option<String>> {
        self.read_agent_subsystem(id)
    }

    fn is_descendant(&self, root: AgentId, id: AgentId) -> Result<bool> {
        // UNION drops repeated rows, so a corrupt parent cycle ends the walk.
        Ok(self.read_conn()?.query_row(
            "WITH RECURSIVE up(id, parent) AS (
                 SELECT id, parent FROM agents WHERE id = ?2
                 UNION
                 SELECT a.id, a.parent FROM agents a JOIN up ON a.id = up.parent
             )
             SELECT EXISTS(SELECT 1 FROM up WHERE id = ?1)",
            [root.to_string(), id.to_string()],
            |row| row.get(0),
        )?)
    }

    fn fleet_usage(&self) -> Result<Usage> {
        self.read_fleet_usage()
    }

    fn run_totals(
        &self,
        run: aether_core::id::RunId,
    ) -> Result<Option<aether_core::budget::RunTotals>> {
        self.read_run_totals(run)
    }

    fn agent_usages(&self, agents: &[AgentId]) -> Result<BTreeMap<AgentId, Usage>> {
        self.read_agent_usages_by_id(agents)
    }

    fn count_tasks(&self, statuses: &[aether_core::task::TaskStatusKind]) -> Result<u64> {
        self.count_tasks_of(statuses)
    }

    fn count_pending_approvals(&self) -> Result<u64> {
        self.count_pending()
    }

    fn tree_page(&self, query: &crate::TreeQuery) -> Result<crate::TreePage> {
        self.read_tree_page(query)
    }

    fn subtree_usages(&self, roots: &[AgentId]) -> Result<Vec<crate::UsageNode>> {
        self.read_subtree_usages(roots)
    }

    fn tree_usages(
        &self,
        shown: &[Agent],
        run: Option<aether_core::id::RunId>,
    ) -> Result<BTreeMap<AgentId, crate::TreeUsage>> {
        self.read_tree_usages(shown, run)
    }

    fn subtree_ids(&self, root: AgentId) -> Result<BTreeSet<AgentId>> {
        let conn = self.read_conn()?;
        let mut stmt = conn.prepare_cached(
            "WITH RECURSIVE down(id) AS (
                 SELECT id FROM agents WHERE id = ?1
                 UNION
                 SELECT a.id FROM agents a JOIN down ON a.parent = down.id
             )
             SELECT id FROM down",
        )?;
        let rows = stmt.query_map([root.to_string()], |row| row.get::<_, String>(0))?;
        let mut ids = BTreeSet::new();
        for row in rows {
            ids.insert(
                row?.parse()
                    .map_err(|e| StoreError::Corrupt(format!("invalid agent id: {e}")))?,
            );
        }
        Ok(ids)
    }

    fn expired_child_span(&self, parent: AgentId) -> Result<Option<(u64, u64)>> {
        let (first, last): (Option<i64>, Option<i64>) = self.read_conn()?.query_row(
            "SELECT MIN(first_seq), MAX(last_seq) FROM expired_event_spans WHERE parent_agent_id = ?1",
            [parent.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let (Some(first), Some(last)) = (first, last) else {
            debug_assert!(first.is_none() && last.is_none(), "both aggregate one set");
            return Ok(None);
        };
        if first <= 0 || last < first {
            return Err(StoreError::Corrupt(format!(
                "expired span {first}..={last} under {parent} is out of order"
            )));
        }
        Ok(Some((first as u64, last as u64)))
    }

    fn subtree_agents(&self, root: AgentId) -> Result<Vec<Agent>> {
        // CROSS JOIN pins the walk as the outer loop; left to itself the
        // planner scans every agent through `agents_created` instead.
        self.record_list(
            "agents",
            "WITH RECURSIVE down(id) AS (
                 SELECT id FROM agents WHERE id = ?1
                 UNION
                 SELECT a.id FROM agents a JOIN down ON a.parent = down.id
             )
             SELECT a.id, a.body FROM down CROSS JOIN agents a ON a.id = down.id
             ORDER BY a.created_at ASC, a.rowid ASC",
            &[&root.to_string()],
            |agent: &Agent| agent.id.to_string(),
        )
    }

    fn ancestry(&self, ids: &[AgentId]) -> Result<Vec<Agent>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let args: Vec<String> = ids.iter().map(ToString::to_string).collect();
        let refs: Vec<&dyn rusqlite::ToSql> =
            args.iter().map(|id| id as &dyn rusqlite::ToSql).collect();
        let placeholders = vec!["?"; args.len()].join(",");
        // UNION drops repeated rows, so a corrupt parent cycle ends the walk.
        let sql = format!(
            "WITH RECURSIVE up(id, parent) AS (
                 SELECT id, parent FROM agents WHERE id IN ({placeholders})
                 UNION
                 SELECT a.id, a.parent FROM agents a JOIN up ON a.id = up.parent
             )
             SELECT a.id, a.body FROM up CROSS JOIN agents a ON a.id = up.id
             ORDER BY a.created_at ASC, a.rowid ASC"
        );
        self.record_list("agents", &sql, &refs, |agent: &Agent| agent.id.to_string())
    }

    fn task(&self, id: TaskId) -> Result<Option<Task>> {
        self.record_one(
            "tasks",
            "SELECT body FROM tasks WHERE id = ?1",
            &id.to_string(),
            |record: &Task| record.id.to_string(),
        )
    }

    fn tasks(&self, filter: &TaskFilter) -> Result<Vec<Task>> {
        let mut args: Arguments = Vec::new();
        let sql = task_list_sql(filter, &mut args);
        let refs: Vec<&dyn rusqlite::ToSql> = args.iter().map(|a| a.as_ref()).collect();
        self.record_list("tasks", &sql, &refs, |task: &Task| task.id.to_string())
    }

    fn inbox(&self, agent: AgentId, after: u64) -> Result<Vec<InboxItem>> {
        if after >= i64::MAX as u64 {
            return Ok(Vec::new());
        }
        let conn = self.read_conn()?;
        Self::read_many(
            &conn,
            "SELECT body FROM inbox WHERE agent_id = ?1 AND seq > ?2 ORDER BY seq ASC",
            &[&agent.to_string(), &(after as i64)],
        )
    }

    fn inbox_through(&self, agent: AgentId, after: u64, up_to: u64) -> Result<Vec<InboxItem>> {
        assert!(after <= up_to, "an inbox range runs forward");
        if after >= i64::MAX as u64 {
            return Ok(Vec::new());
        }
        let up_to = up_to.min(i64::MAX as u64) as i64;
        let conn = self.read_conn()?;
        let items: Vec<InboxItem> = Self::read_many(
            &conn,
            "SELECT body FROM inbox WHERE agent_id = ?1 AND seq > ?2 AND seq <= ?3 ORDER BY seq ASC",
            &[&agent.to_string(), &(after as i64), &up_to],
        )?;
        debug_assert!(
            items
                .iter()
                .all(|item| item.seq > after && item.seq as i64 <= up_to)
        );
        Ok(items)
    }

    fn inbox_last_seq(&self, agent: AgentId) -> Result<u64> {
        let conn = self.read_conn()?;
        let v: i64 = conn.query_row(
            "SELECT COALESCE(MAX(seq), 0) FROM inbox WHERE agent_id = ?1",
            [agent.to_string()],
            |r| r.get(0),
        )?;
        Ok(v as u64)
    }

    fn lease(&self, agent: AgentId) -> Result<Option<Lease>> {
        self.record_one(
            "leases",
            "SELECT body FROM leases WHERE agent_id = ?1",
            &agent.to_string(),
            |lease: &Lease| lease.agent_id.to_string(),
        )
    }

    fn leases(&self) -> Result<Vec<Lease>> {
        self.record_list(
            "leases",
            "SELECT agent_id, body FROM leases ORDER BY expires_at ASC",
            &[],
            |lease: &Lease| lease.agent_id.to_string(),
        )
    }

    fn snapshot(&self, id: SnapshotId) -> Result<Option<InvocationSnapshot>> {
        self.read_one("SELECT body FROM snapshots WHERE id = ?1", &id.to_string())
    }

    fn snapshot_memories(&self, ids: &[SnapshotId]) -> Result<Vec<SnapshotMemories>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        // Built in SQL from the few fields asked for: a snapshot body holds
        // the whole message tail, which decoding would copy for nothing.
        let sql = "SELECT json_object('snapshot', s.id, 'agent', s.agent_id, \
                   'task', json_extract(s.body, '$.task_id'), 'turn', s.turn, \
                   'at', json_extract(s.body, '$.created_at'), \
                   'memories', json(COALESCE(json_extract(s.body, '$.memory_ids'), '[]'))) \
                   FROM json_each(?1) AS wanted JOIN snapshots AS s ON s.id = wanted.value \
                   ORDER BY wanted.key";
        let conn = self.read_conn()?;
        let found: Vec<SnapshotMemories> =
            Self::read_many(&conn, sql, &[&serde_json::to_string(ids)?])?;
        debug_assert!(found.len() <= ids.len());
        debug_assert!(found.iter().all(|row| ids.contains(&row.snapshot)));
        Ok(found)
    }

    fn invocation(&self, id: InvocationId) -> Result<Option<Invocation>> {
        self.read_one(
            "SELECT body FROM invocations WHERE id = ?1",
            &id.to_string(),
        )
    }

    fn invocations_for_agent(&self, agent: AgentId) -> Result<Vec<Invocation>> {
        let conn = self.read_conn()?;
        Self::read_many(
            &conn,
            "SELECT body FROM invocations WHERE agent_id = ?1 ORDER BY turn ASC, started_at ASC",
            &[&agent.to_string()],
        )
    }

    fn invocation_reasoning(
        &self,
        agent: AgentId,
        link: &aether_core::model::ModelRef,
        resolved_model: &str,
        adapter: &str,
        invocations: &[InvocationId],
    ) -> Result<Vec<(InvocationId, crate::InvocationReasoning)>> {
        super::invocation_reasoning::read(self, agent, link, resolved_model, adapter, invocations)
    }

    fn checkpoint(&self, id: CheckpointId) -> Result<Option<Checkpoint>> {
        self.read_one(
            "SELECT body FROM checkpoints WHERE id = ?1",
            &id.to_string(),
        )
    }

    fn latest_checkpoint(&self, agent: AgentId) -> Result<Option<Checkpoint>> {
        self.read_one(
            "SELECT body FROM checkpoints WHERE agent_id = ?1 ORDER BY version DESC LIMIT 1",
            &agent.to_string(),
        )
    }

    fn approval(&self, id: ApprovalId) -> Result<Option<ApprovalRequest>> {
        self.read_one("SELECT body FROM approvals WHERE id = ?1", &id.to_string())
    }

    fn pending_approvals(&self) -> Result<Vec<ApprovalRequest>> {
        let conn = self.read_conn()?;
        Self::read_many(
            &conn,
            "SELECT body FROM approvals WHERE state = 'pending' ORDER BY requested_at ASC",
            &[],
        )
    }

    fn recorded_outcome(
        &self,
        agent: AgentId,
        invocation: InvocationId,
        call: ToolCallId,
        key: &IdempotencyKey,
    ) -> Result<Option<RecordedOutcome>> {
        let conn = self.read_conn()?;
        let mut stmt = conn.prepare(
            "SELECT body FROM tool_outcomes
             WHERE agent_id = ?1 AND invocation_id = ?2 AND call_id = ?3 AND key = ?4",
        )?;
        let body: Option<String> = stmt
            .query_row(
                params![
                    agent.to_string(),
                    invocation.to_string(),
                    call.to_string(),
                    key.0.as_str()
                ],
                |r| r.get(0),
            )
            .optional()?;
        body.map(|b| serde_json::from_str(&b).map_err(Into::into))
            .transpose()
    }

    fn submission(&self, key: &IdempotencyKey) -> Result<Option<RecordedSubmission>> {
        self.read_one(
            "SELECT body FROM submissions WHERE key = ?1",
            key.0.as_str(),
        )
    }

    fn submission_ledger(&self) -> Result<SubmissionLedger> {
        Self::ledger_in(&*self.read_conn()?)
    }

    fn approval_rule(&self, id: ApprovalRuleId) -> Result<Option<ApprovalRule>> {
        self.read_one(
            "SELECT body FROM approval_rules WHERE id = ?1",
            &id.to_string(),
        )
    }

    fn approval_rules(&self, include_revoked: bool) -> Result<Vec<ApprovalRule>> {
        let conn = self.read_conn()?;
        let sql = if include_revoked {
            "SELECT body FROM approval_rules ORDER BY created_at ASC"
        } else {
            "SELECT body FROM approval_rules WHERE revoked = 0 ORDER BY created_at ASC"
        };
        Self::read_many(&conn, sql, &[])
    }

    fn notification(&self, id: NotificationId) -> Result<Option<Notification>> {
        self.read_notification(id)
    }

    fn notification_by_key(&self, source: &str, key: &str) -> Result<Option<Notification>> {
        self.read_notification_by_key(source, key)
    }

    fn notifications(&self, filter: &NotificationFilter) -> Result<Vec<Notification>> {
        self.read_notifications(filter)
    }

    fn device(&self, id: DeviceId) -> Result<Option<DeviceRow>> {
        Self::read_device(&*self.read_conn()?, id)
    }

    fn devices(&self, include_revoked: bool) -> Result<Vec<DeviceRow>> {
        Self::read_devices(&*self.read_conn()?, include_revoked)
    }

    fn memory_was_in_task_context(
        &self,
        memory: MemoryId,
        task: TaskId,
        through: Option<Timestamp>,
    ) -> Result<bool> {
        self.task_context_contains(memory, task, through)
    }

    fn memory_feedback_record(
        &self,
        id: aether_core::id::MemoryFeedbackId,
    ) -> Result<Option<aether_core::memory_feedback::MemoryFeedback>> {
        self.read_one(
            "SELECT body FROM memory_feedback WHERE id = ?1",
            &id.to_string(),
        )
    }

    fn memory_feedback(
        &self,
        memory: MemoryId,
        limit: usize,
    ) -> Result<Vec<aether_core::memory_feedback::MemoryFeedback>> {
        self.latest_memory_feedback(memory, limit)
    }

    fn memory_feedback_tallies(
        &self,
        memories: &[MemoryId],
    ) -> Result<std::collections::BTreeMap<MemoryId, aether_core::memory_feedback::FeedbackTally>>
    {
        self.memory_feedback_tallies_for(memories)
    }

    fn memory(&self, id: MemoryId) -> Result<Option<MemoryRecord>> {
        self.read_one("SELECT body FROM memories WHERE id = ?1", &id.to_string())
    }

    fn memories(&self, query: &MemoryQuery) -> Result<Vec<MemoryRecord>> {
        self.query_memories(query)
    }

    fn memory_admission(&self, id: MemoryId) -> Result<Option<MemoryAdmission>> {
        self.read_memory_admission(id)
    }

    fn memory_stale_marks(
        &self,
        memories: &[MemoryId],
    ) -> Result<std::collections::BTreeMap<MemoryId, crate::MemoryStaleMark>> {
        self.memory_stale_marks_for(memories)
    }

    fn memory_holdouts(&self, memory: MemoryId) -> Result<Vec<crate::MemoryHoldout>> {
        self.memory_holdouts_of(memory)
    }

    fn memory_admissions(
        &self,
        memories: &[MemoryId],
    ) -> Result<std::collections::BTreeMap<MemoryId, MemoryAdmission>> {
        self.read_memory_admissions(memories)
    }

    fn memory_v2_counts(&self) -> Result<crate::MemoryV2Counts> {
        self.count_memory_v2()
    }

    fn snapshot_retrievals(
        &self,
        ids: &[SnapshotId],
    ) -> Result<Vec<(SnapshotId, Option<aether_core::memory_v2::RetrievalTrace>)>> {
        self.read_snapshot_retrievals(ids)
    }

    fn artifact(&self, id: ArtifactId) -> Result<Option<Artifact>> {
        self.read_one("SELECT body FROM artifacts WHERE id = ?1", &id.to_string())
    }

    fn artifacts_for_task(&self, task: TaskId) -> Result<Vec<Artifact>> {
        let conn = self.read_conn()?;
        Self::read_many(
            &conn,
            "SELECT body FROM artifacts WHERE task_id = ?1 ORDER BY created_at ASC",
            &[&task.to_string()],
        )
    }

    fn artifacts(&self, filter: &ArtifactFilter) -> Result<Vec<Artifact>> {
        let mut sql = String::from("SELECT body FROM artifacts WHERE 1 = 1");
        let mut args: Vec<String> = Vec::new();
        if let Some(agent) = filter.agent {
            args.push(agent.to_string());
            sql.push_str(&format!(" AND agent_id = ?{}", args.len()));
        }
        if let Some(task) = filter.task {
            args.push(task.to_string());
            sql.push_str(&format!(" AND task_id = ?{}", args.len()));
        }
        if let Some(name) = &filter.name {
            args.push(name.clone());
            sql.push_str(&format!(
                " AND json_extract(body, '$.name') = ?{}",
                args.len()
            ));
        }
        if filter.with_bytes_only {
            sql.push_str(" AND evicted = 0");
        }
        sql.push_str(&format!(
            " ORDER BY created_at DESC, rowid DESC LIMIT {}",
            filter.limit.clamp(1, 5000)
        ));
        let conn = self.read_conn()?;
        let refs: Vec<&dyn rusqlite::ToSql> =
            args.iter().map(|a| a as &dyn rusqlite::ToSql).collect();
        Self::read_many(&conn, &sql, &refs)
    }

    fn artifact_by_digest(&self, digest: &str) -> Result<Option<Artifact>> {
        let conn = self.read_conn()?;
        let mut found: Vec<Artifact> = Self::read_many(
            &conn,
            "SELECT body FROM artifacts WHERE digest = ?1 AND evicted = 0
             ORDER BY created_at ASC LIMIT 1",
            &[&digest],
        )?;
        Ok(found.pop())
    }

    fn live_artifacts(&self) -> Result<Vec<Artifact>> {
        let conn = self.read_conn()?;
        Self::read_many(
            &conn,
            "SELECT body FROM artifacts WHERE evicted = 0 ORDER BY created_at ASC",
            &[],
        )
    }

    fn evict_artifact_bytes(&self, id: ArtifactId) -> Result<()> {
        self.evict_blob(id)
    }

    fn remove_unreferenced_artifact_bytes(&self, id: ArtifactId) -> Result<()> {
        self.remove_unreferenced_blob(id)
    }

    fn write_artifact_bytes(&self, id: ArtifactId, bytes: &[u8]) -> Result<PathBuf> {
        self.write_blob(id, bytes)
    }

    fn stage_artifact_bytes(&self, id: ArtifactId, bytes: &[u8]) -> Result<crate::StagedArtifact> {
        self.stage_blob(id, bytes)
    }

    fn finish_artifact_publication(&self, publication: &crate::StagedArtifact) -> Result<()> {
        self.finish_blob(publication)
    }

    fn read_artifact_bytes(&self, id: ArtifactId) -> Result<Option<Vec<u8>>> {
        self.read_blob(id)
    }

    fn import_artifact_file(
        &self,
        id: ArtifactId,
        source: &Path,
    ) -> Result<crate::ImportedArtifact> {
        self.import_blob(id, source)
    }

    fn read_artifact_range(
        &self,
        id: ArtifactId,
        offset: u64,
        limit: usize,
    ) -> Result<Option<Vec<u8>>> {
        self.read_blob_range(id, offset, limit)
    }

    fn artifact_bytes_exist(&self, id: ArtifactId) -> Result<bool> {
        self.blob_exists(id)
    }

    fn transcript(&self, agent: AgentId, after: u64) -> Result<Vec<TranscriptEntry>> {
        let events = self.query_events(
            Some(after),
            None,
            usize::MAX,
            &EventFilter {
                types: vec!["agent.message".into()],
                ..EventFilter::own_events(agent)
            },
            true,
        )?;
        Ok(events
            .into_iter()
            .filter_map(|e| match e.kind {
                EventKind::AgentMessage {
                    role,
                    content,
                    invocation,
                } => Some(TranscriptEntry {
                    seq: e.seq,
                    at: e.at,
                    message: Message { role, content },
                    invocation,
                }),
                _ => None,
            })
            .collect())
    }

    fn schedule(&self, id: ScheduleId) -> Result<Option<Schedule>> {
        let job = self.read_one::<StoredSchedule>(
            "SELECT body FROM schedules WHERE id=?1",
            &id.to_string(),
        )?;
        Ok(job.map(|job| job.0))
    }

    fn schedules(&self, target: Option<AgentId>) -> Result<Vec<Schedule>> {
        let conn = self.read_conn()?;
        let jobs = Self::read_many::<StoredSchedule>(
            &conn,
            "SELECT body FROM schedules WHERE (?1 IS NULL OR target=?1) ORDER BY id",
            &[&target.map(|id| id.to_string())],
        )?;
        Ok(jobs.into_iter().map(|job| job.0).collect())
    }

    fn due_schedules(&self, at: Timestamp, limit: usize) -> Result<Vec<Schedule>> {
        let conn = self.read_conn()?;
        let jobs = Self::read_many::<StoredSchedule>(
            &conn,
            "SELECT body FROM schedules WHERE next_due <= ?1 ORDER BY next_due, id LIMIT ?2",
            &[&schedule_time(at), &(limit.min(i64::MAX as usize) as i64)],
        )?;
        Ok(jobs.into_iter().map(|job| job.0).collect())
    }

    fn schedule_history(&self, id: ScheduleId, limit: usize) -> Result<Vec<ScheduleOccurrence>> {
        let conn = self.read_conn()?;
        Self::read_many(
            &conn,
            "SELECT body FROM schedule_occurrences WHERE schedule=?1 ORDER BY due DESC LIMIT ?2",
            &[&id.to_string(), &(limit.min(i64::MAX as usize) as i64)],
        )
    }

    fn meta(&self, key: &str) -> Result<Option<String>> {
        let conn = self.read_conn()?;
        Ok(conn
            .query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0))
            .optional()?)
    }

    fn metas(&self, keys: &[String]) -> Result<Vec<Option<String>>> {
        self.read_metas(keys)
    }

    fn metas_with_prefix(&self, prefix: &str) -> Result<Vec<(String, String)>> {
        self.read_metas_with_prefix(prefix)
    }

    fn instance_id(&self) -> Result<String> {
        self.meta("instance_id")?
            .ok_or_else(|| StoreError::Corrupt("missing instance_id".into()))
    }
}

/// The agent listing for `filter`. Whole, live-only and per-run listings walk
/// `agents_created` or `agents_run_created` in order; other filters sort matches.
pub(super) fn agent_list_sql(filter: &AgentFilter, args: &mut Arguments) -> String {
    let mut sql = format!(
        "SELECT id, body FROM agents WHERE {}",
        agent_predicate(filter, args)
    );
    sql.push_str(" ORDER BY created_at ASC");
    debug_assert_eq!(sql.matches('?').count(), args.len());
    sql
}

/// The statuses that are not terminal, as the `status` column stores them.
pub(super) fn live_statuses() -> Vec<&'static str> {
    // Off `is_terminal`, not a list typed here: a new terminal status must
    // not silently start counting as live.
    let live: Vec<&'static str> = AgentStatusKind::ALL
        .iter()
        .filter(|k| !k.is_terminal())
        .map(|k| k.as_str())
        .inspect(|name| assert!(name.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')))
        .collect();
    assert!(!live.is_empty(), "some status is live");
    live
}

/// `status IN (...)` over the statuses that are not terminal, which the status
/// index answers one status at a time.
pub(super) fn live_status_clause() -> String {
    let live: Vec<String> = live_statuses()
        .into_iter()
        .map(|name| format!("'{name}'"))
        .collect();
    format!("status IN ({})", live.join(", "))
}

/// The `WHERE` condition selecting `filter`'s agents by their columns.
pub(super) fn agent_predicate(filter: &AgentFilter, args: &mut Arguments) -> String {
    debug_assert!(args.is_empty(), "placeholders are numbered from 1");
    let mut sql = String::from("1 = 1");
    if let Some(p) = filter.parent {
        args.push(Box::new(p.to_string()));
        sql.push_str(&format!(" AND parent = ?{}", args.len()));
    }
    if let Some(r) = filter.run {
        args.push(Box::new(r.to_string()));
        sql.push_str(&format!(" AND run = ?{}", args.len()));
    }
    if filter.live_only {
        // An `IN` the status index answers: `NOT IN` scanned every agent kept.
        sql.push_str(&format!(" AND {}", live_status_clause()));
    }
    if !filter.statuses.is_empty() {
        let placeholders: Vec<String> = filter
            .statuses
            .iter()
            .map(|s| {
                args.push(Box::new(s.as_str().to_owned()));
                format!("?{}", args.len())
            })
            .collect();
        sql.push_str(&format!(" AND status IN ({})", placeholders.join(",")));
    }
    debug_assert_eq!(sql.matches('?').count(), args.len());
    sql
}

/// The task listing for `filter`. Whole and per-run listings walk
/// `tasks_created` or `tasks_run_created` in order; other filters sort matches.
pub(super) fn task_list_sql(filter: &TaskFilter, args: &mut Arguments) -> String {
    debug_assert!(args.is_empty(), "placeholders are numbered from 1");
    let mut sql = String::from("SELECT id, body FROM tasks WHERE 1 = 1");
    if let Some(o) = filter.owner {
        args.push(Box::new(o.to_string()));
        sql.push_str(&format!(" AND owner = ?{}", args.len()));
    }
    if let Some(p) = filter.parent_task {
        args.push(Box::new(p.to_string()));
        sql.push_str(&format!(" AND parent_task = ?{}", args.len()));
    }
    if let Some(r) = filter.run {
        args.push(Box::new(r.to_string()));
        sql.push_str(&format!(" AND run = ?{}", args.len()));
    }
    if !filter.statuses.is_empty() {
        let placeholders: Vec<String> = filter
            .statuses
            .iter()
            .map(|s| {
                args.push(Box::new(s.as_str().to_owned()));
                format!("?{}", args.len())
            })
            .collect();
        sql.push_str(&format!(" AND status IN ({})", placeholders.join(",")));
    }
    sql.push_str(" ORDER BY created_at ASC");
    debug_assert_eq!(sql.matches('?').count(), args.len());
    sql
}
