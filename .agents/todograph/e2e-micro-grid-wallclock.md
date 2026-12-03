---
id: e2e-micro-grid-wallclock
description: "micro_pair_grid e2e asserts adaptive<forced raw wall time: flaky-prone and weak (second run resumes solo arms); make the cost signal structural"
status: done
priority: 2
type: task
tags: [review]
assignee: lane-surface
created_at: 2026-12-03T06:16:20.336773979Z
updated_at: 2026-12-03T06:42:40.536248864Z
done_at: 2026-12-03T06:42:40.536248864Z
---

Diff review (surface lane): `micro_pair_grid_drops_the_fixed_ceremony` (tests/e2e.rs) ends with `adaptive_elapsed < forced_elapsed` on raw wall time of two child-run invocations on a shared CI runner. Flaky-prone (scheduler hiccup fails it, no retry) and weak: the adaptive run goes second, inheriting warm page cache plus resumed solo arms (pairs never resume), so it can pass even if the ceremony drop were worthless. The structural assertions (unduplicated records, `skipped-for-cost`, no `placement`) already pin the behavior.

Replace the wall-time comparison with a structural cost signal (e.g. worker-spawn count), or drop it.
