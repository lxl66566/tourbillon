---
id: review-json-baseline-annotation
description: "Code review P1-2 remainder: run-document JSON lacks baseline_note/baseline_config_hash fields; the per-bench results file records them only implicitly"
status: open
priority: 3
type: task
tags: [review]
created_at: 2026-12-02T08:32:22.793358707Z
updated_at: 2026-12-02T08:32:22.793358707Z
---
P1-2's core fixes landed (fresh loaded compares, baseline validation). The JSON observability half (review item 3) needs additive fields on the report/json lane's ReportEntry or ComparisonOutcome: record the baseline's note and config_hash so an archived comparison shows what it was compared against. json.rs is the report lane's file; coordinate before editing.