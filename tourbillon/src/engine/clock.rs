//! Startup clock calibration (DESIGN section 4.1): measure the wall
//! clock's real granularity once per run, then derive the timing floors
//! that a fixed constant can only guess at. divan's `measure_precision`
//! and nanobench's `calcClockResolution` are the models: spin pairs of
//! clock reads, keep the minimum positive delta.

use std::time::{Duration, Instant};

/// Observations of the minimum positive delta before the calibration
/// stops. On a fine clock all of them fit far inside the budget; the
/// minimum rejects readout jitter.
const MAX_OBSERVATIONS: u32 = 100;

/// Total clock-read ceiling across the calibration. A clock that never
/// advances across this many reads is treated as degenerate instead of
/// spinning forever; on a real coarse clock one observation crosses a
/// tick within a fraction of this budget.
const MAX_CLOCK_CALLS: u64 = 2_000_000;

/// Wall-time budget of the calibration on a clock fine enough to
/// observe repeatedly. A coarse clock may pay one tick crossing beyond
/// it; the budget stops the search from repeating that cost.
const BUDGET: Duration = Duration::from_millis(1);

/// Granularity reported when no positive delta was ever observed (a
/// frozen or readout-limited clock): one nanosecond, the finest value
/// the floors can assume, so every derived floor keeps the behavior of
/// the pre-measurement constants.
pub(crate) const DEGENERATE_RESOLUTION_NS: u64 = 1;

/// Measure the wall clock's granularity in ns: the smallest positive
/// delta between successive `Instant` reads, minimum over up to
/// [`MAX_OBSERVATIONS`] observations within [`BUDGET`].
pub fn measure_resolution() -> u64 {
    measure_resolution_with(Instant::now)
}

/// [`measure_resolution`] over an injected clock seam; tests pass
/// synthetic clocks.
pub fn measure_resolution_with(mut now: impl FnMut() -> Instant) -> u64 {
    let started = Instant::now();
    let mut calls = 0u64;
    let mut observations = 0u32;
    let mut min: Option<u64> = None;
    while observations < MAX_OBSERVATIONS && calls < MAX_CLOCK_CALLS {
        let a = now();
        calls += 1;
        // Spin until the reading changes: the observed delta is one tick
        // on a coarse clock, the readout latency on a fine one.
        let mut b = a;
        while b == a && calls < MAX_CLOCK_CALLS {
            b = now();
            calls += 1;
        }
        if b <= a {
            // The clock never advanced: degenerate, saturate.
            break;
        }
        let delta = b.duration_since(a).as_nanos() as u64;
        min = Some(min.map_or(delta, |m: u64| m.min(delta)));
        observations += 1;
        if started.elapsed() >= BUDGET {
            break;
        }
    }
    min.unwrap_or(DEGENERATE_RESOLUTION_NS)
}

/// Probe timing floor in ns: two measured ticks — a timing within one
/// tick of the resolution is half quantization — and never below 1 µs:
/// a sub-microsecond timing is loop noise regardless of clock fineness,
/// so a finer clock never lowers the probe's trust line.
pub(crate) fn probe_min_timing_ns(resolution_ns: u64) -> u64 {
    resolution_ns.saturating_mul(2).max(1_000)
}

/// Default-slice floor in ns: one thousand measured ticks, so clock
/// quantization stays near 0.1% of a sample (nanobench sizes its epochs
/// this way). Applied only when the user left `--slice` at its default;
/// an explicit slice is the user's call.
#[must_use]
pub fn slice_floor_ns(resolution_ns: u64) -> u64 {
    resolution_ns.saturating_mul(1_000)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Clock advancing by `step` ns per read.
    fn step_clock(step: u64) -> impl FnMut() -> Instant {
        let base = Instant::now();
        let mut ticks = 0u64;
        move || {
            ticks += 1;
            base + Duration::from_nanos(ticks * step)
        }
    }

    #[test]
    fn fine_clock_measures_one_step() {
        // ~20 ns per read: the delta of every consecutive pair is one
        // step, so the minimum is the step itself.
        assert_eq!(measure_resolution_with(step_clock(20)), 20);
    }

    #[test]
    fn coarse_clock_measures_one_tick() {
        // VM-tick territory, 10 ms: consecutive reads differ by one
        // tick each, and the budget ends the search after far fewer
        // than the full observation count (each observation here is
        // synthetic, so the wall budget is what stops it).
        assert_eq!(measure_resolution_with(step_clock(10_000_000)), 10_000_000);
    }

    #[test]
    fn jittering_clock_reports_the_minimum_delta() {
        // Readout jitter [50, 40, 60] ns cycling: the minimum positive
        // delta over the observations is 40, matching a noisy fine
        // clock better than any single reading.
        let base = Instant::now();
        let jitter = [50u64, 40, 60];
        let mut calls = 0u64;
        let mut total = 0u64;
        let res = measure_resolution_with(move || {
            total += jitter[(calls % jitter.len() as u64) as usize];
            calls += 1;
            base + Duration::from_nanos(total)
        });
        assert_eq!(res, 40);
    }

    #[test]
    fn frozen_clock_saturates() {
        // A clock that never advances across the read ceiling reports
        // the degenerate resolution, not a hang.
        let frozen = Instant::now();
        assert_eq!(
            measure_resolution_with(move || frozen),
            DEGENERATE_RESOLUTION_NS
        );
    }

    #[test]
    fn derived_floors_track_the_resolution() {
        // Fine clock (~20 ns): the probe clamp stays at the 1 µs
        // trust line and the default-slice floor stays far below the
        // 5 ms default — defaults are untouched.
        assert_eq!(probe_min_timing_ns(20), 1_000);
        assert_eq!(slice_floor_ns(20), 20_000);

        // Coarse clock (10 ms tick): the probe clamp rises to two
        // ticks, the slice floor to one thousand ticks — a 10 ms
        // clock cannot resolve a 5 ms sample at 0.1% quantization,
        // so the default slice follows the clock.
        assert_eq!(probe_min_timing_ns(10_000_000), 20_000_000);
        assert_eq!(slice_floor_ns(10_000_000), 10_000_000_000);

        // Degenerate resolution (1 ns) keeps the historical constants.
        assert_eq!(probe_min_timing_ns(DEGENERATE_RESOLUTION_NS), 1_000);
        assert_eq!(slice_floor_ns(DEGENERATE_RESOLUTION_NS), 1_000);
    }
}
