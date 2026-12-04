---
id: micro-pair-in-process-confirm
description: micro-pair confirmation redraw in-process (warm bodies, sampling-only cost); distinct confirm-in-process annotation grade
status: open
priority: 1
type: task
tags: [ab, statistics, rigor]
created_at: 2026-12-04T13:04:50.192784882Z
updated_at: 2026-12-04T13:04:50.192784882Z
---
Route 3, restores the noise/drift confirmation axis at zero spawn cost. A fresh process mainly resamples ASLR page offset and initial stack layout — axes the compiled copy sweep plus the per-draw env pad already sample; inter-arm relative layout is link-time fixed and no process resamples it. So a micro pair's confirmation draw can rerun the pair loop in-process: bodies already compiled and primed, cost is the sampling alone.

Honesty: the evidence grade differs from a fresh-process redraw; the outcome needs a distinct annotation (confirm in-process), separate from full confirmation and from skipped-for-cost, across table, JSON, and history schema.

Acceptance gate (from micro-pair-rigor-restore): accuracy validation (in-process redraws reproduce change verdicts at the confirmation tolerance; simulated single-draw flake survival rate drops toward the fresh-process path's) and performance validation (redraw cost bounded by the sampling floor, no worker spawn ceremony; a micro grid pass stays cheap).
