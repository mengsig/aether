# Documentation

Start with the [README](../README.md) for prerequisites, installation, and a first task.

## Current guides

- [Install, update, uninstall](install.md): the installer, `aether update`,
  checksums, where files live, and building from source.
- [Upgrading](upgrading.md): what an update from 1.2.11 to 1.3.0 asks of you,
  in order: protocol 26, the schema 33 migration, Memory 2.0 and the mount.
- [User guide](guide.md): models, delegation, supervision, automation, and recovery.
- [Prerequisite details](prerequisites.md): optional programs and feature-specific setup.
- [Configuration](configuration.md): common settings, defaults, and storage paths.
- [Harness measurements](benchmarks.md): the detailed comparisons formerly in the README.
- [Release bench](release-bench.md): `make bench-release`, the regression
  check run before each release on the last release, the candidate and the
  native CLIs.
- [Memory baseline](memory/BASELINE.md): how operational memory works today,
  and its baseline on `make bench-memory`, the benchmark Memory 2.0 is judged by.
- [Memory 2.0](memory/MEMORY-V2.md): memory standing, the retrieval trace,
  consolidation, export and import on the wire, and the V32 migration.
- [Memory retrieval bench](memory/RETRIEVAL-BENCH.md): the relevance cutoff,
  stale demotion and holdout, measured against the baseline.
- [Development](development.md): build, test, and CI entry points.
- [Architecture](../ARCHITECTURE.md): ownership, execution paths, persistence,
  and where code lives.
- [Engine integration](engines.md): native Claude Code/Codex behavior and the
  adapter contract.
- [Harness tools](harness-tools.md): Aether coordination and background-work
  semantics.
- [MCP servers](mcp-servers.md): configured servers and the caller identity
  each call carries in `_meta`.
- [Daemon protocol](protocol.md): request correlation and reply order,
  malformed-frame errors, the served version window with what protocols 18
  and 19 changed, and images on a message.
- [Phone setup](remote-setup.md): the guided `aether remote setup` for a
  non-technical reader, with troubleshooting and what protects you.
- [Remote control](remote.md): the phone web app's contract (endpoints, device
  handshake, pairing, authorization matrix, push, reconnect) and SSH remotes.
- [GitHub watcher](github-watcher.md): fixed/per-thread routing, permissions,
  matching, and live configuration.
- [Terminal UI](tui.md): layout, the agents board, approvals, keys, and
  commands.
- [Local voice](voice.md): dictation, speech, setup, and opt-in controls.
- [Theme overrides](theme-overrides.md): the accent colour override.
- [Retention](log-retention.md): logs, completed-run history, and exclusions.
- [Diagnostic bundles](diagnose.md): read-only collection, run cursors and redaction.
- [Migration backups](migration-backups.md): database rollback snapshots.
- [Status timestamps](status-time.md): accurate state-duration semantics.
- [CI](ci.md): local/hosted checks and optional lanes.
- [Known limitations](known-limitations.md): security boundaries and remaining gaps.
- [Daemon state audit](audits/daemon-state-robustness.md): where stored rows,
  recovery and connections assert, and how each failure surfaces.
- [vNext security audit](security/vnext-audit.md): remote
  access and the Archon mount, with evidence.
- [Benchmarks against the native harnesses](#benchmark-reports): dated
  reports with their method, raw tables and limits.
- [Configuration templates](../crates/aether-model/src/config/templates.rs):
  supported settings and shipped defaults.
- [Python client](../clients/python/README.md) and
  [TypeScript client](../clients/typescript/README.md).
- [Evaluation tooling](../evals/README.md): reproducible experiments, not a
  blanket claim of model parity.

## Benchmark reports

Task sets and task-level results live outside this repository; see
[benchmarks](benchmarks.md#where-the-task-content-lives). Here are the
methods and the aggregate results.

- [Release bench](release-bench.md): the rule that gates a release, and how to
  run it.
- [Release bench history](release-bench/history.md): nine Aether releases
  from 1.0.0 to 1.2.8 side by side, one run per tier; no deterioration
  found. Haiku (990 trials): 1.2.8 -1.8 points against 1.0.0 (p = 0.344
  one-sided), trend p = 0.130. Luna, partial (83 of 110 tasks, stopped at the
  Codex quota): -6.0 points (p = 0.202), trend p = 0.369, with wide intervals.
- [Evaluation protocol](../evals/harness_bench_protocol.md): how a native
  versus Aether comparison is run and counted. Reports are never pooled
  across protocol versions.

## Contributing

See [CONTRIBUTING.md](../CONTRIBUTING.md) for how to build, test and propose a
change, [SECURITY.md](../SECURITY.md) for reporting a vulnerability, and the
[changelog](../CHANGELOG.md) for what changed between releases.
