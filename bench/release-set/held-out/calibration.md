# Held-out release-set calibration

The pilot ran Haiku 5.5 with Claude Code 2.1.332
and GPT-6 Luna with codex-cli 0.172.0, both at low effort.
Trials used the release bench's native arms under `nice -n 10`, with at most
three workers, the usual per-arm allowances, and a 900-second trial timeout.

| Phase | Tasks | Claude native | Codex native | API-equivalent spend |
| --- | ---: | ---: | ---: | ---: |
| Initial screening | 20 | 18/20 (90%) | 8/20 (40%) | $0.2518 |
| Additional screening | 25 | 22/25 (88%) | 15/25 (60%) | $0.5871 |
| Extended screening | 14 | 12/14 (86%) | 5/14 (36%) | $0.4530 |
| Complex-task screening | 10 | 6/10 (60%) | 2/10 (20%) | $0.3774 |
| Frozen held-out confirmation | 20 | 19/20 (95%) | 8/20 (40%) | $0.3782 |

Total pilot spend was $2.0475 API-equivalent against a $10 cap. All 178
trials were counted and priced.

The selected 20 tasks scored 15/20 on Claude and 11/20 on Codex in screening.
Each task received one new trial per native arm on a fresh workspace for
confirmation. Selection used whole-task screening outcomes and excluded
overlapping problems. The tasks and checks were frozen before confirmation.
Each starter, reference and plausible wrong solution was graded twice offline.

The Claude confirmation rate of 95% exceeded the 70% target ceiling.
Use `ALLOW_OFF_TARGET=1` for a diagnostic release comparison.

Claude spend came from CLI receipts. Codex spend used the checked-in model
rates and observed session counters, with root counters matched to the CLI
terminal usage.

Agents changing runtime code must not read the held-out tasks, hidden
checks, reference solutions or task-level results.
