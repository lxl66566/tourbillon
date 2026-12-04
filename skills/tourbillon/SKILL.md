---
name: tourbillon
description: Quick-start guide for the tourbillon benchmarking crate, running benchmarks, comparing against history, and repo conventions for agents. Read when using or contributing to this crate.
---

# tourbillon

Lean adaptive benchmarking harness for Rust. Three ideas replace fixed budgets and named baselines:

1. **Adaptive sampling** — a probe picks an iteration count, then sampling runs until the confidence interval is tight enough. Stable benches finish in a handful of samples; noisy ones keep sampling and report honestly when the time cap is hit.
2. **Fingerprint history** — results are stored under a hash of the bench binary itself. Re-running unchanged code loads stored results instead of re-measuring. No baseline names, no commit tracking.
3. **Interleaved comparison** — `--compare` re-runs the cached baseline executable back to back with the current one, alternating order per pair, so machine drift hits both sides equally; `ab_pair` does the same in-process for two implementations of one workload.

A runnable example suite ships with the crate as a `[[bench]]` target (harness-free, registered through the same macros as user benches).

## Quick start

Bench target plus one stanza in `Cargo.toml` (dependency via `cargo add tourbillon --dev`):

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

## Daily loop

```sh
cargo bench                          # measure, persist, print table
cargo bench                          # unchanged code: every row loads as cached
cargo bench -- --compare latest      # A/B against the most recent run
```

Zero flags needed for the default flow. Benching private code in `src/` needs the optional-dependency pattern; the measured contract (everything in the body is timed) and all macro options are covered in [writing-benches.md](reference/writing-benches.md).

## Reference index

- [usage.md](reference/usage.md) — CLI: bench target setup, filtering, full flag reference, fingerprint history and resume, `--compare`, `--worker-env`, and the other flows.
- [writing-benches.md](reference/writing-benches.md) — API: bench macros, `args`/`types` expansion, throughput declaration, groups, programmatic registration, A/B pairs.
- [output.md](reference/output.md) — reading results: human table, notes and verdicts, JSON schema, exit codes.
- [fine-control.md](reference/fine-control.md) — measurement machinery: sampling and calibration, sample floors, precision guidance, noise threshold, confirmation draws, layout copies, the cost-adaptive confirmation default.

## For agents working in this repo

- Work management: todograph todo entries (pick/done discipline) when the surrounding repo provides them.
- Validation: cargo build/test/clippy under the shared machine lock (`flock -s /tmp/myflock.lock`), real measurement runs (`cargo bench`) under the exclusive lock (`flock -x`), both with explicit timeouts. `cargo fmt`, `tombi format .`, `cargo clippy --workspace --all-targets -- -D warnings` before every commit.
- Known limits: history is machine-local by design; harness upgrades invalidate history (the harness is inside the hashed binary); cross-session comparisons are labeled low-confidence and prefer replay interleave.
