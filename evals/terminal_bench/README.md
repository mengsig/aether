# Terminal-Bench 2.0 pilot

Compare the stock CLI, Aether 1.5.3, and Archon 1.7.1 using Aether 1.5.3.
`run --model haiku` (the default) uses Claude Code 2.1.339 and `claude-haiku-5-5`.
`run --model luna` uses the standalone Codex CLI 0.175.0 and `gpt-6-luna`.
All three arms use the selected model at low effort. Archon's adaptive
pipeline pins the same model for its orchestrator, build stage, workers
and standard reviewers. Aether also pins its compaction model.
The native and Aether arms each run one solver. The launcher starts Archon's
dedicated Aether in the foreground so the container needs no systemd user
session. The run rejects model drift when the CLI or engine reports it.
Harbor 0.28.0 runs the task and verifier in local Docker using the task's
timeouts and resource settings. The
[official registry](https://github.com/harbor-framework/harbor/blob/v0.28.0/registry.json)
pins `terminal-bench@2.0` to
[`69671fb`](https://github.com/harbor-framework/terminal-bench-2/tree/69671fbaac6d67a7ef0dfec016cc38a64ef7a77c).
The [exclusion list](excluded_tasks.txt) applies to all three arms.

From the repository root, with the three release binaries, local Docker,
Git, iproute2, uv, and a managed uv Python 3.12 on the host:

```sh
uv run --project evals/terminal_bench --locked python -m evals.terminal_bench.driver prepare --smoke
uv run --project evals/terminal_bench --locked python -m evals.terminal_bench.driver run --run-id smoke --smoke --n-concurrent 1
uv run --project evals/terminal_bench --locked python -m evals.terminal_bench.report target/terminal-bench/runs/smoke
```

Use a distinct run ID for Luna. The following command checks the selection
and task order without reading credentials or starting trials.

```sh
uv run --project evals/terminal_bench --locked python -m evals.terminal_bench.driver run --run-id luna-plan --model luna --task log-summary-date-ranges --dry-run
```

Use `prepare` without `--smoke` to pre-pull the full eligible set. Prepare
prints elapsed time, Docker's overall image cache size, and the change in
filesystem usage. The arms reuse those images and the run records their
IDs. Run the pilot with a different `--run-id` and omit `--smoke`.
`--n-concurrent` defaults to two trials **per arm**. The three arms each
start tasks in the same order. A shared file lock gates new Docker
environments on at least 3 GiB available RAM and a one-minute load average
of at most 10. Agent and separate verifier starts wait for admission before
their start timers begin. Each new result row records their combined wait in
`admission_wait_seconds`. Image preparation and runs stop below 15 GiB free
disk. All arms record tasks that request `network_mode = "no-network"` as
ungraded infrastructure errors before starting the agent.

Reissue the same run command to resume it. The model is frozen in the run
manifest and recorded in each `results.jsonl` row and the report. The driver
skips completed rows and retries interrupted trials with fresh evidence.
Use a new run ID to change the model or replay a completed row. Worker processes watch the driver's pipe and
retain its run lock through container cleanup, including after driver
SIGKILL. Each trial uses its own Docker bridge network. Cleanup is scoped to
that run's exact Compose projects. Launcher deadlines include setup and
leave time for shutdown. When either deadline expires, the driver stops
every process in the trial container, retains available logs and token
counts, and recovers the selected Archon worktree before verification.
Trials with an unrecoverable workspace or invalid model evidence are
ungraded. So are Archon runs the harness cannot apply back to the task
directory: they are reported as harness errors, not agent failures. The
apply-back compares nested Git indexes by their entries and flags,
ignoring stat data and cache extensions, and takes the run's copy of tool caches such as `__pycache__`.
`host.json` records sampled peak host RAM use, including other workloads.

Both treatments require a host subscription login. For Haiku, the driver
reads `~/.claude/.credentials.json` or the file named by `--credentials`.
A subscription `CLAUDE_CODE_OAUTH_TOKEN` takes precedence. Docker exec
passes only the access token through stdin to the launcher, which sets it
for the in-container Claude CLI.

For Luna, log in to Codex with ChatGPT using its file credential store.
The driver uses `$CODEX_HOME/auth.json` (default `~/.codex/auth.json`), or
the file named by `--credentials`. Each trial validates the current ChatGPT
OAuth login and stages a snapshot in its private host tmpfs directory. The
worker bind mounts the snapshot read-only at runtime and checks that the task's
agent user can read it before starting the agent. The snapshot is removed at
teardown. Codex uses a private tmpfs home. Keep the host login current, since a
trial cannot refresh the read-only login. Deadline recovery checks the mount
and verifies that the host login still matches the snapshot.

Keep credentials out of builds, image layers, configuration, retained
logs, results and version control. The harness uses prepared images and
accepts subscription OAuth only. Aether and Archon use private homes, data
stores, sockets and daemons in their trial containers.

Trial artifacts and Harbor scratch data live in disposable containers and
private host tmpfs. The driver retains selected text outputs and grades
under `target/terminal-bench/runs` after redacting tokens and Codex account
IDs, and scans the run before it reports success. Pass counts, median
times and sign tests use the tasks with valid grades in all three arms.
The report lists excluded tasks by reason.
Each arm records uncached input, output, cache-read and cache-write tokens.
The result's `tokens` field includes all four counters. The report shows
uncached input plus output alongside the cache-inclusive total. Model turns
count responses with usage evidence, and tool calls count distinct calls
observed in the trial's private CLI session logs. Missing evidence appears
as `n/a`, including in older result rows with only an aggregate token count.
Reported dollar costs are CLI estimates, when available. The run uses
subscription OAuth.

```sh
uv run --project evals/terminal_bench --locked ruff check evals/terminal_bench
uv run --project evals/terminal_bench --locked ruff format --check evals/terminal_bench
uv run --project evals/terminal_bench --locked python -m pytest -q evals/terminal_bench
RUN_TB2_DOCKER_TEST=1 uv run --project evals/terminal_bench --locked python -m pytest -q evals/terminal_bench -k 'docker_timeout or docker_luna'
RUN_TB2_DOCKER_TEST=1 uv run --project evals/terminal_bench --locked python -m pytest -q evals/terminal_bench/test_driver.py -k docker_interrupt
```

The Docker tests use prepared images, synthetic verifiers and synthetic
credentials. They check deadline recovery, the read-only Codex login
mount, and driver interruption and resume.

## Frontier TB4.1 comparison

Frontier runs use the Harbor 0.28 OCI dataset
`terminal-bench/terminal-bench-cpu-only` at immutable digest
`sha256:ff571d9450cd190a7c4b3b5e0d53cb287943c3de493a3c443efceeaf2c7a7a73`.
The registry reports 63 tasks. Freehand evaluated the 63-task CPU-only
Terminal-Bench 4 set. The sample draws two tasks from each of six categories,
using the benign candidate pools in `tb4.py` and seed 20261201 for both
sampling and shuffling. The manifest records the pools, seed, exact order,
model, binary hashes, images and treatment arms.

The task order is fixed for all arms.

1. `cad-model`
2. `layout-config-recreation2`
3. `risk-scorer-replay`
4. `wal-recovery-ordering`
5. `react-lead-form`
6. `lake-temp-glm`
7. `production-planning`
8. `music-harmony`
9. `freecad-platform-drawing`
10. `roy-polymorph-cn`
11. `batched-eval-parity`
12. `heat-pump-warranty`

Opus uses `claude-code/claude-opus-5-5` and Astra uses `codex/gpt-6-astra`.
Both use high effort. `--model astra-6.2` explicitly selects the alternative
`codex/gpt-6.2-astra`; there is no automatic model fallback. Existing Haiku and
Luna runs retain the TB2 configuration. The three default frontier arms are
`aether`, `aether-noprompt` and `aether-noprompt-bash`. Their daemon ablation
environments are unset, `vendor_prompt`, and `vendor_prompt,bash_only`.
The last uses the effective trial agent timeout for its shell timeout. Use
`--arm native` (repeat `--arm` to select multiple arms) to include a native
CLI baseline. Every arm uses the same sampled task order and shared host load
admission guard. For frontier runs, `--n-concurrent` caps the total number of
trials across the selected arms.

The dataset's task instructions and metadata allow eight hours. This experiment
limits each agent to 90 minutes, or 30 minutes for a single selected task.
Every frontier trial also stops at 10 million observed tokens, including
cache traffic. The guard polls completed inference receipts once per second,
so an in-flight request can overshoot. Both cap hits count as failures and
appear in the report. `music-harmony` is the smoke task because its one-hour
expert estimate is the lowest of the selected twelve. Compare the result
with the paper in direction only. Dollar figures use the paper's
API-equivalent rates. All inference uses subscription OAuth.

On x86-64 Linux, build the checked-out branch with the repository's musl
release target and a musl C compiler. This binary can run in the task images
regardless of their glibc version.

```sh
rustup target add x86_64-unknown-linux-musl
CC_x86_64_unknown_linux_musl=musl-gcc cargo build --release --locked --target x86_64-unknown-linux-musl -p aether
```

Prepare and smoke one model using the absolute path to
`target/x86_64-unknown-linux-musl/release/aether` under the configured Cargo
target directory.

For Astra, put the pinned Codex 0.175.0 standalone package's `bin` directory
first on `PATH`. The harness bundles `codex-code-mode-host` from beside
`codex` so the stock arms can execute code-mode tool calls.

```sh
uv run --project evals/terminal_bench --locked python -m evals.terminal_bench.driver prepare --model opus --smoke
uv run --project evals/terminal_bench --locked python -m evals.terminal_bench.driver run --run-id opus-smoke --model opus --smoke --n-concurrent 1 --aether-binary /ABS/PATH/aether --capture-wire
uv run --project evals/terminal_bench --locked python -m evals.terminal_bench.report target/terminal-bench/runs/opus-smoke
```

Use `--task music-harmony` instead of `--smoke` for an explicit single-task
run. For the full selection use `--subset freehand-12` in both commands and a
new run ID. `prepare` downloads the immutable dataset and pulls both agent and
separate verifier images; no credentials are involved. `--capture-wire` is an
opt-in redacted prompt/tool summary for smoke inspection. Raw traces remain in
private temporary container storage and must never be retained.
