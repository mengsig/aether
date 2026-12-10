//! SQLite implementation of [`Store`].

use crate::{EventFilter, Result, StoreError, StoreOpenProgress, schema};
use aether_core::{
    event::{Event, EventDraft},
    id::{ArtifactId, EventId},
    memory::MemoryScope,
    time::Timestamp,
    tool::ApprovalDecision,
};
use parking_lot::{Mutex, MutexGuard};
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, params,
};
use serde::de::DeserializeOwned;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicU64;

mod agent_pages;
mod blobs;
mod change_watch;
mod checkpoint;
mod devices;
mod engine_sessions;
mod event_blobs;
mod event_queries;
pub(super) mod fleet_reads;
mod history_retention;
mod integrity;
mod invocation_reasoning;
mod quarantine;
mod read_pool;
mod tree_pages;
mod tree_usages;
pub(crate) mod usage_totals;
pub use history_retention::{HistoryScreen, PAUSE_STAMP_KEPT_META_PREFIX, RunExpiry};
mod ledger;
mod memories;
mod memory_feedback;
mod memory_retrieval;
mod memory_v2;
mod mutations;
mod notifications;
mod publication;
mod push_subscriptions;
pub use push_subscriptions::PushSubscriptionRow;
mod repository_aliases;
mod retention;
mod store;
mod vacuum;
mod write_tally;
mod writer_epoch;
pub use writer_epoch::WRITER_EPOCH_META;

/// Sorts, UNIONs and statement journals otherwise spill to unlinked files in
/// `/var/tmp`: tens of MB/s of disk churn (#57). Each is bounded by what its query reads.
const KEEP_TEMP_IN_MEMORY: &str = "PRAGMA temp_store = MEMORY;";

/// A SQLite-backed store. Writes share one connection, serialized by a mutex:
/// the daemon is the single writer. A file store reads on connections of their
/// own, one per concurrent read, and checkpoints its WAL on another, so no
/// read waits behind a commit or another read.
pub struct SqliteStore {
    conn: Mutex<Connection>,
    /// Read-only; `None` in memory, where reads share `conn`.
    reader: Option<read_pool::ReadPool>,
    checkpointer: Option<checkpoint::Checkpointer>,
    /// The database file, for work that opens a connection of its own; `None` in memory.
    path: Option<PathBuf>,
    artifact_dir: Option<PathBuf>,
    staging_dir: Option<PathBuf>,
    /// Artifact bytes for in-memory stores (tests, ephemeral runs).
    /// Payloads for a store with no directory, keyed by the same path
    /// string the record carries, so a shared blob resolves the same way.
    mem_artifacts: Mutex<BTreeMap<String, Vec<u8>>>,
    commits: AtomicU64,
    /// Rows written on `conn` while a history screen is open.
    changes: std::sync::Arc<change_watch::ChangeLog>,
    /// `conn`'s `PRAGMA data_version` when last read, which moves when any
    /// other connection commits: such writes are not in `changes`.
    data_version: std::sync::atomic::AtomicI64,
    /// Whole-table history guard passes, so tests can see where they run.
    guard_passes: AtomicU64,
    writes: write_tally::WriteLedger,
    /// Submissions recorded since the last size pass. Finding the overflow
    /// costs a scan of the table, so it is paid every
    /// `SUBMISSION_SIZE_PASS_EVERY` writes rather than on every one.
    submissions_since_size_pass: AtomicU64,
    /// Submission records kept whatever their age. Fixed at construction; a
    /// test opens a store with a cap it can actually reach.
    max_submissions: usize,
    /// Recorded submissions between size passes.
    size_pass_every: u64,
    /// The clock receipts are aged against; a test moves it past the window.
    retention_clock: Box<dyn Fn() -> Timestamp + Send + Sync>,
}

impl std::fmt::Debug for SqliteStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SqliteStore")
            .field("artifact_dir", &self.artifact_dir)
            .finish()
    }
}

impl SqliteStore {
    /// Sync committed WAL data even when other tasks still hold this store.
    /// `false` when a reader or a concurrent checkpoint held frames back; the WAL keeps them.
    pub fn sync(&self) -> Result<bool> {
        let (busy, frames, copied): (i64, i64, i64) =
            self.conn
                .lock()
                .query_row("PRAGMA wal_checkpoint(FULL)", [], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })?;
        Ok(busy == 0 && copied >= frames)
    }

    /// Open or create the database at `path`, storing artifact bytes in a
    /// sibling `artifacts/` directory.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_reported(path.as_ref(), checkpoint::INTERVAL, false, &|_| {})
    }

    /// Open a database and report startup progress. The caller must hold the
    /// daemon's exclusive store lock and own all SQLite access in this process.
    pub fn open_exclusive_with_progress(
        path: impl AsRef<Path>,
        progress: impl Fn(StoreOpenProgress),
    ) -> Result<Self> {
        Self::open_reported(path.as_ref(), checkpoint::INTERVAL, true, &progress)
    }

    #[cfg(test)]
    fn open_checkpointing(path: &Path, every: std::time::Duration) -> Result<Self> {
        Self::open_reported(path, every, false, &|_| {})
    }

    fn open_reported(
        path: &Path,
        every: std::time::Duration,
        exclusive: bool,
        progress: &impl Fn(StoreOpenProgress),
    ) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Self::open_database(path)?;
        let canonical_path = std::fs::canonicalize(path)?;
        let backup_path = if exclusive { &canonical_path } else { path };
        let backup =
            crate::migration_backup::before_migration(conn, backup_path, exclusive, progress)
                .map_err(|source| StoreError::MigrationBackup {
                    database: path.to_path_buf(),
                    source: Box::new(source),
                })?;
        let path = canonical_path.as_path();
        let conn = match backup.connection {
            Some(conn) => conn,
            None => Self::open_database(path)?,
        };
        let artifact_dir = path.parent().map(|p| p.join("artifacts"));
        if let Some(dir) = &artifact_dir {
            std::fs::create_dir_all(dir)?;
        }
        if let Some(version) = backup.from_version {
            progress(StoreOpenProgress::Migrating {
                from: version,
                to: schema::SCHEMA_VERSION,
            });
        }
        let mut store = Self::init(conn, artifact_dir)?;
        progress(StoreOpenProgress::Checking);
        store.finish_open(path, every)?;
        Ok(store)
    }

    fn open_database(path: &Path) -> Result<Connection> {
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        // No automatic checkpoint: it runs inside COMMIT. The checkpointer
        // started below does it, and `open` fails if that cannot start.
        conn.execute_batch(vacuum::REQUEST_INCREMENTAL)?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;
             PRAGMA wal_autocheckpoint = 0;",
        )?;
        conn.execute_batch(KEEP_TEMP_IN_MEMORY)?;
        debug_assert!(conn.is_autocommit());
        Ok(conn)
    }

    fn finish_open(&mut self, path: &Path, every: std::time::Duration) -> Result<()> {
        debug_assert!(path.is_absolute());
        debug_assert!(self.reader.is_none() && self.checkpointer.is_none());
        integrity::verify_memory_tables(&self.conn.lock())?;
        // Optional: a store that cannot be converted (a full disk) still
        // works, it just keeps its size; the next open tries again.
        if let Err(error) = vacuum::convert_to_incremental(&self.conn.lock(), path) {
            tracing::warn!(%error, "could not convert the store to incremental vacuum; it will not shrink until it is");
        }
        // Canonical database identity separates stores sharing an artifact directory.
        use sha2::Digest;
        self.staging_dir = self.artifact_dir.as_ref().map(|dir| {
            dir.join(".staging").join(hex::encode(sha2::Sha256::digest(
                path.as_os_str().as_encoded_bytes(),
            )))
        });
        if let Some(dir) = &self.staging_dir {
            let root = dir.parent().ok_or(StoreError::NoArtifactDir)?;
            for owned in [root, dir.as_path()] {
                std::fs::create_dir_all(owned)?;
                if !std::fs::symlink_metadata(owned)?.file_type().is_dir() {
                    return Err(StoreError::Corrupt(format!(
                        "artifact staging is not a directory: {}",
                        owned.display()
                    )));
                }
            }
        }
        self.recover_staged_blobs()?;
        self.retry_evicted_blobs()?;
        self.reader = Some(read_pool::ReadPool::open(path)?);
        self.path = Some(path.to_path_buf());
        self.checkpointer = Some(checkpoint::Checkpointer::start(
            path,
            every,
            self.changes.clone(),
        )?);
        Ok(())
    }

    /// An ephemeral store for tests and dry runs.
    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch("PRAGMA foreign_keys = ON;")?;
        conn.execute_batch(KEEP_TEMP_IN_MEMORY)?;
        Self::init(conn, None)
    }

    /// An ephemeral store whose submission cap a test can actually reach.
    /// The real cap is six figures; driving the size pass through `commit`
    /// otherwise means writing a hundred thousand records.
    #[cfg(test)]
    fn open_in_memory_capped(max_submissions: usize) -> Result<Self> {
        let mut store = Self::open_in_memory()?;
        store.max_submissions = max_submissions;
        Ok(store)
    }

    /// The same store with a receipt cap and a size-pass cadence a caller can
    /// reach: the defaults take a hundred thousand keyed commands to exercise.
    pub fn with_submission_limits(mut self, max_submissions: usize, size_pass_every: u64) -> Self {
        assert!(max_submissions > 0, "a store keeps at least one receipt");
        assert!(size_pass_every > 0, "the size pass runs on some write");
        self.max_submissions = max_submissions;
        self.size_pass_every = size_pass_every;
        self
    }

    /// The same store ageing receipts against `clock` instead of the wall
    /// clock, so a test can let the retention window pass without waiting.
    pub fn with_retention_clock(
        mut self,
        clock: impl Fn() -> Timestamp + Send + Sync + 'static,
    ) -> Self {
        self.retention_clock = Box::new(clock);
        self
    }

    fn init(mut conn: Connection, artifact_dir: Option<PathBuf>) -> Result<Self> {
        schema::migrate(&conn)?;
        conn.execute(
            "INSERT OR IGNORE INTO meta(key, value) VALUES ('instance_id', ?1)",
            [ulid::Ulid::generate().to_string()],
        )?;
        conn.execute(
            "INSERT OR IGNORE INTO meta(key, value) VALUES ('last_seq', '0')",
            [],
        )?;
        Self::refresh_writer_epoch(&conn)?;
        Self::ensure_submission_ledger(&conn)?;
        let changes = std::sync::Arc::new(change_watch::ChangeLog::default());
        change_watch::ChangeLog::install(&changes, &mut conn)?;
        let data_version = conn.query_row("PRAGMA data_version", [], |row| row.get(0))?;
        Ok(Self {
            conn: Mutex::new(conn),
            reader: None,
            checkpointer: None,
            path: None,
            artifact_dir,
            staging_dir: None,
            mem_artifacts: Mutex::new(BTreeMap::new()),
            commits: AtomicU64::new(0),
            changes,
            data_version: std::sync::atomic::AtomicI64::new(data_version),
            guard_passes: AtomicU64::new(0),
            writes: write_tally::WriteLedger::new(),
            submissions_since_size_pass: AtomicU64::new(0),
            max_submissions: aether_core::idempotency::MAX_SUBMISSIONS,
            size_pass_every: aether_core::idempotency::SUBMISSION_SIZE_PASS_EVERY,
            retention_clock: Box::new(aether_core::time::now),
        })
    }

    /// A connection for reads. Every commit is visible to it once `commit`
    /// returns; it never sees one in progress.
    pub(super) fn read_conn(&self) -> Result<ReadConn<'_>> {
        match &self.reader {
            Some(pool) => Ok(ReadConn::Pooled(pool.lease()?)),
            None => Ok(ReadConn::Shared(self.conn.lock())),
        }
    }

    /// The write connection. A wait for it this long is logged, so a slow
    /// request's log shows that it queued behind another write.
    pub(super) fn write_conn(&self) -> MutexGuard<'_, Connection> {
        if let Some(conn) = self.conn.try_lock() {
            return conn;
        }
        let started = std::time::Instant::now();
        let conn = self.conn.lock();
        let waited = started.elapsed();
        if waited >= read_pool::SLOW_WAIT {
            tracing::warn!(
                waited_ms = waited.as_millis() as u64,
                "a store write waited for the write connection: another write held it"
            );
        }
        conn
    }

    pub(super) fn read_one<T: DeserializeOwned>(&self, sql: &str, id: &str) -> Result<Option<T>> {
        let conn = self.read_conn()?;
        let body: Option<String> = conn.query_row(sql, [id], |r| r.get(0)).optional()?;
        body.map(|b| serde_json::from_str(&b).map_err(StoreError::from))
            .transpose()
    }

    pub(super) fn read_many<T: DeserializeOwned>(
        conn: &Connection,
        sql: &str,
        params: &[&dyn rusqlite::ToSql],
    ) -> Result<Vec<T>> {
        let mut stmt = conn.prepare(sql)?;
        let rows = stmt.query_map(params, |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for body in rows {
            out.push(serde_json::from_str(&body?)?);
        }
        Ok(out)
    }

    pub(super) fn artifact_path(&self, id: ArtifactId) -> Option<PathBuf> {
        self.artifact_dir.as_ref().map(|d| d.join(id.to_string()))
    }
}

/// A connection a read holds: its own from the pool, or in memory the one
/// connection every read and write shares.
pub(super) enum ReadConn<'a> {
    Pooled(read_pool::Lease<'a>),
    Shared(MutexGuard<'a, Connection>),
}

impl std::ops::Deref for ReadConn<'_> {
    type Target = Connection;

    fn deref(&self) -> &Connection {
        match self {
            Self::Pooled(lease) => lease,
            Self::Shared(guard) => guard,
        }
    }
}

impl std::ops::DerefMut for ReadConn<'_> {
    fn deref_mut(&mut self) -> &mut Connection {
        match self {
            Self::Pooled(lease) => lease,
            Self::Shared(guard) => guard,
        }
    }
}

/// Canonical text key for a memory scope, used for indexed lookups.
fn scope_key(scope: &MemoryScope) -> String {
    match scope {
        MemoryScope::Global => "global".into(),
        MemoryScope::Repository { id } => format!("repo:{id}"),
        MemoryScope::Role { role } => format!("role:{role}"),
        MemoryScope::Agent { id } => format!("agent:{id}"),
        // The id's length makes the id/role split unambiguous whatever the id
        // holds, and puts every role of one repository under one key prefix.
        MemoryScope::RepositoryRole { id, role } => {
            format!("{}{role}", repository_roles_prefix(id))
        }
        MemoryScope::Subtree { root } => format!("subtree:{root}"),
    }
}

/// The key prefix every `RepositoryRole` scope of repository `id` starts with.
fn repository_roles_prefix(id: &str) -> String {
    format!("repo_role:{}:{id}:", id.len())
}

/// The keys of the scopes nested in `scope`, as a half-open range: every key
/// starting with the prefix, and nothing else. `None` when nothing nests in it.
fn nested_scope_range(scope: &MemoryScope) -> Option<(String, String)> {
    let MemoryScope::Repository { id } = scope else {
        return None;
    };
    let prefix = repository_roles_prefix(id);
    // The prefix ends in `:`; the next byte up bounds everything under it.
    let upper = format!("{};", &prefix[..prefix.len() - 1]);
    Some((prefix, upper))
}

/// Escape a user query for FTS5 MATCH: quote each token so operators and
/// punctuation are treated as text.
fn fts_query(text: &str) -> String {
    text.split_whitespace()
        .map(|t| format!("\"{}\"", t.replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(" OR ")
}

impl SqliteStore {
    /// Insert drafts under gapless sequence numbers. A commit mints each id
    /// and stamps the current time; an import brings both, so it can resolve
    /// an event's causation to another event of the same import in one pass.
    /// `events.id` is UNIQUE, so a brought id that collides fails loudly.
    pub(super) fn write_events(
        tx: &Transaction<'_>,
        seq: &mut u64,
        drafts: impl IntoIterator<Item = (EventId, EventDraft, Timestamp)>,
        tally: &mut write_tally::WriteTally,
    ) -> Result<Vec<Event>> {
        let mut committed = Vec::new();
        for (id, draft, at) in drafts {
            *seq += 1;
            let event = Event::from_draft(draft, id, *seq, at);
            let (body, blob_bytes) = event_blobs::encode(tx, &event)?;
            tally.add(
                &write_tally::event_kind(&event.kind),
                body.len() + blob_bytes,
            );
            tx.execute(
                "INSERT INTO events(seq, id, at, type, family, agent_id, task_id, parent_agent_id, run, body)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                params![
                    event.seq as i64,
                    event.id.to_string(),
                    event.at.to_rfc3339(),
                    event.kind.type_name(),
                    event.kind.family(),
                    event.agent_id.map(|a| a.to_string()),
                    event.task_id.map(|t| t.to_string()),
                    event.parent_agent_id.map(|p| p.to_string()),
                    event.run.map(|r| r.to_string()),
                    body,
                ],
            )?;
            committed.push(event);
        }
        Ok(committed)
    }

    pub(super) fn last_seq_in(tx: &Transaction<'_>) -> Result<u64> {
        tx.query_row("SELECT value FROM meta WHERE key = 'last_seq'", [], |r| {
            r.get::<_, String>(0)
        })?
        .parse()
        .map_err(|_| StoreError::Corrupt("meta.last_seq is not a number".into()))
    }
}

// Fixed precision keeps textual index ordering identical to UTC ordering,
// including exact seconds and subsecond due times.
/// Fixed width and always UTC, so the `at` column sorts and compares as text.
fn submission_time(at: Timestamp) -> String {
    at.to_rfc3339_opts(chrono::SecondsFormat::Nanos, true)
}

fn schedule_time(at: Timestamp) -> String {
    at.to_rfc3339_opts(chrono::SecondsFormat::Nanos, true)
}

/// How a decision is spelled in the `decision` column. Explicit, because a
/// `Debug` rendering is not a storage format: renaming the variant would
/// silently change what is on disk.
fn decision_key(decision: ApprovalDecision) -> &'static str {
    match decision {
        ApprovalDecision::Approved => "approved",
        ApprovalDecision::Denied => "denied",
    }
}

/// The in-memory payload key a path names, if it is one.
fn memory_key(path: &std::path::Path) -> Option<&str> {
    path.to_str().filter(|p| p.starts_with("memory://"))
}

#[cfg(test)]
mod tests;
