# tourbillon measurement machinery

Fine control over how numbers are produced and how verdicts are settled: the sampling pipeline, run-start calibration, precision guidance, the noise threshold, confirmation draws, and layout sampling. The parent [SKILL.md](../SKILL.md) is the quick reference. Companion documents: [usage.md](usage.md) for the CLI, [writing-benches.md](writing-benches.md) for the API, [output.md](output.md) for reading results.

## The measurement pipeline

Each bench goes through:

1. **Probe.** A doubling search finds an iteration count whose batch takes about `--slice` (default 5 ms, floor 100 µs). The probe's first round is a priming call whose timing is discarded, so a one-time init in the first body call (a `LazyLock` corpus read) cannot collapse the search to `iters = 1`; genuinely slow functions still settle there. The probe rounds double as the only warm-up.
2. **Sampling.** Batches of 4 samples, each timing `iters` executions. Per-iteration values feed a Welford accumulator.
3. **Stopping.** After each batch: report `too_fast` when all samples sit within one measured timer tick (checked before the precision rule, so a quantized constant sample set cannot pass as a zero-width CI); stop when the CI half-width drops below `--precision` of the mean with a non-degenerate interval — gated on the effective sample floor (see [Sample floors](#sample-floors)); stop and report `imprecise` when `--max-time` (default 10 s) or 100k samples is hit. The precision check runs on a doubling sample-count schedule (4, 8, 16, ... samples) with one final pass over the full set at the stop — recomputing the trimmed estimate after every batch would cost quadratically in the sample count. The `--max-time` budget counts the samples plus the stopping checks' own analysis time. The same schedule and budget apply to comparison pairs, capped at 100k pairs, with the parent's RPC round-trips counted on top of both sides' samples. The pair loop's verdict stops (early change and precision alike) carry the same floor; the cap and an exhausted stream are never floored.

The CI is a t-interval at `--confidence` (default 95%) over Tukey-trimmed samples (1.5×IQR fences, IQR floored at one measured timer tick scaled to per-iteration units, tick / iters). Raw untrimmed samples are always persisted; the estimate records how many were trimmed.

Each solo bench also reports `halves_ratio`: the mean of the second time half over the mean of the first, computed from the raw samples in collection order. Above 1 the bench slowed across the run (machine drift, a thermal ramp), below 1 it sped up (a warm-up gap the probe rounds did not absorb) — two causes a wide CI folds into noise. The ratio is informational only: it never gates a verdict, appears in the JSON document (`halves_ratio`) and the per-bench results file, and a departure of 10% or more annotates the row `drift +N%`/`drift -N%` in the note column. Comparison and A/B pair samples interleave two bodies, so they carry no ratio. Records written before the field existed backfill it from their persisted raw samples.

On Unix, each bench's sampling is wrapped in a `getrusage` pair (two syscalls per bench): the kernel-mode fraction of the sampled wall time is reported as `kernel_share_pct`, and a share at or above 5% annotates the row `kernel N%` — the wall clock then counted page faults and syscalls, not the body. Solo runs and in-process A/B pairs measure it; `--compare` replay rows do not (the bodies run in worker processes whose rusage the parent cannot see). Non-Unix reports no share.

## Run-start calibration

The clock's real granularity is measured once per run (~1 ms, minimum positive delta between successive `Instant` reads) and recorded as `timer_resolution_ns` in the JSON run document's `config` object. It feeds the probe's timing clamp (`max(2 × resolution, 1 µs)`), the Tukey IQR floor (one tick scaled to per-iteration units, tick / iters, so a per-sample tick cannot widen the fences to where outlier trimming stops working at large iteration counts), and the `too_fast` detection, and — only when `--slice` was left at its default — raises the slice target to `resolution × 1000` so one sample spans a thousand ticks on a coarse (VM) clock. An explicit `--slice` always stands as parsed. The resolution is machine state, not a knob: it never enters `config_hash`, and neither does the clock-raised effective slice (both are recorded in `meta.json`), so re-measuring the same machine's clock keeps cached results valid.

The same run-start pass runs an environment census on Linux: a non-`performance` cpufreq governor, an active scaling range (`scaling_min_freq != scaling_max_freq`), or enabled turbo (`intel_pstate/no_turbo == 0`) each emit a warning to stderr, once per run, persisted in `meta.json` and the run document's `environment_warnings` array. Missing sysfs paths (VMs without cpufreq, non-Intel machines) are skipped silently; other platforms are a no-op.

## Measurement knobs

- `--slice <dur>` — probe target per batch (default 5 ms, min 100 µs).
- `--precision <pct>` — stop when the CI half-width drops below this % of the mean (default 2).
- `--confidence <pct>` — CI level (default 95).
- `--noise-threshold <pct>` — practical-significance band for verdicts (default 1).
- `--min-samples <n>` — floor on collected samples (solo) or pairs (comparisons, A/B pairs) before the stopping rules may stop (default 0, no floor; see [Sample floors](#sample-floors)).
- `--max-time <dur>` — hard wall-time cap per bench (default 10 s).

Durations accept `s`, `ms`, `us`/`µs`, `ns`, `m`, or a plain number (seconds): `1.5s`, `100us`, `2m`. Percentages accept `2` or `2%`. Degenerate values (NaN, inf, zero, ≥100%, unknown units) are rejected with a usage error, exit 2.

All six are hashed into the cache key (see [usage.md](usage.md)): changing any of them re-measures. `--layout-copies` and `--confirm-draws`, below, are analysis-only knobs — they settle verdicts without invalidating cached solo results.

## Sample floors

A multimodal body (bimodal channels, allocator warm-up) can land a whole draw in one mode: that mode is itself stable, so 4-8 samples meet the precision target and the loop stops with a misleadingly tight CI before the other modes are ever sampled — the reported mean names one mode, not the workload. `--precision` cannot fix this (the slow mode genuinely is tight); a sample-count floor can: it keeps the loop sampling toward the other modes, at the cost of wall time on every well-behaved target, so the default stays 0 and the floor is the caller's opt-in.

- `--min-samples N` — the global floor, hashed into `config_hash` like the other measurement knobs. One-time cost: the first run after a harness upgrade re-measures once because the hash input changed.
- `#[bench(min_samples = N)]` or `.min_samples(N)` on a `BenchSpec` — the per-bench floor. It rides the binary fingerprint (changing it rebuilds and re-fingerprints the binary), so no `config_hash` churn and no suite-wide cache invalidation. It covers the bench's own sampling and its `--compare` pair loop (the comparison samples the same body).
- `.min_pairs(N)` on an `AbPairSpec` — the per-pair floor for the A/B pair loop, same fingerprint semantics. There is no `--min-pairs` CLI flag: a floor scales pair cost linearly and buys evidence, never a guaranteed mode hit, so the per-pair surface comes first.

The effective floor is the maximum of the CLI's and the target's. A floor is honest, not magic: on a bimodal body it keeps the loop sampling and may end `imprecise` (or `inconclusive (cap)`) at the budget rather than guessing one mode — that is the correct failure mode.

## Precision guidance

Sampling time scales quadratically with precision — halving the target costs roughly 4x the samples.

- ±2% is for everyday development data. Do not treat it as publish-grade.
- Pre-release and publish-grade benchmarking requires manually tightening precision: `cargo bench -- --precision 1` (or `0.5`), budgeting the quadratic time cost.
- Detecting ≈1% changes is the compare flow's job, not solo's: `--compare latest` interleaves the cached baseline executable with the candidate, canceling machine drift, and reaches 1% in ~1 s per bench. The same property holds inside one binary for two different implementations via `ab_pair`.

Coverage caveat: the precision rule peeks at the CI at every doubling checkpoint (4, 8, 16, ... samples), so the reported interval is conditional on the stopping rule. tourbillon's own fixed-seed simulation (test-gated in the engine, parity-pinned to the shipped loops) measures the cost: across realistic noise models the realized coverage of a stopped run's 95% CI sits in the low-to-high 80s percent — the quietest benches stop on the first batch and hold nominal coverage among untrimmed stops, while per-sample noise near the precision target drops realized coverage to about 81-85%, and a drifting machine (an AR(1) ramp, visible as a far-from-1 `halves_ratio`) drops it to about 60-65% because the process wanders away from any single mean. Two mechanisms drive it: stopping preferentially when the observed variance is low, and the Tukey trim on small stops (at a 4-sample stop a trimmed sample leaves a biased 2-3 sample kept set). A minimum-sample floor of 16 before the first precision check buys most of the loss back at no sample cost on the affected benches — a recorded follow-up candidate, not shipped. An empirical-Bernstein confidence sequence restores nominal coverage but multiplies the sample count by 4-7x at `--precision 1`; rejected. `--precision 1` buys a smaller error on the mean, never a more honest interval; publish-grade numbers pair it with the comparison confirmation draw (a second, stopping-independent measurement), and the pair path's diff CI holds nominal coverage in the same simulation — the interleaved diff cancels the shared drift and its unchanged-band gating stops on centering, not width.

## Noise threshold

`--noise-threshold` (default 1%) is independent of sampling precision: it is the band inside which a difference counts as `unchanged`. Set it to `0` to make any CI-excluded-from-zero difference significant, at the cost of flagging noise.

## Verdict confirmation draws

An `improved`/`regressed` verdict (pair or `--compare`) is settled against one confirmation draw: the same interleaved measurement again in fresh worker processes. The placement of the two bodies in the address space is fixed for the life of a process and interleaving cannot cancel it, so a change verdict is kept only when the second draw reproduces both the verdict and its magnitude (`|pct1 - pct2| <= 0.5 * max(|pct1|, |pct2|)`); otherwise it is downgraded to `inconclusive`. A failed draw keeps the single-draw verdict under a stderr warning, marked `(confirm failed)` in the table; the JSON `confirmation` record carries the status (`confirmed` / `unconfirmed` / `failed` / `skipped` / `skipped-for-cost`) and the second draw's numbers.

The confirmation costs one more draw plus two worker spawns and one probe sequence per layout copy of both arms (the redraw re-probes every worker, and one probe costs up to six slice-scale rounds), and is skipped when the first draw's wall time plus the spawn and probe floors exceeds a quarter of `--max-time`. `--confirm-draws K` (default 1, `0` disables, max 16) runs K draws instead of one: every draw must reproduce the verdict and its magnitude, a false verdict with per-draw survival probability `p` survives K draws with probability `p^K`, and the budget rule scales with the count — the sequence runs only when K times the projected draw cost fits the quarter-`--max-time` slice. When more than one draw ran, the JSON record lists every draw in its `draws` array; single-draw records keep their exact old shape.

On A/B pairs the default draw count resolves cost-adaptively (see [Cost-adaptive pair defaults](#cost-adaptive-pair-defaults)): a cheap-and-micro pair skips the confirmation, and that skip is its own annotation — `(confirm skipped)` in the table, `{status: "skipped-for-cost"}` in the JSON — never a silent absence. An explicit `--confirm-draws` value (or a per-pair `.confirm_draws(K)` on the pair spec) is never adjusted by the adaptive scheme.

## Cost-adaptive pair defaults

A pair's fixed ceremony (four layout copies, a confirmation redraw with one worker pair per copy, re-probes) costs the same wall time whether the arms take microseconds or milliseconds; on a grid of micro pairs the ceremony dominates the measurement and the copy-agreement rule collapses tiny real effects into `inconclusive (placement)` at a high rate. A/B pairs therefore resolve their rigor cost-adaptively: both arms probe before the pair loop anyway (the estimate is free), and a pair whose arms both probe to at least 8 iterations per sample — one workload draw far under the slice scale — counts as cheap-and-micro.

- Micro pair: the draw runs unduplicated (no copy sweep, so the placement downgrade cannot fire) and a change verdict settles without the confirmation redraw, annotated `skipped-for-cost`.
- Expensive pair (a slice-scale arm probes to one iteration per sample): today's rigor — four copies, one confirmation draw.
- Explicit values always win, in the ownership order per-pair spec knob (`.layout_copies(K)` / `.confirm_draws(K)`) > explicit CLI flag > adaptive default; an explicit flag is never silently adjusted.

The outcome records the effective rigor: `layout_copies` names the copy count the draw actually ran at (the field is absent on an unduplicated draw), and the skip is annotated on every change verdict it settled. `--compare` rows between two builds keep the fixed default of one confirmation draw — the adaptive scheme is a pair-side default.

## Layout sampling: copies and environment pads

A component fixed at link time (loop alignment, instruction-cache sets, predictor aliasing) reproduces in every fresh-process draw. In-process A/B pairs therefore duplicate each arm at K addresses by default: each arm body is compiled into `MAX_LAYOUT_COPIES` (8) physically distinct code copies — `--layout-copies <n>`/`.layout_copies(K)` only select how many of them are measured — and a per-copy inline padding block grows each copy's code size with its index, so the address distance between the two arms' measured copies varies across the sweep instead of staying at one fixed stride (a fixed stride would keep the arms' relative geometry identical at every copy and sample absolute placement only). Pair `i` measures copy `i % K` of both arms, and the sweep shares the draw's `--max-time` cap (a duplicated draw stops with about K fewer pairs per copy). An early change verdict waits until every measured copy holds at least two pairs, so the per-copy evidence is never a single sample; the verdict is then kept unless a copy's own percent effect disagrees with the others in sign or magnitude beyond the confirmation tolerance and its confidence interval fully excludes the pooled effect — per-copy percents from a handful of pairs jitter far past the tolerance, and a downgrade needs the disagreement to be statistically confirmed. Such a copy downgrades the verdict to `inconclusive (placement)`. Control the count with `--layout-copies <n>` (default: adaptive — 4 unless the pair's probes classify it cheap-and-micro, then unduplicated; `0` disables, max 8) or per pair via `.layout_copies(K)` on the pair spec; the confirmation redraw composes by spawning one worker pair per copy. On the example suite this kills a fake regression: the `sum_styles` pair, whose two semantically identical arms read `+90%` at a single fixed address pair, reads `unchanged` in every duplicated run.

Stateful arms (`ab_pair_state`) copy the same way: each copy is one fresh factory build — fresh state per copy — monomorphized over the concrete `FnMut` body, so the body code is duplicated at K addresses like the `Fn`-arm copies.

Spawned comparison workers carry a random-length environment pad (`__TOURBILLON_LAYOUT_PAD`, up to one page of filler), drawn once per measurement draw and equal for both workers of the draw: environment size shifts the initial stack and everything below it (Mytkowicz), so the pad samples the intra-page placement component that ASLR's page-granular shifts never touch, while the equal pad keeps the pair fair. The in-process first draw of an A/B pair keeps the parent's placement.
