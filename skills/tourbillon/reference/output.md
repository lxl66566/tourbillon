# Reading tourbillon output

How results render for humans and machines: the table, its notes and verdicts, the JSON document schema, and exit codes. The parent [SKILL.md](../SKILL.md) is the quick reference. Companion documents: [usage.md](usage.md) for the CLI, [writing-benches.md](writing-benches.md) for the API, [fine-control.md](fine-control.md) for measurement machinery.

## Human table

The solo table (suppressed by `--quiet`, or by `--json -`):

```
benchmark      │ time/iter  95% CI         │ samples
───────────────┼───────────────────────────┼────────
takes_n/10_000 │  1.416 µs  [1.408..1.425] │       4
sort
└─ insertion   │    611 ns  [610..612]     │       4
```

Compare runs insert `Δ vs <spec> (fp-prefix)` — the user-facing `--compare` argument or `--compare-bin` path plus a fingerprint prefix, so an archived table row maps back to the baseline run — and a verdict column after time/iter, and a `throughput` column appears right after the CI when any bench declares work volume (declaration syntax: [writing-benches.md](writing-benches.md)). The throughput cell prints the point rate, or a CI bracket when the rate's relative half-width reaches 0.5% (`625 MiB/s [618.8..631.3]`); `too_fast` entries print a dash, and entries without a declaration leave the column empty.

`--wide` adds three estimate columns after the CI of the solo and comparison tables: `min` (lowest raw sample), `median`, and `trimmed%` (the share of the raw samples the Tukey trim removed). They are the spread fields the JSON document always carries; without the flag they stay JSON-only.

### Note column

The note column appears only when at least one bench has one, and carries:

- `imprecise` — the `--max-time` or sample cap was hit before the precision target.
- `too fast` — all samples sit within one measured timer tick.
- `cached` — loaded from the fingerprint history instead of measured; prefixes the original quality note when one exists (`cached, imprecise`).
- `†cross-session` — loaded-fallback comparison; a footer explains the low-confidence caveat.
- `baseline config differs` — the compared-against baseline run measured under different knobs (`--slice`, `--precision`, `--max-time`, `--noise-threshold`); a footer explains that a cross-session delta mixes two configs.
- `clone N%` — the harness-performed clone's share of the per-iteration estimate (entries whose timed body clones a harness-built value: `bench_with_setup_mut`, `ab_pair_mut` arms, attribute `args` entries), at or above `--share-threshold` (default 5%); a significant share styles yellow.
- `kernel N%` — kernel-mode share of the sampling's wall time (Unix), at or above `--share-threshold`.
- `drift +N%` / `drift -N%` — the halves ratio departed from 1 by at least 10%: the second time half of the raw samples ran that much slower (`+`, machine drift or a thermal ramp) or faster (`-`, a warm-up gap) than the first. Informational: it never gates a verdict.

### A/B pair section

The human report appends a second table section after the solo or comparison table:

```
sort/n20000/baseline  │  1.166 ms  [1.163..1.169] │       4 │ cached
sort/n20000/candidate │  172.2 µs  [170.5..174.0] │       4 │ cached

A/B pairs — interleaved candidate vs baseline
benchmark   │ time/iter  95% CI         │ Δ vs baseline    │ verdict  │ pairs
────────────┼───────────────────────────┼──────────────────┼──────────┼──────
sort/n20000 │  174.1 µs  [170.0..178.1] │ -85.13% [±0.60%] │ improved │     4
```

`time/iter` is the candidate arm's interleaved mean; `Δ vs baseline` is the drift-free ratio. Each verdict annotation and the A/B copy range print one dim explanation line under the table when they appear, so the shorthand is never left unexplained. Arm rows in the solo table above carry the pair's arm names — `candidate`/`baseline` by default, or the pair's custom names (`.with_arm_names(...)`).

### Colors

Green `improved`, red `regressed`, yellow `inconclusive`/`cached`; `--color never` disables, `auto` follows the terminal.

### Narrow terminals

The table sheds width in value order: the `note` column drops first, then `samples`, then `throughput`, then the `--wide` columns, then the CI column. Next the footnoted annotations shorten — verdict parentheticals (`inconclusive (cap)` becomes `inconclusive`, `regressed (confirm failed)` becomes `regressed`) and the A/B copy range in the delta cell — because the dim footnote lines under the table explain each one. Only then do long ids truncate with `…`, clamped to whatever width budget remains so the table never exceeds the terminal: ids are the only row-identifying data, so they never truncate while anything else can go first. When columns drop, one stderr notice names them: `note: table narrowed to 80 columns; dropped: throughput, samples`.

The rendered width comes from the terminal size, then `$COLUMNS`, then 80 — so piped output (CI logs, files) renders at 80 columns unless `COLUMNS` is exported. `--width <cols>` overrides the probe for every table of the run.

## Verdicts

- `improved` / `regressed`: CI outside the noise band in that direction.
- `unchanged`: CI inside the noise band.
- `inconclusive`: the time cap was hit first, or a change verdict failed its layout confirmation, or a duplicated pair's per-copy effects disagreed beyond the tolerance with statistically confirmed intervals. The stop reason separates the three in the table (`inconclusive (cap)` vs `inconclusive (unconfirmed)` vs `inconclusive (placement)`) and in JSON (`inconclusive_reason`: `cap` | `unconfirmed` | `placement`): a larger budget helps the cap, never a layout reason. On a narrow terminal the parenthetical drops (see Narrow terminals) and the footnote under the table carries the reason.

A change verdict on an A/B pair whose probes classified it cheap-and-micro settles without the confirmation redraw (the cost-adaptive default): the verdict stands at a lower rigor level and is annotated `(confirm skipped)` in the table and `skipped-for-cost` in JSON — never a silent absence. An explicit `--confirm-draws 0` disables the confirmation by the caller's own choice and carries no annotation. The confirmation machinery behind `unconfirmed` and `placement` is covered in [fine-control.md](fine-control.md).

## Run-level stderr lines

Besides per-row warnings, a run that resumed at least one row ends with one stderr line after the reports — `N of M rows served from cache; --no-resume re-measures, --rerun <pattern> picks rows` — so a fully-resumed run stays distinguishable from a fresh one even under `--quiet`, where the table and its per-row `cached` notes are suppressed. `meta.json` records the same count as `cached_rows` once the run completes.

A run cut short by `--max-suite-time` carries three more markers: a once-per-run warning when the cap fires (`--max-suite-time <dur> exhausted after <elapsed>; the remaining benches and pairs skip measurement`), `(skipped: suite time budget)` on the `--progress` line of each skipped item, and a run-end summary listing every skipped id. A skipped item measures nothing, persists nothing, and renders no row in the table or `results` — the JSON `skipped` array is the machine-readable record of what the run did not do.

## JSON document

Machine output is one JSON document per run: `--json <path>` writes a file, `--json -` writes pure JSON to stdout with the table suppressed. The document carries:

- Run metadata: `schema_version` (the document's schema version — field renames bump it, so scripts should check it before keying on names), fingerprint, `session_start`/`session_end`, `harness_version`, `toolchain` (null when not observable), `host` (`os`/`arch`), `argv` (with `--worker-env` values redacted like `meta.json`), `bench_ids` (the binary's full plan), `config` (including the clock the run timed with — `timer`: `wall`|`cpu` — and the measured `timer_resolution_ns`), `config_hash`, `share_threshold` (the analysis-only `--share-threshold` fraction behind the note column's share annotations), the resolved baseline fingerprint `compare_baseline` with the user-facing `compare_baseline_label` on compare runs (the `--compare` spec or `--compare-bin` path), `removed` (baseline-only ids) when a compare run has them, `environment_warnings` when the run-start environment census on Linux found unstable CPU frequency management, and `skipped` (the bench and pair ids the `--max-suite-time` budget never ran) when a run was cut short by the budget.
- Per-bench results with raw samples (`samples`: `iters`, `count`, and the raw untrimmed array `ns`) and provenance (`measured`/`cached`), each estimate's spread fields (`median_ns`, `mad_ns`, the raw extremes `min_ns`/`max_ns`, the Tukey-fenced extremes `fenced_lo_ns`/`fenced_hi_ns` — pytest-benchmark's `ld15iqr`/`hd15iqr`; without `--wide` the table keeps only time/CI, the extremes stay JSON-only), and `tags` (the tags declared on the bench and its enclosing groups; present only when the bench declares any, so tag-less records keep their exact shape).
- An optional `throughput` object per result: `unit` (`bytes` IEC | `bytes_decimal` | `bits` | `elements`), `count`, `per_sec`, and the rate CI `per_sec_lo`/`per_sec_hi`.
- An optional `halves_ratio` per result: the mean of the second time half over the mean of the first, taken over the raw samples in collection order — above 1 the bench slowed across the run (machine drift, a thermal ramp), below 1 it sped up (a warm-up gap). Present whenever both halves hold positive samples; a `drift ±N%` note annotates the row at or above a 10% departure. Solo runs only: comparison and A/B pair samples interleave two bodies, so their per-position order carries no drift meaning.
- An optional `clone_share_pct` per result (percent of the per-iteration estimate spent cloning, present only on entries whose timed body clones a harness-built value: `bench_with_setup_mut`, `ab_pair_mut` arms, attribute `args` entries).
- An optional `kernel_share_pct` per result (percent of the sampling's wall time spent in kernel mode; Unix only, a `kernel N%` note annotates the row at or above `--share-threshold`).
- Full comparison records, including both sides' raw per-pair samples (`a_samples`/`b_samples` — the archive suffices for re-analysis without the local history), the optional baseline-annotation fields `baseline_note` (the stored baseline record's quality note) and `baseline_config_hash` (hex of the measurement config the baseline was measured under; a mismatch with the run's own `config_hash` means the delta mixes two measurement budgets, surfaced as `baseline_config_differs: true`), and the `confirmation` object (`status`: `confirmed` / `unconfirmed` / `failed` / `skipped` / `skipped-for-cost`, with the second draw's numbers) and, when more than one confirmation draw ran, the `draws` array listing each draw.
- An `ab` array for A/B pair records (absent when the run has no pairs, including a `--no-ab` run):

```json
{"ab": [{"id": "sort/n20000", "candidate": "sort/n20000/candidate", "baseline": "sort/n20000/baseline",
          "cand_iters": 29, "base_iters": 4, "cand_mean_ns": 173389.2, "cand_ci": [170743.6, 176034.9],
          "diff_mean_ns": -989236.5, "pct": -85.09, "ci": [-995100.0, -983300.0],
          "confidence_level": 0.95, "verdict": "improved", "pairs": 4,
          "layout_copies": 4, "copy_pcts": [-85.2, -85.0, -85.1, -85.3], "copy_pairs": [2, 2, 2, 2], "copy_pct_spread": 0.3,
          "cand_samples": [5052296, 5049301, 4956062, 5055492], "base_samples": [4653155, 4668303, 4646302, 4634059]}]}
```

`cand_iters`/`base_iters` show the independent per-arm iteration counts of asymmetric arms. A pair with declared tags carries them as a `tags` array (present only when the pair declares any, so tag-less records keep their exact shape). Duplicated pairs carry `layout_copies`, `copy_pcts` (one percent effect per measured copy), `copy_pairs` (the pair count per measured copy, aligned with `copy_pcts`), and `copy_pct_spread`; the four fields are absent when the pair runs unduplicated (the cost-adaptive default for a cheap-and-micro pair), and the table appends the copy range to the delta cell when the spread exceeds the magnitude tolerance.

Field names are stable per schema version, so scripts that check `schema_version` first can key on them.

## Exit codes

- 0: normal run (unchanged verdicts included).
- 1: any `regressed` verdict — union of `--compare` verdicts and A/B pair regressions, both comparison modes included — so both flows work as CI gates. `--no-fail-on-regressed` keeps the verdicts in the table and JSON but exits 0; the loaded cross-session low-confidence caveat stays on the report surface either way.
- 2: usage or IO error.
