---
id: tags-surface-in-list-and-json
description: BenchMeta now carries tags (review P2-30/P3-2 fix); surface them in --list and the JSON run document
status: done
priority: 3
type: task
tags: [review, p3, report]
assignee: lane-report
created_at: 2026-12-02T08:43:23.750260276Z
updated_at: 2026-12-03T05:49:24.863553078Z
done_at: 2026-12-03T05:49:24.863553078Z
---
The compare lane stored attribute and programmatic tags on BenchMeta (commit 572c245 in the review-compare worktree); nothing renders them yet. Report lane: decide whether --list and/or the JSON results gain a tags array (additive JSON schema change, so no version bump needed) or stay reserved for v1 filtering, and sync the writing-benches doc if the answer is 'not rendered'.