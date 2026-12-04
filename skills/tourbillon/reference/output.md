# Reading tourbillon output

How results render for humans and machines: the table, its notes and verdicts, the JSON document schema, and exit codes. The parent [SKILL.md](../SKILL.md) is the quick reference. [usage.md](usage.md) covers the CLI, [writing-benches.md](writing-benches.md) the API, [fine-control.md](fine-control.md) measurement machinery.

## Human table

The solo table, suppressed by `--quiet` or `--json -`:

```
benchmark      │ time/iter  95% CI         │ samples
───────────────┼───────────────────────────┼────────
takes_n/10_000 │  1.416 µs  [1.408..1.425] │       4
sort
└─ insertion   │    611 ns  [610..612]     │       4
```

Compare runs insert `Δ vs <spec> (fp-prefix)` — the `--compare` argument or `--compare-bin` path plus a fingerprint prefix — and a verdict column after time/iter. A `throughput` column appears right after the CI when any bench declares work volume (syntax: [writing-benches.md](writing-benches.md)): the point rate, or a CI bracket when its relative half-width reaches 0.5%; `too_fast` entries print a dash. `--wide` adds `min`/`median`/`trimmed%` columns — the spread fields the JSON always carries.

### Note column

Appears only when at least one bench has one:

- `imprecise` — `--max-time` or the sample cap hit before the precision target.
- `too fast` — all samples within one measured timer tick.
- `cached` — loaded from history; prefixes the original quality note (`cached, imprecise`).
- `†cross-session` — loaded-fallback comparison; a footer explains the low-confidence caveat.
- `baseline config differs` — the baseline ran under different knobs; a footer explains the caveat.
- `clone N%` — the harness-performed clone's share of the estimate (cloning entries: `bench_with_setup_mut`, `ab_pair_mut` arms, attribute `args`), at or above `--share-threshold`.
- `kernel N%` — kernel-mode share of the sampling's wall time (Unix), at or above `--share-threshold`.- `drift +N%` / `drift -N%` — the halves ratio departed from 1 by ≥10%: the second time half ran that much slower (`+`) or faster (`-`). Informational, never gates a verdict.

### A/B pairs, colors, width

A/B pair rows append after the solo or comparison table: the candidate arm's interleaved mean in `time/iter`, the drift-free ratio in `Δ vs baseline`, a `verdict` column, and the `pairs` count; arm rows appear in the solo table with the pair's arm names, and each verdict annotation prints one dim explanation line under the table. Green `improved`, red `regressed`, yellow `inconclusive`/`cached`.

The table sheds width in value order: `note`, then `samples`, then `throughput`, then the `--wide` columns, then the CI; footnoted annotations shorten next (the footnote lines explain each), and long ids truncate with `…` only last — ids are the only row-identifying data. Width comes from the terminal, then `$COLUMNS`, then 80 (piped output renders at 80 unless `COLUMNS` is exported); `--width <cols>` overrides.

## Verdicts

- `improved` / `regressed`: CI outside the noise band in that direction.
- `unchanged`: CI inside the noise band.
- `inconclusive`: the time cap hit first (`cap`), a change verdict failed its layout confirmation (`unconfirmed`), or a duplicated pair's copies disagree so widely that the pooled interval converged onto a width that still straddles the noise band (`placement`). The reason appears as the table parenthetical and as `inconclusive_reason` in JSON; a larger budget helps the cap, never a layout reason.

A change verdict on a cheap-and-micro A/B pair settles through the in-process confirmation redraw (cost-adaptive confirmation default), annotated `(confirm in-process)` / `confirmed-in-process` — a lower evidence grade than the fresh-process confirmation a slice-scale pair gets, because the in-process draw re-checks the verdict without a fresh address-space placement. An explicit `--confirm-draws` count (pair spec or CLI flag) asks for the fresh-process redraw instead; `0` disables the confirmation and carries no annotation. The machinery: [fine-control.md](fine-control.md).

## Run-level stderr lines

A run that resumed rows ends with `N of M rows served from cache; --no-resume re-measures, --rerun <pattern> picks rows` (recorded as `cached_rows` in `meta.json`), so a fully-resumed run stays distinguishable from a fresh one even under `--quiet`. A run cut by `--max-suite-time` warns once when the cap fires, marks each skipped item's `--progress` line, and lists skipped ids at run end; the JSON `skipped` array is the machine-readable record.

## JSON document

One document per run: `--json <path>` writes a file, `--json -` writes pure JSON to stdout (table suppressed). Carries:

- Run metadata: `schema_version` (renames bump it — check it first), fingerprint, `session_start`/`session_end`, `harness_version`, `toolchain`, `host`, `argv` (worker-env redacted), `bench_ids` (the full plan), `config` (`timer`, `timer_resolution_ns`), `config_hash`, `share_threshold`, `compare_baseline`/`compare_baseline_label` on compare runs, `removed` (baseline-only ids), `environment_warnings`, `skipped`.
- Per-bench results: raw samples (`samples`: `iters`, `count`, untrimmed `ns`), provenance (`measured`/`cached`), spread fields (`median_ns`, `mad_ns`, `min_ns`/`max_ns`, Tukey-fenced `fenced_lo_ns`/`fenced_hi_ns`), `tags` when declared.
- An optional `throughput` object: `unit` (`bytes` IEC | `bytes_decimal` | `bits` | `elements`), `count`, `per_sec`, rate CI `per_sec_lo`/`per_sec_hi`.
- Optional `halves_ratio` (solo only; a departure of 10% or more annotates `drift ±N%`; interleaved samples carry no ratio), `clone_share_pct` (cloning entries), `kernel_share_pct` (Unix).
- Comparison records: both sides' raw per-pair samples (`a_samples`/`b_samples`), `baseline_note`, `baseline_config_hash` (a mismatch with the run's `config_hash` surfaces as `baseline_config_differs: true`), and the `confirmation` object (`status`: `confirmed`/`confirmed-in-process`/`unconfirmed`/`unconfirmed-in-process`/`failed`/`skipped`/`skipped-for-cost`) plus a `draws` array of every completed draw.
- An `ab` array (absent without pairs or under `--no-ab`): per pair the ids, `cand_iters`/`base_iters` (asymmetric arms' independent counts), `cand_mean_ns`/`cand_ci`, `diff_mean_ns`/`pct`/`ci`, `confidence_level`, `verdict`, `pairs`, the raw per-pair sample arrays `cand_samples`/`base_samples`, `tags` when declared, and — on a duplicated pair — `layout_copies`, `copy_pcts`, `copy_pairs`, `copy_pct_spread` (omitted unduplicated; the table appends the copy range to the delta cell when the spread exceeds the tolerance).

## Exit codes

- 0: normal run (unchanged verdicts included).
- 1: any `regressed` verdict — `--compare` or A/B pair — so both flows work as CI gates; `--no-fail-on-regressed` keeps the verdicts but exits 0.
- 2: usage or IO error.
