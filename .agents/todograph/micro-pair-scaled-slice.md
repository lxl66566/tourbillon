---
id: micro-pair-scaled-slice
description: shrink per-sample budget for cost-classified micro pairs; classification-derived, rides the fingerprint, not a user knob
status: done
priority: 1
type: task
tags: [ab, statistics, rigor]
created_at: 2026-12-04T13:04:50.204028957Z
updated_at: 2026-12-04T19:00:51.541201163Z
done_at: 2026-12-04T19:00:51.541201163Z
---
Route 5, cost removal at the root. The probe sizes one sample to the slice target regardless of body cost: a 10us body probes to iters around 500, a sample spans thousands of timer ticks, and precision is massively over-delivered. A cost-class-scaled per-sample budget (e.g. iters/8 for cheap-and-micro arms) scales the pair loop, the sweep, and any redraw down proportionally — ceremony stops dominating because the measurement itself shrinks.

Care points: this changes the measurement, not the analysis, so it must ride the probe-derived classification (part of the binary fingerprint path) rather than a user knob, and the too_fast and IQR floors (both resolution-scaled) must stay honest at the smaller iters; the slice floor (100us) bounds the shrink.

Acceptance gate (from micro-pair-rigor-restore): accuracy validation (coverage and too_fast/imprecise rates unchanged at the shrunk budget, fixed-seed simulation) and performance validation (micro pair wall cost reduction actually realized, no regression for slice-scale pairs).

Measured (2026-12-04): with the sweep on by default (8 copies) a micro pair's pair loop costs K x floor pairs x 2 samples, about 110 ms per pair at the default 5 ms slice and about 55 ms at 1 ms — sampling, no spawns — so the slice is now the dominant lever on micro-grid cost. This route scales it at the root.

Per pair, pair loop only (2026-12-04, e2e binary, e2e knobs): at 1 ms slice the sweep costs +9 ms (unchanged, 4 -> 8 pairs) and +25 ms (change, 4 -> 16 pairs) over the unduplicated loop, against +41 / +121 ms at 5 ms; the pair counts were identical at both slices, so no extra sampling showed at 1 ms. Stack order with change-verdict-strict-stop-at-one-pair-per-copy: micro change pair +121 -> +41 -> +8 ms.

Done (2026-12-05, lane-scaled-slice): micro pairs sample at a scaled per-sample budget - MICRO_SAMPLE_DIVISOR = 8, budget = slice/8 raised to the default-slice floor (1000 timer ticks) and capped at the slice, count = probe count scaled to the budget, rounded up, min 1. The confirmation redraw reads the scaled budget as its slice so worker probes land at the first draw's count.

Accuracy gate: engine/sim.rs micro_scaled_sample_budget_findings replays every cell (unduplicated delta 0/5/20 at precision 1% and 2%, and the K=8 placement grid sigma 0/3/10/30 x delta 0/5/20, 400 trials) through the production pair_loop at the full count (1000) and the shrunk count (125): verdict-or-reason flips 0 in every cell, identical verdict shares, mean pairs within 2%, CI coverage within 2 points. IQR floor scales with the count (0.020 -> 0.160 ns/iter), both far under the diffs' spread (~28 ns).

Performance gate (medians of 7, e2e test-profile binary at --slice 1ms --max-time 2s --precision 10 --noise-threshold 25, release example at the default 5 ms slice):
- e2e ab/asym (change, micro): copies=0 12.3 -> 5.4 ms, copies=8 37.0 -> 9.1 ms (cand_iters 157 -> 20)
- e2e ab/env (unchanged, micro): copies=0 12.4 -> 5.4 ms, copies=8 20.9 -> 7.1 ms (39 -> 5)
- release sum_styles (micro): copies=0 53.0 -> 17.9 ms, copies=8 592.2 -> 86.3 ms, 64 pairs, stays inconclusive (placement) (~6400 -> ~800)
- release sum_styles_state (micro): copies=0 52.0 -> 17.0 ms, copies=8 173.4 -> 32.4 ms (~1800 -> ~223)
- release sort_styles (slice-scale control): copies=0 112.6 -> 112.1 ms, copies=8 455.4 -> 437.3 ms, cand_iters unchanged at 42
No micro record reports too_fast or imprecise; verdicts identical to BEFORE on every cell.
