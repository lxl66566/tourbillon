---
id: getrusage-distortion-signal
description: "getrusage around sampling: warn when kernel time is a significant fraction of wall time; optional per-batch off-CPU detection (tango, hyperfine)"
status: done
priority: 2
type: task
tags: [honesty]
assignee: lane-timing
created_at: 2026-12-02T04:48:07.568450104Z
updated_at: 2026-12-02T05:25:22.419342322Z
done_at: 2026-12-02T05:25:22.419342322Z
---

2026-12-02 (lane-timing, closing): landed as `kernel_share` on BenchOutcome and AbOutcome — two getrusage calls per bench, around the sampling loop (solo, probe excluded) and around the interleaved pair measurement (A/B pairs). Report surfaces: `kernel N%` row annotation at >=5%, `kernel_share_pct` JSON field, persisted per result for cached rows. Out of scope this round, as decided: per-batch off-CPU detection, and worker-side rusage for `--compare` replay rows (the bodies run in child processes the parent cannot observe). Non-Unix is a documented no-op (Windows GetProcessTimes declined for v1).