---
id: worker-env-size-jitter
description: "Randomize env size on compare-worker spawns (Mytkowicz): equal padding per pair, fresh per draw; samples intra-page placement ASLR misses"
status: done
priority: 1
type: task
deps: [pair-layout-bias-verdicts]
tags: [ab, statistics]
assignee: lane-confirm
created_at: 2026-12-02T04:48:07.555676345Z
updated_at: 2026-12-02T05:00:33.946340552Z
done_at: 2026-12-02T05:00:33.946340552Z
---

## 2026-12-02 landed
`engine::LayoutPadRng` (xorshift64 + Stafford mix13, wall-clock seed, exact-state test seam) draws one length in 0..=4096 per measurement draw; `Worker::spawn` takes the pad length and sets `__TOURBILLON_LAYOUT_PAD` to filler bytes after the user overrides, never through the public WorkerEnv API. Applied at the spawn sites of every spawned-worker draw: `compare_bench` first draws (candidate + baseline) and confirmation redraws, and A/B pair confirmation redraws; both workers of a draw share the length, fresh per draw. In-process ab_pair first draws keep the parent placement (inherent, noted in DESIGN 5.3). Tests: exact-sequence unit test on the RNG, worker_command unit test asserting the pad value and that user overrides still apply; no e2e by design.
