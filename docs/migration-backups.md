# Pre-migration database backups

Opening an existing database with an older schema first creates a
zstd-compressed SQLite snapshot in `migration-backups/` next to that database,
named `schema-<old>-before-<new>-<id>.sqlite.zst`. Fresh databases and
databases already on the current schema do not create another snapshot.
Backups written by older versions are plain `.sqlite` files and are managed
the same way.

The daemon checkpoints committed WAL data and streams the main database
directly into multithreaded zstd while holding the SQLite write lock. If
SQLite cannot pin the checkpointed image, it uses SQLite's backup API to
copy the database in one step. Both paths preserve the row IDs used by
memory search. On supported Linux systems, the backup runs at reduced I/O
priority.

Aether checks that the SQLite header accounts for every byte of the snapshot.
The encoder writes a zstd content checksum, and a decoder verifies the
compressed bytes and decoded length as the frame is written. The compressed
file is published under its final name once the checks and file sync pass.
If copying, checking or syncing fails,
startup fails before migration begins. The backup directory is private on
Unix, temporary files are discarded, and existing snapshots are never
overwritten.

The ignored `pre_migration_backup_5gb` test measures three backup and
reference pairs on one synthetic store and reports their medians. Keep
`AETHER_BACKUP_BENCH_DIR` on the volume you want to measure and allow room for
the fixture and temporary copies. The reference is plain `cp`, `zstd -T0`, and
an output file sync. On Linux, optionally set `AETHER_BACKUP_BENCH_DISK_STATS`
to the block device's `/sys/class/block/<device>/stat` to wait for an idle
window before each pair.

```sh
cargo test -p aether-store --lib pre_migration_backup_5gb -- --ignored --nocapture
```

## Following daemon startup

`aether` prints phase changes and progress to stderr while waiting for
autostart or a detached `aether daemon`. A failed child is reported with its
exit status and the error it left in the startup log.

### Startup log contract (v1)

The daemon replaces the socket's extension with `.startup.log` (for example,
`aetherd.sock` becomes `aetherd.startup.log`). The socket lock holder resets
the log once per start and appends UTF-8 lines. A progress line starts with
`AETHER_STARTUP_V1 ` and ends with a single JSON object and a newline.

```text
AETHER_STARTUP_V1 {"timestamp_ms":1796035410000,"pid":1234,"phase":"compressing","done":134217728,"total":5368709120}
```

- `timestamp_ms` is Unix time in integer milliseconds. `pid` is the
  reporting daemon's process ID.
- `phase` is a string. Current phases are `preflight`, `config`,
  `opening_store`, `backing_up`, `compressing`, `verifying`, `migrating`,
  `checking_store`, `recovering`, `containers`, `runtime`, `binding`, and
  `listening`.
- `done` and `total` are uncompressed bytes for compression and verification,
  the old and new schema versions for migration, and JSON `null` otherwise.
- Updates are written at phase changes and every five seconds during long
  phases, including when the phase or counts have not changed. `listening`
  ends the heartbeat. Readers can skip unrecognized fields and line prefixes,
  and should wait for the newline before parsing a line.
- Detached failures append `AETHER_STARTUP_ERROR_V1 ` followed by a JSON
  object with `pid` and a human-readable `error` string, then a newline. Long
  errors retain the end of the message.

Background storage maintenance, which runs at startup and hourly, keeps at
most the newest `[storage] migration_backups_keep` snapshots (two by default),
whatever their age. Below that cap it keeps the newest `backups_keep` and
anything within `backups_days` (fourteen days by default); `backups_days = 0`
turns off only the age rule. `aether storage` lists the backups' bytes and the
decision for each file. See [storage configuration](configuration.md#storage).

## Backing up on demand

`aether storage backup` writes a verified, zstd-compressed snapshot of the
database to `backups/` beside it (`--output DIR` chooses another directory),
whether or not the daemon runs. It copies with SQLite's online backup API and
uses the same header and zstd checks as a pre-migration snapshot. Storage
maintenance does not delete these
files; remove them yourself when you no longer need them. Take one before an
upgrade you are unsure about, or on a schedule from cron.

If the database is malformed (`aether doctor` reports a failing `store`
check), the backup command may fail too: restore the newest snapshot from
`migration-backups/` or `backups/` as described below. Large message bodies
bloat the database; messages and task objectives above 2 MiB are refused
(attach the content as a file or artifact instead).

## Restoring a backup

`aether stop` waits for the daemon to exit, up to `--timeout` seconds (10 by
default), and exits with 124 if the stop has not finished by then. The daemon holds an
exclusive lock on `aether.db.lock` until its process exits, so run the restore
under that lock: `flock` waits for the daemon to be gone and keeps a new one
from starting until the restore is done.

```sh
aether stop
cd ~/.local/share/aether            # the directory holding aether.db
flock aether.db.lock sh -euc '
  cp aether.db aether.db.before-restore
  zstd -d -f migration-backups/<file>.sqlite.zst -o aether.db
  rm -f aether.db-wal aether.db-shm
'
```

Without `flock` (macOS has none by default), wait until
`lsof aether.db aether.db.lock` lists no process before running the three
commands, and start no daemon until they are done.

The file is a single standard zstd frame, so `unzstd` or any zstd library
gives the same bytes. To look at a snapshot without restoring it, decompress
it to another path and open that read-only.

These are database snapshots, not complete workspace archives. Artifact bytes
remain in the database's sibling `artifacts/` directory, and the images sent
with messages in `aether.attachments/`; retain those directories when
preserving a rollback point. A rollback also requires a compatible Aether
binary and an orderly daemon stop. Do not replace an active daemon's database,
and do not open the snapshot with a newer Aether binary merely to inspect it:
that would migrate the snapshot too. A read-only SQLite connection can inspect
its original schema without changing it.
