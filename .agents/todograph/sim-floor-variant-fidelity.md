---
id: sim-floor-variant-fidelity
description: sim.rs Floor(n) replay gates the whole checkpoint block, so its stop schedule diverges from the shipped floor rule; floor coverage numbers are unreliable
status: done
priority: 1
type: task
tags: [review]
assignee: lane-engine
created_at: 2026-12-03T06:16:01.434663619Z
updated_at: 2026-12-03T06:43:52.081347467Z
done_at: 2026-12-03T06:43:52.081347467Z
---

## 2026-12-03 diff review (origin/main..main)

`replay_solo`'s `SoloVariant::Floor(n)` gates the whole checkpoint block via `checks_at`, so `next_check` stops doubling until the floor: Floor(16) checks at 16, 20, 24, 32..., Floor(8) adds a spurious check at 12. The shipped rule (`solo::run`) keeps the doubling schedule (4, 8, 16, 32, ...) and gates only the stop itself with `ns.len() >= cfg.min_samples`. A body whose precision is first met at 17-31 samples stops at 20/24 in the replay but at 32 in production, so the floor coverage cells measure a rule the harness does not ship.

The parity test (`solo_replay_matches_the_production_loop`) covers only `SoloVariant::Shipped`, so the drift is invisible to it.

Fix: drop `SoloVariant::Floor`/`checks_at` and replay floors via `sim_cfg` with `min_samples` set and `SoloVariant::Shipped`; the replay then rides the production gate and parity extends to the floor numbers. Re-derive the floor findings quoted in commit fc47eac ("+8.6 points at zero sample cost") after the fix.
