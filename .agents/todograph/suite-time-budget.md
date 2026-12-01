---
id: suite-time-budget
description: "Code review P3-6 remainder: --max-suite-time to bound whole-suite wall time and an ETA on --progress lines"
status: open
priority: 3
type: task
tags: [review]
created_at: 2026-12-02T08:48:00.781783922Z
updated_at: 2026-12-02T08:48:00.781783922Z
---
The progress half of P3-6 landed as --progress (one stderr line per bench/pair). A suite-wide budget needs mid-run stopping semantics (which benches to skip after the cap fires) and ETA needs per-bench cost prediction; both are product decisions rather than triage fixes.