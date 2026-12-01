---
name: tourbillon
description: Quick-start guide for the tourbillon benchmarking crate: running benchmarks, precision tuning, history/compare workflow, and repo conventions for agents. Read when using or contributing to this crate.
---

# tourbillon

Lean adaptive benchmarking harness for Rust. No fixed sample counts, no forced warm-up, fingerprint-keyed history so identical code is never re-measured. Human output is a compact TUI table; machine output is versioned JSON. Authoritative contract and architecture: `docs/DESIGN.md`.

Detailed tutorial covering the full API matrix, every flag, history internals, and recipes: `reference/usage.md`.

## Quick start

Bench target plus one stanza in `Cargo.toml`:

```toml
[[bench]]
name = "foo"
harness = false
```

```rust
#[tourbillon::bench]
fn my_bench() {
    // measured body
}

fn main() {
    tourbillon::main()
}
```

`cargo bench` runs it; zero flags needed for the default flow. Working reference: `tourbillon/benches/example.rs`.

## Benching private code in src/

Dev-dependencies do not resolve in `src/`, so use the optional-dep pattern:

```toml
[dependencies]
tourbillon = { version = "0.2", optional = true }

[features]
bench = ["dep:tourbillon"]
```

```rust
#[cfg_attr(feature = "bench", tourbillon::bench)]
fn internal_fn() { ... }
```

Run with `cargo bench --features bench`. An empty registry on a plain run means the feature is missing; the binary prints this hint.

## API surface

- `#[tourbillon::bench(name = "...", args = [10, 100], types = [i32, u64], bytes = 4096, bytes_decimal = 4000, bits = 32, elements = 1024)]` — one entry per arg value or type instantiation. `args` and `types` are mutually exclusive; the four throughput options (`bytes` IEC 1024, `bytes_decimal` SI 1000, `bits` SI 1000, `elements` SI 1000) are mutually exclusive `u64` expressions that enable throughput reporting (`throughput` table column and JSON `throughput` object with a rate CI: `per_sec`, `per_sec_lo`/`per_sec_hi`). A throughput expression may reference the `args` parameter (`bytes = 4 * n`) or the `types` type parameter (`bytes = size_of::<T>() as u64`) and is evaluated per entry.
- `#[tourbillon::bench_group(name = "...", bytes = 4096)]` on modules — group paths accumulate with nesting; a group-level throughput option covers every contained bench that declares none of its own (innermost group wins among nested groups).
- Escape hatches: `tourbillon::bench_fn(id, f)` programmatic registration; `tourbillon::bench_with_setup(id, setup, routine)` runs setup once outside the timing loop and hands the body a reference to the built input (read-only, zero cloning inside the loop); `tourbillon::bench_with_setup_mut` hands the body a fresh clone per execution for in-place-mutating workloads (the clone is part of the honest measurement). Chain `.throughput(tourbillon::Throughput::Bytes(n) | BytesDecimal(n) | Bits(n) | Elements(n))` on `BenchSpec` or `AbPairSpec` for programmatic throughput reporting. On the cloning `_mut` form the rate includes the clone and the harness reports its share of the estimate (a `clone N%` note at ≥5%, plus a `clone_share_pct` JSON field), so a clone-dominated cell is visible without profiling.
- Cross-implementation A/B: `tourbillon::ab_pair(id, setup, candidate, baseline)` registers two implementations of one read-only workload on one shared input — routines are `Fn(&I)`, so the arms provably cannot modify the input (compile-time guarantee, not convention) and no clone cost enters the measured ratio. `tourbillon::ab_pair_mut` is the in-place-mutating variant (routines take `I` by value, fresh clone per execution, symmetric on both arms, each with its own clone share; the pair row carries none, because the share cancels in the ratio). Every run interleaves them in-process (drift cancels like `--compare`), reports the candidate/baseline ratio with a verdict, and exits 1 when the candidate regresses. Arms also measure and cache as ordinary benches (`<id>/candidate`, `<id>/baseline`); the pair ratio is always freshly measured.
- Measured contract: everything in the bench body is timed (allocations and drops included). The harness wraps inputs/outputs in `black_box` at the boundary. On the cloning shared-input forms the per-execution clone stays inside the timing loop (in-place-mutating bodies need a fresh input); its share of the estimate is reported, and the estimate itself is never adjusted by it.
- Run-start calibration: the clock's real granularity is measured once per run (~1 ms) and recorded as `timer_resolution_ns` in the JSON `config` object; it feeds the probe clamp (`max(2 × resolution, 1 µs)`), the Tukey IQR floor, and `too_fast` detection, and raises the default `--slice` to `resolution × 1000` on coarse (VM) clocks. An explicit `--slice` always stands. It is machine state, not a knob: it never enters the cache key.
- Environment census: on Linux, one sysfs pass per run warns on a non-`performance` cpufreq governor, an active scaling range, or enabled turbo (`intel_pstate/no_turbo == 0`); warnings go to stderr, `meta.json`, and the JSON run document's `environment_warnings` array. CPUs sharing a policy collapse into one line; missing sysfs paths are skipped silently; non-Linux is a documented no-op.
- Kernel-time signal: on Unix, two `getrusage` syscalls per bench measure the kernel-mode fraction of its sampled wall time; at or above 5% the row annotates `kernel N%` and the exact share lands in `kernel_share_pct` (run document, result file, A/B pair records) and persists across cached rows. Solo runs and in-process A/B pairs measure it; `--compare` replay rows do not (the bodies run in worker processes whose rusage the parent cannot see). Non-Unix reports no share.

## Precision

Default stopping rule: CI half-width below 2% of the mean at 95% confidence. Sampling time scales quadratically — roughly 4x per halving of the target: ±2% takes ~25 samples on a quiet machine, ±1% ~100, ±0.5% ~400.

- ±2% is for everyday development data. Do not treat it as publish-grade.
- The stopping rules peek at the CI after every batch of 4, so the interval is conditional on the stopping rule: batch granularity bounds the peeking, it does not remove it (nanobench's simulation of the same problem: 92.9% coverage for stopping on one growing sample vs 96.0% for two-stage pilot+discard at a nominal 95%). Publish-grade work pairs `--precision 1` with the comparison confirmation draw; pilot-then-discard is a documented candidate, not shipped.
- Pre-release and publish-grade benchmarking requires manually tightening precision: `cargo bench -- --precision 1` (or `0.5`), budgeting the quadratic time cost.
- Detecting ≈1% changes is the compare flow's job, not solo's: `--compare latest` interleaves the cached baseline executable with the candidate, canceling machine drift, and reaches 1% in ~1 s per bench. The same property holds inside one binary for two different implementations via `ab_pair`.
- `--noise-threshold` (default 1%) is the practical-significance band for verdicts, independent of sampling precision.
- An `improved`/`regressed` verdict (pair or `--compare`) is settled against one confirmation draw in fresh worker processes: where the two bodies land in the address space is fixed for the life of a process, interleaving cancels drift but not that placement, and the verdict is kept only when the second draw reproduces both its sign and its magnitude — placement bias perturbs both, genuine effects are magnitude-stable. A disagreement downgrades it to `inconclusive (unconfirmed)`, told apart from the sampling cap's `inconclusive (cap)`; a failed confirmation draw keeps the single-draw verdict under a warning, marked `(confirm failed)` in the table. The confirmation costs one more draw plus two worker spawns per layout copy and is skipped when the first draw plus the spawn floor exceeds a quarter of `--max-time`. `--confirm-draws K` (default 1, `0` disables, max 16) runs K draws — every draw must agree, false-verdict survival drops to `p^K`, the budget rule scales with the count, and the JSON `draws` array lists each draw when more than one ran.
- A component fixed at link time (loop alignment, instruction-cache sets, predictor aliasing) reproduces in every fresh-process draw, so in-process A/B pairs duplicate each arm at K addresses to sample it inside one draw (`--layout-copies`, default 4, `0` disables, per-pair override `.layout_copies(K)`): pair `i` measures copy `i % K` of both arms, and a change verdict must agree across the measured copies — same sign, magnitudes within the confirmation tolerance — or it is downgraded to `inconclusive (placement)`. The sweep shares the draw's `--max-time` cap; JSON carries `layout_copies`, `copy_pcts`, `copy_pct_spread`, and the table shows the copy range when the spread exceeds the tolerance. `--layout-copies` is analysis-only: never hashed into the cache key. On the example suite it kills a fake regression: `sum_styles` reads `+90%` unduplicated and `unchanged` at about `+0.1%` duplicated in every run.
- Spawned comparison workers carry a random-length environment pad (up to one page), drawn once per draw and equal for both workers of it: environment size shifts the initial stack and everything below it (Mytkowicz), sampling the intra-page placement component that ASLR's page-granular shifts never touch, while the equal pad keeps the pair fair. The in-process first draw of an A/B pair keeps the parent's placement.

## History workflow (the point of the crate)

Results persist in a machine-local cache keyed by a normalized self-hash fingerprint of the bench binary: `<user cache>/tourbillon/workspaces/<ws-key>/runs/<fingerprint>/`. Linked git worktrees share one history tree (ws-key derives from the main repo root).

- Same binary bytes + same measurement config → auto-cached, never re-measured. Interrupted runs resume per bench.
- `--compare latest` or `--compare <fp-prefix>`: replay interleave re-runs the cached baseline executable interleaved with the candidate (drift-canceling). If the cached binary was pruned, falls back to stored-sample comparison labeled cross-session, low-confidence. Pairing is by bench id: the baseline side's plan index is resolved from the baseline's recorded plan and verified in the worker handshake, so inserting or removing benches between builds is safe — shifted ids re-pair correctly, new ids render as added, missing ones as removed, and any disagreement downgrades to a warned cross-session comparison instead of mispairing.
- Run metadata (`meta.json`) records the binary's full bench plan, not a filtered selection; filters never rewrite it.
- Exit codes: 0 normal (unchanged verdicts included), 1 any `regressed` verdict, 2 usage/IO error.
- Measurement knobs (`--slice`, `--precision`, `--confidence`, `--noise-threshold`, `--max-time`) are part of the cache key: changing them re-measures. Analysis-only knobs never do; raw samples are stored so analysis can be recomputed.
- `--gc <n>` prunes cached baseline binaries, keeping the newest n (default 8).

## Common flags

Positional substring filter, `--skip <substr>`, `--list`, `--json <path|->`, `--rerun <substr>`, `--no-resume`, `--slice <dur>`, `--precision <%>`, `--confidence <%>`, `--noise-threshold <%>`, `--layout-copies <n>` (A/B pairs: layout copies per arm, default 4, `0` disables, max 8; analysis-only), `--confirm-draws <n>` (confirmation draws settling a change verdict, default 1, `0` disables, max 16; analysis-only), `--max-time <dur>`, `--worker-env KEY=VAL` (repeatable, `KEY=` clears; applies to the candidate worker only — A/B under different runtime configs against a cached baseline), `--color auto|always|never`, `--quiet`.

## For agents working in this repo

- Contract: `docs/DESIGN.md` (section 8 pins shared types). Research rationale: `docs/research/`.
- Work management: `.agents/todograph/` via todograph (pick/done discipline).
- Validation: cargo commands under the machine lock `python C:/Users/lxl/.agents/skills/flock/flock.py -s ...`; real measurement runs under `-x` with explicit budgets. `cargo fmt`, `tombi format .`, `cargo clippy --workspace --all-targets -- -D warnings` before every commit.
- Known limits: history is machine-local by design; harness upgrades invalidate history (the harness is inside the hashed binary); cross-session comparisons are labeled low-confidence and prefer replay interleave.
