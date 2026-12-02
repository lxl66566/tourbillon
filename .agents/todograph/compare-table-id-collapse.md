---
id: compare-table-id-collapse
description: compare table with a throughput column collapses the id column to zero width at 80 cols; Keep columns leave no budget for the only identifying data
status: done
priority: 2
type: task
created_at: 2026-12-02T18:00:10.364396968Z
updated_at: 2026-12-02T18:25:49.915657655Z
done_at: 2026-12-02T18:25:49.915657655Z
---
# Problem (reproduced 2026-12-02, example suite at COLUMNS=80)

The squeeze policy (DESIGN 7.1) drops `note` and `samples` before truncating the id column, but the compare table with a throughput column has five `Keep` columns (time/iter, CI, throughput, delta+CI, verdict) and no droppable width left: the id column collapses to width 0 and rows are entirely unidentifiable. Solo tables are fine at 80 cols (id budget ~28+); user report from simd-json5 matrix benches: sibling implementation ids truncate to indistinguishable prefixes (`simd-js...`).

# Fix direction

Id is the only row-identifying data; it must outrank quality/detail columns under pressure. Proposed squeeze order: note -> samples -> throughput -> CI column -> then id truncation as the last resort. Long verdict labels can compress too (`inconclusive (cap)` -> `inconclusive`; the footnote already explains the reason). A/B pair table (no droppable columns at all) needs the same treatment.

Update DESIGN 7.1 and skills usage.md with the new priority. Workarounds that already exist and stay: `--json` for machine reading, `COLUMNS` for wider terminals.


## Resolution (2026-12-02)

Fixed in report/table.rs + report/mod.rs. The squeeze pipeline now sheds width in value order: Drop columns drop rightmost first (wired note < samples < throughput < CI in all three tables), then droppable spans shorten — verdict stop-reason and confirm-failed parentheticals, plus the A/B copy range in the delta cell, all footnoted under the table — and only then does the id column truncate. The drop mechanism generalizes to middle columns via a live-index set. Verified at 80 columns: the compare table with throughput shows every id in full (id budget 21), the A/B pair table shows full pair names; verdict annotations survive when the table fits. Covered by `middle_droppable_columns_drop_under_pressure`, `droppable_spans_shorten_before_the_id_truncates`, and the reworked `narrow_width_drops_note_samples_then_ci_before_truncating_ids`.