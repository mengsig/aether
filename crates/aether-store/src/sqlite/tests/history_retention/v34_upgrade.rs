//! V34 indexes each snapshot's task. One snapshot body that is not JSON must
//! neither fail the upgrade nor the snapshot guard's task reads after it (#552).
use super::*;
use rusqlite::Connection;

const BROKEN: &str = "{broken";

/// Rewind a fresh store to V33 and write one
/// snapshot whose body is not JSON, which no V33 statement rejected.
fn a_v33_store_with_a_malformed_snapshot(path: &std::path::Path) {
    drop(SqliteStore::open(path).expect("a fresh store"));
    let conn = Connection::open(path).expect("raw connection");
    conn.execute_batch(
        "DROP INDEX snapshots_malformed;
         DROP INDEX events_parent_type;
         DROP INDEX invocations_snapshot;
         DROP INDEX snapshots_task;
         UPDATE meta SET value = '33' WHERE key = 'schema_version';",
    )
    .expect("rewind to V33");
    conn.execute(
        "INSERT INTO snapshots(id, agent_id, turn, created_at, body)
         VALUES ('snp_broken', 'agt_broken', 1, '2026-01-01T00:00:00Z', ?1)",
        [BROKEN],
    )
    .expect("malformed snapshot");
    let unguarded =
        conn.execute_batch("CREATE INDEX unguarded ON snapshots(json_extract(body, '$.task_id'));");
    assert!(
        unguarded.is_err(),
        "the first V34 index failed on this row, so the test covers #552"
    );
}

fn schema_version_and_task_index(path: &std::path::Path) -> (String, bool) {
    let conn = Connection::open(path).expect("raw connection");
    let version = conn
        .query_row(
            "SELECT value FROM meta WHERE key = 'schema_version'",
            [],
            |r| r.get(0),
        )
        .expect("stamp");
    let indexed = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'index' AND name = 'snapshots_task')",
            [],
            |r| r.get(0),
        )
        .expect("index lookup");
    (version, indexed)
}

#[test]
fn a_malformed_snapshot_neither_bricks_the_v34_upgrade_nor_its_task_reads() {
    let dir = tempfile::tempdir().expect("tmp");
    let path = dir.path().join("aether.db");
    a_v33_store_with_a_malformed_snapshot(&path);

    let store = SqliteStore::open(&path).expect("the V33 store upgrades and opens");
    assert_eq!(
        schema_version_and_task_index(&path),
        (crate::schema::SCHEMA_VERSION.to_string(), true)
    );
    let f = Fixture::on(store);
    f.snapshot_from_another_run(Some(f.task.id));
    assert_eq!(
        f.expire().unwrap(),
        RunExpiry::Protected("external snapshot task reference"),
        "the guard still finds the task through the index"
    );
    f.assert_preserved();
    let kept: String = f
        .store
        .conn
        .lock()
        .query_row(
            "SELECT body FROM snapshots WHERE id = 'snp_broken'",
            [],
            |r| r.get(0),
        )
        .expect("the malformed row is kept as it was");
    assert_eq!(kept, BROKEN);
}
