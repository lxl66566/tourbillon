---
id: run-benches-row-struct
description: Replace parallel results/comparisons vectors with one row struct; order_for_report currently zip-sorts three collections in lockstep
status: done
priority: 3
type: task
tags: [refactor]
created_at: 2026-12-02T11:17:22.416093134Z
updated_at: 2026-12-02T11:32:19.844548857Z
done_at: 2026-12-02T11:32:19.844548857Z
---
run_benches keeps `results: Vec<(BenchMeta, BenchOutcome)>`, `comparisons: Vec<Option<ComparisonOutcome>>` and ab_rows as parallel collections; order_for_report zips, sorts, and re-pushes them to keep alignment. A single `Vec<Row { meta, outcome, comparison }>` (or structs in both loops) removes the manual lockstep invariant and the mem::take dance; report_rows and the JSON entries then consume the same rows without re-cloning meta/outcome for CompareRow.