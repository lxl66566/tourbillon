---
id: micro-pair-rigor-restore
description: "micro pairs settle single-draw unswept verdicts; routes: escalate-on-change, random-effects copy pooling, in-process confirmation"
status: done
priority: 1
type: decision
tags: [ab, statistics, rigor]
created_at: 2026-12-04T10:17:32.695189368Z
updated_at: 2026-12-04T13:04:39.766848499Z
done_at: 2026-12-04T13:04:39.766848499Z
---
Cost-adaptive pair defaults (cost-adaptive-pair-defaults) disarmed micro pairs completely: unduplicated sweep, no confirmation. The verdict is placement-lucky and single-draw; it is the easiest verdict class to overturn.

Cost accounting shows the surgery bundled two different costs: the in-process copy sweep is cheap (compiled copies, K x floor pairs), while the confirmation redraw is expensive (per-copy worker spawns + re-probes). Unduplication sacrificed the cheap rigor to avoid the expensive one, and the other half of the motivation was the settle_copies veto collapsing tiny effects into inconclusive (placement) — a rule problem blamed on the sweep.

Candidate routes (combinable):
- Escalate-on-change: keep the cheap first draw; only improved/regressed verdicts escalate to full ceremony (sweep + fresh-process confirmation). Unchanged verdicts already get no confirmation today, so the asymmetry matches the risk. Smallest diff: the full-rigor path exists behind explicit knobs.
- Random-effects copy pooling: replace the settle_copies binary veto with a pooled diff CI inflated by between-copy spread. Tiny effects get honest wide CIs instead of inconclusive (placement); the sweep can then stay on by default for micro pairs. K-1 dof means few copies give wide intervals; micro sweeps are cheap, so copies can go up.
- In-process confirmation: micro-pair redraw inside the process (bodies warm, cost is sampling only). Fresh processes mainly resample ASLR page offset and stack, largely covered by the compiled sweep + env pad; inter-arm relative layout is link-time fixed and no process resamples it. Needs a distinct annotation grade (confirm in-process) per the honesty principle.
- Grid-batched workers: one worker pair redraws the whole micro grid, twice; per-pair spawn cost collapses O(2N) -> O(4). Requires a multi-pair worker protocol; the only route that keeps fresh-process confirmation affordable.
- Cost-class-scaled slice: a 10us body probed to iters ~ 500 has massively over-precise samples; cutting the per-sample budget for micro pairs scales sweep + redraw cost down at the root. Measurement change: must ride the fingerprint-derived classification, not a user knob.

Invariant for any route: a micro-pair verdict should not be easier to overturn than a slice-scale one.
-