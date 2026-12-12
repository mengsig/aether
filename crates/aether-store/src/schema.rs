//! SQLite schema and migrations.
//!
//! Every table stores the full record as JSON in `body` plus the columns
//! queries filter or sort on. The JSON is the source of truth for a row; the
//! columns are indexes.

use rusqlite::{Connection, OptionalExtension};

use crate::{Result, StoreError};

pub const SCHEMA_VERSION: u32 = 35;

const V1: &str = r#"
CREATE TABLE IF NOT EXISTS meta (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS events (
    seq             INTEGER PRIMARY KEY,
    id              TEXT NOT NULL UNIQUE,
    at              TEXT NOT NULL,
    type            TEXT NOT NULL,
    family          TEXT NOT NULL,
    agent_id        TEXT,
    task_id         TEXT,
    parent_agent_id TEXT,
    run             TEXT,
    body            TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS events_agent ON events(agent_id, seq);
CREATE INDEX IF NOT EXISTS events_parent ON events(parent_agent_id, seq);
CREATE INDEX IF NOT EXISTS events_task ON events(task_id, seq);
CREATE INDEX IF NOT EXISTS events_run ON events(run, seq);
CREATE INDEX IF NOT EXISTS events_type ON events(type, seq);

CREATE TABLE IF NOT EXISTS agents (
    id         TEXT PRIMARY KEY,
    parent     TEXT,
    role       TEXT NOT NULL,
    status     TEXT NOT NULL,
    run        TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    body       TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS agents_parent ON agents(parent);
CREATE INDEX IF NOT EXISTS agents_status ON agents(status);
CREATE INDEX IF NOT EXISTS agents_run ON agents(run);

CREATE TABLE IF NOT EXISTS tasks (
    id          TEXT PRIMARY KEY,
    owner       TEXT,
    parent_task TEXT,
    status      TEXT NOT NULL,
    run         TEXT NOT NULL,
    created_at  TEXT NOT NULL,
    updated_at  TEXT NOT NULL,
    body        TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS tasks_owner ON tasks(owner);
CREATE INDEX IF NOT EXISTS tasks_status ON tasks(status);
CREATE INDEX IF NOT EXISTS tasks_parent ON tasks(parent_task);

CREATE TABLE IF NOT EXISTS inbox (
    id           TEXT PRIMARY KEY,
    agent_id     TEXT NOT NULL,
    seq          INTEGER NOT NULL,
    kind         TEXT NOT NULL,
    delivered_at TEXT NOT NULL,
    body         TEXT NOT NULL,
    UNIQUE(agent_id, seq)
);

CREATE TABLE IF NOT EXISTS leases (
    agent_id   TEXT PRIMARY KEY,
    holder     TEXT NOT NULL,
    expires_at TEXT NOT NULL,
    body       TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS snapshots (
    id         TEXT PRIMARY KEY,
    agent_id   TEXT NOT NULL,
    turn       INTEGER NOT NULL,
    created_at TEXT NOT NULL,
    body       TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS snapshots_agent ON snapshots(agent_id, turn);

CREATE TABLE IF NOT EXISTS invocations (
    id          TEXT PRIMARY KEY,
    snapshot_id TEXT NOT NULL,
    agent_id    TEXT NOT NULL,
    turn        INTEGER NOT NULL,
    started_at  TEXT NOT NULL,
    body        TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS invocations_agent ON invocations(agent_id, turn);

CREATE TABLE IF NOT EXISTS checkpoints (
    id         TEXT PRIMARY KEY,
    agent_id   TEXT NOT NULL,
    version    INTEGER NOT NULL,
    created_at TEXT NOT NULL,
    body       TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS checkpoints_agent ON checkpoints(agent_id, version);

CREATE TABLE IF NOT EXISTS approvals (
    id           TEXT PRIMARY KEY,
    agent_id     TEXT NOT NULL,
    call_id      TEXT NOT NULL,
    state        TEXT NOT NULL,
    requested_at TEXT NOT NULL,
    body         TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS approvals_state ON approvals(state, requested_at);

CREATE TABLE IF NOT EXISTS memories (
    id            TEXT PRIMARY KEY,
    scope         TEXT NOT NULL,
    kind          TEXT NOT NULL,
    text          TEXT NOT NULL,
    tags          TEXT NOT NULL,
    importance    REAL NOT NULL,
    superseded_by TEXT,
    created_at    TEXT NOT NULL,
    body          TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS memories_scope ON memories(scope, superseded_by);

CREATE VIRTUAL TABLE IF NOT EXISTS memories_fts USING fts5(
    text, tags, content='memories', content_rowid='rowid'
);
CREATE TRIGGER IF NOT EXISTS memories_ai AFTER INSERT ON memories BEGIN
    INSERT INTO memories_fts(rowid, text, tags) VALUES (new.rowid, new.text, new.tags);
END;
CREATE TRIGGER IF NOT EXISTS memories_ad AFTER DELETE ON memories BEGIN
    INSERT INTO memories_fts(memories_fts, rowid, text, tags) VALUES ('delete', old.rowid, old.text, old.tags);
END;
CREATE TRIGGER IF NOT EXISTS memories_au AFTER UPDATE ON memories BEGIN
    INSERT INTO memories_fts(memories_fts, rowid, text, tags) VALUES ('delete', old.rowid, old.text, old.tags);
    INSERT INTO memories_fts(rowid, text, tags) VALUES (new.rowid, new.text, new.tags);
END;

CREATE TABLE IF NOT EXISTS artifacts (
    id         TEXT PRIMARY KEY,
    agent_id   TEXT,
    task_id    TEXT,
    created_at TEXT NOT NULL,
    body       TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS artifacts_task ON artifacts(task_id);
"#;

const V2: &str = r#"
CREATE TABLE IF NOT EXISTS approval_rules (
    id         TEXT PRIMARY KEY,
    decision   TEXT NOT NULL,
    revoked    INTEGER NOT NULL,
    created_at TEXT NOT NULL,
    body       TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS approval_rules_active ON approval_rules(revoked, created_at);
"#;

const V3: &str = r#"
CREATE TABLE IF NOT EXISTS tool_outcomes (
    agent_id TEXT NOT NULL,
    key      TEXT NOT NULL,
    call_id  TEXT NOT NULL,
    tool     TEXT NOT NULL,
    at       TEXT NOT NULL,
    body     TEXT NOT NULL,
    PRIMARY KEY (agent_id, key)
);
"#;

const V4: &str = r#"
ALTER TABLE artifacts ADD COLUMN digest TEXT;
ALTER TABLE artifacts ADD COLUMN evicted INTEGER NOT NULL DEFAULT 0;
CREATE INDEX IF NOT EXISTS artifacts_digest ON artifacts(digest);
CREATE INDEX IF NOT EXISTS artifacts_live ON artifacts(evicted, created_at);
CREATE INDEX IF NOT EXISTS artifacts_agent ON artifacts(agent_id, created_at);
"#;

// A replay record is scoped to one invocation, so the V3 rows - keyed by
// agent alone - would memoize a live agent's calls forever. They are a
// replay cache, not history: dropping them is the fix.
const V5: &str = r#"
DROP TABLE IF EXISTS tool_outcomes;
CREATE TABLE tool_outcomes (
    agent_id      TEXT NOT NULL,
    invocation_id TEXT NOT NULL,
    key           TEXT NOT NULL,
    call_id       TEXT NOT NULL,
    tool          TEXT NOT NULL,
    at            TEXT NOT NULL,
    body          TEXT NOT NULL,
    PRIMARY KEY (agent_id, invocation_id, key)
);
"#;

// Two identical calls in one model response are two deliberate calls, so the
// call id belongs in the record's identity: without it the second replays
// the first's outcome when their approvals settle in separate rounds. Same
// reasoning as V5 - it is a replay cache, so it is dropped, not migrated.
const V6: &str = r#"
DROP TABLE IF EXISTS tool_outcomes;
CREATE TABLE tool_outcomes (
    agent_id      TEXT NOT NULL,
    invocation_id TEXT NOT NULL,
    call_id       TEXT NOT NULL,
    key           TEXT NOT NULL,
    tool          TEXT NOT NULL,
    at            TEXT NOT NULL,
    body          TEXT NOT NULL,
    PRIMARY KEY (agent_id, invocation_id, call_id, key)
);
"#;

// Curation: a person pins a memory in front of the model or forgets it. Both
// are projections of the record body, indexed because retrieval filters on
// them on every turn.
const V7: &str = r#"
ALTER TABLE memories ADD COLUMN pinned INTEGER NOT NULL DEFAULT 0;
ALTER TABLE memories ADD COLUMN forgotten_at TEXT;
CREATE INDEX IF NOT EXISTS memories_live ON memories(scope, forgotten_at, superseded_by);
"#;

// Two things. The index answers "is this exact note already stored in this
// scope?", which is how seeding stays idempotent past one page of memories.
// The data migration re-derives repository scope ids: a store written before
// this carries whatever userinfo the `origin` remote had, and stripping it is
// not something SQL can express - see `normalize_repository_scopes`.
const V8: &str = r#"
CREATE INDEX IF NOT EXISTS memories_text ON memories(scope, text);
"#;

/// The statements that take the schema from version N-1 to N.
// Older runtimes must not ignore durable cancellation intent and dispatch
// descendants whose cancellation has not finished.
const V9: &str = r#"
INSERT OR IGNORE INTO meta(key, value) VALUES ('runtime.pending_cancellations', '{}');
"#;

// A recurring delivery and its next due time commit together. The unique
// occurrence key rejects accidental replay instead of replacing history.
const V10: &str = r#"
CREATE TABLE IF NOT EXISTS schedules (
    id TEXT PRIMARY KEY,
    target TEXT NOT NULL,
    next_due TEXT,
    body TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS schedules_due ON schedules(next_due) WHERE next_due IS NOT NULL;
CREATE INDEX IF NOT EXISTS schedules_target ON schedules(target, id);
CREATE TABLE IF NOT EXISTS schedule_occurrences (
    schedule TEXT NOT NULL REFERENCES schedules(id),
    due TEXT NOT NULL,
    body TEXT NOT NULL,
    PRIMARY KEY(schedule, due)
);
"#;

// Client-supplied idempotency keys on the commands that create work.
// `key` is the primary key and the insert is a plain INSERT: a second
// record under one key is a duplicate creation the transaction must roll back,
// never a row to overwrite. Retention sweeps on the `(at, key)` index, which
// covers both passes: a range delete by age, and an oldest-first delete of the
// overflow that reads only as many entries as it removes.
const V11: &str = r#"
CREATE TABLE IF NOT EXISTS submissions (
    key         TEXT PRIMARY KEY,
    fingerprint TEXT NOT NULL,
    at          TEXT NOT NULL,
    body        TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS submissions_at ON submissions(at, key);
"#;

// Spawn schedules have no target, so `target` turns nullable: SQLite needs a
// table rebuild for that; the renames repoint the occurrences' foreign key.
const V12: &str = r#"
CREATE TABLE schedules_v12 (
    id TEXT PRIMARY KEY,
    target TEXT,
    next_due TEXT,
    body TEXT NOT NULL
);
INSERT INTO schedules_v12(id, target, next_due, body)
    SELECT id, target, next_due, body FROM schedules;
CREATE TABLE schedule_occurrences_v12 (
    schedule TEXT NOT NULL REFERENCES schedules_v12(id),
    due TEXT NOT NULL,
    body TEXT NOT NULL,
    PRIMARY KEY(schedule, due)
);
INSERT INTO schedule_occurrences_v12(schedule, due, body)
    SELECT schedule, due, body FROM schedule_occurrences;
DROP TABLE schedule_occurrences;
DROP TABLE schedules;
ALTER TABLE schedules_v12 RENAME TO schedules;
ALTER TABLE schedule_occurrences_v12 RENAME TO schedule_occurrences;
CREATE INDEX schedules_due ON schedules(next_due) WHERE next_due IS NOT NULL;
CREATE INDEX schedules_target ON schedules(target, id);
"#;

// Payload-free spans let filtered replay distinguish expired history from an
// empty result. Empty identity columns represent events with no such identity.
const V13: &str = r#"
CREATE TABLE expired_event_spans (
    run TEXT NOT NULL,
    agent_id TEXT NOT NULL,
    parent_agent_id TEXT NOT NULL,
    task_id TEXT NOT NULL,
    type TEXT NOT NULL,
    family TEXT NOT NULL,
    first_seq INTEGER NOT NULL CHECK(first_seq > 0),
    last_seq INTEGER NOT NULL CHECK(last_seq >= first_seq),
    PRIMARY KEY(run, agent_id, parent_agent_id, task_id, type)
);
CREATE INDEX expired_events_agent ON expired_event_spans(agent_id, last_seq);
CREATE INDEX expired_events_parent ON expired_event_spans(parent_agent_id, last_seq);
CREATE INDEX expired_events_task ON expired_event_spans(task_id, last_seq);
CREATE INDEX expired_events_sequence ON expired_event_spans(last_seq);
"#;

// An agent's latest event of one type (the scheduler asks several per tick)
// otherwise walks `events_type` through every agent's events of that type.
const V14: &str = r#"
CREATE INDEX events_agent_type ON events(agent_id, type, seq);
"#;

const V15: &str = r#"
CREATE INDEX artifacts_live_path ON artifacts(json_extract(body, '$.path')) WHERE evicted = 0;
ALTER TABLE artifacts ADD COLUMN unlink_pending INTEGER NOT NULL DEFAULT 0;
UPDATE artifacts SET unlink_pending = 1 WHERE evicted = 1;
CREATE INDEX artifacts_unlink_pending ON artifacts(id) WHERE unlink_pending = 1;
CREATE TRIGGER artifacts_insert_evicted AFTER INSERT ON artifacts WHEN NEW.evicted = 1
BEGIN
    UPDATE artifacts SET unlink_pending = 1 WHERE id = NEW.id;
END;
CREATE TRIGGER artifacts_mark_evicted AFTER UPDATE OF evicted ON artifacts
WHEN NEW.evicted = 1 AND OLD.evicted = 0
BEGIN
    UPDATE artifacts SET unlink_pending = 1 WHERE id = NEW.id;
END;
"#;

// Web Push subscriptions, one per paired device. The body is opaque here.
const V16: &str = r#"
CREATE TABLE push_subscriptions (
    device     TEXT PRIMARY KEY,
    updated_at TEXT NOT NULL,
    body       TEXT NOT NULL
);
"#;

// Paired remote devices. `last_seen_at` is the one field outside `body`:
// every device hello stamps it, and must not race a rename of the record.
const V17: &str = r#"
CREATE TABLE devices (
    id           TEXT PRIMARY KEY,
    created_at   TEXT NOT NULL,
    revoked_at   TEXT,
    last_seen_at TEXT,
    body         TEXT NOT NULL
);
CREATE INDEX devices_created ON devices(created_at, id);
"#;

// Receipts are numbered as recorded (`SubmissionLedger`). Rows from before
// the ledger keep 0: no horizon was ever issued below them.
const V18: &str = r#"
ALTER TABLE submissions ADD COLUMN ordinal INTEGER NOT NULL DEFAULT 0;
"#;

// No table changes. Record bodies may now hold `image_ref` content blocks,
// which a binary before this cannot read: the version alone keeps it out.
const V19: &str = "";

// An old repository name and the id its memory now lives under. One hop by
// construction: the store refuses an alias of an alias, or of one's canonical.
const V20: &str = r#"
CREATE TABLE repository_aliases (
    alias      TEXT PRIMARY KEY,
    canonical  TEXT NOT NULL CHECK(canonical <> alias),
    created_at TEXT NOT NULL,
    body       TEXT NOT NULL
);
CREATE INDEX repository_aliases_canonical ON repository_aliases(canonical);
"#;

const V21: &str = r#"
ALTER TABLE memories ADD COLUMN proposed INTEGER NOT NULL DEFAULT 0 CHECK (proposed IN (0, 1));
CREATE INDEX memories_proposals ON memories(scope, proposed, superseded_by, forgotten_at);
"#;

const V22: &str = r#"
CREATE TABLE memory_feedback (
    id           TEXT PRIMARY KEY,
    memory_id    TEXT NOT NULL,
    task_id      TEXT NOT NULL,
    verdict      TEXT NOT NULL CHECK (verdict IN ('helped','hurt','neutral')),
    evidence     TEXT NOT NULL CHECK (evidence IN ('operator','review','outcome')),
    created_at   TEXT NOT NULL,
    retracted_at TEXT,
    body         TEXT NOT NULL
);
CREATE INDEX memory_feedback_memory_created ON memory_feedback(memory_id, created_at);
CREATE INDEX memory_feedback_ranked ON memory_feedback(memory_id, task_id, created_at DESC, id DESC, verdict)
    WHERE retracted_at IS NULL AND evidence IN ('operator','review');
"#;

// Agent and task lists sort by creation: these indexes stream them in order,
// whole or per run, instead of sorting bodies (a sort past ~2 MB spills to disk).
const V23: &str = r#"
CREATE INDEX agents_created ON agents(created_at);
CREATE INDEX tasks_created ON tasks(created_at);
DROP INDEX IF EXISTS agents_run;
CREATE INDEX agents_run_created ON agents(run, created_at);
CREATE INDEX tasks_run_created ON tasks(run, created_at);
"#;

// No foreign key: ownership must outlive the agent and run history.
const V24: &str = r#"
CREATE TABLE engine_session_ownership (
    engine     TEXT NOT NULL,
    session_id TEXT NOT NULL,
    body       TEXT NOT NULL,
    PRIMARY KEY (engine, session_id)
);
"#;

// Lease renewals and memory admission events were committed without a run,
// which pinned the run against history retention. Give those agent events the
// run their agent belongs to, in the column and in the stored body.
const V25: &str = r#"
UPDATE events
SET run = (SELECT agents.run FROM agents WHERE agents.id = events.agent_id),
    body = json_set(events.body, '$.run',
                    (SELECT agents.run FROM agents WHERE agents.id = events.agent_id))
WHERE run IS NULL
  AND type IN ('lease.renewed', 'memory.candidate', 'memory.accepted',
               'memory.rejected', 'memory.superseded')
  AND agent_id IN (SELECT id FROM agents);
"#;

// The notification center. A poster's key names one notification per source,
// so a repost updates it. Idempotent, so a store whose stamp was rewound
// replays it.
const V26: &str = r#"
CREATE TABLE IF NOT EXISTS notifications (
    id         TEXT PRIMARY KEY,
    source     TEXT NOT NULL,
    key        TEXT,
    state      TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    body       TEXT NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS notifications_key ON notifications(source, key) WHERE key IS NOT NULL;
CREATE INDEX IF NOT EXISTS notifications_state ON notifications(state);
"#;

// Large strings inside event bodies (tool output, long messages) move out of
// the hot events table into compressed, content-addressed blobs: an output
// recorded twice is stored once. Deleting an event releases its references,
// and a blob goes with its last one, so history expiry needs no extra step.
const V27: &str = r#"
CREATE TABLE IF NOT EXISTS event_blobs (
    digest TEXT PRIMARY KEY,
    size   INTEGER NOT NULL,
    data   BLOB NOT NULL
);
CREATE TABLE IF NOT EXISTS event_blob_refs (
    seq    INTEGER NOT NULL,
    digest TEXT NOT NULL,
    PRIMARY KEY (seq, digest)
);
CREATE INDEX IF NOT EXISTS event_blob_refs_digest ON event_blob_refs(digest);
CREATE TRIGGER IF NOT EXISTS events_release_blobs AFTER DELETE ON events BEGIN
    DELETE FROM event_blob_refs WHERE seq = old.seq;
END;
CREATE TRIGGER IF NOT EXISTS event_blob_refs_collect AFTER DELETE ON event_blob_refs BEGIN
    DELETE FROM event_blobs WHERE digest = old.digest
        AND NOT EXISTS (SELECT 1 FROM event_blob_refs WHERE digest = old.digest);
END;
"#;

// History retention asks whether a run's agents hold a pending approval, and
// without this index every such question read the whole approvals table.
const V28: &str = r#"
CREATE INDEX IF NOT EXISTS approvals_agent ON approvals(agent_id);
"#;

// The subsystem an agent belongs to, written once by the insert
// that creates the row and refused on any later change; the column itself is
// added by `add_missing_column`, as a rewound stamp replays this block. Plus
// the indexes the protocol 26 read models scan: agent pages and spend per run.
const V29: &str = r#"
CREATE TRIGGER IF NOT EXISTS agents_subsystem_fixed
BEFORE UPDATE OF subsystem ON agents
WHEN old.subsystem IS NOT new.subsystem
BEGIN
    SELECT RAISE(ABORT, 'agents.subsystem is set once, at creation');
END;
CREATE INDEX IF NOT EXISTS agents_run_id ON agents(run, id);
CREATE INDEX IF NOT EXISTS events_run_type ON events(run, type, seq);
"#;

// Memory admission: tier, candidate or active, supporting tasks, verification
// and refs, one row per memory. Every memory stored before it is backfilled as
// active by `backfill_memory_admission`; the record rows are not touched.
const V30: &str = r#"
CREATE TABLE IF NOT EXISTS memory_admission (
    memory_id TEXT PRIMARY KEY,
    state     TEXT NOT NULL CHECK (state IN ('candidate', 'active')),
    tier      TEXT NOT NULL,
    body      TEXT NOT NULL
);
"#;

// Retrieval: a stale mark per memory whose source may have moved on, and a
// log of every injection a turn withheld as the holdout arm, once per memory
// and task (or agent). Additive: no existing row is read or rewritten.
const V31: &str = r#"
CREATE TABLE IF NOT EXISTS memory_stale (
    memory_id TEXT PRIMARY KEY,
    reason    TEXT NOT NULL,
    since     TEXT NOT NULL,
    revision  TEXT
);
CREATE TABLE IF NOT EXISTS memory_holdouts (
    seq       INTEGER PRIMARY KEY AUTOINCREMENT,
    memory_id TEXT NOT NULL,
    agent_id  TEXT NOT NULL,
    task_id   TEXT,
    unit      TEXT NOT NULL,
    at        TEXT NOT NULL,
    rate      REAL NOT NULL CHECK (rate >= 0 AND rate <= 1),
    score     REAL NOT NULL,
    UNIQUE (unit, memory_id)
);
CREATE INDEX IF NOT EXISTS memory_holdouts_memory ON memory_holdouts(memory_id, seq);
"#;

// Memory 2.0 on the wire (docs/memory/MEMORY-V2.md) needs no table: export
// and import compare ids and bodies, and the retrieval trace lives in the
// snapshot body. The slot ships empty so the numbering stays fixed; the
// stamp still moves, so opening a V31 store takes its pre-migration backup.
const V32: &str = "";

// Each agent's usage beside its row, and per scope (the fleet, `''`, each
// run, and for each agent's subtree `tree:<agent>` over every run and
// `tree:<agent>:<run>` within each) one row of totals, kept by triggers on
// every write: `status`, a run summary and a tree's roll-up read rows by key
// instead of agents' bodies. `agent_tree` holds each agent's ancestors by
// parent link, itself included, up to the first parent not stored.
// `agent_usage` holds an agent only when `aether_counted_usage`
// (sqlite/usage_totals.rs) decodes its body, as a whole-agent read does; the
// fleet's totals leave imported agents out. Plus `agents.archived` (added by
// `add_missing_column`) and the indexes `get_tree` pages by, `(status, id)`
// in place of `(status)`. Idempotent: a replay over a rewound stamp rebuilds it.
const V33: &str = r#"
CREATE TABLE IF NOT EXISTS agent_usage (
    agent_id              TEXT PRIMARY KEY,
    run                   TEXT NOT NULL,
    imported              INTEGER NOT NULL,
    created_at            TEXT NOT NULL,
    input_tokens          INTEGER NOT NULL,
    output_tokens         INTEGER NOT NULL,
    cache_read_tokens     INTEGER NOT NULL,
    cache_write_tokens    INTEGER NOT NULL,
    cache_write_1h_tokens INTEGER NOT NULL,
    reasoning_tokens      INTEGER,
    cost_usd              REAL NOT NULL,
    estimated_cost_usd    REAL,
    cost_gap              TEXT,
    cost_basis            TEXT NOT NULL,
    figure                INTEGER NOT NULL
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS agent_usage_run ON agent_usage(run, created_at);
CREATE TABLE IF NOT EXISTS usage_totals (
    scope                   TEXT PRIMARY KEY,
    members                 INTEGER NOT NULL,
    input_tokens            INTEGER NOT NULL,
    output_tokens           INTEGER NOT NULL,
    cache_read_tokens       INTEGER NOT NULL,
    cache_write_tokens      INTEGER NOT NULL,
    cache_write_1h_tokens   INTEGER NOT NULL,
    reasoning_members       INTEGER NOT NULL,
    reasoning_tokens        INTEGER NOT NULL,
    cost_usd                REAL NOT NULL,
    estimated_members       INTEGER NOT NULL,
    estimated_cost_usd      REAL NOT NULL,
    gap_unreported          INTEGER NOT NULL,
    gap_unpriced            INTEGER NOT NULL,
    gap_interrupted         INTEGER NOT NULL,
    gap_mixed               INTEGER NOT NULL,
    gap_unknown             INTEGER NOT NULL,
    basis_unknown           INTEGER NOT NULL,
    basis_list_price        INTEGER NOT NULL,
    basis_provider_reported INTEGER NOT NULL,
    basis_mixed             INTEGER NOT NULL
) WITHOUT ROWID;
CREATE TRIGGER IF NOT EXISTS usage_totals_added AFTER INSERT ON agent_usage BEGIN
    INSERT INTO usage_totals(scope, members, input_tokens, output_tokens, cache_read_tokens,
        cache_write_tokens, cache_write_1h_tokens, reasoning_members, reasoning_tokens,
        cost_usd, estimated_members, estimated_cost_usd, gap_unreported, gap_unpriced,
        gap_interrupted, gap_mixed, gap_unknown, basis_unknown, basis_list_price,
        basis_provider_reported, basis_mixed)
    SELECT scope, 1, new.input_tokens, new.output_tokens, new.cache_read_tokens,
        new.cache_write_tokens, new.cache_write_1h_tokens, new.reasoning_tokens IS NOT NULL,
        COALESCE(new.reasoning_tokens, 0), new.cost_usd, new.estimated_cost_usd IS NOT NULL,
        COALESCE(new.estimated_cost_usd, 0.0), new.cost_gap IS 'unreported',
        new.cost_gap IS 'unpriced', new.cost_gap IS 'interrupted', new.cost_gap IS 'mixed',
        new.cost_gap IS 'unknown', new.figure AND new.cost_basis = 'unknown',
        new.figure AND new.cost_basis = 'list_price',
        new.figure AND new.cost_basis = 'provider_reported',
        new.figure AND new.cost_basis = 'mixed'
    FROM (SELECT new.run AS scope UNION ALL SELECT '' WHERE NOT new.imported
        UNION ALL SELECT 'tree:' || t.ancestor || ':' || new.run
        FROM agent_tree t WHERE t.descendant = new.agent_id
        UNION ALL SELECT 'tree:' || t.ancestor
        FROM agent_tree t WHERE t.descendant = new.agent_id) WHERE true
    ON CONFLICT(scope) DO UPDATE SET
        members = members + 1,
        input_tokens = input_tokens + excluded.input_tokens,
        output_tokens = output_tokens + excluded.output_tokens,
        cache_read_tokens = cache_read_tokens + excluded.cache_read_tokens,
        cache_write_tokens = cache_write_tokens + excluded.cache_write_tokens,
        cache_write_1h_tokens = cache_write_1h_tokens + excluded.cache_write_1h_tokens,
        reasoning_members = reasoning_members + excluded.reasoning_members,
        reasoning_tokens = reasoning_tokens + excluded.reasoning_tokens,
        cost_usd = cost_usd + excluded.cost_usd,
        estimated_members = estimated_members + excluded.estimated_members,
        estimated_cost_usd = estimated_cost_usd + excluded.estimated_cost_usd,
        gap_unreported = gap_unreported + excluded.gap_unreported,
        gap_unpriced = gap_unpriced + excluded.gap_unpriced,
        gap_interrupted = gap_interrupted + excluded.gap_interrupted,
        gap_mixed = gap_mixed + excluded.gap_mixed,
        gap_unknown = gap_unknown + excluded.gap_unknown,
        basis_unknown = basis_unknown + excluded.basis_unknown,
        basis_list_price = basis_list_price + excluded.basis_list_price,
        basis_provider_reported = basis_provider_reported + excluded.basis_provider_reported,
        basis_mixed = basis_mixed + excluded.basis_mixed;
END;
CREATE TRIGGER IF NOT EXISTS usage_totals_removed AFTER DELETE ON agent_usage BEGIN
    UPDATE usage_totals SET
        members = members - 1,
        input_tokens = input_tokens - old.input_tokens,
        output_tokens = output_tokens - old.output_tokens,
        cache_read_tokens = cache_read_tokens - old.cache_read_tokens,
        cache_write_tokens = cache_write_tokens - old.cache_write_tokens,
        cache_write_1h_tokens = cache_write_1h_tokens - old.cache_write_1h_tokens,
        reasoning_members = reasoning_members - (old.reasoning_tokens IS NOT NULL),
        reasoning_tokens = reasoning_tokens - COALESCE(old.reasoning_tokens, 0),
        cost_usd = cost_usd - old.cost_usd,
        estimated_members = estimated_members - (old.estimated_cost_usd IS NOT NULL),
        estimated_cost_usd = estimated_cost_usd - COALESCE(old.estimated_cost_usd, 0.0),
        gap_unreported = gap_unreported - (old.cost_gap IS 'unreported'),
        gap_unpriced = gap_unpriced - (old.cost_gap IS 'unpriced'),
        gap_interrupted = gap_interrupted - (old.cost_gap IS 'interrupted'),
        gap_mixed = gap_mixed - (old.cost_gap IS 'mixed'),
        gap_unknown = gap_unknown - (old.cost_gap IS 'unknown'),
        basis_unknown = basis_unknown - (old.figure AND old.cost_basis = 'unknown'),
        basis_list_price = basis_list_price - (old.figure AND old.cost_basis = 'list_price'),
        basis_provider_reported = basis_provider_reported
            - (old.figure AND old.cost_basis = 'provider_reported'),
        basis_mixed = basis_mixed - (old.figure AND old.cost_basis = 'mixed')
    WHERE scope IN (SELECT old.run UNION ALL SELECT '' WHERE NOT old.imported
        UNION ALL SELECT 'tree:' || t.ancestor || ':' || old.run
        FROM agent_tree t WHERE t.descendant = old.agent_id
        UNION ALL SELECT 'tree:' || t.ancestor
        FROM agent_tree t WHERE t.descendant = old.agent_id);
    -- An emptied scope goes, so no rounding left in its sums outlives its members.
    DELETE FROM usage_totals WHERE members = 0 AND scope IN (SELECT old.run UNION ALL SELECT ''
        UNION ALL SELECT 'tree:' || t.ancestor || ':' || old.run
        FROM agent_tree t WHERE t.descendant = old.agent_id
        UNION ALL SELECT 'tree:' || t.ancestor
        FROM agent_tree t WHERE t.descendant = old.agent_id);
END;
CREATE TRIGGER IF NOT EXISTS agent_usage_inserted AFTER INSERT ON agents BEGIN
    INSERT INTO agent_usage
    SELECT new.id, new.run, new.status = 'imported', new.created_at,
        json_extract(u, '$.input_tokens'), json_extract(u, '$.output_tokens'),
        json_extract(u, '$.cache_read_tokens'), json_extract(u, '$.cache_write_tokens'),
        json_extract(u, '$.cache_write_1h_tokens'), json_extract(u, '$.reasoning_tokens'),
        json_extract(u, '$.cost_usd'), json_extract(u, '$.estimated_cost_usd'),
        json_extract(u, '$.cost_gap'), json_extract(u, '$.cost_basis'),
        json_extract(u, '$.figure')
    FROM (SELECT aether_counted_usage(new.id, new.body) AS u) WHERE u IS NOT NULL;
END;
CREATE TRIGGER IF NOT EXISTS agent_usage_updated
AFTER UPDATE OF id, status, run, created_at, body ON agents BEGIN
    DELETE FROM agent_usage WHERE agent_id = old.id;
    INSERT INTO agent_usage
    SELECT new.id, new.run, new.status = 'imported', new.created_at,
        json_extract(u, '$.input_tokens'), json_extract(u, '$.output_tokens'),
        json_extract(u, '$.cache_read_tokens'), json_extract(u, '$.cache_write_tokens'),
        json_extract(u, '$.cache_write_1h_tokens'), json_extract(u, '$.reasoning_tokens'),
        json_extract(u, '$.cost_usd'), json_extract(u, '$.estimated_cost_usd'),
        json_extract(u, '$.cost_gap'), json_extract(u, '$.cost_basis'),
        json_extract(u, '$.figure')
    FROM (SELECT aether_counted_usage(new.id, new.body) AS u) WHERE u IS NOT NULL;
END;
CREATE TRIGGER IF NOT EXISTS agent_usage_deleted AFTER DELETE ON agents BEGIN
    DELETE FROM agent_usage WHERE agent_id = old.id;
END;
CREATE TABLE IF NOT EXISTS agent_tree (
    ancestor   TEXT NOT NULL,
    descendant TEXT NOT NULL,
    PRIMARY KEY (ancestor, descendant)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS agent_tree_descendant ON agent_tree(descendant);
-- NOT EXISTS, not OR IGNORE: an agent upsert's ABORT overrides a trigger's
-- conflict clause, and a parent cycle repeats a pair.
CREATE TRIGGER IF NOT EXISTS agent_tree_inserted AFTER INSERT ON agents BEGIN
    INSERT INTO agent_tree(ancestor, descendant)
    SELECT up.ancestor, down.descendant
    FROM (SELECT new.id AS ancestor
          UNION SELECT t.ancestor FROM agent_tree t WHERE t.descendant = new.parent) AS up,
         (SELECT new.id AS descendant
          UNION SELECT t.descendant FROM agents c JOIN agent_tree t ON t.ancestor = c.id
          WHERE c.parent = new.id) AS down
    WHERE NOT EXISTS (SELECT 1 FROM agent_tree e
                      WHERE e.ancestor = up.ancestor AND e.descendant = down.descendant);
END;
CREATE TRIGGER IF NOT EXISTS agent_tree_moved AFTER UPDATE OF parent ON agents
WHEN old.parent IS NOT new.parent BEGIN
    DELETE FROM agent_tree
    WHERE descendant IN (SELECT descendant FROM agent_tree WHERE ancestor = new.id)
      AND ancestor NOT IN (SELECT descendant FROM agent_tree WHERE ancestor = new.id);
    INSERT INTO agent_tree(ancestor, descendant)
    SELECT up.ancestor, down.descendant
    FROM (SELECT t.ancestor FROM agent_tree t WHERE t.descendant = new.parent) AS up,
         (SELECT t.descendant FROM agent_tree t WHERE t.ancestor = new.id) AS down
    WHERE NOT EXISTS (SELECT 1 FROM agent_tree e
                      WHERE e.ancestor = up.ancestor AND e.descendant = down.descendant);
END;
CREATE TRIGGER IF NOT EXISTS agent_tree_deleted AFTER DELETE ON agents BEGIN
    DELETE FROM agent_tree
    WHERE ancestor IN (SELECT ancestor FROM agent_tree WHERE descendant = old.id)
      AND descendant IN (SELECT descendant FROM agent_tree WHERE ancestor = old.id);
END;
CREATE TRIGGER IF NOT EXISTS agent_tree_added AFTER INSERT ON agent_tree BEGIN
    INSERT INTO usage_totals(scope, members, input_tokens, output_tokens, cache_read_tokens,
        cache_write_tokens, cache_write_1h_tokens, reasoning_members, reasoning_tokens,
        cost_usd, estimated_members, estimated_cost_usd, gap_unreported, gap_unpriced,
        gap_interrupted, gap_mixed, gap_unknown, basis_unknown, basis_list_price,
        basis_provider_reported, basis_mixed)
    SELECT 'tree:' || new.ancestor || CASE WHEN s.by_run THEN ':' || u.run ELSE '' END,
        1, u.input_tokens, u.output_tokens,
        u.cache_read_tokens, u.cache_write_tokens, u.cache_write_1h_tokens,
        u.reasoning_tokens IS NOT NULL, COALESCE(u.reasoning_tokens, 0), u.cost_usd,
        u.estimated_cost_usd IS NOT NULL, COALESCE(u.estimated_cost_usd, 0.0),
        u.cost_gap IS 'unreported', u.cost_gap IS 'unpriced', u.cost_gap IS 'interrupted',
        u.cost_gap IS 'mixed', u.cost_gap IS 'unknown', u.figure AND u.cost_basis = 'unknown',
        u.figure AND u.cost_basis = 'list_price',
        u.figure AND u.cost_basis = 'provider_reported',
        u.figure AND u.cost_basis = 'mixed'
    FROM agent_usage u CROSS JOIN (SELECT 1 AS by_run UNION ALL SELECT 0) s
    WHERE u.agent_id = new.descendant
    ON CONFLICT(scope) DO UPDATE SET
        members = members + 1,
        input_tokens = input_tokens + excluded.input_tokens,
        output_tokens = output_tokens + excluded.output_tokens,
        cache_read_tokens = cache_read_tokens + excluded.cache_read_tokens,
        cache_write_tokens = cache_write_tokens + excluded.cache_write_tokens,
        cache_write_1h_tokens = cache_write_1h_tokens + excluded.cache_write_1h_tokens,
        reasoning_members = reasoning_members + excluded.reasoning_members,
        reasoning_tokens = reasoning_tokens + excluded.reasoning_tokens,
        cost_usd = cost_usd + excluded.cost_usd,
        estimated_members = estimated_members + excluded.estimated_members,
        estimated_cost_usd = estimated_cost_usd + excluded.estimated_cost_usd,
        gap_unreported = gap_unreported + excluded.gap_unreported,
        gap_unpriced = gap_unpriced + excluded.gap_unpriced,
        gap_interrupted = gap_interrupted + excluded.gap_interrupted,
        gap_mixed = gap_mixed + excluded.gap_mixed,
        gap_unknown = gap_unknown + excluded.gap_unknown,
        basis_unknown = basis_unknown + excluded.basis_unknown,
        basis_list_price = basis_list_price + excluded.basis_list_price,
        basis_provider_reported = basis_provider_reported + excluded.basis_provider_reported,
        basis_mixed = basis_mixed + excluded.basis_mixed;
END;
CREATE TRIGGER IF NOT EXISTS agent_tree_removed AFTER DELETE ON agent_tree BEGIN
    UPDATE usage_totals SET
        members = usage_totals.members - 1,
        input_tokens = usage_totals.input_tokens - u.input_tokens,
        output_tokens = usage_totals.output_tokens - u.output_tokens,
        cache_read_tokens = usage_totals.cache_read_tokens - u.cache_read_tokens,
        cache_write_tokens = usage_totals.cache_write_tokens - u.cache_write_tokens,
        cache_write_1h_tokens = usage_totals.cache_write_1h_tokens - u.cache_write_1h_tokens,
        reasoning_members = usage_totals.reasoning_members - (u.reasoning_tokens IS NOT NULL),
        reasoning_tokens = usage_totals.reasoning_tokens - COALESCE(u.reasoning_tokens, 0),
        cost_usd = usage_totals.cost_usd - u.cost_usd,
        estimated_members = usage_totals.estimated_members - (u.estimated_cost_usd IS NOT NULL),
        estimated_cost_usd = usage_totals.estimated_cost_usd - COALESCE(u.estimated_cost_usd, 0.0),
        gap_unreported = usage_totals.gap_unreported - (u.cost_gap IS 'unreported'),
        gap_unpriced = usage_totals.gap_unpriced - (u.cost_gap IS 'unpriced'),
        gap_interrupted = usage_totals.gap_interrupted - (u.cost_gap IS 'interrupted'),
        gap_mixed = usage_totals.gap_mixed - (u.cost_gap IS 'mixed'),
        gap_unknown = usage_totals.gap_unknown - (u.cost_gap IS 'unknown'),
        basis_unknown = usage_totals.basis_unknown - (u.figure AND u.cost_basis = 'unknown'),
        basis_list_price = usage_totals.basis_list_price - (u.figure AND u.cost_basis = 'list_price'),
        basis_provider_reported = usage_totals.basis_provider_reported
            - (u.figure AND u.cost_basis = 'provider_reported'),
        basis_mixed = usage_totals.basis_mixed - (u.figure AND u.cost_basis = 'mixed')
    FROM agent_usage u
    WHERE u.agent_id = old.descendant
      AND usage_totals.scope IN ('tree:' || old.ancestor || ':' || u.run, 'tree:' || old.ancestor);
    DELETE FROM usage_totals WHERE members = 0 AND scope IN (
        SELECT 'tree:' || old.ancestor || ':' || u.run FROM agent_usage u
        WHERE u.agent_id = old.descendant
        UNION ALL SELECT 'tree:' || old.ancestor);
END;
DELETE FROM agent_usage;
DELETE FROM usage_totals;
DELETE FROM agent_tree;
WITH RECURSIVE up(ancestor, descendant) AS (
    SELECT id, id FROM agents
    UNION
    SELECT p.id, up.descendant FROM up
    JOIN agents c ON c.id = up.ancestor JOIN agents p ON p.id = c.parent
)
INSERT OR IGNORE INTO agent_tree(ancestor, descendant) SELECT ancestor, descendant FROM up;
INSERT INTO agent_usage
SELECT id, run, status = 'imported', created_at,
    json_extract(u, '$.input_tokens'), json_extract(u, '$.output_tokens'),
    json_extract(u, '$.cache_read_tokens'), json_extract(u, '$.cache_write_tokens'),
    json_extract(u, '$.cache_write_1h_tokens'), json_extract(u, '$.reasoning_tokens'),
    json_extract(u, '$.cost_usd'), json_extract(u, '$.estimated_cost_usd'),
    json_extract(u, '$.cost_gap'), json_extract(u, '$.cost_basis'),
    json_extract(u, '$.figure')
FROM (SELECT id, run, status, created_at, aether_counted_usage(id, body) AS u FROM agents)
WHERE u IS NOT NULL;
UPDATE agents SET archived = 1
WHERE archived = 0 AND json_valid(body) AND json_extract(body, '$.archived') = 1;
CREATE INDEX IF NOT EXISTS agents_archived_id ON agents(archived, id);
CREATE INDEX IF NOT EXISTS agents_run_archived_id ON agents(run, archived, id);
DROP INDEX IF EXISTS agents_status;
CREATE INDEX IF NOT EXISTS agents_status_id ON agents(status, id);
"#;

// Reads that used to scan a whole table on a large store (#549). An agent's
// child events of one type walked every event of that type; the retention
// guards read every invocation and snapshot body once per run judged.
// `json_valid` keeps one malformed snapshot body from failing the index (#552).
const V34: &str = r#"
CREATE INDEX IF NOT EXISTS events_parent_type ON events(parent_agent_id, type, seq);
CREATE INDEX IF NOT EXISTS invocations_snapshot ON invocations(snapshot_id);
CREATE INDEX IF NOT EXISTS snapshots_task
    ON snapshots(CASE WHEN json_valid(body) THEN json_extract(body, '$.task_id') END);
"#;

// Keep the damage guard off the task index's shared NULL key.
const V35: &str = r#"
CREATE INDEX IF NOT EXISTS snapshots_malformed
    ON snapshots(json_valid(body)) WHERE json_valid(body)=0;
"#;

const MIGRATIONS: [&str; SCHEMA_VERSION as usize] = [
    V1, V2, V3, V4, V5, V6, V7, V8, V9, V10, V11, V12, V13, V14, V15, V16, V17, V18, V19, V20, V21,
    V22, V23, V24, V25, V26, V27, V28, V29, V30, V31, V32, V33, V34, V35,
];

/// Rewrites that SQL cannot express, run in the same transaction as the
/// schema block for the version they belong to.
/// Schema changes a block cannot state idempotently, run before the block.
fn schema_migration(tx: &Connection, to: u32) -> Result<()> {
    match to {
        29 => add_missing_column(tx, "agents", "subsystem", "TEXT"),
        33 => add_missing_column(tx, "agents", "archived", "INTEGER NOT NULL DEFAULT 0"),
        _ => Ok(()),
    }
}

/// `ALTER TABLE … ADD COLUMN`, skipped when a replayed upgrade already added it.
fn add_missing_column(tx: &Connection, table: &str, column: &str, kind: &str) -> Result<()> {
    let identifier =
        |name: &str| !name.is_empty() && name.bytes().all(|b| b.is_ascii_lowercase() || b == b'_');
    assert!(
        identifier(table) && identifier(column),
        "names are fixed in this file"
    );
    let present: bool = tx.query_row(
        &format!("SELECT EXISTS(SELECT 1 FROM pragma_table_info('{table}') WHERE name = ?1)"),
        [column],
        |row| row.get(0),
    )?;
    if !present {
        tx.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {column} {kind};"))?;
    }
    Ok(())
}

fn data_migration(tx: &Connection, to: u32) -> Result<()> {
    match to {
        8 => normalize_repository_scopes(tx),
        30 => backfill_memory_admission(tx),
        _ => Ok(()),
    }
}

/// Re-derive every stored repository scope id through
/// [`aether_core::repository::normalize_id`], so a credential that reached
/// the store as part of an `origin` URL does not survive the upgrade.
///
/// Rows whose id is already normal are left untouched. The event log is
/// append-only and is deliberately not rewritten: history is not editable,
/// which is why the derivation itself had to be fixed.
///
/// A row whose body will not parse is skipped and warned about, memories and
/// agents alike: it is already unreadable to everything that loads it, and
/// failing the whole migration on one leaves no way past it.
fn normalize_repository_scopes(tx: &Connection) -> Result<()> {
    let mut memories: Vec<(String, String)> = Vec::new();
    {
        let mut stmt = tx.prepare("SELECT id, body FROM memories WHERE scope LIKE 'repo:%'")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        for row in rows {
            memories.push(row?);
        }
    }
    for (id, body) in memories {
        let Ok(mut value) = serde_json::from_str::<serde_json::Value>(&body) else {
            tracing::warn!(memory = %id, "memory body is not JSON; left as it is");
            continue;
        };
        let Some(raw) = value.pointer("/scope/id").and_then(|v| v.as_str()) else {
            continue;
        };
        let Some(normal) = aether_core::repository::normalize_id(raw) else {
            continue;
        };
        if normal == raw {
            continue;
        }
        value["scope"]["id"] = serde_json::Value::String(normal.clone());
        tx.execute(
            "UPDATE memories SET scope = ?1, body = ?2 WHERE id = ?3",
            rusqlite::params![format!("repo:{normal}"), value.to_string(), id],
        )?;
    }

    let mut agents: Vec<(String, String)> = Vec::new();
    {
        let mut stmt = tx.prepare("SELECT id, body FROM agents")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        for row in rows {
            agents.push(row?);
        }
    }
    for (id, body) in agents {
        let Ok(mut value) = serde_json::from_str::<serde_json::Value>(&body) else {
            tracing::warn!(agent = %id, "agent body is not JSON; left as it is");
            continue;
        };
        let Some(raw) = value.pointer("/scope/repository").and_then(|v| v.as_str()) else {
            continue;
        };
        let Some(normal) = aether_core::repository::normalize_id(raw) else {
            continue;
        };
        if normal == raw {
            continue;
        }
        value["scope"]["repository"] = serde_json::Value::String(normal);
        tx.execute(
            "UPDATE agents SET body = ?1 WHERE id = ?2",
            rusqlite::params![value.to_string(), id],
        )?;
    }
    Ok(())
}

/// Give every memory without an admission row the one it always had: active,
/// its tier, verification and refs read from the record. A replay keeps the
/// rows already there. An unreadable body is skipped, as in V8: nothing can
/// load that record, and a record with no row is read as active anyway.
fn backfill_memory_admission(tx: &Connection) -> Result<()> {
    use aether_core::memory::MemoryRecord;
    use aether_core::memory_admission::{MemoryAdmission, MemoryState};
    let mut pending: Vec<(String, String)> = Vec::new();
    {
        let mut stmt = tx.prepare(
            "SELECT m.id, m.body FROM memories m
             WHERE NOT EXISTS (SELECT 1 FROM memory_admission a WHERE a.memory_id = m.id)",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        for row in rows {
            pending.push(row?);
        }
    }
    for (id, body) in pending {
        let record = serde_json::from_str::<MemoryRecord>(&body).ok();
        let Some(record) = record.filter(|r| r.id.to_string() == id) else {
            tracing::warn!(memory = %id, "memory body is unreadable; admission left implicit");
            continue;
        };
        let admission = MemoryAdmission::derived(&record, MemoryState::Active);
        tx.execute(
            "INSERT INTO memory_admission(memory_id, state, tier, body) VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params![
                id,
                admission.state.as_str(),
                admission.tier.as_str(),
                serde_json::to_string(&admission)?,
            ],
        )?;
    }
    Ok(())
}

pub(crate) fn current_version(conn: &Connection) -> Result<Option<u32>> {
    let has_meta: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='meta')",
        [],
        |row| row.get(0),
    )?;
    if !has_meta {
        return Ok(None);
    }
    // A failed read is not a fresh store: replaying V1 onwards over real
    // tables fails on the first non-idempotent block, naming the wrong problem.
    let stamp: Option<String> = conn
        .query_row(
            "SELECT value FROM meta WHERE key = 'schema_version'",
            [],
            |r| r.get::<_, String>(0),
        )
        .optional()?;
    let found = match stamp {
        Some(raw) => Some(raw.parse().map_err(|_| {
            StoreError::Corrupt(format!("schema_version is not a number: `{raw}`"))
        })?),
        None => None,
    };
    Ok(found)
}

/// A binary cannot trust itself to read records a newer one wrote.
fn refuse_newer_store(found: Option<u32>, supported: u32) -> Result<()> {
    match found {
        Some(found) if found > supported => Err(StoreError::SchemaTooNew { found, supported }),
        _ => Ok(()),
    }
}

/// Create or upgrade the schema. Refuses a store written by a newer version.
pub fn migrate(conn: &Connection) -> Result<()> {
    // The V33 triggers call it on every agent write, so it is there before them.
    crate::sqlite::usage_totals::register(conn)?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);",
    )?;
    let found = current_version(conn)?;
    refuse_newer_store(found, SCHEMA_VERSION)?;
    if found == Some(SCHEMA_VERSION) {
        return Ok(());
    }
    // One transaction: the statements and the version stamp commit together,
    // so an interrupted upgrade leaves the store at the version it was, ready
    // to try the same blocks again. Not every block is idempotent (V4 uses
    // ALTER), which is exactly why this must be atomic.
    let tx = conn.unchecked_transaction()?;
    for (i, statements) in MIGRATIONS
        .iter()
        .enumerate()
        .skip(found.unwrap_or(0) as usize)
    {
        schema_migration(&tx, i as u32 + 1)?;
        tx.execute_batch(statements)?;
        data_migration(&tx, i as u32 + 1)?;
    }
    tx.execute(
        "INSERT INTO meta(key, value) VALUES ('schema_version', ?1)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        [SCHEMA_VERSION.to_string()],
    )?;
    tx.commit()?;
    Ok(())
}

#[cfg(test)]
mod tests;
#[cfg(test)]
mod v32_tests;
#[cfg(test)]
mod v33_tests;
