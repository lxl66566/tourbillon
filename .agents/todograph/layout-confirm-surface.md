---
id: layout-confirm-surface
description: "Surface the layout confirmation: tell cap-inconclusive from layout-inconclusive in table and JSON (draw count), and cover it with an e2e test"
status: done
priority: 1
type: task
tags: [ab, statistics]
assignee: lane-confirm
created_at: 2026-12-01T19:47:19.669624164Z
updated_at: 2026-12-02T04:56:08.057756691Z
done_at: 2026-12-02T04:56:08.057756691Z
---

## 2026-12-02 landed with the layout confirmation
Surfaced as additive JSON/table fields (schema version stays 1): `inconclusive_reason` (`cap` | `unconfirmed`) on inconclusive comparison and pair records, and a `confirmation` record (`confirmed`/`unconfirmed` with the second draw pct and CI, `failed` with the reason, `skipped` for the budget skip). The table verdict cell renders `inconclusive (cap)` vs `inconclusive (unconfirmed)` and suffixes `(confirm failed)` on a kept verdict whose redraw failed; confirmed verdicts stay clean, exit codes unchanged. Predicate upgraded to sign+magnitude agreement (`|pct1-pct2| <= 0.5 * max`), budget gate adds a 30 ms spawn floor. e2e: `ab/layout` pair regresses in the parent, redraws in workers, downgrades to inconclusive (unconfirmed), exit 0; the asym pair asserts the confirmed record.
