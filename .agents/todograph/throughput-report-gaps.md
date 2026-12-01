---
id: throughput-report-gaps
description: throughput reporting has no CI and false precision, SI-only Bytes/Elements units, and no group-level or per-arg declaration
status: done
priority: 2
type: task
tags: [throughput, report, api]
assignee: lane-c
created_at: 2026-12-01T19:18:41.162633059Z
updated_at: 2026-12-02T05:41:13.80342904Z
done_at: 2026-12-02T05:41:13.80342904Z
---
Review findings on the throughput feature as landed in the working tree.

1. No uncertainty: the `throughput` column and JSON `throughput.per_sec` are point values printed with 4 significant digits (`13.47 Gelem/s`), while the same row s time/iter carries a 95% CI. The CI on the mean maps monotonically to a rate CI (`count * 1e9 / ci.hi .. count * 1e9 / ci.lo`), so a bracket is nearly free. Criterion prints `thrpt: [lo mid hi]`.
2. Units: only SI-1000 `Bytes`/`Elements`. Criterion has `Bits`, `Bytes` (IEC 1024: KiB/MiB/GiB), `BytesDecimal` (SI 1000) and `ElementsAndBytes` (both reported). A migrating criterion user sees ~4.6..7% different numbers under the same `MB/s` spelling, and network benches (bits/s) have no unit.
3. No group-level declaration: criterion s `group.throughput(...)` covers every bench in the group; here each `#[bench]` in a shape x level matrix repeats `bytes = ...`, and `#[bench_group(bytes = ...)]` is rejected as an unknown option.
4. `args`/`types` expansions share one throughput value: the attribute expands the same `Expr` into every entry, so per-value work volume (e.g. `args = [64, 1024]`, `bytes = 4 * n`) is inexpressible and forces programmatic registration.
5. Cloning shared-input entries report throughput of work+clone without annotation; `clone_share` is visible in the note, but README/usage never say the rate includes the clone.
6. Table surface: a mostly-empty `throughput` column of `—` appears for every row once one bench declares throughput (acceptable, but consider blank); no table tests cover the column/presence/`too_fast` dash (`solo_table`/`compare_table`/`ab_table` render tests all use `throughput: None`).
7. Docs: `docs/DESIGN.md` still lists throughput as a non-goal (section 1) and names it `Bytes`/`Items`; `skills/tourbillon/reference/usage.md` has no throughput section (SKILL.md and both READMEs do).

## Resolution (2026-12-02, lane-c)

All 7 findings landed on branch throughput. Rate CI: monotone map of the time CI
(Throughput::per_sec_ci), JSON per_sec_lo/per_sec_hi, table bracket at >=0.5%
relative half-width. Units: Bytes is now IEC 1024, BytesDecimal/Bits added
(breaking rename of the old SI Bytes, noted in the commit message). Group-level
declaration on bench_group with bench-override and innermost-group-wins. Per-arg
and per-type throughput via per-entry thunks evaluated at registry composition.
Clone annotation documented in README/usage. Table render tests cover the
column, bracket, dash, and too_fast paths. DESIGN section 1 no longer lists
throughput as a non-goal; section 4.6 added; READMEs, SKILL.md, and usage.md
rewritten to the new taxonomy.