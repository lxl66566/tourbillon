# Writing benches with tourbillon

The Rust API: attribute macros, `args`/`types` expansion, throughput, groups, programmatic registration, and cross-implementation A/B pairs. The parent [SKILL.md](../SKILL.md) is the quick reference. [usage.md](usage.md) covers the CLI, [output.md](output.md) reading results, [fine-control.md](fine-control.md) measurement machinery.

## The measured contract

Everything inside the bench body is timed: allocations, construction, drops. There is no `iter_batched` family; the contract is deliberate. Rules:

- Pass inputs and results through `std::hint::black_box` at the boundary. The attribute macros black-box `args` values and the body result automatically; plain bodies call it themselves.
- Bodies must be deterministic — comparison pairs two builds of the binary and assumes identical work. Fixed seeds or fixed inputs (a `LazyLock` static is idiomatic).
- The iteration count is fixed for the whole run, so body cost must not depend on a call counter.

A body may print and read stdin; during measurement stdout is redirected to stderr, and in `--compare` workers stdin points at the null device and protocol lines carry a random token, so prints never pollute the reports and stdin reads see EOF. Printing inside the timing loop is measured work — keep bodies quiet.

## Plain bench

```rust
#[tourbillon::bench]
fn sum_u64s() {
    static DATA: LazyLock<Vec<u64>> = LazyLock::new(|| (0..8192).map(|i| i * 2 / 3).collect());
    black_box(DATA.iter().sum::<u64>());
}
```

The static initializes in the probe's priming round, whose timing is discarded, so even an init far above `--slice` stays outside the estimate.

## `args`: one entry per value

```rust
#[tourbillon::bench(args = [100, 10_000])]
fn takes_n(n: u64) { /* ... */ }
```

Registers `takes_n/100` and `takes_n/10_000`. Each value is built once lazily and cloned per execution through `black_box`, so the type must be `Clone + 'static` and the function takes exactly one argument with an explicit type (`impl Trait` rejected). The clone runs inside the timing loop; the run measures it once and reports its share as a `clone N%` note (at `--share-threshold`, default 5%) and a `clone_share_pct` JSON field. For read-only bodies over expensive inputs, keep the clone out of the measurement with one `bench_with_setup` per value registered from `fn main()` — the attribute surface has no `args`+setup form.

## `types`: generic monomorphization

```rust
#[tourbillon::bench(types = [u32, u64])]
fn accumulate<T: Default + std::ops::Add<Output = T> + From<u8> + Copy>() { /* ... */ }
```

One entry per listed type, ids suffixed with the rendered type (`accumulate/u32`). The function is generic over exactly one type parameter, takes no runtime parameters, and creates values inside the body. `args` and `types` are mutually exclusive; a generic bench without `types` is a compile error.

## Naming and grouping

`name = "..."` overrides the id segment. `#[tourbillon::bench_group(name = "sort", tags = [...])]` on a module prefixes all benches inside; nested groups accumulate (`sort/stable/quick`); the default group name is the module name. Full ids look like `group/subgroup/name/value`. `tags` are listed by `--list`, carried in the JSON document, and matched by `tag:` patterns. Macro limitations: async fns, extern-ABI fns, and methods are rejected at compile time; generated code references `::tourbillon` by absolute path, so renaming the dependency is unsupported.

## Throughput declaration

A per-iteration work volume turns time/iter into a rate (`throughput` table column, JSON `throughput` object). Four mutually exclusive units:

```rust
#[tourbillon::bench(bytes = 8192 * 8)]        // IEC 1024: B/s, KiB/s, MiB/s, GiB/s, ...
#[tourbillon::bench(bytes_decimal = 1500)]    // SI 1000: B/s, KB/s, MB/s, GB/s, ...
#[tourbillon::bench(bits = 8000)]             // SI 1000: b/s, Kb/s, Mb/s, Gb/s, ...
#[tourbillon::bench(elements = 1024)]         // SI 1000: elem/s, Kelem/s, Melem/s, ...
```

`bytes` is the IEC memory convention; disk and network rates belong in `bytes_decimal` or `bits` — the wrong ladder changes the number, not just the suffix. `args`/`types` entries may reference the parameter or type parameter, evaluated once per entry at first use:

```rust
#[tourbillon::bench(args = [64, 1024], bytes = 4 * n)]
fn over_buffer(n: u64) {}

#[tourbillon::bench(types = [u32, u64], bytes = ::std::mem::size_of::<T>() as u64 * 4)]
fn over_words<T>() {}
```

A group-level declaration covers contained benches that declare none; the innermost group wins, a bench-level declaration overrides all. The rate inherits the time CI (`per_sec_lo`/`per_sec_hi`); on cloning entries it includes the clone by design. Rendering: [output.md](output.md).

## Benching private code in `src/`

Dev-dependencies do not resolve inside `src/`; use the optional regular dependency pattern (`cargo add tourbillon --optional`):

```toml
[features]
bench = ["dep:tourbillon"]
```

```rust
#[cfg_attr(feature = "bench", tourbillon::bench)]
fn internal_fn() { /* ... */ }
```

Run with `cargo bench --features bench`. Without the feature the registry comes up empty and the binary prints that hint.

## Programmatic registration

For dynamic cases the attribute cannot express, build specs and pass them to `main_with`:

```rust
fn main() {
    let registry = tourbillon::RegistryBuilder::new()
        .bench(tourbillon::bench_fn("dyn/counter", || {
            black_box(compute_on_dynamic_input());
        }));
    tourbillon::main_with(registry);
}
```

- `bench_fn(id, f)`: `f` is one execution of the body.
- `bench_with_setup(id, setup, routine)`: `setup` runs once outside the timing loop; each timed call receives a `black_box`ed reference. Nothing clones inside the loop, so the input only needs `'static`, and the `FnMut(&I)` signature makes the read-only contract a compile-time guarantee.
- `bench_with_setup_mut(id, setup, routine)`: the in-place-mutating form — each timed call receives a `black_box`ed clone (`Clone + 'static`), part of the honest measurement. Read-only bodies (hash, parse, sum) belong in `bench_with_setup`; in-place-mutating bodies (sorts, in-place compression) in `bench_with_setup_mut`.
- Cloning entries (`bench_with_setup_mut`, `ab_pair_mut` arms, attribute `args`) get a clone probe: the measured share is reported as a `clone N%` note and `clone_share_pct` JSON field (cached rows re-read the persisted share). The estimate is never adjusted — the clone's cache interference is not time-additive with the body, so subtracting clone time would only inflate the CI.
- Chain `.group(["sort"])`, `.tags([...])`, `.min_samples(n)` (a per-bench sample floor; see [fine-control.md](fine-control.md)), and `.throughput(tourbillon::Throughput::Bytes(n) | BytesDecimal(n) | Bits(n) | Elements(n))` on any `BenchSpec`. Programmatic ids and groups are independent — keep the id's group prefix consistent when the canonical form matters.
- Programmatic benches run after statically registered ones, and the plan must be identical on every execution of the binary: comparison workers re-run the same entry point, are addressed by plan index, and verify the served bench id in the handshake. Never make registration depend on environment state or randomness.

## Cross-implementation A/B pairs

`--compare` answers "this build vs a stored build, same bench"; A/B pairs answer "implementation A vs B on identical input, right now" (zstdx vs libzstd, std sort vs a hand-rolled sort), interleaving two callables alternately in the same process so machine drift cancels.

```rust
fn main() {
    let mut builder = tourbillon::RegistryBuilder::new();
    // Read-only workload: routines borrow the shared input.
    builder = builder.ab_pair(tourbillon::ab_pair(
        "decode/n20_000",
        || corpus(20_000),                       // built once per pair
        |data: &Vec<u8>| { black_box(decode_a(data)); },
        |data: &Vec<u8>| { black_box(decode_b(data)); },
    ));
    // In-place-mutating workload: ab_pair_mut, routines take an owned clone.
    tourbillon::main_with(builder);
}
```

- `setup` builds the input once, lazily; by-ref arms borrow the same built value, `_mut` arms clone it, so both arms provably consume identical input bytes.
- Pick the pair form by input mutability, like `bench_with_setup` vs `_mut`. `ab_pair` routines are `Fn(&I)` (nothing clones in the loop; read-only by signature); `ab_pair_mut` routines are `Fn(I)` (a `black_box`ed clone per execution). For read-only workloads `_mut` is a measurement hazard: the symmetric clone pulls the ratio toward 1.0 — a genuine 2x gap over an input whose clone costs as much as the bodies reads `unchanged`.
- The first routine is the **candidate**, the second the **baseline**; `regressed` means the candidate is slower, and swapping the arguments flips the verdict. `.with_arm_names("zstdx", "libzstd")` renames the arm ids (default `candidate`/`baseline`) — naming only. `.group(["codec"])` and `.tags(["core"])` set the group path and tags for the pair and both arms; the tags select the pair and both arms under `tag:` patterns.
- The routines must be `Fn` (no captured mutable state): the same instance serves both arm benches and the interleaved pair. For stateful bodies use [`ab_pair_state`](#stateful-arms-ab_pair_state); two ordinary benches lose the drift cancellation.

One registration expands into three things: `<id>/candidate` and `<id>/baseline` are ordinary solo benches — measured, persisted, resumed as `cached`, filterable, comparable with `--compare`; the pair itself is measured fresh in every run that selects it (each arm probes independently, then the two bodies sample in lock-step, alternating order per pair), and its verdict is an interleaved ratio, never a difference of cached arm results — pairs never resume, `--no-ab` skips the pair measurements while the arms still report as solo benches, and pair records go to the run document's `ab` array only. Filters select pairs by pair id with the same pattern semantics as bench ids.

Per-pair rigor knobs on the `AbPairSpec` override the CLI flags and the cost-adaptive confirmation default (see [fine-control.md](fine-control.md)): `.layout_copies(K)`, `.confirm_draws(K)` (a skip by the adaptive default is annotated `skipped-for-cost`; an explicit `0` is the caller's choice, unannotated), and `.min_pairs(N)` (the pair loop's sample floor).

### Stateful arms: `ab_pair_state`

Bodies that keep mutable state across a draw's iterations (a reused decoder and output buffer) cannot be `Fn`; the stateful form takes a per-draw factory per arm: `ab_pair_state(id, setup, candidate_factory, baseline_factory)`. `setup` builds the input once, lazily, and each factory call receives an `Arc` handle to it, so both arms consume identical input bytes without the input type needing `Clone`; a body that must modify the input clones it inside the timing loop, part of the honest measurement. The factories are `Fn`, called once per measurement draw — the solo arm start, every layout copy, every confirmation redraw, every worker replay — so state is rebuilt inside them and reused across that draw's iterations. The harness black-boxes nothing inside the body.
