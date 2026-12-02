---
id: pair-micro-budget
description: "Decision: default pair budget (4 layout copies + 1 confirm draw) costs seconds per micro pair and lands inconclusive, vs the fast-daily-A/B positioning"
status: done
priority: 2
type: decision
tags: [ab, statistics, rigor]
created_at: 2026-12-02T19:48:39.528502794Z
updated_at: 2026-12-03T04:35:56.623037761Z
done_at: 2026-12-03T04:35:56.623037761Z
---
Field feedback (AbsoluteX, 2026-12-03): with the defaults, a pair costs roughly five full arm measurements (4 layout copies + 1 confirmation redraw) plus worker spawns even when both arms are microseconds; micro-level cells land inconclusive at a high rate (copy-agreement is hard on tiny arms), and one pass over a pair grid takes a fixed dozen-plus seconds. The arm caching saves time, but the pair's fixed overhead eats it: the "fast daily A/B" positioning and the default cost profile point in opposite directions.

Knobs in play: cli.rs defaults (layout_copies 4, confirm_draws 1, max_time 10s per bench); engine/pair.rs pair_loop copy-agreement rule (MIN_CHANGE_PAIRS_PER_COPY); engine/confirm.rs redraw cost (SPAWN_FLOOR_NS scales with copies); layout.rs MAX_LAYOUT_COPIES=8.

Options for the default rigor/cost point:
- Cost-adaptive defaults: scale copies and confirmation draws by the probe/first-draw estimate (micro pairs get fewer copies, skip confirmation), concentrating rigor where seconds are cheap and verdicts matter.
- A named profile flag (--fast / --rigorous) selecting a knob bundle instead of per-user tuning.
- Lower the default copies (e.g. 2) and keep 4+ as opt-in.

The verdict machinery itself stays; this is a defaults/product decision, so it needs the maintainer's call rather than implementation-first work.


2026-12-03 maintainer direction: settle jointly with min-samples-knob (tag rigor) — both are the "who owns rigor" question. Common primitive established there: rigor knobs belong to the target author as per-bench/per-pair opt-in riding the binary fingerprint (AbPairSpec already carries per-pair layout_copies; per-pair min-pairs and confirm-draws are candidates on that same surface), harness defaults stay cheap, and global CLI flags only raise floors upward. Weigh the options above in those terms: cost-adaptive defaults and profile bundles are conveniences layered on the per-target knobs, not the foundation — if the per-target surface is complete, the default question narrows to whether the shipped defaults themselves should drop.


2026-12-03 maintainer verdict: cost-adaptive defaults ship as the built-in default; explicit values (CLI flags or per-pair AbPairSpec) override the adaptive scheme. Concretely:
- When the probe/first-draw estimate shows the pair is cheap-and-micro (per-pair draw cost far under the slice scale), the effective layout_copies drops (toward 2 or unduplicated) and the confirmation redraw is skipped — rigor concentrates where seconds are cheap and verdicts matter.
- When the pair is expensive, the adaptive scheme stays at today's rigor (copies 4 + confirm draw), since measurement seconds dominate fixed ceremony there anyway.
- Explicit inputs always win, in the established ownership order: per-pair AbPairSpec layout_copies (and future per-pair confirm-draws) > explicit CLI flags > adaptive default. An explicit flag never gets silently adjusted by the adaptive scheme.
- The adaptive default must be visible: the outcome/report records the effective copy count and whether confirmation was skipped-for-cost, so a run never hides which rigor level produced a verdict (honesty principle, same lane as too_fast/imprecise/cached annotations).