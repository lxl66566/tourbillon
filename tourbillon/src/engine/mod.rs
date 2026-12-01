//! Measurement engine: solo and comparison flows (DESIGN sections 4-5).

// The engine converts integer nanosecond samples to f64 statistics and back;
// the cast lints flag precision trade-offs that are inherent to the domain.
#![allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss
)]

pub use compare::{
    WORKER_ARG, Worker, WorkerEnv, compare_arms, compare_live, compare_loaded, worker_serve,
};

mod compare;
mod probe;
mod solo;
mod stats;

use crate::types::{BenchFn, BenchMeta, BenchOutcome, MeasureConfig};

/// Measure one benchmark solo (DESIGN section 4).
pub fn measure(meta: &BenchMeta, f: BenchFn<'_>, cfg: &MeasureConfig) -> BenchOutcome {
    solo::sample(meta, f, cfg)
}
