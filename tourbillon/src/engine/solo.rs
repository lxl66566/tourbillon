//! Sequential sampling for a single benchmark (DESIGN section 4).
//!
//! The timing loop lives in the harness: the erased bench body `f` is
//! invoked `iters` times per sample and everything the body does is
//! measured. Bench bodies must not be optimized away; the macro layer
//! wraps inputs and outputs in `black_box` at the boundary (DESIGN section
//! 10). No `black_box` is needed here, the `dyn FnMut` closure boundary
//! already defeats inlining for typical bodies.

use std::time::Instant;

use super::{clock, probe, rusage, stats};
use crate::types::{BenchFn, BenchMeta, BenchOutcome, Estimate, MeasureConfig, Note, SampleSet};

/// Samples collected between stopping checks. Four is the smallest batch
/// for which the t-distribution is meaningful.
const BATCH_LEN: usize = 4;

/// Hard cap on sample count (DESIGN section 4.2).
const MAX_SAMPLES: usize = 100_000;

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
    // cfg.precision and cfg.confidence are validated by the CLI.
    debug_assert!(cfg.precision.is_finite() && cfg.precision > 0.0);
    debug_assert!((0.0..1.0).contains(&cfg.confidence));
    let measure = |iters: u64| {
        let start = Instant::now();
        for _ in 0..iters {
            f();
        }
        start.elapsed().as_nanos() as u64
    };
    run(measure, cfg)
}
/// Per-call cost of one shared-input clone (DESIGN section 4.4): the
/// same probe machinery as a solo run sizes a batch of clones against
/// `slice_ns`, then one batch of `BATCH_LEN` samples feeds the per-clone
/// median. One call of `f` must perform exactly one clone (and drop) of
/// the shared input.
pub(super) fn clone_cost(f: BenchFn<'_>, cfg: &MeasureConfig) -> f64 {
    let measure = |iters: u64| {
        let start = Instant::now();
        for _ in 0..iters {
            f();
        }
        start.elapsed().as_nanos() as u64
    };
    clone_cost_run(measure, cfg)
}

/// Clone-cost loop over an injected `measure(iters) -> ns` seam; tests
/// pass synthetic clocks.
fn clone_cost_run(mut measure: impl FnMut(u64) -> u64, cfg: &MeasureConfig) -> f64 {
    let iters = probe::probe(
        &mut measure,
        cfg.slice_ns,
        clock::probe_min_timing_ns(cfg.timer_resolution_ns),
    )
    .min(CLONE_COST_ITERS_CAP);
    let mut per_clone: Vec<f64> = (0..BATCH_LEN)
        .map(|_| measure(iters) as f64 / iters as f64)
        .collect();
    per_clone.sort_by(f64::total_cmp);
    stats::median(&per_clone)
}

/// Sampling loop over an injected `measure(iters) -> ns` seam. Production
/// code passes the `Instant` closure above; tests pass synthetic clocks.
fn run(mut measure: impl FnMut(u64) -> u64, cfg: &MeasureConfig) -> BenchOutcome {
    let iters = probe::probe(
        &mut measure,
        cfg.slice_ns,
        clock::probe_min_timing_ns(cfg.timer_resolution_ns),
    );
    let mut ns: Vec<u64> = Vec::new();
    let mut elapsed_ns = 0u64;
    // Kernel-time window: the sampling loop only — probe rounds are
    // warm-up (DESIGN section 4.5).
    let usage_before = rusage::Snapshot::take();
    let (estimate, note) = loop {
        for _ in 0..BATCH_LEN {
            let t = measure(iters);
            ns.push(t);
            elapsed_ns = elapsed_ns.saturating_add(t);
        }
        let (est, kept) = estimate(&ns, iters, cfg.confidence, cfg.timer_resolution_ns as f64);
        let half = (est.ci.1 - est.ci.0) / 2.0;
        // Stopping rules, in DESIGN order: precision, hard cap, degenerate.
        if kept >= 2 && est.mean != 0.0 && half < cfg.precision * est.mean.abs() {
            break (est, Note::None);
        }
        // The cap counts sampled wall time only; probe rounds are warm-up.
        if elapsed_ns > cfg.max_time_ns || ns.len() > MAX_SAMPLES {
            break (est, Note::Imprecise);
        }
        // All samples within one measured timer tick: every
        // measurement fell below clock granularity and the estimate is
        // quantization, not the body (a finer clock catches more,
        // a coarser one less, than the old exact-zero test).
        if ns.iter().all(|&t| t <= cfg.timer_resolution_ns) {
            break (est, Note::TooFast);
        }
    };
    BenchOutcome {
        estimate,
        samples: SampleSet { iters, ns },
        note,
        // Attached by the dispatch layer for cloning shared-input
        // entries (DESIGN section 4.4); the engine measures the body only.
        clone_share: None,
        kernel_share: rusage::kernel_share(usage_before, rusage::Snapshot::take(), elapsed_ns),
    }
}

/// Trimmed point estimate and t-interval over per-iteration times (DESIGN
/// section 4.2), plus the raw and Tukey-fenced sample extremes. Returns
/// the estimate and the kept (post-trim) sample count; raw untrimmed
/// samples stay with the caller. `iqr_floor_ns` is one measured timer
/// tick, so sub-resolution noise on constant samples cannot collapse the
/// Tukey fences.
fn estimate(ns: &[u64], iters: u64, confidence: f64, iqr_floor_ns: f64) -> (Estimate, usize) {
    let mut per_iter: Vec<f64> = ns.iter().map(|&t| t as f64 / iters as f64).collect();
    per_iter.sort_by(f64::total_cmp);
    let (lo, hi) = stats::tukey_trim(&per_iter, iqr_floor_ns);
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

    fn cfg(slice_ns: u64, precision: f64, max_time_ns: u64) -> MeasureConfig {
        MeasureConfig {
            slice_ns,
            precision,
            confidence: 0.95,
            max_time_ns,
            noise_threshold: 0.01,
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
    }

    #[test]
    fn zero_clock_reports_too_fast() {
        let outcome = run(|_| 0, &cfg(1_000, 0.02, u64::MAX));
        assert_eq!(outcome.note, Note::TooFast);
        assert_eq!(outcome.samples.ns, [0, 0, 0, 0]);
        assert_eq!(outcome.estimate.mean, 0.0);
        assert_eq!(outcome.estimate.ci, (0.0, 0.0));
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
    fn constant_clock_yields_point_ci() {
        // Zero variance degenerates the t-interval to (mean, mean); the
        // precision rule stops the run with Note::None.
        let outcome = run(|iters| iters * 1500, &cfg(1_500, 0.02, u64::MAX));
        assert_eq!(outcome.note, Note::None);
        assert_eq!(outcome.samples.ns, [1500; 4]);
        assert_eq!(outcome.estimate.ci, (1500.0, 1500.0));
        assert_close(outcome.estimate.mean, 1500.0, 1e-15);
        assert_eq!(outcome.estimate.mad, 0.0);
        assert_eq!(outcome.estimate.trimmed, 0);
        assert_eq!(
            (outcome.estimate.min, outcome.estimate.max),
            (1500.0, 1500.0)
        );
        assert_eq!(
            (outcome.estimate.fenced_lo, outcome.estimate.fenced_hi),
            (1500.0, 1500.0)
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
        assert_eq!(outcome.note, Note::None);
        assert_close(outcome.estimate.mean, 1000.0, 1e-12);
    }

    #[test]
    fn probe_scales_iters_and_normalizes_per_iteration() {
        // 2 ns/iter with a 10 µs slice: the probe picks iters = 5, every
        // sample is 10000 ns, and the estimate normalizes back to 2000.
        let outcome = run(|iters| iters * 2000, &cfg(10_000, 0.02, u64::MAX));
        assert_eq!(outcome.samples.iters, 5);
        assert_eq!(outcome.samples.ns, [10_000; 4]);
        assert_eq!(outcome.note, Note::None);
        assert_close(outcome.estimate.mean, 2000.0, 1e-12);
        assert_eq!(outcome.estimate.ci, (2000.0, 2000.0));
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
