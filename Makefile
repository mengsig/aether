.PHONY: pr-test release-test ci ci-checks fmt fmt-check lint doc test build install bench-release bench-calibrate bench-memory
# Two test tiers (docs/ci.md#test-tiers). `pr-test` is what every change and merge into
# next runs: lint plus the fast unit tests. `release-test` is the full loop, run before a
# release (next into main); `ci` is its old name. Both use scripts/ci_slot.sh's host policy.
pr-test:      ; sh scripts/ci_slot.sh ./scripts/ci.sh lint fast
release-test: ; sh scripts/ci_slot.sh ./scripts/ci.sh
ci:           release-test
# `ci-checks` runs the release tier without a slot.
ci-checks: ; ./scripts/ci.sh
fmt:     ; cargo fmt --all
fmt-check: ; cargo fmt --all --check
lint:    ; cargo clippy --workspace --all-targets -- -D warnings
doc:     ; cargo doc --workspace --no-deps
test:    ; ./scripts/ci.sh fast
build:   ; cargo build --release -p aether
install: ; cargo install --path crates/aether --locked

# Release benchmark (docs/release-bench.md): run it only before a release, never in CI.
# OLD is the last release's aether binary; NEW defaults to this tree's release build.
# ALLOW_OFF_TARGET=1 runs a set whose calibration missed its targets; its verdict is
# then at best INCONCLUSIVE.
PYTHON   ?= python3
NEW      ?= $(or $(CARGO_TARGET_DIR),target)/release/aether
SET      ?= bench/release-set/v2
# ARCHON_OLD / ARCHON_NEW (ARCHON_BIN is ARCHON_NEW's old name) add the archon-old / archon-new arms,
# each over its own side's aether, so one run gates both an Aether and an Archon release.
# REPEATS 2 gives v2 220 trials per arm; a complete native comparison FAILs under 200 pairs.
# JOBS and LOAD_MAX default to the host's size (release_bench_host.py).
ARMS     ?= all
BUDGET   ?= 40
REPEATS  ?= 2
COUNT    ?= 200
ARCHON_NEW ?= $(ARCHON_BIN)
POOL_FLAGS = $(if $(JOBS),--jobs $(JOBS)) $(if $(LOAD_MAX),--load-max $(LOAD_MAX))
BENCH_FLAGS = $(POOL_FLAGS) --budget $(BUDGET) --repeats $(REPEATS) \
	$(if $(ALLOW_OFF_TARGET),--allow-off-target) $(if $(EARLY_STOP),--early-stop)
ARCHON_FLAGS = $(if $(ARCHON_OLD),--archon-old "$(ARCHON_OLD)") $(if $(ARCHON_NEW),--archon-new "$(ARCHON_NEW)") \
	$(if $(ARCHON_PIPELINE),--archon-pipeline $(ARCHON_PIPELINE)) $(if $(ARCHON_REVIEW),--archon-review $(ARCHON_REVIEW))

bench-release:
	$(if $(OLD),,$(error set OLD to the previous release's aether binary))
	$(PYTHON) evals/release_bench.py run --set "$(SET)" --old "$(OLD)" --new "$(NEW)" --arms "$(ARMS)" \
		$(BENCH_FLAGS) $(ARCHON_FLAGS) $(EXTRA)

bench-calibrate:
	$(if $(FREEZE),,$(error set FREEZE to the new set's directory, such as bench/release-set/v3))
	$(PYTHON) evals/release_bench.py calibrate --count $(COUNT) --price-binary "$(NEW)" --freeze "$(FREEZE)" \
		$(POOL_FLAGS) --budget $(or $(CAL_BUDGET),25) --repeats $(or $(CAL_REPEATS),3) \
		$(if $(TEMPLATES),--templates "$(TEMPLATES)") $(if $(ACCEPT_OFF_TARGET),--accept-off-target) $(EXTRA)

# Memory benchmark (docs/memory/BASELINE.md): deterministic, no model calls. Fails
# when the deterministic metrics differ from bench/memory-set/v1/baseline.json.
bench-memory:
	$(PYTHON) evals/memory_bench.py run --check $(EXTRA)
