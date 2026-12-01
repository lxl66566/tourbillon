---
id: table-narrow-terminal-truncation
description: human table truncates the id column header ('benchma…') on narrow terminals instead of reflowing
status: done
priority: 3
type: task
assignee: lane-table
created_at: 2026-12-01T17:34:46.350675705Z
updated_at: 2026-12-01T17:37:48.895653464Z
done_at: 2026-12-01T17:37:48.895653464Z
---
Fixed on lane branch table-width (commit f2ec661).

# Resolution

Deliberate squeeze priority in `Table::render`: under terminal width pressure whole droppable columns are removed rightmost first (`note`, then `samples`), and only then does the id column truncate with `…` (8-column floor kept). Wrapping was rejected: it breaks the tree rendering and the never-wrap invariant.

On the 80-column compare table with notes, the note column now drops (content width 97 -> 80) instead of the id header collapsing to `benchma…`.

Column policy is explicit per column (`Squeeze::Keep`/`Squeeze::Drop`), covered by unit tests in `report/table.rs` (drop order, drop-before-truncate, line-width bounds) and `report/mod.rs` (real solo/compare column wiring at 80/60/50/40 columns). DESIGN.md 7.1 and skills usage.md updated.