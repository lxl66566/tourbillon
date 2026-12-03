---
id: table-column-drop-notice
description: "Non-tty 80-column fallback silently drops table columns (throughput included): add a --width flag plus a stderr notice naming dropped columns"
status: done
priority: 2
type: task
tags: [report, cli]
assignee: lane-report
created_at: 2026-12-02T19:48:36.26435873Z
updated_at: 2026-12-03T05:49:24.862951611Z
done_at: 2026-12-03T05:49:24.862951611Z
---
Field feedback (AbsoluteX, 2026-12-03): after registering Throughput on benches, the report looked unchanged; the cause was the non-tty 80-column fallback silently dropping the column, and the reporter spent time suspecting the throughput registration before locating the width. A silent drop of registered data is a misdiagnosis trap.

Current behavior: report/mod.rs terminal_width() resolves terminal_size() -> $COLUMNS -> 80, so piped output (CI logs, files) renders at 80 unless COLUMNS happens to be exported. report/table.rs shed policy then removes whole Drop columns rightmost-first; solo drop order is note -> samples -> throughput -> CI, so at 80 columns a suite with notes loses the throughput column with no hint anywhere. --json output is unaffected.

Fix shape (both halves wanted):
- `--width <cols>` CLI flag (cli.rs) overriding the terminal probe for the rendered table, and document the $COLUMNS fallback in HELP.
- One stderr notice when the table dropped columns, naming them: e.g. `note: table narrowed to 80 columns; dropped: throughput, samples`. Table::render's squeeze accounting already knows which Drop columns it removed, so the notice falls out of the existing policy.

Related: review-wide-table-columns (open) also wants a table-surface flag in cli.rs (--wide for min/median/trimmed% columns); land the flags together to avoid two passes over the same surface.
