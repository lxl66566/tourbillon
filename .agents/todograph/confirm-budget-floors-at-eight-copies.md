---
id: confirm-budget-floors-at-eight-copies
description: "confirmation budget floors double at the default 8 copies: one draw projects >= 336 ms, two never fit a quarter of a 2 s cap; re-measure the per-copy spawn cost"
status: open
priority: 2
type: task
tags: [ab, rigor, cost]
created_at: 2026-12-04T15:12:05.374271446Z
updated_at: 2026-12-04T18:22:54.490842086Z
---
The floors were calibrated at 4 copies. At the default of 8 a single confirmation draw projects first_cost + 240 ms spawn + 96 ms probe, so under --max-time 4s only a first draw under 664 ms confirms and under 2s the limit is 164 ms; expensive pairs lose their confirmation more often than before. Measure the actual spawn-plus-probe cost per copy on this machine and CI, then recalibrate SPAWN_FLOOR_NS or scale the budget divisor with the copy count.
Measured (2026-12-04, e2e binary, 1 ms slice): the 8 extra worker pairs of a K = 8 redraw over K = 4 cost about 50 ms in total, about 6 ms per copy for spawn plus probe, against the 30 ms + 6 x 2 x slice = 42 ms the budget projects at 1 ms (90 ms at the default 5 ms); the floors are about an order of magnitude conservative on this machine. Consequence at the default 5 ms slice: one draw projects first_cost + 720 ms, so under --max-time 2s no pair confirms at all (ab/mut: K = 4 confirmed in 355 ms, K = 8 skipped in 305 ms), and a body around 100 ms per iteration reaches the budget with its 16-pair first draw alone.

Three tiers, in order of change size: (1) re-measure the per-copy spawn plus probe cost here and on CI and recalibrate SPAWN_FLOOR_NS / PROBE_FLOOR_SLICES; (2) hand the first draw's probed iteration counts to the redraw workers so they prime once instead of running the probe sequence, which removes the probe floor from both the projection and the real cost (the probe costs about 2 slices per arm per copy today); (3) one worker per copy serving both arms, as the in-process first draw does, halving the spawns from 2K to K.
