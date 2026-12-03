---
id: surface-polish-round-two
description: DESIGN.md --rerun/--skip substrate wording, writing-benches.md anchor omission, --version scope decision
status: done
priority: 3
type: task
tags: [review]
assignee: lane-surface-r2
created_at: 2026-12-03T06:50:49.986705402Z
updated_at: 2026-12-03T07:06:21.578648074Z
done_at: 2026-12-03T07:06:21.578648074Z
---

Second-round surface items (from lane-surface run 2026-12-03, not in scope of the first round):

- `docs/DESIGN.md:310/401/403` still says `--rerun <substr>` / `--skip <substr>`; the flags take anchored patterns now and the CLI/lib/skills strings were fixed in the first round (commit 3f352db). Update DESIGN.md's flag references to match.
- `skills/tourbillon/reference/writing-benches.md:218` describes filters as "substring match" without mentioning the `^`/`$` anchors that usage.md documents; align the sentence with usage.md's pattern semantics.
- ~180 pre-existing `DESIGN section N.M` citations remain outside review-touched lines; the on-touch rewrite policy covers them over time — no sweep planned, this line is informational only.
- `--version` prints the harness crate version (identical to JSON `harness_version`). Maintainer may prefer the bench binary's package version; decide and note here.


Resolution (lane-surface-r2, commit 4b80e84): DESIGN.md 6.4/9 updated to `--rerun <pattern>`/`--skip <pattern>` with the `^`/`$` anchor semantics; writing-benches.md pair-filter sentence aligned with the same pattern semantics. `--version` scope settled: printing the harness crate version is correct — it is identical to the JSON `harness_version` and governs output-format and history compatibility, while the bench binary's package version belongs to the user's own crate; round 1's `581e907` already ships it, no further change.