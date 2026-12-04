# tourbillon CLI usage

Bench target setup, filtering, flags, fingerprint history, and comparison. The parent [SKILL.md](../SKILL.md) is the quick reference. [writing-benches.md](writing-benches.md) covers the Rust API, [output.md](output.md) reading results, [fine-control.md](fine-control.md) measurement machinery.

## Setting up a bench target

One stanza per bench binary, harness disabled (dependency via `cargo add tourbillon --dev`):

```toml
[[bench]]
name = "example"
harness = false
```

```rust
#[tourbillon::main]
fn main() {}

// or — required for programmatic registration (see [writing-benches.md](writing-benches.md))
fn main() {
    tourbillon::main()
}
```

Run with `cargo bench`; `--features ...` passes through as usual. The entry point tolerates the `--bench` marker cargo injects into harness-less targets.

## Running and filtering

```sh
cargo bench                              # everything
cargo bench -- sort                      # ids matching "sort"
cargo bench -- --skip slow               # exclude matching ids (repeatable)
cargo bench -- tag:smoke                 # benches tagged "smoke"
cargo bench -- --list                    # print ids, exit
```

Patterns match the canonical id as a substring; `^`/`$` anchor to the id's start and end (`foo/10000$` stops before `foo/100000` — anchors exist because `/`-concatenated ids let a substring over-match). `tag:` switches the target to the bench's tags, same anchors; a bench matches when any tag matches, and tag-less benches never match. Tags come from the bench and its enclosing groups; pair arms inherit the pair's tags. The positional filter, `--skip`, and `--rerun` all take both pattern forms; a second positional is a usage error. `--list` prints the id tree without measuring (incompatible with `--json`). An empty selection warns and rewrites no history. In compare mode, baseline-only benches resolve against the full plan, not the filtered selection, so a positional filter never fabricates `removed` rows.

## History: keys, resume, retention

Results live in a machine-local cache, never in `target/` or the repo:

```
<user cache>/tourbillon/workspaces/<ws-key>/runs/<fingerprint>/
  meta.json                 argv (worker-env redacted), session times, plan, host facts
  results/<bench-key>.json  raw samples, estimate, clone/kernel shares
  bin/bench-exec            cached executable copy, for replay interleave
```

- `ws-key` derives from the workspace root's absolute path (nearest ancestor with a `[workspace]` table, else the crate root). Linked git worktrees share the main repo's history; moving the workspace orphans it.
- `fingerprint` is a normalized self-hash of the bench binary (volatile PE/ELF/Mach-O fields masked), so identical code hashes identically after a rebuild.
- `config_hash` covers the measurement knobs (`--slice`, `--precision`, `--confidence`, `--noise-threshold`, `--min-samples`, `--max-time`, `--timer`); analysis-only options never enter it. Per-bench `min_samples` and per-pair `min_pairs` ride the binary fingerprint.
- `bench_key` hashes the canonical id for the filename.

Each bench persists the moment it completes. On startup, a stored file under the same fingerprint and config hash loads as `cached` (the stored quality note survives: `cached, imprecise`), so interrupted runs resume where they stopped. A run that resumed at least one row ends with one stderr line, `N of M rows served from cache; --no-resume re-measures, --rerun <pattern> picks rows` (recorded in `meta.json` as `cached_rows`).

```sh
cargo bench -- --no-resume           # re-measure everything
cargo bench -- --rerun sort          # re-measure matching ids, resume the rest
```

The cache sits in the platform user cache dir at 0700. Result JSON is kept forever (KB-scale per bench); cached executables are pruned to the newest N after each run (`--gc <n>`, default 8). One run measures at a time per workspace (`measure.lock`); a contending run warns about noise instead of blocking. `workspace.json` records the machine's host id, and a cache shared across machines (NFS, CI runners) is refused — the run degrades to stateless, and an explicit `--compare` exits with the refusal. Harness upgrades invalidate history (the harness is inside the hashed binary). Corrupt or future-version files warn once and re-measure; a corrupt history degrades the run to stateless. Report-write failures never overwrite the verdict exit code.

## Comparison workflow

```sh
cargo bench -- --compare latest        # A/B vs the most recent completed run
cargo bench -- --compare 9f3a1c        # A/B vs a fingerprint prefix
cargo bench -- --compare latest --no-replay   # never execute the cached baseline
```

`latest` picks the newest session end among runs that completed with a `meta.json`; a cold cache measures solo with a warning. A hex prefix must match exactly one run; ambiguity lists candidates and exits 2. `--no-replay` forces the loaded comparison even when the baseline executable survives, for CI environments that may not spawn cached binaries. `--log` lists recorded runs (newest first); `--progress` prints one stderr line per bench or pair.
Per bench:

1. Pairing is by canonical id and fingerprint, never by config hash. The baseline worker's plan index is resolved from the baseline run's recorded plan and verified in the worker `hello` handshake, so inserting or removing benches between builds re-pairs safely (current-only ids render as added rows, baseline-only as removed). A baseline measured under different knobs still pairs, annotated `baseline config differs` (and `baseline_config_differs: true` in JSON), so a mixed-config delta is never read as apples-to-apples.
2. With the baseline executable surviving: **replay interleave** — the current binary spawns itself and the cached baseline as worker children over stdio pipes and samples them in lock-step, alternating which side goes first per pair; per-pair differences feed a t-interval.
3. Otherwise: **loaded mode** — stored raw samples vs a fresh run, Welch t-interval, labeled `cross-session, low-confidence`. Loaded benches re-measure instead of resuming; a `too_fast` baseline row is skipped; a worker spawn or handshake failure downgrades here. Cross-machine fingerprints are listed, never compared.

Comparisons stop early when the CI is precise or clearly outside the ±noise band. Exit 1 on any `regressed` verdict makes `--compare` a drop-in CI gate (`--no-fail-on-regressed` keeps the verdicts but exits 0); on shared CI runners keep `--precision` wide (e.g. 10) and `--noise-threshold` above the observed noise floor. Verdict machinery: [fine-control.md](fine-control.md); rendering: [output.md](output.md).

`--worker-env KEY=VAL` (repeatable) sets env vars in the candidate worker only, e.g. `--worker-env RAYON_NUM_THREADS=1` to A/B a runtime config flag against the cached baseline. `KEY=` clears the variable; reserved `__TOURBILLON_` keys are rejected; the flag has no effect in the loaded fallback.

`--track-env KEY` (repeatable) covers benches whose shape a build reads from env vars (`ZSTD_SHAPE_NS`, ...): the fingerprint ignores env values, so a stored result measured under one grid value would otherwise resume and compare as if the workload matched. A tracking run records each key's value in `meta.json` and hashes the sorted pairs into a parallel env hash gating resume exactly like `config_hash`; a comparison crossing tracked values warns while still pairing. The hash exists only in opted-in runs, so adopting the knob re-measures that suite once. The knob never sets any variable; registration must read env identically in parent and workers.

`--compare-bin <path>` compares against any bench binary — a colleague's build, a released artifact. The path is hashed like the running executable, so the binary's fingerprint names its recorded run; the baseline's plan and results are read from history under that fingerprint, and replay workers spawn from the path itself. The binary must have run at least once in this workspace on this machine. `--no-replay` downgrades to the loaded comparison; passing both flags is a usage error.

`--max-suite-time <dur>` bounds the run's wall time from dispatch on, checked between items: the running item finishes, every remaining bench and pair skips whole, resume loads and comparisons included. A skipped item measures nothing, persists nothing, renders no row; skipped ids appear in the first-fire warning, on the `--progress` lines, in a run-end summary, and in the JSON `skipped` array. Analysis-only.

## Flag reference

| Flag | Effect |
| --- | --- |
| `[filter]` | matching benches: id substring with `^`/`$` anchors, or `tag:` |
| `--skip <pattern>` | exclude matching benches (repeatable) |
| `--list` | print registered ids and exit |
| `--log` | print recorded runs and exit |
| `--progress` | one progress line per bench/pair on stderr |
| `--json <path\|->` | write the run document (`-` = stdout, table suppressed) |
| `--color <auto\|always\|never>` | ANSI colors |
| `--width <cols>` | table width (default: terminal, then `$COLUMNS`, then 80) |
| `--wide` | add the min/median/trimmed% columns |
| `--quiet` | suppress the table (JSON unaffected) |
| `--compare <fp-prefix\|latest>` | pair against a stored run |
| `--compare-bin <path>` | pair against a binary by path (needs its recorded run) |
| `--no-replay` | force the loaded comparison, never spawn the cached baseline |
| `--no-fail-on-regressed` | exit 0 even on a regressed verdict |
| `--worker-env <KEY=VAL>` | env override for the candidate worker (repeatable) |
| `--track-env <KEY>` | fold KEY's value into the resume/compare identity (repeatable) |
| `--no-resume` | re-measure even when cached results match |
| `--rerun <pattern>` | re-measure matching benches, resume the rest |
| `--gc <n>` | prune cached executables, keep newest n (default 8) |
| `--slice <dur>` | probe target per batch (default 5ms, min 100us); cheap-and-micro A/B pairs sample at about an eighth of it per sample |
| `--timer <wall\|cpu>` | clock the samples measure on (default wall; `cpu` = thread CPU time, Unix only) |
| `--precision <pct>` | target CI half-width (default 2%) |
| `--confidence <pct>` | CI level (default 95%) |
| `--noise-threshold <pct>` | verdict noise band (default 1%) |
| `--share-threshold <pct>` | note band for clone/kernel shares (default 5%) |
| `--min-samples <n>` | floor on samples (solo) or pairs before stopping (default 16) |
| `--layout-copies <n>` | layout copies per A/B pair arm (default 8; `0` disables) |
| `--confirm-draws <n>` | confirmation draws per change verdict (default adaptive — in-process on a cheap-and-micro pair, fresh workers otherwise; `0` disables) |
| `--no-ab` | skip the A/B pair measurements; arms still report as solo benches |
| `--max-time <dur>` | wall-time cap per bench (default 10s) |
| `--max-suite-time <dur>` | wall-time budget for the whole run |
| `-h`, `--help` / `--version` | help / harness version and exit |

The measurement-affecting flags (`--slice`, `--timer`, `--precision`, `--confidence`, `--noise-threshold`, `--min-samples`, `--max-time`) hash into the cache key — with `--min-samples` unset, the resolved solo default of 16 is what hashes. `--layout-copies`, `--confirm-draws`, `--no-ab`, and `--max-suite-time` are analysis-only; `--width`/`--wide` and `--share-threshold` reshape only the rendered table, never the JSON document. The measurement knobs in depth: [fine-control.md](fine-control.md).
