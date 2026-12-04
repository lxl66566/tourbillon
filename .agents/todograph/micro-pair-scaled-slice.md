---
id: micro-pair-scaled-slice
description: shrink per-sample budget for cost-classified micro pairs; classification-derived, rides the fingerprint, not a user knob
status: open
priority: 1
type: task
tags: [ab, statistics, rigor]
created_at: 2026-12-04T13:04:50.204028957Z
updated_at: 2026-12-04T15:11:54.975061703Z
---
Route 5, cost removal at the root. The probe sizes one sample to the slice target regardless of body cost: a 10us body probes to iters around 500, a sample spans thousands of timer ticks, and precision is massively over-delivered. A cost-class-scaled per-sample budget (e.g. iters/8 for cheap-and-micro arms) scales the pair loop, the sweep, and any redraw down proportionally — ceremony stops dominating because the measurement itself shrinks.

Care points: this changes the measurement, not the analysis, so it must ride the probe-derived classification (part of the binary fingerprint path) rather than a user knob, and the too_fast and IQR floors (both resolution-scaled) must stay honest at the smaller iters; the slice floor (100us) bounds the shrink.

Acceptance gate (from micro-pair-rigor-restore): accuracy validation (coverage and too_fast/imprecise rates unchanged at the shrunk budget, fixed-seed simulation) and performance validation (micro pair wall cost reduction actually realized, no regression for slice-scale pairs).

Measured (2026-12-04): with the sweep on by default (8 copies) a micro pair's pair loop costs K x floor pairs x 2 samples, about 110 ms per pair at the default 5 ms slice and about 55 ms at 1 ms — sampling, no spawns — so the slice is now the dominant lever on micro-grid cost. This route scales it at the root.
