---
id: micro-pair-escalate-on-change
description: "micro pairs: change verdicts escalate to full ceremony (sweep + fresh-process confirmation); unchanged stays cheap"
status: open
priority: 2
type: task
tags: [ab, statistics, rigor]
created_at: 2026-12-04T13:04:50.181442689Z
updated_at: 2026-12-04T15:11:54.968713064Z
---
Route 1, smallest diff. Micro pair keeps the cheap first draw (unduplicated, fast); only an improved/regressed verdict escalates to the full ceremony: materialize the copy sweep and run the fresh-process confirmation redraw. Unchanged verdicts already get no confirmation today, so the risk asymmetry matches the existing semantics: false-change verdicts are the expensive errors.

Implementation is mostly wiring: the full-rigor path already exists behind explicit knobs; escalate reuses it, keyed on the first draw's verdict and the cost-adaptive classification.

Acceptance gate (from micro-pair-rigor-restore): performance validation on a micro pair grid (unchanged cells stay fast, the grid cost profile roughly unchanged) and accuracy validation (escalated change verdicts reproduce under the fresh-process redraw; simulated false-verdict rate no worse than the slice-scale path; unchanged-cell flake rate unchanged).

Premise changed (2026-12-04, after micro-pair-copy-pooling): the first draw is no longer unduplicated — micro pairs run the 8-copy sweep by default and the random-effects interval carries the spread, so "escalate to the sweep" is moot. What remains of this route is the fresh-process confirmation of a micro pair's change verdict, which overlaps micro-pair-in-process-confirm (zero spawn) and micro-pair-grid-batched-workers (fresh processes at grid scale); decide between them before picking this one.
