//! Measurement engine: solo and comparison flows (DESIGN sections 4-5).

// The engine converts integer nanosecond samples to f64 statistics and back;
// the cast lints flag precision trade-offs that are inherent to the domain.
#![allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss
)]

pub use clock::{measure_resolution, slice_floor_ns};
pub use confirm::{confirm_verdict, copies_agree, copies_range};
pub use pair::{
    MICRO_SAMPLE_DIVISOR, compare_arms_probed, compare_live, compare_live_copies, compare_loaded,
    micro_sample_iters, micro_sample_ns, pair_is_micro, probe_arm,
};
pub use worker::{
    Frame, INTERNAL_ENV_PREFIX, LayoutPadRng, WORKER_ARG, WORKER_TIMER_KEY, Worker, WorkerEnv,
    worker_read_timeout, worker_serve,
};

pub use crate::types::{ConfirmDraw, Timer};

mod clock;
mod confirm;
mod pair;
mod probe;
mod rusage;
#[cfg(test)]
mod sim;
mod solo;
mod stats;
mod worker;

use std::time::{Duration, Instant};

use crate::{
    error::Error,
    types::{BenchFn, BenchMeta, BenchOutcome, MeasureConfig, SampleSet},
};

/// Time `iters` executions of `f`, in ns, on the clock `timer` selects:
/// the wall clock behind every default run, or the measuring thread's
/// CPU time for a `--timer cpu` run — every consumer of the samples then
/// sees CPU work, with scheduler waits and preemption excluded by the
/// clock itself. The timing loop is shared by the solo flow, the worker
/// serve loop, and the in-process arm pairing.
fn time_n(timer: Timer, iters: u64, f: BenchFn<'_>) -> u64 {
    match timer {
        Timer::Wall => {
            let start = Instant::now();
            for _ in 0..iters {
                f();
            }
            start.elapsed().as_nanos() as u64
        },
        Timer::Cpu => {
            let start = clock::thread_cpu_ns();
            for _ in 0..iters {
                f();
            }
            clock::thread_cpu_ns().saturating_sub(start)
        },
    }
}

/// Wall budget a probe search runs under, in ns, `None` under the wall
/// clock: wall measurements bound each round themselves. Under the CPU
/// clock the sample values hide wall waits, so a wait-dominated body
/// can stretch a probe round past any wall bound; the budget is the
/// run's whole `max_time` — the same wall window that bounds the
/// sampling loop — so warm-up can never outlast the run itself. The
/// in-process probe and the worker `probe` command's `wall_budget_ns`
/// field share this derivation.
pub(super) fn probe_wall_budget_ns(cfg: &MeasureConfig) -> Option<u64> {
    (cfg.timer == Timer::Cpu).then_some(cfg.max_time_ns)
}

/// Probe the timing seam `measure(iters) -> ns` for a run under `cfg`:
/// the doubling search over the selected clock, with wall supervision
/// when that clock is the CPU clock (see [`probe_wall_budget_ns`]).
pub(super) fn run_probe(measure: impl FnMut(u64) -> u64, cfg: &MeasureConfig) -> u64 {
    let min_timing_ns = clock::probe_min_timing_ns(cfg.timer_resolution_ns);
    match probe_wall_budget_ns(cfg) {
        None => probe::probe(measure, cfg.slice_ns, min_timing_ns),
        Some(wall_budget_ns) => probe::probe_with_wall_budget(
            measure,
            cfg.slice_ns,
            min_timing_ns,
            Duration::from_nanos(wall_budget_ns),
        ),
    }
}

/// Validate a measurement config at the engine's public boundary. The
/// CLI validates what it parses; programmatic callers do not, and an
/// invalid knob silently degrades in release — a confidence outside
/// (0, 1) degenerates every t-interval to a point difference that the
/// CI rules read as a definite verdict, a non-positive precision never
/// stops. Fallible entry points return the error; infallible ones
/// treat it as programmer error and panic with the same message.
pub(crate) fn validate_cfg(cfg: &MeasureConfig) -> Result<(), Error> {
    if cfg.slice_ns == 0 {
        return Err(Error::Config("slice_ns must be positive".into()));
    }
    if !cfg.precision.is_finite() || cfg.precision <= 0.0 {
        return Err(Error::Config(format!(
            "precision must be finite and positive, got {}",
            cfg.precision
        )));
    }
    if !(0.0..1.0).contains(&cfg.confidence) {
        return Err(Error::Config(format!(
            "confidence must be within (0, 1), got {}",
            cfg.confidence
        )));
    }
    if !cfg.noise_threshold.is_finite() || cfg.noise_threshold < 0.0 {
        return Err(Error::Config(format!(
            "noise_threshold must be finite and non-negative, got {}",
            cfg.noise_threshold
        )));
    }
    if cfg.max_time_ns == 0 {
        return Err(Error::Config("max_time_ns must be positive".into()));
    }
    // Non-Unix has no portable thread CPU clock: every sample would
    // read the all-zero stub and the run would report `too_fast`
    // instead of measuring. The CLI rejects it at parse time; this
    // boundary catches programmatic callers.
    #[cfg(not(unix))]
    if cfg.timer == Timer::Cpu {
        return Err(Error::Config(
            "timer cpu requires the Unix thread CPU clock, which this platform does not provide"
                .into(),
        ));
    }
    Ok(())
}

/// Measure one benchmark solo (DESIGN section 4). The config is
/// validated first (see [`validate_cfg`]): a programmatic caller with
/// an invalid knob gets an error instead of a silently degenerate
/// estimate.
pub fn measure(
    meta: &BenchMeta,
    f: BenchFn<'_>,
    cfg: &MeasureConfig,
) -> Result<BenchOutcome, Error> {
    validate_cfg(cfg)?;
    Ok(solo::sample(meta, f, cfg))
}

/// Raw and Tukey-fenced per-iteration sample extremes of a raw sample
/// set, `(min, max, fenced_lo, fenced_hi)` (DESIGN section 4.2). History
/// backfill uses this to derive the estimate's extreme fields for
/// records written before they existed, with the run's persisted timer
/// resolution reproducing the fresh one-tick floor (`resolution / iters`);
/// records written before the resolution was persisted backfill with a
/// zero floor.
pub fn sample_extremes(samples: &SampleSet, iqr_floor_ns: f64) -> (f64, f64, f64, f64) {
    let mut per_iter: Vec<f64> = samples
        .ns
        .iter()
        .map(|&t| t as f64 / samples.iters as f64)
        .collect();
    per_iter.sort_by(f64::total_cmp);
    let (min, max) = (
        per_iter.first().copied().unwrap_or_default(),
        per_iter.last().copied().unwrap_or_default(),
    );
    let (fenced_lo, fenced_hi) = stats::fenced_extremes(&per_iter, iqr_floor_ns);
    (min, max, fenced_lo, fenced_hi)
}

/// Ratio of the mean of a sample set's second time half to the mean of
/// its first, over the raw samples in collection order: above 1 the
/// bench slowed across the run (machine drift, a thermal ramp), below 1
/// it sped up (a warm-up gap the probe rounds did not absorb). `None`
/// when either half is empty or the first-half mean is zero, so a
/// degenerate (`too_fast`) sample set reports no ratio. Informational
/// only — nothing gates on it. History backfill recomputes the field
/// from the persisted raw samples for records written before it existed.
#[must_use]
pub fn halves_ratio(ns: &[u64]) -> Option<f64> {
    let first_len = ns.len() / 2;
    if first_len == 0 {
        return None;
    }
    let mean = |slice: &[u64]| slice.iter().map(|&t| t as f64).sum::<f64>() / slice.len() as f64;
    let first = mean(&ns[..first_len]);
    // Zero or NaN means no ratio: the division would fabricate a drift
    // signal out of a degenerate clock reading.
    if !first.is_finite() || first <= 0.0 {
        return None;
    }
    let ratio = mean(&ns[first_len..]) / first;
    ratio.is_finite().then_some(ratio)
}

/// Measure the per-call cost of one shared-input clone with the same
/// probe machinery as a solo run (DESIGN section 4.4). One call of `f`
/// must perform exactly one clone (and drop) of the shared input.
pub fn measure_clone_cost(f: BenchFn<'_>, cfg: &MeasureConfig) -> f64 {
    solo::clone_cost(f, cfg)
}

#[cfg(test)]
mod tests {
    use std::{thread, time::Duration};

    use super::{Timer, halves_ratio, time_n};

    #[test]
    fn cpu_timer_excludes_wall_waits() {
        // A sleeping body separates the clocks: the wall clock reads the
        // sleep, the CPU clock reads only the syscalls around it. The
        // same body, two honest quantities.
        let mut sleep_body = || thread::sleep(Duration::from_millis(10));
        let wall = time_n(Timer::Wall, 1, &mut sleep_body);
        let cpu = time_n(Timer::Cpu, 1, &mut sleep_body);
        assert!(wall >= 10_000_000, "wall {wall}");
        assert!(cpu < 1_000_000, "cpu {cpu}");
    }

    #[test]
    fn halves_ratio_reads_collection_order() {
        // First half slow, second half fast: the ratio lands under 1
        // (a warm-up gap). An odd count puts the extra sample in the
        // second half.
        let warm_up = [200, 200, 100, 100, 100];
        let ratio = halves_ratio(&warm_up).expect("positive halves");
        assert!((ratio - 0.5).abs() < 1e-12, "{ratio}");

        // Drift: the second half runs 25% slower.
        let drifting = [1000, 1000, 1250, 1250];
        let ratio = halves_ratio(&drifting).expect("positive halves");
        assert!((ratio - 1.25).abs() < 1e-12, "{ratio}");

        // A constant run sits exactly at 1.
        let steady = [7; 128];
        assert_eq!(halves_ratio(&steady), Some(1.0));
    }

    #[test]
    fn halves_ratio_guards_degenerate_input() {
        // Fewer than two samples: no two halves.
        assert_eq!(halves_ratio(&[]), None);
        assert_eq!(halves_ratio(&[5]), None);
        // A zero first-half mean reports no ratio: the division would
        // fabricate a drift signal out of a degenerate clock reading.
        assert_eq!(halves_ratio(&[0, 0, 5, 5]), None);
    }
}
