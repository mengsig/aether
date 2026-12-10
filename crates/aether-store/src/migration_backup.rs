//! Preserve a complete SQLite snapshot before changing an existing schema.
use crate::{Result, StoreError, schema};
use rusqlite::Connection;
use rusqlite::backup::{Backup, StepResult};
use std::fs::File;
use std::io::{self, Read, Seek, Write};
use std::path::{Path, PathBuf};
use tempfile::NamedTempFile;

const MIGRATION_ZSTD_LEVEL: i32 = 1;
const LIVE_ZSTD_LEVEL: i32 = 3;
const MAX_COMPRESSION_WORKERS: usize = 8;

#[cfg(test)]
mod bench;

mod checkpointed;
#[cfg(target_os = "linux")]
mod priority;
mod verify;

/// Store opening phases, including the backup and migration for an older schema.
#[derive(Clone, Copy, Debug)]
pub enum StoreOpenProgress {
    BackingUp,
    Compressing { done: u64, total: u64 },
    Verifying { done: u64, total: u64 },
    Migrating { from: u32, to: u32 },
    Checking,
}

pub(crate) struct PreparedMigration {
    pub connection: Option<Connection>,
    pub from_version: Option<u32>,
}

pub(crate) fn before_migration(
    conn: Connection,
    path: &Path,
    exclusive: bool,
    progress: &impl Fn(StoreOpenProgress),
) -> Result<PreparedMigration> {
    let version =
        schema::current_version(&conn)?.filter(|&version| version < schema::SCHEMA_VERSION);
    let Some(version) = version else {
        return Ok(PreparedMigration {
            connection: Some(conn),
            from_version: None,
        });
    };
    let directory = path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("migration-backups");
    let name = format!(
        "schema-{version}-before-{}-{}.sqlite.zst",
        schema::SCHEMA_VERSION,
        ulid::Ulid::generate()
    );
    #[cfg(target_os = "linux")]
    let _priority = priority::LowerIoPriority::apply();
    progress(StoreOpenProgress::BackingUp);
    prepare_directory(&directory)?;
    let destination = directory.join(name);
    let connection = if exclusive && checkpointed::truncate_wal(&conn)? {
        checkpointed::write(conn, path, &destination, progress)?
    } else {
        Some(conn)
    };
    if let Some(conn) = &connection {
        write_copy(&destination, MIGRATION_ZSTD_LEVEL, progress, |snapshot| {
            copy_in_one_step(conn, snapshot)
        })?;
    }
    tracing::info!(from_version = version, to_version = schema::SCHEMA_VERSION, path = %destination.display(), "saved compressed database before schema migration");
    Ok(PreparedMigration {
        connection,
        from_version: Some(version),
    })
}

/// A verified compressed snapshot of the database at `database` in
/// `directory`, taken while a daemon may be running: SQLite's backup API reads
/// a consistent state including committed WAL data.
pub fn backup_database(database: &Path, directory: &Path) -> Result<PathBuf> {
    assert!(!database.as_os_str().is_empty(), "no database path given");
    let conn = Connection::open_with_flags(database, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    conn.busy_timeout(std::time::Duration::from_secs(30))?;
    let name = format!("aether-backup-{}.sqlite.zst", ulid::Ulid::generate());
    prepare_directory(directory)?;
    let destination = directory.join(name);
    write_copy(&destination, LIVE_ZSTD_LEVEL, &|_| {}, |snapshot| {
        conn.backup(
            rusqlite::MAIN_DB,
            snapshot.path(),
            None::<fn(rusqlite::backup::Progress)>,
        )?;
        Ok(())
    })?;
    Ok(destination)
}

fn copy_in_one_step(source: &Connection, snapshot: &NamedTempFile) -> Result<()> {
    let mut target = Connection::open(snapshot.path())?;
    let journal: String = target.query_row("PRAGMA journal_mode = OFF", [], |row| row.get(0))?;
    if journal != "off" {
        return Err(
            io::Error::other(format!("backup journal mode is {journal}, expected off")).into(),
        );
    }
    target.pragma_update(None, "synchronous", "OFF")?;
    let backup = Backup::new(source, &mut target)?;
    let result = backup.step(-1)?;
    if result != StepResult::Done {
        return Err(io::Error::other(format!("SQLite backup did not finish: {result:?}")).into());
    }
    let copy = backup.progress();
    debug_assert_eq!(copy.remaining, 0);
    debug_assert!(copy.pagecount > 0);
    drop(backup);
    target.close().map_err(|(_, error)| error)?;
    snapshot.as_file().sync_all()?;
    Ok(())
}

fn write_copy(
    destination: &Path,
    level: i32,
    progress: &impl Fn(StoreOpenProgress),
    copy: impl FnOnce(&NamedTempFile) -> Result<()>,
) -> Result<()> {
    debug_assert_eq!(destination.extension(), Some(std::ffi::OsStr::new("zst")));
    let directory = backup_directory(destination);
    let snapshot = NamedTempFile::new_in(directory)?;
    copy(&snapshot)?;
    let compressed = compress_snapshot(&mut snapshot.reopen()?, destination, level, progress)?;
    publish(compressed, destination)
}

fn compress_snapshot(
    source: &mut File,
    destination: &Path,
    level: i32,
    progress: &impl Fn(StoreOpenProgress),
) -> Result<NamedTempFile> {
    let length = check_snapshot(source)?;
    let compressed = NamedTempFile::new_in(backup_directory(destination))?;
    compress(source, compressed.as_file(), length, level, progress)?;
    compressed.as_file().sync_all()?;
    Ok(compressed)
}

fn backup_directory(destination: &Path) -> &Path {
    destination
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

fn prepare_directory(directory: &Path) -> Result<()> {
    // Only a directory made here is made private; an existing one keeps its mode.
    let created = !directory.exists();
    std::fs::create_dir_all(directory)?;
    #[cfg(unix)]
    if created {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o700))?;
    }
    #[cfg(not(unix))]
    let _ = created;
    Ok(())
}

fn publish(compressed: NamedTempFile, destination: &Path) -> Result<()> {
    #[cfg(unix)]
    let parent = File::open(backup_directory(destination))?;
    compressed
        .persist_noclobber(destination)
        .map_err(|error| StoreError::Io(error.error))?;
    #[cfg(unix)]
    if let Err(sync) = parent.sync_all() {
        return match std::fs::remove_file(destination) {
            Ok(()) => Err(sync.into()),
            Err(cleanup) => Err(io::Error::other(format!(
                "could not sync backup directory ({sync}) or remove backup {} ({cleanup})",
                destination.display()
            ))
            .into()),
        };
    }
    Ok(())
}

/// Check the SQLite header against the file length and rewind for compression.
fn check_snapshot(file: &mut File) -> Result<u64> {
    debug_assert_eq!(file.stream_position()?, 0);
    let mut header = [0; 100];
    file.read_exact(&mut header)?;
    let word = |at: usize| {
        u32::from_be_bytes([header[at], header[at + 1], header[at + 2], header[at + 3]])
    };
    let page_size = match u16::from_be_bytes([header[16], header[17]]) {
        1 => 65_536,
        size => u64::from(size),
    };
    let pages = u64::from(word(28));
    let length = file.metadata()?.len();
    let sized = &header[..16] == b"SQLite format 3\0" && word(24) == word(92);
    if !sized
        || !(512..=65_536).contains(&page_size)
        || !page_size.is_power_of_two()
        || pages == 0
        || pages * page_size != length
    {
        return Err(StoreError::Io(std::io::Error::other(format!(
            "migration snapshot holds {length} bytes but its header records {pages} pages of {page_size}"
        ))));
    }
    file.rewind()?;
    Ok(length)
}

fn compress(
    source: &mut impl Read,
    destination: &std::fs::File,
    length: u64,
    level: i32,
    progress: &impl Fn(StoreOpenProgress),
) -> Result<()> {
    progress(StoreOpenProgress::Compressing {
        done: 0,
        total: length,
    });
    let output = verify::VerifiedOutput::new(destination)?;
    let compressor = zstd::stream::raw::Encoder::new(level)?;
    let writer = zstd::stream::zio::Writer::new_with_capacity(
        output,
        compressor,
        zstd::zstd_safe::CCtx::out_size(),
    );
    let mut encoder = zstd::stream::Encoder::with_writer(writer);
    let workers = std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
    if workers > 1 {
        encoder.multithread(workers.min(MAX_COMPRESSION_WORKERS) as u32)?;
    }
    encoder.include_checksum(true)?;
    encoder.set_pledged_src_size(Some(length))?;
    counted_copy(source, &mut encoder, length, |done| {
        progress(StoreOpenProgress::Compressing {
            done,
            total: length,
        });
    })?;
    let output = encoder.finish()?;
    progress(StoreOpenProgress::Verifying {
        done: 0,
        total: length,
    });
    output.verify(length)?;
    progress(StoreOpenProgress::Verifying {
        done: length,
        total: length,
    });
    Ok(())
}

fn counted_copy(
    source: &mut impl Read,
    sink: &mut impl Write,
    expected: u64,
    progress: impl Fn(u64),
) -> Result<()> {
    debug_assert!(expected > 0);
    let mut buffer = vec![0; 1 << 20];
    let mut done = 0;
    loop {
        let read = match source.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.into()),
        };
        done += read as u64;
        if done > expected {
            break;
        }
        sink.write_all(&buffer[..read])?;
        progress(done);
    }
    if done != expected {
        return Err(io::Error::other(format!(
            "backup stream read {done} bytes, expected {expected}"
        ))
        .into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_backup_of_a_live_wal_database_restores_its_rows() {
        let directory = tempfile::tempdir().expect("directory");
        let path = directory.path().join("aether.db");
        let conn = Connection::open(&path).expect("database");
        conn.execute_batch(
            "PRAGMA journal_mode = WAL; CREATE TABLE t(x); INSERT INTO t VALUES (randomblob(20000));",
        )
        .expect("rows");
        let backup = backup_database(&path, &directory.path().join("backups")).expect("backup");
        let restored = directory.path().join("restored.db");
        let mut decoder =
            zstd::stream::Decoder::new(std::fs::File::open(&backup).expect("backup file"))
                .expect("zstd frame");
        std::io::copy(
            &mut decoder,
            &mut std::fs::File::create(&restored).expect("restored"),
        )
        .expect("decompress");
        let rows: i64 = Connection::open(&restored)
            .expect("restored database")
            .query_row("SELECT count(*) FROM t", [], |row| row.get(0))
            .expect("count");
        assert_eq!(rows, 1);
    }

    #[cfg(unix)]
    #[test]
    fn an_existing_backup_directory_keeps_its_mode() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().expect("directory");
        let path = directory.path().join("aether.db");
        Connection::open(&path)
            .expect("database")
            .execute_batch("CREATE TABLE t(x)")
            .expect("table");
        let output = directory.path().join("shared");
        std::fs::create_dir(&output).expect("output");
        std::fs::set_permissions(&output, std::fs::Permissions::from_mode(0o755)).expect("mode");
        backup_database(&path, &output).expect("backup");
        let mode = std::fs::metadata(&output)
            .expect("metadata")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o755);
        let fresh = directory.path().join("fresh");
        backup_database(&path, &fresh).expect("backup");
        let mode = std::fs::metadata(&fresh)
            .expect("metadata")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o700);
    }

    #[test]
    fn backing_up_a_file_that_is_not_a_database_fails() {
        let directory = tempfile::tempdir().expect("directory");
        let path = directory.path().join("aether.db");
        std::fs::write(&path, vec![7u8; 8192]).expect("garbage");
        let backups = directory.path().join("backups");
        assert!(backup_database(&path, &backups).is_err());
        assert!(
            std::fs::read_dir(backups)
                .expect("backup directory")
                .next()
                .is_none()
        );
    }

    #[test]
    fn a_failed_publication_removes_both_temporary_files() {
        let directory = tempfile::tempdir().expect("directory");
        let source = directory.path().join("source.db");
        let conn = Connection::open(source).expect("database");
        conn.execute_batch("CREATE TABLE t(x); INSERT INTO t VALUES (42);")
            .expect("row");
        let destination = directory.path().join("backup.zst");
        std::fs::write(&destination, b"existing backup").expect("collision");

        let error = write_copy(&destination, MIGRATION_ZSTD_LEVEL, &|_| {}, |snapshot| {
            copy_in_one_step(&conn, snapshot)
        })
        .expect_err("must not replace an existing backup");

        assert!(matches!(error, StoreError::Io(e) if e.kind() == io::ErrorKind::AlreadyExists));
        assert_eq!(
            std::fs::read(&destination).expect("existing file"),
            b"existing backup"
        );
        assert_eq!(
            std::fs::read_dir(directory.path())
                .expect("directory")
                .count(),
            2
        );
    }

    #[test]
    fn a_snapshot_shorter_or_longer_than_its_header_says_is_refused() {
        let directory = tempfile::tempdir().expect("directory");
        let path = directory.path().join("snapshot.db");
        let conn = Connection::open(&path).expect("database");
        conn.execute_batch("CREATE TABLE t(x); INSERT INTO t VALUES (randomblob(20000));")
            .expect("rows");
        drop(conn);
        let length =
            check_snapshot(&mut File::open(&path).expect("snapshot")).expect("intact snapshot");
        let file = std::fs::File::options()
            .write(true)
            .open(&path)
            .expect("open");
        file.set_len(length - 1).expect("truncate");
        assert!(check_snapshot(&mut File::open(&path).expect("snapshot")).is_err());
        file.set_len(length + 4096).expect("extend");
        assert!(check_snapshot(&mut File::open(&path).expect("snapshot")).is_err());
    }
}
