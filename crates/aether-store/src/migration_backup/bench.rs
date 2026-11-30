use super::*;
use std::cell::Cell;
use std::process::Command;
use std::time::{Duration, Instant};

#[test]
#[ignore = "writes several gigabytes and requires cp and zstd"]
fn pre_migration_backup_5gb() {
    let parent = std::env::var_os("AETHER_BACKUP_BENCH_DIR").map_or_else(
        || std::env::current_dir().expect("working directory"),
        PathBuf::from,
    );
    let directory = tempfile::tempdir_in(parent).expect("benchmark directory");
    let path = directory
        .path()
        .canonicalize()
        .expect("canonical directory")
        .join("aether.db");
    make_store(&path);
    let bytes = std::fs::metadata(&path).expect("metadata").len();
    assert!((5_000_000_000..5_500_000_000).contains(&bytes));
    let (copy, zstd, sync, baseline_bytes) = baseline(&path, &[]);

    let source = Connection::open(&path).expect("source");
    source
        .pragma_update(None, "journal_mode", "WAL")
        .expect("WAL mode");
    let started = Instant::now();
    let compressing = Cell::new(Duration::ZERO);
    let verifying = Cell::new(Duration::ZERO);
    let prepared = before_migration(source, &path, true, &|progress| match progress {
        StoreOpenProgress::Compressing { done: 0, .. } => compressing.set(started.elapsed()),
        StoreOpenProgress::Verifying { done: 0, .. } => verifying.set(started.elapsed()),
        _ => {}
    })
    .expect("snapshot");
    let elapsed = started.elapsed();
    assert!(prepared.from_version.is_some() && prepared.connection.is_none());
    let backup_dir = directory.path().join("migration-backups");
    let mut backups = std::fs::read_dir(backup_dir).expect("backup directory");
    let backup = backups
        .next()
        .expect("snapshot")
        .expect("backup entry")
        .path();
    assert!(backups.next().is_none());
    let compressed = std::fs::metadata(&backup).expect("backup metadata").len();
    assert!((0..bytes).contains(&compressed) && compressed > 0);
    eprintln!(
        "{bytes} bytes: cp {copy:.2?}, zstd -T0 {zstd:.2?} ({baseline_bytes} bytes), sync {sync:.2?}, \
         pre-migration backup {elapsed:.2?} ({compressed} bytes), ratio {:.2}x ({:.2}x with baseline sync)",
        elapsed.as_secs_f64() / (copy + zstd).as_secs_f64(),
        elapsed.as_secs_f64() / (copy + zstd + sync).as_secs_f64(),
    );
    eprintln!(
        "backup phases: checkpoint {:?}, compress + stream check {:?}, finish + sync + publish {:?}",
        compressing.get(),
        verifying.get() - compressing.get(),
        elapsed - verifying.get(),
    );
    #[cfg(target_os = "linux")]
    {
        let (physical_copy, zstd, sync, _) = baseline(&path, &["--reflink=never"]);
        eprintln!(
            "physical cp {physical_copy:.2?}, zstd -T0 {zstd:.2?}, sync {sync:.2?}, ratio {:.2}x",
            elapsed.as_secs_f64() / (physical_copy + zstd).as_secs_f64(),
        );
    }
}

fn make_store(path: &Path) {
    assert!(!path.exists());
    let conn = Connection::open(path).expect("create store");
    conn.execute_batch(
        "PRAGMA page_size = 4096;
         PRAGMA journal_mode = OFF;
         PRAGMA synchronous = OFF;
         CREATE TABLE meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);
         CREATE TABLE payloads(body BLOB);
         WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 36500)
         INSERT INTO payloads
           SELECT CAST(randomblob(24000) || zeroblob(120000) AS BLOB) FROM n;",
    )
    .expect("synthetic rows");
    assert_eq!(
        conn.execute(
            "INSERT INTO meta VALUES ('schema_version', ?1)",
            [(schema::SCHEMA_VERSION - 1).to_string()],
        )
        .expect("schema version"),
        1
    );
    conn.pragma_update(None, "journal_mode", "WAL")
        .expect("WAL mode");
    std::fs::File::open(path)
        .expect("source file")
        .sync_all()
        .expect("sync source");
}

fn baseline(source: &Path, copy_options: &[&str]) -> (Duration, Duration, Duration, u64) {
    let copy = source.with_extension("copy");
    let frame = copy.with_extension("zst");
    assert!(!copy.exists() && !frame.exists());
    let started = Instant::now();
    assert!(
        Command::new("cp")
            .args(copy_options)
            .args([source, &copy])
            .status()
            .expect("cp")
            .success()
    );
    let copy_time = started.elapsed();
    let started = Instant::now();
    assert!(
        Command::new("zstd")
            .args(["-T0", "-3", "-q"])
            .arg(&copy)
            .arg("-o")
            .arg(&frame)
            .status()
            .expect("zstd")
            .success()
    );
    let compression_time = started.elapsed();
    let started = Instant::now();
    let file = File::open(&frame).expect("baseline zstd frame");
    file.sync_all().expect("sync baseline zstd frame");
    let sync_time = started.elapsed();
    let bytes = file.metadata().expect("frame").len();
    drop(file);
    std::fs::remove_file(copy).expect("remove copy");
    std::fs::remove_file(frame).expect("remove frame");
    (copy_time, compression_time, sync_time, bytes)
}
