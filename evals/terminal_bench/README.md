# Terminal-Bench 2.0 pilot

Compare stock Claude Code 2.1.339, Aether 1.5.3 using Claude Code, and
Archon 1.7.1 using Aether 1.5.3 and Claude Code. Each arm uses
`claude-haiku-5-5` at low effort. Archon uses its adaptive pipeline and
standard review with the model pinned for the orchestrator and build stage.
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

Use `prepare` without `--smoke` to pre-pull the full eligible set. Prepare
prints elapsed time, Docker's overall image cache size, and the change in
filesystem usage. The arms reuse those images and the run records their
IDs. Run the pilot with a different `--run-id` and omit `--smoke`.
`--n-concurrent` defaults to two trials **per arm**. The three arms each
start tasks in the same order. A shared file lock gates new Docker
environments on at least 3 GiB available RAM and a one-minute load average
of at most 10. Image preparation and runs stop below 15 GiB free disk.

Reissue the same run command to resume it. Each arm atomically rewrites
its `results.jsonl` as trials finish. The driver skips those rows and
retries interrupted trials with fresh evidence. Use a new run ID to replay
a completed row. Worker processes watch the driver's pipe and
retain its run lock through container cleanup, including after driver
SIGKILL. Each trial uses its own Docker bridge network. Cleanup is scoped to
that run's exact Compose projects. On an agent timeout, the driver stops
the trial container, checks the stopped engine's model evidence, and
recovers the selected Archon worktree before verification. A timeout
with an unrecoverable workspace or invalid model evidence is ungraded.
`host.json` records sampled peak host RAM use, including other workloads.

Authenticate the host Claude Code CLI with a subscription account. The
driver reads `~/.claude/.credentials.json` or the file named by
`--credentials`. A subscription `CLAUDE_CODE_OAUTH_TOKEN` takes precedence.
Only the OAuth access token is sent to the launcher, through Docker exec's
stdin. It becomes an environment variable for the in-container CLI only.
Keep the host login current for a long run. The driver reads the current
access token before each trial. Aether and Archon
use private homes, data stores, sockets and daemons in their trial
containers.

Trial artifacts and Harbor scratch data live in disposable containers and
private host tmpfs. The driver retains selected text outputs and grades
under `target/terminal-bench/runs` after redaction, and scans the run for
OAuth prefixes before it reports success. The reports use paired graded
results, with infrastructure errors excluded across all three arms.
Reported dollar costs are CLI estimates, when available. The run uses
subscription OAuth.

```sh
uv run --project evals/terminal_bench --locked ruff check evals/terminal_bench
uv run --project evals/terminal_bench --locked ruff format --check evals/terminal_bench
uv run --project evals/terminal_bench --locked python -m pytest -q evals/terminal_bench
RUN_TB2_DOCKER_TEST=1 uv run --project evals/terminal_bench --locked python -m pytest -q evals/terminal_bench/test_driver.py -k docker_interrupt
```

The last test uses a prepared image, a synthetic verifier fixture and
synthetic credentials.
It kills the driver with an active trial, resumes the run, checks that
the first committed result survives, and verifies Docker cleanup and
redaction.
