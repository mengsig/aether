.PHONY: ci ci-checks fmt lint test build install bench-release bench-calibrate bench-memory
# `ci` holds one of the host-wide CI slots (scripts/ci_slot.sh, CI_HOST_SLOTS,
# default 1) while scripts/ci.sh runs; `ci-checks` runs it without one.
ci:      ; sh scripts/ci_slot.sh ./scripts/ci.sh
ci-checks: ; ./scripts/ci.sh
fmt:     ; cargo fmt --all
lint:    ; cargo clippy --workspace --all-targets -- -D warnings
test:    ; cargo test --workspace
build:   ; cargo build --release -p aether
install: ; cargo install --path crates/aether --locked

# Release benchmark (docs/release-bench.md): run it only before a release, never in CI.
# OLD is the last release's aether binary; NEW defaults to this tree's release build.
# ALLOW_OFF_TARGET=1 runs a set whose calibration missed its targets; its verdict is
# then at best INCONCLUSIVE.
PYTHON   ?= python3
NEW      ?= $(or $(CARGO_TARGET_DIR),target)/release/aether
SET      ?= v2
export AETHER_BENCH_SUITE_DIR
require_suite = $(if $(strip $(AETHER_BENCH_SUITE_DIR)),,$(error set AETHER_BENCH_SUITE_DIR to the external benchmark suite directory))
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
	$(require_suite)
	$(if $(OLD),,$(error set OLD to the previous release's aether binary))
	$(PYTHON) evals/release_bench.py run --set "$(SET)" --old "$(OLD)" --new "$(NEW)" --arms "$(ARMS)" \
		$(BENCH_FLAGS) $(ARCHON_FLAGS) $(EXTRA)

bench-calibrate:
	$(require_suite)
	$(if $(FREEZE),,$(error set FREEZE to the the name of the new external set))
	$(PYTHON) evals/release_bench.py calibrate --count $(COUNT) --price-binary "$(NEW)" --freeze "$(FREEZE)" \
		$(POOL_FLAGS) --budget $(or $(CAL_BUDGET),25) --repeats $(or $(CAL_REPEATS),3) \
		$(if $(TEMPLATES),--templates "$(TEMPLATES)") $(if $(ACCEPT_OFF_TARGET),--accept-off-target) $(EXTRA)

# Memory benchmark (docs/memory/BASELINE.md): deterministic, no model calls. Fails
# when the deterministic metrics differ from the external memory baseline.
bench-memory:
	$(require_suite)
	$(PYTHON) evals/memory_bench.py run --check $(EXTRA)
