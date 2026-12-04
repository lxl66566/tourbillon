---
id: change-verdict-strict-stop-at-one-pair-per-copy
description: "change verdict: stop at one pair per copy when a 99.9% interval agrees, two pairs at 95% as today; decisive pairs settle at 8 pairs instead of 16 at K=8"
status: done
priority: 1
type: task
tags: [ab, statistics, rigor, cost]
created_at: 2026-12-04T18:22:54.478867597Z
updated_at: 2026-12-04T18:51:16.851779278Z
done_at: 2026-12-04T18:51:16.851779278Z
---
The change verdict waits for MIN_CHANGE_PAIRS_PER_COPY = 2 (16 pairs at K = 8), a floor carried over from the per-copy percent rule. At one pair per copy the loop already computes a valid interval (the one-sample t on the K copy diffs, dof K - 1); only the floor blocks the stop. Dropping the floor to 1 outright raised the quiet-cell false-change rate by 0.5-1 pp in simulation (the 8-observation interval is narrower than the 16-pair random-effects one), so gate it: at one pair per copy the change verdict stops only when a 99.9% interval over the same estimate yields the same verdict; from two pairs per copy the 95% interval decides as today.

Simulation (duplicated_placement_findings, 2000 trials, K = 8, 1000 ns baseline, delta 0 / 5 / 200 ns): quiet cells (sigma 0-30, delta 0 or 5) changed shares identical to the baseline within noise (0.0 / 0.2 / 0.1 / 0.1 / 0.1 / 0.5 / 1.1 / 1.6% against 0.0 / 0.2 / 0.0 / 0.1 / 0.1 / 0.5 / 1.1 / 1.5%); the decisive delta = 200 ns cells settle changed in 100% of trials at a mean of 8 pairs instead of 16, at every sigma. Add the delta = 200 cells and their assertions to the test when landing.

Cost today (5 ms slice, pair loop only): a decisive pair samples 16 pairs where 8 would do, 80 ms per draw: sort_styles 195 ms, ab/mut 302 ms, and with the confirmation redraw both draws shrink (sort_styles 462 ms). Stack with micro-pair-scaled-slice: micro change pair +121 ms -> +41 ms -> +8 ms over the unduplicated loop.
Landed: the change arm of the pair loop stops at one pair per copy when the same kept pairs at max(confidence, 99.9%) yield the same change, otherwise at two pairs per copy as before. The delta = 200 cells are asserted in duplicated_placement_findings (changed >= 99%, mean pairs <= 8 per sigma); full lib suite and e2e pass on the landing tree.
