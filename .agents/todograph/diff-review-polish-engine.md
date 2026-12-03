---
id: diff-review-polish-engine
description: "engine polish: pair copy-count defense, pair_is_micro comment, run_ab_pairs body waste, validate_cfg Timer::Cpu, sim NaN guard, DESIGN refs"
status: done
priority: 3
type: task
tags: [review]
assignee: lane-engine
created_at: 2026-12-03T06:35:50.774771451Z
updated_at: 2026-12-03T06:55:18.508964862Z
done_at: 2026-12-03T06:55:18.508964862Z
---

Engine items from the 2026-12-03 diff review (origin/main..main), each a one-liner; the owning lane judges whether and how to fix:

- `pair.rs` copy-count defense inconsistency: `compare_live_copies` uses `copies = cand_children.len()` with only a `debug_assert_eq!`, while `compare_arms_probed` uses `cand.len().min(base.len())`. Unify (min, or an Error).
- `pair.rs` `pair_is_micro` doc comment ("a full draw of both arms then runs far under the slice scale") misstates the mechanism: the probe sizes one sample to the slice regardless of iters; `iters >= MICRO_ITERS_PER_SAMPLE` identifies cheap per-execution cost vs fixed ceremony (spawns, re-probes, redraw). Reword; the test comment at pair.rs:969 ("a full draw at most a quarter of the slice scale") has the same problem.
- `lib.rs` `run_ab_pairs`: the adaptive path calls `start(request)` building 4 bodies per arm before classifying micro, then truncates to 1; wasteful for `ab_pair_state` factories with expensive setup. Build one body per arm, probe, materialize the sweep only if it will be measured.
- `engine/mod.rs` `validate_cfg` does not reject `Timer::Cpu` on non-Unix (only the CLI does); programmatic callers get the all-zero stub and a silent `too_fast`. Add the `#[cfg(not(unix))]` check so it fails loud.
- `sim.rs` `summarize`: zero stopped trials divides by zero -> NaN coverage; add an explicit signal (test-only code).
- Comment rule (self-contained, no doc-section refs) on lines this diff touched: `clock.rs` module header (both new "DESIGN section 4.1" lines), `types.rs` timer field docs ("DESIGN section 6.2" on config_hash list, "4.1" on timer/resolution), `sim.rs` `solo_reported_ci_coverage` doc pointing at docs/DESIGN.md. Rewrite what you touch.
- `layout.rs` `PAD_BLOCK` first doc sentence refers to a removed const fn (pre-existing, adjacent to the new state-copy additions): rewrite while in the neighborhood if cheap.
