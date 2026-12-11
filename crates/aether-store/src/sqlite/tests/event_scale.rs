//! `get_events` on a store the size of one that ran for months (#549):
//! `cargo test -p aether-store --lib -- --ignored --nocapture get_events_at_scale`.
use super::*;
use crate::RunExpiry;
use aether_core::id::TaskId;
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

const EVENTS: i64 = 5_000_000;
const AGENTS: usize = 2_000;
/// Agents with children; every other agent is a child of one of them.
const PARENTS: usize = 200;
const BATCH: i64 = 250_000;

/// One committed event of each kind, and how many of every 1000 events it is:
/// rare types (inbox, task results) among bulky common ones, as in production.
fn kind_templates(store: &SqliteStore) -> Vec<(u32, String, String, String)> {
    let template = agent();
    let padding = "x".repeat(600);
    let kinds: [(u32, EventKind); 5] = [
        (
            6,
            EventKind::InboxDelivered {
                item: inbox_item(template.id, 1),
            },
        ),
        (
            2,
            EventKind::TaskCompleted {
                result: TaskResult::summary("done"),
            },
        ),
        (300, EventKind::AgentReady),
        (
            292,
            EventKind::Custom {
                name: "bench".into(),
                payload: serde_json::json!({ "padding": padding }),
            },
        ),
        (
            400,
            EventKind::AgentCompleted {
                summary: Some(padding.clone()),
            },
        ),
    ];
    let mut templates = Vec::new();
    for (weight, kind) in kinds {
        let events = store
            .commit(Commit::new().event(EventDraft::new(Actor::System, kind).agent(template.id)))
            .expect("commit template");
        let seq = events[0].seq as i64;
        let (kind_type, family, body) = store
            .conn
            .lock()
            .query_row(
                "SELECT type, family, body FROM events WHERE seq = ?1",
                [seq],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .expect("template row");
        templates.push((weight, kind_type, family, body));
    }
    assert_eq!(
        templates.iter().map(|t| t.0).sum::<u32>(),
        1000,
        "weights per mille"
    );
    templates
}

/// `AGENTS` agents with 10 KB bodies, the first `PARENTS` with children,
/// listed in `bench_agents` with a task each.
fn bench_agents(store: &SqliteStore) -> Vec<AgentId> {
    let mut members: Vec<Agent> = Vec::with_capacity(AGENTS);
    for index in 0..AGENTS {
        let mut member = agent();
        member.parent = (index >= PARENTS).then(|| members[index % PARENTS].id);
        members.push(member);
    }
    let commit = members.iter().fold(Commit::new(), |commit, member| {
        commit.mutate(Mutation::UpsertAgent(member.clone()))
    });
    store.commit(commit).expect("agents");
    let conn = store.conn.lock();
    let padded = conn
        .execute(
            "UPDATE agents SET body = json_set(body, '$.name', hex(randomblob(5000)))",
            [],
        )
        .expect("pad agents");
    assert_eq!(padded, AGENTS, "every agent row is large");
    conn.execute_batch(
        "CREATE TEMP TABLE bench_agents(n INTEGER PRIMARY KEY, id TEXT, parent TEXT, run TEXT, task TEXT);
         CREATE TEMP TABLE bench_slots(slot INTEGER PRIMARY KEY, type TEXT, family TEXT, body TEXT);",
    )
    .expect("bench tables");
    let mut insert = conn
        .prepare("INSERT INTO bench_agents VALUES (?1, ?2, ?3, ?4, ?5)")
        .expect("prepare agents");
    for (n, member) in members.iter().enumerate() {
        let parent = member.parent.map(|parent| parent.to_string());
        let row = rusqlite::params![
            n as i64,
            member.id.to_string(),
            parent,
            member.run.to_string(),
            TaskId::new().to_string()
        ];
        insert.execute(row).expect("bench agent");
    }
    members.iter().map(|member| member.id).collect()
}

/// Fill `bench_slots` so that slot `i % 1000` picks each template by weight.
fn bench_slots(store: &SqliteStore, templates: &[(u32, String, String, String)]) {
    let conn = store.conn.lock();
    let mut insert = conn
        .prepare("INSERT INTO bench_slots VALUES (?1, ?2, ?3, ?4)")
        .expect("prepare slots");
    let mut slot = 0;
    for (weight, kind_type, family, body) in templates {
        for _ in 0..*weight {
            insert
                .execute(rusqlite::params![slot, kind_type, family, body])
                .expect("slot");
            slot += 1;
        }
    }
    assert_eq!(slot, 1000, "every slot is filled");
}

/// `EVENTS` events spread over the agents, inserted in `BATCH` transactions.
/// The event indexes are dropped for the load and built once after it: kept,
/// each insert lands at a random place in eight large indexes and takes hours.
fn bench_events(store: &SqliteStore) {
    let sql = format!(
        "INSERT INTO events(seq, id, at, type, family, agent_id, task_id, parent_agent_id, run, body)
         WITH RECURSIVE n(i) AS (SELECT ?1 UNION ALL SELECT i + 1 FROM n WHERE i < ?2)
         SELECT i, printf('evt_%026d', i), '2026-01-01T00:00:00Z', s.type, s.family, a.id,
                CASE s.type WHEN 'task.completed' THEN a.task END, a.parent, a.run,
                json_set(s.body, '$.id', printf('evt_%026d', i), '$.agent_id', a.id, '$.parent_agent_id', a.parent,
                         '$.run', a.run, '$.seq', i)
         FROM n JOIN bench_slots s ON s.slot = i % 1000
         JOIN bench_agents a ON a.n = (i / 1000 + i * 7919) % {AGENTS}"
    );
    let mut conn = store.conn.lock();
    let indexes = event_indexes(&conn);
    assert!(
        indexes.iter().any(|(name, _)| name == "events_parent_type"),
        "the event indexes: {indexes:?}"
    );
    for (name, _) in &indexes {
        conn.execute_batch(&format!("DROP INDEX {name}"))
            .expect("drop index");
    }
    let first: i64 = conn
        .query_row("SELECT COALESCE(MAX(seq), 0) + 1 FROM events", [], |r| {
            r.get(0)
        })
        .expect("next seq");
    let started = Instant::now();
    for start in (first..first + EVENTS).step_by(BATCH as usize) {
        let tx = conn.transaction().expect("begin");
        let end = (start + BATCH - 1).min(first + EVENTS - 1);
        let inserted = tx.execute(&sql, [start, end]).expect("events");
        assert_eq!(inserted as i64, end - start + 1, "every seq of the batch");
        tx.commit().expect("commit events");
    }
    conn.execute_batch("PRAGMA cache_size = -524288")
        .expect("index cache");
    for (_, create) in &indexes {
        conn.execute_batch(create).expect("rebuild index");
    }
    assert_eq!(event_indexes(&conn), indexes, "every event index is back");
    eprintln!("generated {EVENTS} events in {:?}", started.elapsed());
}

/// Each named index on `events` and the SQL that creates it.
fn event_indexes(conn: &rusqlite::Connection) -> Vec<(String, String)> {
    conn.prepare(
        "SELECT name, sql FROM sqlite_master
         WHERE type = 'index' AND tbl_name = 'events' AND sql IS NOT NULL ORDER BY name",
    )
    .expect("prepare indexes")
    .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
    .expect("indexes")
    .collect::<rusqlite::Result<_>>()
    .expect("index rows")
}

/// One read Archon makes: an agent's family or the fleet, by type.
struct ArchonRead {
    name: &'static str,
    filter: EventFilter,
    /// Oldest first after this seq, or newest first when `None`.
    after: Option<u64>,
    limit: usize,
    finds: bool,
}

fn archon_reads(parent: AgentId, task: TaskId, latest: u64) -> Vec<ArchonRead> {
    let typed = |types: &[&str]| EventFilter {
        types: types.iter().map(|t| (*t).to_owned()).collect(),
        ..EventFilter::for_agent(parent)
    };
    let read = |name, filter, after, limit, finds| ArchonRead {
        name,
        filter,
        after,
        limit,
        finds,
    };
    let mut own = typed(&["custom"]);
    own.exclude_children = true;
    let mut fleet = typed(&["inbox.delivered", "task.completed", "agent.ready", "custom"]);
    fleet.agent = None;
    let mut result = typed(&["task.completed"]);
    result.task = Some(task);
    let mut pending = typed(&["task.completed"]);
    pending.task = Some(TaskId::new());
    vec![
        read(
            "family inbox.delivered, oldest first",
            typed(&["inbox.delivered"]),
            Some(0),
            100,
            true,
        ),
        read(
            "family task.completed of a child's task",
            result,
            None,
            1,
            true,
        ),
        read(
            "family task.completed of a pending task",
            pending,
            None,
            1,
            false,
        ),
        read(
            "family agent.ready, newest",
            typed(&["agent.ready"]),
            None,
            1,
            true,
        ),
        read(
            "family turn types, newest",
            typed(&["agent.ready", "agent.completed", "custom"]),
            None,
            200,
            true,
        ),
        read("own custom, newest", own, None, 50, true),
        read(
            "fleet types after a recent cursor",
            fleet,
            Some(latest - 20_000),
            500,
            true,
        ),
    ]
}

#[test]
#[ignore = "bench: writes 5M events, about 7 GB, in about 3 minutes"]
fn get_events_at_scale() {
    const LIMIT: Duration = Duration::from_secs(2);
    let dir = tempfile::tempdir().expect("tmp");
    let path = dir.path().join("state.db");
    let parent = {
        let store = SqliteStore::open(&path).expect("open");
        let templates = kind_templates(&store);
        let ids = bench_agents(&store);
        bench_slots(&store, &templates);
        bench_events(&store);
        ids[0]
    };
    let store = SqliteStore::open(&path).expect("reopen");
    let (latest, task): (i64, String) = store
        .conn
        .lock()
        .query_row(
            "SELECT (SELECT MAX(seq) FROM events), (SELECT task_id FROM events INDEXED BY events_parent_type
              WHERE parent_agent_id = ?1 AND type = 'task.completed' LIMIT 1)",
            [parent.to_string()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .expect("bench facts");
    assert!(latest >= EVENTS, "the store holds {latest} events");
    drop(store);
    for read in archon_reads(parent, task.parse().expect("task id"), latest as u64) {
        let store = SqliteStore::open(&path).expect("reopen cold");
        let started = Instant::now();
        let events = match read.after {
            Some(after) => store.events(after, read.limit, &read.filter),
            None => store.events_before(u64::MAX, read.limit, &read.filter),
        }
        .expect("read");
        let took = started.elapsed();
        eprintln!("{}: {} events in {took:?}", read.name, events.len());
        assert_eq!(
            !events.is_empty(),
            read.finds,
            "{} finds what it should",
            read.name
        );
        assert!(took < LIMIT, "{} took {took:?}", read.name);
    }
}

/// Runs a history sweep with cutoff `before` would try, as the runtime picks them.
fn sweep_candidates(store: &SqliteStore, before: Timestamp) -> std::collections::BTreeSet<RunId> {
    let agents = store.agents(&AgentFilter::default()).expect("agents");
    assert!(!agents.is_empty(), "the copy holds agents");
    agents
        .into_iter()
        .filter(|agent| agent.updated_at < before && agent.status.is_terminal())
        .map(|agent| agent.run)
        .collect()
}

/// Upgrade a copy of a real store, expire what a sweep would, and give the
/// pages back: `AETHER_STORE_COPY=/path/to/copy.db cargo test -p aether-store
/// --lib -- --ignored --nocapture a_store_copy`. The copy is changed for good.
#[test]
#[ignore = "bench: needs AETHER_STORE_COPY, a copy of a store it may change"]
fn a_store_copy_upgrades_expires_and_shrinks() {
    let path = std::env::var("AETHER_STORE_COPY").expect("AETHER_STORE_COPY names a store copy");
    let size = || std::fs::metadata(&path).expect("store size").len();
    let (size_before, started) = (size(), Instant::now());
    let store = SqliteStore::open(&path).expect("open and migrate");
    eprintln!(
        "opened and migrated {size_before} bytes in {:?}",
        started.elapsed()
    );
    let before = now() - chrono::Duration::days(37);
    let runs = sweep_candidates(&store, before);
    let gate = crate::WriteGate::new();
    let (started, mut expired, mut kept) = (Instant::now(), 0, BTreeMap::new());
    for run in &runs {
        match store
            .expire_run_history(*run, before, &gate.hold())
            .expect("expiry")
        {
            RunExpiry::Expired { .. } => expired += 1,
            RunExpiry::Protected(reason) => *kept.entry(reason).or_insert(0) += 1,
            RunExpiry::Missing => {}
        }
    }
    eprintln!(
        "{} candidates: {expired} expired, kept {kept:?}, in {:?}",
        runs.len(),
        started.elapsed()
    );
    assert!(expired > 0, "a sweep of an old store expires runs");
    let started = Instant::now();
    let mut pages = 0;
    loop {
        let burst = store.reclaim_free_pages().expect("reclaim");
        if burst == 0 {
            break;
        }
        pages += burst;
    }
    store.sync().expect("checkpoint");
    eprintln!(
        "reclaimed {pages} pages in {:?}: {size_before} -> {} bytes",
        started.elapsed(),
        size()
    );
    assert!(size() < size_before, "the store shrank");
}
