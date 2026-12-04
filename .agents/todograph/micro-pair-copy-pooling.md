---
id: micro-pair-copy-pooling
description: replace settle_copies veto with pooled diff CI inflated by between-copy spread; restore sweep default for micro pairs
status: done
priority: 1
type: task
tags: [ab, statistics, rigor]
assignee: pi-main
created_at: 2026-12-04T13:04:50.187211451Z
updated_at: 2026-12-04T15:11:54.989861255Z
done_at: 2026-12-04T15:11:54.989861255Z
---
Route 2, statistically principled fix of the rule misjudged as a sweep problem. settle_copies downgrades a change verdict to inconclusive (placement) whenever one copy's CI excludes the pooled diff beyond the confirmation tolerance — on tiny effects that fires almost always, which motivated unduplication. Replace the binary veto with a random-effects pooled diff CI: per-copy diff means contribute between-copy spread to the interval (variance inflation), so a tiny real effect gets an honest wider CI and settles unchanged when placement noise exceeds it — the question the user actually asks.

Consequences: the sweep no longer hurts micro pairs, so the unduplicated default can revert (sweep stays on at all cost classes); micro sweeps are cheap, so the default copy count can rise to counter the K-1 dof width (K=4 leaves 3 dof between-copy).

Acceptance gate (from micro-pair-rigor-restore): accuracy validation first — fixed-seed simulation in engine/sim.rs across placement-effect magnitudes (tiny real effect must settle improved/unchanged honestly, not inconclusive; large placement-only effect must not settle changed) plus a real micro pair grid (the historical inconclusive (placement) collapse must not recur); performance validation second (sweep floor pairs must not push a micro pair back toward ceremony-dominated cost).

## Landed (2026-12-04)

`settle_copies` removed. `engine/stats.rs`: `random_effects_interval` (DerSimonian-Laird over per-copy diff means, Student-t on K-1, heterogeneity statistic Q) and `heterogeneous(q, k)` (0.1% chi-square criticals for df 1..7). `engine/pair.rs`: `PairLog`/`DiffEstimate`; `estimate_kept` pools the per-copy means with the within-copy variance pooled over the copies (per-copy two-pair variances collapsed the interval at random, 4% false-change in simulation), Tukey trim centered on each copy's own mean, `placement_limited` early stop (heterogeneity at 0.1%, within-copy variance share under 20%, converged interval straddling the band, 8 pairs per copy). `DEFAULT_LAYOUT_COPIES` 4 -> 8; micro pairs run the sweep at every cost class; the confirmation's cost-adaptive skip stays.

Validation. Simulation `duplicated_placement_findings` (400 trials x placement sigma {0, 3, 10, 30 ns} x real delta {0, 5, 20 ns} at a 1000 ns baseline): K=8 placement-only false-change at most 1.2%, false placement at most 0.2%, sigma 30 / delta 5 settles unchanged in 95.5% on 134 pairs mean; K=4 for comparison: false placement 3.5-35%, 223 pairs mean. Real grid (e2e bench binary, 6 micro pairs, default knobs): verdicts identical at K=0/4/8, no placement inconclusive, change verdicts at 16 pairs, unchanged at 8-32. Cost: the sweep adds about 110 ms per micro pair at the default 5 ms slice (6-pair grid 0.64 s -> 1.3 s, sampling only, no spawns), about 55 ms at 1 ms.

Side effects: the confirmation budget floors (30 ms spawn + 6 slices probe per copy) double at K=8, so two draws never fit a quarter of a 2 s cap; the e2e tests that force confirmation pass `--max-time 4s`.
