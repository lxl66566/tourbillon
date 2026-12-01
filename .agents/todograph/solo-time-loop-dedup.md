---
id: solo-time-loop-dedup
description: "Dedup the timing loop: solo.rs inlines the Instant/loop closure twice while compare.rs time_n is the same code; keep one canonical loop"
status: done
priority: 3
type: task
tags: [refactor]
created_at: 2026-12-02T11:17:22.4101762Z
updated_at: 2026-12-02T11:32:19.844232814Z
done_at: 2026-12-02T11:32:19.844232814Z
---
solo.rs sample()/clone_cost() each define an identical `|iters| { Instant::now(); loop { f(); } elapsed }` closure; compare.rs has `time_n(iters, f)` doing exactly this. Three copies of the most correctness-critical primitive in a benchmark harness. Move `time_n` to a shared spot (engine mod or a tiny module) and use it in solo.rs both places (and LocalBodies already routes through it).