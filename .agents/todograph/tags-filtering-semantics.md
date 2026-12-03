---
id: tags-filtering-semantics
description: "tags are declared API with no filtering behavior; decide on tag-based selection (tag: pattern) or document them as cosmetic"
status: open
priority: 3
type: decision
tags: [review]
created_at: 2026-12-03T06:16:20.334607999Z
updated_at: 2026-12-03T06:16:20.334607999Z
---

Fresh review of main: `tags` are declared API ("Reserved for filtering (no CLI filtering effect in v1)") but have no behavior. A user writing `tags = ["slow"]` expects `--skip tag:slow` or a tag filter; divan ships tag filtering, Criterion has no tags. Shipping inert surface invites confusion.

Decide: implement tag-based selection (`--skip tag:...`, anchored-pattern matcher makes this a cheap extension), or state "cosmetic only" more loudly than a doc aside.
