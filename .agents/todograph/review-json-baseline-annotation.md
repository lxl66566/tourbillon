---
id: review-json-baseline-annotation
description: "Code review P1-2 remainder: run-document JSON lacks baseline_note/baseline_config_hash fields; the per-bench results file records them only implicitly"
status: done
priority: 3
type: task
tags: [review]
assignee: lane-report
created_at: 2026-12-02T08:32:22.793358707Z
updated_at: 2026-12-03T05:49:24.863741036Z
done_at: 2026-12-03T05:49:24.863741036Z
---
P1-2's core fixes landed (fresh loaded compares, baseline validation). The JSON observability half (review item 3) needs additive fields on the report/json lane's ReportEntry or ComparisonOutcome: record the baseline's note and config_hash so an archived comparison shows what it was compared against. json.rs is the report lane's file; coordinate before editing.

2026-12-03 lane-report resolution: the JSON observability half landed. `ComparisonOutcome` carries additive `baseline_note` / `baseline_config_hash` filled from the stored baseline record at pairing time, persisted with the per-bench results file and emitted in the run document's `comparison` objects, so an archived comparison shows what it was compared against without the history store. Raw fields only — no gating, no human-facing warning; the human-facing config-mismatch surface (warning/table annotation) stays with compare-config-mismatch-surface.
