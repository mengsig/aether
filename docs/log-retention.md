# Log retention

New logs are kept in a directory per stream below the configured log directory:
`<stream>/segments-v1/events.0.log`. Streams include `aetherd.log`, `aether.log`,
`aether-mcp.log`, and `aether-bridge.log`.

Each stream retains at most seven segments of 16 MiB each: 112 MiB per stream.
Segment 0 is newest; segments 1 through 6 are progressively older. Rotation
happens during writes, including oversized writes, so a busy day cannot create
an unbounded file. Large records may span segments. An OS file lock serializes
writes and rotation across processes; each write reopens the current segment so
a process cannot continue writing to an old or deleted file after rotation.
Write failures are returned and reported on stderr, once per consecutive error
streak. A detached daemon's stderr is `/dev/null`, so records a write failure
refused - a full disk, typically - are kept in memory, up to 4 MiB, and written
in order once the log takes writes again. Records past that are dropped and
counted in one line written in their place. `aether doctor` names the file the
daemon writes now. Logs are diagnostic output, not the durable task/event
recovery store.

Legacy files such as `aetherd.log.<date>` and earlier managed daily logs such as
`aetherd.log/events.<date>.log` are not removed by this change. They may still
have active old-version writers. This is not a bound on the entire data directory:
database, artifact, native-session, backup, and workspace retention remain
separate lifecycles described in [known limitations](known-limitations.md).

Managed segments also rotate by age (fourteen days by default), under the same
writer lock. Archived segments beyond that age are removed on startup or a
write. Active age uses birth time when available, otherwise modification time;
continuously written segments on filesystems without birth times remain bounded
by size. `[storage] logs_days = 0` disables age pruning. See
[storage configuration](configuration.md#storage).

## A full disk

The log shares a filesystem with the store, so a disk that fills is recorded
where it survives: a turn whose write the disk refused is recovered once writes
land again and a `store.write_failed` event goes on its agent. New turns wait
while free space under the store is below `[scheduler] min_free_disk_mib` (by
default the smaller of 5 GiB and 2% of the disk; `0` turns this off), and
start again once it has a tenth more than that. A `disk.low` event marks the
start and `disk.recovered` the end; `aether status`, `aether doctor` and the
TUI status bar show it while it lasts. A daemon that restarts with the disk
clear, or with the floor turned off, records the `disk.recovered` that the
earlier daemon never saw. Turns already running carry on.

## Completed-run history

The daemon checks completed-run history hourly. The default recovery window is
seven days; to retain ten days, add this to `config.toml`:

```toml
[retention]
completed_run_days = 10
```

The value must be a positive integer; zero is rejected. Eligible runs lose their
events, transcripts, snapshots, and associated execution records permanently.
The sweep protects live or recently updated runs, in-flight turns, and runs
referenced by durable state such as artifacts or memory. These protections can
keep a run beyond the configured window. Requests for expired event history fail
explicitly rather than returning an apparently complete empty history.

A finished agent can be woken or reopened in its own session for
`resume_window_days` (30 by default). A run's history is kept
`completed_run_days` (or `storage.event_history_days`) beyond the window, so
a wake just past it can still start a new session from the checkpoint and
history. Engine sessions, and the managed workspaces of agents that ended
inside the window, are kept at least the window. Set it to `0` to keep
only `completed_run_days`; a wake then always starts a new session from the
agent's checkpoint. A wake after the run expired is refused as not found.

Large strings in events (tool output, long messages) are stored once,
compressed, in a side table; expiring the last event that refers to one
removes it. The store uses SQLite's incremental auto-vacuum, and each
maintenance sweep returns free pages to the filesystem after expiry: passes of
8 MiB, each its own short write, in bursts of at most 512 MiB with a 5 s pause
between bursts, so the file shrinks while commits carry on between passes. A store created before this is
converted once when the daemon starts, provided the disk has room for a copy
of it; until then it keeps its size. `aether status` shows the bytes the store
wrote since the daemon started, the database and WAL sizes, and the record
kinds that wrote most (`writes` in `aether status --json`). This history policy does not delete backups, native Claude/Codex session
files, workspaces, or artifact metadata. Filesystem cleanup has its own
[storage policy](configuration.md#storage); neither policy is a total disk-space cap.

## Read-only retention preview

Inspect the connected daemon's current policy and decisions:

```sh
aether retention preview
aether retention preview --json
# An isolated daemon can be selected explicitly:
aether --socket /path/to/aetherd.sock retention preview --json
```

Preview connects to an existing daemon; it does not start one, open/recover the
source store, delete source rows or files, publish staged payloads, append
events, or retry cleanup. Automatic maintenance continues independently. This is a point-in-time
estimate, not a reservation: each run is judged as the store stands, by the
same guards the sweep uses, one run at a time, so preview needs no copy of the
store and works on a store of any size. A sweep that expires one run can free
another that only that run's references protected; preview reports the second
run as protected, and a later sweep expires it. Runtime guards are checked as
each run is evaluated, and a sweep rechecks every guard before deletion.
Judging takes about half a second a run on a store with months of history, so
the first preview after an upgrade can take minutes; the command waits up to
30 minutes for it.

The JSON object contains `at`, `history_before`, `runs`, `eligible_artifacts`,
`history_payload_bytes`, `artifact_payload_bytes`, and `pending_cleanup`. Each
run has a `decision` tagged by `status` (`eligible` or `protected`); protected
runs include the first `reason` in the real retention guard order. `events` and
`rows` count the records an eligible run would lose; protected runs report zero.
Active runs and runs within the age window are included, even though automatic
candidate discovery skips them. Archiving is a view filter, not a retention pin.
There is no separate pinned-run policy.

Reasons come from the deletion path: unfinished work, recent state or events,
memory scope/provenance, approval rules, leases, pending approvals, schedules
(including paused schedules) and occurrences, artifacts, external references,
submission replay records, pending cancellation, in-flight/native engine turns,
and held resources. Only the first blocker is reported, not every reference.
Artifact metadata protects its run even after payload eviction.

`history_payload_bytes` estimates serialized JSON payload bytes removed from
SQLite, excluding indexes, page overhead, and the expiry spans retained for
cursor safety. Freed pages go back to the filesystem at the next sweep.
`artifact_payload_bytes` is the logical size selected by the same artifact
policy as eviction, counting shared digests once. It is not a guaranteed disk
reclamation figure (files can be missing, external, or share other live paths).
Neither figure includes pending cleanup.

`pending_cleanup.pending_unlinks` lists durable unlink retry records, which may
still share live payloads. `pending_cleanup.staged_publications` lists staged
files awaiting publication or startup recovery; some may still have active
publication leases. Preview only lists these records/files and leaves recovery
to its existing lifecycle. Scan/query errors fail visibly rather than yielding
an incomplete report.

## Why a run is kept

Each protection keeps a run that something still needs:

| Reason | Why the run must stay |
| --- | --- |
| unfinished work, recent state change, recent event | A live, waiting or resumable agent, or one that can still be woken in its session, reads its own history. |
| in-flight turn, native engine turn, held resource, lease | A process is still working on the run's agents. |
| pending approval, pending cancellation | A decision not yet applied names the run's agents. |
| memory scope or provenance | A memory's scope and provenance must still lead to the agent, task or event it came from. |
| approval rule | A rule scoped to, made by or revoked by the run's agents is still enforced and audited. |
| schedule, schedule occurrence | A schedule targets, is owned by or spawned the run, and its next firing or record reads it. |
| artifact | Artifact metadata names the agent and task that made it, even after its payload is evicted. |
| external snapshot, invocation, checkpoint or agent checkpoint reference | Another run resumes or replays from this run's snapshot or checkpoint. |
| external or unscoped event reference | An event outside the run names it; expiring the run would leave that history half there. |
| external agent, task or approval reference | Another run's agent, task or approval names this run's agent or task, and reading it would fail. |
| submission replay record | A repeated submission replays its recorded result, which names the run's agent or task. |
| external inbox reference | A live recipient has not read the item yet. |

An inbox item carries its own message, result or error, so once its live
recipient has read it, or the recipient has finished, the item no longer keeps
the run it names: the run expires and the item stays, readable as before.
Before this release every delivered item kept its run for good, so a store whose
runs messaged each other never expired anything (#549).

## Reclaiming an existing store

A store from 1.5.4 or earlier may hold months of history that inbox
references kept. After upgrading:

1. Restart the daemon. It backs the store up, then builds three indexes
   (schema 34). On a copy of an 8.7 GB store this took about four minutes,
   and the compressed backup took 1.7 GB of disk.
2. At the next history check (hourly, `storage.gc_interval_seconds`) the sweep
   expires every run past its window, then returns the free pages in the
   passes above. It runs while the daemon serves requests; no pass holds the
   write lock for longer than one 8 MiB step.
3. `aether retention preview` shows what the sweep will expire, and `aether
   status` shows the database size shrink as the bursts run.

Nothing else is needed. Only runs finished longer ago than
`completed_run_days` plus `resume_window_days` (37 days by default) expire, so
a store whose history is mostly younger shrinks as that history ages. Lowering
`resume_window_days` expires it sooner, at the cost of resuming a woken agent
from its checkpoint instead of its own session. To reclaim the free pages at
once instead of in bursts, stop the daemon, run
`sqlite3 <state dir>/aether.db 'PRAGMA incremental_vacuum;'`, then start it.
