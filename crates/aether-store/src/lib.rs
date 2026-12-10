//! Durable storage for Aether: the event log and the state projections it
//! drives, committed together.
//!
//! The one rule this crate exists to enforce: a state change and the event
//! that describes it land in the same transaction. Callers build a
//! [`Commit`] of event drafts plus state mutations and hand it to
//! [`Store::commit`]; the store assigns gapless sequence numbers, applies the
//! mutations, and either everything is durable or nothing is.

mod migration_backup;
#[cfg(test)]
mod schedule_tests;
mod schema;
mod sqlite;
mod tree_query;

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use aether_core::agent::{Agent, AgentStatusKind};
use aether_core::approval::ApprovalRule;
use aether_core::artifact::Artifact;
use aether_core::checkpoint::Checkpoint;
use aether_core::event::{Event, EventDraft};
use aether_core::id::ScheduleId;
use aether_core::id::{
    AgentId, ApprovalId, ApprovalRuleId, ArtifactId, CheckpointId, DeviceId, EventId, InvocationId,
    MemoryFeedbackId, MemoryId, NotificationId, RunId, SnapshotId, TaskId, ToolCallId,
};
use aether_core::idempotency::{
    IdempotencyKey, RecordedOutcome, RecordedSubmission, SubmissionLedger,
};
use aether_core::inbox::InboxItem;
use aether_core::lease::Lease;
use aether_core::memory::{MemoryKind, MemoryRecord, MemoryRecorder, MemoryScope};
use aether_core::memory_admission::MemoryAdmission;
use aether_core::model::{Message, ModelRef, ResponsesReasoningItem};
use aether_core::notification::{Notification, NotificationState};
use aether_core::repository::{RepositoryAlias, RepositoryAliasCounts};
use aether_core::schedule::{Schedule, ScheduleOccurrence};
use aether_core::snapshot::{Invocation, InvocationSnapshot, SnapshotMemories};
use aether_core::task::{Task, TaskStatusKind};
use aether_core::time::Timestamp;
use aether_core::tool::ApprovalRequest;

use aether_core::memory_feedback::{FeedbackTally, MemoryFeedback};

pub use migration_backup::{StoreOpenProgress, backup_database};
pub use schema::SCHEMA_VERSION;
pub use sqlite::usage_totals::register as register_sql_functions;
pub use sqlite::{
    HistoryScreen, PAUSE_STAMP_KEPT_META_PREFIX, PushSubscriptionRow, RunExpiry, SqliteStore,
    WRITER_EPOCH_META,
};
pub use tree_query::{
    TREE_PAGE_MAX, TreePage, TreeQuery, TreeUsage, UsageNode, tree_page_of, tree_usages_of,
};

/// The single write path, shared by everything that commits to one store.
///
/// [`Store::commit`] is atomic on its own. What it cannot make atomic is the
/// *build*: a commit assembled from values read out of the store - the next
/// inbox sequence, a memory record about to have one field changed - is stale
/// the moment another writer lands between the read and the commit, and the
/// build then writes that writer's decision back away. Anything of that shape
/// takes a [`Hold`] across both.
#[derive(Clone, Default)]
pub struct WriteGate(std::sync::Arc<parking_lot::Mutex<()>>);

impl WriteGate {
    pub fn new() -> Self {
        Self::default()
    }

    /// Block until nothing else is building a commit. Held for the lifetime
    /// of the returned value, which is passed to whatever needs the proof.
    pub fn hold(&self) -> Hold<'_> {
        Hold(self.0.lock())
    }

    /// The gate if nothing else holds it right now, without waiting.
    pub fn try_hold(&self) -> Option<Hold<'_>> {
        self.0.try_lock().map(Hold)
    }

    /// Whether anyone holds the gate right now; stale once read. For race
    /// tests that must know which side of the gate a read ran on.
    #[doc(hidden)]
    pub fn is_held(&self) -> bool {
        self.0.is_locked()
    }
}

impl std::fmt::Debug for WriteGate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("WriteGate")
    }
}

/// Proof that the holder is the only one building a commit right now. Taking
/// one while already holding one deadlocks: the gate is not reentrant.
pub struct Hold<'a>(
    #[expect(dead_code, reason = "held for its lifetime")] parking_lot::MutexGuard<'a, ()>,
);

impl std::fmt::Debug for Hold<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Hold")
    }
}

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("sqlite: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("serialization: {0}")]
    Serde(#[from] serde_json::Error),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("cannot back up {} before migration: {source}", database.display())]
    MigrationBackup {
        database: std::path::PathBuf,
        source: Box<StoreError>,
    },
    #[error("inbox sequence for {agent}: expected {expected}, got {got}")]
    InboxSequence {
        agent: AgentId,
        expected: u64,
        got: u64,
    },
    #[error("store schema version {found} is newer than supported {supported}")]
    SchemaTooNew { found: u32, supported: u32 },
    #[error("retention snapshot is {bytes} bytes, exceeding the {limit} byte memory limit")]
    RetentionSnapshotTooLarge { bytes: u64, limit: u64 },
    #[error("store is corrupt: {0}")]
    Corrupt(String),
    #[error(
        "event history expired within sequence range {first_seq}..={last_seq}; obtain a fresh state snapshot before resuming replay"
    )]
    HistoryExpired { first_seq: u64, last_seq: u64 },
    #[error("artifact bytes unavailable: no artifact directory configured")]
    NoArtifactDir,
    /// A repository alias that would break its invariants: a different
    /// canonical for a registered alias, or a chain of aliases.
    #[error("{0}")]
    AliasRefused(String),
    /// Engine session ownership evidence the store will not accept: an
    /// invalid record, or one that conflicts with the session's first owner.
    #[error("{0}")]
    OwnershipRefused(String),
}

impl StoreError {
    /// The disk refused the write: full, over quota, or failing. Nothing
    /// about the data is wrong, so the same commit can land once it recovers.
    pub fn is_unwritable(&self) -> bool {
        match self {
            Self::Sqlite(rusqlite::Error::SqliteFailure(e, _)) => matches!(
                e.code,
                rusqlite::ErrorCode::DiskFull | rusqlite::ErrorCode::SystemIoFailure
            ),
            Self::Io(e) => matches!(
                e.kind(),
                std::io::ErrorKind::StorageFull | std::io::ErrorKind::QuotaExceeded
            ),
            _ => false,
        }
    }

    /// Another connection or process held the database lock past the busy
    /// timeout (SQLITE_BUSY / SQLITE_LOCKED). Nothing about the data or the
    /// disk is wrong, and the same commit lands once the holder lets go.
    pub fn is_contended(&self) -> bool {
        match self {
            Self::Sqlite(rusqlite::Error::SqliteFailure(e, _)) => matches!(
                e.code,
                rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
            ),
            _ => false,
        }
    }
}

pub type Result<T> = std::result::Result<T, StoreError>;

/// A state mutation applied atomically with its events.
// Variants differ in size, but a mutation is built, moved once, and consumed.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq)]
pub enum Mutation {
    /// Explicitly created engine sessions; never inferred from agent history.
    RecordEngineSessionOwnership(EngineSessionOwnership),
    UpsertSchedule(Schedule),
    RecordScheduleOccurrence(ScheduleOccurrence),
    UpsertAgent(Agent),
    /// Insert a new agent with the subsystem it belongs to, if any. Fails on
    /// an existing id: the subsystem is fixed when the row is first written.
    CreateAgent {
        agent: Agent,
        subsystem: Option<String>,
    },
    UpsertTask(Task),
    /// `item.seq` must equal the agent's current last inbox seq plus one.
    DeliverInbox(InboxItem),
    SetLease(Lease),
    ClearLease(AgentId),
    PutSnapshot(InvocationSnapshot),
    PutResponsesSnapshot {
        snapshot: InvocationSnapshot,
        resolved_model: String,
    },
    PutInvocation(Invocation),
    PutInvocationWithReasoning {
        invocation: Invocation,
        reasoning: InvocationReasoning,
    },
    PutCheckpoint(Checkpoint),
    PutApproval(ApprovalRequest),
    /// Insert or replace a remembered approval decision. Revoking one is a
    /// put of the same rule carrying its revocation.
    PutApprovalRule(ApprovalRule),
    /// Keep a tool outcome under its idempotency key. The first write for a
    /// key wins: a repeat must replay, never overwrite.
    RecordToolOutcome(RecordedOutcome),
    /// Keep what a client's keyed submission created, in the same transaction
    /// as the creation. A second record under one key fails the whole commit:
    /// the duplicate creation it belongs to must not become durable.
    RecordSubmission(RecordedSubmission),
    PutMemory(MemoryRecord),
    /// Insert or replace a memory's admission. Its record must already be
    /// stored, earlier in the same commit or before it.
    PutMemoryAdmission(MemoryAdmission),
    /// Insert or replace a memory's stale mark. Its record must be stored.
    MarkMemoryStale(MemoryStaleMark),
    /// Drop a memory's stale mark; a memory with none is left as it is.
    ClearMemoryStale(MemoryId),
    /// Log a memory a turn withheld from its model. The first log for a
    /// memory in one holdout unit wins; a repeat is not an error.
    LogMemoryHoldout(MemoryHoldout),
    RecordMemoryFeedback(MemoryFeedback),
    RetractMemoryFeedback {
        id: MemoryFeedbackId,
        at: Timestamp,
        reason: String,
    },
    PutArtifact(Artifact),
    SetMeta {
        key: String,
        value: String,
    },
    DeleteMeta {
        key: String,
    },
    /// Insert a paired device, or replace its record and revocation. Never
    /// moves `last_seen_at`: that belongs to [`Mutation::TouchDevice`].
    PutDevice(DeviceRow),
    /// Stamp a device's last accepted hello. An unknown id fails the commit.
    TouchDevice {
        id: DeviceId,
        at: Timestamp,
    },
    /// Insert or replace a notification. A second notification under the
    /// same source and key fails the commit.
    PutNotification(Notification),
    /// Delete resolved notifications beyond the `keep` most recently updated.
    PruneResolvedNotifications {
        keep: usize,
    },
}

/// Evidence that Aether created a native session. Retained independently of agent history.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct EngineSessionOwnership {
    pub engine: String,
    pub session_id: String,
    pub agent_id: AgentId,
    /// Confirmed absolute native log paths. Empty when the adapter cannot identify them.
    pub log_paths: Vec<PathBuf>,
    pub created_at: Timestamp,
    /// Final owner state, captured only when history expiry deletes the agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expired_owner: Option<ExpiredEngineSessionOwner>,
}

/// Owner evidence preserved atomically with deletion of its agent history.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ExpiredEngineSessionOwner {
    pub status: AgentStatusKind,
    pub updated_at: Timestamp,
}

/// One paired remote device as the store keeps it. The store indexes the
/// lifecycle columns and carries `record` for the layer that enrolled it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceRow {
    pub id: DeviceId,
    pub created_at: Timestamp,
    pub revoked_at: Option<Timestamp>,
    /// Read-only here: written by [`Mutation::TouchDevice`] alone.
    pub last_seen_at: Option<Timestamp>,
    /// Name, role and public key, as the enrolling layer serialized them.
    pub record: serde_json::Value,
}

/// An event replayed into this store from another daemon's export. It keeps
/// the timestamp it had where it happened, so an imported run reads as it
/// ran; its id and sequence number are still this store's own.
#[derive(Debug, Clone, PartialEq)]
pub struct ImportedEvent {
    /// Minted by the importer, not the store, so an event's causation can be
    /// resolved to another event of the same import before either is
    /// written. `events.id` is UNIQUE: a collision fails, never silently
    /// overwrites.
    pub id: EventId,
    pub draft: EventDraft,
    pub at: Timestamp,
}

/// Events and mutations that must become durable together.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Commit {
    pub events: Vec<EventDraft>,
    pub mutations: Vec<Mutation>,
}

impl Commit {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn event(mut self, event: EventDraft) -> Self {
        self.events.push(event);
        self
    }

    pub fn mutate(mut self, mutation: Mutation) -> Self {
        self.mutations.push(mutation);
        self
    }

    pub fn push_event(&mut self, event: EventDraft) {
        self.events.push(event);
    }

    pub fn push_mutation(&mut self, mutation: Mutation) {
        self.mutations.push(mutation);
    }

    pub fn is_empty(&self) -> bool {
        self.events.is_empty() && self.mutations.is_empty()
    }
}

#[derive(Debug)]
pub enum ToolEventScope<'a> {
    Invocation(InvocationId),
    Calls(&'a [ToolCallId]),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EventFilter {
    /// The agent's own events and, unless `exclude_children`, its children's
    /// (`parent_agent_id`): a view of an agent follows the work it delegated.
    pub agent: Option<AgentId>,
    /// With `agent`, only what it emitted itself: what decides the agent's own
    /// state (its transcript tail, its calls, its failure streak) needs this.
    pub exclude_children: bool,
    pub task: Option<TaskId>,
    pub run: Option<RunId>,
    /// Dotted families such as `agent`, `tool`.
    pub families: Vec<String>,
    /// Exact types such as `task.completed`.
    pub types: Vec<String>,
    /// With `agent` and children included, the only types taken from the
    /// children; the agent's own events are unaffected. Empty takes every type.
    pub child_types: Vec<String>,
}

impl EventFilter {
    pub fn all() -> Self {
        Self::default()
    }

    pub fn for_agent(agent: AgentId) -> Self {
        Self {
            agent: Some(agent),
            ..Default::default()
        }
    }

    /// Only the events `agent` emitted itself, none of its children's.
    pub fn own_events(agent: AgentId) -> Self {
        Self {
            agent: Some(agent),
            exclude_children: true,
            ..Default::default()
        }
    }

    pub fn for_run(run: RunId) -> Self {
        Self {
            run: Some(run),
            ..Default::default()
        }
    }

    /// Whether an already-loaded event matches; used by live subscriptions.
    /// Must agree with the store's query for the same filter.
    pub fn matches(&self, event: &Event) -> bool {
        if let Some(a) = self.agent {
            let own = event.agent_id == Some(a);
            let child = !self.exclude_children
                && event.parent_agent_id == Some(a)
                && (self.child_types.is_empty()
                    || self.child_types.contains(&event.kind.type_name()));
            if !own && !child {
                return false;
            }
        }
        if let Some(t) = self.task
            && event.task_id != Some(t)
        {
            return false;
        }
        if let Some(r) = self.run
            && event.run != Some(r)
        {
            return false;
        }
        if !self.families.is_empty() && !self.families.iter().any(|f| *f == event.kind.family()) {
            return false;
        }
        if !self.types.is_empty() && !self.types.iter().any(|t| *t == event.kind.type_name()) {
            return false;
        }
        true
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AgentFilter {
    pub parent: Option<AgentId>,
    pub run: Option<RunId>,
    pub statuses: Vec<AgentStatusKind>,
    pub live_only: bool,
    /// Select agents with a token or cost budget before decoding their bodies.
    pub budgeted_only: bool,
    /// Leave out agents cleared from the view. Off by default so
    /// every internal walk - subtree, budget rollup, recovery - still sees
    /// them: archiving is a view filter, never a deletion.
    pub exclude_archived: bool,
}

/// One page of agents, and the cursor for the next when there is one.
#[derive(Debug, Clone, PartialEq)]
pub struct AgentPage {
    pub agents: Vec<Agent>,
    pub next_after: Option<AgentId>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactFilter {
    pub name: Option<String>,
    pub agent: Option<AgentId>,
    pub task: Option<TaskId>,
    /// Only artifacts that still have their bytes.
    pub with_bytes_only: bool,
    pub limit: usize,
}

impl Default for ArtifactFilter {
    fn default() -> Self {
        Self {
            name: None,
            agent: None,
            task: None,
            with_bytes_only: false,
            limit: 50,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TaskFilter {
    pub owner: Option<AgentId>,
    pub parent_task: Option<TaskId>,
    pub run: Option<RunId>,
    pub statuses: Vec<TaskStatusKind>,
}

/// Memory 2.0 rows, counted for `memory_migration_status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MemoryV2Counts {
    pub total: u64,
    /// With an admission row (V30).
    pub admitted: u64,
    /// Without one: read as active.
    pub implicit: u64,
    /// Admission rows still waiting for support.
    pub candidates: u64,
    /// Stale marks (V31).
    pub stale: u64,
    /// Rows in the holdout log (V31).
    pub held_out: u64,
}

/// A memory whose source may no longer say what it says. Retrieval demotes
/// it; nothing hides it.
#[derive(Debug, Clone, PartialEq)]
pub struct MemoryStaleMark {
    pub memory: MemoryId,
    pub reason: String,
    pub since: Timestamp,
    /// The commit whose tree stopped stating the memory's source, when a
    /// repository sweep set the mark; `None` for a mark set by hand.
    pub revision: Option<String>,
}

/// A memory a turn withheld from its model, so its lift can be measured as a
/// difference. `unit` is the task the draw was made for, or the agent with
/// none: each memory is held out once per unit.
#[derive(Debug, Clone, PartialEq)]
pub struct MemoryHoldout {
    pub memory: MemoryId,
    pub agent: AgentId,
    pub task: Option<TaskId>,
    pub at: Timestamp,
    /// The configured rate the draw was made at, in `0..=1`.
    pub rate: f32,
    /// The retrieval score the memory would have been injected with.
    pub score: f32,
}

impl MemoryHoldout {
    /// The task, or the agent when the turn had none.
    pub fn unit(&self) -> String {
        self.task
            .map_or_else(|| self.agent.to_string(), |task| task.to_string())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct MemoryQuery {
    /// Restrict authorship, independently of applicability scope.
    pub provenance_agent: Option<AgentId>,
    /// Restrict to memories this kind of recorder authored.
    pub recorded_by: Option<MemoryRecorder>,
    /// Memories visible to this scope: the exact scope plus global ones.
    pub scope: Option<MemoryScope>,
    /// Match `scope` exactly, without the global memories every scope sees.
    /// For asking what one scope holds - seeding and its retraction sweep -
    /// rather than what an agent in it can retrieve.
    pub exact_scope: bool,
    /// Also match every scope nested in `scope`: for a repository, the role
    /// scopes inside it. For the retraction sweep, which must reach notes
    /// whose whole role directory is gone.
    pub nested_scopes: bool,
    pub kinds: Vec<MemoryKind>,
    pub tags: Vec<String>,
    /// Full-text query over memory text and tags.
    pub text: Option<String>,
    /// Exact text match. Unlike `text` this is a keyed lookup, for asking
    /// whether one specific fact is already stored rather than searching.
    pub exact_text: Option<String>,
    pub include_superseded: bool,
    /// Include memories a person curated out. Off for anything a model sees.
    pub include_forgotten: bool,
    /// Select pending proposals instead of admitted memories. Never enabled for recall.
    pub proposed: bool,
    /// Include candidates still waiting for support. Never enabled for recall.
    pub include_candidates: bool,
    /// One record by id, for a browser showing a supersession chain.
    pub id: Option<MemoryId>,
    pub limit: usize,
}

impl Default for MemoryQuery {
    fn default() -> Self {
        Self {
            scope: None,
            provenance_agent: None,
            recorded_by: None,
            exact_scope: false,
            nested_scopes: false,
            kinds: Vec::new(),
            tags: Vec::new(),
            text: None,
            exact_text: None,
            include_superseded: false,
            include_forgotten: false,
            proposed: false,
            include_candidates: false,
            id: None,
            limit: 20,
        }
    }
}

/// Which notifications to read, newest first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotificationFilter {
    /// Empty takes every state.
    pub states: Vec<NotificationState>,
    pub source: Option<String>,
    pub limit: usize,
}

impl Default for NotificationFilter {
    fn default() -> Self {
        Self {
            states: Vec::new(),
            source: None,
            limit: 200,
        }
    }
}

/// What registering a repository alias moved, or a preview of it would.
#[derive(Debug, Clone, PartialEq)]
pub struct RepositoryAliasMove {
    pub counts: RepositoryAliasCounts,
    /// The alias was already registered to the same canonical id.
    pub existing: bool,
    /// The committed event; empty for a preview, or when nothing changed.
    pub events: Vec<Event>,
}

/// Private Responses replay state attached to a successful invocation.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct InvocationReasoning {
    pub snapshot_seq: u64,
    pub model: ModelRef,
    pub adapter: String,
    /// Each position is a count of the visible content blocks before the item.
    #[serde(deserialize_with = "read_reasoning_items")]
    pub items: Vec<(usize, ResponsesReasoningItem)>,
}

// Older rows can contain unfinished items that were accepted at write time.
fn read_reasoning_items<'de, D>(
    deserializer: D,
) -> std::result::Result<Vec<(usize, ResponsesReasoningItem)>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::Deserialize;
    let items = Vec::<(usize, serde_json::Value)>::deserialize(deserializer)?;
    items
        .into_iter()
        .filter(|(_, item)| {
            item["type"] != "reasoning" || !ResponsesReasoningItem::has_unfinished_status(item)
        })
        .map(|(at, item)| {
            ResponsesReasoningItem::new(item)
                .map(|item| (at, item))
                .ok_or_else(|| serde::de::Error::custom("invalid stored Responses reasoning item"))
        })
        .collect()
}

/// One transcript entry rebuilt from the `agent.message` events.
#[derive(Debug, Clone, PartialEq)]
pub struct TranscriptEntry {
    pub seq: u64,
    pub at: Timestamp,
    pub message: Message,
    pub invocation: Option<InvocationId>,
}

/// A payload lease. Dropping it leaves staged bytes for the next open to recover.
#[derive(Debug)]
pub struct StagedArtifact {
    pub path: PathBuf,
    pub(crate) staged: Option<(PathBuf, std::fs::File)>,
}

impl StagedArtifact {
    /// A payload without disk staging, for ephemeral stores.
    pub fn ready(path: PathBuf) -> Self {
        Self { path, staged: None }
    }
}

/// A streamed payload, optionally reusing an existing artifact's bytes.
#[derive(Debug)]
pub struct ImportedArtifact {
    pub path: PathBuf,
    pub size_bytes: u64,
    pub digest: String,
    pub shared_with: Option<ArtifactId>,
    pub publication: Option<StagedArtifact>,
}

/// A malformed stored record, preserved in place for diagnosis and repair.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RecordQuarantine {
    pub table: String,
    pub id: String,
    pub reason: String,
}

/// The storage contract. Synchronous by design: SQLite work is short and the
/// daemon wraps calls in blocking tasks where it matters.
pub trait Store: Send + Sync {
    /// Persisted notices for malformed records encountered during reads.
    fn quarantines(&self) -> Result<Vec<RecordQuarantine>> {
        Ok(Vec::new())
    }

    /// Explicit ownership evidence, including sessions whose agent history has expired.
    fn engine_session_ownerships(&self) -> Result<Vec<EngineSessionOwnership>>;

    /// Atomically expire an old completed run, preserving replay boundaries.
    /// The caller holds the runtime write gate and excludes in-flight work
    /// and resource holdings; the store checks durable dependencies itself.
    fn expire_run_history(
        &self,
        run: RunId,
        before: Timestamp,
        hold: &Hold<'_>,
    ) -> Result<RunExpiry>;

    /// The checks of [`Store::expire_run_history`] without the write gate or
    /// a write transaction: why `run` cannot expire yet, or that it may.
    fn screen_run_expiry(&self, run: RunId, before: Timestamp) -> Result<HistoryScreen>;

    /// [`Store::expire_run_history`] for a run `screen` found eligible, judging
    /// again only what was written since the screen.
    fn expire_screened_run(&self, screen: &HistoryScreen, hold: &Hold<'_>) -> Result<RunExpiry>;

    /// Copy durable state into an isolated ephemeral store for ordered expiry simulation.
    /// Mutating the returned store must never change source rows or payload files.
    fn retention_snapshot(&self) -> Result<Box<dyn Store>>;

    /// Read the same durable guards and payload counts without modifying history.
    fn preview_run_history(
        &self,
        run: RunId,
        before: Timestamp,
    ) -> Result<Option<aether_core::retention::RunRetentionPreview>>;

    /// Read pending cleanup journals and staged publications without recovery.
    fn pending_artifact_cleanup(&self) -> Result<aether_core::retention::PendingArtifactCleanup>;

    /// Apply events and mutations atomically. Returns the committed events
    /// with their sequence numbers, ids and timestamps assigned.
    fn commit(&self, commit: Commit) -> Result<Vec<Event>>;

    /// Replay a run from another daemon's export, atomically. Unlike
    /// [`Store::commit`] the events keep their original timestamps, so an
    /// imported run reads as it happened rather than as it arrived.
    fn import(&self, events: Vec<ImportedEvent>, mutations: Vec<Mutation>) -> Result<Vec<Event>>;

    fn last_seq(&self) -> Result<u64>;
    /// Commits applied to this store since the process opened it. A change
    /// counter, not a sequence: it moves for a mutation-only commit too, so a
    /// reader can tell "nothing has changed" from "no event was written".
    /// Never persisted; comparing values across processes means nothing.
    fn commits(&self) -> u64;
    /// Payload bytes committed since this process opened the store, by kind.
    fn write_stats(&self) -> aether_core::write_stats::WriteStats {
        aether_core::write_stats::WriteStats::default()
    }
    /// Return free pages to the filesystem, in short passes; the pages freed.
    fn reclaim_free_pages(&self) -> Result<u64> {
        Ok(0)
    }
    /// Events with `seq > after`, ascending, at most `limit`.
    fn events(&self, after: u64, limit: usize, filter: &EventFilter) -> Result<Vec<Event>>;
    /// When the agent itself last had an event recorded; `None` before its first.
    fn last_event_at(&self, agent: AgentId) -> Result<Option<Timestamp>> {
        let filter = EventFilter {
            agent: Some(agent),
            exclude_children: true,
            ..Default::default()
        };
        Ok(self.latest_events(1, &filter)?.first().map(|e| e.at))
    }
    fn event_by_id(&self, id: EventId) -> Result<Option<Event>>;
    fn event_by_seq(&self, seq: u64) -> Result<Option<Event>>;
    /// The most recent events matching the filter, newest first.
    fn latest_events(&self, limit: usize, filter: &EventFilter) -> Result<Vec<Event>>;
    /// Events with `seq < before`, newest first, at most `limit`.
    fn events_before(&self, before: u64, limit: usize, filter: &EventFilter) -> Result<Vec<Event>>;
    /// Requests and terminal outcomes for these calls, newest first, without a history window.
    fn tool_events(&self, agent: AgentId, scope: ToolEventScope<'_>) -> Result<Vec<Event>>;
    /// Latest notice or recovery for this exhausted model, regardless of intervening events.
    fn latest_exhaustion_incident(&self, agent: AgentId, model: &ModelRef)
    -> Result<Option<Event>>;
    /// The newest custom event with any of these names, without a history window.
    fn latest_custom_event(&self, names: &[&str]) -> Result<Option<Event>>;
    /// The newest custom event `agent` emitted itself under `name`, without a
    /// history window.
    fn latest_agent_custom_event(&self, agent: AgentId, name: &str) -> Result<Option<Event>>;

    fn schedule(&self, id: ScheduleId) -> Result<Option<Schedule>>;
    fn schedules(&self, target: Option<AgentId>) -> Result<Vec<Schedule>>;
    /// Active jobs due at or before the supplied UTC instant.
    fn due_schedules(&self, at: Timestamp, limit: usize) -> Result<Vec<Schedule>>;
    /// Latest delivery records first, bounded by the caller's page size.
    fn schedule_history(&self, id: ScheduleId, limit: usize) -> Result<Vec<ScheduleOccurrence>>;

    fn agent(&self, id: AgentId) -> Result<Option<Agent>>;
    fn agents(&self, filter: &AgentFilter) -> Result<Vec<Agent>>;
    /// One page of `filter`'s agents in id order, from just after `after`,
    /// at most `limit` of them. `filter.budgeted_only` is not supported.
    fn agents_page(
        &self,
        filter: &AgentFilter,
        after: Option<AgentId>,
        limit: usize,
    ) -> Result<AgentPage>;
    /// The subsystem an agent was created under; set once, by
    /// [`Mutation::CreateAgent`], and never changed.
    fn agent_subsystem(&self, id: AgentId) -> Result<Option<String>>;
    /// Whether `id` is `root` or one of its descendants; false when either is unknown.
    /// Same answer as `subtree_of(..).contains(&id)` without reading the fleet.
    fn is_descendant(&self, root: AgentId, id: AgentId) -> Result<bool>;
    /// `root` and every descendant of it; empty when `root` is unknown.
    fn subtree_ids(&self, root: AgentId) -> Result<BTreeSet<AgentId>>;
    /// The seq span of expired history whose events named `parent` as their
    /// parent: a child retention removed, perhaps with a run of its own.
    fn expired_child_span(&self, parent: AgentId) -> Result<Option<(u64, u64)>>;
    /// `root` and every descendant of it, decoded, in the order `agents` lists the
    /// whole fleet (`created_at`, then insertion); empty when `root` is unknown.
    fn subtree_agents(&self, root: AgentId) -> Result<Vec<Agent>>;
    /// The stored agents among `ids` plus every stored ancestor of them, in no
    /// particular order. Unknown ids and missing parents are skipped.
    fn ancestry(&self, ids: &[AgentId]) -> Result<Vec<Agent>>;
    /// Usage summed over every agent that is not an imported archive. The
    /// SQLite store reads it from one row its triggers keep as agents are written.
    fn fleet_usage(&self) -> Result<aether_core::model::Usage>;
    /// What `run`'s agents billed between them, how many there are and when
    /// the first was created; `None` for a run with no agent. The SQLite
    /// store reads its kept totals, never the agents' bodies.
    fn run_totals(&self, run: RunId) -> Result<Option<aether_core::budget::RunTotals>> {
        let agents = self.agents(&AgentFilter {
            run: Some(run),
            ..Default::default()
        })?;
        Ok(aether_core::budget::RunTotals::of(&agents))
    }
    /// The usage of each of `agents` the store holds, read by id; the SQLite
    /// store reads `agent_usage`, not the bodies. Unknown ids are left out.
    fn agent_usages(
        &self,
        agents: &[AgentId],
    ) -> Result<BTreeMap<AgentId, aether_core::model::Usage>> {
        let mut usages = BTreeMap::new();
        for id in agents {
            if let Some(agent) = self.agent(*id)? {
                usages.insert(*id, agent.stats.usage);
            }
        }
        Ok(usages)
    }
    /// One page of the agents a tree shows, filtered before any is decoded:
    /// on the first page the newest live agents in scope and the root, and on
    /// each page the newest agents older than `query.after`, `query.limit` of each.
    fn tree_page(&self, query: &TreeQuery) -> Result<TreePage> {
        tree_page_of(self.tree_scope(query)?, query)
    }
    /// The agents in `query`'s scope, unpaged: only for stores without
    /// [`Store::tree_page`] of their own, such as test doubles.
    fn tree_scope(&self, query: &TreeQuery) -> Result<Vec<Agent>> {
        let mut agents = match query.root {
            Some(root) => self.subtree_agents(root)?,
            None => self.agents(&AgentFilter {
                run: query.run,
                ..Default::default()
            })?,
        };
        agents.retain(|agent| query.selects(agent));
        Ok(agents)
    }
    /// `roots` and every agent below them, across runs, as a usage roll-up
    /// reads them; the SQLite store reads no body. Unknown roots are skipped.
    fn subtree_usages(&self, roots: &[AgentId]) -> Result<Vec<UsageNode>> {
        let mut nodes = Vec::new();
        let mut seen = BTreeSet::new();
        for root in roots {
            for agent in self.subtree_agents(*root)? {
                if seen.insert(agent.id) {
                    nodes.push(UsageNode::of(&agent));
                }
            }
        }
        Ok(nodes)
    }
    /// [`TreeUsage`] for each of `shown`, counting every agent below it or
    /// only those of `run`; the SQLite store reads its kept subtree totals by key.
    fn tree_usages(
        &self,
        shown: &[Agent],
        run: Option<RunId>,
    ) -> Result<BTreeMap<AgentId, TreeUsage>> {
        let ids: Vec<AgentId> = shown.iter().map(|agent| agent.id).collect();
        Ok(tree_usages_of(self.subtree_usages(&ids)?, shown, run))
    }
    /// Whether any agent, including archived and terminal agents, carries this repository scope.
    fn any_agent_in_repository(&self, repository: &str) -> Result<bool>;

    /// The id `repository`'s memory is kept under: the canonical id when it
    /// is a registered alias, else `repository` itself.
    fn resolve_repository(&self, repository: &str) -> Result<String>;
    /// Every registered repository alias, ordered by alias.
    fn repository_aliases(&self) -> Result<Vec<RepositoryAlias>>;
    /// What [`Store::alias_repository`] would move now, refused as it would
    /// be refused. Writes nothing.
    fn preview_repository_alias(&self, alias: &RepositoryAlias) -> Result<RepositoryAliasMove>;
    /// Register `alias` and rescope every memory filed under it to the
    /// canonical id, in one transaction with its event. Re-registering the
    /// same pair moves whatever was filed under the alias since; a different
    /// canonical, or a chain of aliases, is [`StoreError::AliasRefused`].
    fn alias_repository(
        &self,
        alias: &RepositoryAlias,
        by: aether_core::event::Actor,
        hold: &Hold<'_>,
    ) -> Result<RepositoryAliasMove>;

    fn task(&self, id: TaskId) -> Result<Option<Task>>;
    fn tasks(&self, filter: &TaskFilter) -> Result<Vec<Task>>;
    /// How many tasks have one of `statuses`, which is not empty. The SQLite
    /// store counts them by its status index, decoding none.
    fn count_tasks(&self, statuses: &[TaskStatusKind]) -> Result<u64> {
        assert!(!statuses.is_empty(), "a count names the statuses it counts");
        let tasks = self.tasks(&TaskFilter {
            statuses: statuses.to_vec(),
            ..Default::default()
        })?;
        Ok(tasks.len() as u64)
    }

    /// Inbox items with `seq > after`, ascending.
    fn inbox(&self, agent: AgentId, after: u64) -> Result<Vec<InboxItem>>;
    /// Inbox items with `after < seq <= up_to`, ascending. The SQLite store
    /// reads only those rows, however many come later.
    fn inbox_through(&self, agent: AgentId, after: u64, up_to: u64) -> Result<Vec<InboxItem>> {
        assert!(after <= up_to, "an inbox range runs forward");
        let mut items = self.inbox(agent, after)?;
        items.retain(|item| item.seq <= up_to);
        Ok(items)
    }
    fn inbox_last_seq(&self, agent: AgentId) -> Result<u64>;

    fn lease(&self, agent: AgentId) -> Result<Option<Lease>>;
    fn leases(&self) -> Result<Vec<Lease>>;

    fn snapshot(&self, id: SnapshotId) -> Result<Option<InvocationSnapshot>>;
    /// The memories each stored snapshot rendered, in the order of `ids`;
    /// ids with no stored snapshot are left out. Disk stores skip the messages.
    fn snapshot_memories(&self, ids: &[SnapshotId]) -> Result<Vec<SnapshotMemories>> {
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(snapshot) = self.snapshot(*id)? {
                out.push(SnapshotMemories::of(&snapshot));
            }
        }
        Ok(out)
    }
    /// The retrieval trace each stored snapshot recorded, in the order of
    /// `ids`; ids with no stored snapshot are left out. Disk stores skip the
    /// messages.
    fn snapshot_retrievals(
        &self,
        ids: &[SnapshotId],
    ) -> Result<Vec<(SnapshotId, Option<aether_core::memory_v2::RetrievalTrace>)>> {
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(snapshot) = self.snapshot(*id)? {
                out.push((snapshot.id, snapshot.memory_retrieval));
            }
        }
        Ok(out)
    }
    fn invocation(&self, id: InvocationId) -> Result<Option<Invocation>>;
    fn invocations_for_agent(&self, agent: AgentId) -> Result<Vec<Invocation>>;
    /// Private reasoning for retained transcript invocations since the last model switch.
    /// Required, so a wrapping store cannot silently turn replay off.
    fn invocation_reasoning(
        &self,
        agent: AgentId,
        link: &ModelRef,
        resolved_model: &str,
        adapter: &str,
        invocations: &[InvocationId],
    ) -> Result<Vec<(InvocationId, InvocationReasoning)>>;

    fn checkpoint(&self, id: CheckpointId) -> Result<Option<Checkpoint>>;
    fn latest_checkpoint(&self, agent: AgentId) -> Result<Option<Checkpoint>>;

    fn approval(&self, id: ApprovalId) -> Result<Option<ApprovalRequest>>;
    fn pending_approvals(&self) -> Result<Vec<ApprovalRequest>>;
    /// How many approvals wait on a decision; the SQLite store counts them by
    /// its state index, decoding none.
    fn count_pending_approvals(&self) -> Result<u64> {
        Ok(self.pending_approvals()?.len() as u64)
    }

    /// The outcome committed for `key` while driving `invocation`, if any.
    /// Scoped to the invocation and the call, so only a re-drive of that
    /// attempt replays: a re-drive reuses the recorded call id, while two
    /// identical calls in one response are two calls and both run.
    fn recorded_outcome(
        &self,
        agent: AgentId,
        invocation: InvocationId,
        call: ToolCallId,
        key: &IdempotencyKey,
    ) -> Result<Option<RecordedOutcome>>;

    /// What the client's keyed submission created, if this store has seen the
    /// key. Daemon-wide: the key is the whole identity.
    fn submission(&self, key: &IdempotencyKey) -> Result<Option<RecordedSubmission>>;

    /// How many receipts this store has recorded and which it has dropped.
    /// Read it *after* looking a key up, so a drop the lookup missed is in it.
    fn submission_ledger(&self) -> Result<SubmissionLedger>;

    fn approval_rule(&self, id: ApprovalRuleId) -> Result<Option<ApprovalRule>>;
    /// Remembered decisions, oldest first. Revoked ones only when asked for.
    fn approval_rules(&self, include_revoked: bool) -> Result<Vec<ApprovalRule>>;

    fn notification(&self, id: NotificationId) -> Result<Option<Notification>>;
    /// The notification `source` posted under `key`, if any.
    fn notification_by_key(&self, source: &str, key: &str) -> Result<Option<Notification>>;
    /// Newest first, at most `filter.limit`.
    fn notifications(&self, filter: &NotificationFilter) -> Result<Vec<Notification>>;

    fn device(&self, id: DeviceId) -> Result<Option<DeviceRow>>;
    /// Paired devices, oldest first. Revoked ones only when asked for.
    fn devices(&self, include_revoked: bool) -> Result<Vec<DeviceRow>>;

    /// Uncapped membership in this task's announced, stored snapshots.
    /// When supplied, `through` includes only snapshots created at or before it.
    fn memory_was_in_task_context(
        &self,
        memory: MemoryId,
        task: TaskId,
        through: Option<Timestamp>,
    ) -> Result<bool>;
    fn memory_feedback_record(&self, id: MemoryFeedbackId) -> Result<Option<MemoryFeedback>>;
    fn memory_feedback(&self, memory: MemoryId, limit: usize) -> Result<Vec<MemoryFeedback>>;
    /// [`FeedbackTally::of`] for each of `memories` that has counted feedback,
    /// in one read. A memory with none is absent.
    fn memory_feedback_tallies(
        &self,
        memories: &[MemoryId],
    ) -> Result<BTreeMap<MemoryId, FeedbackTally>>;

    fn memory(&self, id: MemoryId) -> Result<Option<MemoryRecord>>;
    fn memories(&self, query: &MemoryQuery) -> Result<Vec<MemoryRecord>>;
    /// `None` for a record admitted before admission was tracked.
    fn memory_admission(&self, id: MemoryId) -> Result<Option<MemoryAdmission>>;
    /// The stored admission of each of `memories` that has one.
    fn memory_admissions(
        &self,
        memories: &[MemoryId],
    ) -> Result<BTreeMap<MemoryId, MemoryAdmission>> {
        let mut found = BTreeMap::new();
        for id in memories {
            if let Some(admission) = self.memory_admission(*id)? {
                found.insert(*id, admission);
            }
        }
        Ok(found)
    }
    /// The stale mark of each of `memories` that has one, in one read.
    fn memory_stale_marks(
        &self,
        memories: &[MemoryId],
    ) -> Result<BTreeMap<MemoryId, MemoryStaleMark>>;
    /// Every logged holdout of `memory`, oldest first.
    fn memory_holdouts(&self, memory: MemoryId) -> Result<Vec<MemoryHoldout>>;
    /// How many memories stand where Memory 2.0 keeps them, for
    /// `memory_migration_status`. Disk stores count in SQL.
    fn memory_v2_counts(&self) -> Result<MemoryV2Counts> {
        let everything = |proposed| MemoryQuery {
            include_superseded: true,
            include_forgotten: true,
            include_candidates: true,
            proposed,
            limit: usize::MAX,
            ..Default::default()
        };
        let mut records = self.memories(&everything(false))?;
        records.extend(self.memories(&everything(true))?);
        let ids: Vec<MemoryId> = records.iter().map(|r| r.id).collect();
        let mut counts = MemoryV2Counts {
            total: ids.len() as u64,
            stale: self.memory_stale_marks(&ids)?.len() as u64,
            ..Default::default()
        };
        for id in ids {
            match self.memory_admission(id)? {
                Some(admission) => {
                    counts.admitted += 1;
                    counts.candidates += u64::from(
                        admission.state == aether_core::memory_admission::MemoryState::Candidate,
                    );
                }
                None => counts.implicit += 1,
            }
            counts.held_out += self.memory_holdouts(id)?.len() as u64;
        }
        debug_assert_eq!(counts.admitted + counts.implicit, counts.total);
        Ok(counts)
    }

    fn artifact(&self, id: ArtifactId) -> Result<Option<Artifact>>;
    fn artifacts_for_task(&self, task: TaskId) -> Result<Vec<Artifact>>;
    fn artifacts(&self, filter: &ArtifactFilter) -> Result<Vec<Artifact>>;
    /// An artifact with the same content that still has its bytes, so an
    /// identical output is stored once. The lookup does not reserve its bytes;
    /// callers coordinate eviction and publication through the reference commit.
    fn artifact_by_digest(&self, digest: &str) -> Result<Option<Artifact>>;
    /// Every artifact that still has bytes, oldest first. Retention reads it.
    fn live_artifacts(&self) -> Result<Vec<Artifact>>;
    /// Drop an artifact's bytes, keeping its record. Idempotent.
    /// Use the same external coordinator as shared-payload lookup/import and publication.
    fn evict_artifact_bytes(&self, id: ArtifactId) -> Result<()>;
    /// Remove an unpublished payload at this id's own path, only if no live row references it.
    /// The caller excludes publication and eviction while cleaning up.
    fn remove_unreferenced_artifact_bytes(&self, id: ArtifactId) -> Result<()>;
    /// Low-level direct write; publications use `stage_artifact_bytes` instead.
    fn write_artifact_bytes(&self, id: ArtifactId, bytes: &[u8]) -> Result<PathBuf>;
    /// Stage bytes and retain the lease through the row commit and promotion.
    fn stage_artifact_bytes(&self, id: ArtifactId, bytes: &[u8]) -> Result<StagedArtifact>;
    /// Promote only after the row commits. Failures leave the staged payload recoverable.
    fn finish_artifact_publication(&self, publication: &StagedArtifact) -> Result<()>;
    /// Import a file, preserving content deduplication. Disk stores stream the copy and hash.
    /// The caller excludes eviction through the subsequent artifact-record commit.
    fn import_artifact_file(
        &self,
        id: ArtifactId,
        source: &std::path::Path,
    ) -> Result<ImportedArtifact> {
        use sha2::Digest;
        let bytes = std::fs::read(source)?;
        let size_bytes = bytes.len() as u64;
        let digest = hex::encode(sha2::Sha256::digest(&bytes));
        if let Some(twin) = self.artifact_by_digest(&digest)?
            && let Some(path) = twin.path
            && self.artifact_bytes_exist(twin.id)?
        {
            return Ok(ImportedArtifact {
                path,
                size_bytes,
                digest,
                shared_with: Some(twin.id),
                publication: None,
            });
        }
        let publication = self.stage_artifact_bytes(id, &bytes)?;
        Ok(ImportedArtifact {
            path: publication.path.clone(),
            size_bytes,
            digest,
            shared_with: None,
            publication: Some(publication),
        })
    }
    fn read_artifact_bytes(&self, id: ArtifactId) -> Result<Option<Vec<u8>>>;
    /// Read a bounded byte range. Disk-backed stores should seek rather than load the payload.
    fn read_artifact_range(
        &self,
        id: ArtifactId,
        offset: u64,
        limit: usize,
    ) -> Result<Option<Vec<u8>>> {
        Ok(self.read_artifact_bytes(id)?.map(|bytes| {
            let start = usize::try_from(offset)
                .unwrap_or(usize::MAX)
                .min(bytes.len());
            bytes[start..start.saturating_add(limit).min(bytes.len())].to_vec()
        }))
    }
    /// Whether the payload is still there, without reading it. Records that
    /// share a digest share one payload, so a caller about to point a new
    /// record at it needs to know it has not just been swept.
    fn artifact_bytes_exist(&self, id: ArtifactId) -> Result<bool>;

    /// The agent's transcript after `after` seq, oldest first.
    fn transcript(&self, agent: AgentId, after: u64) -> Result<Vec<TranscriptEntry>>;

    fn meta(&self, key: &str) -> Result<Option<String>>;
    /// The value of each of `keys`, in order. The SQLite store reads them
    /// from one snapshot, so no commit lands between two of them.
    fn metas(&self, keys: &[String]) -> Result<Vec<Option<String>>> {
        keys.iter().map(|key| self.meta(key)).collect()
    }
    /// Each meta key that starts with `prefix`, with its value, in key order
    /// and from one snapshot.
    fn metas_with_prefix(&self, prefix: &str) -> Result<Vec<(String, String)>>;
    /// Stable id of this store, minted on first open.
    fn instance_id(&self) -> Result<String>;
}
