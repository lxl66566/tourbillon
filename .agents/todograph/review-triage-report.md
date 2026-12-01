---
id: review-triage-report
description: "Review triage report/json/docs lane: P1-14; P2-1..8,22,23,28,31,32; P3-9,11; one verdict per item"
status: done
priority: 1
type: task
tags: [review]
created_at: 2026-12-02T08:12:57.876686508Z
updated_at: 2026-12-02T08:37:26.122310256Z
done_at: 2026-12-02T08:37:26.122310256Z
---
Verdict + fix decision per item (P1 first, then P2, then P3). Append outcomes here.

P1-14 JSON run document raw samples/metadata.
P2-1 Added rows lose notes; P2-2 pct==0 CI display; P2-3 pct CI precision; P2-4 confidence header rounding; P2-5 narrow terminal width floor; P2-6 group title truncation; P2-7 truncate width algorithm; P2-8 json::write atomicity; P2-22 e2e/CI timeouts + flaky timing asserts; P2-23 docs/skills drift alignment; P2-28 baseline label; P2-31 removed rows group/JSON; P2-32 result ordering consistency.
P3-9 --wide table columns; P3-11 stale research snapshots and dead links.
## Verdicts (owner: lane-report)

- P1-14 FIXED — commit cc19571. Run document now an archive: results carry `samples.ns` (raw untrimmed), comparison records carry `a_samples`/`b_samples`, top level carries `session_end`, `harness_version`, `toolchain` (null today), `host {os,arch}`, `argv`, `bench_ids` (full plan), `config_hash`. Rejected sub-options: a `--json --raw` size knob (raw arrays are u64s, KB-scale; default-on raw keeps the document re-analyzable, a knob would only remove data) and renaming fields to unify the `_ns` spelling with per-bench files (a rename forces a schema_version bump for no new information; DESIGN 7.2 now states both shapes explicitly and the run document is self-contained, so scripts no longer need the per-bench files).
- P2-1 FIXED — cc19571: Added rows compute note_present and render their note like solo rows.
- P2-2 FIXED — cc19571: the zero-half-width early return is gone; pct==0 (baseline underivable) prints [±n/a], a degenerate interval over a real effect prints [±0.00%].
- P2-3 FIXED — cc19571: format_pct_ci uses three significant digits (0.004% prints as [±0.004%]); zero keeps [±0.00%].
- P2-4 FIXED — cc19571: ci_header formats the level exactly (92.5% CI, never 93%).
- P2-5 FIXED — cc19571: widths[0] clamps to the leftover budget; the 8-column floor is gone. Keep columns still exceed a terminal below ~28 columns (their fixed width); mangling the stat numbers instead would be worse, and the comment records the contract.
- P2-6 FIXED — cc19571: group titles truncate to term_width, not content width.
- P2-7 FIXED — cc19571: Cell::visible_width and Cell::truncate measure with unicode-width str-level width (ZWJ emoji count 2, matching column sizing); per-char accumulation removed.
- P2-8 FIXED — cc19571: json::write reuses history::install_tmp (rename-replace stays atomic on Unix), creates parent dirs, errors name the path. install_tmp visibility changed fn -> pub(crate) in history/mod.rs (minimal touch).
- P2-22 FIXED — commit cb05969: 300s wall-clock deadline per child run (try_wait poll + pipe reader threads), libtest args (cargo test -- --nocapture) reach the test runner, CI timeout-minutes on both jobs, and the regressed-verdict knobs switched from a fixed 5ms busy-wait to proportional rounds after the flake reproduced in-session (draws disagreed on magnitude because the pct rode the sub-microsecond baseline).
- P2-23 FIXED in docs — commit 794429e: --keep-bin removed (retention is --gc, bins only), meta.json fields aligned to the writer, JSON archive contract documented in DESIGN 7.2 + output.md. --no-replay (DESIGN 6.6) and the cross-machine refusal (README/usage) kept as lane-A direction — see todo report-lane-doc-cross-check.
- P2-28 FIXED — cc19571: table header `Delta vs <spec> (fp-prefix)`; JSON `compare_baseline_label` beside the resolved `compare_baseline`.
- P2-31 PART FIXED / PART REJECTED — cc19571: JSON gains the `removed` array (baseline-only ids). Rejected: group headers on Removed rows — baseline meta.json records ids only, no groups; deriving groups needs a meta.json schema change owned by the history lane.
- P2-32 FIXED — cc19571: order_for_report sorts results and pair records group-then-id before both the table and the JSON document; one order per run.
- P3-9 DEFERRED — todo review-wide-table-columns: a --wide/--columns knob lives in cli.rs (outside this lane's files); the report layer already has the conditional-column machinery.
- P3-11 FIXED — commit 794429e: historical-snapshot banner on all seven research docs, dead layout-confirmation.md links rewritten as plain references, skills no longer cite .agents/todograph or benches/example.rs paths.

Note for lane A (P2-11): json::write tests exercise the write path; the exit-code override behavior itself was not touched.