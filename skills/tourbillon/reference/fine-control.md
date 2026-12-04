# tourbillon measurement machinery

How numbers are produced and how verdicts are settled: sampling, calibration, precision, the noise threshold, confirmation draws, and layout sampling. The parent [SKILL.md](../SKILL.md) is the quick reference. [usage.md](usage.md) covers the CLI, [writing-benches.md](writing-benches.md) the API, [output.md](output.md) results.

## The measurement pipeline

1. **Probe.** A doubling search finds an iteration count whose batch takes about `--slice` (default 5 ms, floor 100 µs). The first probe round is a priming call whose timing is discarded, so a one-time init cannot collapse the search to `iters = 1`; probe rounds are the only warm-up.
2. **Sampling.** Batches of 4 samples, each timing `iters` executions; per-iteration values feed a Welford accumulator.
3. **Stopping.** After each batch: `too_fast` when all samples sit within one measured timer tick; stop when the CI half-width drops below `--precision` of the mean, gated on the effective sample floor; `imprecise` at `--max-time` (default 10 s) or 100k samples. The precision check runs on a doubling schedule (4, 8, 16, ...) with one final pass over the full set at the stop — recomputing the trimmed estimate per batch would cost quadratically. `--max-time` counts samples plus analysis time; under `--timer cpu` a wall window over the whole run, probe included, keeps the cap a wall bound. Comparison pairs follow the same schedule and floors, capped at 100k pairs.

The CI is a t-interval at `--confidence` (default 95%) over Tukey-trimmed samples (1.5×IQR fences, IQR floored at one timer tick scaled per-iteration). Trimming engages only above 16 samples.

Solo benches also report `halves_ratio` (the mean of the second time half over the first's): above 1 the bench slowed across the run, below 1 it sped up. Informational only; a departure of 10% or more annotates `drift ±N%`. Interleaved (comparison/pair) samples carry no ratio.

On Unix, a `getrusage` pair around sampling yields `kernel_share_pct`; a share at or above 5% annotates `kernel N%` — the clock counted syscalls, not the body. `--compare` replay rows do not measure it (bodies run in workers); non-Unix reports no share.

## Run-start calibration

The clock's granularity is measured once per run (~1 ms) and recorded as `timer_resolution_ns` in the JSON `config` object. It feeds the probe's timing clamp (`max(2 × resolution, 1 µs)`), the Tukey IQR floor, and `too_fast` detection; with `--slice` at default it also raises the slice target to `resolution × 1000`, so one sample spans a thousand ticks on a coarse (VM) clock. Resolution is machine state, never hashed into `config_hash`, so re-measuring the same machine's clock keeps cached results valid.

`--timer wall` (default) reads the monotonic wall clock; `--timer cpu` (Unix only) reads the measuring thread's CPU time via `CLOCK_THREAD_CPUTIME_ID`: the estimate carries on-CPU work, with preemption, lock sleeps, and page-fault waits excluded by the clock itself — a different quantity, hence hashed into the cache key. `--max-time` still bounds wall time under `cpu` (a wall window over the whole run). A cached baseline that cannot measure CPU time fails the worker handshake; a stored baseline naming the other clock skips the cross-session comparison. Non-Unix rejects `--timer cpu` at parse time. The same pass warns once per run on Linux about a non-`performance` cpufreq governor, an active scaling range, or enabled turbo (persisted as `environment_warnings`; other platforms no-op).

## Measurement knobs

All seven knobs (`--slice`, `--timer`, `--precision`, `--confidence`, `--noise-threshold`, `--min-samples`, `--max-time`; defaults in the [usage.md](usage.md) flag table) hash into the cache key — changing any re-measures. `--layout-copies` and `--confirm-draws` are analysis-only: they settle verdicts without invalidating cached solo results. Durations accept `s`, `ms`, `us`/`µs`, `ns`, `m`, or a plain number (seconds); percentages accept `2` or `2%`; degenerate values exit 2.

## Sample floors

A multimodal body (bimodal channels, allocator warm-up) can land a whole draw in one mode: that mode is stable, so 4-8 samples meet the precision target and the loop stops with a misleadingly tight CI naming one mode — `--precision` cannot fix this, the slow mode genuinely is tight. A sample floor can, at the cost of wall time on every well-behaved bench — hence the light solo default of 16, larger floors opt-in. Floors come from the CLI (`--min-samples`, hashed into `config_hash`), per-bench (`#[bench(min_samples)]`/`.min_samples`, riding the binary fingerprint), or per-pair (`.min_pairs`; no CLI flag). The effective floor is the maximum of the CLI's and the target's, and may still end a bimodal body `imprecise` (or `inconclusive (cap)`) at the budget rather than guessing one mode — the correct failure mode.

## Precision guidance

Sampling time scales quadratically with precision: halving the target costs roughly 4x the samples. ±2% is everyday development data, not publish-grade; publish-grade runs tighten manually (`--precision 1` or `0.5`), budgeting the quadratic cost. Detecting ≈1% changes is the compare flow's job (`--compare latest`, or `ab_pair` in-process): interleaving cancels machine drift and reaches 1% in ~1 s per bench.

Coverage caveat: the precision rule peeks at the CI at every doubling checkpoint, so the reported interval is conditional on the stopping rule. The engine's fixed-seed simulation measures the cost: realized coverage of a stopped 95% CI sits in the high 80s to mid 90s percent across realistic noise models, and a drifting machine (an AR(1) ramp, far-from-1 `halves_ratio`) drops it to ~66-74%. The default 16-sample floor buys most of the loss back; an empirical-Bernstein sequence would restore nominal coverage at 4-6x the samples (rejected). `--precision 1` buys a smaller error on the mean, never a more honest interval; publish-grade numbers add the confirmation draw, whose diff CI holds nominal coverage.

## Noise threshold

`--noise-threshold` (default 1%) is independent of sampling precision: the band inside which a difference counts as `unchanged`; `0` makes any CI-excluded-from-zero difference significant, at the cost of flagging noise.

## Verdict confirmation draws

An `improved`/`regressed` verdict (pair or `--compare`) is settled against one confirmation draw: the same interleaved measurement again in fresh worker processes. Body placement in the address space is fixed for the life of a process and interleaving cannot cancel it, so the verdict is kept only when the second draw reproduces both verdict and magnitude (`|pct1 - pct2| <= 0.5 * max(|pct1|, |pct2|)`); otherwise it downgrades to `inconclusive` (a failed draw keeps the single-draw verdict, marked `(confirm failed)`; the JSON `confirmation` record carries the status and numbers).

The confirmation costs one more draw plus the workers' spawn cost, skipped when the first draw's wall time plus a fixed spawn floor per copy exceeds a quarter of `--max-time`. A pair redraw runs its workers at the first draw's iteration counts, each worker primed with one timed execution and never re-probed; a `--compare` redraw re-probes like its first draw, a cost the first draw's wall time already carries, so the same gate serves both paths. `--confirm-draws K` (default 1, `0` disables, max 16) runs K draws: every draw must reproduce the verdict (a false verdict with per-draw survival `p` survives with probability `p^K`), and the budget rule scales with the count.

The A/B pair default for the confirmation is cost-adaptive: a redraw's fixed ceremony — a worker pair per copy, each worker spawned and primed with one execution — costs the same wall time whatever the arms take, and on a grid of micro pairs it dominates the measurement. A pair whose arms both probe to at least 8 iterations per sample is cheap-and-micro: it settles change verdicts without the confirmation, the skip annotated `(confirm skipped)`/`skipped-for-cost`. An expensive pair (a slice-scale arm) confirms whenever its budget rule allows. Explicit values always win: per-pair spec knob > explicit CLI flag > adaptive default. `--compare` rows keep the fixed one-draw default.

## Layout sampling: copies and environment pads

A component fixed at link time — loop alignment, instruction-cache sets, predictor aliasing — reproduces in every fresh-process draw. In-process A/B pairs therefore duplicate each arm at K addresses by default: each arm body is compiled into `MAX_LAYOUT_COPIES` (8) physically distinct code copies, and `--layout-copies <n>`/`.layout_copies(K)` select how many are measured (default 8, the compiled maximum: the pooled interval below is Student-t on `K - 1` degrees of freedom, and eight copies settle a quiet pair on fewer pairs in total than four). A per-copy inline padding block grows with the copy index, so the address distance between the arms' measured copies varies across the sweep instead of staying at one fixed stride. Pair `i` measures copy `i % K` of both arms, and the sweep shares the draw's `--max-time` cap.

Every verdict waits until each measured copy holds at least one pair; a change verdict stops on that first sweep only when the same pairs at a 99.9% confidence level yield the same change, and otherwise once every copy holds two. The verdict interval is a random-effects interval over the per-copy diff means (DerSimonian-Laird): placement shifts each copy's diff by a fixed offset, so the between-copy spread of the copy means (`tau2`) is part of the interval and more pairs never shrink it. A tiny real effect therefore settles `unchanged` with an honest interval; a real effect settles `changed` once the placement-averaged difference clears the noise band by more than the spread; a spread that straddles the band with no sampling left to shrink it ends the loop early as `inconclusive (placement)` — once every copy holds eight pairs, the copies demonstrably disagree (heterogeneity test at the 0.1% level), and the converged interval still straddles the band. A larger budget helps nothing there: the spread is a property of the binary's layout, visible in the per-copy range the table prints. The confirmation redraw composes by spawning one worker pair per copy.

Spawned comparison workers carry a random-length environment pad (`__TOURBILLON_LAYOUT_PAD`, up to one page), drawn once per draw and equal for both workers: environment size shifts the initial stack (Mytkowicz), so the pad samples the intra-page placement that ASLR's page-granular shifts never touch, while the equal pad keeps the pair fair.
