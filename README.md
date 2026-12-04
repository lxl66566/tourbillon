# tourbillon

English | [简体中文](./README-zh_CN.md)

A Rust benchmark harness with persistent binary-level caching and interleaved A/B comparison.

## Features

- **Interleaved A/B comparison.** Two forms: `cargo bench -- --compare latest` compares two builds of the same bench; `tourbillon::ab_pair` compares two implementations of one workload in the same process. Measurement runs interleaved, cancelling machine fluctuations and reaching the target precision with fewer executions. (Approach borrowed from [tango](https://github.com/bazhenov/tango).)
- **Reduced layout bias.** Where code lands in memory affects execution time (the memory layout lottery). When a change is detected, tourbillon automatically re-measures it in fresh processes; in-process A/B pairs compile each arm into several copies at distinct addresses and measure them in rotation. A verdict that fails to reproduce is downgraded to `inconclusive`, not reported as a settled result.
- **Adaptive stopping.** A probe determines the per-batch iteration count, then sampling runs in batches until the 95% confidence interval reaches your target precision (default ±2%). Noisy benchmarks keep sampling up to `--max-time` (default 10s); a benchmark that still does not converge is honestly marked `imprecise`. A default 16-sample floor (`--min-samples`) keeps a few lucky samples from stopping the loop too early.
- **Binary-fingerprint caching, no re-measuring.** Results are stored under a hash of the compiled bench binary and your measurement flags. When code does not change, `cargo bench` loads stored results instead of re-measuring. Interrupted runs resume from the last completed benchmark. No manual baseline management.
- **Easy to adopt, restrained output.** Register benchmarks with `#[tourbillon::bench]`, including private functions in `src/`. Output is one terminal table or one JSON file. No HTML reports, plots, or CSVs.

## Quick start

Add `tourbillon` as a dev-dependency (`cargo add tourbillon --dev`) and disable the default test harness for your bench target:

```toml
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

The first routine is the candidate, the second the baseline; the report carries a dedicated A/B table with the interleaved ratio and verdict, and pairs gate `cargo bench` with exit 1 on regression. As with the setup forms, pick the pair form by what the bodies need: `ab_pair` for read-only bodies, `ab_pair_mut` for bodies that modify their input, and `ab_pair_state` for bodies that keep mutable state across iterations (a reused decoder and output buffer) — each arm is a per-draw factory, so every measurement builds fresh state while the shared input stays identical bytes, and `.with_arm_names("zstdx", "libzstd")` renames the arm ids when implementation names read better than `candidate`/`baseline`. `--no-ab` skips the pair measurements of a run when only the solo arm numbers are wanted.

A `regressed` or `improved` verdict does not rest on one measurement. Where the two routines land in memory is decided once per process, differs from run to run, and easily shifts the result by a few percent — sometimes far more. So a change verdict is measured a second time in fresh processes and kept only when the second run sees the same change at a similar size. When the two runs disagree, the verdict becomes `inconclusive (unconfirmed)`: the change was placement luck, and a bigger time budget will not bring it back. If the re-measurement cannot run at all (a worker crash, say), the first verdict stands, marked `(confirm failed)`; expensive benches skip the re-measurement and keep their single-draw verdict. `--confirm-draws K` (default 1 on comparisons, `0` disables) re-measures K times for stricter gates. On A/B pairs the confirmation resolves cost-adaptively when neither an explicit flag nor a per-pair override (`.confirm_draws(K)`) sets it: a pair whose arms probe cheap-and-micro (microsecond bodies) redraws in-process — the pair loop reruns over freshly built bodies of the same compiled layout copies, at the sampling cost alone, because the fresh-process ceremony (worker spawns, per-worker priming) would dominate the measurement. The lower evidence grade is annotated `(confirm in-process)` in the table rather than hidden: the in-process draw re-checks the verdict against fresh sampling noise and drift without a fresh address-space placement. The same classification also scales the pair's own sampling: each arm's sample lasts about an eighth of the slice instead of the whole slice (never under the clock's thousand-tick floor), because the full-slice probe over-delivers precision on a microsecond body — a grid of micro pairs measures in a fraction of the wall time with unchanged verdicts and reported numbers. An explicit flag or per-pair value is never adjusted by the adaptive scheme.

A second part of this placement lottery is baked into the binary at link time and survives every fresh process. In-process A/B pairs therefore measure each arm through several compiled copies at different addresses (`--layout-copies`, default 8, `0` disables, per-pair override via `.layout_copies(K)`). The copies' diff means are pooled with a random-effects model, so the between-copy spread widens the verdict interval: a tiny real effect settles `unchanged` with an honest interval instead of being vetoed into `inconclusive (placement)` whenever one copy's interval excludes the pooled effect; a real effect settles `changed` once the placement-averaged difference clears the noise band by more than the spread; and a spread that straddles the band with no sampling left to shrink it stops early as `inconclusive (placement)` — a larger budget cannot help, the spread is a property of the binary's layout. The table prints the per-copy range when the copies disagree. On the example suite this retires a fake regression: the `sum_styles` pair, two semantically identical loops, reads `+90%` at a single fixed address pair but `unchanged` (about `+0.1%`) in every duplicated run.

### Throughput

Declare a per-iteration work volume and the report derives a rate from the measured time/iter: a `throughput` column in the table and a `throughput` object in JSON output. The column appears only when at least one bench declares throughput.

Four units, one option per bench (mutually exclusive):

| option          | unit                       | scaling                                        |
| --------------- | -------------------------- | ---------------------------------------------- |
| `bytes`         | `Throughput::Bytes`        | IEC 1024 (`B/s`, `KiB/s`, `MiB/s`, `GiB/s`...) |
| `bytes_decimal` | `Throughput::BytesDecimal` | SI 1000 (`B/s`, `KB/s`, `MB/s`, `GB/s`...)     |
| `bits`          | `Throughput::Bits`         | SI 1000 (`b/s`, `Kb/s`, `Mb/s`, `Gb/s`...)     |
| `elements`      | `Throughput::Elements`     | SI 1000 (`elem/s`, `Kelem/s`, `Melem/s`...)    |

`bytes` follows the IEC convention of memory sizes (`bytes = 1024` reads `1 KiB/s`); disk and network rates belong in `bytes_decimal` or `bits`.

```rust
#[tourbillon::bench(bytes = 8192 * 8)] // 64 KiB per iteration
fn sum_u64s() {
    /* ... */
}

// `args`/`types` expressions may reference the parameter / type
// parameter; the volume is evaluated per entry.
#[tourbillon::bench(args = [64, 1024], elements = n)]
fn takes_n(n: u64) {
    /* ... */
}

// Group-level declaration: applies to every bench inside that does not
// declare its own; the innermost group wins among nested groups.
#[tourbillon::bench_group(name = "hash", bits = 4096)]
mod hash {
    /* ... */
}

// Programmatic form: chain `.throughput(...)` on `BenchSpec` or `AbPairSpec`.
let spec = tourbillon::bench_with_setup("setup_sum", setup, routine)
    .throughput(tourbillon::Throughput::Elements(65_536));
```

The rate inherits the time estimate's uncertainty: wide CIs show as a bracket in the table (`625 MiB/s [618.8..631.3]`) and as `per_sec_lo`/`per_sec_hi` in JSON; tight ones print the point value alone, and a `too_fast` entry prints a dash.

On cloning entries (`bench_with_setup_mut`, the `ab_pair_mut` arms, the attribute `args` entries) the rate includes the clone: the clone runs inside the timing loop by design, so the reported rate is over work+clone. The `clone N%` note and the `clone_share_pct` JSON field carry the share, so a clone-dominated rate is visible without profiling.

### Benching private functions in `src/`

Dev-dependencies are not visible inside `src/`. Use an optional dependency behind a feature flag instead:

```toml
[dependencies]
tourbillon = { version = "0.4", optional = true }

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

## Common commands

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
# (--no-fail-on-regressed keeps the verdicts but exits 0)
cargo bench -- --compare latest --json report.json --quiet
```

## How it differs from criterion, divan, and tango

- **criterion.rs**: Mature and full-featured, with HTML plots and reports. Uses fixed warm-up and sample budgets, and requires named baselines for comparisons.
- **divan**: Similar attribute ergonomics, but has no persistent result cache, JSON output, or built-in A/B comparison.
- **tango**: Pioneered the interleaved binary-replay A/B method in Rust that tourbillon's `--compare` mode uses. Unlike tango, tourbillon caches solo results and past executables automatically by binary fingerprint, so `--compare latest` works without managing baseline binaries by hand.

## Notes and limitations

- **Benchmark contract**: Everything inside the bench body is timed. Pass inputs and outputs through `std::hint::black_box`, and keep work deterministic for fair A/B pairing. Bodies may print and read stdin like any code: during measurement stdout is redirected to stderr (worker subprocesses do the same at startup), so a stray `println!`/`dbg!` cannot corrupt a comparison or the `--json -` document, and a worker body reading stdin sees EOF instead of stealing protocol commands.
- **Precision vs. comparison**: The default `--precision 2` (±2%) targets fast daily runs. Pass `--precision 1` (or `0.5`) when you need tighter solo estimates. To detect small (~1%) changes, use `--compare` instead of raising solo precision.
- **CI coverage under sequential stopping**: sampling stops as soon as the CI looks tight, which biases the interval slightly toward looking precise. Batch granularity bounds this; for publish-grade numbers use `--precision 1`, and for comparisons rely on the confirmation re-measurement.
- **Local cache**: History lives in your machine's user cache directory, keyed by workspace path and binary fingerprint. Cross-machine comparisons are rejected, and upgrading `tourbillon` invalidates older caches. By default the newest 8 executables are kept (`--gc`); if a baseline executable has been pruned, `--compare` falls back to stored samples and marks the result as low-confidence.

## Documentation

- CLI usage, full flag reference, and recipes: [skills/tourbillon/reference/usage.md](skills/tourbillon/reference/usage.md)
- Writing benches and A/B pairs: [skills/tourbillon/reference/writing-benches.md](skills/tourbillon/reference/writing-benches.md)
- Reading output (table, verdicts, JSON schema): [skills/tourbillon/reference/output.md](skills/tourbillon/reference/output.md)
- Measurement machinery and precision tuning: [skills/tourbillon/reference/fine-control.md](skills/tourbillon/reference/fine-control.md)
- Example suite: [tourbillon/benches/example.rs](tourbillon/benches/example.rs)
