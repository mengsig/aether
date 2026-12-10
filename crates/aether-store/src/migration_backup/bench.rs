use super::*;
use std::cell::Cell;
use std::process::Command;
use std::time::{Duration, Instant};

const RUNS: usize = 3;

struct Baseline {
    copy: Duration,
    compression: Duration,
    sync: Duration,
    bytes: u64,
}

impl Baseline {
    fn plain(&self) -> Duration {
        self.copy + self.compression
    }

    fn durable(&self) -> Duration {
        self.plain() + self.sync
    }
}

struct BackupTiming {
    elapsed: Duration,
    checkpoint: Duration,
    compression: Duration,
    finish: Duration,
    bytes: u64,
}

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
    let samples: Vec<_> = (1..=RUNS).map(|run| measure_pair(&path, run)).collect();
    let backup = median(samples.iter().map(|(backup, _)| backup.elapsed));
    let plain = median(samples.iter().map(|(_, sample)| sample.plain()));
    let durable = median(samples.iter().map(|(_, sample)| sample.durable()));
    eprintln!(
        "{bytes} bytes, medians of {RUNS} paired runs: backup {backup:.2?}, \
         plain cp + zstd {plain:.2?} ({:.2}x), synced baseline {durable:.2?} ({:.2}x)",
        backup.as_secs_f64() / plain.as_secs_f64(),
        backup.as_secs_f64() / durable.as_secs_f64(),
    );
    #[cfg(target_os = "linux")]
    report_physical_copy(&path, backup);
}

fn measure_pair(path: &Path, run: usize) -> (BackupTiming, Baseline) {
    let directory = path.parent().expect("benchmark directory");
    let output = tempfile::tempdir_in(directory).expect("baseline output");
    settle_io(directory);
    let (timing, artifact, baseline) = if run.is_multiple_of(2) {
        let (timing, artifact) = measure_backup(path);
        let baseline = baseline(path, output.path(), &[]);
        (timing, artifact, baseline)
    } else {
        let baseline = baseline(path, output.path(), &[]);
        let (timing, artifact) = measure_backup(path);
        (timing, artifact, baseline)
    };
    assert!(timing.elapsed > timing.compression && timing.bytes > 0);
    assert!(baseline.durable() > baseline.plain() && baseline.bytes > 0);
    eprintln!(
        "run {run}: cp {:.2?}, zstd -T0 {:.2?}, output fsync {:.2?}, \
         backup {:.2?} (checkpoint {:.2?}, compress + check {:.2?}, finish + sync + publish {:.2?}), \
         compressed bytes reference={} backup={}",
        baseline.copy,
        baseline.compression,
        baseline.sync,
        timing.elapsed,
        timing.checkpoint,
        timing.compression,
        timing.finish,
        baseline.bytes,
        timing.bytes,
    );
    std::fs::remove_file(artifact).expect("remove compressed backup");
    output.close().expect("remove baseline outputs");
    (timing, baseline)
}

fn settle_io(directory: &Path) {
    File::open(directory)
        .expect("benchmark directory")
        .sync_all()
        .expect("sync benchmark directory");
    if let Some(path) = std::env::var_os("AETHER_BACKUP_BENCH_DISK_STATS") {
        wait_for_idle_disk(Path::new(&path));
    } else {
        std::thread::sleep(Duration::from_secs(2));
    }
}

fn wait_for_idle_disk(stats: &Path) {
    let deadline = Instant::now() + Duration::from_secs(180);
    let mut previous = busy_millis(stats);
    let mut idle = 0;
    while idle < 3 {
        assert!(
            Instant::now() < deadline,
            "no idle disk window at {}",
            stats.display()
        );
        std::thread::sleep(Duration::from_secs(1));
        let current = busy_millis(stats);
        assert!(current >= previous, "device I/O counter moved backwards");
        idle = if current - previous <= 150 {
            idle + 1
        } else {
            0
        };
        previous = current;
    }
    eprintln!("disk idle before pair (at most 150 ms busy in each of the last 3 seconds)");
}

fn busy_millis(stats: &Path) -> u64 {
    std::fs::read_to_string(stats)
        .expect("Linux block-device statistics")
        .split_whitespace()
        .nth(9)
        .expect("milliseconds doing I/O")
        .parse()
        .expect("numeric milliseconds doing I/O")
}

fn median(timings: impl Iterator<Item = Duration>) -> Duration {
    let mut times: Vec<_> = timings.collect();
    assert_eq!(times.len(), RUNS);
    times.sort_unstable();
    times[RUNS / 2]
}

#[cfg(target_os = "linux")]
fn report_physical_copy(path: &Path, backup: Duration) {
    let output = tempfile::tempdir_in(path.parent().expect("benchmark directory"))
        .expect("physical copy output");
    let physical = baseline(path, output.path(), &["--reflink=never"]);
    eprintln!(
        "physical copy reference only: cp {:.2?}, zstd -T0 {:.2?}, sync {:.2?}, \
         backup / physical copy plus compression {:.2}x",
        physical.copy,
        physical.compression,
        physical.sync,
        backup.as_secs_f64() / physical.plain().as_secs_f64(),
    );
    output.close().expect("remove physical copy outputs");
}

fn measure_backup(path: &Path) -> (BackupTiming, PathBuf) {
    let source = Connection::open(path).expect("source");
    source
        .execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA wal_autocheckpoint = 0;",
        )
        .expect("production WAL settings");
    let started = Instant::now();
    let compressing = Cell::new(Duration::ZERO);
    let verifying = Cell::new(Duration::ZERO);
    let prepared = before_migration(source, path, true, &|progress| match progress {
        StoreOpenProgress::Compressing { done: 0, .. } => compressing.set(started.elapsed()),
        StoreOpenProgress::Verifying { done: 0, .. } => verifying.set(started.elapsed()),
        _ => {}
    })
    .expect("snapshot");
    let elapsed = started.elapsed();
    assert!(prepared.from_version.is_some() && prepared.connection.is_none());
    let backup_dir = path
        .parent()
        .expect("database parent")
        .join("migration-backups");
    let mut backups = std::fs::read_dir(backup_dir).expect("backup directory");
    let backup = backups
        .next()
        .expect("snapshot")
        .expect("backup entry")
        .path();
    assert!(backups.next().is_none());
    let bytes = std::fs::metadata(&backup).expect("backup metadata").len();
    (
        BackupTiming {
            elapsed,
            checkpoint: compressing.get(),
            compression: verifying.get() - compressing.get(),
            finish: elapsed - verifying.get(),
            bytes,
        },
        backup,
    )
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
    conn.close().expect("close fixture database");
    File::open(path)
        .expect("source file")
        .sync_all()
        .expect("sync source");
}

fn baseline(source: &Path, output: &Path, copy_options: &[&str]) -> Baseline {
    let copy = output.join("aether.db.copy");
    let frame = output.join("aether.db.zst");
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
    Baseline {
        copy: copy_time,
        compression: compression_time,
        sync: sync_time,
        bytes,
    }
}
