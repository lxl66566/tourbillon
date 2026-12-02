---
id: scrub-design-section-refs
description: ~170 comments cite `DESIGN section N.M`, dangling once the crate is consumed without docs/DESIGN.md; rewrite self-contained
status: cancelled
priority: 3
type: task
tags: [docs]
created_at: 2026-12-02T19:48:48.684320926Z
updated_at: 2026-12-02T19:53:58.269235713Z
---
Field feedback (AbsoluteX, 2026-12-03): the crate's comments cite internal documentation by section number ("DESIGN section 4.2"), which become unreadable dangling pointers for anyone consuming the published crate without docs/DESIGN.md. Also conflicts with the house rule that comments stay self-contained and never reference section numbers.

Scale (`rg 'DESIGN section' -c`): lib.rs 51, history/mod.rs 26, engine/pair.rs 18, types.rs 13, engine/solo.rs 9, json.rs 9, engine/worker.rs 6, cli.rs 5, report/mod.rs 5, engine/mod.rs 4, history/fingerprint.rs 3, history/schema.rs 3, engine/confirm.rs 3, registry.rs 2, layout.rs 2, engine/probe.rs 2, error.rs 2, and 1-2 sites each in clock, mask, workspace, stdio, stats, rusage, report/format — 170 sites across 24 files.

Approach: a mechanical comment-only pass; each citation replaced by a self-contained statement of the fact the comment needs (most comments already state the fact and the citation is redundant decoration). DESIGN.md itself keeps its internal cross-references. No behavior change; commit as a pure-comment change so it conflicts with nothing in flight. Follow-up candidate: a CI grep or test rejecting new section-number references in src/.


2026-12-03 maintainer decision: no mass sweep, no CI. The rule now lives in AGENTS.md ("代码注释保持自包含，禁止引用章节编号等文档位置；触及含此类引用的注释时顺手重写"), so the ~170 existing citations get rewritten opportunistically whenever their files are touched. Superseded by that policy; the distribution census below stays as the inventory.
