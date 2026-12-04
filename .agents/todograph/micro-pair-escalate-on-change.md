---
id: micro-pair-escalate-on-change
description: "micro pairs: change verdicts escalate to full ceremony (sweep + fresh-process confirmation); unchanged stays cheap"
status: cancelled
priority: 2
type: task
tags: [ab, statistics, rigor]
created_at: 2026-12-04T13:04:50.181442689Z
updated_at: 2026-12-04T20:10:33.694389853Z
---
Route 1, smallest diff. Micro pair keeps the cheap first draw (unduplicated, fast); only an improved/regressed verdict escalates to the full ceremony: materialize the copy sweep and run the fresh-process confirmation redraw. Unchanged verdicts already get no confirmation today, so the risk asymmetry matches the existing semantics: false-change verdicts are the expensive errors.

Implementation is mostly wiring: the full-rigor path already exists behind explicit knobs; escalate reuses it, keyed on the first draw's verdict and the cost-adaptive classification.

Acceptance gate (from micro-pair-rigor-restore): performance validation on a micro pair grid (unchanged cells stay fast, the grid cost profile roughly unchanged) and accuracy validation (escalated change verdicts reproduce under the fresh-process redraw; simulated false-verdict rate no worse than the slice-scale path; unchanged-cell flake rate unchanged).

Premise changed (2026-12-04, after micro-pair-copy-pooling): the first draw is no longer unduplicated — micro pairs run the 8-copy sweep by default and the random-effects interval carries the spread, so "escalate to the sweep" is moot. What remains of this route is the fresh-process confirmation of a micro pair's change verdict, which overlaps micro-pair-in-process-confirm (zero spawn) and micro-pair-grid-batched-workers (fresh processes at grid scale); decide between them before picking this one.
Released for cancellation: route 3 landed as 477ffc7; the escalate-on-change end state is the default flow (sweep by default, change-verdict confirmation, explicit knob for fresh-process).

## 2026-12-04 cancelled (r3-micro-decision, main @ 477ffc7)

Superseded by the default flow after route 3 landed. What the landed code already delivers:
- The 8-copy sweep runs by default (cli::DEFAULT_LAYOUT_COPIES = 8, applied in run_ab_pairs in lib.rs), so the old premise (a cheap unduplicated first draw) is gone; "escalate to the sweep" is moot.
- Escalate-on-change semantics are the shipped confirm_verdict rule (engine/confirm.rs): only Improved/Regressed verdicts get a confirmation redraw (DEFAULT_CONFIRM_DRAWS = 1); Unchanged/Inconclusive stand as measured at zero extra cost.
- The remaining scope (fresh-process confirmation of a micro pair's change verdict) was settled by micro-pair-in-process-confirm: confirm_draws_resolution (lib.rs) picks ConfirmPath::InProcess for cheap-and-micro pairs by default, an explicit knob (pair spec or --confirm-draws) forces the fresh-process redraw, and slice-scale pairs (pair_is_micro false) keep fresh workers by default. Verified by e2e micro_pair_grid_confirms_in_process_without_worker_spawns: the adaptive pass spawns zero workers for micro confirmations; the explicit-knob pair and the slice-scale pair pay the ceremony.

Nothing is left unimplemented that the default flow does not deliver. Grid-scale fresh-process spawn cost (explicit-knob grids) lives on in micro-pair-grid-batched-workers.