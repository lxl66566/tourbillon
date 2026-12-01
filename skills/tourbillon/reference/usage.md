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
cargo bench -- sort                      # ids containing "sort"
cargo bench -- --skip slow               # exclude matching ids
cargo bench -- sort --skip insertion      # combine filter and skip
cargo bench -- --list                    # print ids, exit
```

Filtering is a single substring match on the canonical id (no patterns, no multiple filters; a second positional argument is a usage error). `--skip` excludes by substring. `--list` prints the tree of registered ids without measuring. A positional filter never fabricates `removed` rows in compare mode: baseline-only benches are resolved against the full plan, not the filtered one.

## History: keys, resume, retention

Results live in a machine-local cache, never in `target/` or the repo:

```
<user cache>/tourbillon/workspaces/<ws-key>/runs/<fingerprint>/
  meta.json                 run identity: argv, session times, full-plan bench id list,
                            environment warnings when the census found any
  results/<bench-key>.json  one file per bench: raw samples, estimate, duration, clone and
                            kernel shares
  bin/bench-exec            cached executable copy, for replay interleave
```

- `meta.json` describes the run's binary, not the last invocation: `bench_ids` is the full plan, and a filtered run never rewrites it down to the selection (the selection stays recoverable from `argv`).
- `ws-key` derives from the workspace root's absolute path; linked git worktrees share the main repo's history. Moving the workspace orphans the history.
- `fingerprint` is a normalized self-hash of the bench binary (volatile PE/ELF/Mach-O fields masked so rebuilds hash identically when code is identical).
- `config_hash` covers the measurement knobs (`--slice`, `--precision`, `--confidence`, `--noise-threshold`, `--max-time`). Changing any of them re-measures; changing analysis-only options (color, JSON path, filters, `--layout-copies`, `--confirm-draws`) never does.
- `bench_key` hashes the canonical id for the filename, so user strings never touch the filesystem.

Resume behavior: each bench is persisted the moment it completes. On startup, a bench whose stored file exists under the same fingerprint and config hash loads and renders as `cached` (the stored quality note survives: `cached, imprecise`). Interrupted runs therefore pick up where they stopped. Force re-measurement with:

```sh
cargo bench -- --no-resume           # re-measure everything
cargo bench -- --rerun sort           # re-measure matching ids, resume the rest
```

Retention: result JSON is kept forever (KB-scale per bench); cached executables are pruned to the newest N after each run (`--gc <n>`, default 8). Harness upgrades invalidate history because the harness is inside the hashed binary — the measurer is part of the measurement. A corrupt or missing history degrades the run to stateless with a warning; it never fails the run.

## Comparison workflow

```sh
cargo bench -- --compare latest        # A/B vs the most recent completed run
cargo bench -- --compare 9f3a1c        # A/B vs a fingerprint prefix
cargo bench -- --compare latest --json - > after.json
```

`latest` picks the run with the newest session end among runs that completed with a `meta.json`. A hex prefix must match exactly one run; ambiguity lists the candidates and exits 2, so copy enough characters to be unique.

What happens per bench:

1. Benches are paired by canonical id: the baseline worker's plan index is resolved from the baseline run's recorded plan, never borrowed from the candidate's, and both workers identify the served bench in the `hello` handshake. Inserting or removing benches between builds is therefore safe — shifted ids re-pair correctly, ids present only in the current run render as added rows, ids only in the baseline render as removed rows, and a recorded plan that disagrees with the cached baseline binary downgrades that bench to the loaded fallback with a warning instead of mispairing bodies.
2. If the baseline's executable copy still exists in the cache, comparison runs as **replay interleave**: the current binary spawns two worker children over stdio pipes — a copy of itself and the cached baseline executable — and samples them in lock-step, alternating which side goes first per pair. Each side probes its own binary and both use the smaller iteration count. Per-pair differences feed a t-interval.
3. Otherwise comparison falls back to **loaded mode**: stored raw samples vs a fresh run, Welch t-interval, labeled `cross-session, low-confidence` in the table and JSON. Cross-machine or cross-workspace fingerprints are listed, never compared.

Comparisons stop early when the CI is precise or clearly outside the ±noise band, so a 30% regression shows a verdict after a handful of pairs. Verdict semantics and the settling of a change verdict by confirmation draws (the machinery behind `--layout-copies` and `--confirm-draws`) are covered in [fine-control.md](fine-control.md); how verdicts render in table and JSON is covered in [output.md](output.md). The exit code (1 on any `regressed` verdict) makes `--compare` a drop-in CI gate.

`--worker-env KEY=VAL` (repeatable) sets environment variables in the candidate worker only, e.g. A/B a runtime config flag against the cached baseline that keeps the parent's environment: `--worker-env RAYON_NUM_THREADS=1`. `KEY=` with an empty value clears the variable. Keys under the reserved `__TOURBILLON_` prefix are rejected — they steer the harness (layout copy selection, the layout pad, the RPC token), not the bench. It has no effect in the loaded fallback, where the candidate side is the parent's own run.

## Flag reference

| Flag                            | Effect                                                            |
| ------------------------------- | ---------------------------------------------------------------- |
| `[filter]`                      | run only ids containing the substring (single)                   |
| `--skip <substr>`               | exclude ids containing the substring                              |
| `--list`                        | print registered ids and exit                                    |
| `--json <path\|->`              | write the run document (`-` = stdout, table suppressed)           |
| `--color <auto\|always\|never>` | ANSI colors                                                      |
| `--quiet`                       | suppress the table (JSON unaffected)                             |
| `--compare <fp-prefix\|latest>` | pair against a stored run                                        |
| `--worker-env <KEY=VAL>`        | env override for the candidate worker (repeatable; `KEY=` clears) |
| `--no-resume`                   | re-measure even when cached results match                        |
| `--rerun <substr>`              | re-measure matching ids, resume the rest                          |
| `--gc <n>`                      | prune cached executables, keep newest n (default 8)              |
| `--slice <dur>`                 | probe target per batch (default 5ms, min 100us)                  |
| `--precision <pct>`             | target CI half-width (default 2%)                                 |
| `--confidence <pct>`            | CI level (default 95%)                                           |
| `--noise-threshold <pct>`       | verdict noise band (default 1%)                                  |
| `--layout-copies <n>`           | layout copies per A/B pair arm (default 4, `0` disables, max 8) |
| `--confirm-draws <n>`           | confirmation draws per change verdict (default 1, `0` disables, max 16) |
| `--max-time <dur>`              | wall-time cap per bench (default 10s)                            |
| `-h`, `--help`                  | print help                                                       |

Measurement-affecting flags (`--slice`, `--precision`, `--confidence`, `--noise-threshold`, `--max-time`) are hashed into the cache key; the rest never invalidate stored results. `--layout-copies` and `--confirm-draws` are analysis-only knobs: they settle verdicts without invalidating cached solo results. The measurement knobs in depth: [fine-control.md](fine-control.md).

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
