---
id: max-time-cpu-timer-budget
description: "under --timer cpu, --max-time caps CPU time instead of wall: sampled_ns carries CPU ns and probe wall time is unbounded; fix budget or restate docs"
status: done
priority: 1
type: task
tags: [review]
assignee: lane-engine
created_at: 2026-12-03T06:16:06.197168916Z
updated_at: 2026-12-03T06:52:13.810977722Z
done_at: 2026-12-03T06:52:13.810977722Z
---

`--max-time` is documented as a wall-time cap (`types.rs` "Hard wall-time cap", `solo.rs` "the cap counts sampled wall time"), and commit dfec204 claims it "still bounds wall time". It does not under `--timer cpu`: `solo::run` accumulates `sampled_ns` from sample values, which are CPU nanoseconds under `Timer::Cpu`, and `pair_loop` does the same for `elapsed_ns`. A sleep/IO-dominated body (the flagship cpu-timer case) spends wall time the cap never sees; the probe sizes `iters` by CPU cost with no wall bound (up to `ITERS_CAP`), so the loop terminates only via precision or MAX_SAMPLES/MAX_PAIRS.

Related semantics shift: `rusage::kernel_share` divides by `sampled_ns`, so under cpu runs the documented "fraction of the sampled wall time" becomes a fraction of CPU time.

Fix options: accumulate a parallel wall `Instant` window when `timer == Cpu` and budget against both clocks, or restate the knob as bounding the selected clock and fix the two doc comments plus the kernel_share meaning.
