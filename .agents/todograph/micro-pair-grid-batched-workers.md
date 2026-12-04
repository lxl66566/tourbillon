---
id: micro-pair-grid-batched-workers
description: one worker pair redraws the whole micro grid; multi-pair worker protocol collapses per-pair spawn cost to per-grid
status: open
priority: 2
type: task
tags: [ab, statistics, rigor]
created_at: 2026-12-04T13:04:50.198275013Z
updated_at: 2026-12-04T13:04:50.198275013Z
---
Route 4, the only route that keeps fresh-process confirmation affordable for large grids. Per-pair ceremony bills per process pair; batch it instead — one worker pair redraws every pair in the micro grid, then a second pass redraws again, each pair getting two fresh-process draws with spawn cost collapsing from O(2N) to O(4). The motivating case (a dozen-plus-second grid pass) comes back with full rigor.

Cost: the worker protocol today carries one pair per spawn (probe feeds classification and the pair loop directly); a multi-pair protocol must re-probe or reuse probes per pair inside the worker and keep the interleaving per pair intact. Largest engineering scope of the five routes; defer until routes 1-3 prove insufficient.

Acceptance gate (from micro-pair-rigor-restore): performance validation (grid pass wall time vs the per-pair ceremony baseline; spawn share of total) and accuracy validation (per-pair verdicts within the fresh-process confirmation tolerance across the batched and per-pair paths on a real grid).
