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
    ConfirmDraw, LayoutPadRng, WORKER_ARG, Worker, WorkerEnv, compare_arms, compare_live,
    compare_loaded, confirm_verdict, worker_serve,
};

mod clock;
mod compare;
mod probe;
mod rusage;
mod solo;
mod stats;

use crate::types::{BenchFn, BenchMeta, BenchOutcome, MeasureConfig};

/// Measure one benchmark solo (DESIGN section 4).
pub fn measure(meta: &BenchMeta, f: BenchFn<'_>, cfg: &MeasureConfig) -> BenchOutcome {
    solo::sample(meta, f, cfg)
}

/// Measure the per-call cost of one shared-input clone with the same
/// probe machinery as a solo run (DESIGN section 4.4). One call of `f`
/// must perform exactly one clone (and drop) of the shared input.
pub fn measure_clone_cost(f: BenchFn<'_>, cfg: &MeasureConfig) -> f64 {
    solo::clone_cost(f, cfg)
}
