---
id: review-wide-table-columns
description: "Review P3-9: --wide table columns (min/median/trimmed%) deferred - needs a CLI flag in cli.rs owned outside the report lane"
status: done
priority: 3
type: task
tags: [review]
assignee: lane-report
created_at: 2026-12-02T08:36:01.365040442Z
updated_at: 2026-12-03T05:49:24.863351413Z
done_at: 2026-12-03T05:49:24.863351413Z
---
Deferred by the report lane (P3-9). The report layer already renders arbitrary optional columns (throughput appears conditionally), but a `--wide` or `--columns` knob lives in cli.rs, which the report lane does not own. Implement together with whoever owns cli.rs: gate min/median/trimmed% columns behind the flag in solo_table/compare_table; the estimate fields are already in BenchOutcome. Fallback per the review: no gold-plating, the JSON document carries min/median/trimmed already.