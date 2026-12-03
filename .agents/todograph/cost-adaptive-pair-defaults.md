---
id: cost-adaptive-pair-defaults
description: "cost-adaptive pair defaults: cheap/micro pairs drop copies and skip confirmation; explicit per-pair/CLI values override"
status: done
priority: 1
type: task
tags: [ab, statistics, rigor]
assignee: lane-ab
created_at: 2026-12-03T04:36:00.185310936Z
updated_at: 2026-12-03T05:40:37.259926725Z
done_at: 2026-12-03T05:40:37.259926725Z
---
Settled in pair-micro-budget (2026-12-03 maintainer verdict). Fixed-cost sources to make adaptive (see the accounting there): slice-scale sampling cost, MIN_CHANGE_PAIRS_PER_COPY gating, and the confirm redraw (8 spawns + 8 re-probes + a second pair loop for 4 copies) dominate micro pairs.

Design constraints:
- Trigger signal: probe/first-draw cost estimate (both arms probe before the pair loop; the estimate is free). Classification cheap-and-micro vs expensive, calibrated so sub-slice draws scale down and slice-scale draws keep today's rigor.
- Effective knob order: per-pair AbPairSpec layout_copies > explicit CLI flag > adaptive default. Never silently adjust an explicit value. A per-pair confirm-draws knob on AbPairSpec is the natural companion here (candidate named in min-samples-knob's shared-rigor note).
- Confirmation skip must still be honest: a change verdict settling without confirmation on a micro pair is a lower-rigor verdict and the report must say so (surface mirrors layout_copies/copy_pcts in AbOutcome: effective copies, confirm-skipped-for-cost annotation). --confirm-draws already reports 0 as disabled; the adaptive skip needs its own distinct annotation, not a silent None.
- Knobs are analysis-only today (never hashed into config_hash) and pairs never resume, so the adaptive scheme needs no config_hash work.
- Inconclusive-rate sanity: the adaptive scheme should not merely trim ceremony — fewer copies also remove the copy-agreement collapse mode that produced the high inconclusive rate on micro pairs. Verify on a micro pair grid (the AbsoluteX feedback case: a dozen-plus seconds per pass should drop substantially).