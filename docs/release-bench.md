# Release bench

`make bench-release` compares the last release of Aether with a release
candidate, and both with the plain native CLIs, on a frozen set of short coding
tasks. Given `ARCHON_OLD` and `ARCHON_NEW`, the same run also compares the last
Archon release with its candidate, so one run gates both products
([bench/README.md](../bench/README.md) has the commands). It runs trials in parallel, stops starting them at `BUDGET` (USD 40
API-equivalent), and prints a Markdown report that ends in a PASS, FAIL or
INCONCLUSIVE verdict.

```sh
make build                                                        # the candidate: target/release/aether
make bench-release OLD=path/to/aether-1.1.0 ALLOW_OFF_TARGET=1    # v2 is off target (below)
```

The run needs the `claude` and `codex` CLIs logged in, `git`, and Python 3.11
or newer. Nothing is installed or written outside `target/release-bench/` and
the work root (below).

## Status

The release bench is a release-time regression check, not a calibrated gate.

- **Only before a release.** Run `make bench-release` once per release, on
  the release candidate. Never run it per item, per pull request or in CI;
  batch work into releases instead. CI (`scripts/ci.sh`) runs only the bench's
  unit tests, which call no model.
- **A hard set, v3, exists beside the default.** On v3 plain Aether (`new`)
  passed 45 % on Haiku and on Luna in calibration ([set v3](#set-v3)). Each
  v3 task bundles three hard tasks. The default `SET` stays v2 until v3 is
  adopted.
- **v3 had two grader bugs; v3.1 fixes them.** Grade v3 runs with v3.1
  ([set v3.1](#set-v31)); graded correctly, Haiku passes v3 far above target.
- **The held-out set is opt-in.** Use `SET=held-out` for a diagnostic
  release-time comparison against the native CLIs ([held-out set](#held-out-set)).
- **The default set is off target.** On the default set, v2, native Haiku passes about
  95 % of the tasks and native Luna about 30 %. The goal was about 50 % for
  Haiku. Fair tasks of 5–15 tool calls with deterministic checks do not
  stretch Haiku 5.5 at low effort ([set v1](#set-v1), [set v2](#set-v2)), so
  the Haiku tier can show a loss but hardly a gain. A family of deliberately
  hard tasks that brings Haiku near 50 % is future work.
- **A run takes about four hours.** One repeat of v2 needs at least 112
  minutes at `JOBS=6`, before any wait ([runtime](#aa-check-of-v2)), and the
  default is two repeats, which [the native rule](#the-native-rule) needs.
- **The best verdict is INCONCLUSIVE, by design.** The A/A run of v2, Aether
  1.1.0 against itself, passed the gate on both tiers, and its overall verdict
  was INCONCLUSIVE. An off-target set runs only with `ALLOW_OFF_TARGET=1` and
  can show a FAIL, but never pass a release, so the command exits 1 even when
  the gate passes. Read the report: a FAIL on either tier stops the release,
  and "INCONCLUSIVE (gate passed on an off-target set)" is the good outcome.

## What runs

Every task in the set runs once (by default) on nine arms, three per model tier:

| Arm | Harness | Model, effort |
| --- | --- | --- |
| `haiku/native` | Claude Code (`claude -p`) | Claude Haiku 5.5, low |
| `haiku/old`, `haiku/new` | one Aether agent on the `claude-code` provider, old or candidate binary | Claude Haiku 5.5, low |
| `luna/native` | Codex (`codex exec`) | GPT-6 Luna, low |
| `luna/old`, `luna/new` | one Aether agent on the `codex` provider, old or candidate binary | GPT-6 Luna, low |
| `sol/native` | Codex (`codex exec`) | GPT-6.2 Sol, medium |
| `sol/old`, `sol/new` | one Aether agent on the `codex` provider, old or candidate binary | GPT-6.2 Sol, medium |

The native arms do not depend on Aether. They are the drift reference: when the
native pass rate moves between two runs, the provider or CLI changed, not
Aether. Pass a tier (`ARMS=haiku`, `ARMS=luna`, `ARMS=sol`), several tiers
(`ARMS=haiku,sol`, the pairing that replaces Luna with Sol) or explicit keys
such as `ARMS=haiku/old,haiku/new` to run fewer arms. Sol is the only tier at
medium effort: its native CLI, its Aether lead and every agent of its Archon
arms run `gpt-6.2-sol` at medium. A history run puts more releases
side by side: each `--release v1.0.0=<aether 1.0.0>` (through `EXTRA`) adds a
binary that arms such as `haiku/v1.0.0` run exactly as they run `old`
([history](release-bench/history.md)).

To compare the candidate's direct provider adapter with its CLI-backed engine,
select both arms, for example `ARMS=luna/new,luna/direct-api`. The opt-in
`direct-api` arm uses the candidate Aether binary on the same tier and effort.
`haiku/direct-api` calls Anthropic Messages with `ANTHROPIC_API_KEY`.
`luna/direct-api` and `sol/direct-api` call OpenAI Responses with
`OPENAI_API_KEY`. Provider API calls incur API charges. The arm uses the same
task blocks, grader, timeout and runaway allowance as the other arms. The
report pairs it with `new` by task and repeat for pass rate, check fraction
and cost. The release gates still compare the existing arms.

Each direct API row in `results.jsonl` includes `tokens` and `cost_usd`
along with `input_tokens`, `output_tokens`, `cache_read_tokens`,
`cache_write_tokens` and `reasoning_tokens`. Input includes cache reads
and writes. Reasoning is part of output. The trial's `result.json` records
the usage receipt and its coverage. When no usage is captured, token
fields are null. Interrupted trials retain committed counters and leave
`cost_usd` null when spend is incomplete. Costs are in API-equivalent USD.

Each trial gets a fresh git workspace with the task's files. The workspace
sits under the work root, outside the repository, so no solver can read the
generators and their reference solutions. Each trial also gets its own XDG
cache and state, and, for Aether arms, its own daemon, config, data directory
and socket. Its TMPDIR is a fresh, short directory under `/var/tmp`
(`RELEASE_BENCH_TMP_ROOT`), removed when the trial ends. A short TMPDIR matters
because harnesses bind Unix sockets under it, and socket paths must fit in 108
bytes. Trials therefore run side by side. `JOBS` defaults to the host's cores
minus two, at most one per 1.2 GB of memory, from 2 to 10 (10 on a 12-core,
15 GB host). A trial starts only while the 1-minute load is at most
`LOAD_MAX` (1.25 per core by default, 15 on 12 cores) and at least 2 GB of
memory is free. Each trial records the load it started under, and the report
gives it per arm. A trial that waited for budget headroom checks
the host again before it starts, since the load may have risen meanwhile.

Every (task, repeat) is one block: its arms run back to back, in a shuffled
order. Within each model tier, `old` runs before `new` in exactly half of the
blocks, alternating, and `archon-old` before `archon-new` the same way, so
neither binary systematically gets the warmer cache or the quieter minute.

To run a subset of the blocks, lower `REPEATS` (`--repeats`): every task is
kept, with fewer repeats each. The schedule is seeded (`--seed`, 0 by
default), so a run of `REPEATS=5` on v3's 20 tasks always picks the same 100
blocks, the first 100 of the full `REPEATS=11` run, in the same order and
with the same interleaving. `--limit N` instead keeps only the first N tasks.

`EXTRA=--dry-run` prints the arms (model, effort, binary, harness budget,
runaway spend guard and hang guard) and the
number of blocks and trials the run would schedule, then exits. It pins no
binary, makes no run directory and runs no trial.

Caps per trial:

- `--trial-memory` defaults to 10 GiB for each solver and grader service.
  `--run-memory` defaults to host RAM minus 3 GiB and caps the combined usage
  of those services in a dedicated slice. The runner and desktop session
  stay outside the slice. Both flags accept page-aligned byte counts or
  binary suffixes `K`, `M` and `G`, for example
  `EXTRA='--trial-memory=10G --run-memory=12G'` with either Make target.
  The config and report record both limits in bytes. A resume requires the
  same limits. Start a new run ID for older runs without a shared ceiling.
- Linux cgroup v2 and a user systemd manager with the memory controller are
  required. The runner verifies the slice before starting trials. Each
  service verifies its cgroup and runs with swap disabled. A memory kill
  stops the affected service and is recorded as a memory-limit failure for
  its arm. Aether's engine scopes are disabled inside trials so engines stay
  in the service. Services stop after each phase, and the slice stops when
  the pool finishes or is interrupted. Launches from a seccomp or
  no-new-privileges sandbox, or across different namespaces, are refused
  because the user service cannot preserve those restrictions.

- No budget inside the harness under test. The bench measures accuracy, not
  accuracy within a budget, so no arm hands its harness a spend, token, turn
  or time limit: Aether gets no `cost_budget` or `token_budget`, Archon no
  item budget (`--budget-usd`) and no `[limits]` setting, and the native CLIs
  no `--max-budget-usd` (which would also show the model a spend note absent
  from Aether). Defaults the harnesses ship with stay as they are. Two guards
  stop a trial from outside the harness, the same for every arm of a tier,
  native, Aether and Archon alike; a stop by either fails the trial and is
  counted per arm in the report's "Guard trips" table.
- The hang guard: a trial still running after 4 hours (14400 s) is stopped
  and recorded as a `hang guard` harness failure. A set's own
  `trial_timeout_seconds` (v3's manifest records 900 s) only raises it.
  `--timeout` overrides both.
- The runaway spend guard: the tier's allowance, USD 0.50 on Haiku, USD 0.15
  on Luna and USD 3.00 on Sol (Luna's scaled by the two models' price
  ratio), times one runaway factor, `--runaway-factor`, 10 by default: USD
  5.00, 1.50 and 30.00 per trial. It sits far above what a working trial
  spends, so it only stops a runaway, recorded as a `runaway spend guard`
  harness failure. The
  guard reads the trial's usage as it is written (Claude Code's stream,
  Codex's session logs, Aether's event store), prices it on the run's pinned
  table each second, and stops every process of the trial at the allowance.
  Codex writes each subagent's usage to a session log of its own, which names
  the root's session in its first line, so the guard follows those logs too,
  and the trial's final cost adds them to the root's. A native Codex trial
  whose root session log cannot be found stays unpriced.
  When a trial ends, any of its processes still alive (a daemon whose stop
  failed, say) is stopped the same way and listed in `leftover_pids`. An
  Archon trial does this before it reads its store, so no agent spends after
  the reading. If one still runs after SIGKILL, the trial is left unpriced
  (`usage_unconfirmed`) and charged its whole reservation.
  A stopped trial counts as a failure of its arm. Unknown spend is not taken
  as zero: when the guard has no usage to read for 30 s (Codex's session log
  cannot be found, say, or the store cannot be read), it stops the trial too.
  That is a harness failure on an Aether or Archon arm, and an infrastructure
  error on a native arm, where only the bench's reading failed.
- A limit on the agents that call a model at once, installed in each arm's
  harness:

  | Arm | Agents at once (solo task, delegation task) | Installed as |
  | --- | --- | --- |
  | Aether `old`, `new` | 1, 5 | `[scheduler] max_concurrent_turns` in the trial daemon's `config.toml`, engine turns included |
  | Archon `archon-old`, `archon-new` | 3, 7 (the orchestrator and the reviewer count; 2, 6 with `ARCHON_REVIEW=none`) | the same key in the operator config Archon seeds its Aether from |
  | Claude Code | 2, 5 | `CLAUDE_CODE_MAX_CONCURRENT_SUBAGENTS` of 1 or 4, beside the root |
  | Codex | 2, 5 | `max_concurrent_threads_per_session` of 1 or 4, under both `agents` and `features.multi_agent_v2` (Codex reads the one its multi-agent version uses) |

  The native CLIs take no subagent limit below 1, so a native trial may run
  two agents even on a solo task. Over the limit, Aether queues the turn, and
  the native CLIs refuse the subagent.
- Before starting a trial, the run reserves the trial's worst case against
  `BUDGET`: the allowance plus two calls at the model's largest possible
  price for each agent the limit above lets it run at once (a full context
  window and a full output). Those two calls are one finished between two
  polls and one in flight at the stop. On the Aether 1.4.3 price table that is,
  for a solo task on Haiku, USD 7.64 for Aether, USD 10.28 for native and USD
  12.92 for a reviewed Archon trial; on Luna, USD 1.70, 1.89 and 2.09. Sol's
  allowance and calls cost twenty times Luna's, so a Sol arm needs a far
  larger `BUDGET`. A free worker waits while its reservation does not fit, so
  `BUDGET` must cover `JOBS` times the largest reservation to run `JOBS`
  trials at once: a Haiku run on 10 workers needs about `BUDGET=130`. A run
  whose `BUDGET` cannot hold one reservation refuses to start and names the
  budget it needs; one short of `JOBS` reservations warns.
- A trial whose usage cannot be priced is charged its whole reservation. The
  exception is an Aether turn that recorded no tokens, because it failed or
  ended before any model call (a sandbox that did not start, say). Such a turn
  spent nothing and is priced at zero. The trial's cost then comes from every
  agent's cumulative usage in its event store, and `price_note` in its
  `result.json` says so.

An interrupted run resumes when started again with the same `--run-id`. The
run journals every trial start before the trial begins (`attempts.jsonl`). A
resumed run moves the directory of a trial that never recorded a result aside
as `<name>.abandoned-N`, and charges that attempt its whole reservation.
A start torn by a crash, an unterminated last journal line, never reached
its trial: the resumed run cuts it before journalling new starts.

After an infrastructure outage, back up `results.jsonl` once the run has
stopped and remove only the lines with a nonempty `infra_error`. Leave
`attempts.jsonl` intact and resume with the same run ID. The runner reruns
those cells, moves their previous trial directories aside, and charges the
previous attempts their reservations. Increase the budget if needed.

After the solver stops, hidden checks (a `unittest` module the solver never
sees) run against the workspace in a separate, isolated Python process. A trial
**passes** when every hidden check passes. The fraction of checks passed is
reported too.

## The native rule

Aether runs the native CLIs and only adds to them, so it must not be less
accurate than they are. `new` is paired with `native` by task, like the gate.
Per model tier:

- **PASS** only if the one-sided 95 % lower bound of the pass difference
  `new - native` is above -10 points, all planned trials are paired, and
  there are at least 200 pairs.
- **INCONCLUSIVE** while planned trials are missing or excluded.
- **FAIL** when a complete comparison misses the bound or the sample floor.

A FAIL fails the Aether release even when the gate against `old` passes, and
so does a gated tier that ran no `native` arm.

**Why 200 trials.** With two equal arms the difference has standard error
`sqrt(q / n)`, where `q` is the share of (task, repeat) pairs the arms
disagree on and `n` the pairs. On set v3, native against shipped Aether
disagreed on 28 of 79 pairs (`q` = 0.35). At that `q`:

| Paired trials per arm | Chance an equal Aether passes | Largest observed loss that still passes |
|---:|---:|---:|
| 40 | about 28 % | none: it needs a gain of 5.5 points (and is under the floor) |
| 100 | about 50 % | 0.2 points (under the floor) |
| 200 | about 77 % | 3.1 points |
| 220 | about 80 % | 3.4 points |

Planning 220 per arm gives more statistical power than the minimum:
`REPEATS=2` on v2 (110 tasks), `REPEATS=11` on v3 (20 tasks). The
run prints a warning before it starts when its matrix cannot pass. A tier
whose disagreement is lower than 0.35 passes more easily; a noisier one needs
more repeats.

## Reading the report

`target/release-bench/runs/<run-id>/report.md` (also printed) holds:

- **Arms:** pass rate, mean check fraction, mean API-equivalent cost and time
  per arm.
- **Gate, per model tier:** the candidate (`new`) against the last release
  (`old`), on the same tasks and repeats.
  - The pass-rate difference with a one-sided 95 % bound, from a paired
    bootstrap over tasks. Only the (task, repeat) cells that both arms counted
    are compared, so an outage on one arm never leaves the other averaging
    repeats it lacks. Each task's matched repeats are averaged first, so the
    task is the unit of resampling. Cost is paired the same way.
  - An exact McNemar test on the discordant pass/fail pairs.
  - The cost ratio new/old, with its bound.
- **Per model:** pass rate, mean cost and mean wall time of every harness
  side by side (native, old, new, archon-old, archon-new).
- **Aether against native**, per tier with both arms: the line
  `Aether >= native within noise: PASS`, `FAIL` or `INCONCLUSIVE`, with the point difference
  `new - native`, its one-sided 95 % lower bound and the paired trial count.
  A FAIL fails the Aether release on its own; see
  [the native rule](#the-native-rule).
- **Archon release gate** (with Archon arms): `archon-new` against
  `archon-old`, the same gate as Aether's, and the **parity** line per tier:
  `PARITY MET` when `archon-new` passes at least as often as `new` on the
  (task, repeat) cells both counted, else `PARITY MISSED` with the tasks `new`
  passed more often. A gate FAIL or a parity miss fails the Archon release.
  Archon may cost more and take longer than plain Aether.
- **Drift:** `old` against `native`, for reference only.
- **Guard trips:** per arm, the trials the runaway spend guard and the hang
  guard stopped, under a line naming the run's guard values.
- **Failure digest:** per arm, how many trials did not pass and why, by
  category only: excluded outage, runaway spend guard, hang guard, review rounds
  exhausted, harness error, failed run, ungradable result, and wrong results
  by share of checks passed, plus a count of counted trials whose teardown
  failed after grading. It is also written to `failure-digest.md` without
  task names or the set's path, so it can go to whoever fixes the harness.
- **Failure details:** `failure-details.md` lists, per trial that did not
  pass (infrastructure failures included and marked), the failing hidden
  check names, the workflow error and the last status message, all read from
  the trial's redacted evidence bundle, and points at it. Unlike the digest
  it names tasks and checks, so keep it with the run.
- **Load and wall time:** the 1-minute load each arm's trials started under,
  and the run's speed-up: summed trial seconds over wall seconds.
- **Per family** and **per task:** pass rates by family, then every task's
  pass rate, cost and time on every arm.

### Evidence bundle

Every trial, on every arm, keeps `trials/<name>/evidence/`, so a failure can
be diagnosed without rerunning it:

| File | Holds |
| --- | --- |
| `transcripts/*.jsonl.gz` | native: `stdout` (the CLI's event stream) and the `stderr` tail; Aether and Archon: one file per agent from the Aether store, so every Archon stage and child agent has its own |
| `agents.json` | Aether and Archon: each agent's role, model, parent, status, first and last event time, and cumulative tokens and cost |
| `archon.json` | Archon: every stage run (stage, kind, model, effort, state, times, verdict, summary, findings, error), the review stages, `review_rounds` and the gate records |
| `checks.json` | every hidden check by name, passed or failed, with each failing check's output (last 4 KB) |
| `diff.patch` | the final change against the task's first commit, new files included (first 64 KB) |
| `status.json` | the workflow's status and error, untruncated, with exit code, bench and cleanup errors and the last status message |
| `manifest.json` | how many lines each transcript dropped, and which files were cut or left out to fit the cap |

The bundle is capped at 2 MiB per trial, enforced while it is written:
transcripts are gzipped, long lines cut to 8 KB, and a transcript over its
share keeps its head and tail with a `dropped_lines` marker. A file that
would pass the cap is cut or left out, and `manifest.json` names it under
`shortened`. A bundle that cannot be written is recorded as `evidence_error`
in the trial's `result.json`; it never changes the trial's verdict.

**Evidence is local-only, and redaction covers known values only.** At the
start of each trial the harness collects the values of its own environment
variables whose name has a word (split at `_`) such as `TOKEN`, `KEY`,
`SECRET`, `PASSWORD`, `CREDENTIAL` or `AUTH`, for example `OPENAI_API_KEY`
or `CLAUDE_CODE_OAUTH_TOKEN`. Every occurrence of each value of 8 characters
or more, raw or JSON-escaped, becomes `[REDACTED]` in every evidence file and
in `failure-details.md`; in a native stream, the lines a multi-line value
touches become one `{"redacted_lines": n}` record, so every line stays JSON. The harness hands engines no credential file of its
own (each engine CLI keeps its login), so there is no file content to add.
No pattern guesses at other secrets: a credential the harness does not know,
such as one an agent read from disk and printed, stays in the transcript.
Keep report directories on the machine that ran them; do not publish them.

`verdict.json` holds the overall verdict, the Aether and Archon verdicts, the
per-tier gates, the parity results and the native parity (`native_parity`).

### Native-parity ablation

A run can select extra arms that use the candidate with specific harness
features switched off. The runner sets `AETHER_PARITY_ABLATE` in each
ablation trial's private daemon environment.

| Arm | Switched off |
| --- | --- |
| `<model>/new-no-sysprompt` | the appended system prompt (`--append-system-prompt`, Codex `developerInstructions`) |
| `<model>/new-no-envelope` | informational runtime status on the first task turn |
| `<model>/new-no-mcp` | the Aether MCP server on turns with network and no approval gate |
| `<model>/new-no-compact` | Aether's auto-compaction threshold; the CLI's own applies |
| `<model>/new-approval-never` | Codex only: approval `never` on a bypass turn with network, as `codex exec` runs (read by the Codex adapter) |
| `<model>/new-bare` | all five above |
| `<model>/new-launch-off` | Claude Code only: cache and compaction tuning (`settings`) and build-cache environment variables (`engine_env`) on regular turns with network and no approval gate |
| `<model>/new-all-off` | the `new-launch-off`, `new-no-sysprompt`, `new-no-envelope` and `new-no-mcp` switches together |
| `<model>/new-freehand` | the vendor's default system prompt and built-in tools other than the shell, on the candidate Aether |
| `<model>/archon-new-freehand` | the same switches for all agents on the Archon candidate's dedicated Aether daemon |
| `<model>/new-noprompt` | the vendor's default system prompt only (`vendor_prompt`); the engines keep their native tools, on the candidate Aether |
| `<model>/archon-new-noprompt` | the same switch for all agents on the Archon candidate's dedicated Aether daemon |

The Freehand-style arms reuse the Terminal-Bench adapter switches
(`vendor_prompt,bash_only`). Aether's instructions and MCP bridge remain
available for Archon to coordinate workers and reviewers. See the
[Freehand paper](https://arxiv.org/abs/2612.02442) for the approach that
inspired these arms. The noprompt arms set `vendor_prompt` alone, so the
engines keep their native tools.

- `vendor_prompt` uses Aether's turn contract as Claude Code's
  `--system-prompt` and Codex's `baseInstructions`. When Aether has no base
  instruction text, Claude and the Codex exec fallback use a brief pointer to
  the user turn to satisfy their nonblank requirement. Claude skips personal
  and project settings, native instruction file discovery, and auto-memory.
  The CLI still supplies its Agent SDK identity and runtime context. Codex
  skips project instruction discovery and optional developer instruction
  blocks. Aether supplies labeled user and workspace instruction files in
  their native order, up to 16 KiB per file. Claude receives them in a
  plain-text document so file references stay literal. Codex can also load
  its user file through native global discovery. Both retain Aether's MCP
  bridge and native sandbox policy.
- `bash_only` selects Claude's `Bash` tool and disables its tool search.
  Codex disables web search and optional built-ins such as planning, image
  viewing, apps and plugins. It uses the installed CLI's bundled model
  catalog with direct shell tools and no `apply_patch` or experimental tool
  entries. Codex still exposes its MCP resource tools when a bridge is
  configured.
  `AETHER_PARITY_BASH_TIMEOUT_MS` sets Claude's default and maximum Bash
  timeouts and Codex's maximum `write_stdin` polling window. The default is
  600,000 ms when the switch is selected without an explicit value.
  Terminal-Bench sets this to the agent cap and enforces the deadline separately.

Run the two ablations alongside their controls on hard set v3 with Haiku
at low effort and Sol at medium effort. Use the existing Claude Code and
Codex subscription logins. Archon 1.7.1 passes the switch through to its
dedicated Aether daemon. `BUDGET` caps API-equivalent spend and must cover the
largest trial reservation.

```sh
make bench-release SET=v3 OLD=path/to/last-release NEW=path/to/candidate \
  ARCHON_NEW=path/to/archon-candidate JOBS=1 BUDGET=100 \
  ARMS=haiku/new,haiku/new-freehand,haiku/archon-new,haiku/archon-new-freehand,sol/new,sol/new-freehand,sol/archon-new,sol/archon-new-freehand
```

The noprompt comparison runs on [set v3.1](#set-v31) at the same efforts and
adds the native reference.

```sh
make bench-release SET=v3.1 OLD=path/to/last-release NEW=path/to/candidate \
  ARCHON_NEW=path/to/archon-candidate JOBS=1 BUDGET=100 \
  ARMS=haiku/native,haiku/new,haiku/new-noprompt,haiku/archon-new,haiku/archon-new-noprompt,sol/native,sol/new,sol/new-noprompt,sol/archon-new,sol/archon-new-noprompt
```

The report and `verdict.json` include pass rate, cost and time for each
ablation. The paired comparisons use the tasks and repeats both arms
counted, with `new` as the Aether control and `archon-new` as the Archon
control. This comparison run exits with status 1 after writing the reports.

The native reference is the plain CLI without `--max-budget-usd`. That flag
adds a spend note to Claude requests that Aether does not receive; the external
runaway spend guard and hang guard still bound every arm. Older results may name the separate
`haiku/native-nobudget` ablation; it is now an alias of the native arm. Every arm preserves the
assignment's per-turn fence, quotes marker text in user input, and keeps
sandbox settings, the native tool deny list, private temp directories and
process ownership tags. Existing arms still accept `native_tools` as a no-op.

A run started from inside an agent session removes that session's
`CLAUDE_CODE_*`, `CLAUDECODE`, `ARCHON_*` and `AETHER_*` variables (and the
`CARGO_TARGET_DIR`, `TEMP`, `TMP` and `BASH_MAX_TIMEOUT_MS` it set) before any
arm starts, and logs their names. `CLAUDE_CODE_OAUTH_TOKEN` stays.

`RELEASE_BENCH_CAPTURE_TASK=<task id>` runs that task's first-repeat trials
through a shim that records each `claude` and `codex` launch (argv, cwd,
variable names but never values, the first stdin lines, Claude's `init`
event; bridge tokens redacted). `python3 evals/release_bench_parity.py inputs
<run dir> <task> <out dir>` turns the records into a side-by-side input diff,
and `... ablation <out dir> <run dir>...` tabulates every arm against the
available native and candidate arms, paired by task, and splits each arm's failures into
hang-guard stops, wrong answers and other failures beside the 1-minute load its
trials started under. `python3 evals/release_bench_wire.py <out dir>
<run dir>...` reads every Haiku trial's Claude Code session file and reports
what each arm really sent (tools, spend notes, envelope) and its tool calls
and tokens.

Trials end in one of three ways:

- **Counted:** graded by the hidden checks.
- **Harness failure:** counted as a failed trial. On Aether and Archon arms
  this covers a crash, an exit without model output, a telemetry error, or a
  root left blocked. On every arm, the native reference included, it covers a
  stop by the runaway spend guard (`runaway spend guard: ...`), the hang guard
  (`hang guard: ...`, whatever the workspace's grade) or the memory limit. The
  harness under test answers for all of these, so a candidate that crashes
  loses those tasks.
- **Infrastructure error:** excluded. That is a failure of the bench's own
  steps, or a provider outage named in the error (overloaded, rate limit, 429,
  5xx, connection reset). On the native drift reference, a CLI that produced
  no output at all is one too.

The workspace is graded after the harness's teardown, whatever that teardown
did. A daemon stop that fails is retried once with a longer timeout (10 s,
then 30 s for `aether stop`; 120 s, then 240 s for `archon daemon stop`).
When teardown still fails (`daemon_cleanup_error`, `cleanup_error` or
`tmpdir_cleanup_error`), the trial keeps its grade and its record carries the
error as `harness_cleanup`: the report's "Cleanup flags" column and the
digest count it, and the run log marks it `+cleanup`. It is an
infrastructure error only when the workspace could not be graded.

The verdict for a tier is:

- **FAIL** when, at 95 % one-sided confidence, the candidate's pass rate is more
  than 5 points below the old release's, or its cost is more than 15 % above it.
- **INCONCLUSIVE** in any of these cases:
  - fewer than 20 tasks were paired;
  - more than 10 % of the old arm's or of the candidate arm's trials hit an
    infrastructure error (each arm is checked on its own);
  - the planned matrix is missing counted results because trials did not
    run or were excluded for infrastructure errors;
  - fewer than 95 % of the paired tasks are priced on both arms, so the cost
    gate cannot be judged.

  A FAIL on accuracy stands without prices. A FAIL on an unfinished matrix
  stands only under `--early-stop`, whose looks are planned for it.
- **PASS** otherwise.

The overall verdict is FAIL when any tier fails. It is PASS when every tier
passes and every cell on every planned arm has a counted result, including
the native and Archon arms. The report lists missing trials and exclusions
to rerun. It is INCONCLUSIVE otherwise, also when no tier ran both an
old and a candidate arm. Arms left out on purpose (`ARMS=...`) are not
planned, so they block nothing. The make target exits 0 only on PASS. A point estimate beyond a margin that is not
significant is listed as a warning.

`EARLY_STOP=1` looks at the gate when half and when three quarters of
the tasks are paired. It stops only for a decisive FAIL, never for a pass. Each
of the three looks (the final gate included) then uses a Bonferroni share of
the 5 % error rate.

Re-render a report, for example after changing margins, with
`python3 evals/release_bench.py report target/release-bench/runs/<run-id>`.
An interrupted run resumes when started again with the same `--run-id`
(`EXTRA=--run-id=...`). Its configuration must match, or the run refuses to
mix the two.

## Make variables

| Variable | Default | Meaning |
| --- | --- | --- |
| `OLD` | required | aether binary of the last release |
| `NEW` | `target/release/aether` | aether binary of the candidate |
| `SET` | `bench/release-set/v2` | bundled set name or frozen set directory |
| `ARMS` | `all` | `all` (every tier), `haiku`, `luna`, `sol`, or comma-separated tiers and arm keys |
| `JOBS` | host: cores − 2, ≤ 1 per 1.2 GB, 2–10 | trials at once |
| `LOAD_MAX` | host: 1.25 × cores | start no trial above this 1-minute load |
| `BUDGET` | 40 | USD API-equivalent; stop starting trials beyond it. It must cover `JOBS` times a trial's reservation (runaway allowance plus overshoot) to run `JOBS` trials at once, and one reservation to start at all |
| `REPEATS` | 2 | runs of every (task, arm); fewer runs a subset of the blocks |
| `ARCHON_OLD` | unset | `archon` of the last Archon release; adds `<model>/archon-old`, run over `OLD` |
| `ARCHON_NEW` | `ARCHON_BIN` | the Archon candidate; adds `<model>/archon-new`, run over `NEW` |
| `ARCHON_PIPELINE` | `adaptive` | the pipeline of the Archon arms (`adaptive` or `direct`) |
| `ARCHON_REVIEW` | `standard` | the Archon arms' review: `standard`, `strict`, or `none` for ablations |
| `EARLY_STOP` | unset | `1` turns on the interim looks |
| `ALLOW_OFF_TARGET` | unset | `1` runs a set whose calibration missed its targets; its verdict is then at most INCONCLUSIVE |
| `EXTRA` | unset | more `release_bench.py run` options, such as `--limit 10` |

Set `RELEASE_BENCH_WORK_ROOT` to move the workspaces. The default is
`$TMPDIR/aether-release-bench`.

## The task set

`bench/release-set/` holds the frozen sets. Each `tasks.jsonl` holds every byte
a trial sees, plus its hidden checks and reference solution. `manifest.json`
holds a SHA-256 per task and one over the set, and a run refuses a set whose
bytes changed. `calibration.md` records how the set was chosen.

The v1–v3 tasks come from parametrized templates in
`evals/release_bench_families/`. A (template, seed) pair always yields the same
task, while names, rules and defects vary by seed. The original templates
include the following work.

| Family | Template | The work |
| --- | --- | --- |
| docspec | `config`, `cron`, `duration`, `query`, `versions` | implement a format or query language whose interacting rules are spelled out in a long doc |
| edgecase | `bucket`, `ranges`, `slug` | handle the cases the visible tests miss |
| multibug | `billing` | audit a package against its docs; the issue reports only some of the defects |
| traceback | `ledger` | fix a crash from a log and traceback, then the silent defects the same input exposes |
| port | `pricing` | finish an exact Python port of a legacy JavaScript module (coercion, rounding and key-order quirks) |
| algo | `diff`, `batching` | replace a plausible heuristic with the exact algorithm the doc defines (a minimal line diff with fixed tie-breaks; the cheapest batch plan under tie rules) |
| refactor | `exporters` | merge three or four copy-pasted exporters into one shared `format_row` while every exporter keeps its exact output, quirks included |
| delegation | `workstreams` | fix four unrelated packages, each against its own README; the prompt asks for one sub-agent per package |
| longctx | `protocol` | fix a decoder against a 57 KB protocol spec whose errata, in the middle of the document, override the message table |

The last three are the harness slice. Their checks are deterministic like the
others:

- `exporters` diffs each exporter against the starter on generated rows.
  Parsing the file's syntax tree, it also checks that every exporter calls
  `format_row` and that none formats a field itself.
- `workstreams` passes only when all four packages match their READMEs. Its
  spec allows delegation, so Aether and Archon arms run without the
  work-alone instruction, and the record keeps how many agents each trial
  started.
- `protocol` checks each planted defect, and that every message type in the
  spec decodes.

`python3 evals/release_bench_generate.py --count N` generates candidates and
keeps only fair ones:

- the starter fails at least one hidden check;
- the reference solution passes them all;
- grading the same files twice gives the same result check by check.

Hidden checks often compare the workspace's code with the reference on
hundreds of generated inputs. The inputs always stay inside the documented
rules.

### Calibrating a new set

[bench/README.md](../bench/README.md) has the exact command that calibrated v3.
`--arms` takes `new` and `archon-new` arms besides the native ones, and
`--select-harness` names the arm whose pass rates choose and accept the set.
`--release-arms shared` sizes the set for the ten-arm run. `--luna-band`,
`--haiku-target`, `--haiku-tolerance`, `--min-repeats` and
`--max-template-share` change the targets. A resumed calibration may change
these selection flags, but not anything that shapes its trials.

```sh
make bench-calibrate FREEZE=bench/release-set/v3   # NEW's price table; CAL_BUDGET=25, CAL_REPEATS=3
```

This runs `COUNT` (200) verified candidates `CAL_REPEATS` times on the two
native arms (`TEMPLATES=a,b` limits the templates). A task is eligible when it
never hit an infrastructure error and native Haiku passed it in 20–80 % of its
runs. A task Haiku always or never solves cannot show a change on its tier. The
run then trims the eligible tasks (80–120) so the mean native Haiku pass rate
lands near 50 % and Luna's near 30 %, preferring tasks whose own Haiku rate is
nearest 50 %.

Last, while a release run of the set would outlast an hour, the slowest tasks
are dropped, down to the minimum size. A release run's length is estimated from
each task's mean native solve time in calibration. Each tier runs three arms;
in the v2 A/A the Aether arms took as long as native on Haiku and 1.45 times as
long on Luna. The sum is then spread over 6 workers that never wait. That is a
lower bound: load and budget waits come on top.

Last, no template may hold more than 20 % of the final set. While one does,
its task farthest from the Haiku target is dropped. The cap is a share of the
set as chosen, not of the 120 maximum, so it can take the set below 80 tasks.
A pool of fewer than five templates can never meet it.

The set is **accepted** when it holds at least 80 tasks, no template holds
more than 20 % of them, its mean Haiku rate is within 10 points of 50 %, its
mean Luna rate is within 25–35 %, and that estimate is at most 60 minutes. Manifests record each task's mean solve times
from v3 on. A task carried from v1 or v2, which record none, makes the estimate
unknown, and the set is not accepted.
`calibration.md` lists every reason a set is not accepted. Calibration freezes
only an accepted set, unless `ACCEPT_OFF_TARGET=1`. A set frozen that way
records `accepted: false` in its manifest, and `make bench-release` refuses it
without `ALLOW_OFF_TARGET=1`. Even then, the overall verdict is at most
INCONCLUSIVE, so an off-target set can show a FAIL but never pass a release.
The same holds per product: on such a set, an Aether or Archon gate that
passes reads INCONCLUSIVE in `report.md` and in `verdict.json`.

Two options save a full recalibration (pass them through `EXTRA`):

- `--carry bench/release-set/vN` adds that set's tasks to the pool, with the
  rates its calibration recorded, so only new or changed templates are run.
  Tasks of the templates named in `TEMPLATES` are left out, since those are
  measured afresh.
- `--haiku-band LOW,HIGH` changes the eligible Haiku band. Acceptance still
  judges the set against the targets.

At low effort both models are nearly deterministic on a given task: most tasks
sit at 0 % or 100 % for a model, and few in between. The targets therefore
apply to the set's mean, which gives a regression room to show on either side.

Selecting on measured rates favors tasks whose measured rate erred toward the
target by chance, so a fresh run of the frozen set usually shows rates further
from the targets than `calibration.md` reports. Recalibrate when the native pass rates in
release runs drift well away from the targets, for example after a model
update.

### Set v1

Set v1 was calibrated on 2026-10-17 from 143 candidates (11 seeds of each of
the 13 templates). Each ran twice on both native arms: 572 trials, USD 6.33
API-equivalent, 61 minutes at 8 trials at once, no infrastructure error.

- **Luna** passed 149 of 286 trials. The chosen 92 tasks have a mean native
  Luna pass rate of 30 %, on target.
- **Haiku** passed 281 of 286 trials. Its only misses were one run each of
  three `query` tasks and two `ranges` tasks. The chosen set's mean native
  Haiku pass rate is 97 %, far above the 50 % target.

No template brought native Haiku near 50 %. That held across long interacting
specs, hidden edge cases, multi-defect audits, tracebacks, an exact JavaScript
port and exact algorithms. In pilots, most Haiku misses traced back to an
ambiguous doc or a check the doc did not cover. Those were fixed rather than
kept. The one genuine pilot miss, a config rule, did not recur in calibration.
This matches the earlier [harness measurements](benchmarks.md), where Haiku 5.5
passed over 99 % of hidden checks on much larger tasks. Fair tasks of 5–15 tool calls with
deterministic checks do not stretch Haiku 5.5 at low effort.

**v1 therefore misses the Haiku calibration target.** Its Haiku tier still
detects a candidate that loses tasks the last release solved, which is what a
release gate needs. It has almost no room to show an improvement, and few tasks
on which old and new can disagree. The Luna tier has room on both sides.

Dropping the tasks native Haiku always passes leaves 5 of 143 candidates, too
few for a set. Outcomes are nearly deterministic per task. A Haiku rate near
50 % therefore needs about half the set to be tasks Haiku consistently fails yet
a reference solves, such as competition-grade algorithm problems with
documented input sizes and time limits. That is a new task family, left as a
follow-up.

### A/A check of v1

Superseded by the [A/A check of v2](#aa-check-of-v2).

`make bench-release` with Aether 1.1.0 as both `OLD` and `NEW` ran all 552
trials (92 tasks × 6 arms, `JOBS=6`) in 101 minutes for USD 6.90
API-equivalent, with no infrastructure error. Its verdict was **PASS** on both
tiers.

| Arm | Pass rate [95 % CI] | Check fraction | Cost / trial | Median time |
| --- | --- | ---: | ---: | ---: |
| `haiku/native` | 97 % [92 %, 100 %] | 99 % | USD 0.018 | 49 s |
| `haiku/old` | 97 % [92 %, 100 %] | 99 % | USD 0.018 | 45 s |
| `haiku/new` | 97 % [92 %, 100 %] | 99 % | USD 0.022 | 48 s |
| `luna/native` | 45 % [35 %, 54 %] | 80 % | USD 0.004 | 25 s |
| `luna/old` | 47 % [37 %, 58 %] | 84 % | USD 0.007 | 36 s |
| `luna/new` | 49 % [39 %, 60 %] | 85 % | USD 0.007 | 35 s |

- **Haiku gate:** pass rate +0.0 points [−3.3, +3.3]; McNemar 2 against 2,
  p = 1.000. The cost ratio was ×1.22 [×1.05, ×1.41], so the report printed a
  warning but no FAIL. Most of that gap comes from two `pricing` trials, whose
  Haiku cost ranges from USD 0.03 to 0.21. Cost per trial is heavy-tailed, so
  read a single cost warning with care.
- **Luna gate:** pass rate +2.2 points [−8.7, +12.0]; McNemar 16 against 18,
  p = 0.864; cost ×1.03 [×0.87, ×1.22].

Luna passed about 47 % of v1 here, against 30 % in calibration. The trim toward
30 % kept tasks that looked hard for Luna by chance (see above), and Luna's
outcomes vary more between runs than Haiku's.

The run took longer than an hour at `JOBS=6`. Other work on the host held it at
the load gate for about 3 minutes in all, so `JOBS=8` or more shortens it when
memory allows. Calibration ran at `JOBS=8` without trouble. The full report is
[release-bench-2026-10-18-aa.md](release-bench-2026-10-18-aa.md).

### Set v2

Set v2, the default since 2026-10-18, replaces v1. It is **not accepted**: its
mean native Haiku pass rate is 95 %, far from the 50 % target, so
`make bench-release` runs it only with `ALLOW_OFF_TARGET=1`, and its overall
verdict is at most INCONCLUSIVE. v1 predates the acceptance check, so it is
refused the same way.

v2 was built by `make bench-calibrate` with `COUNT=40 CAL_REPEATS=2`,
`TEMPLATES=exporters,workstreams,protocol,versions`, `ACCEPT_OFF_TARGET=1` and
`EXTRA="--carry bench/release-set/v1 --haiku-band 0,1 --min-size 100"`:

- **Measured:** 40 new candidates, 10 seeds of each of the three harness
  templates and of the regenerated `versions` template, whose doc now states
  its prerelease boundaries. Each ran twice on both native arms: 160 trials,
  USD 1.97 API-equivalent, 48 minutes, no infrastructure error.
- **Carried:** v1's 81 tasks outside `versions`, with the rates v1's
  calibration recorded for them.

Native outcomes of the measured templates:

| Template | Haiku passed | Luna passed | Mean time |
| --- | ---: | ---: | ---: |
| `exporters` | 15 of 20 | 11 of 20 | 32 s |
| `protocol` | 20 of 20 | 6 of 20 | 34 s |
| `versions` | 20 of 20 | 0 of 20 | 106 s |
| `workstreams` | 20 of 20 | 19 of 20 | 35 s |

On 16 of its 20 `workstreams` runs, Claude Code started four sub-agents, one
per package. The template does exercise delegation, but Haiku solves it either
way.

Only 8 of the 121 tasks in the pool fall inside the 20–80 % Haiku band: three
`exporters`, three `query` and two `ranges` tasks. That is far short of a set.
The band was therefore widened explicitly to 0–100 %, and the selection
trimmed the pool toward the Luna target. The result has 110 tasks, a mean
native Haiku pass rate of 95 % and a mean Luna pass rate of 30 %. The slice
from the new templates is 8 `exporters`, 7 `protocol`, 4 `workstreams` and 10
`versions` tasks. Its [calibration.md](../bench/release-set/v2/calibration.md)
records the shortfall.

The finding of v1 mostly stands. Fair tasks of 5–15 tool calls, with
deterministic checks, rarely stretch Haiku 5.5 at low effort. Neither
delegation nor a 57 KB spec with errata did, and exact specs did not either.
The invariant-preserving refactor is the exception: Haiku passed 15 of 20
`exporters` runs in calibration, and 3 of the set's 8 `exporters` tasks fall
inside the band. One such family cannot carry a set. A Haiku tier near 50 %
needs many tasks Haiku consistently fails yet a reference solves. That is a
new, deliberately hard family, left to a follow-up decision.

### A/A check of v2

`make bench-release` ran with Aether 1.1.0 as both `OLD` and `NEW` and
`ALLOW_OFF_TARGET=1`. It completed all 660 trials (110 tasks × 6 arms,
`JOBS=10`) for USD 9.12 API-equivalent, with no infrastructure error and no
harness failure. The gate **passed on both tiers**. The overall verdict is
INCONCLUSIVE, as it must be on an off-target set. The full report is
[release-bench-2026-10-18-aa-v2.md](release-bench-2026-10-18-aa-v2.md).

| Arm | Pass rate [95 % CI] | Check fraction | Cost / trial | Median time |
| --- | --- | ---: | ---: | ---: |
| `haiku/native` | 95 % [91 %, 99 %] | 99 % | USD 0.020 | 48 s |
| `haiku/old` | 95 % [90 %, 98 %] | 99 % | USD 0.021 | 49 s |
| `haiku/new` | 95 % [91 %, 99 %] | 99 % | USD 0.021 | 48 s |
| `luna/native` | 35 % [25 %, 44 %] | 74 % | USD 0.005 | 23 s |
| `luna/old` | 54 % [45 %, 63 %] | 87 % | USD 0.007 | 33 s |
| `luna/new` | 44 % [35 %, 53 %] | 84 % | USD 0.006 | 29 s |

- **Haiku gate:** pass rate +0.9 points [−2.7, +4.5]; McNemar 3 against 4,
  p = 1.000; cost ×0.99 [×0.85, ×1.17].
- **Luna gate:** pass rate −10.0 points [−19.1, −0.9]; McNemar 24 against 13,
  p = 0.099; cost ×0.84 [×0.75, ×0.95]. The point estimate is beyond the
  5-point margin, so the report warns. The bound does not establish a drop
  beyond the margin, so the gate does not fail.

Both Luna arms ran the same binary, yet 37 of the 110 tasks came out
differently on them. Luna's outcome on a task varies from run to run, and the
v1 A/A run showed +2.2 points the other way. At one repeat, the Luna bound's
half-width is about 9 points, so the tier confirms a drop beyond 5 points
only when the true drop is about 14 points or more. Haiku's tier is far
tighter, but it can show only losses. `REPEATS=2` narrows both bounds, at
twice the cost and time.

On the harness slice, every arm passed every `workstreams` task. Both Aether
arms and Claude Code started 2–5 sub-agents on each. Codex started 3 on
`workstreams-7` and 4 on `workstreams-8`, though the report counts none: this
run did not yet read Codex's subagent logs. Their USD 0.014 is missing from
the `luna/native` cost (USD 0.569 of USD 0.583, still USD 0.005 a trial) and
from the USD 9.12 below. Native Luna is the drift reference, so the gate is
unaffected.
Every Haiku arm passed all 7 `protocol` tasks; the Luna arms passed 1 of 21
trials. On `exporters`, every Haiku arm passed 5 of 8, against 1 to 6 of 8 on
the Luna arms.

Two trials of the first leg were unpriced and charged their reservations:

- `workstreams-5` on `luna/old` had one root turn that ended with no tokens.
  Such turns are now priced at zero (above), and its store prices the trial
  at USD 0.033.
- `pricing-4` on `luna/new` hit Aether's own token budget, which left its one
  turn non-terminal. Its recorded usage (USD 0.060) is a floor, so it stays
  unpriced.

The USD 9.12 counts both trials at their store prices, and the abandoned
attempt at USD 0.12.

**Runtime.** The trials took 670 trial-minutes, so 10 at once with no waiting
would take 67 minutes. `pricing`, `versions` and `query` take 55 % of that.
The host gate never held a trial. The budget did. A reservation is a trial's
worst case: USD 1.54 for a Haiku trial and USD 5.70 for Haiku on a delegation
task, about 75 times a typical trial's cost. Trials are admitted strictly in
schedule order, so one reservation that does not fit holds back every trial
behind it. Late in the run, actual spend plus reservations in flight nears
`BUDGET`, and fewer trials run at once:

- The first leg, at `BUDGET=14`, also charged its two unpriced trials USD 1.13
  each. It was down to one trial at a time after 461 trials and 64 minutes,
  and was interrupted there.
- The second leg resumed at the default `BUDGET=20` and ran the last 199
  trials in 31 minutes. Its free workers waited 25 worker-minutes for budget
  headroom.

Native and Archon trials have since reserved for two agents at once (see the
caps above), USD 2.58 rather than 1.54 on Haiku, which adds to that pressure.

The whole run took 95 minutes at `JOBS=10`. At the default of 6 workers, the
same 670 trial-minutes need at least 112 minutes, before any wait. **v2 misses
the hourly target**: it needs nearly two hours. Haiku's three arms take 66 % of
the trial time. Calibration now checks this target (above). With v2's mix of
Haiku and Luna time, a v3 of 80 tasks fits the hour only at about 85 s of
native Haiku and Luna time per task, against v2's 111 s. Adding workers does not cure
it, because this host stalls when heavy jobs overlap. `BUDGET=30` would leave
room for 10 Haiku trials plus a delegation trial to the end of the run. It does
not change what a run costs, only the worst case it may reach.

### Set v3

Set v3 is the hard set, beside the default v2 until it is adopted. It holds 20
tasks, and its calibration is **accepted**: in two repeats per task, plain
Aether (`new`) passed a mean 45 % on Haiku and on Luna, inside the 30–70 %
target. Twenty tasks keep one repeat of the ten-arm release run on 10
workers at an estimated 79 minutes, within the 90-minute target. The task contents stay out of this document;
[bench/README.md](../bench/README.md) gives the command that froze the set,
and its [calibration.md](../bench/release-set/v3/calibration.md) the rates.

### Set v3.1

Set v3.1 is v3 graded correctly: the same 20 tasks, with prompts, files and
history byte-identical to v3, and v3 left frozen beside it. Three checks
differ. Reorder compares `buffer.missing` only when overflow is `"skip"`, the
one mode whose doc defines it, and the migrate reference takes each unknown
field from that field's own newest, then later-line, holder instead of
merging records pairwise. Because the random files of some seeds never tell
the two rules apart, the duplicate-ids check of every merge task gains one
fixture: a newer holder of a key that loses to a record without it. Thirteen
tasks change. Its manifest names v3 in
`derived_from` and keeps v3's calibration, which was measured with the bugs;
[benchmarks.md](benchmarks.md#hard-set-v31-v3-graded-correctly) has the
corrected Haiku numbers. A results row names its set in `set`.

`evals/release_bench_regrade.py` grades saved trials again without running an
agent. A trial directory keeps no workspace: the tool copies the one its
`result.json` names under the run's work root, or rebuilds it from the task's
starter and `evidence/diff.patch` (`--from-diff` forces that). A damaged
`result.json`, or a `workspace` that is empty, relative, missing, unreadable,
the tool's own directory (or a parent of it) or cannot be copied whole, falls
back to the diff. A diff truncated at 64 KiB, a deleted or unreadable trial
directory or a row without an absolute `trial_dir` makes that row an infra
error; the other rows are still graded. The tool
writes only new files. It refuses, before writing anything, an empty
`--from-set`, one that contradicts a run's `config.json`, and a `config.json`
whose set digest is empty, null or not a SHA-256. Each row keeps its arm,
task, repeat, cost and harness outcome (memory kills stay failures) and gains
`regraded_from` and its `before` grade; the tool prints per-arm flips and
exits 1 if a task whose checks did not change flips.

```sh
python3 evals/release_bench_regrade.py RUN/results.jsonl --set v3.1 --output RUN/results-v3.1.jsonl
```

### Held-out set

The held-out pilot exceeded the target on the Claude tier. Use
`ALLOW_OFF_TARGET=1` for a diagnostic comparison on the same tasks.

```sh
make bench-release SET=held-out OLD=path/to/last-release NEW=path/to/candidate ALLOW_OFF_TARGET=1
```

Compare `new` and `native` in the per-arm results on each model tier. See the
[native pilot summary](../bench/release-set/held-out/calibration.md).

Agents changing runtime code must not read the held-out task set or
task-level results. Share aggregate results with those agents.

## The Archon arms

`ARCHON_OLD=/path/to/archon` adds `<tier>/archon-old` (such as
`haiku/archon-old` and `sol/archon-old`), and `ARCHON_NEW` (or its old name
`ARCHON_BIN`) adds `<tier>/archon-new`, for every tier `ARMS` selects. An arm named `<model>/archon` is `<model>/archon-new`. Each
trial runs its task through a private Archon of its side whose Aether is that
side's binary: `archon-old` over `OLD`, `archon-new` over `NEW`. Both
versions are recorded in the run's configuration and the report.

- **Isolated state.** The trial gets its own `ARCHON_CONFIG_DIR`,
  `ARCHON_DATA_DIR` and `ARCHON_SOCKET`, and an `AETHER_CONFIG_DIR` as the
  operator config Archon seeds from, holding only the trial's turn cap. Variables that could reach a live Aether
  are removed. The trial's `PATH` starts with a link to the candidate, so
  Archon's dedicated mode starts the candidate as its own `aetherd`, in the
  trial's data directory and beside the trial's socket.
- **One item.** `archon setup` and `archon daemon run --detach` start Archon.
  The workspace is registered as a repository that ships locally, and the task
  text is queued as one item of the `ARCHON_PIPELINE` pipeline (`adaptive` by
  default, since `direct` hands risky work such as a migration back instead
  of doing it) with `ARCHON_REVIEW` review (`standard` by default). The model plan
  pins every stage to the arm's model at the tier's effort (low, or medium on
  Sol), the orchestrator too, with Archon's `max_effort` at that effort, and
  the stage starts its reviewer on that model. The item gets no budget and
  the config no `[limits]`: Archon's shipped defaults apply, and the trial runs
  under the same runaway spend guard and hang guard as the tier's native and
  Aether arms, its orchestrator and reviewer included. On a solo task
  the work-alone instruction excepts that one reviewer. Report, proposal and
  merge are off. `ARCHON_REVIEW=none` runs without review, for ablations only.
- **Result.** `archon queue wait` bounds the item by the hang guard, and a
  timed-out item is cancelled and recorded as a hang-guard stop. The newest run branch that holds commits
  becomes the graded workspace. Without one, the starting commit is graded.
  `archon daemon stop` then stops both daemons.
- **Usage.** Usage comes from every agent in the trial's Aether store,
  orchestrator and reviewer included, priced on the run's table. The same store feeds the
  spend guard while the item runs.

The commands and their exit codes are kept in the trial directory as
`archon-commands.json`, and the item with its runs as `archon-item.json`. A
failed item, or a failing `archon` command, is graded on whatever the
workspace holds. It is a harness failure when no model output came first, and
so is a failure to stop. The record keeps the first 300 characters of the
item's error, which the failure digest reads to count review rounds exhausted.

A smoke run on 2026-10-18 used Archon 1.2.5 with Aether 1.1.0 as the
candidate. It ran one `batching` task of set v1 on `haiku/new` and `haiku/archon`
(`ARMS=haiku/new,haiku/archon EXTRA="--limit 1"`). Every `archon` command
exited 0, and the item's run branch was graded: 9 of 9 checks on both arms. The
Archon trial took 56 s and cost USD 0.020 over two agents (orchestrator and
stage), against USD 0.011 and 51 s for one Aether agent. The spend guard peaked
at USD 0.019, and both daemons stopped cleanly. The Archon arm is not part of
the A/A run below, to keep it within its budget.

## Tests

```sh
python3 -m unittest discover -s evals -p 'test_release_bench*.py'
```

These tests cover:

- the statistics: McNemar, the bootstrap, the gate (including incomplete
  matrices, per-arm outages, outages on different repeats of each arm,
  candidate-only crashes and missing prices), interim looks, and the overall
  verdict with an unfinished native or Archon arm;
- the pool: counterbalanced scheduling, budget reservations against runaway
  trials, and resume after an interrupt, also twice after a torn journal line;
- the spend guard, including unknown spend, a source that recovers within the
  grace period, stopping marked processes, and Codex subagents that spend
  while the root idles (in the guard and in the trial's final cost);
- the host gate, checked again when the load rises during a budget wait;
- trial isolation: a TMPDIR short enough for sockets, removed after a crash,
  and pricing of turns that never reached a model;
- calibration: the band, selection, the template share of the final set, the
  release-time estimate and acceptance;
- frozen-set integrity, arm caps and trial records: no arm hands its harness
  a budget, every arm of a tier runs under the same runaway spend guard, and
  a hang-guard or runaway-guard stop fails the trial on every arm and is
  counted per arm;
- the agent limit each arm installs (Aether's config, Archon's seed, the
  native CLIs' settings) and that the reservation counts the same limit;
- the Archon launcher, against a fake `archon`, and each Archon side running
  its own Archon over its own Aether;
- arm parsing with Archon sides and the `--archon-bin` alias, the Archon
  parity rule, the failure digest's categories, the Archon and combined
  verdicts, concurrent trials under `--jobs`, and the host defaults;
- calibration on the `new` and `archon-new` arms and the ten-arm release-time
  estimate;
- one generated task per template, and the harness templates' checks against
  partial and quirk-dropping solutions.
- set v3.1: only the two fixed checks differ from v3, a doc-faithful
  solution passes and doc-breaking mutants still fail, and the re-grade tool
  on saved workspaces, saved diffs, lost evidence and memory kills.

None of them calls a model. `scripts/ci.sh` runs them again on Python 3.11,
the oldest supported version, when one is installed (`python3.11` or uv's).
