---
id: micro-pair-in-process-confirm
description: micro-pair confirmation redraw in-process (warm bodies, sampling-only cost); distinct confirm-in-process annotation grade
status: done
priority: 1
type: task
tags: [ab, statistics, rigor]
assignee: r2-confirm
created_at: 2026-12-04T13:04:50.192784882Z
updated_at: 2026-12-04T20:09:24.351393353Z
done_at: 2026-12-04T20:09:24.351393353Z
---
Route 3, restores the noise/drift confirmation axis at zero spawn cost. A fresh process mainly resamples ASLR page offset and initial stack layout — axes the compiled copy sweep plus the per-draw env pad already sample; inter-arm relative layout is link-time fixed and no process resamples it. So a micro pair's confirmation draw can rerun the pair loop in-process: bodies already compiled and primed, cost is the sampling alone.

Honesty: the evidence grade differs from a fresh-process redraw; the outcome needs a distinct annotation (confirm in-process), separate from full confirmation and from skipped-for-cost, across table, JSON, and history schema.

Acceptance gate (from micro-pair-rigor-restore): accuracy validation (in-process redraws reproduce change verdicts at the confirmation tolerance; simulated single-draw flake survival rate drops toward the fresh-process path's) and performance validation (redraw cost bounded by the sampling floor, no worker spawn ceremony; a micro grid pass stays cheap).


## 2026-12-04 done (r2-confirm, lane/r2-confirm @ 477ffc7)

Landed as one commit. Resolution: an explicit knob (pair spec, CLI flag) still asks for the fresh-process redraw; the default confirms a cheap-and-micro pair in-process over freshly built bodies of the same compiled copies (no spawn floor in the budget gate), any other pair in fresh workers. Grade: Confirmation::ConfirmedInProcess/UnconfirmedInProcess, table annotation `(confirm in-process)` + footnote, JSON/history statuses `confirmed-in-process`/`unconfirmed-in-process` (additive, schema stays v1). SkippedForCost is no longer produced; the variant, parse arm, and rendering stay for records that carry it.

Gates: accuracy via engine/sim.rs `micro_in_process_confirmation_findings` (8-copy grid: true 20% effect reproduces 100% both paths at every spread; false changes <=0.8% first-draw rate and settled by both; unduplicated pure-noise flakes survive 0% in-process vs 0% fresh at delta 0 and 2.5% vs 2.5% at delta 5; the single-copy spread cells print the unguarded regime where the in-process grade lags, 80-94% vs 13-26%). Performance via e2e `micro_pair_grid_confirms_in_process_without_worker_spawns`: the adaptive micro grid pass spawns zero workers for micro confirmations (only the explicit-knob pair and the slice-scale pair pay the ceremony), so no cargo bench run was needed. Full workspace tests, clippy -D warnings, fmt, tombi all clean.

Open: DESIGN.md sections 5.3/7 describe the old skip and were left alone (DESIGN.md is already not maintained in lockstep, e.g. its Confirmation enum listing predates SkippedForCost); README en/zh and the skills were updated.