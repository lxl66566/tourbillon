---
id: diff-review-polish-surface
description: "surface polish: stale <substr> wording, usage.md --timer omission, compare-bin provenance, schema_version doc, --help/--version, message whitespace"
status: done
priority: 3
type: task
tags: [review]
assignee: lane-surface
created_at: 2026-12-03T06:36:48.474684369Z
updated_at: 2026-12-03T06:48:33.515223138Z
done_at: 2026-12-03T06:48:33.515223138Z
---

Wording/docs/CLI items from the 2026-12-03 diff review (origin/main..main); the owning lane judges whether and how to fix:

- `lib.rs` resume summary prints `--rerun <substr> picks rows` but `--rerun` takes an anchored pattern now; mirrored verbatim in `skills/tourbillon/reference/usage.md` and `reference/output.md`. Fix all three together (check `--skip` wording in the same strings for the same staleness).
- `skills/tourbillon/reference/usage.md`: the measurement-affecting flag list "(--slice, --precision, --confidence, --noise-threshold, --min-samples, --max-time)" omits `--timer`, then the same paragraph says `--timer` is in the cache key; add it to the first list.
- `usage.md` `--compare-bin` provenance sentence ("run it once (`cargo bench`) wherever it lives") underplays workspace+machine-scoped history; say "run this binary once in this workspace on this machine".
- Document `schema_version` in `skills/tourbillon/reference/output.md`'s JSON section (json.rs writes it and promises renames bump it; downstream scripts should check it first).
- `cli.rs:567` `--worker-env` reserved-prefix error message contains a whitespace run before the `\` continuation (`prefix              `{}`); strip. Same artifact in the e2e micro_pair panic message.
- Usage errors (`unexpected argument: ...`) exit 2 with no hint; consider appending a "see --help" pointer.
- Consider a `--version` flag printing the harness version (today it is reachable only via JSON/meta); if added, update the skills flag table and HELP string.
- Comment rule (self-contained, no doc-section refs) on lines this diff touched: `history/mod.rs:199` Clock doc ("DESIGN section 4.1"), `lib.rs` `compare_target` doc ("DESIGN section 6.6"), `lib.rs` meta.json helper doc ("DESIGN sections 6.3-6.5"), `cli.rs` `layout_copies`/`confirm_draws` docs (adjacent "DESIGN section 5.3" left while the bullets were edited), `benches/example.rs` touched line. Rewrite what you touch.
Resolved on review/surface (branch lane): all items fixed. Judgment calls: the (see --help) hint was placed at the Error::Usage display site so every usage error names the flag list, not just unexpected-argument; --version was added (prints harness_version, exit 0, HELP + skills flag table + cli/e2e tests). No skips.