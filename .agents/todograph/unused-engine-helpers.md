---
id: unused-engine-helpers
description: compare_arms, compare_arms_copies, and LayoutPadRng::from_state have no in-crate callers after the surface trim; delete or document as seams
status: open
priority: 3
type: task
tags: [review]
created_at: 2026-12-03T07:13:55.647608683Z
updated_at: 2026-12-03T07:13:55.647608683Z
---

Surface-lane privatization (commit 22f8629) surfaced three helpers with no in-crate callers, masked until now by the doc-hidden `pub`:

- `engine::compare_arms` and `engine::compare_arms_copies` (compare_live_covers... family): the dispatch layer builds worker bodies and calls compare_arms_probed / compare_live_copies instead.
- `layout::LayoutPadRng::from_state`: tests use seeded(); nothing else drives it.

Decide: delete (with their tests) or keep as intentional seams; if kept, a self-contained comment should say who the seam serves. Recorded by the parent after the review-fix lanes; unused in-crate as of the review branches.
