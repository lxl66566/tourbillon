//! Sequential sampling for a single benchmark (DESIGN section 4).
//!
//! The timing loop lives in the harness: the erased bench body `f` is
//! invoked `iters` times per sample and everything the body does is
//! measured. Bench bodies must not be optimized away; the macro layer
//! wraps inputs and outputs in `black_box` at the boundary (DESIGN section
//! 10). No `black_box` is needed here, the `dyn FnMut` closure boundary
//! already defeats inlining for typical bodies.

use std::time::{Duration, Instant};

use super::{rusage, stats};
use crate::types::{
    BenchFn, BenchMeta, BenchOutcome, Estimate, MeasureConfig, Note, SampleSet, Timer,
};

/// Samples collected between stopping checks. Four is the smallest batch
/// for which the t-distribution is meaningful.
pub(super) const BATCH_LEN: usize = 4;

/// Hard cap on sample count (DESIGN section 4.2).
const MAX_SAMPLES: usize = 100_000;

/// Tukey trimming on the per-iteration samples engages only above this
/// many samples: fences on a handful of values are unstable, so short
/// runs keep every sample. The gate is strictly greater-than, mirroring
/// the pair path's trim minimum, so a stop at exactly this many samples
/// uses the raw samples.
const TRIM_MIN_SAMPLES: usize = 16;

/// Iteration-count ceiling for the clone-cost probe (DESIGN section 4.4):
/// a clone below timer resolution drives the doubling search to its own
/// saturation point, and one capped batch still resolves per-clone
/// nanoseconds from a sample of at most `slice_ns` scale.
const CLONE_COST_ITERS_CAP: u64 = 10_000_000;

/// Measure one benchmark solo: probe, then batched sampling under the
/// sequential stopping rules (DESIGN sections 4.1-4.2).
///
/// `meta` is reserved for per-bench diagnostics; it does not affect the
/// measurement.
pub(super) fn sample(_meta: &BenchMeta, f: BenchFn<'_>, cfg: &MeasureConfig) -> BenchOutcome {
    // cfg is validated at the engine's public boundary (engine::measure).
    let measure = |iters: u64| super::time_n(cfg.timer, iters, f);
    run(measure, cfg)
}
/// Per-call cost of one shared-input clone (DESIGN section 4.4): the
/// same probe machinery as a solo run sizes a batch of clones against
/// `slice_ns`, then one batch of `BATCH_LEN` samples feeds the per-clone
/// median. One call of `f` must perform exactly one clone (and drop) of
/// the shared input.
pub(super) fn clone_cost(f: BenchFn<'_>, cfg: &MeasureConfig) -> f64 {
    let measure = |iters: u64| super::time_n(cfg.timer, iters, f);
    clone_cost_run(measure, cfg)
}

/// Clone-cost loop over an injected `measure(iters) -> ns` seam; tests
/// pass synthetic clocks.
fn clone_cost_run(mut measure: impl FnMut(u64) -> u64, cfg: &MeasureConfig) -> f64 {
    let iters = super::run_probe(&mut measure, cfg).min(CLONE_COST_ITERS_CAP);
    let mut per_clone: Vec<f64> = (0..BATCH_LEN)
        .map(|_| measure(iters) as f64 / iters as f64)
        .collect();
    per_clone.sort_by(f64::total_cmp);
    stats::median(&per_clone)
}

/// Sampling loop over an injected `measure(iters) -> ns` seam. Production
/// code passes the timing closure above; tests pass synthetic clocks.
///
/// Stopping rules: degenerate (all samples within one measured tick)
/// first, then precision, then the hard cap. The trimmed estimate behind
/// the precision rule is recomputed on a doubling sample-count schedule
/// (4, 8, 16, ...): per-batch recomputation makes the total analysis
/// cost quadratic in the sample count, while the schedule keeps it
/// linear. Between checks only the cheap flag and budget tests run.
/// `cfg.min_samples` floors the precision stop: the loop keeps sampling
/// until the floor is covered, at the cost of wall time on every
/// well-behaved body.
pub(super) fn run(mut measure: impl FnMut(u64) -> u64, cfg: &MeasureConfig) -> BenchOutcome {
    // Wall window of a CPU-clock run: the sample values carry CPU time,
    // so the accumulated budget below caps CPU work and never sees the
    // wall time a wait-dominated body spends. The window spans the whole
    // run — probe included, its rounds size by CPU cost and can stretch
    // far in wall time — and the cap stops the loop once it ends, so
    // `--max-time` stays a wall bound under both clocks. Wall-clock runs
    // keep the historical accounting: their sample values already are
    // wall time, and probe rounds stay warm-up outside the budget.
    let wall_started = Instant::now();
    let wall_deadline =
        (cfg.timer == Timer::Cpu).then(|| wall_started + Duration::from_nanos(cfg.max_time_ns));
    let iters = super::run_probe(&mut measure, cfg);
    // One measured timer tick in per-iteration units: a sample is the
    // batch total of `iters` executions, so the tick floors the
    // per-iteration IQR only after scaling down by the batch size.
    let iqr_floor_ns = cfg.timer_resolution_ns as f64 / iters.max(1) as f64;
    let mut ns: Vec<u64> = Vec::new();
    let mut sampled_ns = 0u64;
    // Wall time spent inside the stopping checks; budgeted like sample
    // time so the cap sees the analysis cost.
    let mut analysis_ns = 0u64;
    // True while every sample so far sits within one measured tick.
    let mut within_tick = true;
    // Sample count at the next precision check (doubling schedule).
    let mut next_check = BATCH_LEN;
    // Kernel-time window: the sampling loop only; probe rounds are
    // warm-up.
    let usage_before = rusage::Snapshot::take();
    let window_started = Instant::now();
    let note = loop {
        for _ in 0..BATCH_LEN {
            let t = measure(iters);
            ns.push(t);
            sampled_ns = sampled_ns.saturating_add(t);
            within_tick &= t <= cfg.timer_resolution_ns;
        }
        // Degenerate before precision: quantized samples carry no
        // resolvable estimate, and their zero-variance CI would pass
        // the precision rule as false confidence.
        if within_tick {
            break Note::TooFast;
        }
        if ns.len() >= next_check {
            next_check *= 2;
            let analysis_start = Instant::now();
            let (est, kept) = estimate(&ns, iters, cfg.confidence, iqr_floor_ns);
            analysis_ns = analysis_ns.saturating_add(analysis_start.elapsed().as_nanos() as u64);
            let half = (est.ci.1 - est.ci.0) / 2.0;
            // A zero half-width means zero sample variance: the clock
            // cannot resolve the body's noise, so a tight relative CI
            // would claim certainty the measurement cannot support.
            // The loop keeps sampling until the cap reports it.
            // `min_samples` is the caller's rigor floor: a whole draw
            // landing in one mode of a multimodal body meets the
            // precision target on that mode alone, so the stop waits
            // until the floor is covered. The degenerate rule and the
            // cap are not floored — a sub-resolution body or an
            // exhausted budget stops regardless.
            if kept >= 2
                && est.mean != 0.0
                && half > 0.0
                && half < cfg.precision * est.mean.abs()
                && ns.len() >= cfg.min_samples
            {
                break Note::None;
            }
        }
        if sampled_ns.saturating_add(analysis_ns) > cfg.max_time_ns
            || wall_deadline.is_some_and(|deadline| Instant::now() > deadline)
            || ns.len() > MAX_SAMPLES
        {
            break Note::Imprecise;
        }
    };
    // Final estimate over every collected sample, computed once.
    let (estimate, _) = estimate(&ns, iters, cfg.confidence, iqr_floor_ns);
    // In-run drift signal: halves of the raw chronological samples.
    let halves = super::halves_ratio(&ns);
    BenchOutcome {
        estimate,
        samples: SampleSet { iters, ns },
        note,
        halves_ratio: halves,
        // Attached by the dispatch layer for cloning shared-input
        // entries; the engine measures the body only.
        clone_share: None,
        // The kernel share is a fraction of wall time: the sampled
        // values on wall-clock runs, or the sampling window's wall
        // duration on CPU-clock runs, whose sample values carry CPU
        // time.
        kernel_share: rusage::kernel_share(
            usage_before,
            rusage::Snapshot::take(),
            match cfg.timer {
                Timer::Wall => sampled_ns,
                Timer::Cpu => window_started.elapsed().as_nanos() as u64,
            },
        ),
        cached: false,
    }
}

/// Trimmed point estimate and t-interval over per-iteration times, plus
/// the raw and Tukey-fenced sample extremes. Returns the estimate and
/// the kept (post-trim) sample count; raw untrimmed samples stay with
/// the caller. `iqr_floor_ns` is the measured timer tick scaled to
/// per-iteration units (tick / iters), so sub-resolution noise on
/// constant samples cannot collapse the Tukey fences. The trim engages
/// only above `TRIM_MIN_SAMPLES` samples; below that every sample stays
/// in the kept set, while the fenced extremes still follow the fences
/// at every size.
pub(super) fn estimate(
    ns: &[u64],
    iters: u64,
    confidence: f64,
    iqr_floor_ns: f64,
) -> (Estimate, usize) {
    let mut per_iter: Vec<f64> = ns.iter().map(|&t| t as f64 / iters as f64).collect();
    per_iter.sort_by(f64::total_cmp);
    let (lo, hi) = if per_iter.len() > TRIM_MIN_SAMPLES {
        stats::tukey_trim(&per_iter, iqr_floor_ns)
    } else {
        (0, per_iter.len())
    };
    let kept = &per_iter[lo..hi];
    // Raw and fenced extremes (ld15iqr/hd15iqr): computed from the
    // already-sorted full set, so trimming and extremes share the fences.
    let (fenced_lo, fenced_hi) = stats::fenced_extremes(&per_iter, iqr_floor_ns);
    let mut acc = stats::Welford::new();
    acc.extend(kept);
    let mean = acc.mean();
    let ci = match stats::t_interval(mean, acc.variance(), acc.count(), confidence) {
        Ok(interval) => interval,
        // Fewer than two kept samples: the t-interval is undefined, report
        // the point estimate. The caller keeps sampling or exits at the
        // cap with Note::Imprecise.
        Err(_) => (mean, mean),
    };
    (
        Estimate {
            mean,
            median: stats::median(kept),
            mad: stats::mad(kept),
            min: per_iter.first().copied().unwrap_or_default(),
            max: per_iter.last().copied().unwrap_or_default(),
            fenced_lo,
            fenced_hi,
            ci,
            confidence,
            trimmed: ns.len() - kept.len(),
        },
        kept.len(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Timer;

    fn cfg(slice_ns: u64, precision: f64, max_time_ns: u64) -> MeasureConfig {
        MeasureConfig {
            slice_ns,
            precision,
            confidence: 0.95,
            max_time_ns,
            noise_threshold: 0.01,
            min_samples: 0,
            timer: Timer::Wall,
            timer_resolution_ns: 0,
        }
    }

    fn assert_close(actual: f64, expected: f64, rel: f64) {
        assert!(
            (actual - expected).abs() <= rel * expected.abs(),
            "actual {actual}, expected {expected}"
        );
    }

    #[test]
    fn tight_clock_stops_after_one_batch() {
        // 1 ns jitter around 1000 ns/iter; a 1 µs slice makes the probe
        // pick iters = 1, so samples are per-iteration times directly.
        let jitter = [0.0f64, 1.0, 3.0, 2.0, 0.0, 1.0, 3.0, 2.0];
        let mut call = 0;
        let outcome = run(
            |iters| {
                let j = jitter[call % jitter.len()];
                call += 1;
                (iters as f64 * 1000.0 + j) as u64
            },
            &cfg(1_000, 0.02, u64::MAX),
        );
        assert_eq!(outcome.note, Note::None);
        assert_eq!(outcome.samples.iters, 1);
        assert_eq!(outcome.samples.ns.len(), 4);
        let est = outcome.estimate;
        assert_eq!(est.trimmed, 0);
        assert_close(est.mean, 1001.5, 1e-12);
        assert_close(est.median, 1001.5, 1e-12);
        assert_close(est.mad, 1.4826, 1e-12);
        let half = (est.ci.1 - est.ci.0) / 2.0;
        assert!(half < 0.02 * est.mean);
        assert!(est.ci.0 < 1001.5 && est.ci.1 > 1001.5);
    }

    #[test]
    fn min_samples_floor_holds_the_precision_stop() {
        // The tight-clock body meets the precision target after one
        // batch; a floor of 9 holds the stop until the doubling check
        // at 16 covers it, so a draw landing in one mode of a multimodal
        // body cannot end the run on that mode's CI alone.
        let jitter = [0.0f64, 1.0, 3.0, 2.0, 0.0, 1.0, 3.0, 2.0];
        let mut call = 0;
        let floored = MeasureConfig {
            min_samples: 9,
            ..cfg(1_000, 0.02, u64::MAX)
        };
        let outcome = run(
            |iters| {
                let j = jitter[call % jitter.len()];
                call += 1;
                (iters as f64 * 1000.0 + j) as u64
            },
            &floored,
        );
        assert_eq!(outcome.note, Note::None);
        assert_eq!(outcome.samples.ns.len(), 16, "the stop waits for the floor");
        // The degenerate rule and the cap are not floored: a constant
        // body with a floor still reports at the sample cap.
        let capped = MeasureConfig {
            min_samples: 9,
            ..cfg(1_500, 0.02, u64::MAX)
        };
        let outcome = run(|iters| iters * 1500, &capped);
        assert_eq!(outcome.note, Note::Imprecise);
    }

    #[test]
    fn wall_time_cap_reports_imprecise() {
        // Alternating 1000/2000 ns samples never meet 2% precision; the
        // elapsed cap fires after the first batch and the raw samples are
        // persisted untrimmed.
        let mut call = 0;
        let outcome = run(
            |iters| {
                call += 1;
                iters * 1000 + u64::from(call % 2 == 1) * 1000
            },
            &cfg(2_000, 0.02, 5_000),
        );
        assert_eq!(outcome.note, Note::Imprecise);
        assert_eq!(outcome.samples.iters, 1);
        assert_eq!(outcome.samples.ns, [1000, 2000, 1000, 2000]);
        assert_eq!(outcome.estimate.trimmed, 0);
        assert_close(outcome.estimate.mean, 1500.0, 1e-12);
        // Both halves alternate the same way, so the drift signal is a
        // measured steady state, not noise.
        assert_eq!(outcome.halves_ratio, Some(1.0));
    }

    #[test]
    fn zero_clock_reports_too_fast() {
        let outcome = run(|_| 0, &cfg(1_000, 0.02, u64::MAX));
        assert_eq!(outcome.note, Note::TooFast);
        assert_eq!(outcome.samples.ns, [0, 0, 0, 0]);
        assert_eq!(outcome.estimate.mean, 0.0);
        assert_eq!(outcome.estimate.ci, (0.0, 0.0));
        assert_eq!(
            outcome.halves_ratio, None,
            "degenerate samples carry no ratio"
        );
    }

    #[test]
    fn sub_resolution_samples_report_too_fast_on_a_coarse_clock() {
        // A 500 ns-tick clock: samples quantize to 0 or one tick, so a
        // body at 450 ns/iter reports within-resolution samples. The
        // exact-zero test of a fine clock misses this; the measured
        // resolution makes `too_fast` honest on coarse clocks.
        let mut coarse = cfg(1_000, 0.02, u64::MAX);
        coarse.timer_resolution_ns = 500;
        let outcome = run(|iters| iters / 2 * 500, &coarse);
        assert_eq!(outcome.note, Note::TooFast);
        assert_eq!(outcome.samples.ns, [0, 0, 0, 0]);
    }

    #[test]
    fn constant_clock_runs_to_the_sample_cap() {
        // Zero variance never meets the precision rule: a zero-width CI
        // would claim certainty the clock cannot support, so the loop
        // samples to the cap and reports imprecise with the degenerate
        // interval left visible in the estimate fields.
        let outcome = run(|iters| iters * 1500, &cfg(1_500, 0.02, u64::MAX));
        assert_eq!(outcome.note, Note::Imprecise);
        assert_eq!(outcome.samples.ns.len(), MAX_SAMPLES + BATCH_LEN);
        assert_eq!(outcome.estimate.ci, (1500.0, 1500.0));
        assert_close(outcome.estimate.mean, 1500.0, 1e-15);
        assert_eq!(outcome.estimate.mad, 0.0);
        assert_eq!(outcome.estimate.trimmed, 0);
        assert_eq!(
            (outcome.estimate.min, outcome.estimate.max),
            (1500.0, 1500.0)
        );
        assert_eq!(
            outcome.halves_ratio,
            Some(1.0),
            "steady run carries no drift"
        );
        assert_eq!(
            (outcome.estimate.fenced_lo, outcome.estimate.fenced_hi),
            (1500.0, 1500.0)
        );
    }

    #[test]
    fn cap_counts_the_stopping_checks_own_time() {
        // 1 ns samples under a 10 ns budget: the sampled time alone stays
        // under the cap for two more batches, but the first check's own
        // analysis time already exceeds the budget, so the loop stops
        // after one batch instead of treating the analysis as free.
        let outcome = run(|_| 1, &cfg(1_000, 0.02, 10));
        assert_eq!(outcome.note, Note::Imprecise);
        assert_eq!(outcome.samples.ns.len(), 4);
    }

    #[test]
    fn trimmed_estimate_recomputes_on_a_doubling_schedule() {
        // Jitter of +-104 ns keeps the CI half-width above the 2% target
        // until 104 samples, and under it from 108: with per-batch
        // re-analysis the run would stop at 108, the doubling schedule
        // holds the next power of two.
        let mut call = 0;
        let outcome = run(
            |iters| {
                call += 1;
                let sign = if call % 2 == 1 { 1 } else { -1 };
                (iters as f64 * 1000.0 + f64::from(sign) * 104.0) as u64
            },
            &cfg(1_000, 0.02, u64::MAX),
        );
        assert_eq!(outcome.note, Note::None);
        assert_eq!(outcome.samples.ns.len(), 128);
        assert_close(outcome.estimate.mean, 1000.0, 1e-12);
        assert_eq!(outcome.estimate.trimmed, 0);
    }

    #[test]
    fn quantized_samples_report_too_fast_before_precision() {
        // A 500 ns-tick clock and a body at 350 ns/iter: every sample
        // reads one quantization value below one tick. Zero variance
        // degenerates the CI to a point, so the degenerate rule must
        // fire before the precision rule; a zero-width CI reported as a
        // clean stop would be false confidence.
        let mut coarse = cfg(400, 0.02, u64::MAX);
        coarse.timer_resolution_ns = 500;
        let outcome = run(|iters| iters * 350, &coarse);
        assert_eq!(outcome.note, Note::TooFast);
        assert_eq!(outcome.samples.ns, [350; 4]);
        assert_close(outcome.estimate.mean, 350.0, 1e-15);
    }

    #[test]
    fn iqr_floor_scales_down_by_the_iteration_count() {
        // 5000 executions per sample on a 20 ns-tick clock: one sample
        // tick is 0.004 ns/iter. Seventeen constant 15000 ns samples
        // plus one 4x outlier (a set above the trim guard so the fences
        // run): the scaled floor keeps the fences tight and the outlier
        // is trimmed.
        let ns: Vec<u64> = [15_000; 17]
            .iter()
            .copied()
            .chain(std::iter::once(60_000))
            .collect();
        let (est, kept) = estimate(&ns, 5_000, 0.95, 20.0 / 5_000.0);
        assert_eq!(kept, 17);
        assert_eq!(est.trimmed, 1);
        assert_close(est.mean, 3.0, 1e-12);
        assert_eq!(est.fenced_hi, 3.0);
        // The unscaled per-sample tick widens the fences to +-30 ns/iter
        // and keeps the outlier.
        let (est, kept) = estimate(&ns, 5_000, 0.95, 20.0);
        assert_eq!(kept, 18);
        assert_eq!(est.trimmed, 0);
        assert_eq!(est.fenced_hi, 12.0);
    }

    #[test]
    fn trim_waits_for_the_sample_count() {
        // Fences on a handful of values are unstable, so the trim
        // engages only above 16 samples: at exactly 16 the outlier
        // stays in the kept set (and the estimate), at 17 the fences
        // remove it. The fenced extremes follow the fences at every
        // size.
        let below: Vec<u64> = [1_000; 15]
            .iter()
            .copied()
            .chain(std::iter::once(5_000))
            .collect();
        let (est, kept) = estimate(&below, 1, 0.95, 0.0);
        assert_eq!(kept, 16);
        assert_eq!(est.trimmed, 0);
        assert_eq!(est.mean, 1_250.0);
        assert_eq!(est.fenced_hi, 1_000.0);
        let above: Vec<u64> = [1_000; 16]
            .iter()
            .copied()
            .chain(std::iter::once(5_000))
            .collect();
        let (est, kept) = estimate(&above, 1, 0.95, 0.0);
        assert_eq!(kept, 16);
        assert_eq!(est.trimmed, 1);
        assert_close(est.mean, 1_000.0, 1e-12);
        assert_eq!(est.fenced_hi, 1_000.0);
    }

    #[test]
    fn coarse_tick_floors_do_not_disable_trimming() {
        // 3 ns/iter body on a 20 ns-tick clock: the probe settles above
        // one iteration per sample, so per-iteration values sit far
        // below one tick. Every fifth sample is a 4x outlier; the floor
        // scaled by the iteration count keeps the fences at
        // sub-resolution width, so the outliers are trimmed instead of
        // stretching the CI to the cap.
        let noise = [0u64, 100, 200, 300, 4000];
        let mut call = 0;
        let mut coarse = cfg(5_000, 0.02, u64::MAX);
        coarse.timer_resolution_ns = 20;
        let outcome = run(
            |iters| {
                // The probe consumes six calls (priming plus five
                // rounds); keep them clean so it sizes from the body.
                let j = if call < 6 { 0 } else { noise[(call - 6) % noise.len()] };
                call += 1;
                iters * 3 + j
            },
            &coarse,
        );
        assert!(
            outcome.samples.iters > 1,
            "probe collapsed: {}",
            outcome.samples.iters
        );
        let ns = &outcome.samples.ns;
        let outliers = ns.iter().filter(|&&t| t > 8_000).count();
        assert!(outliers >= 1, "expected 4x outliers, got {outliers}");
        assert_eq!(outcome.estimate.trimmed, outliers);
        assert!(
            outcome.estimate.fenced_hi < 4.0,
            "fenced_hi {}",
            outcome.estimate.fenced_hi
        );
        assert!(
            outcome.estimate.mean < 3.2,
            "mean {}",
            outcome.estimate.mean
        );
    }

    #[test]
    fn first_call_lazy_init_sizes_batches_from_steady_state() {
        // First call 50 ms (one-time init), steady 1 µs/iter, 1 ms slice:
        // the probe's priming round absorbs the init, so the run samples
        // steady-state batches (iters = 1000) instead of collapsing to
        // one iteration per sample.
        let mut first = true;
        let outcome = run(
            |iters| {
                if first {
                    first = false;
                    50_000_000
                } else {
                    iters * 1_000
                }
            },
            &cfg(1_000_000, 0.02, u64::MAX),
        );
        assert_eq!(outcome.samples.iters, 1_000);
        // Constant samples carry zero variance, so the run continues to
        // the sample cap instead of stopping on a zero-width CI.
        assert_eq!(outcome.note, Note::Imprecise);
        assert_close(outcome.estimate.mean, 1000.0, 1e-12);
    }

    #[test]
    #[cfg(unix)]
    fn cpu_timer_wall_window_caps_the_run() {
        // The flagship CPU-clock body: sleeps dominate the wall time
        // while the CPU view reads near zero, so the sample values
        // never reach a max-time budgeted against CPU ns. The parallel
        // wall window — spanning the probe too, whose rounds size by
        // CPU cost and stretch in wall time — ends the run at the cap
        // instead of letting it run for wall-unbounded time.
        let cpu_cfg = |max_time_ns: u64| MeasureConfig {
            timer: Timer::Cpu,
            // A precision target no CPU sample can meet, so only the
            // budget can end the run.
            ..cfg(1_000_000, 1e-9, max_time_ns)
        };
        let started = Instant::now();
        let mut body = || std::thread::sleep(Duration::from_millis(50));
        let outcome = run(
            |iters| super::super::time_n(Timer::Cpu, iters, &mut body),
            &cpu_cfg(500_000_000),
        );
        assert_eq!(outcome.note, Note::Imprecise);
        // The run ended within a small margin of the 500 ms wall cap:
        // a sleep-dominated body without the window would sample for
        // wall-unbounded time (every sample of 50 ms of wall time
        // carries microseconds of CPU).
        assert!(
            outcome.samples.ns.len() >= 4,
            "at least one batch: {}",
            outcome.samples.ns.len()
        );
        assert!(
            started.elapsed() < Duration::from_millis(3_000),
            "bounded: {:?}",
            started.elapsed()
        );
        // On the wall clock the same body is bounded by its own sample
        // values and the cap is ordinary.
        let wall_cfg = MeasureConfig {
            timer: Timer::Wall,
            ..cfg(1_000_000, 1e-9, 5_000_000)
        };
        let outcome = run(
            |iters| super::super::time_n(Timer::Wall, iters, &mut body),
            &wall_cfg,
        );
        assert_eq!(outcome.note, Note::Imprecise);
        assert_eq!(outcome.samples.ns.len(), 4);
    }

    #[test]
    fn probe_scales_iters_and_normalizes_per_iteration() {
        // 2 ns/iter with a 10 µs slice: the probe picks iters = 5, every
        // sample is 10000 ns, and the estimate normalizes back to 2000.
        // The constant samples run to the cap (zero variance), but the
        // normalization stands.
        let outcome = run(|iters| iters * 2000, &cfg(10_000, 0.02, u64::MAX));
        assert_eq!(outcome.samples.iters, 5);
        assert_eq!(outcome.note, Note::Imprecise);
        assert_close(outcome.estimate.mean, 2000.0, 1e-12);
        assert_eq!(outcome.estimate.ci, (2000.0, 2000.0));
    }

    #[test]
    fn measure_rejects_invalid_configs() {
        // A confidence outside (0, 1) degenerates every interval to a
        // point difference the CI rules read as a verdict, and a
        // non-positive precision never stops: a programmatic caller
        // gets an error at the boundary instead of a silently
        // degenerate estimate in release.
        let meta = BenchMeta {
            id: "x".to_owned(),
            group: Vec::new(),
            tags: Vec::new(),
            index: 0,
            throughput: None,
        };
        let assert_config_error = |cfg: &MeasureConfig| {
            let mut body = || {};
            let err = super::super::measure(&meta, &mut body, cfg)
                .expect_err("an invalid config must fail");
            assert!(matches!(err, crate::error::Error::Config(_)), "{err}");
        };
        let mut bad = cfg(1_000, 0.02, u64::MAX);
        bad.confidence = 1.5;
        assert_config_error(&bad);
        let mut bad = cfg(1_000, 0.02, u64::MAX);
        bad.precision = 0.0;
        assert_config_error(&bad);
        let mut bad = cfg(1_000, 0.02, u64::MAX);
        bad.slice_ns = 0;
        assert_config_error(&bad);
        // A valid config measures normally (the note depends on the
        // machine's clock; only success is asserted here).
        let mut body = || {};
        let _ = super::super::measure(&meta, &mut body, &cfg(1_000, 0.02, u64::MAX))
            .expect("a valid config measures");
    }

    #[test]
    fn clone_cost_uses_probe_and_median() {
        // 100 ns per clone, 1 ms slice: the probe converges on iters =
        // 10_000, one batch of four samples feeds the per-clone median.
        let cost = clone_cost_run(|iters| iters * 100, &cfg(1_000_000, 0.02, u64::MAX));
        assert_close(cost, 100.0, 1e-12);
    }

    #[test]
    fn clone_cost_caps_sub_resolution_clones() {
        // A zero-reporting clock drives the doubling probe to its
        // saturation point; the cap keeps the batch bounded and the
        // per-clone estimate resolves from the capped iteration count.
        let cost = clone_cost_run(|_| 0, &cfg(1_000_000, 0.02, u64::MAX));
        assert_eq!(cost, 0.0);
        let cost = clone_cost_run(|_| 1, &cfg(1_000_000, 0.02, u64::MAX));
        assert!(cost > 0.0 && cost < 1.0, "capped estimate: {cost}");
    }

    #[test]
    fn outliers_are_trimmed_from_estimate() {
        // Every fifth sample is a 5 µs outlier; Tukey fences must trim
        // exactly those and the trimmed mean must stay on the inliers.
        let noise = [0u64, 100, 200, 300, 4000];
        let mut call = 0;
        let outcome = run(
            |iters| {
                let j = noise[call % noise.len()];
                call += 1;
                iters * 1000 + j
            },
            &cfg(1_000, 0.02, u64::MAX),
        );
        assert_eq!(outcome.note, Note::None);
        assert_eq!(outcome.samples.iters, 1);
        let ns = &outcome.samples.ns;
        assert_eq!(ns.len() % BATCH_LEN, 0);
        let outliers = ns.iter().filter(|&&t| t >= 3000).count();
        assert!(outliers >= 2, "expected outliers, got {outliers}");
        assert_eq!(outcome.estimate.trimmed, outliers);
        // The trimmed mean is the mean of the inlier samples exactly.
        let inliers: Vec<f64> = ns
            .iter()
            .filter(|&&t| t < 3000)
            .map(|&t| t as f64)
            .collect();
        let expected = inliers.iter().sum::<f64>() / inliers.len() as f64;
        assert_close(outcome.estimate.mean, expected, 1e-12);
        let half = (outcome.estimate.ci.1 - outcome.estimate.ci.0) / 2.0;
        assert!(half < 0.02 * outcome.estimate.mean);
        assert!(outcome.estimate.median < 1300.0);
        // Extremes: raw min/max span the outliers, fenced extremes stay on
        // the inlier ends (ld15iqr/hd15iqr).
        assert_eq!(outcome.estimate.min, 1000.0);
        assert_eq!(outcome.estimate.max, 5000.0);
        assert_eq!(outcome.estimate.fenced_lo, 1000.0);
        assert_eq!(outcome.estimate.fenced_hi, 1300.0);
    }
}
