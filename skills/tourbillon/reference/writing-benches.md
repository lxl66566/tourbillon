# Writing benches with tourbillon

The Rust API: attribute macros, `args`/`types` expansion, throughput declaration, groups, programmatic registration, and cross-implementation A/B pairs. The parent [SKILL.md](../SKILL.md) is the quick reference; [usage.md](usage.md) covers the CLI, [output.md](output.md) reading results, [fine-control.md](fine-control.md) measurement machinery. A runnable example suite ships with the crate as a `[[bench]]` target.

## The measured contract

Everything inside the bench body is timed: allocations, construction, drops. There is no `iter_batched` family; the contract is deliberate. Rules that keep numbers trustworthy:

- Pass inputs and results through `std::hint::black_box` at the boundary. The attribute macros black-box `args` values and the body result automatically; plain bodies call it themselves.
- Bodies must be deterministic. Comparison pairs two builds of the binary and fair pairing assumes identical work. Use fixed seeds or fixed input data (a `LazyLock` static is idiomatic for expensive inputs).
- The iteration count is fixed for the whole run so samples stay comparable; body cost must not depend on a call counter.

### Body I/O is free but never reaches the harness's channels

A bench body may print and read stdin like any other code — the harness never makes "the body must be silent" part of the contract:

- During measurement, stdout is redirected to stderr. A `println!`/`dbg!` in the body (or in a dependency it calls) lands on stderr, where it stays visible; it never mixes into the report tables or the `--json -` document, which stay pure on stdout.
- In `--compare` runs, bodies execute in worker subprocesses whose stdin/stdout are the RPC channel. At worker startup the channel is moved to private stream copies, stdin points at the null device and stdout at stderr: a body reading stdin sees EOF instead of stealing protocol commands or hanging, its prints go to stderr, and protocol lines carry a per-spawn random token so stray output on the channel itself is ignored rather than parsed as a reply.

Printing inside the timing loop is still part of the measured work, which is reason enough to keep bodies quiet.

## Plain bench

```rust
#[tourbillon::bench]
fn sum_u64s() {
    static DATA: LazyLock<Vec<u64>> = LazyLock::new(|| (0..8192).map(|i| i * 2 / 3).collect());
    black_box(DATA.iter().sum::<u64>());
}
```

The static initializes in the probe's priming round, whose timing is discarded before the iteration count is chosen (the estimate divides total sample time by iterations), so even an init far above `--slice` lands outside the estimate and cannot collapse the run to single-iteration samples.

## `args`: one entry per value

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

This registers two entries, `takes_n/100` and `takes_n/10_000`. Each value is built once lazily and cloned per execution through `black_box`, so the value type must be `Clone + 'static`. The function must take exactly one argument with an explicit type (`impl Trait` parameters are rejected).

The clone runs inside the timing loop, and every `args` entry carries a clone probe: like `bench_with_setup_mut`, the run measures the per-execution clone once and reports its share — a `clone N%` note on the row at or above `--share-threshold` (default 5%), and a `clone_share_pct` field in the JSON document always. The share never adjusts the estimate; it informs. For read-only bodies over expensive inputs, keep the clone out of the measurement entirely with one `bench_with_setup` per value, registered from `fn main()` — the attribute surface has no form combining `args` with setup outside the loop:

```rust
fn main() {
    let sizes = [100u64, 10_000];
    let registry = sizes.iter().fold(tourbillon::RegistryBuilder::new(), |builder, &n| {
        builder.bench(tourbillon::bench_with_setup(
            &format!("takes_n/{n}"),
            move || (0..n).map(|i| i * 3 / 2).collect::<Vec<u64>>(),
            |data: &Vec<u64>| black_box(data.iter().sum::<u64>()),
        ))
    });
    tourbillon::main_with(registry);
}
```

## `types`: generic monomorphization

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

## Sample floors: `min_samples`

A body whose draws can land in distinct modes (bimodal channels, allocator warm-up) otherwise stops on whichever mode the first draws hit — that mode is itself stable, so 4-8 samples meet the precision target and the loop ends with a misleadingly tight CI naming one mode. A floor keeps the loop sampling toward the other modes; the solo default floor is 16, and a larger floor is the author's opt-in:

```rust
#[tourbillon::bench(min_samples = 32)]
fn bimodal_channel() { /* ... */ }
```

- Attribute: `min_samples = <n>` on `#[bench]`. Programmatic: chain `.min_samples(n)` on a `BenchSpec`. A per-bench floor only raises the effective floor: `min_samples = 0` leaves it at the CLI's value, so disabling entirely is `--min-samples 0`'s job.
- A/B pairs: chain `.min_pairs(n)` on the `AbPairSpec` — the same floor for the pair loop. There is no `--min-pairs` CLI flag.
- The floor rides the binary fingerprint: changing it rebuilds and re-fingerprints the binary, so it re-measures without churning the stored `config_hash`. The CLI's `--min-samples N` combines with it by maximum and hashes into `config_hash` instead.
- A floor is honest, not magic: on a bimodal body it may end `imprecise` (or `inconclusive (cap)`) at the budget rather than guessing one mode — that is the correct failure mode. The machinery: [fine-control.md](fine-control.md).

## Naming and grouping

`name = "..."` overrides the id segment. `#[tourbillon::bench_group(name = "sort", tags = [...])]` on a module prefixes all benches inside; nested groups accumulate (`sort/stable/quick`). The default group name is the module name; benches record their `module_path!()`, so a group applies to everything lexically inside the module. Full ids look like `group/subgroup/name/value`.

`tags = ["slow"]` is stored on the registry entry and the bench meta (attribute and programmatic entries alike), listed by `--list` (` [tag, ...]` after the id), carried as a `tags` array in the JSON run document, and matched by `tag:` patterns on the positional filter, `--skip`, and `--rerun` (a bench matches when any of its tags matches; benches without tags never match one).

Macro limitations to know: async fns, extern-ABI fns, and methods are rejected at compile time; generated code references `::tourbillon` by absolute path, so renaming the dependency is not supported.

## Throughput declaration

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

`args` and `types` entries may reference the parameter or the type parameter; the expression is evaluated once per entry, at most once per process at the entry's first use (registry composition defers it, so a run or worker process builds only the entries it actually measures), against the same lazily built value / concrete type the entry runs with:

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

The rate inherits the time estimate's uncertainty: the CI on the mean maps monotonically to a rate CI (`count * 1e9 / ci.hi .. count * 1e9 / ci.lo`), reported as `per_sec_lo`/`per_sec_hi` in the JSON `throughput` object. On cloning entries (`bench_with_setup_mut`, `ab_pair_mut` arms, attribute `args` entries) the rate includes the clone — the clone runs inside the timing loop by design, so the honest rate is over work+clone; the `clone N%` note and `clone_share_pct` JSON field carry the share. How the rate renders in the table: [output.md](output.md).

## Benching private code in `src/`

Dev-dependencies do not resolve inside `src/`, so use the optional regular dependency pattern (`cargo add tourbillon --optional`):

```toml
[features]
bench = ["dep:tourbillon"]
```

```rust
#[cfg_attr(feature = "bench", tourbillon::bench)]
fn internal_fn() { /* ... */ }
```

Run with `cargo bench --features bench`. If you forget the feature, the registry comes up empty and the binary prints that hint instead of failing.

## Programmatic registration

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
- Clone-share visibility: for the entries whose timed body clones a harness-built value (`bench_with_setup_mut`, the `ab_pair_mut` arms, and attribute `args` entries) the harness measures the per-execution clone once per measured entry and reports its share of the per-iteration estimate — a `clone N%` note on the row when the share reaches 5%, and a `clone_share_pct` field in the JSON document always (so CI can catch a share that crept up). Cached rows re-read the persisted share and never re-measure it. The estimate itself is never adjusted: the clone's bandwidth and cache interference is not time-additive with the body, so subtracting clone time would only inflate the CI. The measurement stays work+clone; the annotation informs.
- Programmatic identity: chain `.group(["sort"])` and `.tags(["slow", "nightly"])` on any `BenchSpec`. Attribute benches derive both from `#[bench_group]` and compose the id from the group; programmatic ids and groups are independent (the id is never recomposed from the group), so keep the id's `group/.../name` prefix consistent when the canonical form matters. Tags are listed by `--list`, carried in the JSON run document, and matched by `tag:` patterns (positional filter, `--skip`, `--rerun`).
- Programmatic throughput: chain `.throughput(tourbillon::Throughput::Bytes(n) | BytesDecimal(n) | Bits(n) | Elements(n))` on `BenchSpec` or `AbPairSpec`.
- Programmatic benches run after statically registered ones. The plan must be identical on every execution of the binary: comparison workers are spawned as child processes that re-run the same entry point, are addressed by plan index, and verify the served bench id in the handshake. Never make programmatic registration depend on environment state or randomness.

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
- The routines must be `Fn` (no captured mutable state): the same instance serves both arm benches and the interleaved pair. For stateful bodies (a reused decoder and output buffer), use [`ab_pair_state`](#stateful-arms-ab_pair_state) below; two ordinary benches would lose the interleaved pair's drift cancellation, which is the reason to use a pair at all.
- `.with_arm_names("zstdx", "libzstd")` renames the two arm ids to `<id>/zstdx` and `<id>/libzstd` (default `candidate`/`baseline`). Naming only: the first routine stays the candidate, `regressed` still means it is slower, and every rigor knob is unchanged. Empty or equal names are rejected at registration.
- `.group(["codec"])` and `.tags(["core"])` set the group path and tags carried by the pair and both arm benches, like `group`/`tags` on a `BenchSpec`. The pair id is never recomposed from the group. The tags select the pair and both arms under `tag:` patterns (positional filter, `--skip`, `--rerun`).

### What a run measures

One `ab_pair` registration expands into three things:

1. `<id>/candidate` and `<id>/baseline` — ordinary solo benches: measured normally, persisted, resumed as `cached`, filterable, and comparable across builds with `--compare` like any bench.
2. The pair itself — measured fresh in **every** run that selects it, solo or compare mode alike: each arm probes independently (asymmetric arms run at their own iteration counts), then the two bodies are sampled in lock-step, alternating order per pair. The verdict is an interleaved ratio, never a difference of cached arm results — `--no-resume` and `--rerun` do not apply to pairs, because pairs never resume. `--no-ab` skips the pair measurements of a run entirely (a convenience for runs that only want the solo arm numbers): the arms still measure and report as ordinary benches, and the run document omits the `ab` array.

Filters select pairs by pair id with the same pattern semantics as bench ids (a plain substring, with `^`/`$` anchoring the pattern to the id's start/end): `cargo bench -- sort/n20000` runs the pair `sort/n20000` plus its two arm benches; `--skip` excludes the same way. `--list` prints pair ids next to their arms.

Pair records go to the run document only (the `ab` array), including the raw per-pair sample arrays — the arms persist their own solo samples, and the ratio is always re-measured, so there is nothing to resume.

Per-pair rigor knobs on the `AbPairSpec` override both the CLI flags and the cost-adaptive defaults (which drop the copy sweep and the confirmation redraw on a cheap-and-micro pair — see [fine-control.md](fine-control.md)):

- `.layout_copies(K)` — layout copies each arm is measured at (`0` disables duplication).
- `.confirm_draws(K)` — confirmation draws settling a change verdict (`0` disables). A change verdict skipped by the *adaptive default* is annotated `skipped-for-cost`; an explicit `0` here is the caller's choice and stays unannotated.
- `.min_pairs(N)` — the pair loop's sample floor (see [Sample floors](#sample-floors-min_samples)).

Layout duplication (`--layout-copies`) applies to pairs the same way. How the pair table and `ab` JSON records render: [output.md](output.md).

### Stateful arms: `ab_pair_state`

Bodies that keep mutable state across a draw's iterations (a reused decoder and output buffer matching a bulk workload's semantics) cannot be `Fn`. The stateful pair form takes a per-draw factory per arm instead, so every measurement — the solo arm start, every layout copy, every confirmation redraw, every worker replay — builds fresh state:

```rust
builder = builder.ab_pair(tourbillon::ab_pair_state(
    &format!("decode/n{n}"),
    || corpus(n),                          // shared input, built once per pair
    |data: Arc<Vec<u8>>| {                 // per-draw candidate factory
        let mut decoder = Decoder::new();  // fresh state per draw
        let mut out = Vec::with_capacity(n);
        move || {
            out.clear();
            decoder.decode(&data, &mut out);
            black_box(&out);
        }
    },
    |data: Arc<Vec<u8>>| { /* baseline factory, same shape */ },
));
```

- `setup` builds the input once, lazily, outside every timing loop, and each factory call receives an `Arc` handle to it — shared immutable access, cheap to hand to every draw — so both arms still provably consume identical input bytes without the input type needing `Clone`. A body that must modify the input clones it inside the timing loop, and that clone is part of the honest measurement like `ab_pair_mut`'s.
- The factories are `Fn` and are called once per measurement draw, so any state is rebuilt inside them; the mutable state lives in the returned body and is reused across that draw's iterations — exactly the reused-decoder shape the `Fn` forms cannot express.
- The body is the factory's own: the harness black-boxes nothing inside it, so pass the input and results through `black_box` at the body's boundary, like a plain `bench_fn` body.
- Layout copies work like on the `Fn` forms: each copy is one fresh factory build, monomorphized over the concrete body so the body code is duplicated at K addresses; every copy starts from fresh state (see [fine-control.md](fine-control.md)).
- The `Fn` forms stay preferable when they fit: their per-execution input boundary is a compile-time read-only guarantee plus a `black_box`, stronger than the convention a stateful body upholds itself.
