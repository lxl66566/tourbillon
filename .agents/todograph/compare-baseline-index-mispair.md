---
id: compare-baseline-index-mispair
description: compare spawns the baseline worker with the candidate's plan index, silently mispairing cells when the plan changes
status: done
priority: 0
type: task
assignee: lane-cmp
created_at: 2026-12-01T17:34:46.337177852Z
updated_at: 2026-12-01T17:40:59.189592643Z
done_at: 2026-12-01T17:40:59.189592643Z
---
Found while porting zstdx wall-clock benches onto tourbillon (real corpus bench, 30 programmatic cells).

# Problem

`--compare latest` spawns the baseline worker with the candidate's plan index: `lib.rs::compare_bench` passes `meta.index` (the candidate bench's index) to both `Worker::spawn` calls (candidate and cached baseline executable). The baseline resolves that index against its own `plan_benches`, which only matches when both binaries register the same plan in the same order.

# Evidence

Inserted one new spec into the middle of the registry (after cell 14, so the `enc` group shifted by one), re-ran `cargo bench -- --compare latest`:

- The baseline's plan has 30 entries, the candidate's 31. For every `enc` cell, `meta.index` addressed the baseline's cell one slot earlier, so the two sides timed different bodies and the pairing was silently wrong.
- Persisted comparison records show fabricated verdicts: `enc/json/4m/l9 +2786% regressed` (candidate l9 vs baseline `enc/text/4m/l1`), `enc/json/4m/l1 -25.9% improved`, `enc/json/4m/l3 -79.4% improved`.
- The last shifted cell (index 30) crashed: `worker error: no benchmark at plan index 30` from the baseline binary, exit 2.
- Cells before the insertion point were paired correctly and read unchanged, so nothing in the output hints that part of the table is garbage.

# Why it matters

The daily loop in the README is `edit code, then cargo bench -- --compare latest`. Adding or removing any bench between builds is normal, and the failure is partially silent: mispaired cells produce confident-looking fake verdicts instead of errors.

# Direction (implementer's call)

The baseline's `meta.json` already stores the run's `bench_ids`, so the baseline index can be resolved by canonical id before spawning the baseline worker. A plan-mismatch or missing id deserves an explicit error rather than a silent fallback. Also worth asserting pairing identity somewhere in the worker protocol (the baseline currently has no way to reject a wrong plan index).

Repro does not need the zstdx bench: two builds of a small synthetic suite with a bench inserted/removed between them reproduce the crash and the fake verdicts.
