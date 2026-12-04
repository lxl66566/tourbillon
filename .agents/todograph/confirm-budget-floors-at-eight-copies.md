---
id: confirm-budget-floors-at-eight-copies
description: "confirmation budget floors double at the default 8 copies: one draw projects >= 336 ms, two never fit a quarter of a 2 s cap; re-measure the per-copy spawn cost"
status: open
priority: 2
type: task
tags: [ab, rigor, cost]
created_at: 2026-12-04T15:12:05.374271446Z
updated_at: 2026-12-04T15:12:05.374271446Z
---
The floors were calibrated at 4 copies. At the default of 8 a single confirmation draw projects first_cost + 240 ms spawn + 96 ms probe, so under --max-time 4s only a first draw under 664 ms confirms and under 2s the limit is 164 ms; expensive pairs lose their confirmation more often than before. Measure the actual spawn-plus-probe cost per copy on this machine and CI, then recalibrate SPAWN_FLOOR_NS or scale the budget divisor with the copy count.