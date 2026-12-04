---
id: stats-dead-code-and-lane-comment
description: "engine/stats.rs still carries scaffold leftovers: crate-level allow(dead_code), a stale lane note, and two unused Welford methods"
status: done
priority: 3
type: task
tags: [cleanup]
assignee: r1-stats
created_at: 2026-12-04T19:35:05.839753479Z
updated_at: 2026-12-04T19:48:16.952552013Z
done_at: 2026-12-04T19:48:16.952552013Z
---
`cargo rustc -p tourbillon --lib -- --force-warn dead_code` reports `Welford::merge` and `Welford::filtered` as never used; they are hidden by `#![allow(dead_code)]` at the top of engine/stats.rs. The same header says "The engine lanes consuming this module (solo, compare) are implemented separately; keep the full API compiled until they land" -- the lanes landed and `compare` no longer exists as a module. Decide whether `merge`/`filtered` are seams worth documenting or delete them, then drop the allow and the lane note.