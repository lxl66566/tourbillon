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
tourbillon = "0.1"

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

### Programmatic registration

For dynamic cases the attribute cannot express, build specs and pass them to `main_with`:

```rust
fn main() {
    let registry = tourbillon::RegistryBuilder::new()
        .bench(tourbillon::bench_fn("dyn/counter", || {
            black_box(compute_on_dynamic_input());
        }))
        .bench(tourbillon::bench_with_setup(
            "sort/setup_sum",
            || (0..65_536).map(u64::from).collect::<Vec<u64>>(), // once, untimed
            |data: Vec<u64>| black_box(data.iter().sum::<u64>()), // timed body
        ));
    tourbillon::main_with(registry);
}
```

- `bench_fn(id, f)`: `f` is one execution of the body.
- `bench_with_setup(id, setup, routine)`: `setup` runs once outside the timing loop; each timed call receives a `black_box`ed clone of its output, so the input type must be `Clone + 'static`.
- Programmatic benches run after statically registered ones. The plan must be identical on every execution of the binary: comparison workers are spawned as child processes that re-run the same entry point, are addressed by plan index, and verify the served bench id in the handshake. Never make programmatic registration depend on environment state or randomness.

## Benching private code in `src/`

Dev-dependencies do not resolve inside `src/`, so use the optional regular dependency pattern:

```toml
[dependencies]
tourbillon = { version = "0.1", optional = true }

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

Each bench goes through:

1. **Probe.** A doubling search finds an iteration count whose batch takes about `--slice` (default 5 ms, floor 100 µs). The probe's first round is a priming call whose timing is discarded, so a one-time init in the first body call (a `LazyLock` corpus read) cannot collapse the search to `iters = 1`; genuinely slow functions still settle there. The probe rounds double as the only warm-up.
2. **Sampling.** Batches of 4 samples, each timing `iters` executions. Per-iteration values feed a Welford accumulator.
3. **Stopping.** After each batch: stop when the CI half-width drops below `--precision` of the mean; stop and report `imprecise` when `--max-time` (default 10 s) or 100k samples is hit; report `too_fast` when all samples sit within timer resolution.

The CI is a t-interval at `--confidence` (default 95%) over Tukey-trimmed samples (1.5×IQR fences). Raw untrimmed samples are always persisted; the estimate records how many were trimmed.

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

`--noise-threshold` is independent of sampling precision: it is the band inside which a difference counts as `unchanged`. Set it to `0` to make any CI-excluded-from-zero difference significant, at the cost of flagging noise.

## History: keys, resume, retention

Results live in a machine-local cache, never in `target/` or the repo:

```
<user cache>/tourbillon/workspaces/<ws-key>/runs/<fingerprint>/
  meta.json                 run identity: argv, session times, full-plan bench id list
  results/<bench-key>.json   one file per bench: raw samples, estimate, duration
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
- `inconclusive`: the time cap was hit first.

Exit codes: 0 for a normal run (unchanged verdicts included), 1 when any verdict is `regressed` (CI-friendly), 2 for usage/IO errors. This makes `--compare` a drop-in gate.

`--worker-env KEY=VAL` (repeatable) sets environment variables in the candidate worker only, e.g. A/B a runtime config flag against the cached baseline that keeps the parent's environment: `--worker-env RAYON_NUM_THREADS=1`. `KEY=` with an empty value clears the variable. It has no effect in the loaded fallback, where the candidate side is the parent's own run.

## Output

The human table (suppressed by `--quiet`, or by `--json -`):

```
benchmark      │ time/iter  95% CI         │ samples
───────────────┼───────────────────────────┼────────
takes_n/10_000 │  1.416 µs  [1.408..1.425] │       4
sort
└─ insertion   │    611 ns  [610..612]     │       4
```

Compare runs insert `Δ vs <fp>` and a verdict column after time/iter. Colors: green `improved`, red `regressed`, yellow `inconclusive`/`cached`; `--color never` disables, `auto` follows the terminal. The note column appears only when at least one bench has one, and carries `imprecise` (cap hit), `too fast`, `cached`, and `†cross-session` (with a footer explaining the low-confidence caveat).

On narrow terminals the table shrinks by priority: the `note` column drops first, then `samples` (and likewise per-bench ids never truncate before those columns are gone); only then do long ids truncate with `…`, keeping an 8-column floor. On a standard 80-column compare table with notes, the note column drops instead of the id column collapsing.

Machine output is one JSON document per run: `--json <path>` writes a file, `--json -` writes pure JSON to stdout with the table suppressed. The document carries run metadata (fingerprint, config, baseline), per-bench results with raw samples and provenance (`measured`/`cached`), and full comparison records. Field names are stable per schema version, so scripts can key on them.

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
| `--max-time <dur>`              | wall-time cap per bench (default 10s)                             |
| `-h`, `--help`                  | print help                                                        |

Measurement-affecting flags (`--slice`, `--precision`, `--confidence`, `--noise-threshold`, `--max-time`) are hashed into the cache key; the rest never invalidate stored results.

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
