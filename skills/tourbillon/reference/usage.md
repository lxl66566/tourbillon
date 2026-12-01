# tourbillon usage tutorial

Detailed walkthrough of the tourbillon benchmarking harness. The parent [SKILL.md](../SKILL.md) is the quick reference; this document explains every feature in depth. The design contract lives in [docs/DESIGN.md](../../../docs/DESIGN.md); a runnable example suite lives in `tourbillon/benches/example.rs`.

## Mental model

tourbillon replaces criterion's fixed budgets with three ideas:

1. **Adaptive sampling.** A probe picks an iteration count, then sampling runs until the confidence interval is tight enough. Stable benches finish in a handful of samples; noisy ones keep sampling and report honestly when the time cap is hit.
2. **Fingerprint history.** Every run's results are stored under a hash of the bench binary itself. Re-running unchanged code loads stored results instead of re-measuring. No baseline names, no commit tracking.
3. **Interleaved comparison.** `--compare` re-runs the cached baseline executable back to back with the current one, alternating order per pair, so machine drift hits both sides equally.

Typical daily loop:

```sh
cargo bench                          # measure, persist, print table
cargo bench                          # unchanged code: every row loads as cached
cargo bench -- --compare latest      # A/B against the most recent run
```

## Setting up a bench target

One `[[bench]]` stanza per bench binary, with the harness disabled:

```toml
[dev-dependencies]
tourbillon = "0.2"

[[bench]]
name = "example"
harness = false
```

The bench file needs an entry point; both forms work:

```rust
#[tourbillon::main]
fn main() {}

// or
fn main() {
    tourbillon::main()
}
```

The second form is what you need when registering benches programmatically (see below). Run with `cargo bench`; `--features ...` passes through as usual. The generated entry point tolerates the `--bench` marker cargo injects into harness-less targets.

## Writing benches

### The measured contract

Everything inside the bench body is timed: allocations, construction, drops. There is no `iter_batched` family; the contract is deliberate. Rules that keep numbers trustworthy:

- Pass inputs and results through `std::hint::black_box` at the boundary. The attribute macros black-box `args` values and the body result automatically; plain bodies call it themselves.
- Bodies must be deterministic. Comparison pairs two builds of the binary and fair pairing assumes identical work. Use fixed seeds or fixed input data (a `LazyLock` static is idiomatic for expensive inputs).
- The iteration count is fixed for the whole run so samples stay comparable; body cost must not depend on a call counter.

### Plain bench

```rust
#[tourbillon::bench]
fn sum_u64s() {
    static DATA: LazyLock<Vec<u64>> = LazyLock::new(|| (0..8192).map(|i| i * 2 / 3).collect());
    black_box(DATA.iter().sum::<u64>());
}
```

The static initializes in the probe's priming round, whose timing is discarded before the iteration count is chosen (the estimate divides total sample time by iterations), so even an init far above `--slice` lands outside the estimate and cannot collapse the run to single-iteration samples.

### `args`: one entry per value

```rust
#[tourbillon::bench(args = [100, 10_000])]
fn takes_n(n: u64) {
    let mut acc = 0u64;
    for i in 0..n {
        acc = acc.wrapping_mul(31).wrapping_add(i);
    }
    black_box(acc);
}
```

This registers two entries, `takes_n/100` and `takes_n/10_000`. Each value is built once lazily and cloned per execution through `black_box`, so the value type must be `Clone + 'static`. The clone cost is inside the timing loop; for expensive inputs prefer `bench_with_setup`. The function must take exactly one argument with an explicit type (`impl Trait` parameters are rejected).

### `types`: generic monomorphization

```rust
#[tourbillon::bench(types = [u32, u64])]
fn accumulate<T: Default + std::ops::Add<Output = T> + From<u8> + Copy>() {
    let mut acc = T::default();
    for i in 0..512u32 {
        acc = acc + T::from(u8::try_from(i % 256).unwrap());
    }
    black_box(acc);
}
```

One entry per listed type, ids suffixed with the rendered type (`accumulate/u32`). The function must be generic over exactly one type parameter and take no runtime parameters; values it needs are created inside the body. `args` and `types` are mutually exclusive; a generic bench without `types` is a compile error.

### Naming and grouping

`name = "..."` overrides the id segment. `#[tourbillon::bench_group(name = "sort", tags = [...])]` on a module prefixes all benches inside; nested groups accumulate (`sort/stable/quick`). The default group name is the module name; benches record their `module_path!()`, so a group applies to everything lexically inside the module. Full ids look like `group/subgroup/name/value`.

`tags = ["slow"]` is stored in the registry and reserved for filtering; it has no CLI effect in v1.

Macro limitations to know: async fns, extern-ABI fns, and methods are rejected at compile time; generated code references `::tourbillon` by absolute path, so renaming the dependency is not supported.

### Throughput declaration

A per-iteration work volume turns the measured time/iter into a rate, reported in the `throughput` table column and the JSON `throughput` object. Four units, one option per bench (mutually exclusive):

```rust
#[tourbillon::bench(bytes = 8192 * 8)]        // IEC 1024: B/s, KiB/s, MiB/s, GiB/s, ...
fn sum_u64s() {}

#[tourbillon::bench(bytes_decimal = 1500)]    // SI 1000: B/s, KB/s, MB/s, GB/s, ...
fn disk_rate() {}

#[tourbillon::bench(bits = 8000)]             // SI 1000: b/s, Kb/s, Mb/s, Gb/s, ...
fn net_rate() {}

#[tourbillon::bench(elements = 1024)]        // SI 1000: elem/s, Kelem/s, Melem/s, ...
fn item_rate() {}
```

`bytes` follows the IEC convention of memory sizes — `bytes = 1024` reads `1 KiB/s` — so disk and network rates, which the industry quotes in SI thousands, belong in `bytes_decimal` or `bits`. Picking the wrong ladder changes the number, not just the suffix.

`args` and `types` entries may reference the parameter or the type parameter; the expression is evaluated once per entry, at registry composition, against the same lazily built value / concrete type the entry runs with:

```rust
#[tourbillon::bench(args = [64, 1024], bytes = 4 * n)]
fn over_buffer(n: u64) {}

#[tourbillon::bench(types = [u32, u64], bytes = ::std::mem::size_of::<T>() as u64 * 4)]
fn over_words<T>() {}
```

A group-level declaration covers every contained bench that declares none of its own; the innermost group wins among nested groups:

```rust
#[tourbillon::bench_group(name = "hash", bits = 4096)]
mod hash {
    #[tourbillon::bench]
    fn inherits() {}

    #[tourbillon::bench(bits = 512)] // bench-level overrides
    fn own() {}
}
```

The rate inherits the time estimate's uncertainty: the CI on the mean maps monotonically to a rate CI (`count * 1e9 / ci.hi .. count * 1e9 / ci.lo`), reported as `per_sec_lo`/`per_sec_hi` in the JSON `throughput` object. The table shows it as a bracket when its relative half-width reaches 0.5% (`625 MiB/s [618.8..631.3]`); tighter rates print the point value, `too_fast` entries a dash, and entries without a declaration a dash in the same column.

On cloning shared-input entries (`bench_with_setup_mut`, `ab_pair_mut` arms) the rate includes the clone — the clone runs inside the timing loop by design, so the honest rate is over work+clone; the `clone N%` note and `clone_share_pct` JSON field carry the share.

### Programmatic registration

For dynamic cases the attribute cannot express, build specs and pass them to `main_with`:

```rust
fn main() {
    let registry = tourbillon::RegistryBuilder::new()
        .bench(tourbillon::bench_fn("dyn/counter", || {
            black_box(compute_on_dynamic_input());
        }))
        .bench(tourbillon::bench_with_setup(
            "setup_sum",
            || (0..65_536).map(u64::from).collect::<Vec<u64>>(), // once, untimed
            |data: &Vec<u64>| black_box(data.iter().sum::<u64>()), // timed body
        ));
    tourbillon::main_with(registry);
}
```

- `bench_fn(id, f)`: `f` is one execution of the body.
- `bench_with_setup(id, setup, routine)`: `setup` runs once outside the timing loop; each timed call receives a `black_box`ed reference to the built input. Nothing is cloned inside the timing loop — the input type only needs `'static`, not `Clone` — and the `FnMut(&I)` signature makes the read-only body a compile-time guarantee: the reference cannot be written through.
- `bench_with_setup_mut(id, setup, routine)`: the in-place-mutating form. Each timed call receives a `black_box`ed clone of the built input (input type `Clone + 'static`); bodies that modify the input need a fresh input every execution, and that clone is part of the honest measurement.
- Pick the form by input mutability: read-only bodies (hash, parse, decode, sum) belong in `bench_with_setup`, where clone cost, clone memory traffic, and the allocator walk never enter the measurement; in-place-mutating bodies (sorts, in-place compression) belong in `bench_with_setup_mut`.
- Clone-share visibility: for the cloning shared-input forms (`bench_with_setup_mut` and the `ab_pair_mut` arms) the harness measures the per-execution clone once per measured entry and reports its share of the per-iteration estimate — a `clone N%` note on the row when the share reaches 5%, and a `clone_share_pct` field in the JSON document always (so CI can catch a share that crept up). Cached rows re-read the persisted share and never re-measure it. The estimate itself is never adjusted: the clone's bandwidth and cache interference is not time-additive with the body, so subtracting clone time would only inflate the CI. The measurement stays work+clone; the annotation informs.
- Programmatic benches run after statically registered ones. The plan must be identical on every execution of the binary: comparison workers are spawned as child processes that re-run the same entry point, are addressed by plan index, and verify the served bench id in the handshake. Never make programmatic registration depend on environment state or randomness.

For two implementations of one workload, use `ab_pair` — see [Cross-implementation A/B pairs](#cross-implementation-ab-pairs) below.

## Benching private code in `src/`

Dev-dependencies do not resolve inside `src/`, so use the optional regular dependency pattern:

```toml
[dependencies]
tourbillon = { version = "0.2", optional = true }

[features]
bench = ["dep:tourbillon"]
```

```rust
#[cfg_attr(feature = "bench", tourbillon::bench)]
fn internal_fn() { /* ... */ }
```

Run with `cargo bench --features bench`. If you forget the feature, the registry comes up empty and the binary prints that hint instead of failing.

## Running and filtering

```sh
cargo bench                              # everything
cargo bench -- sort                      # ids containing "sort"
cargo bench -- --skip slow              # exclude matching ids
cargo bench -- sort --skip insertion     # combine filter and skip
cargo bench -- --list                   # print ids, exit
```

Filtering is a single substring match on the canonical id (no patterns, no multiple filters; a second positional argument is a usage error). `--skip` excludes by substring. `--list` prints the tree of registered ids without measuring. A positional filter never fabricates `removed` rows in compare mode: baseline-only benches are resolved against the full plan, not the filtered one.

## Measurement: what happens and how to tune it

Each bench goes through a run-start calibration first: the clock's real granularity is measured once per run (~1 ms, minimum positive delta between successive `Instant` reads) and recorded as `timer_resolution_ns` in the JSON run document's `config` object. It feeds the probe's timing clamp (`max(2 × resolution, 1 µs)`), the Tukey IQR floor, and the `too_fast` detection, and — only when `--slice` was left at its default — raises the slice target to `resolution × 1000` so one sample spans a thousand ticks on a coarse (VM) clock. An explicit `--slice` always stands as parsed. The resolution is machine state, not a knob: it never enters `config_hash`, so re-measuring the same machine's clock keeps cached results valid.

The same run-start pass runs an environment census on Linux: a non-`performance` cpufreq governor, an active scaling range (`scaling_min_freq != scaling_max_freq`), or enabled turbo (`intel_pstate/no_turbo == 0`) each emit a warning to stderr, once per run, persisted in `meta.json` and the run document's `environment_warnings` array. Missing sysfs paths (VMs without cpufreq, non-Intel machines) are skipped silently; other platforms are a no-op.

Then each bench goes through:

1. **Probe.** A doubling search finds an iteration count whose batch takes about `--slice` (default 5 ms, floor 100 µs). The probe's first round is a priming call whose timing is discarded, so a one-time init in the first body call (a `LazyLock` corpus read) cannot collapse the search to `iters = 1`; genuinely slow functions still settle there. The probe rounds double as the only warm-up.
2. **Sampling.** Batches of 4 samples, each timing `iters` executions. Per-iteration values feed a Welford accumulator.
3. **Stopping.** After each batch: stop when the CI half-width drops below `--precision` of the mean; stop and report `imprecise` when `--max-time` (default 10 s) or 100k samples is hit; report `too_fast` when all samples sit within one measured timer tick.

The CI is a t-interval at `--confidence` (default 95%) over Tukey-trimmed samples (1.5×IQR fences). Raw untrimmed samples are always persisted; the estimate records how many were trimmed.

On Unix, each bench's sampling is wrapped in a `getrusage` pair (two syscalls per bench): the kernel-mode fraction of the sampled wall time is reported as `kernel_share_pct`, and a share at or above 5% annotates the row `kernel N%` — the wall clock then counted page faults and syscalls, not the body. Non-Unix reports no share.

Knobs and defaults:

| Flag                      | Default             | Meaning                                  |
| ------------------------- | ------------------- | ---------------------------------------- |
| `--slice <dur>`           | `5ms` (min `100us`) | probe target per batch                   |
| `--precision <pct>`       | `2`                 | stop when CI half-width < this % of mean |
| `--confidence <pct>`      | `95`                | CI level                                 |
| `--noise-threshold <pct>` | `1`                 | practical-significance band for verdicts |
| `--max-time <dur>`        | `10s`               | hard wall-time cap per bench             |

Durations accept `s`, `ms`, `us`/`µs`, `ns`, `m`, or a plain number (seconds): `1.5s`, `100us`, `2m`. Percentages accept `2` or `2%`. Degenerate values (NaN, inf, zero, ≥100%, unknown units) are rejected with a usage error, exit 2.

Precision guidance: sampling time scales quadratically with precision — halving the target costs roughly 4x the samples. ±2% is for everyday development data; treat it as such. Pre-release or publish-grade runs should pass `--precision 1` (or `0.5`) and budget the quadratic time. Detecting ≈1% changes is the compare flow's job: interleaved A/B cancels machine drift and reaches 1% resolution in about a second per bench, which solo sampling cannot match at any sane budget.

Coverage caveat: the stopping rules peek at the CI after every batch of 4, so the reported interval is conditional on the stopping rule. Batch granularity bounds the peeking but does not remove it — nanobench's simulation of the same problem reports 92.9% actual coverage for stopping on one growing sample, versus 96.0% for two-stage pilot+discard, at a nominal 95%. Publish-grade numbers therefore pair `--precision 1` with the comparison confirmation draw (a second, stopping-independent measurement); pilot-then-discard is a documented candidate, not shipped.

`--noise-threshold` is independent of sampling precision: it is the band inside which a difference counts as `unchanged`. Set it to `0` to make any CI-excluded-from-zero difference significant, at the cost of flagging noise.

## History: keys, resume, retention

Results live in a machine-local cache, never in `target/` or the repo:

```
<user cache>/tourbillon/workspaces/<ws-key>/runs/<fingerprint>/
  meta.json                 run identity: argv, session times, full-plan bench id list,
                            environment warnings when the census found any
  results/<bench-key>.json   one file per bench: raw samples, estimate, duration, clone and
                            kernel shares
  bin/bench-exec            cached executable copy, for replay interleave
```

- `meta.json` describes the run's binary, not the last invocation: `bench_ids` is the full plan, and a filtered run never rewrites it down to the selection (the selection stays recoverable from `argv`).

- `ws-key` derives from the workspace root's absolute path; linked git worktrees share the main repo's history. Moving the workspace orphans the history.
- `fingerprint` is a normalized self-hash of the bench binary (volatile PE/ELF/Mach-O fields masked so rebuilds hash identically when code is identical).
- `config_hash` covers the measurement knobs (`--slice`, `--precision`, `--confidence`, `--noise-threshold`, `--max-time`). Changing any of them re-measures; changing analysis-only options (color, JSON path, filters) never does.
- `bench_key` hashes the canonical id for the filename, so user strings never touch the filesystem.

Resume behavior: each bench is persisted the moment it completes. On startup, a bench whose stored file exists under the same fingerprint and config hash loads and renders as `cached`. Interrupted runs therefore pick up where they stopped. Force re-measurement with:

```sh
cargo bench -- --no-resume           # re-measure everything
cargo bench -- --rerun sort          # re-measure matching ids, resume the rest
```

Retention: result JSON is kept forever (KB-scale per bench); cached executables are pruned to the newest N after each run (`--gc <n>`, default 8). Harness upgrades invalidate history because the harness is inside the hashed binary — the measurer is part of the measurement. A corrupt or missing history degrades the run to stateless with a warning; it never fails the run.

## Comparison workflow

```sh
cargo bench -- --compare latest        # A/B vs the most recent completed run
cargo bench -- --compare 9f3a1c         # A/B vs a fingerprint prefix
cargo bench -- --compare latest --json - > after.json
```

`latest` picks the run with the newest session end among runs that completed with a `meta.json`. A hex prefix must match exactly one run; ambiguity lists the candidates and exits 2, so copy enough characters to be unique.

What happens per bench:

1. Benches are paired by canonical id: the baseline worker's plan index is resolved from the baseline run's recorded plan, never borrowed from the candidate's, and both workers identify the served bench in the `hello` handshake. Inserting or removing benches between builds is therefore safe — shifted ids re-pair correctly, ids present only in the current run render as added rows, ids only in the baseline render as removed rows, and a recorded plan that disagrees with the cached baseline binary downgrades that bench to the loaded fallback with a warning instead of mispairing bodies.
2. If the baseline's executable copy still exists in the cache, comparison runs as **replay interleave**: the current binary spawns two worker children over stdio pipes — a copy of itself and the cached baseline executable — and samples them in lock-step, alternating which side goes first per pair. Each side probes its own binary and both use the smaller iteration count. Per-pair differences feed a t-interval.
3. Otherwise comparison falls back to **loaded mode**: stored raw samples vs a fresh run, Welch t-interval, labeled `cross-session, low-confidence` in the table and JSON. Cross-machine or cross-workspace fingerprints are listed, never compared.

Comparisons stop early when the CI is precise or clearly outside the ±noise band, so a 30% regression shows a verdict after a handful of pairs. Verdicts:

- `improved` / `regressed`: CI outside the noise band in that direction.
- `unchanged`: CI inside the noise band.
- `inconclusive`: the time cap was hit first, or a change verdict failed its layout confirmation, or a duplicated pair's per-copy effects disagreed. The stop reason separates the three in the table (`inconclusive (cap)` vs `inconclusive (unconfirmed)` vs `inconclusive (placement)`) and in JSON (`inconclusive_reason`: `cap` | `unconfirmed` | `placement`): a larger budget helps the cap, never a layout reason.

An `improved`/`regressed` verdict is settled against one confirmation draw: the same interleaved measurement again in fresh worker processes. The placement of the two bodies in the address space is fixed for the life of a process and interleaving cannot cancel it, so a change verdict is kept only when the second draw reproduces both the verdict and its magnitude (`|pct1 - pct2| <= 0.5 * max(|pct1|, |pct2|)`); otherwise it is downgraded to `inconclusive`. A failed draw keeps the single-draw verdict under a stderr warning, marked `(confirm failed)` in the table; the JSON record `confirmation` carries the status (`confirmed` / `unconfirmed` / `failed` / `skipped`) and the second draw's numbers. The confirmation costs one more draw plus two worker spawns per layout copy and is skipped when the first draw's wall time plus the spawn floor exceeds a quarter of `--max-time`. `--confirm-draws K` (default 1, `0` disables, max 16) runs K draws instead of one: every draw must reproduce the verdict and its magnitude, a false verdict with per-draw survival probability `p` survives K draws with probability `p^K`, and the budget rule scales with the count — the sequence runs only when K times the projected draw cost fits the quarter-`--max-time` slice. When more than one draw ran, the JSON record lists every draw in its `draws` array; single-draw records keep their exact old shape.

Spawned comparison workers carry a random-length environment pad (`__TOURBILLON_LAYOUT_PAD`, up to one page of filler), drawn once per measurement draw and equal for both workers of the draw: environment size shifts the initial stack and everything below it (Mytkowicz), so the pad samples the intra-page placement component that ASLR's page-granular shifts never touch, while the equal pad keeps the pair fair. The in-process first draw of an A/B pair keeps the parent's placement.

A component fixed at link time (loop alignment, instruction-cache sets, predictor aliasing) reproduces in every fresh-process draw. In-process A/B pairs therefore duplicate each arm at K addresses by default: each arm body is compiled into K physically distinct code copies, pair `i` measures copy `i % K` of both arms, and the sweep shares the draw's `--max-time` cap (a duplicated draw stops with about K fewer pairs per copy). A change verdict must agree across the measured copies — same sign, magnitudes within the confirmation tolerance of the largest — or it is downgraded to `inconclusive (placement)`. Control the count with `--layout-copies <n>` (default 4, `0` disables, max 8, analysis-only — never part of the cache key) or per pair via `.layout_copies(K)` on the pair spec; the confirmation redraw composes by spawning one worker pair per copy. On the example suite this kills a fake regression: the `sum_styles` pair, whose two semantically identical arms read `+90%` at a single fixed address pair, reads `unchanged` at about `+0.1%` in every duplicated run.

Exit codes: 0 for a normal run (unchanged verdicts included), 1 when any verdict is `regressed` (CI-friendly), 2 for usage/IO errors. This makes `--compare` a drop-in gate.

`--worker-env KEY=VAL` (repeatable) sets environment variables in the candidate worker only, e.g. A/B a runtime config flag against the cached baseline that keeps the parent's environment: `--worker-env RAYON_NUM_THREADS=1`. `KEY=` with an empty value clears the variable. It has no effect in the loaded fallback, where the candidate side is the parent's own run.

## Cross-implementation A/B pairs

`--compare` answers "this build vs a stored build, same bench". A/B pairs answer the other daily question: "implementation A vs implementation B on identical input, right now" (zstdx vs libzstd, std sort vs a hand-rolled sort, two hash algorithms). A pair interleaves two callables alternately in the same process — same seconds, alternating order — so machine drift cancels exactly as the replay interleave does across processes.

### Registering a pair

```rust
fn main() {
    let mut builder = tourbillon::RegistryBuilder::new();
    for n in [20_000usize, 80_000] {
        // Read-only workload: routines borrow the shared input.
        builder = builder.ab_pair(tourbillon::ab_pair(
            &format!("decode/n{n}"),
            || corpus(n),                          // shared input, built once per pair
            |data: &Vec<u8>| { black_box(decode_a(data)); },
            |data: &Vec<u8>| { black_box(decode_b(data)); },
        ));
        // In-place-mutating workload: routines receive a fresh clone per
        // execution (the clone is part of the honest measurement).
        builder = builder.ab_pair(tourbillon::ab_pair_mut(
            &format!("sort/n{n}"),
            || corpus_u32(n),
            |mut data: Vec<u32>| { data.sort_unstable(); black_box(data); },
            |mut data: Vec<u32>| { heapsort(&mut data); black_box(data); },
        ));
    }
    tourbillon::main_with(builder);
}
```

- `setup` builds the input once, lazily, outside every timing loop. The first of the pair's entries to start runs it; by-ref arms borrow the same built value, `_mut` arms clone it, so both arms provably consume identical input bytes even when the setup is an expensive corpus build.
- Pick the pair form by input mutability, exactly like `bench_with_setup` vs `bench_with_setup_mut`. `ab_pair` routines are `Fn(&I)`: the reference passes through `black_box` at the boundary, nothing is cloned inside the timing loop, the input type only needs `'static`, and the signature makes the arms' read-only contract a compile-time guarantee — the reference cannot be written through. `ab_pair_mut` routines are `Fn(I)`: each execution receives a `black_box`ed clone (input type `Clone + 'static`), mirroring `bench_with_setup_mut`.
- For read-only workloads `ab_pair_mut` is a measurement hazard, not a harmless variant: the clone is injected symmetrically on both arms, pulling the ratio toward 1.0 (a genuine 2x gap over an input whose clone costs as much as the bodies reads as `unchanged`), and the clone's memory traffic competes with the workload for bandwidth and warms the input cache. The by-ref form measures body against body; on a cheap body over a multi-MB input it matches a bare `LazyLock` static within noise. On the `_mut` arms each arm reports its own clone share like any shared-input entry; the pair row carries none, because both arms clone the same input and the share cancels in the ratio.
- The first routine is the **candidate**, the second the **baseline**. `regressed` means the candidate is slower; swapping the two arguments flips the sign and the verdict. Verdict semantics (ratio/percent, CI, `--noise-threshold`, sequential stopping) are the comparison machinery, reused in-process.
- The routines must be `Fn` (no captured mutable state): the same instance serves both arm benches and the interleaved pair. For stateful bodies, register two ordinary benches instead.

### What a run measures

One `ab_pair` registration expands into three things:

1. `<id>/candidate` and `<id>/baseline` — ordinary solo benches: measured normally, persisted, resumed as `cached`, filterable, and comparable across builds with `--compare` like any bench.
2. The pair itself — measured fresh in **every** run that selects it, solo or compare mode alike: each arm probes independently (asymmetric arms run at their own iteration counts), then the two bodies are sampled in lock-step, alternating order per pair. The verdict is an interleaved ratio, never a difference of cached arm results — `--no-resume` and `--rerun` do not apply to pairs, because pairs never resume.

Filters select pairs by pair id (substring match, like benches): `cargo bench -- sort/n20000` runs the pair `sort/n20000` plus its two arm benches; `--skip` excludes the same way. `--list` prints pair ids next to their arms.

Pair records go to the run document only (the `ab` array), including the raw per-pair sample arrays — the arms persist their own solo samples, and the ratio is always re-measured, so there is nothing to resume.

### Output

The human report appends a second table section after the solo or comparison table:

```
sort/n20000/baseline  │  1.166 ms  [1.163..1.169] │       4 │ cached
sort/n20000/candidate │  172.2 µs  [170.5..174.0] │       4 │ cached

A/B pairs — interleaved candidate vs baseline
benchmark   │ time/iter  95% CI         │ Δ vs baseline    │ verdict  │ pairs
────────────┼───────────────────────────┼──────────────────┼──────────┼──────
sort/n20000 │  174.1 µs  [170.0..178.1] │ -85.13% [±0.60%] │ improved │     4
```

`time/iter` is the candidate arm's interleaved mean; `Δ vs baseline` is the drift-free ratio. Exit code: 0 normal, **1 when any pair's candidate regresses** (union with `--compare` verdicts), 2 usage/IO errors — so pairs are CI gates too.

The JSON document gains a top-level `ab` array (absent when the run has no pairs):

```json
{"ab": [{"id": "sort/n20000", "candidate": "sort/n20000/candidate", "baseline": "sort/n20000/baseline",
          "cand_iters": 29, "base_iters": 4, "cand_mean_ns": 173389.2, "cand_ci": [170743.6, 176034.9],
          "diff_mean_ns": -989236.5, "pct": -85.09, "ci": [-995100.0, -983300.0],
          "confidence_level": 0.95, "verdict": "improved", "pairs": 4,
          "layout_copies": 4, "copy_pcts": [-85.2, -85.0, -85.1, -85.3], "copy_pct_spread": 0.3,
          "cand_samples": [5052296, 5049301, 4956062, 5055492], "base_samples": [4653155, 4668303, 4646302, 4634059]}]}
```

`cand_iters`/`base_iters` show the independent per-arm iteration counts of asymmetric arms. Duplicated pairs carry `layout_copies`, `copy_pcts` (one percent effect per measured copy), and `copy_pct_spread`; the three fields are absent when the pair runs unduplicated, and the table appends the copy range to the delta cell when the spread exceeds the magnitude tolerance. Pairs live in one binary, so the fingerprint covers both arms and arm caching works unchanged.

## Output

The human table (suppressed by `--quiet`, or by `--json -`):

```
benchmark      │ time/iter  95% CI         │ samples
───────────────┼───────────────────────────┼────────
takes_n/10_000 │  1.416 µs  [1.408..1.425] │       4
sort
└─ insertion   │    611 ns  [610..612]     │       4
```

Compare runs insert `Δ vs <fp>` and a verdict column after time/iter, and a `throughput` column appears right after the CI when any bench declares work volume (see [Throughput declaration](#throughput-declaration)). Colors: green `improved`, red `regressed`, yellow `inconclusive`/`cached`; `--color never` disables, `auto` follows the terminal. The note column appears only when at least one bench has one, and carries `imprecise` (cap hit), `too fast`, `cached`, `†cross-session` (with a footer explaining the low-confidence caveat), `clone N%` (the shared-input clone share of the estimate at or above 5%; a significant share styles yellow), and `kernel N%` (kernel time at or above 5% of the sampled wall time).

On narrow terminals the table shrinks by priority: the `note` column drops first, then `samples` (and likewise per-bench ids never truncate before those columns are gone); only then do long ids truncate with `…`, keeping an 8-column floor. On a standard 80-column compare table with notes, the note column drops instead of the id column collapsing.

Machine output is one JSON document per run: `--json <path>` writes a file, `--json -` writes pure JSON to stdout with the table suppressed. The document carries run metadata (fingerprint, `config` including the measured `timer_resolution_ns`, baseline, and `environment_warnings` when the run-start environment census on Linux found unstable CPU frequency management), per-bench results with raw samples and provenance (`measured`/`cached`), each estimate's spread fields (`median_ns`, `mad_ns`, the raw extremes `min_ns`/`max_ns`, the Tukey-fenced extremes `fenced_lo_ns`/`fenced_hi_ns` — pytest-benchmark's `ld15iqr`/`hd15iqr`; the table keeps only time/CI, the extremes are JSON-only), an optional `throughput` object per result (`unit`: `bytes` IEC | `bytes_decimal` | `bits` | `elements`; `count`; `per_sec`; `per_sec_lo`/`per_sec_hi` rate CI), an optional `clone_share_pct` per result (percent of the per-iteration estimate spent cloning the shared input, present only on cloning shared-input entries), an optional `kernel_share_pct` per result (percent of the sampled wall time spent in kernel mode; Unix only, a `kernel N%` note annotates the row at or above 5%), full comparison records, and an `ab` array for A/B pair records (see the pairs section). Field names are stable per schema version, so scripts can key on them.

## Flag reference

| Flag                            | Effect                                                            |
| ------------------------------- | ----------------------------------------------------------------- |
| `[filter]`                      | run only ids containing the substring (single)                    |
| `--skip <substr>`               | exclude ids containing the substring                              |
| `--list`                        | print registered ids and exit                                     |
| `--json <path\|->`              | write the run document (`-` = stdout, table suppressed)           |
| `--color <auto\|always\|never>` | ANSI colors                                                       |
| `--quiet`                       | suppress the table (JSON unaffected)                              |
| `--compare <fp-prefix\|latest>` | pair against a stored run                                         |
| `--worker-env <KEY=VAL>`        | env override for the candidate worker (repeatable; `KEY=` clears) |
| `--no-resume`                   | re-measure even when cached results match                         |
| `--rerun <substr>`              | re-measure matching ids, resume the rest                          |
| `--gc <n>`                      | prune cached executables, keep newest n (default 8)               |
| `--slice <dur>`                 | probe target per batch (default 5ms, min 100us)                   |
| `--precision <pct>`             | target CI half-width (default 2%)                                 |
| `--confidence <pct>`            | CI level (default 95%)                                            |
| `--noise-threshold <pct>`       | verdict noise band (default 1%)                                   |
| `--layout-copies <n>`           | layout copies per A/B pair arm (default 4, `0` disables, max 8)   |
| `--confirm-draws <n>`           | confirmation draws per change verdict (default 1, `0` disables, max 16) |
| `--max-time <dur>`              | wall-time cap per bench (default 10s)                             |
| `-h`, `--help`                  | print help                                                        |

Measurement-affecting flags (`--slice`, `--precision`, `--confidence`, `--noise-threshold`, `--max-time`) are hashed into the cache key; the rest never invalidate stored results. `--layout-copies` and `--confirm-draws` are analysis-only knobs: they settle verdicts without invalidating cached solo results.

## Recipes

### Daily development

```sh
cargo bench                          # baseline for today's code
# ... edit, measure the same command; changed code gets a new fingerprint
cargo bench -- --compare latest      # did the edit help?
```

### Comparing against an old commit

```sh
git stash && git checkout main
cargo bench                          # stores the main-branch run in history
git checkout - && git stash pop
cargo bench -- --compare latest      # A/B against main's cached binary
```

Any historical run works as a baseline: run it once on this machine in this workspace, then compare by `latest` or fingerprint prefix. The cached baseline executable makes the comparison drift-free as long as it survives `--gc` (newest 8 runs by default).

### Re-measuring after changing a knob

```sh
cargo bench -- --precision 1 --max-time 30s   # new config_hash, full re-measure
cargo bench -- --precision 1                  # same config as the previous line: cached
```

### Detecting a runtime-config regression

```sh
cargo bench                                  # store today's run under default env
cargo bench -- --compare latest --worker-env MY_FEATURE=experimental
```

The baseline replays under the parent's environment; the candidate runs with the override, so the verdict isolates the config change.

### CI gate

```sh
cargo bench -- --compare latest --json report.json --quiet
```

Exit code 1 fails the job on any `regressed` verdict. Keep CI precision wide (e.g. `--precision 10`) so shared-runner noise cannot fail the gate; treat `--compare` verdicts with `--noise-threshold` set above the runner's observed noise floor.
