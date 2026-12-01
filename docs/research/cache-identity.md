# Code-identity fingerprinting and persistent history (research)

> Historical snapshot: written against the tree at research time; facts about external projects hold as written, while tourbillon-specific references (code paths, documents) may have drifted since.

Research for the tourbillon cache/history layer. The goal: a persistent, machine-local benchmark history keyed by a code-identity fingerprint, such that (a) an interrupted run resumes without re-measuring benchmarks that already produced results for the same code, and (b) any branch can be compared against any previously measured code state by loading stored results instead of re-running old code. People are bad at naming baselines and commit hashes are unstable under rebase, so the key must be derived from the code itself, not from names.

All `[verified]` claims below were measured on this machine (rustc 1.102.0-nightly (9c5648833 2026-11-10) x86_64-pc-windows-msvc, MSVC link.exe from VS2022) using throwaway crates in `Z:/Temp`, `cargo clean` rebuilds, byte-level diffs and `cargo build -v` flag capture. The machine's global cargo config sets `rustc-wrapper = "kache"` (an sccache-like compiler cache) and `[profile.bench] opt-level = 3, debug = true, lto = "thin", codegen-units = 1`; experiments controlled the wrapper with `RUSTC_WRAPPER=""` unless noted. Claims marked `[known]` are from toolchain documentation or reproducible-builds practice and were not re-measured here.

## 1. Runtime self-hash (approach 1)

### 1.1 Mechanics

At startup the bench binary hashes its own file (`std::env::current_exe()` + stream hash). The hash is the identity of the exact artifact that executes; every input that can change measurement-relevant code — source, features, dependency versions, proc-macro codegen, `include_str!`/`include_bytes!` data, `env!()`-captured values, compiler version, profile flags — necessarily flows into the binary bytes and is caught by construction. There are no false hits: if two binaries hash identically, the executing code and data are identical, so stored results refer to the same measured object.

### 1.2 Content stability of cargo-built binaries

- `[verified]` If the source is unchanged, cargo does not rebuild at all (fingerprint fresh), so within one target directory the binary bytes are trivially stable across runs.
- `[verified]` Forcing a rebuild (delete the exe, or `cargo clean`) does not reproduce identical bytes on Windows MSVC. Diffing two clean builds of unchanged source, 3+ seconds apart, shows exactly five changed regions in a ~128 KB binary: the PE COFF header `TimeDateStamp` (file offset `e_lfanew + 8`), three `TimeDateStamp` fields inside the PE debug directory, and the 16-byte CodeView GUID inside the `RSDS` record (the PDB identity; present even with `-C strip=debuginfo`). Everything else — all of `.text`, `.rdata`, `.data` — is byte-identical. That is roughly 32 changed bytes out of 128 KB; the embedded timestamp is real wall-clock time (two builds 4 seconds apart differed by exactly 4 in the low word).
- `[verified]` rustc does not pass anything path-dependent for workspace code: cargo invokes `rustc --edition=2021 src\main.rs` with a path relative to the workspace root, so panic `Location` strings and embedded paths are relative. Building identical source at a different absolute path produces the same five diff regions and nothing else; the binaries contain no `Z:\Temp`-style absolute path bytes.
- `[verified]` Same result with a bench-like profile (`debug = true, lto = "thin", codegen-units = 1`): only the same three field classes differ (COFF timestamp, debug-directory timestamps, RSDS GUID); after masking those, zero remaining diff bytes. On MSVC the debug info itself lives in the external `.pdb`, not in the exe, so `debug = true` does not drag path noise into the binary.
- `[verified]` Normalized hashing: zero the COFF `TimeDateStamp`, every debug-directory entry `TimeDateStamp`, and the RSDS GUID, then hash. Two builds of identical source — different absolute paths, different link times — hash identically (0 remaining diff bytes after masking). Two builds of *different* source (a changed constant) still differ in `.text` after masking, so the normalization cannot collapse distinct programs. The masked fields are outside any executed code: they cannot affect measurements.
- `[verified]` Toolchain changes invalidate (rustc version is embedded in codegen and the linked std) — a conservative false miss; results measured under a different compiler are arguably not comparable anyway.
- `[verified]` Adding a dependency that the code never references does not put the dependency into the binary at all (`cfg_if` absent from the bytes); whether the hash changes or not, this is the safe direction: changed hash means "measure again", never "wrongly reuse".
- `[known]` ELF targets embed no link timestamps (the `.note.gnu.build-id` is a content hash), and rustc/Linux outputs are byte-reproducible for identical inputs; Mach-O emits no timestamp by default but has a `LC_UUID` that must be checked at bring-up. Unverified platforms can only produce false misses, not false hits, since unknown noise makes hashes differ.
- `[verified]` Compiler-cache wrappers do not restore determinism; they freeze one nondeterministic sample. Observed: with `kache` as `rustc-wrapper`, the first (native) build differed from all later (cache-served) builds, which were identical to each other only because the same cached artifact was copied.
- `[known]` A rustc caching wrapper that recomputes links can also inject its own flags (the observed invocations contained a `-C strip=debuginfo` not present in the user's config); environment-specific tooling noise is another reason to normalize rather than trust raw bytes.

### 1.3 Cost

`[verified]` SHA-256 of a 26.7 MB binary via Windows CNG (single core): 29–47 ms, roughly 600–900 MB/s. Rust's `sha2` with SHA-NI is in the same class; `blake3` is multi-GB/s multi-core. A bench binary is typically 3–30 MB, so a full self-hash costs a few to ~40 ms, once per process start. Any single benchmark measurement takes seconds; the fingerprint cost is noise.

### 1.4 Verdict

The naive form fails on Windows: every relink embeds wall-clock time, so a `cargo clean` or branch switch would invalidate the entire history and destroy the load-instead-of-measure use case. The normalized form was verified byte-stable across relinks, rebuilds and paths, keeps the no-false-hit property by construction, and needs only a small, well-understood PE/ELF/Mach-O header parser. Residual risk is one-directional: a future toolchain that adds new nondeterministic bytes produces false misses (re-measure), never false hits, because masking only ever removes fields outside executed code.

## 2. rustc metadata hash mechanics (approach 2)

### 2.1 What `-C metadata` is

Cargo compiles every unit with `-C metadata=<u64>` and `-C extra-filename=<same value>`; the value feeds symbol mangling (disambiguating same-name crates) and artifact filenames (`lib<name>-<hash>.rlib`). It is derived from the unit's identity in the build graph: crate name, version, source id, features, target kind, profile settings, dependency graph, and the compiler identity. It is cargo-internal, undocumented as a contract, and — critically — it is not a source-content hash.

- `[verified]` Editing a path dependency's source (`VALUE: usize = 7` → `8`) left its `-C metadata` unchanged (`fee1a7f1a3a4def0` before and after). Two different code versions therefore share the same metadata; it cannot detect source changes and cannot serve as a code-identity fingerprint.
- `[verified]` It is stable across clean rebuilds and across absolute paths, both for the root package and for path dependencies (`fee1a7f1a3a4def0` and `9ccae673cb04d8c4` reproduced at two different directories).
- `[verified]` It changes when the dependency graph changes even if the new dependency is unused (`9ccae673cb04d8c4` → `6c62adea795cc8b7` after adding `cfg-if` without referencing it) — conservative in the false-miss direction, but that is not the job it is needed for.
- `[verified]` It is sensitive to profile-level build inputs: an unexplained one-off unit-hash change was observed for a build-script unit between two builds (hash component `7ff9222d7831af30` vs `e0a86464401496d3`) that did not reproduce under controlled comparison. Whatever the cause, it confirms these values are not stable identity contracts.

### 2.2 What is observable

- `[verified]` Full build-script environment dump: `CARGO_MANIFEST_DIR` (absolute), `CARGO_MANIFEST_PATH`, `CARGO_PKG_*`, `CARGO_CFG_*` (target/features/panic/...), `OUT_DIR` (contains the build-script unit's hash as a path component), `TARGET`, `HOST`, `NUM_JOBS`, `OPT_LEVEL`, `DEBUG`, `PROFILE`, `CARGO_ENCODED_RUSTFLAGS`, `RUSTC`, `RUSTC_WRAPPER`. No variable exposes the crate's own `-C metadata`; the only traces are path components (`OUT_DIR`, `target/<profile>/build/<pkg>-<hash>/`, rlib filenames) and `cargo build -v` output, neither of which is a stable interface, and neither of which is content-derived.
- Verdict: dead end as a fingerprint. `OUT_DIR`'s hash component is at best an auxiliary annotation ("this build graph unit"), and even that is not a content identity.

## 3. Build-script source hash (approach 3)

### 3.1 Mechanics

A build script (shipped by tourbillon itself as the harness dependency) hashes a declared input set and exports the digest to the binary:

- inputs: every source file of every workspace member and every (transitive) path dependency, sorted by relative path then content; `Cargo.lock`; `rustc -vV` (spawn `$RUSTC`); `CARGO_ENCODED_RUSTFLAGS`; profile flags from `OPT_LEVEL`/`DEBUG`/`TARGET`/`CARGO_CFG_*`; the resolved feature set.
- emit `cargo:rustc-env=TOURBILLON_FINGERPRINT=<hex>` and read it in the binary via `env!()`. `[verified]` end-to-end with a toy build script (hash of `src/main.rs` printed by the running binary).
- the build script of a *dependency* runs with `CARGO_MANIFEST_DIR` pointing at tourbillon's own package, so it must discover the consuming workspace by walking up from `OUT_DIR` (`OUT_DIR = <workspace>/target/<profile>/build/...`, so the target dir's parent is the workspace root). Undocumented but stable cargo behavior.
- rerun policy: `cargo:rerun-if-changed` must be emitted for every hashed file. The default "rerun if anything in the package changes" watches tourbillon's own package, not the user's crate; forgetting the explicit list silently freezes the fingerprint at its first value.

### 3.2 Pitfalls

- Any compiler input that reaches the binary without passing through the hashed set produces a **false hit**: the harness loads stored results measured for *different* code. This is the forbidden failure direction, and the surface is structural, not a list of fixable bugs:
  - proc-macros and their expansions: registry versions are pinned by `Cargo.lock` (covered), but a `git = "..."` proc-macro mutated locally without a lock change is invisible;
  - build-time `env!()`/`option_env!()` captures and build-script-generated code (`include!(concat!(env!("OUT_DIR"), ...))`) are outside the source tree;
  - generated files in `src/` that are produced before hashing ordering is hard to get right;
  - enumerating transitive out-of-workspace path deps requires recursively parsing `Cargo.toml`s or invoking `cargo metadata` from the build script.
- The source tree is a proxy for the binary. The proxy is exactly the set of things the build script author remembered to hash; approach 1 inverts the problem and hashes the result of everything the compiler actually consumed.

### 3.3 Verdict

Feasible and portable, and it survives `cargo clean` by construction (it never depends on artifacts), but every gap is a silent correctness bug in the load-instead-of-measure feature, and the requirements explicitly allow false misses and forbid false hits. If tourbillon ever needs a source-level identity (for example, to show "what source produced this run" in reports), this is the right shape — as an annotation, not as the key.

## 4. How existing tools do it

- **criterion.rs**: results live in `target/criterion/<sanitized bench id>/{new,base}/...` as JSON per benchmark; the `base` subdirectory holds the previous run for regression comparison; `--save-baseline/--baseline/--baseline-lenient` add named baseline directories; `--load-baseline` loads stored results instead of sampling (the direct prior art for "load instead of measure" — but keyed by user-chosen names, with zero code identity: after a branch switch and re-run, comparisons silently mix results from different code). `target/` is destroyed by `cargo clean`, so all history is disposable. The code review found the relevant storage-layer defects to avoid: filename sanitization gaps (`#`, `..`, Windows reserved device names), a single corrupt `benchmark.json` aborting the whole summary, function/value subdirectory collisions, and `fs.rs` writes being non-atomic.
- **critcmp**: a read-only viewer over criterion's `target/criterion` layout; its identifiers are exactly the baseline directory names the user chose when saving. No identity; inherits every criterion caveat, and can silently compare results measured against different code versions under the same name.
- **hyperfine**: `--export-json` writes one JSON document per invocation, user-named. No history, no reuse, no identity.
- **JMH**: `-rf json -rff <file>` writes one results file per run; identity is whatever the user passes via `-p` parameters or external scripts (conventionally the git sha in the filename) — the exact rebase-fragile practice tourbillon replaces.
- **ReBench / ReBenchDB**: a central database keyed by (project, repo, commit sha, branch, experiment name), designed for cross-machine aggregation. Opposite trade-offs to tourbillon: commit-keyed identity breaks under rebase/rewrite, and cross-machine aggregation is a non-goal here.

## 5. Design

### 5.1 Fingerprint (recommended: normalized self-hash)

- At process start: `current_exe()` → stream the file → parse PE/ELF/Mach-O headers → zero volatile fields → blake3 → hex string (128 bits is enough; collisions across a machine's history are not a threat model, and false hits are prevented structurally, not by width).
- PE volatile fields (all outside executed code): COFF `TimeDateStamp`; every debug-directory entry's `TimeDateStamp`; the CodeView `RSDS` GUID. ELF/Mach-O: expected to need nothing (verify at bring-up; `LC_UUID` on macOS is the one candidate to mask).
- Composite cache key: `(fingerprint, config_hash, bench_id)`, where `config_hash` covers measurement-affecting parameters (measurement time, warm-up time, sample size, sampling mode, batch/throughput settings) so that changing `--measurement-time` re-measures rather than reusing, while analysis-only changes (significance level, plots) do not invalidate anything because raw samples are stored and analysis is recomputed.
- Accept and document: tourbillon's own code is linked into the binary, so every harness release invalidates history. This is defensible — the measurer is part of the measurement — and it is what keeps loaded results statistically consistent with current ones.
- Annotate, don't key: opportunistically record workspace root, git commit/branch if present, `Cargo.lock` hash, `rustc -vV`, profile flags alongside the fingerprint for human-readable history. Annotations may be absent (installed binaries, non-cargo builds) and must never participate in the key.

### 5.2 Storage layout

Machine-local user cache, not `target/` (wiped by `cargo clean` — the whole point of persistence) and not a repo-local `.tourbillon/` (clones would smuggle another machine's meaningless history; VCS noise).

```
<user cache dir>/tourbillon/workspaces/<ws-key>/     ws-key = blake3(workspace root path)[:16 hex]
  workspace.json                                     root path, created_at (auditability)
  runs/<fingerprint>/
    meta.json                                        run identity + annotations
    results/<bench-key>.json                          one file per measured benchmark
```

- `meta.json` (versioned): `schema_version`, `fingerprint`, harness version, toolchain (`rustc -vV`, target triple), profile flags, `Cargo.lock` hash, argv, session start/end, host info (CPU model, OS), list of benchmark ids.
- `results/<bench-key>.json` (versioned): `bench_key = blake3(canonical bench id)[:16 hex]` — avoids every filename-safety problem (criterion's `#`/`..`/reserved-name defects); the canonical id (group, function, value) and package name live inside the file; `config_hash`; raw samples and iteration counts; derived estimates; per-benchmark start time and duration. With raw samples stored (~100 floats per benchmark), a full 100-benchmark suite is on the order of 1–5 MB per fingerprint.
- Write discipline: write a temp file in the target directory, then rename over the destination (on Windows, remove-then-rename since `std::fs::rename` fails on existing destinations). A crash at any point leaves either the old file or a complete new one. Corrupt or future-versioned entries are skipped with a warning and treated as absent (never abort the run — criterion's behavior here is the anti-pattern).
- `schema_version` is an integer per file; unknown versions re-measure (safe direction); old versions are migrated on read where trivial.

### 5.3 Resume / checkpoint

- Per-benchmark checkpointing: measure → persist `results/<bench-key>.json` immediately → next benchmark. The unit of atomicity is one benchmark result.
- On start: compute fingerprint; for each benchmark in the plan, if `runs/<fingerprint>/results/<bench-key>.json` exists, parses, and matches the current `config_hash`, load it, report `cached` with the stored estimate, and skip measurement. Everything else is measured.
- `--no-resume` forces full re-measurement; `--rerun <regex>` re-measures a subset. A benchmark that panicked mid-measurement left no file and is naturally re-measured on resume. Concurrent invocations of the same binary resolve per-file by atomic last-writer-wins.
- Because the skip decision is per `(fingerprint, config_hash, bench_id)`, resuming an interrupted run, re-running after adding one benchmark, or switching branches back and forth all need no special handling: unchanged code loads, changed code measures.

### 5.4 Comparing against stored history

- `tourbillon log`: list `runs/` with timestamps, toolchain, benchmark count; select by unique fingerprint prefix. No user naming anywhere — the history is addressed by code identity, which is the entire motivation.
- `tourbillon compare <fpA> <fpB>`: statistical comparison (t-test / bootstrap over stored samples where both sides kept raw data).
- Cross-session drift limitation: interleaved A/B exists to cancel machine-state drift (thermals, background load, frequency scaling) within one session. A stored baseline was measured under a different session's conditions, so a loaded comparison must be labeled "cross-session" in the report. Mitigations, in increasing order of rigor:
  1. label the comparison and state the caveat;
  2. canary drift estimation: re-measure a small set of benchmarks known to be unchanged between the two fingerprints in the current session, and use the observed ratio as a drift estimate to warn about (or optionally adjust) the comparison;
  3. for statistically strict verdicts, re-measure the baseline branch in-session — tourbillon makes this cheap because unchanged benchmarks are auto-skipped, so only actually changed code is measured. Load history for orientation; re-measure for rigor.
- Host metadata recorded per run makes anomalous sessions diagnosable after the fact.

### 5.5 Retention

Default keep-everything (KB-scale per benchmark; history for months of work stays in the tens-to-hundreds of MB). `tourbillon gc --keep <N> --older-than <duration>` deletes older fingerprints beyond the newest N, and respects an optional global cache size cap. Deleted fingerprints are reproducible by definition — the fingerprint names the code, so a re-run regenerates them.

### 5.6 Limitations, stated up front

- Machine-local by design; cross-machine comparison is meaningless (different hardware).
- Moving the workspace changes `<ws-key>` and orphans history (path-derived key). Acceptable; a `relink` command mapping an old key to a new root is a trivial future addition if it ever matters.
- Harness upgrades invalidate history (harness code is inside the hashed binary).
- Normalization must be maintained per object format; unknown future linker noise degrades to false misses only.

## 6. Recommendation

Use the **normalized runtime self-hash** as the fingerprint: hash the bench binary's own file with the linker's volatile metadata (PE timestamp fields, PDB GUID; `LC_UUID` on macOS if needed) zeroed, and use `(fingerprint, config_hash, bench_id)` as the cache key.

Rationale:

- it is identity of the artifact that actually executes, so it cannot false-hit — every compiler input that matters (source, deps, features, proc macros, includes, build env captures, toolchain, profile) is inside the bytes; the only nondeterminism found on this platform is three small metadata field classes, and masking them was verified to make rebuilds byte-stable across relinks, clean rebuilds and absolute paths;
- it depends on no cargo internals (`-C metadata` is provably not a content identity and is not exposed through any stable surface; cargo unit hashes showed unexplained value changes);
- a source-tree hash (approach 3) fails in the forbidden direction — any forgotten input is a silent false hit — so it is used only as a non-keying annotation;
- cost is one hash per process start (tens of ms worst case on a 30 MB binary, less with blake3), invisible next to a single benchmark's measurement time.

Storage: machine-local user cache keyed by workspace path, one versioned JSON per benchmark under `runs/<fingerprint>/`, written atomically per benchmark as results arrive, raw samples stored so analysis-only changes never force re-measurement, comparisons against any historical fingerprint by prefix with an explicit cross-session caveat plus optional canary-based drift estimation.

## 7. Open questions for DESIGN.md

- Exact `config_hash` input set: which knobs affect measurement (re-measure) vs analysis (recompute from raw samples).
- Verify ELF and Mach-O determinism at bring-up; decide whether `LC_UUID` and `.comment`-style sections need masking.
- Whether raw samples are stored as JSON arrays or a compact sidecar (JSON arrays are fine at current sizes; decide before schema v1 freezes).
- Canary set selection for cross-session drift estimation (explicit `#[canary]`-style opt-in vs automatic).
- The `--rerun`/`--no-resume`/`gc` CLI surface and whether `compare` lives in the harness binary or a small companion crate.

## Appendix: experiment log

| # | Experiment (rustc 1.102.0-nightly, x86_64-pc-windows-msvc) | Result |
|---|---|---|
| E1 | release build, delete exe, relink 3 s later | hash unchanged (no rebuild triggered by cargo) |
| E2 | `cargo clean` + rebuild twice, identical source | hashes differ; diffs = COFF `TimeDateStamp` + 3 debug-directory `TimeDateStamp` fields + 16-byte RSDS GUID only (~32 bytes of 128 KB); embedded value is real wall-clock time |
| E3 | identical source copied to a different absolute path | same 3 diff classes only; no absolute path bytes in either binary; rustc invoked with relative `src\main.rs` |
| E4 | bench-like profile (`debug=true, lto="thin", codegen-units=1`) | same 3 diff classes; after masking: 0 diff bytes across relinks and paths |
| E5 | mask (COFF ts + debug-dir ts + RSDS GUID) then compare | byte-identical across E2–E4 scenarios; different source still differs in `.text` |
| E6 | edit path-dep source (`7`→`8`), `cargo build -v` | `-C metadata` unchanged (`fee1a7f1a3a4def0`): metadata is not a content hash |
| E7 | same workspace built at two paths, `-v` flag capture | `-C metadata` identical for root bin and path dep: not path-sensitive |
| E8 | add unused `cfg-if` dependency | `-C metadata` changed (`9ccae…`→`6c62…`); dependency absent from binary bytes |
| E9 | build-script env dump (`cargo build -vv`) | no env exposes the unit hash; `OUT_DIR` path contains it; wrapper config present in env but did not change `-C metadata` in controlled runs |
| E10 | build script emits hash via `cargo:rustc-env`, binary prints it | end-to-end passthrough works (`env!()`) |
| E11 | SHA-256 of 26.7 MB binary (Windows CNG) | 29–47 ms (~600–900 MB/s single core) |
| E12 | same source, first native build vs later cache-served builds (rustc-wrapper `kache`) | first build differed from all later identical-cache builds: wrappers freeze one nondeterministic sample, determinism comes only from normalization |
