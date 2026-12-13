# Changelog

What each release of Aether brings, newest first. Aether follows
[Semantic Versioning](https://semver.org/spec/v2.0.0.html). The section of a
release is also the text of its GitHub release.

## Unreleased

### Fixed

- **A woken Codex agent keeps its thread (#565).** A turn was reported over
  before its app-server exited, and the server holds the thread's writer
  lock until it does, so an immediate wake such as the completion reminder
  met "thread … already has an active writer" and started a fresh thread
  holding only the task. A turn now ends once the server's process group is
  gone. When a session is lost after all, on Codex or Claude Code, an
  `engine.session_lost` event records the engine's error, and the fresh
  session is sent the transcript since the checkpoint, so the agent
  continues instead of starting over.

## 1.5.6

Released 2026-12-13. Unattended tasks finish with fewer unnecessary turns,
and the daemon keeps saved results readable during a timed shutdown.
Archon 1.7.2 recommends Aether 1.5.6.

`astra` now resolves to GPT-6.3 Astra by default. `gpt-6.2-astra` remains
available by ID, and existing provider overrides that explicitly give it the
`astra` alias keep that choice.

### Before updating

- **A 1.5.5 store opens as is.** Both versions use schema 35. Updating from
  1.5.5 runs no migration and takes no migration backup. A fresh installation
  creates a schema 35 store.
- **1.5.5 can reopen a store written by 1.5.6.** Stop the 1.5.6 daemon before
  starting 1.5.5. No backup restore is needed.
- Stores from 1.5.4 and earlier still migrate to schema 35. See the 1.5.5
  [upgrade notes](https://github.com/mengsig/aether/releases/tag/v1.5.5).

### Fixed

- Unattended agents get guidance to proceed with a stated assumption when
  nobody can answer. Native questions in headless trees get the same guidance
  immediately, so `aether run` can continue. A one-shot worker with no active
  children can finish with its first written result, saving a follow-up turn.
- Agents receive instructions for keeping a service running after the task
  ends and for waiting on native background jobs.
- If the daemon has already saved a result, a delayed SQLite checkpoint no
  longer keeps shutdown waiting. The 1.5.6 stop command reports deferral and
  deadline failures. A 1.5.5 CLI can still confirm a clean stop of a 1.5.6 daemon.

### Benchmark

Terminal-Bench 4 used Claude Sonnet 5.5 at high effort on the 12-task
`seed-20261201` subset, with one trial per task and arm.

| Arm | Passed | Cost per task | Median wall time |
| --- | ---: | ---: | ---: |
| Archon 1.7.2 | 5/12 | $1.30 | 10.6 min |
| Aether 1.5.6 | 4/12 | $0.52 | 5.3 min |
| Native Claude Code | 3/12 | $0.56 | 5.8 min |
| Archon, vendor prompt removed | 3/12 | $1.15 | 9.7 min |
| Aether, vendor prompt removed | 2/12 | $0.54 | 5.8 min |

All paired sign tests had p ≥ 0.5. This 12-task sample did not establish
statistical significance. Costs are notional subscription-equivalent
dollars. Infrastructure failures were excluded and rerun. The Sonnet 5.5
runtime matches the benchmarked build apart from store compatibility and
retention. The Astra catalog update does not affect these Sonnet trials.

## 1.5.5

Released 2026-12-11. Event reads are faster on large stores, old finished runs
expire again, and retention preview works without copying the database into
memory. The workspace and Python and TypeScript clients are 1.5.5. The wire
protocol is version 26 and the store schema is version 35.

### Before updating

- **First start runs a one-way upgrade to schema 35.** The daemon takes a
  compressed backup in `migration-backups/` beside the database before
  building the read indexes. On a copy of an 8.7 GB store, the backup used
  1.7 GB.
- `archon update` and `aether update --yes` confirm this migration automatically.
  A plain `aether update` asks first. In Archon 1.7.1 and earlier, the chat
  command `/upgrade aether` stops at that question. Run `archon update` in a
  terminal instead.
- **The hourly sweep expires eligible finished runs and gradually returns their
  disk space.** To reclaim already freed pages sooner, stop the daemon and run
  SQLite's incremental vacuum as described in
  [Reclaiming an existing store](docs/log-retention.md#reclaiming-an-existing-store).
- **Downgrading to 1.5.4 requires restoring the pre-upgrade backup.** The 1.5.4
  daemon refuses to open a schema 35 store. Stop the daemon and
  [restore the backup](docs/migration-backups.md#restoring-a-backup)
  before starting 1.5.4. The restored store contains data up to the backup.

### Fixed

- **Finished runs expire although an inbox item names them (#549).** An inbox
  item carries its own message, result or error, so it keeps the run it names
  only while its live recipient has not read it. The item itself stays.
  Before, every delivered item kept its run for good, and a store whose runs
  messaged each other expired nothing.
- **Reading an agent's events of one type no longer walks every event of that
  type (#549).** The children's half of the read went down the store-wide type
  index: 15 to 97 s per call on an 8 GiB store. It now seeks the agent, and
  takes milliseconds.
- **A snapshot body that is not JSON no longer stops the schema 34 upgrade
  (#552).** The snapshot task index skips such a body; before, one such row
  failed the migration and the daemon refused to start.
- **Retention checks use indexes for snapshots and invocations.** A separate
  index lets retention check damaged snapshots for task references without
  reading valid taskless snapshots for every run.
- **`aether retention preview` works on a store of any size.** It judged runs
  on an in-memory copy of the store and failed past 256 MiB; it now judges
  each run as the store stands. A run freed only by another run's expiry shows
  as protected until a later sweep expires it. The command waits up to 30
  minutes for the reply instead of 60 s.
- **Freed pages return to the filesystem in bounded bursts.** A sweep reclaims
  in 8 MiB passes, each its own write, until none are left, pausing 5 s after
  every 512 MiB; before, it stopped after 512 MiB per sweep.

## 1.5.4

Released 2026-12-10. The runtime from the 1.5.1/1.5.2 line, which scores best
on the corrected v3.1 grader, plus explicit wake and reopen of finished agents.
1.5.4 carries the runtime changes of 1.5.1 and 1.5.2 that 1.5.3 left out; the
three wait fixes of 1.5.3 (#474, #475 and #507) shipped in 1.5.1 and are in it
too. The workspace and Python and TypeScript clients are 1.5.4. The wire
protocol is version 26 (oldest accepted client 17) and the store schema
version 33, as in 1.5.0 to 1.5.3; the new wire fields are additive.

**Measured.** On the hard set v3.1, which re-grades the same v3 runs with two
grader bugs fixed, the 76 paired Haiku blocks every arm ran passed: an
unpublished pre-merge build of `next` carrying this runtime (it reports 1.5.1)
72 (94.7%), Aether 1.5.3 68 (89.5%), Aether 1.5.0 65 and native Claude Code 65
([benchmarks](docs/benchmarks.md#hard-set-v31-v3-graded-correctly)).

**Release bench.** The 1.5.4 release bench on the hard set v3.1 with Claude
Haiku 5.5, 110 paired blocks, passed 102 for Aether 1.5.4, 95 for Aether 1.5.3
and 94 for native Claude Code; 1.5.4 against 1.5.3 is not significant
(p=0.17). The trade-off: more passes for slightly more cost and time, a median
of $0.0402 per block against 1.5.3's $0.0372 (+8%) and 159 s against 145 s
([benchmarks](docs/benchmarks.md#aether-154-on-the-hard-set-v31)).

### Before updating

- **From 1.5.3: agent memory throttling is off by default again (#500).**
  With `[resources] agents_memory_high` unset, the agents' slice gets
  `MemoryHigh=infinity`, not 1.5.3's default of 8G. Set a size such as
  `agents_memory_high = "8G"` to keep a limit. An update from 1.5.0 changes
  the default the same way; from 1.5.1 or 1.5.2 it stays `infinity`.
- **1.5.3's notes do not apply to 1.5.4.** An update from 1.5.0, 1.5.1 or
  1.5.2 also shows them: 1.5.4 accepts `[model] claude_oauth_token_file`
  again (#477), so do not remove it, and `agents_memory_high = "off"` is no
  longer needed to stay unlimited. From 1.5.3, the 1.5.1 and 1.5.2 changes
  come back; read those sections.
- **A 1.5.0 to 1.5.3 store opens as is.** All use store schema 33, so 1.5.4
  runs no migration and takes no backup.
- **Rolling back to 1.5.3 needs a config edit.** Stop the 1.5.4 daemon,
  install 1.5.3, remove `[retention] resume_window_days` and
  `[model] claude_oauth_token_file`, then start the daemon; see
  [Updating](docs/install.md#updating).

### Added

- **Wake a failed or completed agent.** `aether wake AGENT_ID [MESSAGE]`, or
  the protocol `wake` command with an optional `message`, brings the agent
  back in the same conversation; no successor is created. With a message, the message becomes
  a new task's objective and the agent's next input. A completed agent woken
  without one gets a new task with its old objective; a failed agent woken
  without one opens no task, as before; 1.5.2's `aether wake` opened no task
  for a completed agent either. The ended task keeps its outcome. The
  new task reports to the old task's creator, and the live creator and parent
  are told of it. Feature `wake_message`: the Rust, Python and TypeScript
  clients refuse a wake message to a daemon that does not announce it.
- **A keyed `wake` converges.** `wake` takes an `idempotency_key` (feature
  `wake_key`): a retry with the same key and message returns the first wake's
  agent and task and opens no second task, even after the woken work ended. A
  different message under the same key is refused. The Rust client keys a
  wake it sends over SSH, and `wake_keyed` takes a key.
- **`[retention] resume_window_days`, 30 by default.** Within it a wake
  resumes the agent's own engine session. Finished-run history is kept
  `completed_run_days` (or `event_history_days`) beyond it, engine sessions at
  least as long as it, and the workspace of an agent that can still be woken
  is not collected. Past it the wake drops the session, folds the transcript
  into a checkpoint first, and tells the agent it starts from that. `0`
  always resumes from the checkpoint.
- **Additive wire fields.** A `task_completed` inbox item names the `agent`
  whose task ended. `TaskResult.ended_without_completion` marks a result
  taken from a turn that ended in plain text; 1.5.1 and 1.5.2 wrote it as
  `implicit`, which is still read.

### Changed

- **A subtree pause or resume covers finished agents.** It stamps or clears
  the completed and failed agents beneath its root without moving them, so an
  agent woken later, by a wake or by a message that revives it, is held
  exactly like its live siblings (1.5.2's revival dropped it); `aether agents`
  shows `paused` on such finished agents. This daemon marks each stamp it
  keeps, as the agent ends and whenever a subtree pause or resume covers it,
  with the store's writer epoch; an open that finds the event log advanced by
  an older release, which does not record its writes, starts a new epoch. A
  finished agent without a mark of the current epoch, as one an older daemon
  ended or passed by, fails safe when woken: it is held under the nearest
  ancestor whose subtree pause its tree still records, so it never runs while
  a live agent there is held by a pause rooted above it. Such a hold can
  outlast a pause an older daemon lifted; one `aether resume ROOT --subtree`
  clears it. Nothing is migrated and no start reads the event history for it.
  A wake that comes back paused names the agent whose pause holds it and how
  to lift it.
- **`aether set` (`update_agent`) accepts completed agents**, as in 1.5.2,
  so a worker that reached a limit can be raised before it is woken.

### Not included

The wake/reopen work of #537 and #539 was written for the 1.5.0 runtime. These
parts of it change how normal runs behave and are left out of 1.5.4:

- **(a)** `complete_task` is not refused while the agent has live children,
  and it takes no `cancel_children` argument.
- **(b)** A text-only end with live children is not told that its text
  reached none of them; 1.5.2's text-only end (#513) is kept as it was.
- **(c)** A child's message does not wake its parent in every `wait_for`;
  which waits it ends is unchanged from 1.5.2.
- **(d)** Creating, restarting or waking a child is not refused while its
  parent's task has settled but the parent is still running.
- **(e)** A `send_message` to a completed agent does not reopen it on a new
  task. It revives the agent as in 1.5.2 (#521): the completed task keeps its
  result and no task is opened, because a parent in a normal run may be
  waiting on that task's id. Only an explicit wake (`wake`,
  `aether wake`) reopens a completed or failed agent on a new task.

## 1.5.3

Released 2026-12-10. The 1.5.0 runtime plus three wait fixes, nothing else.
On the hard set v3, 220 paired Haiku trials passed 105 for 1.5.0 and 98 for
the 1.5.1 candidate (see 1.5.1), and the 1.5.2 runtime changes cost tokens
with no accuracy gain, so later runtime changes are left out and 1.5.2 is not
released. On the same set 1.5.3 uses about 15% fewer tokens than 1.5.0 at
statistically indistinguishable accuracy. The raw v3 grader had two bugs (the
reorder `missing` check and the migrate reference's pairwise fold of extra
keys); v3.1 fixes them. Re-graded under v3.1 (same runs, no rerun), 1.5.0
passed 311 of 353 blocks (88.1%) and 1.5.3 330 of 378 (87.3%), unpaired and
not significant; on the 76 blocks every arm ran, 1.5.0 passed 65 (85.5%),
1.5.3 68 (89.5%) and native Claude Code 65 (85.5%)
([benchmarks](docs/benchmarks.md)). The
workspace and Python and TypeScript clients are 1.5.3. The wire protocol is
version 26 and the store schema version 33, as in 1.5.0.

### Before updating

- **Remove `[model] claude_oauth_token_file`.** 1.5.3 does not support the
  long-lived Claude token file of 1.5.1 (#477). `[model]` rejects unknown
  keys, so a config that still sets it fails to load and the daemon does not
  start.
- **Agent memory throttling is on by default again.** With
  `[resources] agents_memory_high` unset, the agents' slice gets the 1.5.0
  default `MemoryHigh=8G`, not the `infinity` of 1.5.1 (#500). Set
  `agents_memory_high = "off"` to keep it unlimited.
- **A 1.5.1 or 1.5.2 store opens as is.** All three use store schema 33, so
  1.5.3 runs no migration and takes no backup. Settings only those versions
  write, such as a delegated agent's preamble, are ignored.

### Fixed

- **`wait_for` refuses a wait on yourself (#474).** A `tasks` list holding the
  caller's own task id, or a `message_from` of its own agent id, is refused at
  once instead of sleeping until the deadline.
- **`wait_for` refuses a sender that can never reply (#475).** A
  `message_from` naming an agent that was never started, has finished or is
  unknown is refused unless a message from it is already in the inbox.
- **Parent and child wait deadlocks end (#507).** A message from the agent
  owning an awaited task wakes the waiter, and a wait cycle ends with a notice
  naming who waits on whom: a parent waiting on a child's task is woken, while
  the child keeps waiting for its answer. `wait_for` refuses a wait on an
  ancestor's task and the ancestor's side of a cycle. Cycles across groups of
  alternative waits (#523) are not detected in 1.5.3.

### Not included

The runtime changes of 1.5.1 and 1.5.2 are not in 1.5.3, among them #476,
#477, #480/#487, #482, #483, #499 to #506, #513, #515 and #520 to #534.

## 1.5.2

Not released: 1.5.3 ships the 1.5.0 runtime instead. A sandboxed Codex turn can commit again, completed
workers can be revived in the same session, long runs keep more of their tool
evidence through compaction, and the TUI marks posted notices and new entries.
The workspace and Python and TypeScript clients are 1.5.2. The wire protocol
is still version 26, as in 1.5.1.

### Added

- **A host can give every delegated agent a fixed preamble.**
  `AgentConfig.child_preamble`, set at `create_agent`, is prepended verbatim
  and delimited to the instructions of every child the agent delegates, and
  descendants inherit it. A child keeps it in `config.inherited_preamble`,
  apart from its instructions, so updating those keeps the preamble. Over
  16 KiB, or blank, the create is refused. Feature `child_preamble`; the Rust
  client refuses either field, in `create_agent` or a spawn schedule's
  config, to a daemon that does not announce it.
- **Compaction keeps evidence from tool results.** A checkpoint now carries
  bounded diagnostics, exit statuses, source locations and pointers to the
  full output of folded tool results, so later turns can recover verified
  facts without rerunning the tool.
- **Reasoning carries across turns on the Responses API.** Opaque reasoning
  items stay with the model and provider that produced them and are replayed
  on later requests, never shown in snapshots or diagnostics.
- **The TUI marks posted notices and new entries.** Notices (outcomes,
  decisions, blockers, gates, merges, command results, messages) sit under
  their own dashed header. A `── N new ──` divider marks entries that arrived
  while you were away, and the footer shows `N new ↓` while you are scrolled
  up.
- **The release bench can compare the direct API adapters** with the
  CLI-backed runs on the same paired tasks.

### Changed

- **A prose-only end gets one completion reminder when another turn is
  available.** A one-shot native or API agent gets the reminder in the
  same conversation. Once it receives the reminder, a prose-only end
  completes the task implicitly. A first answer on the last allowed turn
  completes immediately. The task result carries `"implicit": true` and the
  creator's inbox prompt labels the completion. The worker ends in the
  terminal `Completed` state. The parent or task creator can resume it with
  a message, and `aether wake` resumes any wakeable completed worker. The
  same session continues, with a new process generation. Previous hand-offs
  stay with their recorded owners through revival and crash recovery.
- **A call that parks the turn no longer parks under open calls.** A native
  `wait_for`, `ask_user` or waiting `delegate` sent while other calls of its
  turn have no result yet is refused with an error naming them, rather than
  ending the turn and dropping them. A call counts from the engine's first
  report of it (Claude's streamed tool start, Codex's start of an MCP tool
  call) until its own result.
- **Codex MCP tool calls are recorded when they start.** `codex exec` MCP
  calls used to appear only once complete; they are now open calls while
  they run, as they already were under Claude Code and the Codex app server,
  so the tool-call time bound applies to them and the stall watchdog does
  not count them as silence.

### Fixed

- **Provider cache prefixes stay stable.** Stable assignment and checkpoint
  text now comes before live state, and tool order is deterministic, so turn
  counters and inbox updates no longer invalidate the cached prefix. OpenAI
  cache capabilities and receipts are honored.
- **`grep` and `glob` previews are bounded while collecting.** Huge lines or
  match sets no longer use unbounded memory, result locations and glob order
  are kept, and a cancelled search stops walking and reading ignore files.
- **Offline sandbox helpers are found on the daemon's `PATH`.**
- **A sandboxed Codex turn can commit.** Codex keeps every Git directory
  read-only, even inside its writable roots, so `git add` failed with
  `index.lock: Read-only file system` in a plain checkout and in a linked
  worktree, such as an isolated child workspace. Workspace-write Codex turns
  now also get the workspace's own Git directory
  (`git rev-parse --absolute-git-dir`) and its shared one
  (`--git-common-dir`) as writable roots. A workspace in no repository gets
  neither, and a Git directory that holds the workspace is never added.

- **Wait cycles are found over every wait at once.** A parent waiting
  on any one of several children (`any`, `at_least`) that each wait for its
  message is now woken and refused like one waiting on all of them, with a
  notice naming every child. A native `wait_for` beside a running background
  job is no longer ended as a cycle, since the job's end ends it. Checking a
  `wait_for` reads only the waits it depends on, never through a branch
  already met, so an unreadable inbox row elsewhere no longer fails it; a
  scheduler pass reports such a row as a problem and still ends every cycle
  not through it, and a failed notice commit in the same pass no longer
  hides that problem or the parked notices.
  A branch already met (a passed deadline, a finished task) no longer makes a
  wait look stuck or names its agents, and a notice names every link of the
  cycles it ends. A held `delegate`, or a native `wait_for`, that an urgent
  message ends early now returns the agent to its wait after a reply that only
  acknowledges it, and the reply says so without also asking for a new wait; a
  wait its job or deadline ended is not kept, and a new wait replaces the kept
  one. Only the look that ended the wait decides: it stays kept if the urgent
  item stops being urgent while the turn queues for a slot, and an urgent item
  arriving only then keeps no wait an ordinary message ended. The kept wait,
  native or parked, parks again only on its unmet part, so an answer the turn
  took in counts. The restored wait still honors a deadline that comes due
  during reduction. A failed read while deciding, or while naming who has not
  written, is an error, never "not yet"; a task read fails a wait only when its
  unmet part needs that task. The cycle check uses only tasks in the unmet part
  to classify messages as urgent. A native wait's cycle notice ends
  the wait, not the turn; its event still queued when the daemon stops is lost,
  as the wait is, since a restart does not resume the engine's turn.
- **Local CI can use one host-wide slot count.** Aether reads the shared
  `${XDG_RUNTIME_DIR:-/tmp}/heavy-ci/slots` policy before joining the queue.
  A valid policy overrides `CI_HOST_SLOTS`, so jobs can use any free slot
  even when they start with different environment settings.
- **Daemon restart failures keep the connected daemon's identity.** Startup
  reports a failed restart even if its socket alias has disappeared. Update
  JSON distinguishes an unsent shutdown, an unconfirmed exit and a confirmed
  exit. Recovery uses the original launcher and settings so the daemon
  opens the same database.

## 1.5.1

Released 2026-12-02. Fixes for parent and child wait deadlocks, daemon
restarts after updates, agent temp cleanup, the Codex sandbox on Linux and
daemon stop, plus a long-lived Claude token file and agent memory throttling
off by default. The workspace and Python and TypeScript clients are 1.5.1.

**Measured.** On the hard set v3 against the native CLIs, 220 paired trials on
Haiku passed: native 90, Aether 1.5.0 105, Aether 1.5.1 candidate 98. A
Luna run, stopped after 129 of 220 trials, passed: native 47, Aether 1.5.0
55, Aether 1.5.1 candidate 56, Archon 56. The candidate is not worse than
native; its comparison with 1.5.0 is inconclusive.

**Agent memory throttling is off by default (#500).** The first engine scope resets
the shared slice's old 8 GiB runtime default to `MemoryHigh=infinity` when
`agents_memory_high` is unset. Explicit limits still apply across all daemons
in the same systemd user manager. `aether status` and `aether doctor` now
report signs of throttling or high memory pressure when a limit is configured.

### Added

- **A long-lived Claude token from a file (#477).** With `[model] claude_oauth_token_file`
  set, every Claude Code child gets that token (from `claude setup-token`) as
  `CLAUDE_CODE_OAUTH_TOKEN`, so concurrent children no longer race on the
  shared login's refresh-token rotation. The file is read at each spawn and
  must be a regular file owned by you with no group or other permissions. The
  token never reaches argv or settings, and is masked in the child's output.
  Unset, nothing changes. See [docs/engines.md](docs/engines.md).

- **Held-out release-bench tasks (#485).** Select `SET=held-out` to compare Aether's
  release candidate with the native CLIs on an independent 20-task coding set.
  The pilot left the set in diagnostic mode (`ALLOW_OFF_TARGET=1`).
  The default stays v2.

- **Codex parity measured (#484).** On the hard set v3, Aether on Luna (low effort)
  passed 92 of 220 paired trials against native `codex exec`'s 86 (+2.7
  points, one-sided 95% lower bound -4.1, no timeouts), so it meets the native
  rule; it takes about 1.5x the time and 1.7x the cost
  ([bench/results-codex-parity](bench/results-codex-parity/README.md)).

- **The release bench holds Aether to the native CLIs (#482).** A model passes only
  when the one-sided 95 % lower bound of Aether's paired pass rate minus the
  plain CLI's is above -10 points on at least 200 paired trials. A release
  PASS requires a counted result for every planned cell. Missing or
  infrastructure-excluded trials make the comparison INCONCLUSIVE and can
  be rerun by resuming the same run after an outage. A complete comparison
  that misses the bound or the 200-pair minimum is FAIL.
  `make bench-release` now defaults to `REPEATS=2` and `BUDGET=40`, about
  twice the run time and spend.

- **Native-parity ablation (#482).** Release-bench arms such as `new-no-mcp` run the
  candidate with one of Aether's additions off, through the opt-in daemon
  variable `AETHER_PARITY_ABLATE` (unset, nothing changes).
  `evals/release_bench_parity.py` diffs what each engine is launched with and
  tabulates the arms.

- **Launch-path ablation and a clean bench environment (#482).** The arms
  `new-launch-off` and `new-all-off` bisect what Aether
  changes when it starts Claude Code, and a bench started inside an agent
  session no longer passes that session's variables to any arm.

- **One release bench for Aether and Archon (#478).** `make bench-release` takes
  `ARCHON_OLD` and `ARCHON_NEW` and runs the native CLIs, Aether old and new,
  and Archon old and new on the same tasks in one parallel run, sized to the
  host. The report gates both releases, holds Archon to at least plain
  Aether's pass rate (the parity line), and adds a failure digest by category
  that names no task. A harder task set is added beside the default one.

- **Release-bench trials keep their evidence (#481).** Each trial of every arm now
  writes a bounded `evidence/` bundle (2 MiB at most), with the bench's known
  credential values redacted, beside its result: the agent transcripts (per
  agent for Aether and Archon), every hidden check's name and verdict with the
  failing output, the final diff, the workflow's status and error, and for
  Archon its stage, agent and review records. The report directory gains `failure-details.md`, listing the failing
  checks and last status message of each failed trial.

- **Release-bench harness (#508, #509, #510).** A run caps the combined
  memory of its trials, a `sol` tier runs `gpt-6.2-sol` at medium
  effort, and every arm gets the same runaway and hang guard instead of a
  spend budget inside the harness under test.

### Fixed

- **Codex sandbox scopes on Linux (#506).** A file in a delegated
  `allowed_paths` no longer becomes a Codex writable root, which made the
  Linux sandbox fail before it ran a shell, including in linked worktrees.
  Directory roots still reach Codex, and invalid sandbox paths are refused
  before the child is created.
- **Parents and children no longer wait on each other forever (#507).** A parent
  waiting on a child's task now wakes when that child messages it, and its wait
  resumes after the turn. `wait_for` refuses a wait on an ancestor's task, as it
  already did for the caller's own. A child may still wait for a message from a
  parent that waits on its task: the scheduler's next pass finds the cycle and
  ends the parent's wait with a notice naming who waits on whom, while the
  child keeps waiting for the answer. A parent's wait that would close such a
  cycle again is refused. Cycles of message waits alone end every wait in them.

- **Bare `aether` no longer keeps a client for a daemon it stopped (#505).** When the
  older daemon was stopped for a restart and its replacement fails to start,
  startup and `aether update` now fail with what happened, why, and the `aether --socket <path>
  daemon` command to start it.
- **Updates find older running daemons (#504).** `aether update` offers to restart
  unmanaged daemons on their own sockets. `--yes` skips the confirmation.
  Managed daemons get their manager's restart command, such as
  `archon daemon restart`. Version and feature mismatch hints name the
  socket and the manager when known. `aether daemons` lists local processes,
  versions, sockets and managers on Linux and macOS.

- **Agent temp cleanup pauses for daemon shutdown (#503).** Large leaves can resume
  after restart, even if their owner's history has expired. A temporarily
  missing or changed root keeps the cleanup receipt. Previews tolerate a leaf
  disappearing during cleanup, and a leaf with scratch but no ownership
  marker reports how to recover it safely.

- **Large agent temp directories are collected in batches (#502).** Preview and
  cleanup handle leaves over 10,000 entries. Cleanup releases the daemon's
  admission locks between batches and can finish a claimed leaf after its
  owner history expires.

- **Daemon startup shows progress through database upgrades (#501).** The daemon
  appends phase updates and heartbeats to its startup log, and `aether`
  shows progress while it waits. Pre-migration backups stream a checkpointed
  store into multithreaded compression when possible and verify the result
  before changing the schema.

- **Agents can delegate to a stronger model (#499).** `delegate` accepts any
  model tier by default, including above the caller's tier. Explicit
  delegation policy limits still apply, including model lists for exempt
  roles. A child on the caller's own frontier model still needs a `reason`
  unless the policy names the model for its role.

- **A refused Claude sign-in is retried, then suspends as `provider_auth` (#477).**
  "Failed to authenticate" and a token that "could not be refreshed" are now
  classified as auth failures. A Claude Code turn refused its sign-in relaunches
  the CLI up to four times after jittered waits before suspending, and once
  one turn gave up the others suspend at once. The suspension, its block
  reason, `provider_usage` and a failed task carry `provider_auth` and the
  provider. Before, such turns failed as unknown.

- **Fair native reference and bounded trials (#482).** Native parity now compares
  against the CLI without its model-visible spend note, while the external
  spend guard remains in force. Solver and grader process trees each run under
  a cgroup memory limit (10 GiB by default since #508); an OOM ends that
  trial and is reported separately.
  A user systemd manager and cgroup v2 memory controller are required.

- **`aether stop` waits for a local daemon to exit (#483).** It reports
  `"stopped": true` in `--json` once it confirms local exit. A remote stop
  returns as soon as the daemon accepts the request (`"stopping": true`).
  `--timeout` gives the command 10 seconds by default. Set it to 0 to
  allow 10 seconds for acceptance and skip waiting for local exit.
  The limit covers connecting, the handshake, the request, confirming a
  refusal and waiting for local exit. If the deadline expires, the command
  exits with code 124 and says how far it got. An accepted stop continues
  in the daemon after the command returns. A local stop waits for the very
  process that accepted it, so a replacement daemon does not hold it
  up. A daemon that exits but records that its stop left agent processes,
  connections or store writes unfinished fails the stop with exit 1 and
  names what was left. The daemon writes that record, per process, to
  `<socket>.stop.<pid>.json` beside its socket; every stop waiting on that
  daemon reads it, and the next daemon start drops records over 2 hours old. The daemon now gives
  cancelled turns at most 5 seconds and its agents' processes at most 3
  seconds between SIGTERM and SIGKILL. Before, `aether stop` returned at
  once while the daemon could take over 10 seconds to exit after a run,
  waiting out the 10-second grace of a process that ignored SIGTERM.

- **A teardown error no longer fails a graded release-bench trial (#479).** A
  trial whose workspace passed every hidden check counted as failed when its
  daemon's stop timed out. The workspace is now graded whatever teardown did,
  the stop is retried once with a longer timeout, and a teardown error that
  remains is a `harness_cleanup` flag, shown in the report and the failure
  digest, that changes no grade. It drops the trial as an infrastructure
  error only when the workspace could not be graded.
- **`wait_for` refuses a wait on yourself (#474).** A `tasks` list holding the
  caller's own task id, or a `message_from` of its own agent id, is refused at
  once with an error saying to finish the task with `complete_task` or wait on
  a child's task id. Before, the agent slept until its deadline, since its own
  task cannot finish while it waits.
- **An agent under a run node is no longer told to ask its parent (#476).** The
  asking guidance names the parent only while it is a live agent that can
  answer. Under a never-started run node, a finished parent or a missing
  record it says to decide, state the assumption, and finish or fail the
  task, or use the host's question tool. Before, it still told the agent to
  `send_message` the parent and `wait_for` its reply.
- **`wait_for` refuses a sender that can never reply (#475).** A `message_from`
  naming an agent that was never started (such as a pipeline's run node),
  has finished, or is unknown is refused at once, saying to decide and state
  the assumption, finish the task, or ask through the host's question tool.
  A refused bare wait also names a parent that cannot answer. Before, a stage
  agent that asked its run node slept until its deadline. A message such a
  sender already delivered still wakes the wait, and waits on a live agent
  are unchanged.

## 1.5.0

Same code as 1.4.4. Minor version for the joint release with Archon 1.7.0,
validated on release set v3 against the native CLIs.

## 1.4.4

Released 2026-11-27. A new, opt-in engine: Antigravity, Google's `agy` CLI
(#468, with its session-ownership fix #469). The workspace and Python and
TypeScript clients are 1.4.4.

### Added

- **Antigravity engine.** Aether drives Google's `agy` CLI (1.5.18 or newer)
  over its Agent Client Protocol server (`agy acp`), with Aether's harness
  tools, approvals, resume, interrupt and token usage. It adds the Google
  models `antigravity/gemini-4-hydrogen`, `gemini-4-neon`, `gemini-4-carbon`,
  `gemini-4-argon` and `gemini-3.8-flash`, where effort picks agy's matching
  variant.
  - *Enabling it:* install `agy` 1.5.18 or newer and run `agy` once to sign
    in; `aether doctor` then reports the engine, or says that agy is not
    signed in, or shows agy's own error when `agy models` fails otherwise. Aether never reads agy's credentials or keyring and never
    edits its global config. agy is probed after Claude Code and Codex, so
    it never delays the daemon's start.
  - *Opt-in:* the Google models carry no tier and no price, so they are never
    an automatic default or fallback. An agent runs on one only when it names
    it, for example `aether run "Your task" --model
    antigravity/gemini-3.8-flash`.
  - *The original provider comes first:* agy's Claude and GPT models
    (`antigravity/claude-opus-5-5`, `antigravity/claude-sonnet-5-5`,
    `antigravity/gpt-oss-120b`) are secondary routes. When an agent is
    created on one, or names one as a fallback, Aether uses the vendor's own
    provider whenever it is usable: its engine (`claude-code` or `codex`)
    first, else its signed-in API (`anthropic` or `openai`). It keeps the
    route through agy only when neither is usable, or when the API would put
    a fallback of a subscription agent on a separate bill. An agent that has
    not started an agy session yet is moved to the original before its turn,
    with the API sign-ins read again, so an `aether login` or `aether logout`
    in between counts. A delegated child runs the route its parent's
    delegation policy admitted: if the policy names only the agy model, the
    child stays on agy. An agent's spawn schedule routes each occurrence's
    child the same way when it fires, on freshly read sign-ins, and checks
    the engine of that route, not of the model the template names.
  - Antigravity turns take no mid-turn messages and have no native
    compaction, and a scope that denies network access is refused, because
    agy has no network sandbox. See [docs/engines.md](docs/engines.md).

## 1.4.3

The workspace and Python and TypeScript clients are 1.4.3.

### Added

- **Agents run at low priority.** On Linux every engine scope joins
  `aether-agents.slice` with `CPUWeight=20`, `IOWeight=20` and
  `MemoryHigh=8G`, so agents' builds and tests yield to the person's own
  programs and are throttled, never killed, under memory pressure. Set by
  `[resources] agents_cpu_weight`, `agents_io_weight` and
  `agents_memory_high`; `"off"` turns one off. `aether status` and
  `aether doctor` show the effective values; without systemd nothing changes
  and doctor says so.
- **`make ci` waits for memory and runs at low priority.** The host CI slot
  waits for `CI_MIN_FREE_GIB` (6) GiB of available memory, at most
  `CI_MEM_WAIT_MAX_MIN` (30) minutes, then runs the command in a
  `systemd-run --user --scope` with `CPUWeight=20`, `IOWeight=20` and
  `MemoryHigh=$CI_MEMORY_HIGH` (6G) under `nice` and `ionice`, and sets
  `NEXTEST_TEST_THREADS` and `RUST_TEST_THREADS` to `CI_TEST_THREADS` (4).
- **Agents can schedule their own children.** `create_schedule` takes `spawn`
  in place of `target`: `delegate`'s arguments for a child (`role`,
  `objective`, `model`, `effort`, and optionally `name`, `instructions`,
  `leaf`, `host_context`, `workspace_root`, `allowed_paths`, `network`). Each
  occurrence is that `delegate` call made with `wait=false` and admitted by
  the same code, so the child is the creator's child in the creator's run:
  inside its delegation policy, `max_parallel`, tier ceiling and scope, under
  its budgets and `[scheduler] run_budget_usd`, with its host context and a
  child's messaging reach. Creating and firing a spawn schedule require
  access to `delegate`. A gated creator's child must keep its required
  approvals and use an engine that can enforce them. A template `delegate`
  would refuse is refused when the schedule is created. A refusal at firing
  ends the schedule and records the reason. An occurrence is skipped while
  the previous child's subtree is live, the creator is paused or the creator
  is at `max_parallel`. An occurrence whose engine is unavailable or whose
  latest probe failed stays due while the daemon probes the engine again, and
  is skipped if that probe fails too. Provider credentials are checked when
  the schedule is created, not per occurrence. `max_deliveries`, pause, resume
  and cancel work as for any timer. The schedule ends with its creator, and a
  bare `wait_for` does not wait on it. Schedules that start a fresh root run
  stay operator-only, and `aether schedule create` is unchanged.

### Changed

- **Cost accounting and delegated task rollups (#451, #456).** Codex token
  rates can be configured as estimates without presenting subscription usage
  as incurred cost. Tasks report their own usage and descendant rollups;
  incomplete costs preserve known floors and unknown coverage, including
  partial requests, while budgets can enforce known costs on unpriced links.
- **Delegation fallbacks (#453, #455).** Delegated agents can use explicit
  fallback chains; every link must pass the caller's policy, model-chain and
  inherited approval checks.
- **Dependencies updated (#448, #462).** Cargo and CI dependencies were
  updated, retaining a compatible Unicode width version for terminal layout.
- **CI resource controls hardened (#463, #464, #465).** Memory waiting and
  low-priority execution also apply without a host slot; probes are bounded
  and memory limits validated. `IOWeight` requires the `io` controller to be
  delegated to the user manager.

### Before downgrading

- **Cancel agent spawn schedules before downgrading to 1.4.2 or earlier.** An
  agent's spawn schedule that is active, paused or failed is stored in a
  shape those releases refuse, so that none of them runs it as an operator's
  schedule, in a fresh root run outside its creator's policy and budgets. A
  daemon that old then fails to list schedules and fires none while such a
  schedule is due. Find them with `aether schedule list --json` (an `owner`
  that is an agent, and a `spawn`) and cancel each with
  `aether schedule cancel` first. Cancelled and exhausted schedules, delivery
  schedules and an operator's spawn schedules are stored as before.
  [Upgrading](docs/upgrading.md#downgrading-with-agent-spawn-schedules) has
  the steps.

### Fixed

- **Named provider limits trigger fallback (#452, #454).** Provider messages
  such as "You've hit your <name> limit" are classified as `UsageLimit`,
  while transient rate limits retain their existing classification.
- **A tool call Claude Code streams after a mid-turn `result` is served,
  not lost.** Aether ended the turn and closed stdin at Claude Code's first
  `result`. A tool call streamed 2 seconds later then failed inside Claude
  Code with a bare "Connection closed", and nothing woke the agent. Aether
  now holds a successful result that owes nothing for 5 seconds. Any output in that
  window continues the turn.

- **A dropped tool connection no longer ends in a bare "Connection
  closed".** The daemon reconnects a dropped MCP server, and the engine
  bridge reconnects to the daemon, with bounded backoff and a bounded connect
  and handshake. A call the drop interrupted is replayed only when its tool
  is classed `read_only` or `idempotent_mutation` in config. Any other call
  fails as a structured `tool_transport_failed` error, naming the tool,
  whether a retry is safe and the cause. An HTTP error answer, a malformed
  body or a timeout is reported as itself, not replayed. A turn that ends on
  a failed tool call is recorded as a `turn_ended_after_tool_error` custom
  event. Codex turns record it too when an MCP tool's result carries
  `isError` on a completed item.

- **One-shot delegation preserves the caller's approval gates and tool
  exposure.** Admission refuses engines that cannot enforce the required
  approvals. Existing children are held to their ancestors' gates when they
  run again, and isolated workspace grants must stay inside the snapshot.
  Ordinary `delegate` calls keep their read-only approval classification.

- **A child's scope is checked where its paths lead.** `delegate` and
  `create_agent` compared a child's `workspace_root` and `allowed_paths` with
  its parent's as text, so a path inside the parent's workspace that is a
  symlink out of it was accepted, and the child's file tools then followed
  it. Such a path is now refused as widening the parent's scope, as is one
  that does not exist yet beneath such a link, or that is a dangling link out.
  The child is held to what its parent's file tools reach: the parent's
  `workspace_root` and `allowed_paths` where they really are, or where one
  that does not exist yet will be once created as written. A parent whose
  scope names no `workspace_root` works in the daemon's workspace directory
  and its file tools ignore its `allowed_paths`, so its child's paths are now
  held to that directory; any `workspace_root` was accepted before. A child
  path that cannot be resolved is refused with the reason. A path the parent
  names itself, a path that does not exist yet inside the parent's roots and
  a child in an isolated workspace are accepted as before.

- **A delegated child no longer starts with its parent's compaction
  threshold.** `delegate` copied the parent's `config.compaction_tokens` to
  the child, on whatever model the child ran; the child now compacts at its
  own model's threshold, as documented.

## 1.4.2

Released 2026-11-19. A per-agent compaction threshold (#443), and a model
catalog that reports superseded and retired models and the efforts each route
sends, with the effective effort recorded per turn (#444). The workspace and
Python and TypeScript clients are 1.4.2.

### Added

- **Per-agent compaction threshold (#443).** `create_agent` accepts an
  optional `config.compaction_tokens`: the context size, at least 100,000, at
  which that agent compacts, in place of its model's threshold and capped at
  the model's window. It reaches every automatic path: Claude Code's
  auto-compact window, Codex's `model_auto_compact_token_limit`, the
  Anthropic API's server compaction trigger and Aether's own fold. Siblings
  on the same model keep the model's threshold; children do not inherit it.
  `inspect_state` reports it as `compaction.agent_threshold_tokens`,
  `get_agent` in `config`, and the TUI's context bar counts down to it. The
  daemon announces the `compaction_tokens` feature; an older daemon ignores
  the field, so a client checks the feature first, and the Rust client
  refuses such a create itself. Absent, nothing changes. On Claude Code a
  value above 987,000 compacts at about 987,000.
- **Superseded and retired models in the catalog (#444).** `aether models
  --json` keeps its array and reports `efforts` (the levels the route sends
  distinctly, not a guarantee the model accepts each) and `superseded_by`.
  Explicit ids still work for Fable 5.1, GPT-6 Astra and GPT-6.1 Sol; tier
  selection skips them. Use `aether models --retired` for replacement
  guidance, or read `retired` in the MCP `list_models` result. Archon can
  check `Welcome.features` for `retired_models` before requesting the
  retired array. All new catalog fields are optional for readers.
- **Effective effort per turn (#444).** Invocation snapshots record the
  requested and the effective reasoning effort, including OpenAI-compatible
  requests that send `high` for `x_high` or `max`. The effective value
  describes the override Aether sent, not what the provider ran.

### Upgrade notes

- These additions need no store migration. After an update that migrates the
  store, binary downgrade is unsupported because the older daemon refuses
  the newer schema. Use the feature switches for rollback.

### Known limitations

- Engine routes (Claude Code, Codex) cannot say which effort levels a model
  accepts, so `efforts` comes from the route's raw capabilities; per-model
  effort data for engine routes is a follow-up.
- The retirement table also lists models of disabled providers.
- A delegation refusal can cite a superseded model's former rank, which the
  routing catalog no longer shows.

## 1.4.1

Released 2026-11-18. GPT-6.2 Astra and GPT-6.2 Sol become the `astra` and
`sol` defaults. The workspace and Python and TypeScript clients are 1.4.1.

### Changed

- **`astra` → `gpt-6.2-astra`, `sol` → `gpt-6.2-sol`** on `codex`, `openai`,
  `openai-responses` and `openai-codex`. Strong-tier routing now picks
  GPT-6.2 Astra; Terra stays the balanced default, with GPT-6.2 Sol next.
  Each keeps its predecessor's tier, context window, compaction threshold,
  output limit and effort defaults (Sol runs at high effort unless asked).
- GPT-6.2 API prices are not published yet, so the OpenAI tables and Codex
  estimates copy GPT-6 Astra's and GPT-6.1 Sol's prices.
- `gpt-6-astra` and `gpt-6.1-sol` stay listed and valid by id, so existing
  configs and plans still run; they are no longer the family defaults.
- Retired GPT ids (`gpt-6-sol`, `gpt-5.6-sol`, `gpt-5.5`, `gpt-5.4`, …) now
  point to `gpt-6.2-sol` as their successor.

## 1.4.0

Released 2026-11-16. Bounded delegation (#430), approved task references
(#431), questions keyed by sequence (#432), and terminal detachment (#433). The workspace and Python
and TypeScript clients are 1.4.0.


### Added

- **Delegation policy: workers are bounded, not cloned from the lead.**
  `AgentConfig.delegation_policy` (`workers` as `{model | tier, effort}`
  entries, `default_tier`, `max_effort`, `max_parallel`, `exempt_roles`,
  `exempt_models`) bounds the children an agent may delegate; `delegate`
  refuses a child outside it with an error naming the allowed choices.
  `inspect_state` and the agent's assignment show the policy, and children
  never inherit it. Announced by the `delegation_policy` feature; an older
  daemon ignores the field.
- Without a policy, `delegate` refuses a child above the parent's tier, and a
  child on the parent's own frontier-tier model needs a `reason`, recorded on
  the child's task as `delegation_reason`.
- The `delegate` and `list_models` guidance and the swarm playbook say
  workers default to the balanced or fast tier, not the lead's own model.
- `ModelTier` moves to `aether_core::delegation`; `aether_model::ModelTier`
  re-exports it.
- **Delegation references: approved images and files reach children and
  survive compaction.** `delegate` takes `references` (`[{path, kind: image |
  file, label}]`, paths inside the caller's scope or already on its task) and
  `inherit_references` (the caller's own task references, never its whole
  context); `CreateAgent.references` does the same for a client creating an
  agent with an objective. Each reference is checked once at creation
  (absolute, readable, a regular file, an image of a supported type, at most
  16 references, 8 images and 6 MiB of images per task, 16 MiB per file) and
  a refusal names the reference and the budget. A file is opened once,
  without waiting on a FIFO, and its scope, type and size are checked on
  the open file, so a path swapped meanwhile cannot change what is read. The task records each one
  with its canonical path, size and SHA-256; images are stored by digest like
  message images, so a later edit of the file cannot change what the child
  sees. The assignment lists every reference, and a vision model gets the
  images as pictures before it starts: on the API path as the first user turn
  of every request (after a retained server-compaction summary, which a
  provider replays nothing before), rebuilt from the task and charged to the request's image
  budget before the conversation's own images, and on an engine with every turn
  that sends the assignment. The `delegate` reply counts the references and
  warns when the child's model takes no images. Announced by the
  `references` feature; an older daemon ignores the field.
- The `delegate` guidance and the swarm playbook say a lead passes approved
  references to every worker and reviewer and never narrows approved
  requirements in a brief.

### Changed

- An engine session that folded its context, by a person's request or on its
  own during a turn, is sent the assignment, checkpoint and memory again on
  the next turn instead of assuming it still holds them.

- **Ask, don't guess.** A root agent's assignment carries the opener rule:
  a message that opens a conversation or ends in a check-in ("Ok?") with its
  central choice still open gets a short acknowledgement, 2-4 options and one
  question, and no files or builds; a fully specified request still starts at
  once. Every assignment says when to ask (the answer changes what gets built
  and is not in the brief, the repository or the approved intent; a deviation
  from an approved requirement always asks) and to record an assumption
  otherwise. A delegated agent is told to ask its parent with `send_message`
  and `wait_for` `message_from` the parent.
- `send_message`, `wait_for` and `ask_user` are offered whatever an agent's
  tool exposure says: no allowlist can take away the way to ask.
- **Questions are keyed by sequence.** Every `ask_user` records its own
  question; a second one in a turn, one asked while a native background
  wait is held, one beside a call awaiting approval, and one after the turn
  settled its task (the asker then stays alive for the answer) are no longer
  refused. A held question's wait ignores replies to the asker's other
  questions. `reply_to_question` answers only the
  question it names, a person's ordinary message answers every question
  pending when it lands, and each answered question is closed by its own
  `question.answered` custom event. `get_attention` lists every open question
  of an agent, and the TUI retires only the answered question's cell.

### Fixed

- Daemon and engine subprocesses detach from the controlling terminal, so
  shell startup files cannot stop agents with a terminal-read signal (#433).

- A child's question no longer deadlocks against a parent waiting on the
  child's task: a message from a descendant that then waits on a reply from
  the recipient wakes it, and the interrupted wait is restored after its turn.

- Remote web: failed and blocked agents can be dismissed from Attention
  (#427); error toasts stay below the sticky header at phone widths (#428).

### Known limitations

- References on standalone `CreateTask` remain a follow-up; this release
  accepts them through `delegate` and `CreateAgent` with an objective.
- Comparing model tiers across providers and defining grandchild delegation
  policy remain follow-ups; children do not inherit the parent's policy.

## 1.3.1

Released 2026-11-14. One conversation for the TUI and phone (#420), dependency
updates (#419), a memory benchmark correction (#422), and a CI upgrade-lane
fix (#421). The workspace and the Python and TypeScript clients are 1.3.1.

### Benchmark

- Made the garbled-page memory recovery scenario target a `memories` leaf
  page consistently, and re-recorded the baseline at 1.3.0 (#422). The old
  file midpoint changed ownership as the store grew; this corrects the
  benchmark rather than changing memory recovery behavior.


### Added

- **One conversation for the TUI and a phone.** `append_note` takes
  `important: true` for a readable post the operator should see, and
  `get_conversation` reads an agent's conversation as entries (`operator`,
  `assistant`, `post`, `question`, `message`, `thinking`, `tool_call`,
  `tool_result`, `trigger`), each with the `important` flag the daemon or the
  posting host set. Both are announced by the `conversation` feature.
- The TUI draws an important note as a markdown post instead of a one-line
  notice, in every view mode.

### Changed

- The built-in `focus` view mode shows exactly the important entries: the
  operator's text, the agent's text, its questions and important posts.
  Delegations, other agents' messages, completions and status lines moved to
  `standard` and Ctrl+T, as tools and thinking were. Approvals, failures and
  health notices stay visible in every mode as before.

### Fixed

- Fixed the CI upgrade lane to rewind the V33 agent tree triggers and table
  before replaying the migration (#421).
- Pinned the CI and upgrade jobs to ubuntu-24.04, where Playwright can install
  Chromium.

### Dependencies

- Updated `toml` to 1.2.1, `croner` to 4.0.3, `encoding_rs` to 0.8.44 and
  `mime` to 0.3.18, and `taiki-e/install-action` to 2.90.2 in the workflows.
- Kept `unicode-width` at 0.2.2: 0.2.3 counts the halfwidth katakana sound
  marks itself, so ratatui's own compensation counts them twice and the
  terminal UI wraps halfwidth katakana one cell early.

## 1.3.0

Released with Archon 1.5.0. Archon can be mounted on the same listener at `/archon`. Memory 2.0
gives memories a standing, an opt-in relevance cutoff and export and import.
Protocol 26 (the daemon serves 17 to 26) and store schema 33. Read the
[upgrade notes](https://github.com/mengsig/aether/blob/main/docs/upgrading.md)
before updating.

### Before updating

- **Store schema 33.** Five migrations run when the daemon first opens the
  store: V29 marks each agent's subsystem and adds the paging indexes, V30
  gives each memory a tier and a state (existing memories become active,
  unchanged), V31 adds the stale marks and the retrieval holdout log, V32
  moves only the version stamp, and V33 keeps each agent's usage and the
  fleet's and each run's totals beside the agents, and each agent's archived
  flag in a column, for `status` and `get_tree`. From then on a program
  other than Aether cannot write an agent into the store (reading is
  unaffected). The migration is one way: Aether saves
  the schema 28 database first (see
  [migration backups](https://github.com/mengsig/aether/blob/main/docs/migration-backups.md)),
  and 1.2.11 refuses to start on the migrated store (`store schema version
  33 is newer than supported 28`). To go back, stop the daemon and restore
  that backup with the older binary; changes made since are lost.
- **Restart the daemon** after the update (`aether stop`, then `aether`).
- **Memory retrieval can inject less.** `[memory.retrieval] min_score`
  (0, off, by default) is the relevance a memory needs to reach a turn,
  pinned ones excepted. A value of 0.05 trades recall for fewer injected
  tokens. `holdout_rate` defaults to 0; set it to 0.05 to withhold and log
  a seeded sample. Stale-marked memories can still rank lower.
- **Update the daemon before the clients.** The 1.3.0 Python and
  TypeScript clients ask for protocol 26, which a 1.2.11 daemon refuses as
  `incompatible`; give the Python client `protocol_version=25` to reach one.
  The daemon still serves protocols 17 to 25 to older clients.
- **Remote access to Archon 1.5.0 needs this release.** `archon remote
  setup` mounts archond on this listener at `/archon`; Archon 1.5.0 runs the
  queue on Aether 1.2.11 too.


### Added

- **Protocol 26 (AE-P).** `list_agents_page`, `get_tree`'s `root` and
  `role_prefix`, `get_transcript_page` and `usage_breakdown`; deltas carry
  `invocation_seq` and `tool_input` its `tool_use_id`. Each is behind a
  feature, and a client of version 25 or older gets every frame as before.
- **Mounts (AE-M).** `aether remote mount add|remove|list` forwards a path
  of the listener, such as `/archon`, to a loopback archond. Adding one is
  refused while Tailscale Funnel is on or its state is unknown, Funnel is
  refused while a mount exists, and mounted traffic stops within seconds of
  a Funnel appearing.
- **Memory 2.0 (G1–G4).** Each memory has a tier and a state (candidate,
  active, superseded, retracted) with support, verification and refs;
  admission stays immediate by default. Retrieval ranks against a cutoff,
  halves the score of a memory whose source no longer states it, and logs a
  holdout to measure lift. `aether memory consolidate` merges near-duplicates
  into one survivor; `aether memory explain`, `export`, `import` and
  `migration-status` come with it, behind the `memory_v2` feature. See
  [Memory 2.0](https://github.com/mengsig/aether/blob/main/docs/memory/MEMORY-V2.md).
- **Checks.** `make bench-memory` (G0), not part of `make ci`.
- **Claude Fable 5.2.** Available on Anthropic and Claude Code at $8/$40 per
  million tokens with a 1M context; `fable` and `fable-5-2` select it, while
  `fable-5-1` still selects Fable 5.1.
- `list_view_modes` serves the shared TUI's transcript-mode catalog,
  including scoped user modes and file diagnostics, to any authenticated reader.
  The `view_modes` handshake feature announces it.

### Security

- **The vNext audit (H3).** `docs/security/vnext-audit.md` checks remote
  access and the mount. `docs/remote.md` lists the access
  class of every command, kept in step by a test.
- **Host-only Memory 2.0 commands.** A paired device cannot
  explain, consolidate, export or import memories.
- **Operator devices name their role.** A paired device's operator origin
  carries the `role` the daemon paired it with, so archond can take a line
  from an `operator` phone as the operator's; an observer's refusal says it is
  an observer. The field is optional and protocol 26 is unchanged.
  `SECURITY.md` says pairing as operator grants full operator power.

### Changed

- **Versions.** The workspace and the Python and TypeScript clients are 1.3.0.
- **A light facelift for the phone app.** Same tabs, screens and actions as
  1.2.11, with a higher-contrast palette, a near-black dark mode, 44px touch
  targets and a shimmering fleet skeleton. From 1100px wide the navigation
  becomes a sidebar, Attention and Settings lay their cards out in a grid and
  a conversation spans the window.
- **Phone app polish.** The Approve dialog lists the tool, side effect,
  arguments and resources on their own labelled lines. Settings > About shows
  the Aether version the daemon reports. Usage by agent adds a short ID to
  agents that share a name. From 800px wide the Start button follows the start
  form instead of covering its last row, and on a phone a focused field
  scrolls clear of it. An operator device shows no observer label while it
  connects, and the empty Attention screen lines up with its heading.

### Fixed

- **Changed earlier turns no longer break Anthropic thinking requests.**
  Requests to models that bind thinking to its prefix ask the API to drop
  invalidated preserved thinking instead of failing, and retry once without
  thinking if an endpoint rejects the control or a replayed block's signature.
  Summarize requests send the control only when they replay signed thinking.
- **An installed phone app no longer answers for a mount.** Its service worker
  serves the cached shell only for the app's own pages, so a failing `/archon/`
  shows Archon's error instead of Aether.
- **A bare mount prefix works.** The listener redirects `/archon` to `/archon/`
  (`308`, query kept), so the mounted app's relative URLs resolve under it.
- **`status` and `get_tree` on a large, long-lived store.** The fleet's
  usage and each run's are one row each, kept by triggers as agents are
  written, which count exactly the agents the store can read, so a
  quarantined one stays out. A live run's summary reads only its live members
  and those with a usage receipt in the last 15 minutes, through an index; past
  eight pages of receipts its rate is a floor, marked `rate_approximate` and
  shown as "at least". Each status section has 750 ms and the reply comes back
  within a second; a section not read in time is listed in `unavailable` and
  named in its problems, and the CLI, TUI and `aether doctor` show it as
  unavailable instead of as zero. `get_tree` filters by run, root, role and
  archived state before it reads an agent and answers one page: the newest
  live agents and the root, then the newest agents of any state, 500 of each
  at most, with `next_after` for the rest (`after` and `limit`, feature
  `tree_pages`); the board says when older agents are left out. A filter no
  index answers is checked on at most 4000 agents per page, and a page holds
  at most `limit` ancestors. A rooted page walks a kept table of each agent's
  ancestors, and each shown agent's roll-up is read from its subtree's kept
  totals, so a page costs the same however many agents are below it. An agent
  shown apart from its ancestors, its parent filtered out, is counted at its
  own root only, so the roots' sums count each agent once. Within a run, a
  roll-up counts that run's agents below, even under an agent of another run.
  The tree reads leases by agent instead of every lease. It is shared like
  `status`: past 750 ms it answers with the last tree read for the same
  request, marked `stale`. The GitHub watcher's status shares one read and
  answers `unavailable` past 750 ms. A timed-out client names the daemon's
  slowest recent status section or the host's load, and a slow engine tool
  call is logged with its tool, split into its wait for the turn and its own
  run. On a synthetic store of 5 million events with a live run five days old,
  `status` answers in 13 ms at p99 instead of 480 ms (`runs` 12 ms instead of
  456, `usage_total` under 1 ms instead of 68), a 500-agent tree page with its
  roll-ups reads in 11 ms, and the migration to schema 33 takes about a minute.
- **A tool call that never returns (archon#393).** After 15 minutes
  outstanding with no sign of life from the engine, Aether stops the turn,
  records `agent.tool_call_overdue` and wakes the agent to read its inbox;
  Claude Code's shell cap is pinned at 10 minutes.
- **Memory recall is back to 1.2.11's.** The relevance cutoff is off by
  default (`min_score = 0`): at 0.05 it dropped relevant memories phrased
  in other words than the task (recall@6 0.89 → 0.78 on the memory
  benchmark).
- **A store with damaged memory tables refuses to open.** The daemon checks
  those tables when it opens the store and names the damaged one, instead
  of starting and failing every turn's memory retrieval. A check that
  meets a held lock or an I/O error reports that error, not damage.
- **A result written out as text keeps its structured part.** An agent that
  ends its task by writing `complete_task`'s input as its answer (a bare or
  fenced JSON object, `complete_task {...}` or `{"complete_task": {...}}`)
  now hands its parent that object as `structured`, not only as summary
  text. Codex models do this often; Archon read such a review as missing
  its verdict and repaired the stage.
- Daemon shutdown reaps live agents' detached servers before the final store
  checkpoint and bounds each shutdown phase; committed data remains recoverable
  from the WAL if a deadline prevents the checkpoint.
- Delegated children inherit their parent's current deadline and cost budget,
  including extensions made while a turn is in flight.

## 1.2.11

Released 2026-11-03. A patch release for the TUI and the dependencies.
Agent names on the board keep a minimum width, so a new agent's name no
longer shows blank or as a lone "…" (#378). User messages keep a highlight
when the terminal does not answer the colour probe, as under tmux or over
a slow SSH link (#380). The dependabot bumps #374 to #376 are applied,
among them rusqlite 0.41.1 with SQLite 3.54.1; unicode-width stays at
0.2.2 (#379). The protocol stays at version 25 and the store at schema 28.

### Before updating

- Restart the daemon after the update (`aether stop`, then `aether`). The
  store stays at schema 28, so there is no migration and no pre-migration
  backup.

### Changed

- **Dependency updates (#379).** The dependabot bumps #374, #375 and #376
  are applied in one change: `taiki-e/install-action` 2.88.1 in CI, the
  cargo minor and patch group, and rusqlite 0.40.2 to 0.41.1, whose
  bundled SQLite goes from 3.53.2 to 3.54.1. rusqlite 0.41 needs a mutable
  connection for hooks and an explicit backup progress type, and
  aether-store was changed only for that. unicode-width is held at 0.2.2:
  0.2.3 changes the widths of the halfwidth sound marks, which breaks
  ratatui-core's compensation for them and three aether-tui width tests.

### Fixed

- **Agent names on the board keep a minimum width (#378).** A title row
  gave its name whatever the right columns left, and the shared cost
  column was as wide as the widest label of any row, such as
  `$12.34 provider-reported total`. Beside that column a new agent's name
  showed blank or as a lone "…" for up to a minute, until its clock grew
  long enough to drop the right side, and flickered back whenever the clock
  reset. A name now keeps the smaller of its width and 12 columns: a
  crowded row sheds its cost, then its elapsed time, before the name is
  cut, and the room is computed from the right columns actually shown. The
  tree's cost column shows the amount alone (`~` for an estimate); the
  basis and a folded row's subtree total stay in the header and the
  inspector.
- **User messages keep a highlight when the colour probe goes unanswered
  (#380).** When the terminal did not answer the OSC 10/11 probe within
  100 ms (tmux before 3.4, a slow SSH link) or showed only 16 colours, the
  user-message band dropped out and user messages looked like the rest of
  the transcript (#377). Without a probed palette, 256-colour and truecolor
  terminals now get a fixed grey band for the light or dark guess
  (`COLORFGBG`, then dark), which sets its own text colour so it stays
  readable when the guess is wrong; cursor rows keep the underline. At 16
  colours a user message gets a bar down its left edge instead; `mono` and
  the plain-text theme stay bare. The probe waits up to 500 ms inside tmux
  or over SSH, and still ends as soon as the terminal answers.

## 1.2.10

Released 2026-11-02. A patch release for an overloaded host. `status`
answers within seconds when the host is overloaded, and a stale answer is
marked as such and no longer drives the low-disk state (#361, #363, #369);
a request that times out names the host's load (#361). The build cache
stays under its budget and drops finished runs' partitions (#362). A
one-shot agent's native answer given while its background jobs run no
longer closes its task (#367), and a process sweep visits a child forked
while the newest process is listed (#368). `make ci` retries a failed test
once, reports it as flaky and takes a host CI slot shared with Archon
(#364), and the tests that failed on a loaded host now wait on their
condition (#365, #366, #368, #370). The protocol stays at version 25 and
the store at schema 28.

### Before updating

- Restart the daemon after the update (`aether stop`, then `aether`). The
  store stays at schema 28, so there is no migration and no pre-migration
  backup.

### Changed

- **`make ci` retries a failed test once and names the flaky ones
  (#364).** On a loaded host a timing-sensitive test sometimes failed, and
  `make ci`, 20 to 30 minutes, then ran again in full; one change failed
  all three of its runs that way. The test stage now runs the tests under
  cargo-nextest with `--retries 1`, then the doc-tests with
  `cargo test --doc`. A test that passed only on its retry is printed as
  `FLAKY <binary> <test>`, with a count at the end of the run; a test that
  fails twice still fails it. On this host the tests ran in 130 s instead
  of 6.5 minutes. Without cargo-nextest the stage says how to install it
  and runs `cargo test`. The kernel tests' limit of 4 at once that fork a
  real `bash` is kept as a nextest test group (`.config/nextest.toml`).
- **`make ci` takes a host CI slot (#364).** It first takes one of
  `CI_HOST_SLOTS` (default 1) host-wide slots, a `flock` on
  `${XDG_RUNTIME_DIR:-/tmp}/heavy-ci/slot-<i>.lock`, shared with Archon's
  `make ci`, and says once that it waits when all are taken. The slot is
  released however `make ci` ends. `CI_HOST_SLOTS=0` turns it off, and
  `make ci-checks` runs the same checks without one. GitHub CI is
  unaffected.

### Fixed

- **`status` answers within seconds on an overloaded host (#361).** On a
  host with a load of 45, 12 GB in swap and a 1.9 GB store, `status` took
  up to 146 s and every client gave up at 60 s. The daemon's log named the
  cause: the spend of each live run read that run's recent usage receipts,
  and SQLite walked every usage receipt the store kept to find them, 80,000
  pages for a run with 15 receipts. It now walks the run's own index, 225
  pages for the same read. Each request also started its own read, so three
  clients ran three. Now one read runs at a time and is shared. A request
  waits at most 3 s for a read that started after it arrived. Past that it
  is answered with the last read, marked `stale` with the time that read
  was taken (`read_at`), or with no counts and the stale mark when the
  daemon has not finished a read since it started. `aether status` leads
  with a line saying how old the figures are, and the TUI marks them stale.
  The protocol is still version 25: `stale` is a new optional field older
  clients ignore, and the same note is the first entry of `problems`, which
  they do show. Commands that took a cursor from `status` no longer trust a
  stale one: `aether compact` takes it from its own subscription, a
  followed `aether events` tail ends where its own stream starts, a plain
  tail refuses a stale cursor, and `aether run` does not read a status with
  no figures as a freed disk.
- **A request that times out names what the host shows (#361).** A client
  on the daemon's own machine reads the load, memory and disk stalls from
  `/proc` when a request goes unanswered. When the host is past a threshold
  the error says so, for example `this host is overloaded: load 45.0 on 12
  cores, 12.0 GiB of swap in use and 0.8 GiB of memory available`. The TUI
  then advises easing the load before stopping the daemon.
- **A stale `status` no longer changes the disk state shown (#363).** A
  stale status, with or without a read behind it, carries the disk hold of
  an earlier read or a default, so it could free the disk in the plain TUI
  ("Disk recovered"), drop the TUI's low-disk line after a restart, and
  clear or set `waiting: disk low` in `aether agents`. All of them now keep
  the last known state until a fresh status arrives. The TUI's low-disk
  line and `aether agents` say when the status is stale, with its read
  time. `aether run` ignores any stale status for the disk gate, not only
  one with no read, and `aether diagnose` takes the daemon's disk hold from
  a fresh status only.
- **`aether status` dates a disk LOW line read from a stale status
  (#369).** When the daemon answers with an earlier read, the `disk` line
  now says `disk     LOW (as of <time>, status stale)`, as the TUI footer
  and plain mode already did, instead of reading as the current disk state.
  A fresh status prints as before; `--json` already carries `stale` beside
  `low_disk`.
- **The build cache stays under its budget (#362).** A cache beside
  `aether.db` held 142 GB against its 76.7 GB budget, and 97 hourly sweeps
  removed nothing. Their reports named the cause: 71 GB sat in partitions
  made before the eviction marker existed, which counted neither against
  the budget nor as evictable, so the rest looked within it. Now every
  partition directory under the root counts, and an unmarked partition is
  evicted when an agent in the store still builds into it. A finished run's
  partition is dropped `[build_cache] finished_grace_seconds` (900 by
  default) after its last use, whatever the cache holds. A live agent no
  longer holds its run's partition just by existing: over the budget, a
  long-lived run's idle partition goes after every finished run's. A
  partition stays while an agent of its run is running, has work in flight
  or a background job, or a process's environment or working directory
  points into it. `aether status` reports a cache a sweep left over its
  budget, and `aether storage build-cache` previews each partition's fate
  (`--prune` runs the sweep).
- **A native answer given while background jobs run no longer closes the
  task (#367).** Stage agents ended their turn with "`make ci` is running;
  I'll report when it finishes" while the native job still ran, and that
  prose completed the task; Archon refused the missing result and restarted
  the whole run, which cost one item 175 minutes. Now a one-shot agent's
  native final answer given while its background jobs ran keeps the task
  open, and the agent is woken with a note to wait for the job and then
  report: at once when the jobs finished unanswered, or 2 minutes after the
  turn when they were still running. A task gets at most 2 such wakes,
  after which the answer completes it as before. Long-lived agents and
  turns whose jobs had all finished before the answer are unchanged.
- **A process sweep no longer misses a child the newest process forks
  while it is visited (#368).** `/proc` points each entry at the process
  listed after it when read, so when the visited process was the newest,
  the listing ended there and a child it forked meanwhile was never visited
  by the orphan reaper or the background-job sweep. Each read now starts
  again at the entry just visited. This was also why the
  `a_process_forked_during_the_listing_is_visited` test failed when it ran
  alone or was the newest process under `make ci`.

### Tests

- **Tests that failed on a loaded host wait on their condition (#365, #366,
  #368).** The aether-runtime mid-turn image, mid-turn fold and cancel
  tests now wait for the engine or model to be handed the turn, not just
  for the agent to be Running, and the transfer tests and engine helpers
  allow at least a minute (#365). The real-daemon fixtures of
  `malformed_requests` and `remote_admin` wait up to 120 s for a starting
  daemon, `startup_probes` discounts the host's CPU and I/O stalls from its
  1500 ms hello bound, and `scripts/lib_test.sh` polls for its killed
  grandchild instead of sleeping a second (#366). The remaining load flakes
  (alt keys, mid-export, transient window, subtree reads) were fixed the
  same way (#368).
- **The build-cache budget test sizes its budget from the blocks the
  filesystem allocates (#370).** The cache counts allocated blocks,
  directories included, and ext4 gives each directory a 4 KiB block where
  btrfs and tmpfs give none, so on GitHub runners the test's fixed 12 KiB
  margin was used up and both partitions were evicted. The test now
  measures its layout on the filesystem first.

## 1.2.9

Released 2026-11-01. A patch release for the TUI and the docs. The agent
board can be resized from the keyboard with the file viewer's size keys
(#346), and slash words such as `/blablabla` or `and/or` are no longer
underlined as file links in the transcript (#355). The new release bench
history compares nine releases, 1.0.0 through 1.2.8, in one run (#357). No
change to the daemon, the protocol (version 25) or the store (schema 28).


### Added

- **The agent board can be resized from the keyboard (#346).** While the
  board has focus, the file viewer's size keys apply to it: Alt+- and Alt+=
  narrow and widen the docked board by 5 % of the terminal width, keeping it
  at least 40 columns wide and the transcript and composer at least 40
  columns, and Alt+Z toggles the board full screen. The width lasts for the
  session, also when Ctrl+B hides and shows the board, and is clamped again
  when the terminal is resized. Below 100 columns, where the board already
  covers the screen, the keys only say so. With focus anywhere else they
  still size the file viewer.

### Fixed

- **Slash words in the transcript are no longer underlined as files (#355).**
  A word like `/blablabla`, `and/or` or `a/b`, typed by you or written by an
  agent, looked like a command because the transcript underlined it as a
  clickable file. A word without a known file extension is now a file link
  only in a path's shape: an absolute path with a parent directory such as
  `/home/user/file`, or one starting with `./`, `../` or `file:`. Those, and
  names with a known extension such as `src/main.rs`, still open in the file
  viewer.

### Documentation

- **Release bench history (#357).** `docs/release-bench/history.md` reports
  nine Aether releases, 1.0.0 through 1.2.8, run side by side on set v2 in
  one run per tier. No deterioration was found; the Luna run is partial
  because the Codex quota stopped it.

## 1.2.8

Released 2026-10-30. A patch release about agents' lifecycles: a browser or
helper an agent detached is stopped when the agent ends (#332), while a
daemon restart spares the servers its live agents started; a headless agent
resumes after a restart instead of waiting for an inspection; an agent is
warned before its deadline; a refused engine sign-in suspends an agent and a
briefly unusable engine no longer fails it; and `status` and `get_tree`
answer while the daemon does slow work (#333). The TUI copies a line on a
double click (#331), contributed by @AmmarBattah. Two flaky tests were fixed
(#330, #342). Protocol version 25 (was 24): the `credentials` exhaustion
class is new, and clients on 17 through 24 see it as `usage_limit`. Store
schema 28, unchanged.

### Before updating

- Restart the daemon after the update (`aether stop`, then `aether`). The
  store stays at schema 28, so there is no migration and no pre-migration
  backup.
- A server, database or browser an agent started now keeps running while the
  daemon is stopped, as long as that agent has not ended, so recovery can
  resume the agent beside it. End or cancel an agent before `aether stop` to
  stop what it holds. Not everything survives: background shell jobs still
  stop with the daemon, and a stop or crash that cuts an engine's turn short
  stops what that engine ran for the turn, a server it started included. A
  process started with `AETHER_KEEP_PROCESS=1` is never stopped by these
  sweeps. What an ended agent left running, with no live ancestor to hold it,
  is stopped at the agent's end, at a daemon stop and at the next start.
  Linux only.
- An agent the TUI did not start (an `aether run` agent, one an orchestrator
  such as Archon created, and their children) now resumes after a restart on
  Linux without `aether resume`, once the start has stopped the commands its
  interrupted turn left running. It still waits for inspection when the start
  cannot show that: a foreground call whose process group no process proves
  is the call's, a process in it the daemon cannot stop (such as a `sudo`
  child), a container sweep that failed or timed out, or a turn a live daemon
  lost. Agents stored before the update, and agents already parked for
  inspection, wait for it too.
- Replies on one connection can arrive out of request order. Every Aether
  client already matches them by `id`; a client of your own must too (see
  [Reply order](docs/protocol.md#reply-order)).


### Added

- **Double-click a line in the TUI to select and copy it (#331, #340).**
  Contributed by @AmmarBattah. A second left press within 400 ms and one cell
  of the first highlights the line under the pointer and copies it the way a
  drag selection does. A line the renderer wrapped is copied whole: in the
  transcript, its soft-wrapped rows are joined back into one line, and in the
  composer, the draft line is copied, rows scrolled out of view included. Rows
  whose wrapping the renderer does not track, such as a streaming reply's,
  copy on their own. A double click on a file link or an agent-board row keeps
  its click. On an empty composer it copies nothing. Single clicks and drag
  selection are unchanged, and a drag does not count as the first click of a
  double click.
- **An agent is warned before its deadline stops it (#343).** A deadline was a
  hard stop with no warning: an agent saw it only by calling `inspect_state`,
  and at the deadline it was failed mid-edit with its uncommitted work left
  behind. The daemon now tells the agent once, in its inbox, "N minutes left
  before your deadline: commit what works now", when 80 % of its time has
  passed or ten minutes before the deadline, whichever comes first. The
  warning waits for the running tool call instead of interrupting it, so it
  says when the count held and points to `inspect_state` for the time left
  when it is read. An extended deadline warns again when it nears, and each
  delegated agent is warned about its own deadline. The warning is recorded as
  a `deadline.warning` custom event and shown in the TUI, and `inspect_state`
  reports `deadline_minutes_left`.

### Fixed

- **Browsers and helpers an agent detached no longer outlive it (#332,
  #337).** Aether's own shell tool now tags every host command with its
  agent's id (`AETHER_ENGINE_AGENT`), as engines already were, so a Chromium,
  Firefox, `node` server or other helper a command detaches with `setsid` or a
  double fork is stopped when the agent fails or is cancelled, or completes
  with no live ancestor to hand it to (see below). A daemon stop now also
  sends `SIGTERM`, then `SIGKILL` after `reap_grace_secs` (at most 10 s), to
  every process tagged with, or in an engine scope of, an ended agent its own
  store ran that no live agent holds; agents of another daemon and imported
  agents are never touched. Once the stop begins no new host shell command or
  engine starts, nor one for a cancelled turn whose agent's reap has begun.
  The bwrap sandbox of a network-denied Codex turn is tagged, scoped and gated
  like its engine, and a reap waits for an engine still joining its scope.
  What a background shell job leaves running when it ends or is stopped, in
  its process group or detached, gets `SIGTERM` and a 2 s grace before
  `SIGKILL`, and what it forks during the grace gets `SIGTERM` within 50 ms;
  one forked as the grace ends gets `SIGKILL` alone; the shell of a job that
  exits on its own is reaped only once its group is stopped, so the group id
  is never reused under the signal. A process caught inside `exec`, whose
  environment reads empty or torn until its new program is set up, is read
  again rather than missed, as is a bash still reading its environment; a
  process forked and left behind while a sweep lists processes is found too.
  Containers run by the Docker daemon stay out of scope. Linux only; elsewhere
  nothing changes.
- **A delegated child that completes hands what it left running to its parent
  (#332, #337).** A server or browser a child started is not stopped when the
  child completes normally: it and the child's background shell jobs pass to
  the nearest live ancestor, which is sent their pids and command lines and
  can read and stop the jobs. They are stopped when the agent holding them
  ends with no live ancestor, fails or is cancelled. A child that fails or is
  cancelled stops its own at once. A process started with
  `AETHER_KEEP_PROCESS=1` is never signalled by these sweeps, so one meant to
  outlive the tree can. A daemon start after a crash stops what the dead
  daemon's ended agents left running that no live agent holds, as a clean stop
  would have.
- **A daemon restart no longer kills the servers its agents started (#339).**
  The start after a stop or crash killed every process carrying a recorded
  engine's token, so a dev server, database or `docker compose` client an
  agent had up was dead when recovery resumed that agent. The start now kills
  the recorded engine process groups themselves, the CLIs and the tool
  commands in them, and of the token carriers outside them those that run for
  no agent or for one whose turn the crash cut short, which may be the tool
  command its engine ran in a session of its own as Claude Code does, but none
  kept with `AETHER_KEEP_PROCESS=1`. What runs for an agent is stopped at a
  daemon stop or start only when that agent has ended and no live ancestor
  holds it; a completed child's processes go back to its nearest live ancestor
  and stop with its end. Such processes now run on while the daemon is down:
  end or cancel an agent before `aether stop` to stop what it holds. A start
  after a crash, which cannot tell whether a since-failed ancestor held a
  completed child's processes, leaves them with the nearest live ancestor.
  Background shell jobs still stop with the daemon, whose pipes carry their
  output. A foreground call of Aether's own shell tool that a daemon crash cut
  short is stopped by the next start, its process group as the call's end
  would have (the call is recorded before its command starts), so an agent
  recovery resumes never races its own interrupted command; what the call
  detached is spared like any agent's server. Once the call's shell is gone,
  what is left in its process group is the call's only if a process in it
  carries the call's id: a later group can take the same id. A group none
  proves is spared, and the call's agent waits for inspection, even a headless
  one, rather than resume beside what may be its command. A process of another
  user in the group (a `sudo` child) no longer makes the start give up on the
  rest; as it cannot be stopped, the call's agent waits for inspection. A call
  that cannot be recorded is not started, and a start that cannot stop a
  recorded call refuses to run and says which process group to stop. Engines
  are now recorded before they start, and one that cannot be recorded is not
  started; a start that cannot stop a recorded engine refuses to run the same
  way, and its sweep for the engine's token carriers repeats until no new one
  appears. A daemon stop now does the same for the engines it interrupts: it
  stops the processes outside their groups that carry their tokens and run for
  no agent or for one whose turn the stop cut short, such as the command
  Claude Code was running in a session of its own, which nothing would find
  once the engine was gone. As at a start after a crash, this includes a
  server such an engine started for that agent unless it is kept with
  `AETHER_KEEP_PROCESS=1`. Linux only.
- **A restart sweeps an earlier daemon's containers before any turn starts
  (#339).** The sweep of containers that Aether's container backend left
  running ran after the scheduler had started, so a resumed turn could run
  beside its interrupted call's container, and the sweep could kill a
  container a new turn had just started. It now finishes first. A sweep that
  times out, or whose `docker ps` or `docker kill` fails, makes each agent
  with a mutating call in flight wait for inspection, even a headless one,
  since its container may still run. A host with no `docker` client skips the
  sweep.
- **A headless agent resumes after a daemon restart instead of waiting for an
  inspection nobody does (#341).** A daemon stopped while an agent ran a
  mutating call (a `docker compose up` in Bash, a file write) left the agent
  `blocked: inspection` until someone ran `aether resume`. An orchestrator
  such as Archon saw a held agent and waited for its stage deadline. Only a
  tree a person watches now waits: the TUI marks the roots it starts with the
  new `config.interactive`, and children inherit it. Every other agent resumes
  at once on Linux, where the start stops the commands the old daemon's agents
  left in flight, as a person's `aether resume` would. Its keys are released,
  and its wake and the interrupted call's result say its turn was cut short
  while those calls ran, so their outcome is unknown and it should check the
  state before repeating them. Its `agent.resumed` event says it resumed
  without inspection. An agent stored before the upgrade cannot say whether a
  person watches it, so it still parks, and one already parked stays parked
  until resumed; its new children and a restarted successor are headless.
  Where the interrupted command may still run (a turn a live daemon lost, a
  restart elsewhere than Linux) a headless agent still parks. See [interactive
  trees](docs/protocol.md#interactive-trees). A model reached over HTTP reads
  this as the result of each call a restart cut short, where it read only
  "Tool call was cancelled.", whether it resumes at once or after an
  inspection.
- **A refused engine sign-in suspends the agent instead of failing it
  (#338).** A native engine whose OAuth token expired or whose API key was
  refused (Claude Code's `authentication_error`, "Please run /login", a result
  with `api_error_status` 401; Codex's "401 Unauthorized" or a token that
  could not be refreshed; either CLI's bare 401 status) classed as an unknown
  error, so the agent failed. It is now suspended with the new `credentials`
  class: the operator is told once per episode and the suspension names the
  fix, the provider is benched, and the agent resumes when a probe answers
  after the CLI is signed in again. A configured fallback still takes the turn
  first, and a native engine left for one, on a refused sign-in or a spent
  plan, is now benched for a minute as an HTTP provider already was, so other
  turns go straight to their fallback instead of relaunching the refused CLI.
  A stalled engine that names the refusal as it is stopped suspends the same
  way instead of being retried as a stall. Models reached over HTTP keep
  failing on an auth error.
- **A briefly unusable engine no longer fails agents (#338).** A turn whose
  engine probe had just failed (`claude --version` timing out under load, a
  CLI mid-update) failed at once, and creation was refused in the same window.
  A probe that times out, or whose CLI the OS could not start for now, keeps
  the last good detection, and a usable engine whose probe fails is only
  suspect: agents are still created on it, turns do not launch it until a
  probe passes, and it is recorded unusable only after three failed probes
  over at least 30 seconds. A turn on an engine that is not launchable probes
  it again under the transient retry backoff and fails when the window ends,
  even mid-probe. An agent new to an engine never found still fails at once,
  unless the latest probe was such an inconclusive one; creation is not
  refused on one either. The CLI probe timeout is 60 seconds instead of 15.
- **An engine launch the OS refused for now is retried (#338).** A spawn that
  failed with `EAGAIN`, `ETXTBSY` (the CLI replaced by an update) or `ENOMEM`
  failed the agent; it is now a transient timeout, retried within the
  transient retry window. A missing CLI or a denied launch still fails at
  once.
- **Progress resets the transient retry window and the stall count (#338).**
  The retry window started at a turn's first transient failure and was never
  cleared, so a long turn with two brief outages hours apart failed at the
  second; the third stall of a turn ended it even when hours of work came
  between them. A model message or a tool result now restarts the stall count,
  so only consecutive stalls end a turn, and the window (and the backoff, from
  the 15-second floor) for at most eight outages of one turn, so an engine
  that fails after every bit of progress still gives up. Claude Code's
  synthetic API-error message is not progress.
- **`status` and `get_tree` answer while the daemon does slow work (#333,
  #336).** A connection ran its commands one at a time, so the TUI's polls
  waited behind any slow request it had sent first. One example is a write
  waiting out a database lock. Every read in the daemon also shared one store
  connection, so a long transcript read held every other client's `status`.
  The client then gave up with "the daemon did not answer `status` within
  60s". Reads on a connection now run side by side as soon as they are read,
  off the threads that answer sockets; other commands still run one at a time,
  in order, and `shutdown` still waits for them. The store reads on a pool of
  up to 32 connections. A request over two seconds is logged with its command
  and with where its time went, as are a slow `status` section and a long wait
  for a store connection. The timeout message points at that log. On a 1.8 GB
  store with seven clients reading 25 MB transcripts, the slowest `get_tree`
  went from 2.0 s to 0.7 s and the slowest `status` from 2.4 s to 1.6 s.
  Behind a write held by a database lock, they now answer in milliseconds
  instead of waiting for that write. Replies on one connection can now arrive
  out of request order; every Aether client already matches them by `id` (see
  [Reply order](docs/protocol.md#reply-order)).
- **A network-denied Claude Code agent can commit in a linked Git worktree on
  every supported Claude Code version (#343).** A commit in a linked worktree
  writes to the repository's shared Git directory, outside the workspace.
  Aether now adds that directory, from `git rev-parse --git-common-dir`, to
  the offline sandbox's `allowWrite`, and nothing wider. Claude Code 2.1.312
  already allowed it by itself (checked with a real sandboxed commit), so this
  stops relying on the engine to notice the worktree.
- **A sent image opens from its transcript line in the TUI (#345).** A click
  on `[image: shot.png, 1.2 MB]` used to look up `shot.png` in the agent's
  workspace. That lookup failed for a pasted image, which has no file, and
  for an attached file that had since been moved, and it said "File not
  found … ask the agent to create it". The line now opens, in the viewer
  pane, the copy the daemon stored when the message was sent, checked
  against its digest. This also works after the file is gone, after the
  TUI restarts, and in a second TUI on the same machine. The file picker
  (Alt+O) lists the line too. An image the daemon no longer holds says
  "This image is no longer stored.". A TUI connected over SSH says that
  the image is on the remote host. When one message carries images of
  the same size whose names differ at most in case, every line after the
  first is numbered (`[image 2: …]`), so each line opens its own image.
- **Alt shortcuts no longer stop the TUI from taking keys (#351, #352).**
  Alt+] and Alt+Shift+P were read as the start of a terminal reply, and every
  key after them was dropped until the next Esc, Alt shortcuts included. Such
  a key is now held only while what follows still looks like a reply, at most
  250 ms, and is typed otherwise, ahead of any paste or click after it; late
  replies to the startup probes, kitty graphics replies (Alt+_) included,
  still never reach the draft. An Alt chord whose Esc and key arrive in two
  reads is now read as Alt instead of Esc and the bare key, which used to
  close a view or interrupt the agent and then type the letter. Every
  documented Alt shortcut was checked in the real input loop with legacy,
  kitty-protocol and split encodings. `docs/tui.md` now says how to make
  macOS Option send Alt, and which encodings cannot carry Alt shortcuts.

## 1.2.7

Released 2026-10-29. A patch release from the 2026-10-26 end-to-end sweep:
engines die with a killed daemon (#313), an approval ends with its turn
(#309), a held database lock no longer loses a turn's reply (#307), steered
messages are neither skipped nor stranded (#306, #329), secrets are masked
in full tool-output artifacts, `read_artifact` replies and exports (#308),
and history expiry and per-turn checks stop scanning whole tables (#314).
GPT-6.1 Terra is the Codex default. Protocol version 24, unchanged; the
`subtree_update` and `history_expired` features are new and opt-in, and
older clients see no change. Store schema 28 (was 27).

### Before updating

- Restart the daemon after the update (`aether stop`, then `aether`). Its
  first start writes a pre-migration backup to `migration-backups/` and
  migrates the store to schema 28 in place, which adds one index.
- Aether 1.2.6 refuses a schema 28 store. To go back, stop the daemon and
  restore the `schema-27-before-28` backup as described in
  [Restoring a backup](docs/migration-backups.md#restoring-a-backup); what
  happened after the upgrade is lost.
- `codex` with no model named now runs `gpt-6.1-terra`; a configured
  `codex/gpt-6.1-sol` is kept.
- Scripts may notice three refusals: `aether run` exits non-zero and creates
  no agent when its engine is missing or unusable, `--every` refuses an
  interval under 60 seconds, and `aether daemon --workspace` refuses a path
  that is not an existing directory.


### Added

- **`aether notify list` and `aether notify resolve` (#327).** The notification
  center had protocol commands but no CLI, so nobody could see what "200
  unread" held or clear it without Archon. `aether notify list [--all]
  [--json]` prints the open notifications, newest first: id, kind, age and
  title; `--all` adds resolved ones and `--json` prints the protocol records.
  `aether notify resolve <id>` resolves one (an unknown id exits non-zero) and
  `aether notify resolve --all` resolves every open one and prints the count.
  No protocol change; it needs a daemon that announces `notifications`.
- **GPT-6.1 Terra is the Codex default.** `gpt-6.1-terra` (alias `terra`) joins
  `codex`, `openai`, `openai-responses` and `openai-codex` at $1 input, $0.05
  cached input, $1.25 cache write and $5 output per Mtok, half of GPT-6.1
  Sol's price. It is listed before Sol, so it is what `codex` picks when
  nothing names a model and what the `balanced` tier resolves to; it runs at
  high effort unless asked otherwise, as Sol does. Sol keeps its balanced tier
  and stays selectable as `gpt-6.1-sol` or `sol`, and a configured
  `codex/gpt-6.1-sol` is kept. `terra` and `gpt-5.6-terra` now resolve to
  GPT-6.1 Terra instead of being retired to Luna.
- **Extending a parent can extend its delegated children too (#323).** A
  delegated child copies its parent's absolute deadline and cost budget, so
  extending the parent alone left the child to be stopped, and its subtree
  cancelled, at the old deadline. `update_agent` takes `subtree`: a patched
  deadline or cost budget then also raises every live descendant whose own is
  lower, in one transaction, and never shortens one. Daemons announce it as
  the `subtree_update` feature, and the Rust client gains
  `update_agent_subtree` and `serves_subtree_update`.
- **Expired history has its own error code (#324).** A subscription or
  `get_events` cursor behind history retention was refused with `not_found`
  and a text message, so a host could not tell it from any other missing
  record or learn which span was gone, and kept resubscribing from the same
  cursor. A client that lists the new `history_expired` feature in its hello
  now gets the `history_expired` code with `first_seq` and `last_seq`. Other
  clients still get `not_found` with the same message, and a subscription
  still ends its connection after the notice. The Rust client sends the
  feature and gains `ClientError::code`, `ClientError::expired_span` and
  `Client::expired_span`.

### Changed

- **Dependencies.** open 5.4.5, tokio 1.54.1, croner 4.0.2, pty-process 0.5.4
  and pulldown-cmark 0.13.5; CI caches with Swatinem/rust-cache v2.9.3
  (supersedes #319 and #320).

### Fixed

- **The phone app's schedule forms match the 60-second minimum.** The
  interval fields now carry `min=60` and a hint, and the live web test
  creates a 60-second schedule and checks that a shorter one shows the
  daemon's refusal. The scheduling eval asks for a one-minute timer. A
  skipped web browser or live check in `make ci` now prints a yellow banner.
- **Engines die with the daemon, and preflight is current (#313).** A daemon
  killed with `SIGKILL` left its engine processes running, reparented to
  init, until the next start reaped them. This also happened to the test
  suites' own daemons. On Linux every engine process and version probe now
  starts with a parent-death signal, sent from one long-lived spawner thread
  so that tokio retiring a worker thread cannot fire it early, and its
  process group holds a watchdog that kills the group once the daemon's pipe
  to it closes. A wrapper's own engine process, such as the native CLI the npm
  `codex` launcher starts, dies too, and a version probe's group ends with
  the probe, and an engine whose watchdog cannot start is not started. The
  next start still reaps what left the group. macOS has no such signal;
  [agent processes](docs/configuration.md#agent-processes) says what applies
  there. An engine that failed preflight at startup is no
  longer unusable until a restart: a turn, a compaction, a delegation or a
  started agent that needs it probes the CLI again, at most every two seconds,
  as it does for a usable CLI that has since left `PATH`; between probes a
  CLI that left `PATH` is refused at once. A failure names the fresh reason
  and says that no restart is needed. An agent whose approval policy gates
  calls is refused, not run ungated, when the engine found for it can no
  longer ask before acting, such as a Codex CLI replaced by an exec-only
  build. `aether run` with a missing or unusable engine now exits non-zero
  and creates no agent; spawn schedules are still accepted, and each run's
  first turn probes again.
  Messaging a failed agent names `aether wake <agent>` and
  `aether restart <agent>`, and an engine killed by a signal with nothing on
  stderr no longer ends its error with a dangling colon. `aether doctor` in
  an empty `HOME` no longer creates `~/.codex/tmp`: the Codex probes run with
  a scratch `CODEX_HOME` that is removed afterwards. When that directory
  cannot be created, the reason names `TMPDIR` instead of advising an install.
- **A held database lock no longer loses a turn's reply or hangs the CLI
  (#307).** When another process held the store locked past SQLite's
  five-second busy timeout, a turn that already had its answer failed with
  "database is locked", dropping the reply and its usage. A turn now writes
  its reply, its usage, a failed invocation and its end again with bounded
  backoff, in order, until the lock clears; this covers Claude Code and Codex
  turns as well as API ones. Each write waits up to two minutes; past that
  the agent is recovered as after a restart, not failed. A daemon write, or
  one waiting behind it, no longer stalls every other connection while it
  waits: reads such as `aether agents` keep answering, and the write is
  refused as `unavailable` "store busy" once its busy timeout passes. A
  request the daemon still leaves unanswered times out after 60 seconds
  with a message that names a locked database as a likely cause. `aether
  wake` now tells the agent only the cause of its failure and to retry its
  work; the advice to run `aether doctor` and `aether diagnose` stays in the
  failure the operator reads. A turn that failed before recording an
  invocation keeps its number, so replay labels the woken turn "turn 2"
  instead of a second "turn 1".
- **An approval ends with its turn, `aether run --yes` answers delegated
  agents, and `--approval` names its classes (#309).** A Claude Code or
  Codex agent waits on an approval inside its turn, but when that turn was
  interrupted, cancelled or lost to a daemon restart the approval stayed
  pending: it stayed in `aether approvals` and the TUI, and approving it
  woke the agent, at the cost of a turn, for a call that no longer existed.
  Now the approval is denied by the system with a note that starts
  `turn ended` when its wait ends without an answer (the engine exiting
  mid-wait included), when its agent is cancelled or fails, and when
  restart recovery finds that an engine, a fallback included, ran the lost
  turn that raised it; it leaves every list and can no longer be approved.
  `aether run` watched only
  its root agent, so a delegated agent's approval or question was never
  shown and `--yes` never approved it, and the run stalled. It now follows
  the whole run: approvals and questions from the root's children and
  grandchildren are printed with the agent that asked, `--yes` approves
  them as it approves the root's, and an agent another client placed in the
  run is printed but never approved; the streamed reply and the outcome stay
  the root's. `aether set --approval` help names each class and the tools it
  covers, `aether set` notes when a list without `idempotent_mutation`
  leaves file writes ungated, and `aether agents` shows `waiting: approval`
  for an agent held on one, an engine agent mid-turn included.
- **An answered engine question no longer loses an earlier steered
  message (#306).** Answering a question recorded the reply consumed even
  while a message steered before it was still unacknowledged; if the engine
  then refused that message, it was skipped and never delivered. While a
  steered message is outstanding, the question is now told the reply follows,
  and the reply is steered right after it, so a refusal keeps both queued for
  the next turn.
- **A message taken in after a turn ended now wakes the agent (#329).** A
  message steered into a Claude Code turn just before the model called a
  turn-ending tool (`wait_for`, `ask_user`, a waiting `delegate`) was folded
  in only after that call, and was then recorded consumed even though the
  engine was being stopped. Nothing new was left to wake the agent, so it
  waited forever. Such a message now stays queued and starts the next turn,
  and a question the stopping engine asks is refused instead of being
  answered from the inbox.
- **Secrets are masked in full tool-output artifacts, `read_artifact` replies
  and run exports (#308).** The event log masked the excerpt of a long tool
  output, but the full copy stored as an artifact kept the text as printed,
  an API agent's `read_artifact` outcome committed up to 64 KiB of that text
  to the event log and sent it to the provider, and `aether runs export`
  masked secret shapes but not the values the daemon knows (listener token,
  MCP `token_env` values, provider keys). The runtime redactor, known secrets
  included, now masks a tool's full output before it is stored. A shell log
  is masked as a stream, so a large one is never held in memory, and its
  chunks never split a known secret, a key block, or a bearer token or AWS
  key assignment that spans lines. It also masks every harness outcome (as
  data, before it is rendered) and tool error before it is committed, a
  recorded outcome again when a re-driven call replays it or an interrupted
  turn's tool results are composed from it, approval and rule notes and
  revocation reasons when they are recorded, every tool reply, refusal and
  denial note the native-engine bridge returns to the engine, object keys as
  well as values in a tool's structured output, a known secret's
  JSON-escaped spelling as well as its own, every `read_artifact` reply to
  any connection, and every export record and payload. A `read_artifact`
  page, a `ReadArtifact` reply cut at its `max_bytes` and a shell log line
  cut at its size cap move the cut off any secret they see whole, and look
  far enough for a long token, a key block or a bearer value after blank
  space, so no part of it shows, within the limits the link below lists. An
  export a known secret would leave unimportable is refused. An artifact a
  client publishes is still stored as sent and masked on each of those ways out; the shell's
  own output log on disk stays raw for the agent. See
  [known limitations](docs/known-limitations.md#security-boundaries).
- **History expiry no longer judges whole tables under the commit gate
  (#314).** Expiring one finished run re-ran every retention guard, whole-table
  scans of the inbox, agents, events and more, while holding the runtime's
  commit gate and scheduler lock: about 165 ms per run with 100k inbox rows,
  during which every commit and `status` waited. The run is still judged in
  full beforehand, under no lock. Under the gate expiry now re-reads only the
  run's own agents and tasks and the rows written since that judgement, and
  judges in full again only when the run itself gained members or another
  connection wrote to the store. Held time for that run drops to about 1 ms;
  which runs expire and why the others are kept is unchanged. Schema version
  28 adds an `approvals(agent_id)` index for those checks; stores upgrade in
  place on first open.
- **Turn, delegation and command checks read only the agents they need
  (#314).** The per-turn budget check, the wake budget check, pause, resume,
  `update_agent` with `subtree`, delegation validation and the inspection
  scope decoded every agent the store had ever held, up to 230 ms per check
  with 20k archived agents, and validation searched that list once per
  subtree member. They now load the agent's subtree through one indexed
  query, and the delegation cap advisory loads only the ancestry of the
  delegating agent and of running turns: under 1 ms each at that scale.
  Results are unchanged, including the completed, cancelled, paused and
  archived descendants they count.
- **The daemon answers its socket before probing engines (#326).** `aetherd`
  used to run the Claude Code and Codex CLIs, resolve the default model, and
  search the event log for an open low-disk warning before it bound its
  socket, which took 6 to 9.5 seconds. It now binds as soon as the store is
  open and recovery has finished, and detects the engines, both at once, and
  the default model in the background. Until they finish, `aether status`
  and `aether doctor` show the engines as `starting`, and a request that
  would use an engine waits for them, or after 20 seconds gets a retryable
  `unavailable`. The open low-disk state is now kept in store metadata, so a
  restart reads it instead of scanning the log. The daemon log names each
  startup phase and how long it took.
- **Status, doctor and auth report current and correct state (#311).**
  Problems about one agent (a stall, a failed budget, deadline or
  scheduling check, a pending cancellation, a lease heartbeat) and about one
  queued task (a dependency check) stayed in `aether status` and the doctor
  after the agent ended or the task left the queue, until a restart; the
  scheduler now drops them then. Memory curation (admit, accept, reject,
  pin, forget, restore, retract) committed straight to the store and never
  reached the event bus, so a client following events missed every
  `memory.*` event; they are now published as they commit. `aether agents`
  shows a ready agent as "waiting: disk low" while the disk is below its
  floor, instead of "ready". `aether status` lists at most ten runs, the
  ones spending now first, and sums up the rest in one line; `--json` still
  lists every run. The daemon now marks its store while it runs and clears
  the mark when it stops cleanly, and `aether doctor` has a `shutdown` check
  that warns when the last run was killed, crashed or lost power, until the
  next clean stop. `aether auth` probes keyless local servers as
  `aether providers` and the doctor do: one nothing answers at is
  "unreachable", one that answers with an empty model list is "no models"
  (in all three), and one that serves models is "no auth needed" rather
  than "ready". Its columns fit their longest entry, and a CLI sign-in that
  is missing or expired reads "not signed in, run `aether login
  claude-code`" instead of the CLI's raw output. No `--json` field changed.
- **A detached daemon honours `--workspace`, remote spawn schedules run in a
  host workspace, and `--every` has a one-minute minimum (#310).**
  `aether daemon --workspace PATH` only worked with `--foreground`: the
  detached daemon (the default) was started without the flag, so new root
  agents were scoped to the directory it was started from, and a path that
  did not exist was accepted. The path is now resolved where the command
  runs, refused there when it is not an existing directory, and passed to
  the detached daemon as an absolute path. `aether schedule create
  --objective` recorded the client's current directory as each run's
  workspace, a laptop path on a remote host. It now takes `--workspace`,
  which `--remote` requires and which the host validates and canonicalizes
  as it does for remote `run`; the daemon also refuses a spawn template
  whose workspace is not an absolute directory on its host. `--every 1s`
  was accepted, and every occurrence of a spawn schedule can be a paid turn:
  the CLI, the `create_schedule` tool and the daemon now refuse an interval
  under 60 seconds with a message that names the minimum. Schedules created
  before this keep their interval.
- **Storage GC collects the workspaces of stopped delegated children
  (#325).** A delegated child stopped at its deadline left its isolated
  workspace registered as a worktree of the source repository indefinitely:
  GC kept it while any ancestor of its parent was live, while the child was
  Failed or Cancelled, and whenever the source checkout had been removed.
  `aether storage gc` and the background sweep now remove such a workspace
  once the child is stopped and its parent has ended or its source checkout
  is gone, then run `git worktree prune` in the source repository. Every
  preservation check still applies, so a workspace with unsaved files or
  commits found nowhere else is kept and its report entry says why, and
  `--dry-run` lists it as eligible without removing it. A stopped agent whose
  workspace was collected can no longer be woken or restarted into it.
- **Usage, times, CLI errors and configuration guidance are clearer (#315).**
  Usage lines read `N in · N cache-write · N cached · N out`, and cost bases
  consistently read `list price`, `provider-reported` or `mixed basis`.
  Replay, artifact, resolve and provider backoff times are marked UTC.
  Auto-start reports a daemon startup error as soon as it exits, rather than
  waiting ten seconds. Config errors list every unknown setting together;
  syntax errors say to fix the syntax, and error punctuation stays clean.
  TUI-only flags appear only in `aether --help` and `aether tui --help`.
  `aether daemon start` explains `aether daemon`; `aether stop` with no daemon
  exits 0 with `aetherd not running`. `aether login` without a provider lists
  them, and `aether login claude-code` without a terminal refuses with a hint.
  The docs and update hint give `aether stop && aether daemon` for headless
  hosts. The config template uses full model IDs, and the configuration docs
  list the aliases.
- **Reopening the TUI mid-turn shows pending steering again (#306).** The
  "steering · lands at the next tool call" lines are rebuilt on attach from
  the operator messages the running turn has not taken yet, and clear once it
  takes them.
- **Rejected messages return to the draft, and TUI shortcuts behave consistently
  (#312).** Images refused by a host older than protocol 19 and a first request
  sent without a model return to the agent's draft with their images. Uncertain
  delivery also restores the draft and never resends automatically; the no-model
  hint stays until the next key. Alt+O searches back through up to 64 messages
  for file references, the viewer hint reads `Alt+- / Alt+=`, and `/theme`
  previews the theme under the cursor, with Esc restoring the original.
- **Theme swatches keep their own colours after mono (#316, #317).** Choosing mono
  no longer strips colours from the `/theme` picker; only `NO_COLOR` keeps
  swatches colourless.
- **SSH terminals can confirm truecolor support (#318).** When `TERM` claims
  256 colours and `COLORTERM` is missing, the startup probe asks the terminal
  with DECRQSS and XTGETTCAP RGB and uses truecolor when confirmed. At 256
  colours, the user-message band picks the nearest colour that still stands
  out from the background.

## 1.2.6

Released 2026-10-26. A bug-fix release for Claude Code agents steered
mid-turn (#303). Protocol version 24 and store schema 27, both unchanged.

### Before updating

- Restart the daemon after the update (`aether stop`, then `aether`). There
  is no migration, and going back to 1.2.5 needs nothing more than its
  binary.

### Fixed

- **Messages steered into a Claude Code turn are recorded as delivered.**
  Claude Code 2.1.309 merges user messages sent close together into one turn
  and echoes the batch only by the uuids its members came with. Steered
  messages carried no uuid, so Aether never saw them accepted: the TUI kept
  them as "steering · lands at the next tool call" after the agent had
  answered them, and when the turn ended a new paid turn delivered them
  again. Each steered message now carries its own uuid, and an echo
  acknowledges its message and every older one; a CLI that echoes by text
  still matches as before. A late echo of a message already acknowledged
  in a batch acknowledges nothing, so it cannot take a newer message with
  the same text (#305, #303).

## 1.2.5

Released 2026-10-25. A patch release for long-running fleets: the daemon
writes far less and its database shrinks after history expires (#295), an
agent's leftover processes are stopped when it ends (#293), agents left
running after "database is locked" are recovered (#292), Codex and Claude
Code background jobs stay attached across `wait_for`, `ask_user` and a
waiting `delegate` (#297, #298), and the GitHub review sweep handles any
number of open PRs (#296). Protocol version 24, unchanged; the new reply and
status fields are additive. Store schema 27 (was 26).

### Before updating

- Restart the daemon after the update (`aether stop`, then `aether`). Its
  first start writes a pre-migration backup to `migration-backups/`,
  migrates the store to schema 27, and converts a store created before 1.2.5
  to incremental auto-vacuum when the disk has room for a copy of it. On a
  large store that first start can take a while.
- Aether 1.2.4 refuses a schema 27 store. To go back, stop the daemon and
  restore the `schema-26-before-27` backup as described in
  [Restoring a backup](docs/migration-backups.md#restoring-a-backup); what
  happened after the upgrade is lost.
- On Linux, processes an agent's engines leave behind (a model server, a
  detached job) are now stopped when the agent ends. Start anything meant to
  outlive its agent outside Aether.


### Added

- **Leftover processes are reaped when an agent ends (Linux).** Each engine
  carries its agent's id in its environment and, with a user systemd, runs
  in a scope named after the agent. When the agent completes, fails, is
  cancelled or runs out of time or budget, the daemon sends `SIGTERM` to
  every live process in its scopes or carrying its tag, waits
  `[agents] reap_grace_secs` (default 10), sends `SIGKILL` to the rest and
  records an `agent.processes_reaped` event. Elsewhere only a turn's own
  process group is stopped, as before. A daemon shutdown still only stops
  its running engines' process groups (#293, mengsig/archon#254).
- **`aether status` reports what the daemon writes.** Rows and bytes written
  since the daemon started, by event type and by table, with the database
  and WAL sizes and the heaviest kinds; `aether status --json` carries the
  full table under `writes` (#295, mengsig/archon#253).
- **Liveness in agent replies.** `get_agent` and `list_agents` replies carry
  `engine_alive` and `last_event_at`, additively (mengsig/archon#251).
- **`delegate` takes an optional `idempotency_key`.** A caller that lost the
  reply, for example to a client timeout, repeats the call with the same key
  and arguments and gets the child the first call created instead of a second
  one; the same key with different arguments is refused. Keys are scoped to
  the calling agent and kept with the daemon's other submission keys, usually
  for seven days; pruning the store to 100,000 keys can evict one sooner,
  and a repeat after that creates a new child (#291, mengsig/archon#252).

### Changed

- **The daemon writes far less and its database shrinks.** In an event of
  8 KiB or more, each string of 2 KiB or more (tool output, long messages)
  is stored once, zstd-compressed, in a side table that the last referring
  event's expiry removes; smaller events stay inline. Streamed usage readings are committed once per agent every 10 s,
  every 2 s under a token or cost budget, instead of every 2 s or at once.
  The store uses incremental auto-vacuum and each maintenance sweep returns
  free pages to the filesystem, so `aether.db` shrinks after expiry (#295,
  mengsig/archon#253).

### Fixed

- **Codex agents keep pending exec processes across `wait_for`.** A Codex
  command that outlived its tool call (a lock waiter, a CI run) died when the
  agent called `wait_for`, because the wait ended the turn and stopped the
  CLI. Both Codex modes now report such a command as a native background job,
  so `wait_for` keeps the session attached and returns when the process
  exits. A message that ends a Codex exec wait is handed over in its reply.
  Aether's MCP calls from Codex no longer time out after 300 s. Jobs are
  still reaped when the agent ends (#297, mengsig/archon#262).
- **Native background jobs survive `ask_user` and a waiting `delegate`.**
  While a Claude Code or Codex job runs, these calls hold their reply with
  the session attached until the operator answers or the child finishes,
  then hand over the answer or result and the jobs that finished meanwhile.
  A held `delegate` also returns at the `[scheduler] wait_timeout_minutes`
  check-in and on an urgent message (the user, the parent, a failed child),
  as a parked agent would. A waiting turn hands its engine slot to others,
  so a delegated child runs even at a one-turn limit. A Codex wait in the
  same tool batch as the command waits up to 500 ms for it to be reported
  running. The agent's final answer still stops its jobs, and the reaper
  still stops every process when the agent ends (#298,
  mengsig/archon#262).
- **A deleted workspace is no longer reported as a missing engine.** An
  engine spawn checks the working directory first and fails with
  `workspace missing: <path>`; an ENOENT from the spawn names the missing
  program only when the directory exists (#294, mengsig/archon#256).
- **Agents no longer stall after "database is locked".** A turn whose end
  hit a locked database retries it with bounded backoff, and a failure that
  still cannot be recorded recovers the agent as a restart would. A periodic
  sweep (`[scheduler] orphan_sweep_seconds`, default 60;
  `orphan_idle_minutes`, default 10) recovers any agent left running with no
  turn and records an `agent.recovered` event; an agent written to while the
  sweep reads it (a cancel, a pause) is left for the next sweep
  (#292, mengsig/archon#251).
- **The GitHub watcher's review sweep handles more than 30 open PRs.** It no
  longer fails every pass with "review sweep exceeds 30 PRs": each pass reads
  the next PRs of a saved cycle, oldest first, and resumes where it stopped,
  also across a daemon restart. The review sweep and issue/comment polling
  back off separately, so review errors no longer delay comment mentions.
  `[github_watcher] review_sweep_prs` (default 30) sets the per-pass limit.
  Operator authorship is looked up only for the mentions a pass can decide,
  so a long backlog cannot exhaust the pass's requests (#296, #290).

## 1.2.4

Released 2026-10-24. A small TUI patch release: the agents tree draws a
parent that only coordinates as a header of its pipeline (#287,
mengsig/archon#247), and the HTML viewer's Chromium screenshot no longer
times out on a loaded machine (#286). Protocol version 24, unchanged. Store
schema 26, unchanged.

### Before updating

- Nothing is required. Only the TUI changed, so a daemon still running 1.2.3
  keeps working with the 1.2.4 TUI; restarting it (`aether stop`, then
  `aether`) only brings its version in line.

### Changed

- **Passive parent agents are group headers in the agents tree.** A parent
  that has children and never took a turn of its own shows its pipeline (its
  role past the last `:`) and short id instead of a model, the subtree's
  rolled-up status (running if any child runs, else failed, else done) and
  cost, and the time from its creation until the subtree finished
  (#287, mengsig/archon#247).
- Agent names in the tree are cut at the end rather than the middle, so the
  start of a long name stays readable (#287).

### Fixed

- **HTML screenshots on a loaded machine.** The Chromium screenshot behind
  the HTML viewer gets 60 seconds instead of 15, since Chromium's start is
  CPU-bound and took four times longer under load (#286).

## 1.2.3

Released 2026-10-22. A patch release that fixes what the 2026-10-22
end-to-end pass found (#262, #263, #265-#271): a silent engine turn is
stopped and resumed instead of hanging, ^C reaches spawned tools again, a
killed daemon's leftover tool processes are reaped at the next start, and
oversized messages are refused before they bloat the store. It also adds a
hard spend stop per run (#100), keeps reply obligations across daemon
restarts (#104) and records the tools a Codex agent was offered (#221).
Protocol version 24, unchanged; the new status fields and events are
additive. Store schema 26, unchanged.

### Before updating

- Restart the daemon after the update (`aether stop`, then `aether`); a yes
  to the update offer on launch does this for you. A daemon still running
  1.2.2 has no stall watchdog, hard stop or message size limit until it
  restarts.
- New agents with no `model.default` now use the engine's balanced, priced
  model (`claude-code/claude-sonnet-5-5`, `codex/gpt-6.1-sol`) rather than
  the CLI's unpriced `default`. Set `model.default` to keep another one. An
  unknown `model.default` is now refused by name when an agent is created
  instead of being replaced silently.
- Messages and task objectives above 2 MiB are refused; attach large content
  as a file or artifact.


### Added

- **Hard spend stop per run.** `[scheduler] run_hard_stop_usd` and
  `run_hard_stop_tokens` interrupt every running turn of a run once its
  recorded spend reaches either limit, record one `run.hard_stop` event and
  refuse turns whose reserved estimate would cross the stop. `aether status`
  lists the configured stops and reports a held run (#100).
- **Stall watchdog for engine turns.** After 15 silent minutes with no tool
  running (`[scheduler] engine_stall_minutes`, `0` turns it off) Aether
  records an `agent.stalled` event, stops the engine and resumes its session,
  twice at most, then ends the turn with a visible error and leaves the agent
  idle. `aether status`, `aether run` and the TUI show the stall (#263).
- **`aether storage backup`** writes a verified, zstd-compressed snapshot of
  the database to `backups/` (`--output DIR` for another directory), whether
  or not the daemon runs (#268).
- `aether run` takes `--token-budget`, `--cost-budget` and `--max-turns`
  (#265).

### Changed

- **New agents default to a priced, balanced model**, and an unknown
  `model.default` is refused by name with the valid choices (#266).
- `aether schedule create --target` no longer needs `--payload`; pause, resume
  and cancel print one summary line, and `--every` errors say a bare number
  counts seconds (#265).
- `aether diagnose` writes `aether-diagnose-<time>` when `--out` is left out,
  and `aether version` prints the version and protocol version (#265).
- `aether github-watcher add` says when it turns polling on (#271).
- `/theme` opens the theme list instead of the Settings form (#270), and the
  remote web app's palette has its own `/theme` too.

### Fixed

- **^C stops spawned processes again.** Tool commands, PTY terminals, MCP
  servers and engine CLIs no longer inherit an ignored SIGINT from a daemon
  started in the background (#262).
- **Leftover processes after a killed daemon.** Each engine carries a random
  token, and the next daemon start kills every live process holding it, so a
  shell tool's own process group no longer survives a `kill -9` of the daemon
  (#269).
- **Store and WAL bloat.** Messages, task objectives, trigger and schedule
  payloads above 2 MiB are refused with the size and the limit, and the
  checkpointer truncates a fully copied WAL above 8 MiB (#268).
- **Reply obligations survive a daemon restart.** A direct message that owes a
  reply is recorded as `reply.owed` and discharged by `reply.given` with the
  committed reply, so a restarted turn still answers it (#104).
- **Login guidance and quieter diagnostics.** A Claude Code or Codex run
  rejected with a 401 names the login command; a crash a later start
  acknowledged no longer counts as a problem in `aether status` or
  `aether doctor`; a held storage sweep lock is a quiet skip (#267).
- **MCP HTTP authentication.** Failed authentications are throttled per
  source and paced, without locking out a client that presents a valid token
  (#271).
- **Codex tool inventory.** The Codex session event lists the tools Aether
  offered, and a missing `complete_task`, `fail_task` or `delegate` is flagged
  as a protocol warning (#221).
- `aether daemon --help` and `aether serve --help` print their help again, and
  `aether run` keeps replies of separate turns on separate lines (#265).
- **TUI.** The file viewer keeps the indentation of plain text and code, and
  closing it shows the board it hid again (#270).
- The prompt-integrity tests that send an oversized message run on a
  small-context model, so they stay under the new 2 MiB message limit and
  still reach the context-budget check (#282).

## 1.2.2

Released 2026-10-21. A patch release from an end-to-end pass over Aether:
Claude agents get their real 1M window and compact at 256K, `/compact` asks
the engine or API to fold its own context, `--no-yolo` gates shell commands
that reach the network, the daemon isolates damaged records instead of
stopping, `aether` offers a newer release on launch, and the TUI viewer
reads PDF and HTML. Protocol version 24, unchanged; the new events and status
fields are additive. Store schema 26, unchanged.

### Before updating

- Restart the daemon after the update (`aether stop`, then `aether`). A daemon
  still running 1.2.1 keeps its old context windows, compaction and approval
  gating until it restarts. From 1.2.2 on, a yes to the update offer on launch
  does this for you.


### Added

- **Update offer on launch.** `aether` checks the latest release beside
  startup (bounded, cached for 6 hours, silent offline) and asks `Update and
  restart now? [Y/n]`; a yes runs `aether update`, stops the daemon and starts
  the new build. `s` skips a version. Off with `[update] check = false` or
  `AETHER_MANAGED_BY` (#245).
- **`/compact` asks the engine to fold its own context.** On a Claude Code
  agent it resumes the session with `/compact` and a short brief, keeps the
  session and records the fold as `compaction.native` with its token counts
  and time; a direct Anthropic agent asks the API's summarize compaction and
  replays the signed block it returns. Other agents keep Aether's compactor,
  and any engine failure falls back to it. `aether compact` now waits for the
  outcome of its own request, prints who folded the context, and exits 1 with
  what to do next on failure (`--no-wait` keeps the old behaviour) (#244).
- **PDF and HTML in the file viewer.** PDF pages render through `pdftoppm` or
  `mutool` with a page counter. PgUp/PgDn turn pages, and Alt+T shows the page
  text from `pdftotext`, which is also the fallback without a renderer. HTML
  shows as readable text (headings, lists, tables, code, numbered links that
  are never followed; scripts and styles dropped), with parsing bounded in
  time, nodes and depth. Alt+T takes a screenshot with headless Chromium,
  offline and sandboxed with no access to local files. Alt+E opens the file
  in a browser (#231).
- **A host welcome block.** The optional `welcome` field of a host-commands
  file is shown in the TUI header in place of the aether brand and puts the
  host's commands first in the `/` palette and `?` help; a malformed welcome
  drops only that block (mengsig/archon#210).

### Changed

- **Claude models carry their real 1M context window** and compact at an
  absolute token count, 256K for Claude and 272K for Codex by default,
  configurable per provider or model with `[models.compaction_tokens]` and
  clamped to the window. Claude Code gets `CLAUDE_CODE_AUTO_COMPACT_WINDOW`
  and Codex `model_auto_compact_token_limit` so their own auto-compact fires
  there, and the direct Anthropic provider uses server-side compaction. The
  inspector bar, the footer, `inspect_state` and `list_models` measure
  context against that threshold rather than the window (#244).
- **First run picks the engine's own default model**, says what to run when
  no engine is signed in, and shows the price up front (#236).

### Fixed

- **`--no-yolo` gates shell commands that reach the network.** A shell call
  that runs a network client, a remote git subcommand, a package install,
  rsync to a host or `/dev/tcp`, anywhere in a pipeline, chain, subshell or
  `sh -c`, now asks as an external effect on the API path, the bridge and
  Claude Code's permission prompts; gated Codex turns run with sandbox network
  off. The heuristic only ever raises a call's class, and very large commands
  are gated unread (see [the guide](https://github.com/mengsig/aether/blob/main/docs/guide.md))
  (#238).
- **Daemon recovery and diagnostics.** Damaged agent, task and lease records
  are preserved with actionable quarantine notices. Recovery and background
  task failures no longer stop unrelated work or the local serving loop, and
  garbage collection waits while an owner is unknown. `aether status` and
  `aether doctor` show recovery problems and the latest persistent panic or
  fatal-error record; a prior crash is announced once at the next startup.
- **Crash recovery hints.** When the run subscription ends before an outcome,
  `aether run` names the agent and how to continue it, and a resumed agent is
  told to issue one blocking call for a wait instead of polling (#241).
- **Auth and doctor agree with what the daemon can run.** An expired Claude
  login without a refresh token is no longer reported ready (the check follows
  `CLAUDE_CONFIG_DIR`), and `aether doctor` names engines it finds that the
  daemon's PATH cannot reach (#237).
- **CLI consistency.** A `not_found` error code, unique live agent names,
  durations for `--every`, finished schedules found by name, and the agent
  as a positional argument of `aether events` (#239).
- **Resource hygiene.** Workspace GC no longer keeps reporting a discarded
  workspace whose directory is gone, and `aether send` warns on stderr above
  256 KiB and recommends an artifact; the message is still sent. Storage GC
  also removes marked scratch directories of permanently final agents while
  retaining live, resumable, and unproven owners (#240).
- **TUI.** Long cell text in Markdown tables wraps instead of being cut off
  (#230). The viewer says plainly when a file is missing, each agent keeps its
  own composer draft, and merged images over the byte limit are refused with
  the draft kept (#242).
- **HTML screenshots say when Chromium's sandbox cannot start.** Where AppArmor
  blocks unprivileged user namespaces (Ubuntu 23.10+), the viewer says so in
  one line instead of showing Chromium's crash dump; the sandbox stays on. CI
  allows those namespaces so the isolation test really runs there.

## 1.2.1

A small patch release: a notification center for agents and services, a TUI
side pane that previews local files, Ctrl+V pasting the clipboard image, and
two fixes to the GitHub watcher. Protocol version 24, unchanged; the new
commands and replies are additive. Store schema 26 (was 25): a
`notifications` table, created idempotently on first start.


### Added

- **Local files beside the chat.** Click a file reference or use Alt+O to
  preview PNG, JPEG, GIF, WebP, Markdown and text in a resizable side pane.
  Native terminal graphics fall back to Unicode half blocks. Esc closes the
  pane while the agent continues; `Alt+E` opens any file externally. Files
  outside the workspace require confirmation; remote files are never fetched.

- **A notification center.** Agents and services such as Archon post
  questions, blockers, decisions, outcomes and news to one durable center per
  daemon. The TUI counts unread notifications at the bottom right, making
  questions and blockers stand out, and `/notifications` (Alt+N) opens a panel
  to answer, mark read, resolve or jump to the posting agent's chat. An answer
  reaches a posting agent's inbox; a service reads it from the
  `notification.answered` event. Agents post with the new `notify` tool,
  services with `post_notification`, `list_notifications` and
  `resolve_notification` behind the `notifications` feature; reposting under
  the same key updates the one notification. The newest 500 resolved ones
  are kept. Older clients see the changes as ordinary custom events, and an
  older daemon is simply skipped (see
  [the TUI guide](https://github.com/mengsig/aether/blob/main/docs/tui.md#notification-center)
  and [the protocol](https://github.com/mengsig/aether/blob/main/docs/protocol.md#notification-center)).

### Fixed

- **Ctrl+V pastes the clipboard image, as in other agent harnesses.** It used
  to prefer any text offered beside an image, so an image copied from a
  browser, a chat app or another app that also offers text pasted that text.
  Ctrl+V now attaches the image whenever the clipboard holds one, attaches a
  single image file copied in a file manager (`text/uri-list`), and pastes the
  text otherwise; Ctrl+Shift+V, the terminal's own paste, stays text. With the
  board, a view or find holding the keys, Ctrl+V and Alt+V now say why
  nothing was pasted instead of doing nothing (see
  [images in the TUI guide](https://github.com/mengsig/aether/blob/main/docs/tui.md#images)).
- **GitHub operator logins dispatch without write access.** A login in the
  watcher's `operator_users` may dispatch on any watched repository whose
  `allowed_users`, if set, admits it, without the collaborator-permission
  lookup. Bots never dispatch, everyone else still needs write access, and
  operator standing still requires the text's author to be a verified
  operator login.
- **An ignored GitHub request someone expects an answer to is no longer
  silent.** A request ignored from an operator login, or from a human without
  write access, leaves one notice per thread and reason, naming the
  repository, thread, login and reason: a note on the thread's live agent, or
  else a `github.watcher.ignored` event. It never starts a turn. The
  `ignored` count in `status` is unchanged (see
  [GitHub watcher](https://github.com/mengsig/aether/blob/main/docs/github-watcher.md#ignored-requests)).

### Dependencies

- zstd 0.14 (store migration backups), aws-lc-rs 1.18.2, schemars 1.2.3,
  serde_json 1.0.154, sha2 0.11.1 and tokio 1.53.3.

## 1.2.0

A hardening release. Secrets are masked in more places (native engine output,
MCP listings, any repeat of a known token), the webhook door keeps replay
protection across restarts, and the daemon survives its own crashes and
panics more cleanly. Hosts can show a command's result at once with a note
level, the daemon reads the fleet in linear time, and `make bench-release`
compares a release candidate with the last release before it ships.
Protocol version 24, store schema 25.

### New

- **`make bench-release`, a paired release benchmark.** It runs a frozen set
  of short coding tasks on the last release, the candidate and the plain
  native CLIs, for Claude Haiku 5.5 and GPT-6 Luna at low effort, in
  parallel under a load gate, a USD budget and a per-trial spend guard. A
  paired bootstrap over tasks gates the candidate: it fails when, at 95%
  one-sided confidence, its pass rate is more than 5 points below the old
  release's or its cost more than 15% above it. An exact McNemar test is
  reported beside it. Runs resume, and each trial gets its own daemon, data
  directory and short TMPDIR. It is a release-time check, never part of CI (see
  [Release bench](https://github.com/mengsig/aether/blob/main/docs/release-bench.md)).
- **Notes carry a level.** `append_note` takes `level`: `info` (the
  default), `applied` or `refused`, so a host can show an operator command's
  result at once instead of waiting for a model turn. The TUI labels the row
  `note`, `applied` or `refused`. The level is display-only: it wakes no
  agent and reaches the model only through `context: digest`.
- **`schedule list` counts skipped ticks.** Each line ends with the number of
  occurrences dropped while the target was paused, among the newest 1000
  recorded. A skipped occurrence does not count towards `max_deliveries` and
  is never replayed.
- **`aether run` shows the disk gate and engine retries** while it waits.
- **The Python client can speak to an older daemon.** `AetherClient` takes
  `protocol_version` (17 to 24, default 24) for the version its hello asks
  for, so a caller can reach a 1.1.x daemon, which serves 17 to 23.

### Security

- **Known secret values are masked verbatim.** The daemon seeds its redactor
  with the TCP listener's token and the values of every variable it treats as
  a secret (`[listen]`, `[serve]` and MCP `token_env`, provider API key and
  bearer variables), so tool output or an engine error that repeats one is
  masked even when it has no recognisable shape.
- **Native engine output is redacted.** Native tool results and engine stderr
  pass through the redactor before they are stored. The redactor also knows
  JWT, AWS secret key, Slack, GitLab, Stripe, npm and Hugging Face shapes,
  and private keys cut by stderr truncation.
- **`mcp list`, `mcp list --json` and `status --json` mask secrets** in an
  MCP server's URL password and secret-looking arguments.
- **MCP `token_env` is hidden from tools and engines,** and a stdio MCP
  server's `env` may not name a hidden variable.
- **The webhook door is hardened.** `aether serve` refuses a route whose
  secret is shorter than 32 bytes, answers malformed requests with 401, stale
  or replayed deliveries with 409 and bodies over 1 MiB with 413, and keeps
  replay records in an owner-only `webhook-replay.db` that survives restarts
  (see [Signed webhook door](https://github.com/mengsig/aether/blob/main/docs/configuration.md#signed-webhook-door)).
- **Special-purpose IPv6 destinations are refused** by the public address
  boundary, so an embedded IPv4 address cannot bypass it.
- **Engine tokens are 32 random bytes** compared in constant time.
- **The installer refuses URL userinfo and cleartext redirects.** wget now
  walks redirects itself, following only https hops, so release downloads
  through wget work again.
- **A socket path that is not a socket is refused** instead of deleted.

### Performance

- **`get_tree` is linear** in the fleet, and the heavy reads (`list_agents`,
  `list_runs`, `get_run_report`, `replay`, `get_tree`) run off the async
  workers. A subscription caches each agent's parent and run, so a streamed
  delta no longer reads the store.
- **Scope checks walk parents instead of decoding the fleet.**
  `send_message`, `cancel_agent`, `wait_for` and artifact ownership use a
  parent walk or a recursive query.
- **The scheduler reads only budgeted agents** and skips deadline reads when
  idle.
- **The TUI stops refetching the tree on lease renewals,** and its status
  view no longer decodes the whole fleet.

### Fixed

- **Completed runs expire again.** Lease renewals and memory admission events
  were stored without their run, so a run with a long turn was kept from
  history retention forever. Both now carry their run, and schema 25
  backfills the existing ones.
- **The scheduler survives a panic.** A panic or error in one maintenance
  step is logged and counted instead of ending the scheduler loop, the other
  steps still run, and no turn starts while a limit-enforcing step failed.
- **Artifact eviction commits with its event,** so a refused commit leaves the
  artifact live for the next sweep.
- **Orphaned engines are reaped after a daemon crash.** The daemon records
  each engine process group and kills the recorded groups at its next start
  while their pid and start time still match. The first stdin write error
  reaches the turn's outcome.
- **`aether serve` reconnects** to a restarted daemon and answers 503 while it
  is down, where every webhook used to fail with 404.
- **Turn-ending tools end the turn.** A side-effecting tool call that arrives
  after `complete_task`, `fail_task` or a wait is refused.
  `complete_task` and `fail_task` bound their payloads, require `structured`
  to be an object and treat `structured: null` as absent. `inspect_state`
  reports the cost budget, turn limit and deadline.
- **A deliberate park no longer marks a run's cost incomplete.**
- **Shell capture leaves the worktree.** Foreground shell logs go to the
  agent's temp directory, capped at 256 MiB, so they no longer keep an expired
  workspace from GC.
- **Workspaces:** integration writes new files 0644 or 0755 under the umask
  instead of 0600; a failed creation logs its cleanup errors and orphaned
  snapshot refs are swept; an isolated delegation from a subdirectory says
  why it needs the Git root; a discarded workspace is reported by name.
- **`read_artifact` replies stay under the frame limit,** and frames
  pipelined with `hello` decode.
- **Budgets read cleanly.** Budget reasons print without floating-point
  noise, and an exceeded cost budget warns before the stop with a readable
  message.
- **`aether mcp serve` follows JSON-RPC:** -32700 for unparsable input,
  -32600 for batches and non-objects, -32002 before the handshake.
- **CLI:** a closed stdout pipe exits quietly; error causes print once and
  hints name real commands; `send`, `run` and `trigger` refuse empty input
  and read stdin; agent names are validated at creation and the agents table
  aligns by display width; `--max-turns 0` clears the limit and a past
  deadline is refused; `doctor` validates `[model] default`; `logout`
  validates the provider and `login` explains a missing terminal;
  `aether providers` shows a keyless local server that nothing answers at as
  unreachable, as `doctor` does.
- **Daemon logs:** no ANSI escapes when not on a terminal, retention at DEBUG,
  and `events --follow` ends with its stream.
- **TUI:** `TERM=dumb` selects plain mode, and a PAUSED badge and the
  `/pause` and `/resume` echoes stay visible in narrow layouts.

### Docs

- Which commands start the daemon, every long option's help, the CI table,
  orphaned delegated children and unlimited delegation depth, skipped schedule
  ticks, and the release bench.

### Protocol

The protocol is now version 24; this build still serves clients from 17.

- **24:** `level` on `append_note`. A level other than `info` needs a
  version 24 daemon: the Rust client refuses it to an older one before
  sending. The level rides in the note event's payload, which an older
  client decodes without it and shows as a plain note.

### Before updating

- **Store schema 25.** Backfills the run of lease renewals and memory
  admission events. The migration is one way: Aether saves the old database
  first (see
  [migration backups](https://github.com/mengsig/aether/blob/main/docs/migration-backups.md)), and a binary that predates
  schema 25 refuses to open a migrated database. To go back, stop the daemon
  and restore that backup with the older binary; changes made since are lost.
- **Webhook secrets need 32 bytes.** `aether serve` refuses to start with a
  route whose `secret_env` value is shorter. Keep `webhook-replay.db` beside
  `aether.db` across restarts.
- **`aether trigger` requires a JSON payload,** and `complete_task` and
  `fail_task` refuse a `structured` that is not an object.

## 1.1.1

Delegated swarms can now coordinate directly: workers find their siblings with
`list_peers`, message them with a `send_message` that stays within the team,
and read the recipe from `swarm_playbook`. The swarm tools are withheld from
agents they cannot help, so a lone root agent's tool list barely grows.

### New

- **Swarms: delegated peers find and message each other.** A lead can split
  one change across parallel leaf workers in isolated workspaces, and the
  workers coordinate directly instead of relaying through the lead.
  `list_peers` pages a delegated agent's siblings (id, name, role, status,
  task and a short objective), and a sibling's `send_message` wakes a peer
  waiting on its inbox or on `wait_for(message_from)`. `swarm_playbook`
  returns the recipe: disjoint tasks with owned paths, `leaf: true` workers
  with `allowed_paths`, peer coordination, and integration in plan order.

### Changed

- **A delegated agent's messages stay within its team.** `send_message` from
  a delegated agent reaches only its parent's subtree and its own ancestors,
  and a `subtree=true` fan-out only its parent's subtree. A refused message
  is an error the model sees, naming the rule. Root agents keep their reach.
- **Swarm tools cost nothing where they cannot help.** `list_peers` is
  offered only to delegated agents, since a root agent has no peers, and
  `swarm_playbook` only to agents that may delegate. A lone root agent's
  tool list grows by 185 bytes over 1.1.0: 173 from the playbook's short
  descriptor and 12 from a `send_message` description tweak;
  the playbook's text is returned by the call, not carried in the
  description.

## 1.1.0

Delegated agents now share a warm, size-bounded build cache outside their
workspaces, and an operator can diff, integrate or discard a child's work,
answer pending approvals in batches, follow `aether events` as a filtered
timeline and name agents by name, prefix or `@last` in every command.
Provider quota headroom and reset times are visible, and stale usage can be
refreshed on request. `aether update` shows the release notes and warns
before a one-way migration, and a daemon that outlives an update keeps its
MCP tools. Protocol version 23.

### New

- **Delegated builds share an Aether-owned build cache.** Agents in a
  repository workspace build into a cache outside it, one partition per
  repository and run under `aether.build-cache` beside `aether.db`, so a
  run's isolated children share warm output instead of each building a cold
  `target/`. `[build_cache]` sets the root and the exported variables
  (default `CARGO_TARGET_DIR`); they are set for engine CLIs and host
  commands and are writable inside the engine sandboxes. Storage GC keeps
  the cache within `[build_cache] max_bytes` (default 15% of its
  filesystem), evicting partitions no live agent leases, least recently used
  first; the disk guard does the same when the disk runs low. Only
  partitions Aether marked as its own are evicted. `aether storage` lists
  each partition's bytes, last use and leases. A client can name its own
  directory with `config.build_cache` behind the `build_cache` feature.
- **Review a child's work from the CLI.** `aether workspace diff`,
  `integrate` and `discard`, and the protocol commands `workspace_diff`,
  `workspace_integrate` and `workspace_discard` behind the
  `workspace_review` feature, land or drop an isolated child's worktree
  without asking its parent. The diff carries files, diffstat, commits and a
  patch capped at 256 KiB. Integration runs the agent tool's preflight and
  conflict check and names every conflicting path without writing. Discard
  refuses while any live agent works in the worktree unless forced. Each
  turn records its workspace HEAD at start and end, so commits are
  attributed to turns.
- **Pending approvals in one list, answered in batches.** `aether approvals`
  lists pending approvals with their agent, tool, arguments, side-effect
  class and age, filtered by `--agent`, `--subtree` or `--run`.
  `aether approve` and `aether deny` take `--all-pending` with one of those
  scopes, confirm the count (`--yes` skips it) and answer only that snapshot.
- **`aether events` is a usable timeline.** On a terminal it shows the
  latest 50 matching events; `--tail N` bounds any mode and `-f` follows.
  Filter with `--agent`, `--run`, `--task`, `--type`, `--family`, `--since`
  and `--grep`; `--json` prints one event per line.
- **Names, prefixes and `@last` wherever an id is expected.** Every CLI
  argument that takes an agent, run, task, approval or schedule id accepts a
  unique id prefix, with or without its `agt_`-style part, an exact name
  unique among live agents or schedules, `@last` for the newest agent of the
  current run, and `@viewed` for the agent a running TUI shows. Ambiguity is
  refused with the newest candidates listed. Memory scopes and the
  `aether events` and `aether workspace` filters resolve the same way.
- **Provider quota headroom with reset times.** `aether providers`, the TUI
  usage view, the `providers` reply and a new read-only `provider_usage`
  MCP tool show each provider's remaining percentage and reset time per
  window, and whether the report is stale. `[providers] usage_stale_after`
  (default 900 seconds) sets when it is.
- **Stale provider usage can be refreshed on request.** The
  `refresh_provider_usage` protocol command and MCP tool, behind the
  `provider_usage_refresh` feature, renew stale observations without
  starting ordinary work. A probe spends a small native engine turn, so each
  provider must opt in with `usage_probe = "turn"` in `providers.toml`; the
  default is `"disabled"`. Attempts are spaced by
  `providers.usage_refresh_interval` (600 seconds) and bounded by
  `providers.usage_refresh_timeout` (15 seconds). A probe whose cleanup
  cannot be confirmed quarantines further refreshes of that provider until
  the daemon restarts.
- **Notes on an agent's transcript that wake nothing.** `append_note`
  (protocol 23, `notes` feature, operate access) records a note on an agent
  without queueing a message or starting a turn. With `context: digest` the
  agent's next turn sees it in a compact list. The TUI, `aether replay` and
  the phone's activity feed and conversation show notes.
- **A host can add its slash commands to the TUI menu.** `aether tui
  --host-commands <PATH>` reads a JSON file of commands, which appear in the
  `/` popup and `/help` after the built-ins, marked with the host's name
  (Archon's `/answer`, for example). Choosing one sends the line to the
  viewed agent; the TUI never runs it. A malformed, repeated or built-in
  named entry is left out, and an unreadable file loads none; the TUI starts
  and says why once.
- **`aether update` shows what a release asks of you.** Before downloading,
  it prints the target release's summary and the "Before updating" notes of
  every release it crosses, read from the `CHANGELOG.md` each release now
  publishes. When one announces a one-way store migration it asks for
  confirmation; `--yes` skips the question and no answer is a no.
  `aether status` and `aether doctor` show "running X, installed Y" for a
  local daemon, doctor warns while they differ, and `status --json` adds
  `installed_version`.
- **Migration backups are compressed and capped.** A schema migration
  writes its pre-migration snapshot as a verified zstd file
  (`.sqlite.zst`), and storage GC keeps at most
  `[storage] migration_backups_keep` (default 2) of them whatever their age.
  [Restoring a compressed backup](https://github.com/mengsig/aether/blob/main/docs/migration-backups.md)
  is documented.
- **Storage GC can prune ignored build output.** Declared build directories
  (`target/`, `node_modules/`, `.venv/`, `__pycache__/` and `dist/` by
  default, configurable per repository) that Git ignores no longer keep a
  finished workspace from being collected, and
  `aether storage gc --prune-build-output [--dry-run]` deletes that output
  before re-running every safety check.
- **Claude Code telemetry carries Aether ids.** When
  `CLAUDE_CODE_ENABLE_TELEMETRY` is set in the daemon's environment, Claude
  Code children get `aether.run_id`, `aether.agent_id` and `aether.task_id`
  appended to `OTEL_RESOURCE_ATTRIBUTES` and a `TRACEPARENT` derived from the
  run. Aether does not turn telemetry on itself.

### Fixed

- **A daemon that outlives `aether update` keeps its MCP tools.** The daemon
  launched whatever binary was installed as its MCP bridge, so after an
  update every new native session got a bridge that spoke a protocol the
  daemon did not, and lost its Aether tools. The daemon now publishes its
  own image into an owner-only `<data>/bin` at startup and bridges from it.
  `aether status` prints the bridge path and `aether storage` lists the
  copies under `bridge_copies`.
- **Clients negotiate a common protocol on every transport.** A local client
  asked only for its own protocol, so a newer client refused an older daemon
  that spoke an older version both knew; only SSH retried. Unix, TCP and SSH
  now negotiate down the same way, and the Rust client refuses a command the
  connection cannot carry before sending it. An MCP bridge that cannot reach
  a usable daemon now stays up and explains why in every tool call.
- **A missing MCP token fails auth instead of connecting anonymously.** A
  server whose `token_env` names an unset or empty variable is reported as
  `auth_failed` with the variable it expected and is never contacted.
  `mcp list`, the TUI and doctor show each server's auth state.
- **Doctor reports unreachable local providers.** No-auth local servers are
  probed with a short timeout and reported "not reachable at host:port"
  instead of ready, and doctor fails when the default model's provider is
  not ready. The TUI shows its `/login` hint only for the new `no_model`
  error and otherwise keeps the daemon's message.
- **Unknown slash commands reach the attached agent.** A `/name` that is not
  an Aether command is sent verbatim to the viewed live agent, so Archon's
  `/answer`, `/approve`, `/reject`, `/merge` and `/archon` work from the TUI
  and plain mode. The first one in a session says it was forwarded; with no
  live agent in view it is still refused.
- **Status forecasts spend from recent usage.** A run's rate covers the last
  15 minutes of usage instead of its lifetime, so an idle run forecasts
  nothing. Human output of `aether status` and `aether storage` prints tokens
  and bytes in readable units; `--json` keeps exact values.

### Protocol

The protocol is now version 23; this build still serves clients from 17.

- **21:** the `no_model` error code for creating an agent with no model named
  and no default. Older clients get `invalid_argument`.
- **22:** `workspace_diff`, `workspace_integrate` and `workspace_discard`,
  behind the `workspace_review` feature.
- **23:** `append_note`, behind the `notes` feature, and the `not_started`
  replay frame that holds notes of an agent with no turn. Older clients do
  not receive that frame.
- Additive in this release: `headroom` on each `providers` row,
  `config.build_cache` on `create_agent` behind the `build_cache` feature,
  `refresh_provider_usage` behind the `provider_usage_refresh` feature,
  `prune_build_output` on `storage_gc` behind the feature of that name, and
  `auth` on MCP server health.

### Before updating

- **Agents build into Aether's build cache.** Agents in a repository
  workspace now get `CARGO_TARGET_DIR` pointing at a partition under
  `aether.build-cache` beside `aether.db` instead of building into the
  worktree's `target/`. Storage GC evicts unleased partitions once they hold
  more than 15% of that filesystem. Set `[build_cache] root` or `max_bytes`
  to change this, or `env = []` to export nothing (see
  [Build cache](https://github.com/mengsig/aether/blob/main/docs/configuration.md#build-cache)).
- **At most two migration backups are kept.** Storage GC now removes
  migration backups beyond the newest `[storage] migration_backups_keep`
  (default 2) whatever their age, where it used to keep the newest three.
  Raise it before updating to keep more.
- **An MCP server with a missing token stops connecting.** A server whose
  `token_env` variable is unset or empty used to connect without a token; it
  now fails auth. Set the variable, or mark the server `auth = "optional"`
  if it is meant to work without one.

## 1.0.10

Each agent now gets its own private temp directory instead of sharing the
system's, and startup and `aether doctor` warn when that directory is on
tmpfs or its path is too long for sockets. Cost figures are more accurate: a
Claude Code request the API refuses costs a complete $0 instead of an
unknown amount, and a Claude Code receipt that can't be used leaves the cost
marked incomplete when the agent was seen spending.

### New

- **Each agent gets its own temp directory.** The processes an agent starts,
  meaning its Claude Code or Codex CLI and the host commands, background jobs
  and terminals it runs, get `TMPDIR`, `TMP` and `TEMP` pointing at a private
  0700 directory. That directory sits under `[agents] temp_root`, which
  defaults to `t` in the data directory. The root is resolved to its real
  path at startup. The daemon refuses to start on a configured root that is
  not private to the user or rwx for its owner, sits under a parent others can
  change, or that another instance has claimed. If the default root can't
  be used, it warns and agents keep the daemon's temp directory. Startup and
  `aether doctor` warn when the root is on tmpfs or too long for socket paths.
  The length warning also gives the length inside Claude Code's sandbox
  directory. `aether storage` reports their size under `agent_temp`. Nothing
  is deleted yet.

### Fixed

- **Unusable Claude Code receipts keep a cost floor when spend is observed.**
  Missing or invalid dollars, all-zero receipts, and missing or reset
  baselines leave an `Unreported` gap when the invocation streams usage or
  any receipt so far in the process reports nonzero per-turn usage.
  Model-less streams count too. Receipts without spend evidence keep their
  previous recovery behavior.
- **A Claude Code request the API refuses costs a complete $0.** When the
  API refused an agent's request with HTTP 400, 401, 403, 404 or 413, its
  all-zero receipt was treated as unknown cost and the agent showed an
  incomplete $0. The API does not bill those statuses, so such a receipt now
  counts as $0 with no gap. This holds only for the process's first receipt,
  with no usage streamed, no model output, every counter zero, and every
  earlier retry caused by one of those statuses. Otherwise the gap stays.
  That includes a retry after a dropped connection, a timeout, 429, 5xx or
  529. Any retry, new request or model output later in the same process
  withdraws the $0.

## 1.0.9

Cost figures are more accurate. A Claude Code agent that pauses and resumes
is no longer charged twice for the same tokens, and Codex spend is shown as
an estimate. Every model now reports a capability tier. The daemon no longer
churns the disk, writes far fewer commits while agents stream, and by default
it now cleans up finished workspaces, old backups and old logs. An
interrupted tool call no longer reads as a denial, and clipboard images paste
into the terminal with Ctrl+V.

### New

- **Every model reports its capability tier.** `list_models`, the daemon
  catalog and the generated clients now give each model a `tier`: `fast`,
  `balanced`, `strong` or `frontier`, or null when it can't be ranked. The
  tier is set by `[models.tiers]` in `config.toml`, then by the catalog
  entry, and otherwise by the price of the provider's nearest tiered model.
  The legacy name `strongest` is read as `strong`, and an unknown tier is a
  config error. The model guidance the agent tool returns no longer names
  specific models, so a new model release needs no prompt changes.
- **Storage maintenance has a single configurable policy and visible decisions.**
  `[storage]` defaults to fourteen-day filesystem retention, with per-kind
  overrides, a one-hour grace for safely saved final delegated workspaces,
  and the latest three migration backups protected. `aether storage` and
  `aether storage gc --dry-run` show usage and reasons; the daemon sweeps at
  startup and periodically. Dirty, live, resumable and journal-referenced
  workspaces are protected. Logs gain age rotation and pause optional writes
  below the configured disk floor. New engine sessions have durable ownership
  records. A Claude Code or Codex session log that Aether started is removed
  once its agent has completed or been cancelled and the retention window
  has passed. Your own sessions, sessions from before the update, unknown or
  shared paths, and sessions of failed agents, which can still resume, are
  kept.

### Fixed

- **An interrupted tool call no longer reads as a denial.** When the daemon
  stopped or restarted, an agent was interrupted or cancelled, or a stage
  ended, a Claude Code or Codex tool call could look as if the operator had
  denied it. The agent was never told otherwise. Transcripts now show it as
  interrupted, with the cause. On resume, the agent is told the call was
  interrupted rather than denied and may be retried. Genuine approval
  denials stay denied.
- **Clipboard images paste into the terminal UI with Ctrl+V.** Ctrl+V prefers
  offered plain text, otherwise attaches a supported image; Alt+V and `/image`
  force an image. Text keeps the usual long-text placeholders and image-path
  detection. A truly empty terminal paste also tries the clipboard image;
  whitespace-only pastes and plain-mode input stay text. Reads happen in the
  background; an empty clipboard, missing helper or SSH session gets a one-line
  explanation without changing the draft. Existing custom key bindings are
  preserved.
- **Codex usage now carries a dollar estimate that says it is one.** A Codex
  (ChatGPT subscription) turn used to be booked as billed dollars at the
  OpenAI list price, so a run with any unreported part, such as an interrupted
  one, left a total with no complete cost and no estimate; tools that enforce
  dollar budgets, like Archon, then stopped the work. Codex turns are now
  estimated from the API model behind the slug, the way a subscription model
  without a price already was, and show as `≈ $X API-equivalent` next to a
  cost of `not reported`. Dollar caps on Codex agents are still refused. Older
  records keep the figures they were stored with.
- **A Claude Code agent that pauses and resumes no longer costs more than its
  receipt.** Claude Code reports a turn's tokens for that turn alone, but its
  dollars and per-model token counts for the whole session. When the turn's
  tokens fell short of what had streamed, Aether priced the difference again
  although the session's counts already covered it, and the extra carried
  over every resume. Aether now prices only streamed tokens those counts do
  not cover, and the note on an interrupted turn says whether the missing
  part was priced. An all-zero crash receipt keeps the last baseline;
  lower nonzero receipts leave a cost gap and become the next turn's
  baseline. Such a turn still counts its tokens at list price as a lower
  bound beside that gap.
- **The daemon no longer churns the disk while agents work.** Reading a long
  agent history made SQLite sort it in throwaway files under `/var/tmp`, tens
  of MB per read. With several agents running, that held host IO pressure
  high enough to stall other programs' syncs. Those sorts now stay in memory,
  and what the store keeps, and when it syncs, is unchanged.
- **Agent lists and a supervisor's history no longer sort everything they
  read.** Listing agents or tasks sorted every stored record on each call:
  the terminal's status poll every 2 seconds, each tree refresh, and
  orchestrators listing agents all paid it. Reading an agent's events together
  with its children's sorted the events' contents. Those sorts held a copy of
  everything they read, in memory or on disk. Full listings, live agents, and
  one run's agents and tasks now read in creation order from an index, and a
  supervisor's history sorts only event numbers. In a test store, listing
  10,000 agents peaked at 2.1 MB instead of 40.8 MB, and reading a supervisor's
  85,715 events with its children's took 0.2 s and 4.1 MB instead of 1.1 s and
  412 MB.
- **One run's agent tree no longer reads every task in the store.** Listing a
  run's tasks walked the whole tasks table. In a test store of 20,000 tasks
  that took 22 ms per tree; it now reads only that run's tasks, in 0.06 ms.
- **Native engine turns write far fewer commits.** Claude Code and Codex
  report token usage and context size several times per message, and each
  report was its own commit. The daemon now keeps the latest figures
  in memory for live subscribers and budgets, and writes them with the next
  record the turn makes anyway, or after at most 2 seconds. Final usage is
  written exactly as before; a daemon crash can lose the last 2 seconds of
  streamed usage, and nothing is counted twice. Agents covered by their own
  or an ancestor's token or cost budget still persist each usage reading, so
  budget enforcement and warnings keep their existing timing.
- **Stopping a background job no longer gives up when one of its processes
  is exiting.** On Linux before 7.2, a process that is exiting briefly hides
  its environment, and the search for a job's escaped processes stopped there
  with an error. Escaped processes later in the search stayed alive, and a
  restarted daemon kept retrying the cleanup instead of finishing it. A
  process exiting mid-search is now skipped like one that has gone.
- **An SSH remote no longer mistakes a finished send for one in flight.** If
  the client started another program just as a send ended, the send's outbox
  entry stayed locked until that program had started. Resolving the outbox on
  connect could skip the entry, and `/outbox` could refuse it as being sent
  by another process. Each entry is now unlocked as soon as its send ends.

### Before updating

- **Codex spend is an estimate, not billed dollars.** A Codex turn now
  records `cost_usd` of 0 and the list-price figure as `estimated_cost_usd`.
  Limits that read only billed dollars, a parent's `cost_budget` over Codex
  children and `[scheduler] run_budget_usd`, no longer count Codex turns; a
  `cost_budget` warns once that its cost is a lower bound, `run_budget_usd`
  stays silent. Use token budgets for Codex work. An
  Archon with `count_estimated_cost` off sees $0 for Codex.
- **Storage cleanup is on by default.** Without a `[storage]` section, the
  daemon now cleans up at startup and every hour. A delegated workspace that
  is clean, whose agents are finished and whose commits are saved on another
  ref is removed one hour after it qualifies. Migration backups beyond the
  newest three and older than fourteen days are removed, and logs are pruned
  after fourteen days. Workspaces with live or resumable agents, dirty files
  or unsaved commits are always kept. Claude Code and Codex session logs
  that Aether starts after the update are removed fourteen days after their
  agent completed or was cancelled. Your own sessions, and sessions from
  before the update, are kept. To see what would go, run
  `aether storage gc --dry-run` after updating. To keep a kind, set its
  `*_days` to 0 (see
  [Storage](https://github.com/mengsig/aether/blob/main/docs/configuration.md#storage)).
- **Store schema 24.** Schema 23 adds indexes that list agents and tasks in
  creation order, both across the store and within one run. Its per-run
  agents index replaces the old run index. Schema 24 adds a table that
  records which agent owns each new engine session. The migration is one
  way. Aether saves the old database first (see
  [migration backups](https://github.com/mengsig/aether/blob/main/docs/migration-backups.md)),
  and a binary that predates schema 24 refuses to open a migrated database.
  To go back, stop the daemon and restore that backup with the older
  binary. Changes made since the update are lost.

## 1.0.8

Saying whether a memory helped or hurt a task now changes how it ranks in
recall, and you can see which memories each model call was given. The
terminal no longer shows older state after it reconnects to the daemon.

### New

- **You can record whether a memory helped or hurt a task.**
  `aether memory feedback record` keeps a verdict, where the evidence came
  from and a reason, and only for a memory the task's agents were given.
  Feedback can be retracted and listed, keyed retries never record it twice,
  and every change leaves an event. Agents and paired devices cannot use it;
  clients detect support with `memory_feedback`. Once a memory has helped or
  hurt verdicts from two tasks, they move its rank in recall: its score is
  scaled by 0.75 to 1.25, counting each task's latest operator or review
  verdict over the latest 20 tasks. Pinned memories are untouched, and
  feedback never hides a memory or changes how many are recalled.
  `aether memory feedback list` shows the current factor.
- **You can see which memories each model call was given.** The
  context record of every call now lists the memories it rendered, in the
  order the prompt shows them, for Claude Code and Codex turns too. The prompt
  itself is unchanged. Ask for a task or a single call with
  `aether memory context --task <id>` or `--invocation <id>`; clients can
  detect support with `memory_context`. This is the first step toward judging
  memories by how the work they informed turned out.

### Fixed

- **The terminal no longer goes back in time after a reconnect.** When the
  TUI or `--plain` reconnected to the same daemon, a late answer to a request
  sent before the outage could overwrite newer state: an agent that had
  failed showed as waiting again, or daemon-wide usage dropped to 0. Answers
  from the replaced connection are now dropped when the new connection reads
  the same thing again. Results of what you did still arrive, each settling
  only its own request, and after a switch to another daemon and back
  nothing from before the switch is applied.

### Before updating

- **Store schema 22.** Adds the table that keeps memory feedback. The
  migration is one way: Aether saves the old database first (see
  [migration backups](https://github.com/mengsig/aether/blob/main/docs/migration-backups.md)), and a binary that predates
  schema 22 refuses to open a migrated database. To go back, stop the daemon
  and restore that backup with the older binary; changes made since are lost.

## 1.0.7

Lessons can wait for your approval before agents recall them. A Claude Code
or Codex answer cut off partway now looks the same live and after a reload,
however it was stopped. Costs Aether works out itself now match Anthropic's
bill for cached prompts.

### New

- **Memories can wait for review before agents recall them.** Propose an
  operator lesson with `aether memory add --proposed`, then accept it when
  the evidence holds or reject it with a reason. Proposed replacements leave
  the old lesson in use until acceptance, which refuses text already admitted
  in the same scope. Restoring a rejected proposal reopens review without
  putting it into recall, and retrying acceptance or rejection does not write
  duplicate events. Clients can detect support with `memory_proposals`;
  `memory list --proposed` shows the review queue.

### Fixed

- **What a Claude Code or Codex turn streamed before it failed stays on the
  record.** The terminal showed the partial answer and reasoning live, but a
  reload showed nothing: the failure was stored under a new id with no
  content. The failure record now keeps the uncommitted reasoning and text
  under the id they streamed under, so both views show them once. Nothing is
  billed for it, and it is never sent back to the model.
- **The same holds when such a turn is cancelled or interrupted.** What had
  streamed is kept as a cancelled failure under the id it streamed under, so
  a reload matches the live view. It costs nothing, and a resumed turn does
  not see it as something the agent said.
- **It also holds when the turn's own budget check, the engine adapter, or
  an earlier decision ends it.** A turn that crossed its budget mid-answer,
  an engine its adapter stopped (for example Codex reaching for its own
  delegation tool), and text an engine kept streaming after the agent had
  already chosen to wait or finish now keep what streamed the same way. An
  adapter's stop still shows its reason and reads as an interruption, not a
  cancel or a provider error. Text sent after a wait or a finish is shown
  after it and never changes the wait or the task's result.
- **An API reply cut short by a budget or deadline no longer shows twice.**
  The stop drew the half-written reply, then the copy kept for the next turn
  drew it again. Words still arriving when it stopped are shown once, after
  it. A Claude Code or Codex message that completes the cut reply is still
  shown.
- **1-hour prompt-cache writes are priced at their own rate.** Claude Code
  writes 1-hour cache entries, which Anthropic bills at twice the input
  price, but Aether priced every cache write at the 5-minute rate (1.25x).
  Costs and API-equivalent estimates that Aether works out itself were too
  low: across one Haiku benchmark, pricing the tokens that way came to 16%
  less than Claude Code reported.
  Usage now carries `cache_write_1h_tokens`, the 1-hour part of
  `cache_write_tokens`, and model prices carry `cache_write_1h_per_mtok`.
  Claude Code's own reported cost was already right and is unchanged. Older
  records, and engines that do not report the split, are priced as before.
- **Claude Sonnet 5.5 cache reads cost half what Aether charged.** Anthropic
  bills them at $0.10 per million tokens (0.05x input), as for Opus 5.5, but
  Aether used $0.20. A turn reading 200,000 cached tokens is now priced at
  $0.02 for those reads instead of $0.04.

### Before updating

- **Store schema 21.** Adds the column that keeps proposed memories out of
  recall. The migration is one way: Aether saves the old database first (see
  [migration backups](https://github.com/mengsig/aether/blob/main/docs/migration-backups.md)), and a binary that predates
  schema 21 refuses to open a migrated database. To go back, stop the daemon
  and restore that backup with the older binary; changes made since are lost.

## 1.0.6

Operators can teach a role, list what they taught, and give one repository
a single memory however its agents name it. Incomplete costs now say why,
and several totals that wrongly read complete are now marked as floors.

### New

- **Operators can file memories by role.** The `role` scope reaches agents
  with that exact role across repositories. The `repository_role` scope
  reaches one role family in a repository, including dotted subroles such
  as `reviewer.security` and Archon roles such as
  `archon-stage:default/review`.
  Both repository scopes accept `repository` to target an existing agent's
  explicit repository name, or `root` for the workspace-derived id. Daemons
  advertise `operator_memory_roles` so clients can check support for the new
  scopes and the `repository` field.
- **Memories can be listed by who recorded them.** The `memories` query
  takes `recorded_by: "operator"` to list only what an operator of this
  daemon filed, locally or remotely, leaving out what agents remembered,
  repository notes and memories read out of an import.
  `aether memory list --recorded-by operator` does the same. Daemons
  advertise `memory_recorded_by`; an older daemon would ignore the field and
  list everything, so clients check for it first and the CLI refuses to ask
  one.
- **A client can name the checkout an agent's memory belongs to.**
  `create_agent` takes `repository_root`, an absolute path the daemon derives
  the repository id from, exactly as for an agent working there, so agents in
  worktrees share memory with sessions in the checkout itself. It cannot be
  combined with `scope.repository`, and children inherit the result.
  `aether run --repository-root` does the same. Daemons advertise
  `repository_root`; an older daemon would ignore the field, so clients check
  for it first and the Rust client refuses to send it to one.
- **An old repository name can be aliased to the id its checkout derives.**
  Memories filed under a bare name such as `archon` (what Archon up to 1.2.1
  sends) can now join the id direct sessions and `repository_root` use, such
  as `github.com/mengsig/archon`. `aether memory alias archon --root PATH`
  (or `--repository ID`) moves every memory filed under the old name, and
  agents still naming it read and write the new scope from then on;
  `--dry-run` reports what would move first, and `aether memory aliases`
  lists them. The move is one transaction and cannot be undone. Daemons
  advertise `repository_aliases`, and paired devices cannot register one.

### Fixed

- **Incomplete costs now say why.** A usage total that is a lower bound
  (`cost_complete: false`) now carries `cost_gap`: `unpriced` (tokens with
  no known price), `unreported` (the engine did not report all its usage),
  `interrupted` (work stopped after the prompt was sent, before its closing
  accounting) or `mixed`. Records stored earlier read as `unknown`. Complete
  totals omit the field, and older clients ignore it. Cancelling a submitted
  engine turn now leaves its cost a lower bound even when the engine sends a
  final receipt. Harness stops of in-flight requests also stay interrupted;
  a receipt received before the stop stays complete if no new request
  followed it. Terminal parks still allow final accounting before their
  deadline. An API stream that fails midway keeps what it saw as a
  floor instead of reading complete. Failures before launch still add no
  spend. Cost text names the reason, e.g. "≥ $0.42 (interrupted run, cost
  unknown)".
- **A parent's terminal history is no longer crowded out by its children's
  tool activity.** Opening an agent fetched its newest 5,000 events together
  with its children's, though a child's tool calls draw nothing in the parent.
  A parent with 300 turns whose child then made 2,600 tool calls opened on
  none of its turns and had to page up to reach them. History pages now take
  only the child events the parent's transcript shows, and the same parent
  opens on all 300. An older daemon ignores the narrower request and pages as
  before.
- **A failed answer's reasoning survives a reload.** When an API response
  failed partway, the terminal showed its partial reasoning live but lost it
  after a reload, and lost it in both views when the answer had begun too.
  The stored reasoning now shows beside the partial answer in both.

## 1.0.5

Claude Code agents can opt into a leaner start that skips the operator's
skill listing and extra MCP servers, and engine costs now include requests
that a closing receipt left out.

### New

- **Lean host context for Claude Code agents.** An agent created with
  `host_context: "lean"` starts Claude Code without the operator's skill
  listing or MCP servers other than Aether's own. CLAUDE.md, hooks, settings,
  plugins and built-in tools stay. Delegated children inherit it unless
  `delegate` sets `host_context`. It is off by default; measured with the
  operator's setup on Haiku, the first prompt was 38% smaller.

### Fixed

- **Engine costs include requests missing from the closing receipt.** Streamed
  tokens omitted when Claude Code stops after a wait are now priced beside the
  reported cost. When no billed rate is available, the cost is marked incomplete
  and an API-equivalent estimate is shown where available.

## 1.0.4

Keep live replies visible while children work and when navigating approvals.
Recalled memories show their origin and precedence, changed requirements
are kept, and detailed fleet status avoids repeated ownership scans.

### Fixed

- **Detailed fleet status avoids repeated ownership scans.** The
  detailed status matched every child to its task by scanning all tasks, and
  every task to its owner by scanning all children. Ownership is now looked
  up once per turn and the rendered text is unchanged. In an isolated
  benchmark of pure context preparation, without database, engine or model
  time, the observed median for 1,000 children with 1,000 tasks was 0.48 ms
  instead of 1.20 ms. For fleets of ten children or fewer, observed median
  increases were at most 0.7 µs; this is not a worst-case bound.
- **Approval navigation returns to the requester's latest output.** Opening
  an approval's requester from another agent, or denying an approval, now
  restores its live transcript when an older history window was displayed.
  New replies stay visible, and a pending older page cannot switch it back.
- **A changed requirement is no longer mistaken for a duplicate memory.**
  Admission treated notes that shared most of their words as one note, and
  skipped negations, short words, case and punctuation, so "do not run cargo
  fmt" matched "run cargo fmt", and "under 40 lines" matched "under 60 lines".
  The new note was rejected as redundant, or silently replaced the old one.
  Only a note with the same text, apart from surrounding whitespace, is now a
  duplicate; any other note is admitted beside the original, which stays
  current, and naming the original in `supersedes` still replaces it. A note
  that differs only in case or punctuation is now kept as a second memory.
- **Recalled memory shows its origin and date.** Ordinary memory lines name
  the recorder category and creation date, and the prompt says current
  instructions take precedence over recalled context. Imported and unknown
  origins stay distinct; repository notes keep their untrusted file labels.
- **An agent's replies stay in the terminal UI while its children are busy.**
  Every event of a child counted toward its parent's 5,000-event window, so a
  busy child trimmed the parent's own replies out of the transcript and left
  only "earlier history trimmed". A child's events now count only when they add
  a cell to the parent's transcript, such as its spawn or its result.
- **Sending a message returns to the latest output.** In an older history
  window, new replies, including the answer to the message just sent, were
  held off screen until Ctrl+End. Sending a message to the viewed agent now
  leaves the older window and follows the conversation, as Ctrl+End does.

## 1.0.3

Images on a message: attach screenshots and other images in the terminal UI
or with `aether send --image`. Also a fix for retried image sends and a
steadier browser test.

### New

- Attach screenshots and other images to a message. In the terminal UI,
  paste or drop an image file's path, type `/image PATH`, or press Alt+V for
  the image on the clipboard; each shows as a chip above the draft until the
  message is sent. From a script, `aether send --image FILE` (repeatable).
- Claude Code and Codex agents receive the image itself, as do API models
  that take images. The message text always names the stored file, so an
  agent on a model without vision can still open it.
- PNG, JPEG, GIF and WebP; up to 10 images of 3.75 MiB each and 10 MiB per
  message, checked by the daemon with a clear error.
- Protocol 19: `send_message` takes `attachments`. A text-only message is
  unchanged on the wire. The daemon serves 17, 18 and 19; older clients,
  the phone web app among them, read each image as a line of text.
- The phone web app does not attach images yet.
- Messages that wait in an agent's inbox together are handed over one
  message's worth of images at a time (10 images, 10 MiB), so several
  screenshots sent in a row cannot outgrow one engine input line. The rest
  follow as soon as the engine takes input, or open the next turn.
- An API model's request carries the newest 20 images and 15 MiB of them,
  counted across the whole history; older images become a line naming the
  stored file. A long conversation with many screenshots therefore stays
  inside the provider's request size.
- The generated Python and TypeScript types of an `image_ref` content block
  carry its `id`, `media_type`, `size_bytes` and `name`.

### Fixed

- **A retried image send is answered from its receipt first.** A send whose
  idempotency key was already delivered, to one agent or a subtree, and a
  `resolve_submission` for it are answered before any image is decoded or
  stored. A retry no longer needs the attachment directory, a resolution never
  writes to it, and a send the daemon refuses leaves no image file behind.
- **The phone web app's layout test no longer times out on CI.** The mock
  daemon's shutdown waited on a connection the browser had opened and never
  used. It now closes every connection.

### Before updating

- **Store schema 19.** No table changes: the step marks a store whose records
  may hold image references, which an older binary cannot read. The migration
  is one way: Aether saves the old database first (see
  [migration backups](https://github.com/mengsig/aether/blob/main/docs/migration-backups.md)), and a binary that predates
  schema 19 refuses to open a migrated database. To go back, stop the daemon
  and restore that backup with the older binary; changes made since are lost.

## 1.0.2

A fix for sign-in on machines where `~/.config/aether` was created writable by
its group, as it is under the `umask 002` that Ubuntu gives a user.

### Fixed

- **Signing in works when the credentials directory is unsafe.** Aether refuses
  to read stored credentials from a directory that its group or anyone else can
  write to. That refusal used to mark every provider as not connected, so the
  TUI kept asking for `/login` although `claude auth status` said you were
  signed in. Providers that sign in through their own CLI (Claude Code, Codex)
  or need no credentials (Ollama) now work regardless; a stored or environment
  key still comes first when one can be read.
- **Aether creates its directories private.** The config directory and the ones
  beneath it are made with mode `0700` whatever the umask. An existing unsafe
  directory is still refused for stored credentials, and the error now names
  the `chmod 700` that repairs it.
- **The reason a provider is not connected is shown.** `aether auth`, the login
  view and the TUI's header report what the daemon found, and a CLI sign-in
  check reads as the program and its outcome. `aether doctor` warns about an
  unsafe credentials directory.

## 1.0.1

Remote control: drive Aether from a phone, and from another machine over SSH.
See [Remote control](https://github.com/mengsig/aether/blob/v1.0.1/docs/remote.md) and [phone setup](https://github.com/mengsig/aether/blob/v1.0.1/docs/remote-setup.md).
Also a fix for failed tool calls in view modes that hide tools.

### New

- **Phone web app.** The daemon serves an installable web app from a loopback
  listener that is off until `aether remote enable`. `tailscale serve` (or your
  own HTTPS proxy) puts it on your tailnet; the app is compiled into the binary.
- **Device pairing and roles.** Each phone is a device with its own key,
  enrolled by a one-time code you confirm at the host. A device is an
  `operator` or an `observer`; `aether remote pair`, `devices`, `rename` and
  `revoke` manage them, and events record which device acted.
- **Push notifications.** Opt-in Web Push tells you that an agent needs you,
  without the agent's words unless `push_previews` is set.
- **Host services.** Path completion, workspace listing and validation, and a
  git summary for the phone's pickers.
- **Guided `aether remote setup`.** Checks Tailscale, enables the listener,
  publishes it and pairs a phone; safe to re-run. `--yes` never waits and
  leaves pairing for `aether remote pair`; `--json` reports without changing
  anything; `--proxy-url` and `--funnel` are the alternatives to a private tailnet.
- **SSH named remotes.** `aether remote add NAME --ssh TARGET`, then
  `aether --remote NAME <command>` runs against that machine's daemon; no
  listener, token or pairing is involved. `aether --local` forces this host.
- **Protocol 18.** The daemon serves 17 and 18; version 17 clients are
  translated. Adds the carrier's challenge frame, `Hello.device` and
  `Welcome.device`, the `forbidden` and `unimplemented` error codes, device
  provenance, and idempotency keys on eighteen commands. See the
  [protocol](https://github.com/mengsig/aether/blob/v1.0.1/docs/protocol.md).
- **Lost acknowledgements are resolved, not guessed.** `resolve_submission`
  tells a client whether a keyed command whose reply was lost ran
  (`executed`, with its original receipt), provably did not (`absent_safe`,
  so it is sent again under the same key) or cannot be accounted for
  (`unknown`). An SSH remote no longer refuses to connect while a send is
  unresolved: it resolves each on connecting, and `aether --remote NAME
  outbox` and the TUI's `/outbox` let you mark delivered, send again or
  discard what the host cannot confirm. See
  [resolving a lost acknowledgement](https://github.com/mengsig/aether/blob/v1.0.1/docs/remote.md#resolving-a-lost-acknowledgement).
- **Configuration.** A `[remote]` section in `config.toml` with `address`,
  `allow_remote`, `max_connections`, `idle_timeout_secs`, `push_previews`,
  `push_subject` and `push_hosts`; defaults are loopback only and no previews.
  See [configuration](https://github.com/mengsig/aether/blob/v1.0.1/docs/configuration.md#remote-control).
- `aether doctor` also checks remote access.

### Fixed

- **A failed tool call no longer floods a view that hides tools.** In a view
  mode whose `show` omits `tool`, such as the built-in `focus`, a failed call
  printed its whole command and output. It is now one row: the tool's name
  (`Command` for a shell call), `failed` and the first line of the error.
  Failed calls with nothing shown between them share the row of the first.
  Modes that list `tool`, the standard mode and Ctrl+T draw failed calls whole,
  as before. See [view modes](https://github.com/mengsig/aether/blob/v1.0.1/docs/tui.md#view-modes).

### Before updating

- **Store schema 18.** Adds the paired devices and push subscriptions, and
  numbers idempotency receipts for the ledger that resolution reads. The
  migration is one way: Aether saves the old database first (see
  [migration backups](https://github.com/mengsig/aether/blob/v1.0.1/docs/migration-backups.md)), and a binary that predates
  schema 18 refuses to open a migrated database. To go back, stop the daemon
  and restore that backup with the older binary; changes made since are lost.
- **Protocol 17 clients keep working.** The daemon serves protocol 17 and 18,
  so a client built against 1.0.0 still connects.
- **Nothing is exposed until you ask.** The remote listener stays off until
  `aether remote enable` or `aether remote setup`.

## 1.0.0

First public release.

### Terminal UI

- `aether` opens a conversation with one agent beside a board of the whole
  agent tree. Send, steer a running turn, queue a message, interrupt, pause
  and resume from the keyboard.
- Inspect tool calls, results, reasoning, token usage and estimated cost, and
  answer approval prompts where you type.
- Themes (`auto`, `dark`, `light`, `mono` and more), reduced motion, ASCII
  glyphs, and a plain line mode for pipes and screen readers.

### Daemon and durable agents

- A local daemon starts on demand and keeps agents running after the terminal
  closes. Agents, tasks, history and artifacts are stored on disk, and agents
  resume when the daemon starts again.
- `aether run` for one task from a script, and commands to list, message,
  pause, resume, interrupt, cancel, replay and report on agents and runs.
- Python, TypeScript, Rust and MCP clients drive the same daemon protocol.
- `aether doctor` checks an installation; `aether diagnose` writes a redacted
  diagnostic directory.

### Engines and model providers

- Claude Code and Codex run as native engines, with their own tools and
  sign-in, coordinated by Aether.
- Aether's own loop runs hosted APIs (Anthropic, OpenAI, xAI/Grok,
  Google/Gemini, Groq, OpenRouter), local servers (Ollama, LM Studio, vLLM,
  llama.cpp) and any OpenAI-compatible endpoint.

### Delegation and worktrees

- Agents delegate tracked tasks to other agents with an explicit model and
  effort, and wait for results without polling a model.
- A delegated agent can work in its own Git worktree; its parent integrates
  the changes after a check for conflicting edits.

### Schedules and watchers

- Recurring schedules, by interval or cron expression, deliver to an agent or
  start a fresh run. One-shot durable wakes, external triggers and signed
  webhooks wake agents too.
- An opt-in GitHub watcher routes authorized mentions, labels and reviews in
  selected repositories to agents.

### Budgets and limits

- Token and turn limits per agent and per scheduled run, and dollar limits
  where the engine reports a cost that can be enforced; a spend limit per run
  that stops new delegation; limits on concurrent turns.
- Approval rules for tool calls. Approvals are off by default.

### Memory

- Scoped, durable memory of facts, decisions and preferences, with
  `aether memory` to browse, pin, forget and restore it, and import of notes
  committed to a repository.

### MCP

- Configured MCP servers reach every agent through the same approvals as
  built-in tools, and `aether mcp serve` exposes Aether itself over MCP.

### Voice

- Optional local dictation and spoken questions in the terminal UI, off until
  turned on. Voice is outside the stable core of 1.0.

### Install and update

- `install.sh` installs a prebuilt, checksum-verified binary without `sudo`,
  for Linux (x86_64 and aarch64, statically linked) and macOS (Apple silicon
  and Intel).
- `aether update` installs a newer release, `--check` only reports one, and
  `--version` installs exactly the release named.

### Known limitations

Approvals and worktrees are not a security sandbox, native Windows is not
supported, and macOS is tested less often than Linux. The full list is in
[known limitations](https://github.com/mengsig/aether/blob/v1.0.0/docs/known-limitations.md).
