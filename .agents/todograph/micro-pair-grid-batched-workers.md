---
id: micro-pair-grid-batched-workers
description: one worker pair redraws the whole micro grid; multi-pair worker protocol collapses per-pair spawn cost to per-grid
status: open
priority: 1
type: task
tags: [ab, statistics, rigor]
created_at: 2026-12-04T13:04:50.198275013Z
updated_at: 2026-12-04T20:10:36.25532084Z
---
Route 4, the only route that keeps fresh-process confirmation affordable for large grids. Per-pair ceremony bills per process pair; batch it instead — one worker pair redraws every pair in the micro grid, then a second pass redraws again, each pair getting two fresh-process draws with spawn cost collapsing from O(2N) to O(4). The motivating case (a dozen-plus-second grid pass) comes back with full rigor.

Cost: the worker protocol today carries one pair per spawn (probe feeds classification and the pair loop directly); a multi-pair protocol must re-probe or reuse probes per pair inside the worker and keep the interleaving per pair intact. Largest engineering scope of the five routes; defer until routes 1-3 prove insufficient.

Acceptance gate (from micro-pair-rigor-restore): performance validation (grid pass wall time vs the per-pair ceremony baseline; spawn share of total) and accuracy validation (per-pair verdicts within the fresh-process confirmation tolerance across the batched and per-pair paths on a real grid).


## 2026-12-04 re-scoped after 477ffc7 (r3-micro-decision)

New premise: the default micro confirmation is in-process (confirm_draws_resolution in lib.rs, ConfirmPath::InProcess for cheap-and-micro pairs), so a default micro grid pass settles its change verdicts with zero worker spawns (e2e micro_pair_grid_confirms_in_process_without_worker_spawns). The per-pair spawn cost this route existed to collapse is gone from the default flow.

Narrowed motivation: fresh-process redraws remain only when an explicit knob (pair spec or --confirm-draws) forces ConfirmPath::FreshProcess on a micro grid — where the ceremony is again O(2*copies*N) spawns and the grid-batched protocol keeps its value — and for slice-scale pairs, whose full-slice measurement dwarfs the spawn floor (SPAWN_FLOOR_NS in engine/confirm.rs), so batching buys little there.

Recommendation: keep open at priority 1 (was 2). Build only when real usage of forced fresh-process micro grids shows the spawn share dominating the grid pass; the in-process default removed the broad case.Re-scoped and left open at priority 1: in-process confirm (477ffc7) removed the default-flow spawn cost; motivation narrowed to explicit-knob micro grids. No work in flight.