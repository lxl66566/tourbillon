---
id: review-triage-compare
description: "Review triage compare/layout/macros lane: P1-8..12,15; P2-15..21,29,30,33..35; P3-1,2,7,8,12; one verdict per item"
status: done
priority: 1
type: task
tags: [review]
assignee: lane-compare
created_at: 2026-12-02T08:12:57.871410357Z
updated_at: 2026-12-02T08:18:20.11126641Z
done_at: 2026-12-03T00:00:00Z
---
Review triage compare/layout/macros lane, one verdict per item (P1 first, then P2, then P3). Commit hashes are on the `review-compare` branch of the worktree `/root/programs/tourbillon-wt/rev-compare`.

## P1

- P1-8 FIXED (f6ff539): macro rejects duplicate args/types entries at expansion and renders args id suffixes compactly (one canonical string for both the duplicate check and the registered id); the dispatch layer checks the composed plan for duplicate canonical ids across all sources (renamed attribute benches, programmatic specs, pair arms) and exits 2 naming the collision.
- P1-9 FIXED (e4dedd1): rust-version raised to 1.88 (edition-2024 let-chains stabilization; verified by building AND running the full suite with the local 1.88 toolchain; stable job run too). CI gains an MSRV check job plus a stable test job next to the nightly 3-OS matrix; resolver="3" verified under 1.88 cargo. clippy.toml msrv synced (1008c30); the new clippy let-chain suggestions were collapsed mechanically in history/mod.rs and report/mod.rs (32cfa99, flagged for merge attention with lanes A/C).
- P1-10 FIXED (a49d31d): each copy carries an index-scaled inline padding block in its never-taken branch, so copy code sizes differ per index and the address distance between the two arms' measured copies varies across the sweep (was one fixed stride, constant relative geometry). Golden self-check compares the copy monomorphizations' function addresses and fails without the padding. DESIGN 5.3 and the fine-control skill now state the compiled cost as MAX_LAYOUT_COPIES per arm and drop the unverified "+0.1%" residual number. `--layout-copies 0` still compiling 8 copies is inherent to compile-time copies; documented instead of "fixed".
- P1-11 FIXED (a00e2e8): the paired-diff trim selects the kept pairs for the candidate mean/CI and the baseline mean too, so the reported trio (cand mean, base mean, diff/percent) is self-consistent; solo-row asymmetry gone. The IQR-floor dimension part was already fixed by P0-3.
- P1-12 FIXED (a00e2e8): unduplicated pair redraws spawn workers with no copy key (same plain dyn-dispatched body shape as the first draw); compare_arms_copies primes every copy once so copies 1..K-1 start steady; compare_live_copies passes the raw clock granularity so the probe floor applies once, not twice.
- P1-15 FIXED (3a809cd): the group's registered module path keeps the r# prefix (matching what module_path!() prints for benches inside the module), so raw-ident modules compose their group; only the default display name strips the prefix. Registry tests cover a raw-ident module and one nested in a named group.

## P2

- P2-15 FIXED (1ba9c73): per-reply worker timeout is now max(30 s, 8 x slice, max-time/4), computed from the config at each spawn site; a raised --slice/--max-time can no longer have a legal sample outgrow a fixed deadline. Probe/run deadlines share one bound.
- P2-16 FIXED (1ba9c73): the confirmation budget adds a probe floor — up to six slice-scale probe rounds per copy of both arms — on top of the spawn floor, so a raised --slice can no longer buy redraws whose probe sequences do not fit the quarter-budget.
- P2-17 FIXED (81c9027): fewer than two samples on either side in loaded mode stays Inconclusive (a degenerate point interval read as a definite verdict with no spread evidence). The table already labels loaded comparisons cross-session; `pairs` documented as the smaller sample count.
- P2-18 FIXED (a7993ba): --worker-env rejects keys under the reserved `__TOURBILLON_` prefix; an out-of-range __TOURBILLON_ARM_COPY exported in a shell degrades to the plain body instead of panicking in the copy dispatch.
- P2-19 FIXED (a5dd555): RegistryEntry stores the throughput thunk privately; composition defers, throughput() evaluates at most once per process per entry and caches, and the plan carries a deferred slot resolved only for selected benches. Worker processes no longer build every entry's args values to serve one bench.
- P2-20 FIXED (f6ff539 id suffixes + ce149f2): #[tourbillon::main] rejects a written fn body; a throughput expression on an args bench may reference the parameter only through a simple identifier, so a destructured pattern is rejected at the pattern instead of expanding into an unlocated "cannot find value"; a repeated `name` on #[bench_group] is rejected. Duplicate group names across sibling modules are legitimate (the registry keys groups by module path, not name); the real bug was the within-invocation silent override.
- P2-21 FIXED (299027f): MeasureConfig is validated at the engine's public boundary; measure and the fallible compare entries return a new Error::Config, the infallible pair/loaded entries panic with the same message, and the release-only silent zero-width CI is gone (a confidence outside (0,1) degenerated every interval to a point the CI rules read as a verdict).
- P2-29 FIXED (1ba9c73): Worker::drop gives a finished worker a 100 ms try_wait grace window before SIGKILL, and documents the detached reader thread that parks until the stdout pipe closes when a grandchild holds it.
- P2-30 FIXED (572c245): programmatic BenchSpec.tags travel onto BenchMeta like attribute tags (RegistryEntry.tags -> meta); both registration paths are stored uniformly. Rendering in --list/JSON is the report lane's call — todo tags-surface-in-list-and-json created for lane-report.
- P2-33 FIXED (8b3cb04): --precision error message now reads "greater than 0 and less than 100" / "between 0 and 100".
- P2-34 FIXED (8b3cb04): --gc help and Cli doc say it prunes cached baseline executables (newest n fingerprints) and that result files are kept forever.
- P2-35 FIXED (8b3cb04): DESIGN dependency claims updated to ~13 runtime transitive crates (rustix chain included), 6 direct.

## P3

- P3-1 FIXED (8b3cb04): registry::entries() documents that it iterates the statically registered entries; programmatic RegistryBuilder specs are consumed by main_with and never appear there.
- P3-2 FIXED (572c245, same change as P2-30): both tag paths stored on the meta; surfacing is a report-lane decision (todo tags-surface-in-list-and-json).
- P3-7 DEFERRED as todos: cpu-time-timer-and-alloc-counters (optional CPU-time timer, alloc counters post-v1; multithread contention stays out of scope).
- P3-8 JUDGED: batch growth already done by the P0 doubling recompute schedule; t-quantile caching REJECTED (total analysis cost is linear since the schedule change, per-check t_interval ~126 us, checks are O(log n) — caching adds state for sub-millisecond savings; estimate-vec-reuse likewise rejected and marked done); always-valid CIs / min-sample floors / coverage simulation DEFERRED as todo sequential-stop-coverage-simulation; drift detection DEFERRED as todo sample-drift-halves-check.
- P3-12 PARTIALLY FIXED / DEFERRED (e4dedd1 + stale premises): the Windows gap was stale — the CI test matrix already runs the full suite (e2e replay compare included) on windows-latest and macos-latest, and P1-9 added MSRV and stable coverage, so windows-platform-compile-check was marked done. Remaining: the macOS clean-rebuild fingerprint job — todo macos-clean-rebuild-fingerprint-job created (expensive; needs ad-hoc-signing investigation first).

## Validation

cargo test --release --locked: lib 230 (baseline 219), registry 12 (baseline 10), macros 7 (new), e2e 23 (baseline 23; one compare_latest_replays_interleave run flaked under load as expected for real-timing tests and passed on re-run). cargo +1.88 test and cargo +stable test green; clippy -D warnings clean; cargo fmt clean. Nothing pushed.
