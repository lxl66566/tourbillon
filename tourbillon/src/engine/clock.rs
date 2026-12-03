//! Startup clock calibration (DESIGN section 4.1): measure the selected
//! clock's real granularity once per run, then derive the timing floors
//! that a fixed constant can only guess at. divan's `measure_precision`
//! and nanobench's `calcClockResolution` are the models: spin pairs of
//! clock reads, keep the minimum positive delta.
//!
//! Two clocks serve the timing loop (DESIGN section 4.1): the monotonic
//! wall clock (`Instant`), and on Unix the measuring thread's CPU time
//! (`CLOCK_THREAD_CPUTIME_ID` via [`Timer::Cpu`]) for runs that want CPU
//! work separated from wall waits. Calibration is clock-agnostic: the
//! same minimum-positive-delta search runs over whichever clock the run
//! reads.

use std::time::{Duration, Instant};

use crate::types::Timer;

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

/// The measuring thread's CPU time in ns (Unix): everything the thread
/// spent on-CPU since process start, excluding scheduler waits, other
/// threads, and time the process spent blocked. The granularity a vDSO
/// clock reports makes this cheap enough to read per sample.
#[cfg(unix)]
pub fn thread_cpu_ns() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // CLOCK_THREAD_CPUTIME_ID cannot fail on a conforming Unix kernel,
    // and a failure reports 0 — the degenerate-clock path — instead of
    // panicking inside the timing loop.
    unsafe {
        if libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, std::ptr::addr_of_mut!(ts)) != 0 {
            return 0;
        }
    }
    // tv_sec is non-negative for a thread CPU clock; the clamped casts
    // keep a hostile value from wrapping instead of panicking inside the
    // timing loop.
    (ts.tv_sec.max(0) as u64)
        .saturating_mul(1_000_000_000)
        .saturating_add(ts.tv_nsec.max(0) as u64)
}

/// Non-Unix has no thread CPU clock: `--timer cpu` is rejected at CLI
/// parse time, and this stub keeps the worker entry honest if the
/// internal timer key is set anyway — every sample reads 0 and the run
/// reports `too_fast` instead of inventing CPU numbers.
#[cfg(not(unix))]
pub fn thread_cpu_ns() -> u64 {
    0
}

/// Monotonic wall clock in ns, as a plain counter for the calibration:
/// successive reads of `Instant::elapsed` from a fixed base advance
/// monotonically exactly like the platform clock.
fn wall_ns() -> impl FnMut() -> u64 {
    let base = Instant::now();
    move || base.elapsed().as_nanos() as u64
}

/// Measure the granularity of the clock `timer` selects, in ns: the
/// smallest positive delta between successive reads, minimum over up to
/// [`MAX_OBSERVATIONS`] observations within [`BUDGET`]. The wall clock is
/// the `Instant` behind every timing; the CPU clock is the thread-time
/// counter a `--timer cpu` run reads instead.
pub fn measure_resolution(timer: Timer) -> u64 {
    match timer {
        Timer::Wall => measure_resolution_with(wall_ns()),
        Timer::Cpu => measure_resolution_with(thread_cpu_ns),
    }
}

/// [`measure_resolution`] over an injected clock seam; tests pass
/// synthetic clocks.
pub fn measure_resolution_with(mut now: impl FnMut() -> u64) -> u64 {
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
        let delta = b - a;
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
    fn step_clock(step: u64) -> impl FnMut() -> u64 {
        let mut ticks = 0u64;
        move || {
            ticks += 1;
            ticks * step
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
        let jitter = [50u64, 40, 60];
        let mut calls = 0u64;
        let mut total = 0u64;
        let res = measure_resolution_with(move || {
            total += jitter[(calls % jitter.len() as u64) as usize];
            calls += 1;
            total
        });
        assert_eq!(res, 40);
    }

    #[test]
    fn frozen_clock_saturates() {
        // A clock that never advances across the read ceiling reports
        // the degenerate resolution, not a hang.
        assert_eq!(measure_resolution_with(|| 0), DEGENERATE_RESOLUTION_NS);
    }

    #[test]
    fn thread_cpu_clock_measures_on_unix() {
        // The thread CPU clock advances as this thread executes, so the
        // calibration must observe a positive delta and stay bounded;
        // the only hard guarantee across kernels is that the function
        // returns and never reports zero (the degenerate fallback
        // covers a frozen clock).
        #[cfg(unix)]
        {
            let res = measure_resolution(Timer::Cpu);
            assert!(res >= DEGENERATE_RESOLUTION_NS);
        }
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
