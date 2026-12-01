//! Doubling iteration probe, the only warm-up phase (DESIGN section 4.1).
//!
//! The probe's measurement rounds are the warm-up: they run the bench body
//! often enough to fill instruction caches and train the branch predictor
//! before sampling starts. There is no separate warm-up phase.

/// Minimum trusted timing, in ns. Sub-microsecond wall times are timer
/// noise; the probe clamps every measurement up to this.
const MIN_TIMING_NS: u64 = 1_000;

/// Probe rounds before accepting the current estimate.
const MAX_ROUNDS: usize = 5;

/// Iteration-count ceiling, one u32's worth of loop iterations per sample.
const ITERS_CAP: u64 = u32::MAX as u64;

/// Choose the fixed iteration count for the whole run so that one sample
/// targets `slice_ns` (DESIGN section 4.1).
///
/// `measure(iters)` returns the wall time in ns of `iters` executions of
/// the bench body. Production code passes an `Instant`-based timing
/// closure; tests pass synthetic values.
pub(super) fn probe(mut measure: impl FnMut(u64) -> u64, slice_ns: u64) -> u64 {
    let mut iters = 1u64;
    for _ in 0..MAX_ROUNDS {
        let t = measure(iters).max(MIN_TIMING_NS);
        let per_iter = t as f64 / iters as f64;
        // Float-to-int casts saturate, so a degenerate per-iter estimate
        // lands on a boundary instead of overflowing (criterion's L1).
        let next = (slice_ns as f64 / per_iter).round() as u64;
        let next = next.min(ITERS_CAP);
        if next < iters.saturating_mul(2) {
            // Converged: the fresh estimate no longer doubles the count.
            return next.max(1);
        }
        iters = next.max(iters + 1);
    }
    iters
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fast_fn_grows_to_cap() {
        // Sub-microsecond reports are clamped to 1 µs, so the per-iter
        // estimate keeps shrinking and the probe saturates.
        assert_eq!(probe(|_| 1, 5_000_000), ITERS_CAP);
    }

    #[test]
    fn slow_fn_yields_one_iter() {
        // 10 ms per iteration against a 5 ms slice: one iteration per
        // sample. A saturating maximum behaves the same.
        assert_eq!(probe(|iters| iters * 10_000_000, 5_000_000), 1);
        assert_eq!(probe(|_| u64::MAX, 5_000_000), 1);
    }

    #[test]
    fn sub_microsecond_timing_is_clamped() {
        // A clock reporting a constant 400 ns: clamped to 1 µs the
        // per-iter estimate is 1000 ns, so a 1 µs slice asks for one
        // iteration. Without the clamp the probe would spiral upward.
        assert_eq!(probe(|_| 400, 1_000), 1);
    }

    #[test]
    fn ten_ns_per_iter_golden() {
        // True 10 ns/iter: the first round is clamped to 1 µs (a lie),
        // the second corrects, the third converges.
        assert_eq!(probe(|iters| iters * 10, 1_000_000), 100_000);
    }

    #[test]
    fn five_round_cap_stops_growth() {
        // Zero reports clamp to 1 µs, halving the per-iter estimate each
        // round, so `next` sits exactly on the doubling boundary and the
        // round cap ends the probe at 2^5 with exactly five calls.
        let mut calls = 0;
        let iters = probe(
            |_| {
                calls += 1;
                0
            },
            2_000,
        );
        assert_eq!(iters, 32);
        assert_eq!(calls, MAX_ROUNDS);
    }

    #[test]
    fn saturates_without_overflow() {
        // The per-iter estimate collapses toward zero and `next` exceeds
        // u64; the saturating cast and the iteration cap must absorb it.
        assert_eq!(probe(|_| 0, 1_000_000_000_000_000), ITERS_CAP);
    }
}
