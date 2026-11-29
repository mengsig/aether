# Bench

How to run the release bench (`evals/release_bench.py`,
[docs/release-bench.md](../docs/release-bench.md)) and the memory bench.
Bench runners and bench authors use an external suite for task sets and results.

## The external suite

Set `AETHER_BENCH_SUITE_DIR` to the suite's root directory. It has no default.

```sh
export AETHER_BENCH_SUITE_DIR=/path/to/bench-suite
```

Every script that reads task content, hidden checks or reference solutions
(the release bench, the memory bench and its series script, the harness bench,
`natural_language.py --cases`, `compaction_recall.py`, `model_profiles.py` and
`run_tasks.py`) reads this variable and stops with a message that names it
when it is unset or points to a missing directory. The live one-off smoke
scripts against the product use their own test inputs.

With the variable exported, run the selected frozen release set against the
last release and the candidate:

```sh
make bench-release SET=v1 OLD=/path/to/last-aether NEW=/path/to/candidate-aether ALLOW_OFF_TARGET=1
make bench-release SET=v2 OLD=/path/to/last-aether NEW=/path/to/candidate-aether ALLOW_OFF_TARGET=1
make bench-release SET=v3 OLD=/path/to/last-aether NEW=/path/to/candidate-aether
make bench-release SET=held-out OLD=/path/to/last-aether NEW=/path/to/candidate-aether ALLOW_OFF_TARGET=1
```

The default set is `v2`. For the memory set, run `make bench-memory`. The
[evaluation guide](../evals/README.md) gives commands for the other suites.

Only bench runners and bench authors may read the external suite. Agents
share the operator's Unix account, so this is an operating rule with no
technical enforcement. Older Git commits still contain task content. Share
aggregate summaries or the release runner's `failure-digest.md`.

## One run gates both releases

One `make bench-release` runs every arm on the same tasks at once: the native
CLIs, Aether old and new, and Archon old and new, on Haiku 5.5 and Luna. The
report ends in an Aether verdict and an Archon verdict.

```sh
make build                                     # the Aether candidate: target/release/aether
make bench-release SET=v3 \
  OLD=path/to/aether-<last release> NEW=target/release/aether \
  ARCHON_OLD=path/to/archon-<last release> ARCHON_NEW=path/to/archon-<candidate> BUDGET=100
```

That runs ten arms per task: `<model>/native`, `/old`, `/new`, `/archon-old`
and `/archon-new` for both models. `archon-old` runs on the `OLD` Aether,
`archon-new` on `NEW`. The Archon arms run Archon's `adaptive` pipeline with
`standard` review, and the reviewer runs on the arm's model. `direct` hands
risky work, such as a migration, back to the orchestrator rather than doing
it, and with no orchestrator to take it back that would count as a failure.
`ARCHON_PIPELINE` and `ARCHON_REVIEW` override that, and the report records
the values. `ARCHON_REVIEW=none` is for ablations only; it is not a release
run. `ARCHON_BIN` still works as another name for `ARCHON_NEW`.

To gate only one product:

```sh
make bench-release SET=v3 OLD=... NEW=...                            # Aether only
make bench-release SET=v3 OLD=... NEW=... ARCHON_OLD=... ARCHON_NEW=... \
  ARMS=haiku/new,haiku/archon-old,haiku/archon-new,luna/new,luna/archon-old,luna/archon-new  # Archon only
```

An Archon release with an unchanged Aether passes the same Aether binary as
`OLD` and `NEW`.

### Parallel trials

Trials run at once up to `JOBS`, and none starts above `LOAD_MAX` (the
1-minute load) or below 2 GB of free memory. The defaults come from the host:
`JOBS` is the core count minus two, at most one per 1.2 GB of memory, between
2 and 10; `LOAD_MAX` is 1.25 times the core count. A 12-core, 15 GB host gets
10 and 15. Each block of trials runs one task's arms back to back, and the old
and new arm of each pair alternate in which starts first. So host load falls on
both sides of a comparison alike. The report's "Load and wall time" section
gives the 1-minute load each arm started under, and the speed-up of the run
over the same trials run one at a time. On 9 Haiku trials of v2, one job took
397 s and nine jobs took 58 s: a 6.8x speed-up.

`BUDGET` caps spend, and it also limits parallelism. Each running trial
reserves its worst case against `BUDGET`: up to USD 9 for a Haiku Archon trial
and USD 3 to 6 for other Haiku trials. With the default of 20, a ten-arm run
gets about five Haiku trials at once, whatever `JOBS` says. `BUDGET=100` lets
10 workers run. The report's "waited ... for budget headroom" line shows when
the budget held workers back.

### Reading the verdicts

- **Aether release gate**: `new` against `old` per model, on accuracy and
  cost.
- **Aether against native**: per model, `Aether >= native within noise:
  PASS`, `FAIL` or `INCONCLUSIVE`. PASS requires all planned trials paired,
  at least 200 pairs, and a one-sided 95 % lower bound of the paired-by-task
  difference `new - native` above -10 points. A complete comparison missing
  the floor or bound is FAIL; missing or infrastructure-excluded trials make
  it INCONCLUSIVE. After an outage, resume the run to rerun those cells (see
  [the native rule](../docs/release-bench.md#the-native-rule)).
- **Archon release gate**: `archon-new` against `archon-old` the same way,
  plus the parity rule, which is: on every model, `archon-new` passes at least
  as often as `new` on the same (task, repeat) trials. The report prints
  `PARITY MET`, or `PARITY MISSED` with the tasks `new` passed more often.
  Archon may cost more and take longer.
- **Failure digest**: per arm, why trials did not pass (timeout, spend
  allowance, review rounds exhausted, harness error, wrong result by share of
  checks passed, and so on). It is also written to `failure-digest.md` with no
  task names, so it can be passed on.
- `verdict.json` holds both products' verdicts and the parity per model for
  scripts.

A FAIL on either gate, or a parity miss, stops that product's release.

## Calibrating a new set

The generator loads its templates from the external suite. Give the new set
a name under the suite's release-set directory:

```sh
make bench-calibrate FREEZE=new-set
```

To include the recorded calibration from a previous external set, pass
`EXTRA='--carry=prior-set'`. See the [calibration guide](../docs/release-bench.md#calibrating-a-new-set)
for selection, pricing and arm options.
