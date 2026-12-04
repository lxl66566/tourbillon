---
id: test-suite-speedup
description: Full cargo test --workspace takes ~37s per run, dominated by sequential e2e spawn ceremony; parallelize and cheapen validation
status: open
priority: 2
type: task
tags: [test, rigor]
created_at: 2026-12-04T20:23:31.740189851Z
updated_at: 2026-12-04T20:23:31.740189851Z
---
Current state
- `cargo test --workspace` takes ~37s locally (341 unit + 55 e2e + 13 registry + 9 macro tests). Unit tests finish in ~37s per the earlier lane logs; the e2e target (tests/e2e.rs, harness=false, run via its own main) dominates: it spawns real worker processes, and its 55 tests run sequentially inside one process.
- CI already notes cargo-nextest cannot enumerate the harness=false e2e target, so plain cargo test runs there too.
- Agents run the full suite after every lane, and one lane was observed burning most of its wall clock on repeated full cargo test runs mid-refactor (see the AGENTS.md rule now forbidding that).

Next slice (pick one or several, measure each)
- Profile first: which share of the 37s is e2e vs unit vs compile. Cheap experiment: `cargo test --workspace` timings per target.
- e2e parallelism: tests/e2e.rs runs its tests sequentially in main. A thread-pool driver (bounded, e.g. num_cpus) across independent tests would collapse wall time; tests that share the history directory need a per-test tmpdir (many already use one). Watch for port/CPU contention with the machine lock conventions.
- cargo-nextest for everything except the e2e target (it cannot enumerate harness=false binaries): `cargo nextest run --workspace --exclude <e2e-target>` plus a separate plain `cargo test -p tourbillon --test e2e` invocation. nextest runs unit tests in parallel and isolates failures.
- Fix the e2e target itself: it runs real worker spawn ceremony per test; a shared worker or in-process mode for tests that only exercise orchestration logic (not spawn behavior) would cut the per-test floor. Keep a dedicated spawn-behavior test subset that pays the real cost.
- Release vs debug for e2e: CI runs cargo test --release, local agents run debug; measure which side the wall time favors. Compile time is NOT the bottleneck (the target dir is warm and shared locally), so no build-cache tooling like sccache belongs on this list.

Acceptance: a documented fast validation path for local agents (e.g. nextest for unit + parallel e2e driver) that cuts the per-run wall time meaningfully (target: under 15s warm), without losing test fidelity; CI stays on plain cargo test unless nextest is adopted cleanly there too.
