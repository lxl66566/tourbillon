# Research: measurement, statistics, and reporting in criterion, divan, nanobench

> Historical snapshot: written against the tree at research time; facts about external projects hold as written, while tourbillon-specific references (code paths, documents) may have drifted since.

Sources (sparse clones, deleted after research; criterion lives in the Criterion-rs org — `bheisler/criterion.rs` is a redirect and has no 0.8.x tags):

- criterion `criterion-v0.8.2` @ 7f0d745, https://github.com/Criterion-rs/criterion.rs
- divan main @ 55ec68e, https://github.com/nvzqz/divan
- nanobench (C++, martinus) main @ 7252da9, https://github.com/martinus/nanobench

Scope excludes what the layout-confirmation design review (a note since removed from the tree) already covers for criterion 0.8.2 (bootstrap comparison, two-stage significance, per-sample alloca stack shift, linear-sampling iteration ramp) and what `docs/research/tango.md` covers. Those mechanisms are listed for completeness with pointers, not re-analyzed.

## 1. criterion 0.8.2

### 1.1 Warm-up doubling loop and its overshoot

`warm_up` (`src/routine.rs:279-305`) runs the body with `iters = 1`, then doubles (`b.iters = b.iters.wrapping_mul(2)`, line 302) after every batch, accumulating `elapsed_time`, and returns the first time the accumulated time exceeds `how_long` (line 298). The check happens after the batch completes, and the doubling batch takes roughly as long as everything before it combined: if the accumulated time at batch k is `S_k <= T`, the final total is `S_{k+1} = 2*S_k + met` where `met` is one batch's mean time. **Worst-case overshoot is just under 100%: the warm-up ends somewhere in `(T, 2T]`.** With the default `warm_up_time = 3 s` (`src/lib.rs:425`) that is up to ~6 s. The same "check after execution" shape applies to `warm_up`'s caller: `sample` has no way to stop a batch mid-flight, so per-benchmark time budgets overshoot by up to one batch.

The returned `(elapsed, iters)` pair drives everything downstream: `met = wu_elapsed / wu_iters` (routine.rs:148) is the sole input to iteration-count planning. A single bad batch inside the warm-up (a scheduler preemption during the last doubling round) inflates `met` and shrinks all sample iteration counts proportionally — there is no confirmation reading.

```rust
// src/routine.rs:281-305 (condensed)
let mut b = Bencher { iters: 1, .. };
let mut total_iters = 0;
let mut elapsed_time = Duration::from_millis(0);
loop {
    (*f)(&mut b, black_box(parameter));
    b.assert_iterated();
    total_iters += b.iters;
    elapsed_time += b.elapsed_time;
    if elapsed_time > how_long {
        return (elapsed_time.as_nanos() as u64, total_iters);
    }
    b.iters = b.iters.wrapping_mul(2);
}
```

### 1.2 Iteration ramp per sample

`ActualSamplingMode::iteration_counts` (`src/lib.rs:1412-1477`):

- **Linear** (default when it fits): counts `d, 2d, 3d, ..., nd` for `n = sample_size` (default 100), with `d = ceil(m_ns / met / (n(n+1)/2))` — the arithmetic ramp fits the geometric sum `n(n+1)/2 * d` into `measurement_time` (default 5 s). This ramp is why slope regression is meaningful: `iters` varies, giving the regression leverage.
- **Flat**: `n` samples of `ceil(m_ns/n/met)` iterations each.
- **Auto** (`src/lib.rs:1378-1402`) picks Flat when the linear plan's expected time exceeds `2 * target_time`, i.e. when the benchmark is too slow for a 100-sample ramp.

`expected_ns` is reported to the UI (`measurement_start`, routine.rs:193) but **not enforced**: the run executes all 100 planned samples regardless, so a warm-up underestimate stretches the run proportionally with no cap and no warning. The `d == 1` warning (lib.rs:1430-1442, "Unable to complete 100 samples") only fires when the plan is at the iteration floor.

### 1.3 Quick mode: criterion's hidden adaptive stopping

`routine.rs:88-130` — `--quick` replaces the warm-up + fixed-ramp protocol with a doubling search: run `n`, then `2n`; compute a two-point mean `t = (t_prev + 2*t_now)/5` and stdev `sqrt((t_prev - t)^2 + (t_now - 2t)^2)`; stop when `stdev < 0.05 * t` AND at least 100 ms elapsed, or at `measurement_time`; return the last two samples `(n, 2n)` as a "Linear" sample of size 2.

```rust
// src/routine.rs:113-123 (condensed)
loop {
    let t_now = *self.bench(measurement, &[n * 2], parameter).first().unwrap();
    let t = (t_prev + 2. * t_now) / 5.;
    let stdev = (sq(t_prev - t) + sq(t_now - 2. * t)).sqrt();
    let elapsed = time_start.elapsed();
    if (stdev < target_rel_stdev * t && elapsed > minimum_bench_duration)
        || elapsed > maximum_bench_duration {
        /* return both samples as a Linear 2-sample set */
    }
    n *= 2;
    t_prev = t_now;
}
```

This is a genuine confidence-driven stopping rule (relative-deviation target), and it is the only adaptive stopping criterion ever shipped in criterion. Its weaknesses: 2-sample statistics, a stdev estimate from two points that is itself extremely noisy, and the stdev target is the significance level (0.05) repurposed as a relative-deviation knob.

### 1.4 Estimators reported

`analysis/mod.rs:291-337` + `src/estimate.rs`:

- **typical()** = the OLS slope through the origin (`Slope::fit`, `stats/bivariate/regression.rs:20-29`), falling back to the mean when sampling was Flat (`estimate.rs:115`). Slope is the headline number: it fits time-vs-iters, so per-sample fixed overhead (loop cost, timer cost) biases the intercept, not the slope — a structural advantage over per-iteration means for a varying iteration ramp, which tourbillon's fixed-iters design does not have.
- Alongside: mean, median, MAD (x1.4826 analog via `median_abs_dev`), std dev — each with a **bootstrap CI** (100,000 resamples, `nresamples`, lib.rs:420) over the per-iteration average times (`iters[i] / times[i]`, analysis/mod.rs:124-128).
- **R^2** of the slope is computed (`regression.rs:33-51`) but shown only in `--verbose` output (`report.rs:714-719`) and never used to flag anything.

### 1.5 Suspicious-result flags

- Zero-time guard: any sample reporting 0 per iteration aborts analysis with an error (analysis/mod.rs:114-122).
- **Outlier census, no trimming**: Tukey fences classify each avg-time sample as low/high, mild/severe (`tukey::classify`, analysis/mod.rs:141; fences at 1.5x and 3x IQR, `stats/univariate/outliers/tukey.rs`). The CLI prints "Found N outliers among M measurements" (report.rs:458-489) — but the outliers are **not removed** from any estimate or CI; the flag is informational only. Doc claim vs code: the book's "these are typically ignored" is not implemented; everything is used.
- d==1 iteration-floor warning (lib.rs:1430-1442).
- No drift/frequency-scaling detection, no environment checks of any kind.

### 1.6 Timer and loop-overhead accounting

- `WallTime` wraps `std::time::Instant` (`measurement.rs:240-247`). No TSC, no calibration.
- `Bencher::iter` (bencher.rs:71-90) documents its timing model explicitly: `elapsed = Instant::now + iters * (routine + mem::drop(O) + Range::next)`. **The loop's own decrement-and-branch is inside the measured window and is never measured or subtracted.** Same for `iter_batched` variants. So criterion's per-iteration number is a small constant high-biased by ~1-3 ns of loop overhead, which the slope estimator (1.4) partially hides but the mean/median do not.

## 2. divan (main, 55ec68e)

### 2.1 "No warm-up": actually a discarded tuning stage

There is no warm-up phase by name. `initial_mode` (`benchmark/mod.rs:1138-1145`) starts every bench in `BenchMode::Tune { sample_size: 1 }`, which **doubles `sample_size` every round** until the slowest sample in the round exceeds 100x the measured timer precision (`mod.rs:792-798`), then switches to `Collect`. Every tuning round **clears all recorded samples** (`mod.rs:782-785`) before the next round, so tuning measurements are discarded — they are warm-up by another name, sized by timer precision rather than wall time. In-flight TODOs admit the weaknesses: early rounds are quick and later rounds slow means benchmarking takes very long, and `sample_size` ignores input-generation and drop cost (mod.rs:778-789).

### 2.2 Sample structure and budgets

- Default `sample_count = 100` samples, all at the one `sample_size` the tuner found (`DEFAULT_SAMPLE_COUNT`, mod.rs:40). Fixed counts, not adaptive: no stopping rule anywhere, no CI machinery, no confidence target.
- The loop condition (mod.rs:655-665): stop when `elapsed >= max_time`; keep going while samples remain or `elapsed < min_time`. Defaults: `min_time = 0`, `max_time = unbounded` (options.rs:81-87), so by default divan runs exactly 100 samples and finishes fast — the speed claim comes from small fixed work, not adaptivity.
- `skip_ext_time` (options.rs:36-39, mod.rs:680-683): with it, `elapsed` counts only time inside `benched` (computed from sample timestamps rather than the wall clock); without it, input generation and drops count toward the budget. Either way the reported time is the sample's own wall duration.
- Multi-threaded sampling: `--threads N` spawns N threads recording samples around a `Barrier` (mod.rs:617-708) to measure contention. Each thread contributes its own `RawSample` per round.

### 2.3 Loop-overhead measurement and subtraction — divan's most borrowable idea

`src/time/timer.rs:139-207`: at startup (cached per timer kind in a `OnceLock`) divan measures **its own sample-loop overhead** — a 10,000-iteration `black_box` loop, 100 rounds, taking the **minimum** non-zero per-iteration time — plus, when allocation counting is active, the per-op cost of the alloc tallies (`measure_alloc_info_overhead`, timer.rs:237-272, min over 100 x 50,000-op rounds). Every recorded sample then has `TimedOverhead::total_overhead(sample_size, alloc_info)` (timer.rs:335-362) **saturating-subtracted** from its duration before it becomes a `TimeSample` (mod.rs:808-819: `sample_duration_sub_overhead`).

```rust
// src/benchmark/mod.rs:808-819 (condensed)
let sample_duration_sub_overhead = |raw_sample: &RawSample| {
    let overhead = bench_overheads
        .total_overhead(sample_size, &raw_sample.alloc_info);
    FineDuration {
        picos: raw_sample.duration().clamp_to(timer_precision).picos
            .saturating_sub(overhead.picos),
    }
    .clamp_to(timer_precision)
};
```

The claimed precision of the subtraction is the timer itself, and the subtracted quantity is itself a noisy minimum — but the direction is right: for a nanosecond-scale bench the reported number is the body, not the loop.

### 2.4 Timer choice and frequency scaling

- `--timer os|tsc` (cli.rs:95-100). TSC is refused outright when the TSC is not invariant (`TscUnavailable::VariableFrequency`, `time/timestamp/tsc/x86.rs:41-43`) — the frequency-scaling stance is "don't use a clock that lies," not "correct for the lying."
- TSC frequency: measured by pairing TSC reads with `Instant` and taking the lowest-latency pair over up to 100 attempts (x86.rs:249-273), then the nominal frequency parsed from the CPU brand string is used if within 0.1% of measured (x86.rs:48-57).
- Timer precision is measured, not assumed: `measure_precision` (timer.rs:57-136) finds the smallest observable non-zero duration, retrying with artificial delay loops if immediate reads return zero — up to 100 observations of the same minimum before it believes the value.

### 2.5 Reporting: four point estimates, no uncertainty

`StatsSet` (`stats/mod.rs:44-65`) is `{fastest, slowest, median, mean}` over per-iteration times; `compute_stats` (mod.rs:1146+) sorts samples and takes min/max/median/mean. **There is no CI, no std dev, no MAD, no outlier handling, no uncertainty of any kind in the output.** Sorting the table by time is not offered (`--sort` is kind/name/location only, cli.rs:76-90). Allocation/counter columns (allocs/op, bytes/op, instructions... via `--items-count` etc.) are associated per sample, and `max_alloc` reports the allocation tallies of the fastest and slowest samples separately (stats/mod.rs:27-30).

### 2.6 A/B comparison: does not exist

Searched the whole tree: no pairs mode, no compare command, no `Option::Pairs`. `Bench::relative`-style in-run comparison, comparison against history, stored baselines — none. Docs do not claim otherwise (the README only shows the four-column output). The task brief's premise "how it does A/B (`Option::Pairs`)" does not match the source at this commit; if it ever existed it is not on main.

### 2.7 Allocation counting hook

`AllocProfiler<Alloc>` (`src/alloc.rs:125-170`) wraps a user-chosen global allocator; alloc/dealloc/realloc are tallied into **thread-local** storage (assembly-optimized TLS on macOS via the `gs`/`tpidrro_el0` registers) to avoid contention under `--threads` (doc, alloc.rs:92-124). Counting is on during timing (the tally cost is what 2.3 subtracts), and per-sample tallies are only recorded when non-empty (mod.rs:821-827).

## 3. nanobench (C++, 7252da9)

### 3.1 Epoch structure, warm-up, and iteration sizing

`IterationLogic::Impl` is a 4-state machine (`src/include/nanobench.h:3433-3657`): `warmup -> upscaling_runtime -> measuring` (plus `endless` for a debug mode).

- Warm-up exists only if configured: `warmup()` default is **0 iterations** (nanobench.h:514); the upscaling stage is the de-facto warm-up, and — unlike divan — its final reading is kept: once `isCloseEnoughForMeasurements` (`elapsed * 3 >= target * 2`, line 3654) the upscale result **is added as the first measurement** and measurement continues.
- Upscaling: multiply `numIters` by 10 while far below target (line 3490-3503); then `calcBestNumIters` = `target/elapsed * iters` clamped to `minEpochIterations`, and — the notable trick — **multiplied by `1.0 + 0.2 * uniform01()`**, deliberately randomizing epoch length by up to 20% so epochs don't lockstep with periodic machine disturbances (lines 3473-3488).

```cpp
// src/include/nanobench.h:3478-3488 (condensed)
auto doubleNewIters = doubleTargetRuntimePerEpoch / doubleElapsed * d(iters);
if (!(doubleNewIters >= doubleMinEpochIters)) {
    doubleNewIters = doubleMinEpochIters;   // NaN and 0-elapsed both land on the minimum
}
doubleNewIters *= 1.0 + 0.2 * mRng.uniform01();   // decorrelate from periodic disturbances
```
- Target epoch duration: `clockResolution() * clockResolutionMultiple` (nanobench.h:2813-2821), clamped into `[minEpochTime=1ms, maxEpochTime=100ms]`. Defaults: 11 epochs, multiple 1000 (nanobench.h:507-511). With a ~30ns-resolution steady clock the target is the 1 ms floor, so a default nanobench run is ~11-30 ms per benchmark.
- `clockResolution` is measured live: `calcClockResolution(20)` spins `Clock::now()` until the reading changes, 20 times, keeping the minimum (nanobench.h:3290-3302). The epoch is sized so clock quantization is ~0.1% of the measured value — the entire speed claim is "size the epoch to the clock, not to a wall-time budget".

### 3.2 err%: MdAPE, the honest uncertainty column

`Result::medianAbsolutePercentError` (nanobench.h:4908-4933): the median over epochs of `|e_i - median| / e_i` — MdAPE. It is printed in the default table as `err%` for every benchmark, is robust to outliers (median of relative errors), and the docs are explicit that it measures epoch scatter, **not** comparison uncertainty (nanobench.h:604-611: two identical workloads each reported err% 0.5 yet compared 38% apart on a CI runner). An `err% >= 5%` marks the row "Unstable with ~N iters, increase minEpochIterations to M" with a computed suggestion (lines 3629-3640) — a point-estimate tool admitting its own noise, which is more honesty than divan's four bare numbers, though still not a CI.

### 3.3 Loop-overhead cancellation: the 1x-vs-2x trick (perf counters only)

The brief's belief "alternates 3-then-1 iterations to cancel loop overhead" is close but not what the code does. `LinuxPerformanceCounters::calibrate` (nanobench.h:3896-3948):

- Timing-overhead: run the empty measurement 100 times, keep the **minimum** counter value → `mCalibratedOverhead`.
- Loop overhead: a `mix(x)` xorshift body, `numIters = 100000 + random & 3` (random low bits so the loop length is not a fixed multiple of anything measurable); measure `numIters` loop iterations doing the body once per iteration, then again doing it **twice** per iteration. Per-iteration loop cost = `2*m1 - m2` rounded (after subtracting the calibrated overhead; `loopOverheadPerIteration`, lines 3713-3719) — the algebra cancels everything the two runs share, leaving the loop's own decrement/branch. `correctOverhead` then subtracts `measuringOverhead + loopOverhead*numIters` from every counter reading (`updateResults`, line 3996+).

```cpp
// src/include/nanobench.h:3713-3719 (verbatim)
uint64_t loopOverheadPerIteration(uint64_t single, uint64_t doubled, uint64_t measuringOverhead, uint64_t numIters) noexcept {
    auto const m1 = saturatingSub(single, measuringOverhead);
    auto const m2 = saturatingSub(doubled, measuringOverhead);
    // the second run does the work twice, so twice the first run minus the second is what the loop
    // costs on its own
    return divRounded(saturatingSub(m1 * 2, m2), numIters);
}
```
- **Wall-clock `elapsed` gets no correction**: the epoch's `Clock::now()` window includes the loop. nanobench keeps honest by making epochs long relative to the clock (3.1) instead of subtracting a guess.

### 3.4 Environment honesty

`gatherStabilityInformation` (nanobench.h:3132-3185), printed once per process when warnings are enabled: per-CPU check of `scaling_min_freq != scaling_max_freq` ("CPU frequency scaling enabled: CPU 3 between 800 and 3500 MHz"), the governor must be `performance`, `intel_pstate/no_turbo` must be 1 ("Turbo is enabled, CPU frequency will fluctuate"), and a standing recommendation to run `pyperf system tune`. This is the anti-tango-getrusage: one cheap sysfs read per run instead of per-sample accounting.

### 3.5 Paired A/B comparison (`Bench::compare`, newer than the docs most people know)

`compareImpl` (nanobench.h:4758-4867) is a distribution-free paired design directly parallel to tourbillon's compare lanes:

- **One fixed iteration count for every alternative** (`compareIterations`, 4672-4719), with the reasoning written out: a drifting count would "be a second thing changing while the comparison is being made" and would amortize epoch overhead differently. Count = the min over per-op calibrations, raised until the fastest alternative still clears a measurable epoch, capped by what the slowest can afford within `maxEpochTime`. Calibration requires **two consecutive readings** crossing the target before a count is believed (4722-4756) — one preempted attempt once returned a count 7x too low.
  - **Round-robin with a fresh random permutation per block, rotated one slot per round** (4815-4833): over a block every alternative occupies every position exactly once, so mean positions are equal and drift linear in the block cancels; for two alternatives this yields exactly ABBA/BAAB. This is a stronger order-control than tourbillon's AB/BA alternation: it removes the *mean position* asymmetry, not just pairwise order.

```cpp
// src/include/nanobench.h:4821-4833 (condensed)
for (size_t round = 0; round < rounds; ++round) {
    auto const positionInBlock = round % numOps;
    if (0 == positionInBlock) {
        // A fresh random permutation per block, then rotated one step per round: every
        // alternative occupies every position exactly once over the block, so their mean
        // positions are equal and a drift that is linear over the block cancels.
        orderRng.shuffle(order);
    }
    for (size_t slot = 0; slot < numOps; ++slot) {
        auto const which = order[(slot + positionInBlock) % numOps];
        compareEpoch(ops[which], iters, into[which]);
    }
}
```
- **Statistic: median of paired log-ratios with a sign-test (order-statistic) interval** (4430-4475): exact binomial-tail interval on the ranks, no normality assumption; `pairedLogRatios` drops zero-measurement rounds. Bonferroni widening keeps the whole table at 95% across multiple alternatives (`bonferroniConfidence`, 4444-4446).
  - **Adaptive rounds via a discarded pilot — the anti-peeking argument tourbillon must read** (4825-4851 + the `targetIntervalWidth` docs, 1115-1145): rounds scale as `pilot * (observed_width / target_width)^2`, capped at `maxEpochs` (default 1000), whole blocks. The docs state the optional-stopping problem explicitly: "a rule that watched one growing sample and stopped as soon as it looked tight enough would stop preferentially on the samples that happen to look tight, and the interval would then cover less often than it claims." Their simulation: two-stage covers 96.0% at nominal 95%; sequential-on-one-sample covers **92.9%**. The pilot's measurements are discarded so the reported interval's coverage is unconditional.

```cpp
// src/include/nanobench.h:3740-3761, roundsForTargetWidth (condensed)
auto const factor = (observedWidth / targetWidth) * (observedWidth / targetWidth);
// rounds = pilotRounds * factor^2, clamped to [pilotRounds, maxRounds],
// then rounded up to whole blocks so every alternative is measured equally often
```
- A comment records measured autocorrelation: raw per-round times carry lag-1 autocorrelation ~+0.10, paired differences carry -0.01 to -0.08 — pairing removes serial correlation rather than warm-up (4783-4787), which is why warm-up is a no-op in compare mode.
- `isSignificant` = interval excludes 1.0; output states the ratio with its CI, plus `tiedRounds` when zero-difference rounds occurred.

### 3.6 Result verification (brief's claim, checked)

There is **no mechanism that verifies results across runs** to catch dead-code elimination. The closest real mechanisms: the "Unstable" flag from err% (3.2), the `iterations overflow. Maybe your code got optimized away?` bail-out (line 3495) when the upscale loop overflows the iteration counter, and `doNotOptimizeAway` sinks around the body. The per-epoch *iteration counts themselves* fluctuate (3.1), and the elapsed-vs-iters consistency is implicitly checked only by the upscale logic. Docs and code agree here; the brief's premise was wrong.

## 4. Adoptable into tourbillon

Goals: E = reduce measurement error, H = report honestly, S = keep the speed advantage. "Has" = verified in `tourbillon/src/engine/{probe,solo,stats,compare}.rs`.

1. **Two-stage (pilot + discard) stopping for comparisons** — H. nanobench's measured coverage argument (96.0% two-stage vs 92.9% sequential at nominal 95%) applies directly to tourbillon's sequential stopping (solo.rs:84-110, compare.rs pair_loop): stopping on the same accumulating sample the CI is computed from biases coverage low. Options: keep sequential stopping but batch-coarsen (check after a batch, never within one — tourbillon already checks per batch of 4), or adopt the pilot shape when a hard precision target matters. Cost: one extra pilot of `epochs` rounds on marginal comparisons only. Has: partial (batch granularity softens the bias; no pilot; worth a DESIGN note on what the 95% actually means under sequential stopping).
2. **Measured timer precision instead of `TIMER_TICK_NS = 1.0`** — E+S. divan (timer.rs:57-136) and nanobench (nanobench.h:3290) both measure the smallest observable duration; tourbillon hardcodes a 1 ns tick (solo.rs:30, compare.rs:556) for the Tukey IQR floor and trusts `MIN_TIMING_NS = 1 µs` (probe.rs:14) for probe clamping. On a coarse clock (VM, 100 Hz tick) the constants are fiction; on a fine clock they over-floor. A one-shot ~1 ms precision probe at startup would feed both the IQR floor and the `too_fast` note. Cost: ~1-10 ms once per run. Has: no.
3. **Loop-overhead calibration and subtraction** — E. divan's min-of-100 empty-loop measurement (timer.rs:176-207) subtracted from each sample (mod.rs:808-819) removes the harness's own decrement/branch from the number; tourbillon's fixed-iters samples carry that overhead in every sample. With iters >= ~1000 the bias is < 0.1%; it bites on `iters = 1..10` slow benches and nanosecond-scale bodies where tourbillon already labels `too_fast`. nanobench's stricter view (no subtraction for wall time; size epochs against the clock instead) argues for implementing this only as a reported diagnostic at first. Cost: ~5 ms once per run + zero per sample. Has: no.
4. **Environment stability check, once per run** — H. nanobench's sysfs governor/turbo/scaling check (nanobench.h:3132-3185) + `pyperf system tune` recommendation. Cheap, catches the top cause of flaky CI numbers, fits tourbillon's note column and run document (a `environment_warnings` array). Cost: ~1 ms, once. Has: no (tango's getrusage idea from tango.md item 5 is the same slot; the sysfs check is more actionable).
5. **Randomized epoch-length jitter (up to +20%)** — E. nanobench's `1.0 + 0.2*uniform01()` on iteration counts (nanobench.h:3486) prevents lockstep with periodic disturbance (interrupt tick, SMI, other-process cadence). Tourbillon's samples all share one fixed `iters` by design for comparability; adding jitter breaks comparability of per-sample times within a run — not adoptable as-is. The right translation for tourbillon is jittering the *batch-to-batch* pacing (a tiny sleep or spin between batches, random 0-20% of one sample) which preserves fixed iters while decorrelating pairs from periodic noise. Cost: < 20% of one sample per batch, amortized. Has: no; needs a DESIGN decision since it touches the pairing loop.
6. **Alternating-order pairing is already equal-position: consider block permutation for multi-arm extensions** — E. tourbillon's AB/BA per-pair alternation (compare.rs:517-518) matches nanobench's two-alternative ABBA/BAAB outcome. nanobench's random-permutation-per-block (nanobench.h:4815-4833) only pulls ahead with 3+ arms. Adoptable later if pairs ever have >2 arms; today it is a documented equivalence, not a change. Has: yes (for 2 arms).
7. **MdAPE-style scatter column next to the point estimate** — H. nanobench's err% (nanobench.h:4908) is one line of code over stored samples and tells the user when a bench is unstable (with a suggested min-iterations number, lines 3629-3640). Tourbillon reports CI + MAD already, and its CI is the stronger object; the unmet piece is the "unstable" verdict at a glance and the *actionable* suggestion. Cheap recompute over persisted raw samples; could be an analysis-only knob (no config_hash change). Cost: ~0 (post-hoc). Has: partial (MAD is persisted; no threshold, no suggestion, no note).
8. **Outlier census alongside trimming** — H. criterion classifies and reports outliers (report.rs:458-489) but never trims them; tourbillon trims (Tukey, solo.rs:122) and records the count. What criterion has that tourbillon lacks: nothing statistical — but its census-by-severity is a better honesty display than a bare `trimmed` count. Fold into the JSON estimate (already there via `trimmed`). Cost: 0. Has: yes.
9. **Slope-through-origin estimator for varying-iters runs** — not adoptable. Criterion's slope (regression.rs:20-29) exploits its varying iteration ramp; tourbillon deliberately fixes iters per run (DESIGN 4.1, tango's comparability argument), so there is no regression to run. Recorded so the question does not resurface: fixed-iters + per-iteration normalization is the tourbillon answer, and the loop overhead it would otherwise hide is handled by item 3.
10. **Clock-resolution-driven epoch sizing** — S. nanobench derives its whole speed profile from "epoch = clock_resolution x 1000, clamped" (nanobench.h:2813). Tourbillon's `--slice` default (5 ms) is a wall-time guess by comparison; tying the default slice to the measured clock (item 2) would let honest sub-µs benches shrink the slice automatically. Cost: negative (faster on fine clocks, safer on coarse ones). Has: no (fixed default only).
11. **Two-confirmation-readings on the probe** — E. nanobench's compareCalibrate requires two consecutive target crossings (nanobench.h:4722-4756) because a single preempted reading once shrank counts 7x; tourbillon's probe (probe.rs) takes one reading per round with a 1 µs floor. The probe feeds `iters` for the whole run, so the same one-bad-reading failure exists (iters too small = wasted wall time, not wrong numbers, because samples are honest at any iters — the failure mode is speed, not accuracy). A second confirming reading costs < 1 ms on probes that land near convergence. Has: partial (the probe's 5-round doubling and early-stop mitigate; no explicit re-read).

### Where docs and code disagree (per framework)

- criterion: no disagreement found in 0.8.2's own code; the "warm-up time" option silently buys `(T, 2T]` (1.1), which the docs do not state.
- divan: the README's implicit "just works fast" story omits that tuning rounds are discarded work and that allocation counting's tally cost is measured and subtracted from your timings (2.1, 2.3). No A/B feature exists (2.6) — any third-party claim that divan compares implementations is false at this commit.
- nanobench: the book section describing `compare()`'s two-stage stopping matches the code exactly, including the coverage simulation; the only common misconception (that err% bounds comparisons) is preemptively corrected in the code's own docs (nanobench.h:604-611).
