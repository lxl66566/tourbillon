# Dependency and UX research for tourbillon

> Historical snapshot: written against the tree at research time; facts about external projects hold as written, while tourbillon-specific references (code paths, documents) may have drifted since.

Research date: 2026-12-01. All dependency trees measured with `cargo tree -e normal` against a scratch crate (crates downloaded fresh), so versions are current as of today. Facts marked "verified" were reproduced locally on Windows with cargo 1.102 nightly.

## Baseline: what we are replacing

criterion 0.8.2 pulls roughly 90 transitive crates (normal deps): clap 4.6 + anstream/anstyle chain, ciborium + serde + serde_derive (proc-macro), csv, plotters + its backends, itertools, oorandom, rayon, regex, walkdir, and more. This is the bloat we explicitly reject. For scale: divan 0.1.21, itself not particularly lean, sits at 34 crates because it uses full clap and regex-lite.

Dependency count is the yardstick for every decision below. Guiding targets: fewer than ~15 transitive runtime crates, no proc-macro in the runtime graph, and proc-macros confined to the one-time-built attribute crate.

## 1. TUI table rendering

Requirement: borders, alignment, colors, correct unicode width, no runtime terminal dependency beyond ANSI codes.

| Option | Deps (measured) | Notes |
|---|---|---|
| comfy-table 8.0.1 (default) | crossterm 0.29 (+ bitflags, crossterm_winapi, winapi, parking_lot, windows-link, document-features, litrs), unicode-segmentation 1.13, unicode-width 0.2.3 | crossterm alone is ~10 crates; the terminal-state machinery we do not need |
| comfy-table 8.0.1 (default-features = false) | unicode-segmentation 1.13, unicode-width 0.2.3 | Color API (`Cell::fg`/`bg`) is gated behind `tty` = crossterm |
| tabled 0.22.0 (default) | papergrid 0.18 (bytecount, fnv, unicode-width), tabled_derive 0.12 (proc-macro: syn 2, quote, proc-macro2, heck), testing_table | geared to derive-based struct tables; a derive proc-macro in the rendering path is pointless for us |
| hand-rolled on unicode-width 0.2.3 | unicode-width only (zero deps) | criterion and divan both hand-roll their report rendering |

The deciding experiment (verified): comfy-table with `default-features = false` mis-measures cells that contain embedded ANSI codes. A cell holding `\x1b[32m1.234 ns\x1b[0m` inflated the column to the escape-sequence byte length, breaking alignment:

```
| bench_a                | [32m1.234 ns[0m |
| bench_b_with_long_name | 56.78 ns          |
```

Correct handling of embedded ANSI requires comfy-table's `custom_styling` feature, which pulls ansi-str, console, litrs and re-enables crossterm — right back into bloat. Meanwhile the native color API needs `tty` (crossterm). So comfy-table gives us either "tiny but no colors" or "colors but crossterm-size". For a bench report whose colors encode regression/improvement, that is a real gap, not a nice-to-have.

Recommendation: hand-rolled table on top of unicode-width. A bench report table has a fixed shape (name column + fixed stat columns, fixed rows, no wrapping needed — long names get truncated against the terminal width), so the classic justifications for a table crate (dynamic arrangement, wrapping, user-provided content) do not apply. We emit the ANSI codes ourselves, so we always know the visible width and can account for it exactly — this is precisely the part a table library cannot do cheaply. Prior art: criterion's `report` module and divan's `tree_painter` (~450 lines) are both hand-rolled. Cost: ~200-300 lines we own and property-test against unicode-width. Caveat to document in our code: width per char is not grapheme width (emoji with ZWJ) — acceptable for numeric stat tables, and stricter than divan which uses plain `chars().count()`.

## 2. JSON output and baseline storage

Requirement: stable schema, human-diffable output file and the same format for stored baselines (criterion uses binary ciborium here, which is part of its bloat); we must both write and read it (--save-baseline / --compare / --resume).

| Option | Deps (measured) | Notes |
|---|---|---|
| serde + serde_json with derive | serde 1.0.229, serde_core, serde_derive (proc-macro: syn, quote, proc-macro2), serde_json 1.0.154, itoa 1.0.19, memchr 2.8.3, zmij 1.0.23 | proc-macro in runtime graph for no benefit — our schema is not derived from user types |
| serde_json 1.0.154 without derive | serde_json, serde_core 1.0.229, itoa, memchr, zmij (5 crates, all tiny, no proc-macros) | full spec-correct parse and format; zmij is dtolnay's float-formatting crate (ryu successor), itoa for integers |
| hand-rolled writer + parser | zero deps, ~350 lines | writer is easy and safely testable (escape `"` `\` control chars, std's `Display for f64` is already shortest-round-trip); the parser is where correctness risk actually lives (number grammar, unicode escapes) |
| hand-rolled writer + tinyjson 2.5.1 for reading | zero deps | parser is ~600 lines, unmaintained since 2022; rejected for staleness alone |

Recommendation: serde_json without derive, used for both writing and reading via `serde_json::Value` against our own versioned schema. The escaping risk the "hand-rolled" option is supposed to save us from is concentrated in the writer, which is the trivial half; the reader is the risky half and serde_json removes it for the price of five tiny pure-Rust crates and roughly a second of clean-build time. The schema stays ours — we never expose serde types in the public API, so swapping the serializer later is invisible to users. If the dep budget ever demands zero, the hand-rolled writer + serde_json-free parser split can come later; do not pay that cost up front.

## 3. CLI parsing

Required surface: positional filters, --save-baseline/--compare/--baseline NAME, --warm-up-time/--measurement-time/--confidence-level/--sample-size, --json, --resume, --list, --test, --color, --quiet.

| Option | Deps (measured) | Notes |
|---|---|---|
| lexopt 0.3.2 | zero | ~450 lines, typed value parsing, good error messages with spans, used by cargo-hack and cargo-watch |
| pico-args 0.5.0 | zero | fine for toy CLIs; weak diagnostics, no subcommand shape, edge-case flag semantics (combined flags is an off-by-default feature) |
| clap 4.6.10 (tiny subset) | clap_builder + anstyle + anstream chain + clap_lex + strsim (+ windows-sys chain with help/wrap_help) | even divan's `default-features = false, features = ["std", "env"]` build drags the anstyle/anstream stack; the single biggest avoidable chunk of divan's 34-crate tree |

Recommendation: lexopt. Our flag grammar is flat and hand-written (an enum + a short match loop), so clap's value proposition (command tree, help generation) buys nothing, and pico-args' diagnostic quality is below the bar for a tool whose flags users script in CI. lexopt is the only zero-dep option with real error reporting.

Filter matching: plain substring, same semantics as libtest and cargo's own bench filter, zero deps. criterion's regex filtering drags the regex crate; if users ever demand regex, regex-lite 0.1.9 (zero deps) is the designated fallback — do not start there.

## 4. Proc macro (the `#[bench]` attribute)

What the attribute must parse: an item fn (visibility, existing attrs, signature, generics) plus options — `name = ...`, `tags = [...]`, `args = [...]` (array of expressions, typed against the last fn parameter), and for generic benches `types = [T...]`/`consts = [...]` monomorphization (divan's approach: one registry entry per listed instantiation). That last part is what makes hand-rolling painful: it requires parsing real type syntax, not just tokens.

| Option | Deps (measured) | Notes |
|---|---|---|
| syn 2 (full) + quote 1.0.47 + proc-macro2 1.0.107 | 4 crates incl. unicode-ident, all in the macro crate only | ecosystem standard, correct spans and diagnostics for every construct above |
| hand-rolled proc_macro parsing | zero deps | criterion-macro 0.4.0 (archived) tried this: it walks the token stream looking for the literal ident `fn` to scrape the name — no option parsing, no span quality, cannot express `types = [i32, u64]` |
| minimal helpers (proc-macro-utils and friends) | still token-level | type/expr parsing is the actual requirement; helpers do not cover it |

Recommendation: syn (full features) + quote + proc-macro2 in a dedicated `tourbillon-macros` crate. This is the entire proc-macro dep tree — nothing else (no darling). The cost is a one-time build of three tiny crates on the user's first clean build, shared with virtually the whole macro ecosystem; the alternative is reimplementing a type parser with worse diagnostics to save three crates that are already in every user's cargo cache. The macro's generated code targets a small `#[doc(hidden)]` support module in the runtime crate (divan's `__private` pattern), keeping the public API tiny.

## 5. Miscellaneous

| Need | Choice | Deps |
|---|---|---|
| cell width | unicode-width 0.2.3 | zero |
| terminal width | terminal_size 0.4.4 (used by cargo itself) | windows-sys 0.61.2 + windows-link 0.2.1 on Windows only; zero on unix (libc-free ioctl via its own impl) — note: fall back to `COLUMNS` env then 80 |
| color support detection | std::io::IsTerminal (stable since 1.70) + NO_COLOR/TERM/CLICOLOR_FORCE conventions | zero |
| time measurement | std::time::Instant | zero |
| statistics (median/MAD/outliers/regression) | hand-rolled, like criterion's own stats module | zero |
| error handling | custom error enum + Display, no anyhow | zero |
| baseline binary format | none — JSON everywhere (see section 2) | covered by serde_json |

## Recommended stack

Runtime crate, 4 direct dependencies, 10 transitive crates total:

| Crate | Version | Purpose |
|---|---|---|
| serde_json | 1.0.154 | JSON write + baseline read (no derive; brings serde_core, itoa, memchr, zmij) |
| unicode-width | 0.2.3 | table cell width |
| terminal_size | 0.4.4 | table layout width (brings windows-sys/windows-link on Windows) |
| lexopt | 0.3.2 | CLI parsing |

Proc-macro crate (built once, never in the runtime graph): syn 2.0.119 + quote 1.0.47 + proc-macro2 1.0.107 (+ unicode-ident). Everything else — table rendering, ANSI coloring, statistics, filtering, black_box — is hand-rolled in-tree.

Contrast: criterion 0.8.2 ≈ 90 transitive crates; divan 0.1.21 = 34; tourbillon = 10 + 5 one-time macro crates.

## 6. UX: benching private code without `harness = false` pain

### How the predecessors do it

libtest / `#[test]`: `#[test]` is a built-in rustc attribute; the compiler collects test functions into the crate's test registry and the libtest harness executes them. Third-party attributes cannot join this registry — `#![feature(custom_test_frameworks)]` is nightly-only. Any bench framework that wants attribute-discovery must build its own collection mechanism.

criterion: benches live in `benches/` (a separate crate per target), every target needs a `[[bench]]` stanza with `harness = false`, and every bench fn must be registered through the `criterion_group!/criterion_main!` macro chain. Private library functions are unreachable from `benches/` because integration-style targets link the lib as a normal external crate. This is the two-headed complaint we must fix.

criterion-macro 0.4.0 (archived): `#[criterion]` wraps the fn in a generated `#[test_case]` so the default libtest harness discovers and runs it — zero Cargo.toml config, and it can live next to the code. But each bench then executes as a libtest "test": `cargo test` also runs full benchmarks, output interleaves, and — decisive — libtest rejects unknown CLI flags, so criterion's own `--save-baseline` style flags cannot be passed at all. This is why it died; do not resurrect it.

divan 0.1.21: `#[divan::bench]` on a fn generates a `static` entry that a pre-main constructor pushes into an atomic linked list. The constructor is emitted via `#[used]` plus `link_section`: `.CRT$XCU` on Windows, `.init_array` on ELF, `__DATA,__mod_init_func,mod_init_funcs` on Mach-O; other targets get a compile_error. A single bench target calls `divan::main()`, which walks the list — so registration is automatic, order-independent, and works across every crate linked into the bench binary. divan's own examples keep divan as a regular dependency (their Cargo.toml puts it in `[dependencies]`, not `[dev-dependencies]`) because of the issue below.

### The dev-dependency constraint (verified)

An attribute from a dev-dependency does not resolve in `src/` when the lib target is built normally:

```toml
[dev-dependencies]
divan = "0.1.21"
```
```rust
#[divan::bench] // src/lib.rs
fn private_fn() -> u32 { 42 }
```
```
error[E0433]: cannot find module or crate `divan` in this scope
```

Dev-dependencies are only available to the test/example/bench targets themselves, never to the lib target's own source, regardless of whether `cargo bench` triggered the build. So "attribute in src/" necessarily means the framework must be a (optionally enabled) regular dependency:

```toml
[dependencies]
tourbillon = { version = "0.1", optional = true }
[features]
bench = ["dep:tourbillon"]
```
```rust
#[cfg_attr(feature = "bench", tourbillon::bench)]
fn private_fn() -> u32 { 42 }
```

I verified this end-to-end (divan stand-in): `cargo bench --features bench` compiled the lib with the attribute active, and the linker-section registry picked the src-defined private fn up from inside the bench binary — it appeared in divan's listing under the crate name:

```
main
╰─ bench_in_bench_target

tourb_research
╰─ private_fn
```

So divan's mechanism crosses the lib/bench crate boundary and benches private functions, exactly as required. What divan lacks is making that path ergonomic (its README only documents the dev-dependency + benches-file flow).

### Options for tourbillon

Option A — attribute anywhere + static registry + one-line main. `#[tourbillon::bench]` works anywhere in the bench target's crate graph, including `src/` under `cfg_attr` + feature, plus one benches/main.rs containing `fn main() { tourbillon::main(); }` (or a one-line `#[tourbillon::main]`), plus one `[[bench]]` stanza with `harness = false`. Zero registration boilerplate anywhere; one target total, no matter how many benches exist; groups come from module paths, not macro trees. Residual Cargo.toml surface: the dev-dep line (or optional-dep + feature for the src/ pattern), one `[[bench]]` stanza, and `--features bench` when benching src-defined items.

Option B — simplified criterion. Explicit groups, a `Bencher`-style programmatic API in bench files, no linker tricks. No cfg/feature dance, everything is ordinary visible code — but re-imports the per-file registration boilerplate and keeps private functions unreachable.

Option C — zero-Cargo.toml tricks. Either criterion-macro's `#[test_case]` piggyback (dead: kills our CLI, collides with `cargo test`) or a cargo subcommand (does not remove the harness/target configuration, only wraps it; worth having later for flag ergonomics, not for this problem). Both rejected as the core mechanism. Literal zero-config is impossible on stable Cargo: Cargo cannot synthesize a bench target, and `harness = false` is mandatory for a custom CLI because the libtest harness rejects unknown flags.

Recommendation: Option A as the primary UX, with a thin slice of B as the escape hatch (a programmatic `tourbillon::Bencher`-style registration function in benches/main.rs for dynamic cases the attribute cannot express). Copy divan's registry pattern (~100 lines: atomic linked list + platform-`cfg`'d constructor sections) into-tree rather than depending on ctor/inventory — it is small, battle-tested, and keeps the dep tree untouched.

Two DX mitigations to ship with A, addressing its real traps:
- Forgetting `--features bench` yields a silent empty run. `tourbillon::main` should print a hint when the registry is empty ("no benches registered — if your benches are in src/, run with --features bench") instead of exiting silently.
- With the feature enabled, the registry constructors also run inside `cargo test` binaries (lib is linked there too); they are harmless pushes into a never-read list, but document that the feature stays off for normal/test builds, and optionally suggest `rust-analyzer.cargo.features = ["bench"]` so IDEs resolve the attribute.

Rust-version floor of the registry pattern is low (divan requires 1.80), and platforms outside windows/ELF/Mach-O get a clear compile error — acceptable coverage.

## Summary of recommendations

1. Table: hand-rolled over unicode-width 0.2.3; no comfy-table/tabled.
2. JSON: serde_json 1.0.154 without derive for both output and baselines.
3. CLI: lexopt 0.3.2; substring filters only.
4. Macro: syn 2 + quote + proc-macro2 in a dedicated macros crate.
5. Width/color/stats/time: terminal_size 0.4.4, std::io::IsTerminal, hand-rolled stats, std::time.
6. UX: divan-style linker-section static registry + `#[tourbillon::bench]` anywhere in the bench binary's crate graph + one-line benches/main.rs + a single `[[bench]] harness = false` stanza; src/ usage via optional dependency + `cfg_attr` + feature; programmatic registration kept as escape hatch.
