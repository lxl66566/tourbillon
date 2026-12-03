---
id: sample-drift-halves-check
description: "Review P3-8: report the first-half/second-half mean ratio (or CI) per bench to expose in-run drift and warm-up gaps"
status: done
priority: 3
type: task
tags: [review, p3, statistics]
assignee: lane-report
created_at: 2026-12-02T08:44:24.774123019Z
updated_at: 2026-12-03T05:49:24.863991203Z
done_at: 2026-12-03T05:49:24.863991203Z
---
Drift detection candidate from the review (P3-8 item 4): split each bench's samples into time halves and report the ratio/CI so a drifting run (governor ramp, thermal, background load) or a warm-up gap (probe as the only warm-up) is visible instead of folded into a wide CI. Needs an estimate-field addition (additive in per-bench results and JSON) and a rendering decision; possibly also a noisy-run hint note.

2026-12-03 lane-report resolution: landed. Every solo bench reports `halves_ratio` (second-time-half mean over first, raw samples in collection order; above 1 slowed across the run, below 1 sped up). Informational only, never gates a verdict. Surfaces additively in the per-bench results file and the JSON run document — records written before the field backfill it from their persisted raw samples at read time. Rendering chose the noisy-run hint over a table column: a departure of 10% or more annotates the row `drift +N%` / `drift -N%` in the note column (fixed threshold, wider than the 5% share band because the halves of a short run are noisy). Comparison and A/B pair samples interleave two bodies, so they carry no ratio.
