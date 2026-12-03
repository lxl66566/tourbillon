---
id: diff-review-polish-batch
description: "small diff-review follow-ups: stale <substr> wording, usage.md --timer omission, new DESIGN refs on touched lines, engine nits"
status: cancelled
priority: 3
type: task
tags: [review]
created_at: 2026-12-03T06:16:26.65774723Z
updated_at: 2026-12-03T06:35:46.287607473Z
---

Small follow-ups from the origin/main..main diff review, each a one-liner:

User-facing wording / docs:
- lib.rs resume summary says `--rerun <substr> picks rows`; `--rerun` takes an anchored pattern now. Mirrored in skills/tourbillon/reference/usage.md and reference/output.md — fix all three together.
- skills/tourbillon/reference/usage.md measurement-affecting flag list omits `--timer`, then three sentences later says it is in the cache key; internal inconsistency in one paragraph.
- usage.md `--compare-bin` provenance sentence ("run it once wherever it lives") underplays the workspace+machine-scoped history; say "run this binary once in this workspace on this machine".

Comment rule (self-contained, no doc-section refs) on lines touched by the diff:
- history/mod.rs Clock doc ("DESIGN section 4.1"), lib.rs compare_target doc ("DESIGN section 6.6"), lib.rs meta.json helper doc ("DESIGN sections 6.3-6.5"), clock.rs module header (both new lines), types.rs timer field docs ("DESIGN section 6.2"/"4.1"), sim.rs solo_reported_ci_coverage pointing at docs/DESIGN.md; cli.rs layout_copies/confirm_draws docs edited with the adjacent 5.3 citation left.

Engine nits:
- compare_live_copies relies on debug_assert for copy-count equality while compare_arms_probed uses min; unify to min or an Error.
- pair_is_micro doc comment ("a full draw runs far under the slice scale") misstates the mechanism: the probe sizes a sample to the slice regardless; iters>=8 identifies cheap execution vs fixed ceremony. Same in the pair.rs test comment.
- run_ab_pairs builds 4 bodies per arm before classifying micro, truncating to 1 — wasteful for ab_pair_state factories with expensive setup; probe one body per arm and only materialize the sweep if measured.
- validate_cfg does not reject Timer::Cpu on non-Unix (only the CLI does); programmatic callers get the all-zero stub and a silent too_fast.
- Error/panic message strings with whitespace runs before line continuations (cli.rs `reserved internal prefix` message, e2e micro_pair panic message); sim.rs summarize divides by zero stopped trials.
- usage errors could append a "see --help" pointer; `--version` flag missing.

2026-12-03 addition: document `schema_version` in skills/tourbillon/reference/output.md's JSON section (json.rs writes it and promises renames bump it; downstream scripts should check it first).
2026-12-03: split by repair lane for parallel execution — engine items moved to diff-review-polish-engine, wording/docs/CLI items to diff-review-polish-surface. See those two.