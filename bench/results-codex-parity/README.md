# Codex parity: native `codex exec` vs Aether on Luna

Aggregate result of one run of the release bench's native rule
([docs/release-bench.md](../../docs/release-bench.md)). It holds no task
content.

- **Arms:** `luna/native` (`codex exec`) and `luna/new` (one Aether agent on
  the `codex` provider), both GPT-6 Luna at low effort.
- **Candidate:** Aether 1.4.4 build of `next` with the engine-input change
  (pull request 480) merged locally.
- **Set:** release set v3 (20 tasks), 11 repeats, 900 s timeout, 3 trials at
  once, one run, blocks interleaved task by task.
- **Environment:** started with `env -i`; no `CLAUDE*`, `CODEX*`, `ARCHON_*`
  or `AETHER_*` variable of the launching session reached a trial (checked by
  name on a native and an Aether trial).

## Verdict: PASS

| | Native | Aether |
|---|---:|---:|
| Passed (220 paired trials) | 86 (39%) | 92 (42%) |
| Timeouts | 0 | 0 |
| Wrong answers | 134 | 126 |
| Run ended in error, workspace graded | 0 | 2 |
| Median time | 130 s | 201 s |
| Tool calls, median (mean) | 19 (20.8) | 29.5 (31.0) |
| Median input tokens (cache share) | 529k (95.0%) | 920k (95.7%) |
| Median output tokens | 5.6k | 9.1k |
| Cost per trial (API-equivalent) | $0.011 | $0.019 |

- Paired difference (Aether - native): **+2.7 points**, one-sided 95% lower
  bound **-4.1** (bootstrap over tasks; the rule needs all planned trials
  paired, at least 200 pairs, and a bound above -10). McNemar: native-only
  46, Aether-only 52, p = 0.61.
- The two Aether error trials were a harness observation error and a stop by
  Aether's 4M-token budget; a third trial passed despite the same stop.
- Aether is not less accurate than native here. It is slower and dearer:
  about 1.5x the time and tool calls, 1.7x the input tokens, 1.7x the cost.
- Tool calls count every non-message item (native) or tool request (Aether),
  so the two are close, not identical, measures.
