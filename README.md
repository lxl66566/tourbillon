# tourbillon

English | [简体中文](./README-zh_CN.md)

A Rust benchmark harness with persistent binary-level caching and interleaved A/B comparison.

## Features

- **Binary-fingerprint caching, no re-measuring.** Results are stored under a hash of the compiled bench binary and your measurement flags. When code does not change, `cargo bench` loads stored results instead of re-measuring. Interrupted runs resume from the last completed benchmark. No manual baseline management.
- **Interleaved A/B comparison.** Benches run in alternating pairs — two builds of the same bench via `cargo bench -- --compare latest`, or two implementations of one workload via `tourbillon::ab_pair` in the same process. Fluctuations hit both sides equally and cancel out. (Approach borrowed from [tango](https://github.com/bazhenov/tango).)
- **Adaptive stopping.** A quick probe picks the iteration count, then sampling runs until the 95% confidence interval reaches your target precision (default ±2%). Noisy benchmarks keep sampling up to `--max-time` (default 10s). If variance stays too high, tourbillon marks the result `imprecise`.
- **Easy to adopt, restrained output.** Register benchmarks with `#[tourbillon::bench]`, including private functions in `src/`. Output is one terminal table or one JSON file. No HTML reports, plots, or CSVs.

## Quick start

Add `tourbillon` to `Cargo.toml` and disable the default test harness for your bench target:

```toml
[dev-dependencies]
tourbillon = "0.2"

[[bench]]
name = "example"
harness = false
```

Write `benches/example.rs`:

```rust
use std::{hint::black_box, sync::LazyLock};

// Plain benchmark: the entire body is timed.
#[tourbillon::bench]
fn sum_u64s() {
    static DATA: LazyLock<Vec<u64>> = LazyLock::new(|| (0..8192).map(|i| i * 2 / 3).collect());
    black_box(DATA.iter().sum::<u64>());
}

// Parameterized inputs: registers `takes_n/100` and `takes_n/10_000`.
// Values are cloned per call and passed through `black_box` automatically.
#[tourbillon::bench(args = [100, 10_000])]
fn takes_n(n: u64) {
    let mut acc = 0u64;
    for i in 0..n {
        acc = acc.wrapping_mul(31).wrapping_add(i);
    }
    black_box(acc);
}

// Generic types: registers `accumulate/u32` and `accumulate/u64`.
#[tourbillon::bench(types = [u32, u64])]
fn accumulate<T: Default + std::ops::Add<Output = T> + From<u8> + Copy>() {
    let mut acc = T::default();
    for i in 0..512u32 {
        acc = acc + T::from(u8::try_from(i % 256).unwrap());
    }
    black_box(acc);
}

// Groups: prefixes ids with `sort/`.
#[tourbillon::bench_group(name = "sort")]
mod sort {
    #[tourbillon::bench]
    fn insertion() {
        /* ... */
    }
}

#[tourbillon::main]
fn main() {}
```

Run `cargo bench`:

```console
> cargo bench
benchmark      │ time/iter  95% CI         │ samples
───────────────┼───────────────────────────┼────────
accumulate/u32 │     24 ns  [24..24]       │       4
sum_u64s       │    405 ns  [405..405]     │       4
takes_n/10_000 │  1.416 µs  [1.408..1.425] │       4
sort
└─ insertion   │    611 ns  [610..612]     │       4
```

## More examples

### Setup outside the timing loop

For expensive inputs, build them once with `bench_with_setup` and pass the registry to `main_with`. Statically registered `#[tourbillon::bench]` functions still run alongside it. The body receives a reference to the built input: nothing is cloned inside the timing loop, the input type only needs `'static`, and the signature makes the read-only body a compile-time guarantee.

```rust
fn main() {
    let registry = tourbillon::RegistryBuilder::new().bench(tourbillon::bench_with_setup(
        "sort/setup_sum",
        || (0..65_536).map(u64::from).collect::<Vec<u64>>(),              // runs once, untimed
        |data: &Vec<u64>| std::hint::black_box(data.iter().sum::<u64>()), // the timed body
    ));
    tourbillon::main_with(registry);
}
```

Bodies that modify the input in place (sorts, in-place compression) need a fresh input every execution: use `bench_with_setup_mut`, which hands the body a clone per execution — that clone is part of the honest measurement. Pick the form by input mutability, not by accident.

### Comparing two implementations

`--compare` pairs two builds of the same bench. To compare two different implementations of one workload in-process — same seconds, shared input, drift cancelled — register an A/B pair:

```rust
fn main() {
    let registry = tourbillon::RegistryBuilder::new()
        // Read-only workload: both implementations borrow one shared
        // input, so no clone cost enters the measured ratio, and the
        // `Fn(&I)` signature makes "the arms must not modify the input"
        // a compile-time guarantee.
        .ab_pair(tourbillon::ab_pair(
            "codec/decode",
            || corpus(),                                          // shared input, built once
            |data: &Vec<u8>| std::hint::black_box(decode_a(data)),
            |data: &Vec<u8>| std::hint::black_box(decode_b(data)),
        ))
        // In-place-mutating workload: each arm receives a fresh clone of
        // the shared input per execution (symmetric on both arms).
        .ab_pair(tourbillon::ab_pair_mut(
            "sort/pdq_vs_heap",
            || (0..20_000).rev().collect::<Vec<u32>>(),
            |mut data: Vec<u32>| { data.sort_unstable(); std::hint::black_box(data); },
            |mut data: Vec<u32>| { heapsort(&mut data); std::hint::black_box(data); },
        ));
    tourbillon::main_with(registry);
}
```

The first routine is the candidate, the second the baseline; the report carries a dedicated A/B table with the interleaved ratio and verdict, and pairs gate `cargo bench` with exit 1 on regression. As with the setup forms, pick the pair form by input mutability: `ab_pair` for read-only bodies, `ab_pair_mut` for bodies that modify their input.

An `improved`/`regressed` verdict — from a pair or from `--compare` — is settled against a second measurement in fresh processes: where the two bodies land in the address space is fixed for the life of a process, and interleaving cancels machine drift but not that placement. The verdict is kept only when the second draw reproduces both its direction and its magnitude; otherwise it is downgraded to `inconclusive (unconfirmed)`, told apart from the sampling cap's `inconclusive (cap)` — a larger budget helps the cap, never an unconfirmed draw. A failed confirmation draw keeps the single-draw verdict under a stderr warning. The confirmation costs one more draw plus two process spawns and is skipped when the first draw plus the spawn floor exceeds a quarter of `--max-time`. Both draws' numbers land in the JSON report's `confirmation` record. Spawned comparison workers also carry a random-length environment pad, equal for both workers of a draw: environment size shifts the initial stack and everything below it, sampling the intra-page placement component that ASLR's page-granular shifts never touch.

### Throughput

Attach per-iteration work volume to display a `throughput` column (SI 1000-based: `B/s`..`PB/s` or `elem/s`..`Pelem/s`) in the table and a `throughput` object (`unit`, `count`, `per_sec`) in JSON output. The column appears only when at least one bench declares throughput.

```rust
// Attribute form: `bytes` or `elements` (mutually exclusive, const u64 expression).
#[tourbillon::bench(bytes = 8192 * 8)]
fn sum_u64s() {
    /* ... */
}

// Programmatic form: chain `.throughput(...)` on `BenchSpec` or `AbPairSpec`.
let spec = tourbillon::bench_with_setup("setup_sum", setup, routine)
    .throughput(tourbillon::Throughput::Elements(65_536));
```

### Benching private functions in `src/`

Dev-dependencies are not visible inside `src/`. Use an optional dependency behind a feature flag instead:

```toml
[dependencies]
tourbillon = { version = "0.2", optional = true }

[features]
bench = ["dep:tourbillon"]
```

```rust
#[cfg_attr(feature = "bench", tourbillon::bench)]
fn internal_helper() {
    /* ... */
}
```

Run with `cargo bench --features bench`.

## Common workflows

```sh
# Re-run on unchanged code: loads every row from cache
cargo bench

# Edit code, then run interleaved A/B comparison against the previous run
cargo bench -- --compare latest

# Compare against an older run by fingerprint prefix
cargo bench -- --compare 9f3a1c

# Compare a different runtime env var's performance, no code change
cargo bench -- --compare latest --worker-env RAYON_NUM_THREADS=1

# Run a single bench: pass its full id as a substring (--list shows all ids)
cargo bench -- sort/insertion

# Filter a group by substring, or exclude specific benches with --skip
cargo bench -- sort --skip insertion

# List all registered bench ids without measuring
cargo bench -- --list

# Force re-measurement
cargo bench -- --no-resume
cargo bench -- --rerun sort

# CI gate: write JSON, suppress table, exit 1 if any benchmark regressed
cargo bench -- --compare latest --json report.json --quiet
```

## How it differs from criterion, divan, and tango

- **criterion.rs**: Mature and full-featured, with HTML plots and reports. Uses fixed warm-up and sample budgets, and requires named baselines for comparisons.
- **divan**: Similar attribute ergonomics, but has no persistent result cache, JSON output, or built-in A/B comparison.
- **tango**: Pioneered the interleaved binary-replay A/B method in Rust that tourbillon's `--compare` mode uses. Unlike tango, tourbillon caches solo results and past executables automatically by binary fingerprint, so `--compare latest` works without managing baseline binaries by hand.

## Measurement honesty

- The clock's real granularity is measured once per run (~1 ms) and recorded as `timer_resolution_ns` in the JSON run document. It feeds the probe's timing clamp, the outlier-trim floor, and the `too_fast` detection; on a coarse clock (VM tick territory) the default `--slice` is raised so one sample spans a thousand ticks. An explicit `--slice` is always respected as parsed.
- On Linux, a once-per-run sysfs census warns when CPU frequency management would distort timings: a non-`performance` cpufreq governor, an active scaling range, or enabled turbo. Warnings go to stderr and persist in `meta.json` and the JSON run document (`environment_warnings`). Missing sysfs paths (VMs, non-Intel machines) are skipped silently; other platforms are a no-op.

- On Unix, two `getrusage` syscalls per bench measure how much of its sampled wall time the process spent in kernel mode. At or above 5% the row is annotated `kernel N%` and the exact share is reported as `kernel_share_pct` in the JSON document and cached with the result: a wall clock dominated by page faults and syscalls is not measuring the bench body. Non-Unix platforms report no share.

## Notes and limitations

- **Benchmark contract**: Everything inside the bench body is timed. Pass inputs and outputs through `std::hint::black_box`, and keep work deterministic for fair A/B pairing.
- **Precision vs. comparison**: The default `--precision 2` (±2%) targets fast daily runs. Pass `--precision 1` (or `0.5`) when you need tighter solo estimates. To detect small (~1%) changes, use `--compare` instead of raising solo precision.
- **CI coverage under sequential stopping**: Sampling stops the moment the CI looks tight, checked after every batch of 4 samples, so the reported interval is conditional on the stopping rule. Batch granularity bounds the peeking but does not remove it (nanobench's simulation of the same problem: 92.9% actual coverage for stopping on one growing sample, 96.0% for two-stage pilot+discard, at a nominal 95%). For publish-grade numbers, use `--precision 1` and, for comparisons, the confirmation draw; a pilot-then-discard mode is a documented candidate, not shipped.
- **Local cache**: History lives in your machine's user cache directory, keyed by workspace path and binary fingerprint. Cross-machine comparisons are rejected, and upgrading `tourbillon` invalidates older caches. By default the newest 8 executables are kept (`--gc`); if a baseline executable has been pruned, `--compare` falls back to stored samples and marks the result as low-confidence.

## Documentation

- Full CLI flags, statistics details, and recipes: [skills/tourbillon/reference/usage.md](skills/tourbillon/reference/usage.md)
- Example suite: [tourbillon/benches/example.rs](tourbillon/benches/example.rs)
