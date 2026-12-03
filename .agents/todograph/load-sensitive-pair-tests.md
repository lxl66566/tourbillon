---
id: load-sensitive-pair-tests
description: "engine::pair real-spin tests fail under CPU load: verdicts collapse to Unchanged/Inconclusive"
status: done
priority: 2
type: task
tags: [testing]
assignee: lane-ab
created_at: 2026-12-02T18:42:30.708764443Z
updated_at: 2026-12-03T05:40:37.260954415Z
done_at: 2026-12-03T05:40:37.260954415Z
---
Two lib tests drive compare_arms/compare_arms_copies with real busy-spin bodies (60us vs 150us per call) and assert Verdict::Improved/Regressed:

- engine::pair::tests::compare_arms_probes_and_verdicts_real_bodies
- engine::pair::tests::compare_arms_copies_reports_per_copy_agreement

Repro: spawn ~40 CPU spinners, then cargo test. Scheduler preemption lands mid-sample on one arm of a pair, the measured ratio collapses toward parity, and the verdict flips to Unchanged/Inconclusive (observed: left: Unchanged, right: Improved). Quiet machines pass; a loaded CI box or a parallel build fails. The arms_cfg comment already acknowledges CI scheduler bursts.

Candidate fixes: longer spin bodies (ms scale) so preemption noise is relatively small; retry-once on verdict mismatch; or convert the verdict assertions to MockSource-driven tests and keep only probe plumbing on real bodies.

Current state: diagnosed, reproducible under load.
Next slice: pick a mitigation (body length vs retry vs mock split).