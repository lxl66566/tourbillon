---
id: comment-slimming-drop-design-refs
description: "Slim production comments: drop ~120 DESIGN section refs, compress verbose rationale, keep invariants/units/safety"
status: done
priority: 3
type: task
tags: [docs, refactor]
assignee: r1-comments
created_at: 2026-12-04T19:40:57.26706985Z
updated_at: 2026-12-04T19:48:14.725998298Z
done_at: 2026-12-04T19:48:14.725998298Z
---
Current production comment density is ~36% of code lines (criterion ~16%): lib.rs has 928 comment lines, types.rs is 91% comments, and several consts carry multi-paragraph measurement narratives (e.g. `engine/confirm.rs` `SPAWN_FLOOR_NS`, which records a dated machine survey inline). ~120 sites still cite `DESIGN section N.M`, which AGENTS.md forbids and which has already drifted (comments mention a `compare` module that no longer exists).

Goals:
- Remove every `DESIGN section N.M` reference; restate the needed fact in the comment itself. `docs/DESIGN.md` keeps its internal cross-references.
- Compress comments to the invariant, unit, ownership, or non-obvious reason. Repeated rationale and field-by-field essays that restate the type name get deleted; long measurement narratives belong in DESIGN, with the code keeping the one-line consequence and the chosen constant.
- Keep public API docs, panic/`None` semantics, units, safety rationale, and protocol/format contracts intact. This is not a blanket deletion of comments.

Order by impact: lib.rs (42 refs), history/mod.rs (25), types.rs (10, highest density), json.rs (8), engine/solo.rs (6), then the remaining 1-2 site files opportunistically. Comment-only commits per module so behavior stays untouched; run `cargo fmt --check` and clippy after each. This supersedes the cancelled `scrub-design-section-refs` no-mass-sweep decision; decide separately whether a grep/CI guard against new section-number refs is worth adding.