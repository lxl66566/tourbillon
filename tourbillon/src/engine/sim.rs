//! Fixed-seed Monte-Carlo simulation of the sequential stopping rules,
//! solo and pair: coverage of the reported CI under realistic noise
//! models, measured against the production stopping logic (the batch
//! granularity, the doubling recompute schedule, the pair gating).
//!
//! The harness exists so the coverage claims about the shipped rules are
//! measured, not borrowed from another harness's simulation. Everything
//! here is test-gated: no production path depends on it, and every
//! scenario is deterministic (a fixed seed drives a hand-rolled RNG, so a
//! rerun reproduces every number).
//!
//! Two fairness mechanisms keep the replayed variants honest:
//!
//! - The replay replicates only the loop skeleton (batches, checkpoint schedule, stop predicates);
//!   every estimate comes from the production functions (`solo::estimate`, `pair::assess`).
//! - Parity tests drive the production loops (`solo::run`, `pair::pair_loop`) and the replay with
//!   the same seeded sample streams and require identical stop points, so the replay cannot drift
//!   from the shipped logic.

use std::{fmt, time::Instant};

use super::{clock, pair, probe, solo, stats};
use crate::types::{BenchOutcome, MeasureConfig, Timer, Verdict};

/// True per-iteration mean of every solo scenario, ns.
const MU: f64 = 1000.0;

/// Timer tick every scenario simulates, ns: a fine clock (typical TSC
/// readout), so the derived floors stay near zero without being exactly
/// zero.
const TICK: u64 = 20;

/// Probe slice of every scenario, ns: a 1 ms sample of a 1 µs body sizes
/// the probe to about 1000 iterations per sample.
const SLICE_NS: u64 = 1_000_000;

/// Iteration count each pair side samples at.
const PAIR_ITERS: u64 = 1_000;

/// Sample-count bound of a replay trial, standing in for the production
/// wall-time cap: with 1 ms samples it sits near what the default 10 s
/// budget buys, and a trial that reaches it counts as imprecise, exactly
/// like a capped production run.
const SAMPLE_BOUND: usize = 4096;

/// Trial count per configuration cell. Enough for a coverage standard
/// error of about one percent at the worst, small enough to keep the
/// whole suite inside the test budget.
const TRIALS: usize = 1500;

/// Hand-rolled splitmix64: fixed-seed determinism without a dependency.
pub(super) struct Rng(u64);

impl Rng {
    pub(super) fn seeded(seed: u64) -> Self {
        Rng(seed)
    }

    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// Uniform in [0, 1).
    fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 * (1.0 / (1u64 << 53) as f64)
    }

    /// Standard normal via Box-Muller. Transcendental functions may
    /// differ by an ulp across platforms; every assertion below carries
    /// a tolerance far above that.
    fn gauss(&mut self) -> f64 {
        let u1 = self.unit().max(f64::MIN_POSITIVE);
        let u2 = self.unit();
        (-2.0 * u1.ln()).sqrt() * (2.0 * std::f64::consts::PI * u2).cos()
    }
}

/// One sample-level noise model: a specification the simulation
/// instantiates per trial (an AR(1) model carries per-trial state).
#[derive(Clone, Copy)]
pub(super) enum NoiseSpec {
    /// Iid multiplicative Gaussian noise of the given coefficient of
    /// variation.
    Gaussian(f64),
    /// Iid multiplicative lognormal noise of the given sigma
    /// (mean-preserving: the exponent is centered).
    Lognormal(f64),
    /// Lognormal body with additive spikes: with probability `rate` a
    /// sample gains `mag` times the true mean on top.
    Spiky { sigma: f64, rate: f64, mag: f64 },
    /// AR(1) multiplicative drift: stationary cv `cv`, per-sample
    /// autocorrelation `rho`. Models a thermal ramp or a drifting
    /// machine, the noise a growing-sample rule is most tempted to
    /// misread.
    Ar1 { cv: f64, rho: f64 },
}

impl fmt::Debug for NoiseSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            NoiseSpec::Gaussian(cv) => write!(f, "gaussian cv={cv}"),
            NoiseSpec::Lognormal(s) => write!(f, "lognormal sigma={s}"),
            NoiseSpec::Spiky { sigma, rate, mag } => {
                write!(f, "lognormal {sigma} + {rate} spikes x{mag}")
            },
            NoiseSpec::Ar1 { cv, rho } => write!(f, "ar1 cv={cv} rho={rho}"),
        }
    }
}

/// One instantiated noise model drawing sample-level per-iteration
/// times around `mu`. Draws evolve per call, so probe warm-up consumes
/// the same stream the sampling loop later sees (an AR(1) ramp warms up
/// like a real machine).
pub(super) struct NoiseModel {
    spec: NoiseSpec,
    rng: Rng,
    /// AR(1) state, in units of the stationary cv.
    ar_state: f64,
}

impl NoiseModel {
    pub(super) fn new(spec: NoiseSpec, seed: u64) -> Self {
        NoiseModel {
            spec,
            rng: Rng::seeded(seed),
            ar_state: 0.0,
        }
    }

    /// One sample's per-iteration time around `mu`.
    fn draw(&mut self, mu: f64) -> f64 {
        let rng = &mut self.rng;
        match self.spec {
            NoiseSpec::Gaussian(cv) => mu * (1.0 + cv * rng.gauss()),
            NoiseSpec::Lognormal(sigma) => mu * (sigma * rng.gauss() - 0.5 * sigma * sigma).exp(),
            NoiseSpec::Spiky { sigma, rate, mag } => {
                let base = mu * (sigma * rng.gauss() - 0.5 * sigma * sigma).exp();
                if rng.unit() < rate { base + mu * mag } else { base }
            },
            NoiseSpec::Ar1 { cv, rho } => {
                // Ornstein-Uhlenbeck discretization: stationary variance
                // cv^2, per-step correlation rho.
                self.ar_state = rho * self.ar_state + (1.0 - rho * rho).sqrt() * cv * rng.gauss();
                mu * (1.0 + self.ar_state)
            },
        }
    }
}

/// Measurement seam of one solo trial: every call draws one sample
/// around `MU`, whatever `iters` the caller passes (the noise is at
/// sample level: scheduler and frequency state, the dominant real-world
/// component, does not shrink with the iteration count).
struct SoloSource {
    model: NoiseModel,
}

impl SoloSource {
    fn measure(&mut self, iters: u64) -> u64 {
        (iters as f64 * self.model.draw(MU)).round() as u64
    }
}

/// Stopping-rule variant under simulation.
pub(super) enum SoloVariant {
    /// The shipped rule: precision checks from the first checkpoint (4
    /// samples) on the doubling schedule. A minimum-sample floor rides
    /// the production config — `MeasureConfig::min_samples` gates the
    /// stop itself — so floor scenarios replay the shipped gate, never
    /// a schedule of their own.
    Shipped,
    /// An empirical-Bernstein bound as both the stopping rule and the
    /// reported interval, evaluated at each checkpoint.
    Bernstein,
}

/// Result of one solo trial: the stop point and the reported estimate,
/// or `stopped: false` when the trial reached the sample bound (the
/// imprecise path).
struct SoloSim {
    stopped: bool,
    samples: usize,
    /// Reported point estimate (per-iteration ns).
    mean: f64,
    /// Reported CI half-width.
    half: f64,
    /// Samples the Tukey trim removed from the reported estimate.
    trimmed: usize,
}

/// Replay one solo trial under `variant`. The loop skeleton mirrors
/// `solo::run` batch for batch; the estimates come from the production
/// `solo::estimate`.
fn replay_solo(spec: &NoiseSpec, cfg: &MeasureConfig, seed: u64, variant: &SoloVariant) -> SoloSim {
    let mut src = SoloSource {
        model: NoiseModel::new(*spec, seed),
    };
    // The probe runs first, exactly like the production loop, consuming
    // the same stream of draws.
    let iters = probe::probe(
        |iters| src.measure(iters),
        cfg.slice_ns,
        clock::probe_min_timing_ns(cfg.timer_resolution_ns),
    );
    let iqr_floor_ns = cfg.timer_resolution_ns as f64 / iters.max(1) as f64;
    let mut ns: Vec<u64> = Vec::new();
    let mut next_check = solo::BATCH_LEN;
    loop {
        for _ in 0..solo::BATCH_LEN {
            ns.push(src.measure(iters));
        }
        if ns.len() > SAMPLE_BOUND {
            return SoloSim {
                stopped: false,
                samples: ns.len(),
                mean: 0.0,
                half: 0.0,
                trimmed: 0,
            };
        }
        if ns.len() >= next_check {
            next_check *= 2;
            if let Some(sim) = variant_stop(variant, &ns, iters, cfg, iqr_floor_ns) {
                return sim;
            }
        }
    }
}

/// One stop check of `variant` over the collected samples: the reported
/// estimate when the rule fires, `None` to keep sampling.
fn variant_stop(
    variant: &SoloVariant,
    ns: &[u64],
    iters: u64,
    cfg: &MeasureConfig,
    iqr_floor_ns: f64,
) -> Option<SoloSim> {
    match variant {
        SoloVariant::Shipped => {
            let (est, kept) = solo::estimate(ns, iters, cfg.confidence, iqr_floor_ns);
            let half = (est.ci.1 - est.ci.0) / 2.0;
            (kept >= 2
                && est.mean != 0.0
                && half > 0.0
                && half < cfg.precision * est.mean.abs()
                && ns.len() >= cfg.min_samples)
                .then_some(SoloSim {
                    stopped: true,
                    samples: ns.len(),
                    mean: est.mean,
                    half,
                    trimmed: est.trimmed,
                })
        },
        SoloVariant::Bernstein => {
            let per_iter: Vec<f64> = ns.iter().map(|&t| t as f64 / iters as f64).collect();
            let n = per_iter.len() as f64;
            let mut acc = stats::Welford::new();
            acc.extend(&per_iter);
            let range = per_iter.iter().copied().fold(f64::MIN, f64::max)
                - per_iter.iter().copied().fold(f64::MAX, f64::min);
            // Maurer-Pontil empirical-Bernstein half-width with plug-in
            // sample variance and plug-in sample range: the conservative
            // constants are the price of evaluating the bound at every
            // checkpoint.
            let alpha = 1.0 - cfg.confidence;
            let log = (2.0 / alpha).ln();
            let eb_half =
                (2.0 * acc.variance() * log / n).sqrt() + 3.0 * range * log / (2.0 * (n - 1.0));
            (acc.mean() != 0.0 && eb_half > 0.0 && eb_half < cfg.precision * acc.mean().abs()).then(
                || SoloSim {
                    stopped: true,
                    samples: ns.len(),
                    mean: acc.mean(),
                    half: eb_half,
                    trimmed: 0,
                },
            )
        },
    }
}

/// Pilot-then-discard trial: a pilot batch sizes the run, is discarded,
/// then a fresh fixed-size sample carries the reported t-interval. The
/// principled protocol the shipped rule trades away for early stopping;
/// its coverage is the reference the shipped rule is measured against.
fn replay_pilot(spec: &NoiseSpec, cfg: &MeasureConfig, seed: u64, pilot: usize) -> SoloSim {
    let mut src = SoloSource {
        model: NoiseModel::new(*spec, seed),
    };
    let iters = probe::probe(
        |iters| src.measure(iters),
        cfg.slice_ns,
        clock::probe_min_timing_ns(cfg.timer_resolution_ns),
    );
    let pilot_ns: Vec<u64> = (0..pilot).map(|_| src.measure(iters)).collect();
    let mut pilot_acc = stats::Welford::new();
    pilot_acc.extend(
        &pilot_ns
            .iter()
            .map(|&t| t as f64 / iters as f64)
            .collect::<Vec<_>>(),
    );
    // Size the second stage from the pilot spread, a t-quantile at the
    // pilot's own degrees of freedom.
    let t = stats::t_quantile(1.0 - (1.0 - cfg.confidence) / 2.0, pilot as f64 - 1.0);
    let need = t * pilot_acc.variance().sqrt() / (cfg.precision * pilot_acc.mean().abs());
    let n = (need * need).ceil() as usize;
    let n = n.clamp(solo::BATCH_LEN, SAMPLE_BOUND);
    let fresh: Vec<u64> = (0..n).map(|_| src.measure(iters)).collect();
    let (est, _) = solo::estimate(&fresh, iters, cfg.confidence, 0.0);
    SoloSim {
        stopped: true,
        samples: pilot + fresh.len(),
        mean: est.mean,
        half: (est.ci.1 - est.ci.0) / 2.0,
        trimmed: est.trimmed,
    }
}

/// Summary of one configuration cell: the share of trials the rule
/// stopped, the coverage of the reported CI among stopped trials, the
/// mean sample count (the wall-time cost) among them, and the trim
/// attribution — the share of stopped trials whose reported estimate
/// lost a sample to the Tukey fences, and the coverage among the
/// untrimmed rest (the trim's contribution to any coverage loss reads
/// off the difference).
pub(super) struct CellReport {
    pub stopped: f64,
    pub coverage: f64,
    pub mean_samples: f64,
    pub trimmed: f64,
    pub coverage_untrimmed: f64,
}

fn summarize(trials: Vec<SoloSim>, truth: f64) -> CellReport {
    let stopped: Vec<SoloSim> = trials.into_iter().filter(|t| t.stopped).collect();
    // A rule that never stops inside the bound leaves every cell ratio
    // undefined; fail loud instead of reporting NaN coverage as a
    // number.
    assert!(!stopped.is_empty(), "coverage cell with no stopped trial");
    let covered = stopped
        .iter()
        .filter(|t| (truth - t.mean).abs() <= t.half)
        .count();
    let untrimmed: Vec<&SoloSim> = stopped.iter().filter(|t| t.trimmed == 0).collect();
    let covered_untrimmed = untrimmed
        .iter()
        .filter(|t| (truth - t.mean).abs() <= t.half)
        .count();
    let mean_samples = stopped.iter().map(|t| t.samples as f64).sum::<f64>() / stopped.len() as f64;
    CellReport {
        stopped: stopped.len() as f64 / TRIALS as f64,
        coverage: covered as f64 / stopped.len() as f64,
        mean_samples,
        trimmed: (stopped.len() - untrimmed.len()) as f64 / stopped.len() as f64,
        // An all-trimmed cell has no untrimmed stop to cover; report
        // zero instead of NaN so the trim-attribution assertions read
        // a real number.
        coverage_untrimmed: if untrimmed.is_empty() {
            0.0
        } else {
            covered_untrimmed as f64 / untrimmed.len() as f64
        },
    }
}

/// Pair-stream model: a shared AR(1) drift multiplier hits both sides of
/// every pair (it cancels in the diff, which is the point of pairing)
/// on top of independent per-side multiplicative Gaussian noise.
struct PairGen {
    cand: Rng,
    base: Rng,
    shared: Rng,
    shared_state: f64,
    /// True per-iteration baseline mean, ns.
    mu_base: f64,
    /// True per-iteration diff (candidate minus baseline), ns.
    delta: f64,
    /// Per-side noise cv.
    cv: f64,
    /// Shared-drift stationary cv and correlation.
    drift_cv: f64,
    drift_rho: f64,
}

impl PairGen {
    fn new(seed: u64, delta: f64) -> Self {
        PairGen {
            cand: Rng::seeded(seed),
            base: Rng::seeded(seed ^ 0x9e37_79b9_7f4a_7c15),
            shared: Rng::seeded(seed.rotate_left(32)),
            shared_state: 0.0,
            mu_base: MU,
            delta,
            cv: 0.02,
            drift_cv: 0.05,
            drift_rho: 0.5,
        }
    }

    /// One pair's raw sample times for `iters` executions per side:
    /// `(candidate_ns, baseline_ns)`.
    fn draw(&mut self, iters: u64) -> (u64, u64) {
        self.shared_state = self.drift_rho * self.shared_state
            + (1.0 - self.drift_rho * self.drift_rho).sqrt() * self.drift_cv * self.shared.gauss();
        let cand = (self.mu_base + self.delta)
            * (1.0 + self.shared_state)
            * (1.0 + self.cv * self.cand.gauss());
        let base = self.mu_base * (1.0 + self.shared_state) * (1.0 + self.cv * self.base.gauss());
        (
            (cand * iters as f64).round() as u64,
            (base * iters as f64).round() as u64,
        )
    }
}

/// Replay one pair trial at `iters` executions per side: batches and
/// checkpoints mirror `pair::pair_loop`, verdicts and intervals come from
/// the production `pair::assess`. Returns the stop point and reported
/// diff CI, or `None` at the sample bound.
fn replay_pair(
    seed: u64,
    delta: f64,
    cfg: &MeasureConfig,
    iters: u64,
) -> Option<(usize, (f64, f64))> {
    let mut stream = PairGen::new(seed, delta);
    let iqr_floor_ns = cfg.timer_resolution_ns as f64 / iters as f64;
    let mut log = pair::PairLog::new(1);
    let mut base_acc = stats::Welford::new();
    let mut next_check = pair::BATCH_PAIRS;
    loop {
        for _ in 0..pair::BATCH_PAIRS {
            let (cand_ns, base_ns) = stream.draw(iters);
            log.push(
                &pair::Pair {
                    cand_ns,
                    base_ns,
                    copy: 0,
                },
                iters as f64,
                iters as f64,
            );
            base_acc.push(base_ns as f64 / iters as f64);
        }
        if log.len() > SAMPLE_BOUND {
            return None;
        }
        if log.len() >= next_check {
            next_check *= 2;
            let (verdict, est, abs_base) = pair::assess(&log, &base_acc, iqr_floor_ns, cfg);
            let ci = est.ci;
            match verdict {
                Some(Verdict::Improved | Verdict::Regressed) => return Some((log.len(), ci)),
                Some(Verdict::Unchanged) if (ci.1 - ci.0) / 2.0 < cfg.precision * abs_base => {
                    return Some((log.len(), ci));
                },
                _ => {},
            }
        }
    }
}

fn sim_cfg(precision: f64) -> MeasureConfig {
    MeasureConfig {
        slice_ns: SLICE_NS,
        precision,
        confidence: 0.95,
        max_time_ns: u64::MAX,
        noise_threshold: 0.01,
        min_samples: 0,
        timer: Timer::Wall,
        timer_resolution_ns: TICK,
    }
}

fn fmt_pct(x: f64) -> String {
    format!("{:.1}%", 100.0 * x)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)] // fixed-seed scenarios
mod tests {
    use super::*;
    use crate::{
        engine::{
            confirm_verdict,
            pair::{Pair, PairSource},
        },
        error::Error,
        types::{ConfirmDraw, ConfirmPath, Confirmation, InconclusiveReason},
    };

    fn assert_close(actual: f64, expected: f64, rel: f64) {
        assert!(
            (actual - expected).abs() <= rel * expected.abs(),
            "actual {actual}, expected {expected}"
        );
    }

    /// Pair source over a live generator, matching the replay's draw
    /// order.
    struct GenSource {
        stream: PairGen,
        iters: u64,
    }

    impl PairSource for GenSource {
        fn next_pair(&mut self) -> Result<Option<Pair>, Error> {
            let (cand_ns, base_ns) = self.stream.draw(self.iters);
            Ok(Some(Pair {
                cand_ns,
                base_ns,
                copy: 0,
            }))
        }
    }

    /// Drive the production solo loop over one seeded scenario.
    fn production_solo(spec: &NoiseSpec, cfg: &MeasureConfig, seed: u64) -> BenchOutcome {
        let mut src = SoloSource {
            model: NoiseModel::new(*spec, seed),
        };
        solo::run(|iters| src.measure(iters), cfg)
    }

    #[test]
    fn solo_replay_matches_the_production_loop() {
        // Same seed, same stream: the replay must stop on exactly the
        // sample the production loop stops on, with the same reported
        // interval, or the variant numbers below would describe a rule
        // the harness does not ship.
        let specs = [
            NoiseSpec::Gaussian(0.02),
            NoiseSpec::Gaussian(0.05),
            NoiseSpec::Lognormal(0.10),
            NoiseSpec::Spiky {
                sigma: 0.05,
                rate: 0.01,
                mag: 10.0,
            },
            NoiseSpec::Ar1 { cv: 0.02, rho: 0.5 },
        ];
        for spec in &specs {
            for precision in [0.02, 0.01] {
                let cfg = sim_cfg(precision);
                for seed in 1..=40u64 {
                    let sim = replay_solo(spec, &cfg, seed, &SoloVariant::Shipped);
                    let out = production_solo(spec, &cfg, seed);
                    assert!(
                        sim.stopped,
                        "{spec:?} precision {precision} seed {seed} must stop within the bound"
                    );
                    assert_eq!(sim.samples, out.samples.ns.len(), "{spec:?} {seed}");
                    assert_close(sim.mean, out.estimate.mean, 1e-12);
                    assert_close(
                        sim.half,
                        (out.estimate.ci.1 - out.estimate.ci.0) / 2.0,
                        1e-9,
                    );
                }
            }
        }
        // The floor cells ride the same parity: with a min-sample floor
        // the replay's stop must equal the production gate's stop, or
        // the floor findings would measure a schedule the harness does
        // not ship. The floored configs mirror the floor cells of the
        // findings test (floor 16 at both precisions, the cv 2% and
        // lognormal cells at the publish grade).
        let floored = [
            (NoiseSpec::Gaussian(0.02), 0.02, 16usize),
            (NoiseSpec::Lognormal(0.10), 0.02, 16),
            (NoiseSpec::Gaussian(0.02), 0.01, 16),
            (NoiseSpec::Lognormal(0.10), 0.01, 16),
        ];
        for (spec, precision, min_samples) in floored {
            let cfg = MeasureConfig {
                min_samples,
                ..sim_cfg(precision)
            };
            for seed in 1..=40u64 {
                let sim = replay_solo(&spec, &cfg, seed, &SoloVariant::Shipped);
                let out = production_solo(&spec, &cfg, seed);
                assert!(
                    sim.stopped,
                    "{spec:?} precision {precision} floor {min_samples} seed {seed} must stop \
                     within the bound"
                );
                assert_eq!(sim.samples, out.samples.ns.len(), "{spec:?} {seed}");
                assert_close(sim.mean, out.estimate.mean, 1e-12);
                assert_close(
                    sim.half,
                    (out.estimate.ci.1 - out.estimate.ci.0) / 2.0,
                    1e-9,
                );
            }
        }
    }

    #[test]
    fn pair_replay_matches_the_production_loop() {
        // Same discipline for the pair path: the replay's stop pair
        // count and interval must equal the production `pair_loop`'s on
        // the same stream.
        let cfg = sim_cfg(0.02);
        for seed in 1..=60u64 {
            let replay =
                replay_pair(seed, 0.0, &cfg, PAIR_ITERS).expect("trial stops within the bound");
            let mut src = GenSource {
                stream: PairGen::new(seed, 0.0),
                iters: PAIR_ITERS,
            };
            let out = pair::pair_loop(&mut src, PAIR_ITERS, PAIR_ITERS, 1, &cfg)
                .expect("in-process pairs cannot fail");
            assert_eq!(replay.0, out.pairs, "seed {seed}");
            assert_close(replay.1.0, out.ci.0, 1e-9);
            assert_close(replay.1.1, out.ci.1, 1e-9);
        }
    }

    /// Duplicated pair stream over a live generator: pair `i` measures
    /// copy `i mod copies`, every copy carries a fixed placement offset on
    /// the diff, drawn once per trial from `N(0, sigma)`, and each side
    /// runs `iters` executions per sample: the link-time placement lottery
    /// the compiled copy sweep samples.
    struct PlacementSource {
        stream: PairGen,
        offsets: Vec<f64>,
        pos: usize,
        iters: u64,
    }

    impl PlacementSource {
        fn new(seed: u64, delta: f64, copies: usize, sigma: f64) -> Self {
            let mut rng = Rng::seeded(seed.rotate_left(17) ^ 0x51ed_2701);
            let offsets = (0..copies.max(1)).map(|_| sigma * rng.gauss()).collect();
            PlacementSource {
                stream: PairGen::new(seed, delta),
                offsets,
                pos: 0,
                iters: PAIR_ITERS,
            }
        }

        /// The same stream sampling `iters` executions per side.
        fn at_iters(mut self, iters: u64) -> Self {
            self.iters = iters;
            self
        }
    }

    impl PairSource for PlacementSource {
        fn next_pair(&mut self) -> Result<Option<Pair>, Error> {
            let copy = self.pos % self.offsets.len();
            self.pos += 1;
            let (cand_ns, base_ns) = self.stream.draw(self.iters);
            let cand = cand_ns as f64 + self.offsets[copy] * self.iters as f64;
            Ok(Some(Pair {
                cand_ns: cand.round() as u64,
                base_ns,
                copy,
            }))
        }
    }

    /// Placement findings for the duplicated pair loop, the production
    /// `pair::pair_loop` driven over `PlacementSource`: the verdict
    /// tally over a (placement sigma, true diff) grid measures what the
    /// random-effects interval buys at the default eight copies and,
    /// for comparison, at four. Printed per cell: changed / unchanged /
    /// placement / capped shares and the mean pair count. The
    /// assertions carry the acceptance gate at the default — a real
    /// effect settles honestly once the placement spread sits clear of
    /// the band edge, a 20% effect settles changed on the first sweep at
    /// one pair per copy, a placement-only draw never settles changed
    /// beyond the interval's nominal miss rate, and a spread that
    /// straddles the band stops as `placement` far short of the cap. The
    /// four-copy cells (three degrees of freedom, a noisier between-copy
    /// variance) print for comparison and are not asserted.
    #[test]
    fn duplicated_placement_findings() {
        const PLACEMENT_TRIALS: usize = 400;
        // The production cap in pair-count terms: two slice-scale
        // samples per pair, so the budget of `SAMPLE_BOUND` pairs.
        let cfg = MeasureConfig {
            max_time_ns: 2 * SAMPLE_BOUND as u64 * SLICE_NS,
            ..sim_cfg(0.02)
        };
        let started = Instant::now();
        for copies in [8usize, 4] {
            for sigma in [0.0, 3.0, 10.0, 30.0] {
                for delta in [0.0, 5.0, 20.0, 200.0] {
                    let (mut changed, mut unchanged, mut placement, mut capped) = (0, 0, 0, 0);
                    let mut pairs_sum = 0usize;
                    for seed in 1..=PLACEMENT_TRIALS {
                        let mut src = PlacementSource::new(seed as u64, delta, copies, sigma);
                        let out = pair::pair_loop(&mut src, PAIR_ITERS, PAIR_ITERS, copies, &cfg)
                            .expect("in-process pairs cannot fail");
                        pairs_sum += out.pairs;
                        match (out.verdict, out.inconclusive_reason) {
                            (Verdict::Improved | Verdict::Regressed, _) => changed += 1,
                            (Verdict::Unchanged, _) => unchanged += 1,
                            (Verdict::Inconclusive, Some(InconclusiveReason::Placement)) => {
                                placement += 1;
                            },
                            (Verdict::Inconclusive, _) => capped += 1,
                        }
                    }
                    let share = |n: usize| n as f64 / PLACEMENT_TRIALS as f64;
                    let mean_pairs = pairs_sum as f64 / PLACEMENT_TRIALS as f64;
                    eprintln!(
                        "placement K={copies} sigma={sigma} delta={delta}: changed {} unchanged \
                         {} placement {} capped {} mean pairs {:.0}",
                        fmt_pct(share(changed)),
                        fmt_pct(share(unchanged)),
                        fmt_pct(share(placement)),
                        fmt_pct(share(capped)),
                        mean_pairs
                    );
                    if copies != 8 {
                        continue;
                    }
                    let (changed, unchanged, placement, capped) = (
                        share(changed),
                        share(unchanged),
                        share(placement),
                        share(capped),
                    );
                    match (sigma, delta) {
                        // A 20% effect, the regime of the e2e fixtures:
                        // the first sweep's strict interval clears the
                        // band at every placement spread, so every trial
                        // settles changed at one pair per copy.
                        (_, 200.0) => {
                            assert!(changed >= 0.99, "{changed}");
                            assert!(mean_pairs <= 8.0, "{mean_pairs}");
                        },
                        // No placement spread: every copy reads the same
                        // diff, the verdict is the unduplicated one, and
                        // the sweep floor bounds a decisive change.
                        (0.0, 20.0) => {
                            assert!(changed >= 0.97, "{changed}");
                            assert!(mean_pairs <= 128.0, "{mean_pairs}");
                        },
                        (0.0, _) => assert!(unchanged >= 0.97, "{unchanged}"),
                        // A spread well inside the band leaves the verdict
                        // to the effect: a diff clear of the band edge
                        // settles changed, one inside it settles unchanged.
                        (3.0, 20.0) => assert!(changed >= 0.95, "{changed}"),
                        (3.0, 5.0) => {
                            assert!(unchanged >= 0.90, "{unchanged}");
                            assert!(capped <= 0.05, "{capped}");
                        },
                        (3.0, 0.0) => assert!(unchanged >= 0.95, "{unchanged}"),
                        // Placement-only draws never settle changed beyond
                        // the nominal miss rate: the random-effects interval
                        // carries the copy spread, however wide.
                        (10.0 | 30.0, 0.0) => {
                            assert!(changed <= 0.03, "{changed}");
                            assert!(capped <= 0.03, "{capped}");
                        },
                        // A spread that straddles the band edge settles the
                        // effect or stops as placement — both honest — never
                        // by the cap, and the stop comes far short of it.
                        (10.0, 5.0) => {
                            assert!(placement + unchanged >= 0.95, "{placement} {unchanged}");
                            assert!(capped <= 0.05, "{capped}");
                        },
                        (10.0, 20.0) => {
                            assert!(placement + changed >= 0.95, "{placement} {changed}");
                            assert!(capped <= 0.03, "{capped}");
                        },
                        (30.0, 5.0) => {
                            assert!(placement >= 0.90, "{placement}");
                            assert!(capped <= 0.03, "{capped}");
                            assert!(mean_pairs <= 256.0, "{mean_pairs}");
                        },
                        (30.0, 20.0) => {
                            assert!(placement + changed >= 0.95, "{placement} {changed}");
                            assert!(capped <= 0.03, "{capped}");
                            assert!(mean_pairs <= 256.0, "{mean_pairs}");
                        },
                        _ => {},
                    }
                }
            }
        }
        eprintln!("placement findings took {:?}", started.elapsed());
    }

    /// Headline solo coverage table: the reported CI's realized coverage
    /// under the shipped rule across the noise models, at the default
    /// and the publish-grade precision. The assertion bands carry the
    /// Monte-Carlo standard error (about one percent) plus ulp-level
    /// platform differences in the RNG's transcendentals; a release run
    /// of this test prints the exact values
    /// (`cargo test --release sim -- --nocapture`).
    #[test]
    fn solo_reported_ci_coverage() {
        let started = Instant::now();
        let specs: [(&str, NoiseSpec); 6] = [
            ("gaussian cv=0.2%", NoiseSpec::Gaussian(0.002)),
            ("gaussian cv=2%", NoiseSpec::Gaussian(0.02)),
            ("gaussian cv=5%", NoiseSpec::Gaussian(0.05)),
            ("lognormal sigma=10%", NoiseSpec::Lognormal(0.10)),
            ("lognormal 5% + 1% spikes x10", NoiseSpec::Spiky {
                sigma: 0.05,
                rate: 0.01,
                mag: 10.0,
            }),
            ("ar1 cv=2% rho=0.5", NoiseSpec::Ar1 { cv: 0.02, rho: 0.5 }),
        ];
        for (name, spec) in &specs {
            for precision in [0.02, 0.01] {
                let cfg = sim_cfg(precision);
                let trials: Vec<SoloSim> = (1..=TRIALS)
                    .map(|seed| replay_solo(spec, &cfg, seed as u64, &SoloVariant::Shipped))
                    .collect();
                let report = summarize(trials, MU);
                eprintln!(
                    "solo {name} precision {:.0}%: stopped {} covered {} mean samples {:.0} \
                     trimmed {} coverage-of-untrimmed {}",
                    100.0 * precision,
                    fmt_pct(report.stopped),
                    fmt_pct(report.coverage),
                    report.mean_samples,
                    fmt_pct(report.trimmed),
                    fmt_pct(report.coverage_untrimmed)
                );
                // Bands around the measured values: the fixed seed
                // reproduces them on a rerun; ulp-level differences in
                // the RNG's transcendentals can flip individual trials
                // on other platforms, so each band carries several
                // Monte-Carlo standard errors on both sides. The
                // peeking can only flatter, so realized coverage never
                // exceeds nominal beyond sampling noise.
                let (cov_lo, cov_hi) = match (*name, precision) {
                    ("gaussian cv=0.2%", _) => (0.90, 0.965),
                    ("gaussian cv=2%" | "gaussian cv=5%", _) => (0.86, 0.955),
                    ("lognormal sigma=10%", _) => (0.86, 0.94),
                    ("lognormal 5% + 1% spikes x10", _) => (0.87, 0.955),
                    ("ar1 cv=2% rho=0.5", 0.02) => (0.68, 0.79),
                    ("ar1 cv=2% rho=0.5", _) => (0.60, 0.70),
                    _ => unreachable!("every cell carries a band"),
                };
                assert!(
                    report.coverage >= cov_lo && report.coverage <= cov_hi,
                    "{name} precision {precision}: coverage {}",
                    fmt_pct(report.coverage)
                );
                assert!(
                    report.stopped >= 0.97,
                    "{name} precision {precision}: stopped {}",
                    fmt_pct(report.stopped)
                );
                // Wall-time cost on well-behaved benches: a quiet bench
                // stops on the first batch, cv=2% settles within tens
                // of samples even at the publish-grade precision, and
                // the heavy-noise cells stay two orders of magnitude
                // under the sample bound.
                let samples_hi = match precision {
                    0.02 => 130.0,
                    _ => 600.0,
                };
                assert!(
                    report.mean_samples <= samples_hi,
                    "{name} precision {precision}: mean samples {}",
                    report.mean_samples
                );
                // Trim attribution: among untrimmed stops the interval
                // holds near-nominal coverage on iid models; the ar1
                // cell's loss is drift — the process wanders away from
                // any single mean.
                if let NoiseSpec::Ar1 { .. } = spec {
                    assert!(report.coverage_untrimmed >= 0.60, "{name}");
                } else {
                    assert!(
                        report.coverage_untrimmed >= 0.88 && report.coverage_untrimmed <= 0.965,
                        "{name} precision {precision}: untrimmed coverage {}",
                        fmt_pct(report.coverage_untrimmed)
                    );
                }
            }
        }
        eprintln!("solo coverage table took {:?}", started.elapsed());
    }

    /// Pair-path coverage: the reported diff CI under the pair gating
    /// (batches, doubling checks, trim above 16 pairs, noise-band
    /// verdicts), with the true diff inside the band so the run settles
    /// by the unchanged rule.
    #[test]
    fn pair_reported_ci_coverage() {
        let started = Instant::now();
        for precision in [0.02, 0.01] {
            let cfg = sim_cfg(precision);
            let mut stopped = 0usize;
            let mut covered = 0usize;
            let mut pairs_sum = 0.0;
            for seed in 1..=TRIALS {
                if let Some((pairs, ci)) = replay_pair(seed as u64, 0.0, &cfg, PAIR_ITERS) {
                    stopped += 1;
                    pairs_sum += pairs as f64;
                    if ci.0 <= 0.0 && ci.1 >= 0.0 {
                        covered += 1;
                    }
                }
            }
            let coverage = covered as f64 / stopped as f64;
            eprintln!(
                "pair precision {:.0}%: stopped {} covered {} mean pairs {:.0}",
                100.0 * precision,
                fmt_pct(stopped as f64 / TRIALS as f64),
                fmt_pct(coverage),
                pairs_sum / stopped as f64
            );
            assert!(
                (0.88..=0.955).contains(&coverage),
                "precision {precision}: coverage {}",
                fmt_pct(coverage)
            );
            assert!(stopped as f64 / TRIALS as f64 >= 0.97);
        }
        eprintln!("pair coverage took {:?}", started.elapsed());
    }

    /// Min-sample floor and empirical-Bernstein findings at the
    /// publish-grade precision: how much coverage a floor buys against
    /// its wall-time cost, and whether the Bernstein bound's
    /// conservatism pays its sample bill. The floor cells replay the
    /// shipped rule with `min_samples` raised, so the numbers measure
    /// the gate the harness ships.
    #[test]
    fn floor_and_bernstein_findings() {
        let started = Instant::now();
        let precision = 0.01;
        let cfg = sim_cfg(precision);
        let specs: [(&str, NoiseSpec); 3] = [
            ("gaussian cv=2%", NoiseSpec::Gaussian(0.02)),
            ("lognormal sigma=10%", NoiseSpec::Lognormal(0.10)),
            ("spiky", NoiseSpec::Spiky {
                sigma: 0.05,
                rate: 0.01,
                mag: 10.0,
            }),
        ];
        for (name, spec) in &specs {
            let run = |min_samples: usize| {
                let floored = MeasureConfig { min_samples, ..cfg };
                summarize(
                    (1..=TRIALS)
                        .map(|seed| replay_solo(spec, &floored, seed as u64, &SoloVariant::Shipped))
                        .collect(),
                    MU,
                )
            };
            let shipped = run(0);
            let floor8 = run(8);
            let floor16 = run(16);
            eprintln!(
                "{name} @1%: shipped cov {} samples {:.0} | floor8 cov {} samples {:.0} | floor16 \
                 cov {} samples {:.0}",
                fmt_pct(shipped.coverage),
                shipped.mean_samples,
                fmt_pct(floor8.coverage),
                floor8.mean_samples,
                fmt_pct(floor16.coverage),
                floor16.mean_samples
            );
            // A floor only removes early stops, so coverage never drops
            // (beyond sampling noise) and the sample count never falls.
            assert!(floor8.coverage >= shipped.coverage - 0.01, "{name}");
            assert!(floor8.mean_samples >= shipped.mean_samples, "{name}");
            assert!(floor16.coverage >= floor8.coverage - 0.01, "{name}");
        }
        for (name, spec) in specs.iter().take(2) {
            let bernstein = summarize(
                (1..=TRIALS)
                    .map(|seed| replay_solo(spec, &cfg, seed as u64, &SoloVariant::Bernstein))
                    .collect(),
                MU,
            );
            let pilot = summarize(
                (1..=TRIALS)
                    .map(|seed| replay_pilot(spec, &cfg, seed as u64, 8))
                    .collect(),
                MU,
            );
            eprintln!(
                "{name} @1%: bernstein cov {} samples {:.0} | pilot8 cov {} samples {:.0}",
                fmt_pct(bernstein.coverage),
                bernstein.mean_samples,
                fmt_pct(pilot.coverage),
                pilot.mean_samples
            );
            // The conservative protocols must restore nominal coverage
            // under sequential stopping; their bill is the sample cost.
            assert!(
                bernstein.coverage >= 0.94,
                "{name}: {}",
                fmt_pct(bernstein.coverage)
            );
            assert!(
                pilot.coverage >= 0.88 && pilot.coverage <= 0.97,
                "{name}: {}",
                fmt_pct(pilot.coverage)
            );
        }
        eprintln!("floor/bernstein findings took {:?}", started.elapsed());
    }

    /// One production `pair_loop` trial of the scaled-budget findings:
    /// the stop as the loop reports it, plus whether the reported diff
    /// CI covers the true diff.
    struct ScaledTrial {
        verdict: Verdict,
        reason: Option<InconclusiveReason>,
        pairs: usize,
        covered: bool,
    }

    /// Tally of one cell of the scaled-budget findings: verdict shares,
    /// the mean pair count and the CI coverage over the non-capped trials.
    #[derive(Default)]
    struct ScaledTally {
        changed: usize,
        unchanged: usize,
        placement: usize,
        capped: usize,
        covered: usize,
        pairs_sum: usize,
    }

    impl ScaledTally {
        fn push(&mut self, trial: &ScaledTrial) {
            match (trial.verdict, trial.reason) {
                (Verdict::Improved | Verdict::Regressed, _) => self.changed += 1,
                (Verdict::Unchanged, _) => self.unchanged += 1,
                (Verdict::Inconclusive, Some(InconclusiveReason::Placement)) => self.placement += 1,
                (Verdict::Inconclusive, _) => self.capped += 1,
            }
            self.pairs_sum += trial.pairs;
            self.covered += usize::from(trial.covered);
        }

        fn report(&self, trials: usize) -> String {
            let share = |n: usize| fmt_pct(n as f64 / trials as f64);
            format!(
                "changed {} unchanged {} placement {} capped {} mean pairs {:.1} covered {}",
                share(self.changed),
                share(self.unchanged),
                share(self.placement),
                share(self.capped),
                self.pairs_sum as f64 / trials as f64,
                fmt_pct(self.covered as f64 / (trials - self.capped) as f64)
            )
        }
    }

    /// Scaled sample budget findings for cheap-and-micro pairs: the same
    /// seeds through the production `pair_loop` at the full probe count
    /// (`PAIR_ITERS`, about one slice per sample) and at the count
    /// `pair::micro_sample_iters` shrinks it to, unduplicated over the
    /// true-diff axis (inside and clear of the noise band, at the
    /// `TRIALS` of the coverage table) and over the eight-copy placement
    /// grid of `duplicated_placement_findings`. The model's noise is per
    /// sample and its placement offsets scale with the count, so the
    /// shrunk count reaches the analysis through two terms only: the IQR
    /// floor (`timer_resolution_ns / iters`: 0.020 against 0.160 ns per
    /// iteration, both far under the diffs' spread of about 28 ns, so the
    /// Tukey fences never move) and the integer rounding of the raw
    /// samples (one nanosecond over the count, at most 0.011 ns per
    /// iteration on a diff). A stop can still move to another checkpoint
    /// when a CI edge sits within that shift of the noise band's edge or
    /// of the precision bound, which happens in a fraction of a percent of
    /// the trials; the bands carry those flips plus the ulp-level
    /// platform noise in the RNG's transcendentals. The cap counts sample
    /// time, so the shrunk runs carry a cap eight times smaller in time:
    /// the same bound in pairs.
    #[test]
    fn micro_scaled_sample_budget_findings() {
        const GRID_TRIALS: usize = 400;
        const COPIES: usize = 8;
        /// Verdict-or-reason flips one cell may carry between the counts.
        const FLIP_TOLERANCE: usize = 3;
        /// Largest share of a cell the verdict tallies may move by.
        const TALLY_TOLERANCE: f64 = 0.02;
        /// Largest relative move of a cell's mean pair count.
        const PAIRS_TOLERANCE: f64 = 0.02;
        /// Largest absolute move of a cell's CI coverage.
        const COVERAGE_TOLERANCE: f64 = 0.02;
        let shrunk_iters = pair::micro_sample_iters(PAIR_ITERS, &sim_cfg(0.02));
        assert_eq!(
            shrunk_iters,
            PAIR_ITERS / pair::MICRO_SAMPLE_DIVISOR,
            "the fine-clock floor sits under an eighth of the slice"
        );
        let started = Instant::now();
        eprintln!(
            "scaled budget: iters {PAIR_ITERS} -> {shrunk_iters}, iqr floor {:.3} -> {:.3} ns/iter",
            TICK as f64 / PAIR_ITERS as f64,
            TICK as f64 / shrunk_iters as f64
        );
        let trial =
            |seed: u64, delta: f64, copies: usize, sigma: f64, iters: u64, cfg: &MeasureConfig| {
                // The cap in pair-count terms: two slice-scale samples per
                // pair, scaled to the count so both runs bound the same
                // number of pairs.
                let cfg = MeasureConfig {
                    max_time_ns: 2 * SAMPLE_BOUND as u64 * iters * MU as u64,
                    ..*cfg
                };
                let mut src = PlacementSource::new(seed, delta, copies, sigma).at_iters(iters);
                let out = pair::pair_loop(&mut src, iters, iters, copies, &cfg)
                    .expect("in-process pairs cannot fail");
                let half = (out.ci.1 - out.ci.0) / 2.0;
                ScaledTrial {
                    verdict: out.verdict,
                    reason: out.inconclusive_reason,
                    pairs: out.pairs,
                    covered: (out.diff_mean - delta).abs() <= half,
                }
            };
        let check =
            |label: &str, trials: usize, full: &ScaledTally, shrunk: &ScaledTally, flips: usize| {
                eprintln!(
                    "scaled {label}: full [{}] | shrunk [{}] | verdict flips {flips}",
                    full.report(trials),
                    shrunk.report(trials)
                );
                assert!(flips <= FLIP_TOLERANCE, "{label}: {flips} verdict flips");
                for name in ["changed", "unchanged", "placement", "capped"] {
                    let count = |t: &ScaledTally| match name {
                    "changed" => t.changed,
                    "unchanged" => t.unchanged,
                    "placement" => t.placement,
                    _ => t.capped,
                } as f64
                    / trials as f64;
                    assert!(
                        (count(full) - count(shrunk)).abs() <= TALLY_TOLERANCE,
                        "{label}: {name} {} vs {}",
                        fmt_pct(count(full)),
                        fmt_pct(count(shrunk))
                    );
                }
                let (mean_full, mean_shrunk) = (
                    full.pairs_sum as f64 / trials as f64,
                    shrunk.pairs_sum as f64 / trials as f64,
                );
                assert!(
                    (mean_full - mean_shrunk).abs() <= PAIRS_TOLERANCE * mean_full,
                    "{label}: mean pairs {mean_full} vs {mean_shrunk}"
                );
                let coverage = |t: &ScaledTally| t.covered as f64 / (trials - t.capped) as f64;
                assert!(
                    (coverage(full) - coverage(shrunk)).abs() <= COVERAGE_TOLERANCE,
                    "{label}: coverage {} vs {}",
                    fmt_pct(coverage(full)),
                    fmt_pct(coverage(shrunk))
                );
            };
        // Unduplicated: the default precision over the true-diff axis
        // (inside and clear of the noise band).
        let cfg = sim_cfg(0.02);
        for delta in [0.0, 5.0, 20.0] {
            let (mut full, mut shrunk) = (ScaledTally::default(), ScaledTally::default());
            let mut flips = 0;
            for seed in 1..=TRIALS {
                let a = trial(seed as u64, delta, 1, 0.0, PAIR_ITERS, &cfg);
                let b = trial(seed as u64, delta, 1, 0.0, shrunk_iters, &cfg);
                flips += usize::from((a.verdict, a.reason) != (b.verdict, b.reason));
                full.push(&a);
                shrunk.push(&b);
            }
            check(
                &format!("unduplicated delta {delta}"),
                TRIALS,
                &full,
                &shrunk,
                flips,
            );
        }
        // The eight-copy placement grid of `duplicated_placement_findings`.
        for sigma in [0.0, 3.0, 10.0, 30.0] {
            for delta in [0.0, 5.0, 20.0] {
                let (mut full, mut shrunk) = (ScaledTally::default(), ScaledTally::default());
                let mut flips = 0;
                for seed in 1..=GRID_TRIALS {
                    let a = trial(seed as u64, delta, COPIES, sigma, PAIR_ITERS, &cfg);
                    let b = trial(seed as u64, delta, COPIES, sigma, shrunk_iters, &cfg);
                    flips += usize::from((a.verdict, a.reason) != (b.verdict, b.reason));
                    full.push(&a);
                    shrunk.push(&b);
                }
                check(
                    &format!("placement K={COPIES} sigma={sigma} delta={delta}"),
                    GRID_TRIALS,
                    &full,
                    &shrunk,
                    flips,
                );
            }
        }
        eprintln!("scaled budget findings took {:?}", started.elapsed());
    }

    /// Confirmation-path findings for the in-process redraw of a
    /// cheap-and-micro pair: each trial's first draw comes from the
    /// production `pair_loop` over the placement model of
    /// `duplicated_placement_findings`, and its change verdict is settled
    /// twice by the production `confirm_verdict` — once per
    /// [`ConfirmPath`] — over independently seeded redraw streams. The
    /// model follows the placement model the copy sweep's findings
    /// validated: placement variance enters per layout copy, and the
    /// axes a fresh process resamples (ASLR page offset, initial stack
    /// layout) are the same placement distribution the compiled copies
    /// span. A fresh-process redraw therefore draws a fresh offset
    /// vector from that distribution; an in-process redraw keeps the
    /// first draw's copy offsets and resamples only the measurement
    /// noise and drift.
    ///
    /// Printed per cell, at the default eight copies and at one (the
    /// unduplicated regime, no sweep protection): the first draw's
    /// change share, and among those trials the share whose change
    /// verdict survives the settlement (`confirmed*`, so the verdict
    /// stands) under each path. The assertions carry the acceptance
    /// gate: a true effect far clear of the band reproduces under the
    /// in-process grade as reliably as under the fresh-process one; a
    /// noise flake survives neither path (the unduplicated no-spread
    /// cells, where no placement axis separates the paths); and a false
    /// change verdict of the default sweep survives the in-process
    /// settlement strictly less often than the skipped confirmation's
    /// always, at a rate approaching the fresh-process path's. The
    /// single-copy spread cells print the unguarded regime for
    /// comparison: without the sweep the in-process grade keeps a
    /// placement-lucky verdict alive far more often, which is the
    /// evidence gap the distinct annotation names.
    #[test]
    fn micro_in_process_confirmation_findings() {
        const CONFIRM_TRIALS: usize = 400;
        /// Trial count of the unduplicated no-spread flake cells: their
        /// first-draw false-change rate sits near one percent, so the
        /// survival shares need the larger sample to read a real number
        /// instead of a handful of trials.
        const FLAKE_TRIALS: usize = 4000;
        /// Largest gap by which the in-process path's survival share may
        /// exceed the fresh-process path's in the placement-spread cells:
        /// the in-process redraw keeps the first draw's copy offsets, so
        /// a placement-lucky false verdict reproduces more often under
        /// it. The gap is the price the in-process grade pays; the
        /// assertion bounds it.
        const SURVIVAL_GAP_TOLERANCE: f64 = 0.25;
        let cfg = MeasureConfig {
            max_time_ns: 2 * SAMPLE_BOUND as u64 * SLICE_NS,
            ..sim_cfg(0.02)
        };
        // One full pair draw at the given copy offsets: the production
        // loop, the production estimate, the draw's verdict and percent.
        let draw = |delta: f64, copies: usize, offsets: &[f64], noise_seed: u64| {
            let mut src = PlacementSource {
                stream: PairGen::new(noise_seed, delta),
                offsets: offsets.to_vec(),
                pos: 0,
                iters: PAIR_ITERS,
            };
            let out = pair::pair_loop(&mut src, PAIR_ITERS, PAIR_ITERS, copies, &cfg)
                .expect("in-process pairs cannot fail");
            let pct =
                if out.base_mean == 0.0 { 0.0 } else { out.diff_mean / out.base_mean * 100.0 };
            (out.verdict, pct)
        };
        let started = Instant::now();
        for copies in [8usize, 1] {
            for sigma in [0.0, 10.0, 30.0] {
                for delta in [0.0, 5.0, 20.0, 200.0] {
                    // The unduplicated no-spread flake cells carry the
                    // single-draw false-change rate; they sample deeper
                    // for it.
                    let trials = if copies == 1 && sigma == 0.0 && delta < 20.0 {
                        FLAKE_TRIALS
                    } else {
                        CONFIRM_TRIALS
                    };
                    let (mut changes, mut survived_inproc, mut survived_fresh) =
                        (0usize, 0usize, 0usize);
                    for seed in 1..=trials {
                        let s = seed as u64;
                        // The first draw's copy offsets — the link-time
                        // placement lottery the compiled sweep samples —
                        // fixed for the trial's life; the in-process redraw
                        // keeps them, a fresh-process draw redraws them.
                        let mut layout = Rng::seeded(s.rotate_left(17) ^ 0x51ed_2701);
                        let first: Vec<f64> = (0..copies).map(|_| sigma * layout.gauss()).collect();
                        let (verdict, pct) = draw(delta, copies, &first, s);
                        if !matches!(verdict, Verdict::Improved | Verdict::Regressed) {
                            continue;
                        }
                        changes += 1;
                        let settle = |path: ConfirmPath, offsets: &[f64], noise: u64| {
                            let record =
                                confirm_verdict(verdict, pct, 0, copies, 1, &cfg, path, || {
                                    let (v, p) = draw(delta, copies, offsets, noise);
                                    Ok(ConfirmDraw {
                                        verdict: v,
                                        pct: p,
                                        ci: (0.0, 0.0),
                                    })
                                });
                            matches!(
                                record,
                                Some(
                                    Confirmation::Confirmed { .. }
                                        | Confirmation::ConfirmedInProcess { .. }
                                )
                            )
                        };
                        survived_inproc +=
                            usize::from(settle(ConfirmPath::InProcess, &first, s ^ 0x5555));
                        let mut redrawn = Rng::seeded(s.rotate_left(29) ^ 0x2545_f491);
                        let fresh: Vec<f64> =
                            (0..copies).map(|_| sigma * redrawn.gauss()).collect();
                        survived_fresh += usize::from(settle(
                            ConfirmPath::FreshProcess,
                            &fresh,
                            s.rotate_left(13),
                        ));
                    }
                    let share = |n: usize, d: usize| if d > 0 { n as f64 / d as f64 } else { 0.0 };
                    eprintln!(
                        "confirm K={copies} sigma={sigma} delta={delta}: changes {} survive \
                         in-process {} fresh {}",
                        fmt_pct(changes as f64 / trials as f64),
                        fmt_pct(share(survived_inproc, changes)),
                        fmt_pct(share(survived_fresh, changes)),
                    );
                    if changes == 0 {
                        continue;
                    }
                    let (inproc, fresh) = (
                        share(survived_inproc, changes),
                        share(survived_fresh, changes),
                    );
                    match (copies, sigma, delta) {
                        // A true effect far clear of the band reproduces
                        // under both paths at every placement spread: the
                        // verdict rests on the effect, which no placement
                        // draw moves.
                        (_, _, 200.0) => {
                            assert!(inproc >= 0.95, "K={copies} sigma {sigma}: {inproc}");
                            assert!(fresh >= 0.95, "K={copies} sigma {sigma}: {fresh}");
                        },
                        // The unduplicated no-spread cells carry the
                        // single-draw flake rate: the first draw settles
                        // a false change on early-batch noise luck, and
                        // both paths settle it back down at the same low
                        // rate — with no placement axis separating the
                        // paths, the in-process redraw's fresh sampling
                        // carries the same independence the
                        // fresh-process redraw's does. The remaining
                        // single-copy cells (a placement spread without
                        // the sweep's protection) print for comparison:
                        // their gap is the in-process grade's price in
                        // the unguarded regime the duplicated default
                        // exists to avoid.
                        (1, 0.0, 0.0 | 5.0) => {
                            assert!(
                                changes >= 20,
                                "K=1 sigma 0 delta {delta}: only {changes} flakes in {trials} \
                                 trials"
                            );
                            assert!(inproc < 1.0, "K=1 sigma 0 delta {delta}: {inproc}");
                            assert!(fresh < 1.0, "K=1 sigma 0 delta {delta}: {fresh}");
                            assert!(
                                (inproc - fresh).abs() <= SURVIVAL_GAP_TOLERANCE,
                                "K=1 sigma 0 delta {delta}: in-process {inproc} vs fresh {fresh}"
                            );
                        },
                        // A false change verdict of a duplicated draw must
                        // not stand at the skipped confirmation's always:
                        // both paths settle it back down, and the
                        // in-process path's survival approaches the
                        // fresh-process path's within the bounded gap the
                        // shared copy offsets buy in the spread cells.
                        (8, sigma, 0.0) if sigma > 0.0 => {
                            assert!(inproc < 1.0, "sigma {sigma}: {inproc}");
                            assert!(
                                inproc <= fresh + SURVIVAL_GAP_TOLERANCE,
                                "sigma {sigma}: in-process {inproc} vs fresh {fresh}"
                            );
                        },
                        _ => {},
                    }
                }
            }
        }
        eprintln!("confirm-path findings took {:?}", started.elapsed());
    }
}
