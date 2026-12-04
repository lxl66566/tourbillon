---
id: placement-stop-floor-six-pairs-per-copy
description: "placement stop floor 8 -> 6 pairs per copy (the middle of 8 and 4): 48 instead of 64 pairs at K=8; gate on quiet-cell false placement under 0.5% at 2000 trials"
status: open
priority: 2
type: task
tags: [ab, statistics, rigor, cost]
created_at: 2026-12-04T18:22:54.485042083Z
updated_at: 2026-12-04T20:15:56.331208089Z
---
The placement stop waits for PLACEMENT_MIN_PAIRS_PER_COPY = 8 pairs (64 pairs at K = 8, 640 ms of sampling at the 5 ms slice) so a copy whose few pairs happen to land together is not read as spread the converged interval carries for good. That floor is the whole worst-case cost of a placement-sensitive pair (sum_styles: 774 ms against 116 ms for the unduplicated loop).

Simulation (duplicated_placement_findings, 400 trials, K = 8) at 4 pairs per copy: the placement cells settle at a mean of 54 pairs instead of 76, but quiet-cell false placement rises from 0.1-0.4% to 1.2-1.8% (sigma 0 / 3, delta 0 / 5), because a within-copy variance read off 16 dof can sit low by chance and inflate Q. Take the middle, 6 pairs per copy (48 pairs, -160 ms at 5 ms). Before landing, re-run the simulation at 2000 trials and accept when the quiet-cell false placement stays under 0.5% at K = 8; if it does not, scale the heterogeneity level with the pairs per copy instead of lowering the floor. Explicit low copy counts are a separate bar (low-copy-count-placement-false-positives).
Gate result (2000 trials, K = 8, 1000 ns baseline, PLACEMENT_MIN_PAIRS_PER_COPY = 6 with the floor's exact count inserted as its own check point ahead of the doubling ladder): quiet-cell false placement at sigma 0 / delta 0: 0.4%, sigma 0 / delta 5: 0.5%, sigma 3 / delta 0: 0.9%, sigma 3 / delta 5: 5.1% (0.1 / 0.1 / 0.4 / 4.3% at the current floor of eight). The acceptance bar of 0.5% fails on every quiet cell, so the floor stays at eight pairs per copy. The placement cells' mean pairs fell as expected (sigma 30: 76 -> 65 at delta 0, 75 -> 65 at delta 5, 67 -> 58 at delta 20; sigma 10: 285 -> 280, 356 -> 341, 170 -> 166), a smaller saving than the floor gap because most trials keep sampling past the floor until the copies demonstrably disagree. Next route, per the plan above: scale the heterogeneity level with the pairs per copy instead of lowering the floor.
Lane r3-placement aborted: the model provider (tokenhub-eu/GLM-5.3) repeatedly drops the connection mid-generation (UND_ERR_SOCKET, 3 attempts each); no code changes were made. Next slice: unchanged — implement the heterogeneity-level scaling with K (see body), acceptance clarified as: no K=8 cell regresses its baseline (0.1/0.1/0.4/4.3%), bring every K=4 cell to the same order as K=8.