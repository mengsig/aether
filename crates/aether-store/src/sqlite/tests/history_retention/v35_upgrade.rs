use super::*;

#[test]
fn v35_indexes_damaged_snapshots_already_in_a_v34_store() {
    let dir = tempfile::tempdir().expect("tmp");
    let path = dir.path().join("aether.db");
    let f = Fixture::on(SqliteStore::open(&path).expect("fresh store"));
    let run = f.agent.run;
    let cutoff = f.cutoff;
    let id = f.snapshot_from_another_run(Some(f.task.id)).to_string();
    let damaged = format!(r#"{{"task_id":"{}","#, f.task.id);
    f.snapshot_from_another_run(None);
    drop(f);

    let conn = Connection::open(&path).expect("raw connection");
    conn.execute_batch(
        "DROP INDEX snapshots_malformed;
         UPDATE meta SET value = '34' WHERE key = 'schema_version';",
    )
    .expect("rewind to V34");
    let changed = conn
        .execute(
            "UPDATE snapshots SET body=?1 WHERE id=?2",
            params![damaged, id],
        )
        .expect("damage the V34 snapshot");
    assert_eq!(changed, 1);
    drop(conn);

    let store = SqliteStore::open(&path).expect("V34 store upgrades with a damaged snapshot");
    assert_eq!(
        store.meta("schema_version").unwrap(),
        Some(crate::schema::SCHEMA_VERSION.to_string())
    );
    let screen = store.screen_run_expiry(run, cutoff).expect("screen");
    assert_eq!(
        screen.blocker(),
        Some(&RunExpiry::Protected("malformed snapshot task reference"))
    );
    let kept: String = store
        .conn
        .lock()
        .query_row("SELECT body FROM snapshots WHERE id=?1", [id], |row| {
            row.get(0)
        })
        .expect("read the original snapshot");
    assert_eq!(kept, damaged);
}
