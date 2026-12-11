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
of at most 10. Image preparation and runs stop below 15 GiB free disk.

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
the file named by `--credentials`. It validates ChatGPT OAuth and bind
mounts only that file read-only at trial runtime. Codex uses a private
tmpfs home. Keep the login current on the host, since a trial cannot
refresh the read-only login. Each new trial opens the current file.
Deadline recovery checks the mounted login again after restarting the
container. A trial stays ungraded if the login changed.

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
