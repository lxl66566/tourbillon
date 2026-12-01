---
id: filtered-run-meta-bench-ids
description: filtered runs rewrite an existing run's meta.json bench_ids down to the selection, corrupting run summaries
status: done
priority: 1
type: task
assignee: lane-cmp
created_at: 2026-12-01T17:34:46.340406357Z
updated_at: 2026-12-01T17:40:59.189977979Z
done_at: 2026-12-01T17:40:59.189977979Z
---
Found while validating the history workflow with a real 30-cell suite.

# Problem

`persist_run` writes the run's `meta.json` at the end of every run, with `bench_ids` taken from `results` — the filtered selection, not the full plan. A filtered run therefore rewrites an existing run's `bench_ids` to the selection.

# Evidence

Run fingerprint `697373…` completed with all 30 bench ids. A later `cargo bench -- prefill/text/l1` on the same (cached, unchanged) binary overwrote that run's `meta.json` so `bench_ids` held one id. Any consumer of run summaries now sees a 1-bench run, and `run_bench_ids` (used for compare removed-row detection) no longer lists the real plan.

# Direction (implementer's call)

`meta.json` is meant to describe the run, not the last invocation. Options: write-once per fingerprint, merge ids across runs of the same fingerprint, or track selection separately from plan. The compare path should keep resolving against the full plan regardless of filters.
