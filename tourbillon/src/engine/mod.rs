//! Measurement engine: solo and comparison flows (DESIGN sections 4-5).

// The engine converts integer nanosecond samples to f64 statistics and back;
// the cast lints flag precision trade-offs that are inherent to the domain.
#![allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss
)]

pub use clock::{measure_resolution, slice_floor_ns};
pub use compare::{
    Frame, INTERNAL_ENV_PREFIX, LayoutPadRng, WORKER_ARG, Worker, WorkerEnv, compare_arms,
    compare_arms_copies,
    compare_live, compare_live_copies, compare_loaded, confirm_verdict, copies_agree, copies_range,
    worker_read_timeout, worker_serve,
};

pub use crate::types::ConfirmDraw;

mod clock;
mod compare;
mod probe;
mod rusage;
mod solo;
mod stats;

use crate::types::{BenchFn, BenchMeta, BenchOutcome, MeasureConfig, SampleSet};

/// Measure one benchmark solo (DESIGN section 4).
pub fn measure(meta: &BenchMeta, f: BenchFn<'_>, cfg: &MeasureConfig) -> BenchOutcome {
    solo::sample(meta, f, cfg)
}

/// Raw and Tukey-fenced per-iteration sample extremes of a raw sample
/// set, `(min, max, fenced_lo, fenced_hi)` (DESIGN section 4.2). History
/// backfill uses this to derive the estimate's extreme fields for
/// records written before they existed; a zero `iqr_floor_ns` is
/// acceptable there because the one-tick floor is measured machine
/// state, not persisted, and only guards constant-sample degeneracy.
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

/// Measure the per-call cost of one shared-input clone with the same
/// probe machinery as a solo run (DESIGN section 4.4). One call of `f`
/// must perform exactly one clone (and drop) of the shared input.
pub fn measure_clone_cost(f: BenchFn<'_>, cfg: &MeasureConfig) -> f64 {
    solo::clone_cost(f, cfg)
}
