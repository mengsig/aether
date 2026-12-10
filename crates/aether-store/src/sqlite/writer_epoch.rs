//! Whether every writer since a point kept a record of its writes. Each commit
//! here advances `last_seq` and its record together; a release older than
//! 1.5.4 advances `last_seq` alone. An open that finds the two apart starts a
//! new writer epoch, so state marked with an earlier epoch may predate a write
//! that kept no record.

use super::*;

/// The current writer epoch: a new one starts at an open that finds `last_seq`
/// moved past its record.
pub const WRITER_EPOCH_META: &str = "writer_epoch";

/// `last_seq` as the last commit through this crate left it.
pub(super) const RECORDED_LAST_SEQ_META: &str = "last_seq.recorded";

const UPSERT_META: &str = "INSERT INTO meta(key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value";

impl SqliteStore {
    /// Advances `last_seq` and its record in one transaction.
    pub(super) fn set_last_seq(tx: &Transaction<'_>, seq: u64) -> Result<()> {
        let value = seq.to_string();
        let updated = tx.execute(
            "UPDATE meta SET value = ?1 WHERE key = 'last_seq'",
            [&value],
        )?;
        if updated != 1 {
            return Err(StoreError::Corrupt("meta.last_seq is missing".into()));
        }
        tx.execute(UPSERT_META, [RECORDED_LAST_SEQ_META, &value])?;
        Ok(())
    }

    /// Starts a new writer epoch when none has started, or when something
    /// advanced `last_seq` without recording it. Returns whether it did.
    pub(super) fn refresh_writer_epoch(conn: &Connection) -> Result<bool> {
        let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
        let last = Self::last_seq_in(&tx)?.to_string();
        let read = |key: &str| {
            tx.query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| {
                r.get::<_, String>(0)
            })
            .optional()
        };
        let (recorded, epoch) = (read(RECORDED_LAST_SEQ_META)?, read(WRITER_EPOCH_META)?);
        if epoch.is_some_and(|epoch| !epoch.is_empty()) && recorded.as_ref() == Some(&last) {
            return Ok(false);
        }
        let epoch = ulid::Ulid::generate().to_string();
        tx.execute(UPSERT_META, [WRITER_EPOCH_META, &epoch])?;
        tx.execute(UPSERT_META, [RECORDED_LAST_SEQ_META, &last])?;
        tx.commit()?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Commit, Store};

    fn epoch(store: &SqliteStore) -> String {
        let epoch = store.meta(WRITER_EPOCH_META).unwrap();
        epoch.expect("every open sets the writer epoch")
    }

    fn event() -> Commit {
        let kind = aether_core::event::EventKind::Custom {
            name: "test.write".into(),
            payload: serde_json::json!({}),
        };
        Commit::new().event(aether_core::event::EventDraft::new(
            aether_core::event::Actor::System,
            kind,
        ))
    }

    #[test]
    fn commits_keep_the_epoch_and_an_unrecorded_write_ends_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.db");
        let store = SqliteStore::open(&path).unwrap();
        let first = epoch(&store);
        store.commit(event()).unwrap();
        let recorded = store.meta(RECORDED_LAST_SEQ_META).unwrap();
        assert_eq!(recorded, Some(store.last_seq().unwrap().to_string()));
        drop(store);

        let store = SqliteStore::open(&path).unwrap();
        assert_eq!(epoch(&store), first, "every write since was recorded");
        drop(store);
        // As a release that keeps no record writes: `last_seq` alone moves.
        let conn = Connection::open(&path).unwrap();
        let sql = "UPDATE meta SET value = CAST(value AS INTEGER) + 1 WHERE key = 'last_seq'";
        assert_eq!(conn.execute(sql, []).unwrap(), 1);
        drop(conn);

        let store = SqliteStore::open(&path).unwrap();
        let second = epoch(&store);
        assert_ne!(second, first, "an unrecorded write starts a new epoch");
        let recorded = store.meta(RECORDED_LAST_SEQ_META).unwrap();
        assert_eq!(recorded, Some(store.last_seq().unwrap().to_string()));
        drop(store);
        let store = SqliteStore::open(&path).unwrap();
        assert_eq!(epoch(&store), second, "only once");
    }
}
