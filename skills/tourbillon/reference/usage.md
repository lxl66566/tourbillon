# tourbillon CLI usage

Everything about driving the harness from the command line: bench target setup, filtering, the full flag reference, the fingerprint history, and the `--compare` workflow. The parent [SKILL.md](../SKILL.md) is the quick reference. Companion documents: [writing-benches.md](writing-benches.md) for the Rust API, [output.md](output.md) for reading results, [fine-control.md](fine-control.md) for measurement machinery.

## Setting up a bench target

One `[[bench]]` stanza per bench binary, with the harness disabled (dependency via `cargo add tourbillon --dev`):

```toml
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

The second form is what you need when registering benches programmatically (see [writing-benches.md](writing-benches.md)). Run with `cargo bench`; `--features ...` passes through as usual. The generated entry point tolerates the `--bench` marker cargo injects into harness-less targets.

## Running and filtering

```sh
cargo bench                              # everything
cargo bench -- sort                      # ids matching "sort"
cargo bench -- --skip slow               # exclude matching ids (repeatable)
cargo bench -- sort --skip insertion     # combine filter and skip
cargo bench -- tag:smoke                 # benches tagged "smoke"
cargo bench -- --list                    # print ids, exit
```

Selection is a pattern match on the canonical id: a plain substring by default, with `^` anchoring the pattern to the id's start and `$` to its end — `^sort` matches ids starting with `sort`, `sort$` ids ending in it, `^sort$` only the exact id, and `foo/10000$` stops before `foo/100000` (unanchored, it matches both). Anchors exist because ids concatenate `/`-delimited segments, so a substring can over-match a longer id; unanchored strings keep their historical substring meaning. A `tag:` prefix switches the match target from the id to the bench's tags: the anchors apply within each tag (`tag:^smoke` matches tags starting with `smoke`, `tag:^smoke$` only the exact tag), a bench matches when any of its tags matches, and benches without tags never match a tag pattern. Tags come from the bench and its enclosing groups (`#[tourbillon::bench(tags = [...])]`, `#[tourbillon::bench_group(tags = [...])]`, `.tags([...])`), and pair arms inherit the pair's tags. The positional filter, `--skip`, and `--rerun` all take both pattern forms. A second positional argument is a usage error. `--skip` repeats — a bench matching any of them is excluded. `--list` prints the tree of registered ids without measuring, appending ` [tag, ...]` to any bench that declares tags; it cannot be combined with `--json` (a run document describes a measurement). A selection that matches nothing warns `nothing to measure` and rewrites no history. A positional filter never fabricates `removed` rows in compare mode: baseline-only benches are resolved against the full plan, not the filtered one.

## History: keys, resume, retention

Results live in a machine-local cache, never in `target/` or the repo:

```
<user cache>/tourbillon/workspaces/<ws-key>/runs/<fingerprint>/
  meta.json                 run identity: argv (worker-env values redacted), session times,
                            full-plan bench id list, host facts (host id, boot id, timer
                            resolution, effective slice), git branch/commit when the
                            workspace is a checkout, environment warnings when the census
                            found any
  results/<bench-key>.json  one file per bench: raw samples, estimate, duration, clone and
                            kernel shares
  bin/bench-exec            cached executable copy, for replay interleave
```

- `meta.json` describes the run's binary, not the last invocation: `bench_ids` is the full plan, and a filtered run never rewrites it down to the selection (the selection stays recoverable from `argv`).
- `ws-key` derives from the workspace root's absolute path; linked git worktrees share the main repo's history. Moving the workspace orphans the history.
- `fingerprint` is a normalized self-hash of the bench binary (volatile PE/ELF/Mach-O fields masked so rebuilds hash identically when code is identical).
- `config_hash` covers the measurement knobs (`--slice`, `--precision`, `--confidence`, `--noise-threshold`, `--min-samples`, `--max-time`, `--timer`). Changing any of them re-measures; changing analysis-only options (color, JSON path, filters, table width, `--share-threshold`, `--layout-copies`, `--confirm-draws`, `--no-fail-on-regressed`) never does. Per-bench (`#[bench(min_samples = N)]` / `.min_samples(N)`) and per-pair (`.min_pairs(N)`) floors ride the binary fingerprint instead: they re-measure by rebuilding, without churning the stored `config_hash`.
- `bench_key` hashes the canonical id for the filename, so user strings never touch the filesystem.

Resume behavior: each bench is persisted the moment it completes. On startup, a bench whose stored file exists under the same fingerprint and config hash loads and renders as `cached` (the stored quality note survives: `cached, imprecise`). Interrupted runs therefore pick up where they stopped. A run that resumed at least one row ends with one stderr line after the reports — `N of M rows served from cache; --no-resume re-measures, --rerun <pattern> picks rows` — so a fully-resumed run is distinguishable from a fresh one even under `--quiet` or `--json`; `meta.json` records the same count as `cached_rows` once the run completes. Force re-measurement with:

```sh
cargo bench -- --no-resume           # re-measure everything
cargo bench -- --rerun sort           # re-measure matching ids, resume the rest
cargo bench -- --rerun tag:smoke     # re-measure the tagged benches, resume the rest
```

Results live in the platform user cache (`LOCALAPPDATA` on Windows, `XDG_CACHE_HOME` when set, else `~/Library/Caches` on macOS and `~/.cache` elsewhere), in directories the harness keeps at 0700; `meta.json` records argv with `--worker-env` values redacted. The workspace root scoping the cache is the nearest ancestor with a `[workspace]` manifest table, or — for single-crate projects — the nearest ancestor with any `Cargo.toml` (the crate root), so it is stable from any launch directory; only a launch with no manifest anywhere up the tree falls back to the cwd with a warning. Retention: result JSON is kept forever (KB-scale per bench); cached executables are pruned to the newest N after each run (`--gc <n>`, default 8), tombstone-renamed before deletion so a concurrent run never reads a half-deleted copy. One run measures at a time per workspace (`measure.lock`); a contending run warns that its numbers are noisy instead of blocking. The cache is machine-local by identity, not just by location: `workspace.json` records the machine's host id, and a cache directory shared across machines (NFS, CI runners) is refused instead of silently reusing another machine's timings — the run degrades to stateless with a warning, and an explicit `--compare` exits with the refusal. The executable copy installs at run start, verified byte-identical to the fingerprinted binary, and an identical existing copy is reused (a fully-cached run copies nothing). `meta.json` is written at run start with an open session and finalized after the A/B pairs, so an interrupted run is still discoverable by `--compare latest` and usable as a replay baseline. Harness upgrades invalidate history because the harness is inside the hashed binary — the measurer is part of the measurement. A corrupt or future-version result file warns once per file and re-measures; a corrupt or missing history degrades the run to stateless with a warning. Report writes (table or JSON) never overwrite the verdict exit code: a run that measured, decided, and persisted keeps its exit status even when the report could not be written.

## Comparison workflow

```sh
cargo bench -- --compare latest        # A/B vs the most recent completed run
cargo bench -- --compare 9f3a1c        # A/B vs a fingerprint prefix
cargo bench -- --compare latest --json - > after.json
cargo bench -- --compare latest --no-replay   # never execute the cached baseline
```

`--no-replay` forces the loaded cross-session comparison even when the baseline executable survives in the cache — restricted CI environments that may not spawn cached binaries. Browse what is recorded with `--log`: one line per run (fingerprint, session end or `in progress`, bench count, a `bin` marker when the cached executable survives, warning count, recorded argv), newest first. `--progress` prints one stderr line per bench (`[i/total] <id>`, pairs as `[i/total] pair <id>`) for long silent suites; from the second item on, each line also carries a suite-completion estimate from a running mean over the completed items (`[2/10] sort/insertion (est. ~4.2s left)`), marked `est.` because cached rows skew the mean down and pairs up.

`latest` picks the run with the newest session end (nanosecond resolution) among runs that completed with a `meta.json`; a cold start with no recorded run is a normal state — the run measures solo with a warning. A hex prefix must match exactly one run; absence or ambiguity lists the candidates and exits 2, so copy enough characters to be unique.

What happens per bench:

1. Benches are paired by canonical id: the baseline worker's plan index is resolved from the baseline run's recorded plan, never borrowed from the candidate's, and both workers identify the served bench in the `hello` handshake. Inserting or removing benches between builds is therefore safe — shifted ids re-pair correctly, ids present only in the current run render as added rows, ids only in the baseline render as removed rows, and a recorded plan that disagrees with the cached baseline binary downgrades that bench to the loaded fallback with a warning instead of mispairing bodies. When the baseline recorded no plan at all (a missing or unreadable `meta.json`), the baseline worker runs at the candidate's own plan index — a positional guess the `hello` handshake verifies, so a plan disagreement downgrades to the loaded fallback instead of pairing wrong bodies. Pairing is by fingerprint and bench id, never by config hash: a baseline measured under different knobs (e.g. an older `--max-time`) still pairs, annotated `baseline config differs` on the row (with a footnote, and `baseline_config_differs: true` in the JSON comparison record) so a mixed-config delta is never read as an apples-to-apples one.
2. If the baseline's executable copy still exists in the cache, comparison runs as **replay interleave**: the current binary spawns two worker children over stdio pipes — a copy of itself and the cached baseline executable — and samples them in lock-step, alternating which side goes first per pair. Each side probes its own binary and both use the smaller iteration count. Per-pair differences feed a t-interval.
3. Otherwise comparison falls back to **loaded mode**: stored raw samples vs a fresh run, Welch t-interval, labeled `cross-session, low-confidence` in the table and JSON. Loaded benches re-measure instead of resuming, so the candidate side is always fresh; a `too_fast` baseline row is skipped (its zero mean cannot be compared); a worker that fails to spawn or handshake downgrades to this mode with a warning, and a worker failure during sampling costs only that row's comparison. Cross-machine or cross-workspace fingerprints are listed, never compared.

Comparisons stop early when the CI is precise or clearly outside the ±noise band, so a 30% regression shows a verdict after a handful of pairs. Verdict semantics and the settling of a change verdict by confirmation draws (the machinery behind `--layout-copies` and `--confirm-draws`) are covered in [fine-control.md](fine-control.md); how verdicts render in table and JSON is covered in [output.md](output.md). The exit code (1 on any `regressed` verdict) makes `--compare` a drop-in CI gate; `--no-fail-on-regressed` keeps the verdicts in the table and JSON but exits 0.

`--worker-env KEY=VAL` (repeatable) sets environment variables in the candidate worker only, e.g. A/B a runtime config flag against the cached baseline that keeps the parent's environment: `--worker-env RAYON_NUM_THREADS=1`. `KEY=` with an empty value clears the variable. Keys under the reserved `__TOURBILLON_` prefix are rejected — they steer the harness (layout copy selection, the layout pad, the RPC token, the worker's timer), not the bench. It has no effect in the loaded fallback, where the candidate side is the parent's own run.

`--track-env KEY` (repeatable) covers the other side of env-driven benches — suites whose grid a build reads from environment variables (`ZSTD_SHAPE_NS`, ...). The binary fingerprint is unchanged by env values, so without the knob a stored result measured under one grid value resumes and compares as if the workload matched. A tracking run records each KEY's current value in `meta.json` (`tracked_env`, null for unset keys) and hashes the sorted (key, value) pairs into a parallel env hash stored inside each result file. The hash gates resume exactly like `config_hash` does, and a comparison crossing tracked values warns (`the delta may mix two environments`) while still pairing. The hash exists only in runs that opt in: adopting `--track-env` re-measures that suite's stored results once (older records carry no env hash), and untracked runs and baselines are never affected. The knob never sets any variable — worker dispatch and the bench environment are untouched, and bench registration must still read env identically in parent and workers (a plan index must address the same bench in both).

### Comparing against an arbitrary binary

`--compare-bin <path>` compares against any bench binary — a colleague's build, a released artifact — without hand-copying anything into the cache. The path is hashed with the same volatile-field masking as the running executable, so the binary's own fingerprint names its recorded run: the baseline's plan and per-bench results are read from history under that fingerprint, and the baseline replay workers spawn from the path itself (the candidate side still measures this run's binary). The binary must have run at least once in this workspace on this machine — run it once here (`cargo bench`) and its results record under the fingerprint. With no recorded run for that fingerprint the run warns and measures solo: the loaded fallback pairs stored baseline samples against a fresh run, and only a recorded run has the samples. `--no-replay` downgrades to that loaded comparison exactly like with `--compare`, and passing both flags is a usage error.

```sh
cargo bench -- --compare-bin ~/builds/colleague/bench   # A/B against their build
```

### Bounding the whole suite

`--max-suite-time <dur>` bounds the run's wall time from dispatch on (selection, history, comparisons, measurement, A/B pairs). The cap is checked between items: the item running when it fires always finishes, and every remaining bench and pair is skipped whole — resume loads and comparisons included, so the bound is simple and predictable. A skipped item measures nothing, persists nothing, and renders no row; it is named on the first-fire stderr warning, on the `--progress` lines (`[5/24] prog (skipped: suite time budget)`), in a run-end stderr summary listing every skipped id, and in the JSON document's `skipped` array. The knob is analysis-only — never hashed into `config_hash`, because it changes which benches a run measures, never what a measured number means — and it never changes the exit code.

## Flag reference

| Flag                            | Effect                                                            |
| ------------------------------- | ---------------------------------------------------------------- |
| `[filter]`                      | run only benches matching the pattern: substring with `^`/`$` anchors on the id, or `tag:` + the same anchors on a bench tag |
| `--skip <pattern>`              | exclude matching benches (same pattern forms, repeatable, any match excludes)  |
| `--list`                        | print registered ids and exit                                    |
| `--log`                         | print the recorded runs (fp, session end, benches, bin, argv) and exit |
| `--progress`                    | one progress line per bench/pair on stderr                        |
| `--json <path\|->`              | write the run document (`-` = stdout, table suppressed)           |
| `--color <auto\|always\|never>` | ANSI colors                                                      |
| `--width <cols>`               | rendered table width (default: terminal size, then `$COLUMNS`, then 80) |
| `--wide`                       | add the min/median/trimmed% columns to the solo and comparison tables |
| `--quiet`                       | suppress the table (JSON unaffected)                             |
| `--compare <fp-prefix\|latest>` | pair against a stored run                                        |
| `--compare-bin <path>`         | pair against an arbitrary binary by path (needs its recorded run) |
| `--no-replay`                   | force the cross-session loaded comparison (no spawning the cached baseline) |
| `--no-fail-on-regressed`        | exit 0 even on a regressed verdict (verdicts unchanged)           |
| `--worker-env <KEY=VAL>`        | env override for the candidate worker (repeatable; `KEY=` clears) |
| `--track-env <KEY>`            | record KEY's value and fold it into the resume/compare identity (repeatable) |
| `--no-resume`                   | re-measure even when cached results match                        |
| `--rerun <pattern>`             | re-measure matching benches (same pattern forms), resume the rest  |
| `--gc <n>`                      | prune cached executables, keep newest n (default 8)              |
| `--slice <dur>`                 | probe target per batch (default 5ms, min 100us)                  |
| `--timer <wall\|cpu>`           | clock the samples measure on (default wall; `cpu` = the measuring thread's CPU time, Unix only); measurement-affecting |
| `--precision <pct>`             | target CI half-width (default 2%)                                 |
| `--confidence <pct>`            | CI level (default 95%)                                           |
| `--noise-threshold <pct>`       | verdict noise band (default 1%)                                  |
| `--share-threshold <pct>`      | note-annotation band for the clone/kernel shares (default 5%, `0` annotates every measured share); analysis-only |
| `--min-samples <n>`             | floor on collected samples (solo) or pairs before the stopping rules may stop (solo default 16; an explicit 0 disables) |
| `--layout-copies <n>`           | layout copies per A/B pair arm (default: adaptive, 4 unless the pair measures cheap-and-micro; `0` disables, max 8) |
| `--confirm-draws <n>`           | confirmation draws per change verdict (default: adaptive, 1, skipped on a cheap-and-micro A/B pair; `0` disables, max 16) |
| `--no-ab`                       | skip the A/B pair measurements; the arms still measure and report as solo benches |
| `--max-time <dur>`              | wall-time cap per bench (default 10s)                            |
| `--max-suite-time <dur>`        | wall-time budget for the whole run; skips the remainder once spent |
| `-h`, `--help`                  | print help                                                       |
| `--version`                    | print the harness version (the `harness_version` of the JSON document) and exit |

Measurement-affecting flags (`--slice`, `--precision`, `--confidence`, `--noise-threshold`, `--min-samples`, `--max-time`, `--timer`) are hashed into the cache key as requested — with `--min-samples` unset, the resolved solo default of 16 is what hashes, so a harness upgrade that changes the default re-measures once; the rest never invalidate stored results. `--track-env` keys hash into a parallel env hash, kept out of `config_hash` on purpose: only runs that pass the flag carry one, so adopting env identity invalidates exactly the suites that opted in. `--timer cpu` switches the timing loop to the measuring thread's CPU time (`CLOCK_THREAD_CPUTIME_ID`, Unix only): the estimate then carries CPU work, with scheduler waits, preemption, and page-fault stalls excluded by the clock itself — a different quantity, which is why the flag is in the cache key and why comparisons refuse to pair the two clocks (a worker that cannot echo the clock back fails the handshake; a stored baseline naming the other clock skips the cross-session comparison). Host facts — the measured timer resolution and the default slice a coarse clock raises — stay out of the key (recorded in `meta.json`), so re-measuring the clock keeps cached results valid. `--layout-copies`, `--confirm-draws`, `--no-ab`, and `--max-suite-time` are analysis-only knobs: they settle or skip verdicts, or bound wall time, without invalidating cached solo results. `--width` and `--wide` reshape only the rendered table: the JSON document always carries the estimate spread, so no flag changes what is recorded. `--share-threshold` is analysis-only too: it moves the note column's clone/kernel share annotation band without touching measurements or the cache key, and the JSON run document header records the effective value so archived runs' annotation bands are comparable. The measurement knobs in depth: [fine-control.md](fine-control.md).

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

Any historical run works as a baseline: run it once on this machine in this workspace, then compare by `latest` or fingerprint prefix. The cached baseline executable makes the comparison drift-free as long as it survives `--gc` (newest 8 fingerprints by default; results files are never pruned).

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
