---
id: split-lib-orchestration
description: Split lib.rs (~2.9k prod lines) into run/orchestration, comparison-target, and run-metadata modules; report/history are secondary candidates
status: done
priority: 2
type: task
tags: [refactor]
assignee: r3-split
created_at: 2026-12-04T19:40:57.268956649Z
updated_at: 2026-12-04T20:21:07.818904702Z
done_at: 2026-12-04T20:21:07.818904702Z
---
`tourbillon/src/lib.rs` is ~2,933 production lines mixing three responsibilities: public registration API and crate docs (~150-900), main/worker dispatch (`main`, `main_with`, `run`, `run_worker`, ~900-1150), and run orchestration (~1150-2945: `plan`, `run_benches` ~370 lines, `measure_bench` ~195, `compare_bench`, `run_ab_pairs`, comparison-target resolution, settlement, run metadata/persistence, `SuiteClock`). criterion keeps the comparable logic in `benchmark_group.rs` (499 lines) + `routine.rs`, leaving `lib.rs` as API. Reviewing or rebasing orchestration currently means reading the crate root.

Proposed split, pure code movement:
- `src/run.rs`: `run`, `run_worker`, `plan`, `run_benches`, `measure_bench`, `run_ab_pairs`, `settle_outcome`, `redraw_pair`, `report_rows`, `SuiteClock`.
- `src/compare_target.rs`: `CompareTarget`, `resolve_comparison`, `compare_target`, `compare_bin_target`, `compare_label`, `compare_bench`, `baseline_or_skip`, `Selected`-style filtering helpers used only there.
- `src/run_meta.rs`: `RunIdentity`, `discover_run_state`, `run_start_meta`, `persist_run_start`, `redacted_argv`, tracked-env hashing, `run_cache_hash`, `run_measure_config`.
- `lib.rs` keeps crate docs, module declarations, `BenchSpec`/`RegistryBuilder`/`AbPairSpec` builders, `bench_fn`/`bench_with_setup*`/`ab_pair*`, and thin `main`/`main_with` delegates.

Secondary candidates, only after lib.rs: `report/mod.rs` (~1,167 prod lines; split solo/compare/AB/list rendering, shared cell/note helpers stay), `history/mod.rs` (~965; split store, host facts, atomic fs, measure lock). `engine/pair.rs` is cohesive at ~1,130 prod lines and should stay one module. Tests move with their functions; no behavior or schema change; start with lib.rs and stop after verifying `cargo fmt`/clippy.