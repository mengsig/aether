use rusqlite::{Connection, Transaction, TransactionBehavior};
use std::fs::File;
use std::path::Path;

use super::{
    MIGRATION_ZSTD_LEVEL, Result, StoreError, StoreOpenProgress, compress_snapshot, publish,
};

pub(super) fn truncate_wal(conn: &Connection) -> Result<bool> {
    debug_assert!(conn.is_autocommit());
    let result = conn.query_row("PRAGMA main.wal_checkpoint(TRUNCATE)", [], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, i64>(1)?,
            row.get::<_, i64>(2)?,
        ))
    })?;
    Ok(result == (0, 0, 0))
}

/// Return the connection for a SQLite backup if the main file cannot be pinned.
pub(super) fn write(
    conn: Connection,
    path: &Path,
    destination: &Path,
    progress: &impl Fn(StoreOpenProgress),
) -> Result<Option<Connection>> {
    debug_assert!(path.is_absolute());
    debug_assert!(conn.is_autocommit());
    // The raw descriptor must close after SQLite releases its POSIX locks.
    let mut source;
    let conn = conn;
    let Some(lock) = lock_checkpointed(&conn, path)? else {
        return Ok(Some(conn));
    };
    source = File::open(path)?;
    let compressed = compress_snapshot(&mut source, destination, MIGRATION_ZSTD_LEVEL, progress)?;
    lock.rollback()?;
    conn.close().map_err(|(_, error)| error)?;
    drop(source);
    publish(compressed, destination)?;
    Ok(None)
}

fn lock_checkpointed<'a>(conn: &'a Connection, path: &Path) -> Result<Option<Transaction<'a>>> {
    let lock = match Transaction::new_unchecked(conn, TransactionBehavior::Immediate)
        .map_err(StoreError::from)
    {
        Ok(lock) => lock,
        Err(error) if error.is_contended() => return Ok(None),
        Err(error) => return Err(error),
    };
    debug_assert!(!conn.is_autocommit());
    let mut wal = path.as_os_str().to_owned();
    wal.push("-wal");
    // A writer may have committed between the checkpoint and our write lock.
    let empty = match std::fs::metadata(wal) {
        Ok(metadata) => metadata.is_file() && metadata.len() == 0,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => return Err(error.into()),
    };
    if !empty {
        lock.rollback()?;
        return Ok(None);
    }
    Ok(Some(lock))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    fn wal_store(path: &Path) -> Connection {
        let conn = Connection::open(path).expect("database");
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA wal_autocheckpoint = 0;
             CREATE TABLE probe(rowid INTEGER PRIMARY KEY, value TEXT);
             INSERT INTO probe VALUES (42, 'committed in WAL');",
        )
        .expect("WAL rows");
        assert_ne!(
            conn.query_row("PRAGMA page_count", [], |row| row.get::<_, i64>(0))
                .unwrap(),
            0
        );
        conn
    }

    #[test]
    fn checkpointed_backup_restores_the_main_file_byte_for_byte() {
        let dir = tempfile::tempdir().expect("directory");
        let path = dir
            .path()
            .canonicalize()
            .expect("canonical")
            .join("store.db");
        let conn = wal_store(&path);
        assert!(truncate_wal(&conn).expect("checkpoint"));
        let target = dir.path().join("backup.zst");
        let connection = write(conn, &path, &target, &|_| {}).expect("write backup");
        assert!(connection.is_none(), "used direct checkpointed backup");

        let mut decoded = Vec::new();
        zstd::stream::Decoder::new(File::open(target).expect("backup file"))
            .expect("zstd frame")
            .read_to_end(&mut decoded)
            .expect("decompress");
        assert_eq!(decoded, std::fs::read(&path).expect("checkpointed source"));
        let restored = dir.path().join("restored.db");
        std::fs::write(&restored, decoded).expect("restored source");
        let conn = Connection::open(restored).expect("restore");
        assert_eq!(
            conn.query_row("SELECT value FROM probe WHERE rowid=42", [], |row| row
                .get::<_, String>(
                0
            ))
            .expect("restore row"),
            "committed in WAL"
        );
    }

    #[test]
    fn a_commit_since_the_checkpoint_disables_direct_streaming() {
        let dir = tempfile::tempdir().expect("directory");
        let path = dir
            .path()
            .canonicalize()
            .expect("canonical")
            .join("store.db");
        let conn = wal_store(&path);
        assert!(truncate_wal(&conn).expect("checkpoint"));
        let racing = Connection::open(&path).expect("second connection");
        racing
            .execute("INSERT INTO probe VALUES (43, 'raced')", [])
            .expect("racing commit");

        let output = dir.path().join("should-not-exist.zst");
        let conn = write(conn, &path, &output, &|_| {})
            .expect("fall back")
            .expect("reusable connection");
        assert!(
            conn.is_autocommit(),
            "the fallback must release the write lock"
        );
        assert!(!output.exists());
        assert_eq!(
            conn.query_row("SELECT count(*) FROM probe", [], |row| row.get::<_, i64>(0))
                .unwrap(),
            2
        );
    }
}
