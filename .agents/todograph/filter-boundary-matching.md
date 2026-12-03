---
id: filter-boundary-matching
description: "filter/--skip/--rerun are pure substrings: `foo/10000` also matches `foo/100000`; add boundary or anchor matching semantics"
status: done
priority: 2
type: task
tags: [cli]
assignee: lane-cli
created_at: 2026-12-02T19:48:42.410047753Z
updated_at: 2026-12-03T05:12:50.140472007Z
done_at: 2026-12-03T05:12:50.140472007Z
---
Field feedback (AbsoluteX, 2026-12-03): the positional filter is a plain substring, so `youpipe_mpsc/10000` also selects `youpipe_mpsc/100000`; users must over-specify and append `/` by hand. Same trap for --skip and --rerun.

Index: lib.rs selected_by() (~1353) and rerun_matches() (~1917) both use id.contains; cli.rs accepts a single positional filter.

Candidate semantics (pick one, keep all three flags consistent):
- Boundary match: the filter must match whole `/`-delimited id segments or span to the id's end, so numeric levels stop at the segment boundary; `youpipe_mpsc/10000` then excludes `/100000`. Breaks existing filter strings that relied on mid-segment matching.
- Explicit anchors: keep substring by default, add `^`/`$` anchors or `--filter-regex`; additive, zero breakage for existing scripts.
- A separate `--filter-glob` with `*` segment wildcards.

Breaking-change risk: changing the default semantics alters what existing CI filter strings select; the anchor route is the safe one.
