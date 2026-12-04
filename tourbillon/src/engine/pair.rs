//! Paired sampling and statistics of the interleaved A/B comparison.

use std::time::{Duration, Instant};

use super::{rusage, stats, time_n, worker::Worker};
use crate::{
    error::Error,
    types::{
        AbOutcome, BenchFn, CompareMode, ComparisonOutcome, InconclusiveReason, MeasureConfig,
        SampleSet, Timer, Verdict,
    },
};

/// One side of a live pair stream.
pub(super) trait SampleClient {
    /// Time one sample of `iters` executions, in ns. `copy` names the
    /// layout copy a copy-cycling draw requests; single-copy clients
    /// ignore it.
    fn sample(&mut self, iters: u64, copy: usize) -> Result<u64, Error>;
    /// Ask the side to exit its serve loop.
    fn finish(&mut self) -> Result<(), Error>;
}

impl SampleClient for Worker {
    fn sample(&mut self, iters: u64, _copy: usize) -> Result<u64, Error> {
        self.run(iters)
    }

    fn finish(&mut self) -> Result<(), Error> {
        self.done()
    }
}

/// All in-process bodies of one arm: one per layout copy for a
/// duplicated pair, a single body otherwise.
struct LocalBodies<'a> {
    bodies: Vec<BenchFn<'a>>,
    timer: Timer,
}

impl SampleClient for LocalBodies<'_> {
    fn sample(&mut self, iters: u64, copy: usize) -> Result<u64, Error> {
        Ok(time_n(self.timer, iters, self.bodies[copy]))
    }

    fn finish(&mut self) -> Result<(), Error> {
        Ok(())
    }
}

/// All workers of one arm of a duplicated confirmation redraw: one
/// worker process per layout copy, each serving its fixed copy (the
/// spawn site selected it); a sample request routes to the worker of
/// the requested copy.
struct WorkerCopies {
    workers: Vec<Worker>,
}

impl SampleClient for WorkerCopies {
    fn sample(&mut self, iters: u64, copy: usize) -> Result<u64, Error> {
        self.workers[copy].run(iters)
    }

    fn finish(&mut self) -> Result<(), Error> {
        for worker in &mut self.workers {
            let _ = worker.done();
        }
        Ok(())
    }
}

/// One collected pair: both sides' sample times for `iters` executions,
/// at the pair's layout copy (copy 0 for an unduplicated pair).
pub(super) struct Pair {
    /// Candidate-side sample, ns.
    pub cand_ns: u64,
    /// Baseline-side sample, ns.
    pub base_ns: u64,
    /// Layout copy the pair measured.
    pub copy: usize,
}

/// Pair stream consumed by the stopping loop: each item is one finished
/// `(candidate, baseline)` pair; `None` ends the stream. The seam keeps
/// the stopping logic testable against synthetic streams while the live
/// implementation only carries worker plumbing.
pub(super) trait PairSource {
    fn next_pair(&mut self) -> Result<Option<Pair>, Error>;
}

/// Live pair stream over two sample clients. The request order alternates
/// every pair (candidate, baseline then baseline, candidate, ...) so order
/// asymmetry cancels over the run. The two sides may
/// run at different iteration counts: each side's `sample` call passes
/// its own count, so asymmetric arms pair without forcing a shared one.
/// A duplicated draw (`copies >= 2`) sweeps the layout placement: pair
/// `i` measures copy `i % copies` of both arms, so the pair loop stays
/// interleaved and drift-cancelled while the address relationship of
/// the two arms sweeps the placement draw.
pub(super) struct AlternatingPairs<A, B> {
    cand: A,
    base: B,
    cand_iters: u64,
    base_iters: u64,
    pair_index: usize,
    copies: usize,
}

impl<A: SampleClient, B: SampleClient> PairSource for AlternatingPairs<A, B> {
    fn next_pair(&mut self) -> Result<Option<Pair>, Error> {
        let copy = self.pair_index % self.copies.max(1);
        let (cand_ns, base_ns) = if self.pair_index % 2 == 0 {
            let c = self.cand.sample(self.cand_iters, copy)?;
            let b = self.base.sample(self.base_iters, copy)?;
            (c, b)
        } else {
            let b = self.base.sample(self.base_iters, copy)?;
            let c = self.cand.sample(self.cand_iters, copy)?;
            (c, b)
        };
        self.pair_index += 1;
        Ok(Some(Pair {
            cand_ns,
            base_ns,
            copy,
        }))
    }
}

/// Pairs collected between stopping checks; the smallest batch for which
/// the t-distribution is defined.
pub(super) const BATCH_PAIRS: usize = 4;

/// Hard cap on pair count, symmetric with solo's sample cap: bounds the
/// loop even when every sample reports zero wall time.
const MAX_PAIRS: usize = 100_000;

/// Tukey trimming on paired diffs engages only above this many pairs:
/// fences on a handful of values are unstable, so short runs use the raw
/// diffs.
const TRIM_MIN_PAIRS: usize = 16;

/// Minimum pairs per layout copy before a placement stop may end a
/// duplicated pair loop: the between-copy variance the stop rests on
/// is read off the copy means, and on a handful of pairs a copy whose
/// values happen to land together away from the other copies reads as
/// spread the converged interval carries for good.
const PLACEMENT_MIN_PAIRS_PER_COPY: usize = 8;

/// Minimum pairs per layout copy before a change verdict at the
/// configured confidence may stop a duplicated pair loop (`copies >= 2`).
/// Below it the only evidence is the first sweep, K single-pair copy
/// diffs pooled into one t-interval with no within-copy variance; at
/// the configured confidence it settled half a point to a point more
/// false changes on quiet draws in simulation than the checks from
/// this floor on, so under this floor a change stops only when
/// [`FIRST_SWEEP_CONFIDENCE`] confirms it (see [`first_sweep_confirms`]).
/// The precision stop, `Unchanged`, the cap, and unduplicated draws are
/// not gated by this.
const MIN_CHANGE_PAIRS_PER_COPY: usize = 2;

/// Confidence a change verdict of the first sweep (one pair per copy)
/// must also clear: the same pairs re-estimated at this level have to
/// yield the same change verdict. A configured confidence stricter than
/// this one is used instead.
const FIRST_SWEEP_CONFIDENCE: f64 = 0.999;

/// Interleaved paired comparison over two live worker children
/// (replay-interleave mode).
///
/// Each side probes its own binary and the pair loop runs at the smaller
/// iteration count. `diff = candidate - baseline` in per-iteration ns:
/// negative means the candidate is faster. The outcome's side labels are
/// empty; the caller fills the identity labels (fingerprint or binary
/// identity). The wall clock for the cap accumulates both sides' sample
/// durations (probe rounds are warm-up and do not count), mirroring the
/// solo seam, so synthetic pair values drive the cap in tests. The
/// stopping loop lives here in the parent — a worker child only serves
/// `probe` and `run` commands at the parent's request — so a raised
/// `min_samples` floor reaches the comparison through this config, never
/// through worker argv: there is no measurement logic in the worker to
/// keep it in sync with.
pub fn compare_live(
    mut a_child: Worker,
    mut b_child: Worker,
    cfg: &MeasureConfig,
) -> Result<ComparisonOutcome, Error> {
    super::validate_cfg(cfg)?;
    a_child.set_label("candidate");
    b_child.set_label("baseline");
    // Same wall-budget derivation as the in-process probe: the worker's
    // search runs it when the samples carry CPU time.
    let wall_budget_ns = super::probe_wall_budget_ns(cfg);
    let a_iters = a_child.probe(cfg.slice_ns, cfg.timer_resolution_ns, wall_budget_ns)?;
    let b_iters = b_child.probe(cfg.slice_ns, cfg.timer_resolution_ns, wall_budget_ns)?;
    // Fixed iteration count shared by both sides for every sample, so
    // paired diffs are comparable (tango's design).
    let iters = a_iters.min(b_iters).max(1);
    let mut pairs = AlternatingPairs {
        cand: a_child,
        base: b_child,
        cand_iters: iters,
        base_iters: iters,
        pair_index: 0,
        copies: 1,
    };
    let outcome = pair_loop(&mut pairs, iters, iters, 1, cfg);
    // Graceful shutdown; the outcome stands even if a side already died,
    // and Drop still kills both children.
    let _ = pairs.cand.finish();
    let _ = pairs.base.finish();
    outcome.map(|stats| ComparisonOutcome {
        a: String::new(),
        b: String::new(),
        baseline_note: None,
        baseline_config_hash: None,
        diff_mean: stats.diff_mean,
        pct: percent(stats.diff_mean, stats.base_mean),
        ci: stats.ci,
        confidence: cfg.confidence,
        verdict: stats.verdict,
        mode: CompareMode::ReplayInterleave,
        inconclusive_reason: stats.inconclusive_reason,
        confirmation: None,
        baseline_config_differs: false,
        pairs: stats.pairs,
        iters,
        a_samples: stats.cand_ns,
        b_samples: stats.base_ns,
    })
}

/// Confirmation-redraw counterpart of [`compare_arms_probed`] over
/// spawned workers: each side holds one
/// worker process per layout copy — a fresh address-space draw per
/// spawn, each serving its fixed copy — and pair `i` measures copy
/// `i % copies` of both arms, so the redraw cycles the same sweep as
/// the duplicated first draw. The workers run at the first draw's
/// iteration counts (`cand_iters`/`base_iters`, the arms' probe results)
/// and do not probe: every worker is primed with one timed execution
/// before the first pair, the priming [`compare_arms_probed`] gives the
/// in-process copies, so a one-time lazy initialization stays outside
/// the measured samples. Returns the
/// pair-shaped outcome so the redraw feeds the same
/// [`ConfirmDraw`](crate::types::ConfirmDraw)
/// machinery; label fields are left empty.
pub fn compare_live_copies(
    mut cand_children: Vec<Worker>,
    mut base_children: Vec<Worker>,
    cand_iters: u64,
    base_iters: u64,
    cfg: &MeasureConfig,
) -> Result<AbOutcome, Error> {
    super::validate_cfg(cfg)?;
    let copies = cand_children.len().min(base_children.len());
    debug_assert_eq!(
        cand_children.len(),
        base_children.len(),
        "both arms carry one worker per copy"
    );
    // One timed execution per worker before any measured sample: the
    // first body call may carry a one-time lazy initialization, which
    // would otherwise read as its copy's steady-state time.
    for (copy, child) in cand_children.iter_mut().enumerate() {
        child.set_label(&format!("candidate/copy{copy}"));
        child.run(1)?;
    }
    for (copy, child) in base_children.iter_mut().enumerate() {
        child.set_label(&format!("baseline/copy{copy}"));
        child.run(1)?;
    }
    let mut pairs = AlternatingPairs {
        cand: WorkerCopies {
            workers: cand_children,
        },
        base: WorkerCopies {
            workers: base_children,
        },
        cand_iters,
        base_iters,
        pair_index: 0,
        copies,
    };
    let stats = pair_loop(&mut pairs, cand_iters, base_iters, copies, cfg)?;
    // Graceful shutdown; the outcome stands even if a side already died,
    // and Drop still kills every child.
    let _ = pairs.cand.finish();
    let _ = pairs.base.finish();
    // Worker rusage is unobservable from the parent, so the worker path
    // reports no kernel share.
    Ok(pair_outcome(
        stats, copies, cand_iters, base_iters, cfg, None,
    ))
}

/// Iterations per sample both arms must probe to before a pair counts
/// as cheap-and-micro: the probe sizes one sample to the slice target,
/// so `iters >= MICRO_ITERS_PER_SAMPLE` means one execution of the arm
/// costs at most an `MICRO_ITERS_PER_SAMPLE`-th of the slice scale. The
/// threshold separates pairs whose per-execution cost is cheap from
/// pairs whose cost sits in the fixed ceremony every draw pays (spawn
/// floors, priming executions, the confirmation redraw).
const MICRO_ITERS_PER_SAMPLE: u64 = 8;

/// Whether a pair's probe results classify it cheap-and-micro: both
/// arms probe to at least `MICRO_ITERS_PER_SAMPLE` iterations per
/// sample, so one execution of either arm costs at most an eighth of
/// the slice scale and a fresh-process redraw's fixed ceremony (worker
/// spawns, priming executions) would dominate the draw's sampling cost.
/// Cheap-and-micro pairs sample at the
/// scaled budget ([`micro_sample_ns`]) and settle their change verdicts
/// through the in-process confirmation redraw; slice-scale draws (one
/// iteration per sample) keep the full-slice samples and the
/// fresh-process confirmation. Explicit knobs (pair spec or CLI) are
/// never adjusted by this classification — the caller owns that
/// resolution.
#[must_use]
pub fn pair_is_micro(cand_iters: u64, base_iters: u64) -> bool {
    cand_iters >= MICRO_ITERS_PER_SAMPLE && base_iters >= MICRO_ITERS_PER_SAMPLE
}

/// Divisor of the per-sample budget of a cheap-and-micro pair
/// ([`pair_is_micro`]): the probe sizes one sample to the slice target
/// whatever the body costs, so a micro arm's sample spans thousands of
/// timer ticks and over-delivers precision by orders of magnitude, and
/// the pair loop's cost is its sampling time. Sampling at a
/// `MICRO_SAMPLE_DIVISOR`-th of the slice ([`micro_sample_ns`]) shrinks
/// the loop, the sweep and the redraw in proportion while one sample
/// stays far above the clock-quantization floor.
pub const MICRO_SAMPLE_DIVISOR: u64 = 8;

/// Minimum duration of one sample of a cheap-and-micro pair's arms: the
/// slice scaled by [`MICRO_SAMPLE_DIVISOR`], raised to the default-slice
/// floor (`slice_floor_ns`, a thousand timer ticks — the quantization
/// budget the default slice keeps) and never above the slice itself,
/// so a coarse clock that pushes the floor past the slice leaves the
/// pair at its probe count.
#[must_use]
pub fn micro_sample_ns(cfg: &MeasureConfig) -> u64 {
    (cfg.slice_ns / MICRO_SAMPLE_DIVISOR)
        .max(super::slice_floor_ns(cfg.timer_resolution_ns))
        .min(cfg.slice_ns)
}

/// Iteration count one arm of a cheap-and-micro pair samples at: the
/// smallest count whose sample lasts at least [`micro_sample_ns`],
/// derived from the arm's full-slice probe count (`probe_iters`
/// executions span the slice). Rounding up keeps every sample at or
/// above the budget: an arm barely over the micro line (eight
/// iterations per slice) runs one execution per sample, and an arm
/// whose budget the clock floor raised runs the correspondingly longer
/// sample.
#[must_use]
pub fn micro_sample_iters(probe_iters: u64, cfg: &MeasureConfig) -> u64 {
    let budget_ns = micro_sample_ns(cfg);
    // u128: a u32-range count times a slice hours wide overflows u64.
    let scaled =
        (u128::from(probe_iters) * u128::from(budget_ns)).div_ceil(u128::from(cfg.slice_ns));
    u64::try_from(scaled).unwrap_or(u64::MAX).max(1)
}

/// Probe one arm body of an in-process pair and return the iteration
/// count its full-slice samples would run at: the same probe as the solo
/// flow, sizing one sample to the slice target, with the probe rounds as
/// the warm-up. The dispatch layer probes each arm once, feeds the
/// results into [`compare_arms_probed`], and classifies the pair's cost
/// from them (see [`pair_is_micro`]); a cheap-and-micro pair scales the
/// counts down to its sample budget ([`micro_sample_iters`]) — the
/// estimate reuses a probe the pair loop needs anyway, so it is free.
/// Under the CPU clock the probe carries a wall budget of the run's
/// `max_time`: CPU-cost sizing cannot see the wall waits a
/// wait-dominated arm spends, so every round request is clamped by the
/// body's observed wall cost.
pub fn probe_arm(f: BenchFn<'_>, cfg: &MeasureConfig) -> u64 {
    super::run_probe(&mut |iters| time_n(cfg.timer, iters, f), cfg)
}

/// Interleaved paired measurement of two pre-probed in-process arms,
/// each optionally duplicated at `copies` layout addresses: `cand` and
/// `base` carry one body per copy (equal lengths), and pair `i` measures
/// copy `i % copies` of both arms, so the draw sweeps the placement fixed
/// at link time while the loop stays interleaved and drift-cancelled.
/// `cand_iters` and `base_iters` are the counts the samples run at: the
/// probe results of the two arms' first copies (see [`probe_arm`]) or,
/// on a cheap-and-micro pair, their scaled sample budget
/// ([`micro_sample_iters`]), so a caller that probed to classify the
/// pair's cost reuses the same warm-up for the measurement instead of
/// probing twice. Every copy is primed once with a single timed
/// execution — the worker redraw gives its workers the same priming —
/// so copies 1..K-1 start steady instead of warming up inside the
/// first sampling batch. A change verdict stops at the first sweep
/// (one pair per copy) only when the same pairs at
/// `FIRST_SWEEP_CONFIDENCE` verdict the same change; from two pairs
/// per copy the configured confidence decides, and the pooled diff
/// interval is the random-effects one over the per-copy means, so the
/// between-copy spread widens it.
/// Label fields are left empty; the dispatch layer fills them.
#[must_use]
pub fn compare_arms_probed(
    mut cand: Vec<BenchFn<'_>>,
    mut base: Vec<BenchFn<'_>>,
    cand_iters: u64,
    base_iters: u64,
    cfg: &MeasureConfig,
) -> AbOutcome {
    // Programmer error: the result type cannot carry the error, and
    // silence would read as a verdict.
    if let Err(err) = super::validate_cfg(cfg) {
        panic!("{err}");
    }
    let copies = cand.len().min(base.len());
    debug_assert_eq!(
        cand.len(),
        base.len(),
        "both arms carry the same copy count"
    );
    // Prime every copy once, like the worker redraw primes its workers:
    // copies 1..K-1 otherwise start cold inside the first sampling
    // batch, and their first pairs carry code-page and branch-state
    // warm-up instead of steady-state time. One execution per copy
    // settles that outside the measured pairs.
    for body in &mut cand {
        time_n(cfg.timer, 1, &mut **body);
    }
    for body in &mut base {
        time_n(cfg.timer, 1, &mut **body);
    }
    // Kernel-time window: the interleaved sampling, after the arm probes
    // (warm-up).
    let usage_before = rusage::Snapshot::take();
    let mut pairs = AlternatingPairs {
        cand: LocalBodies {
            bodies: cand,
            timer: cfg.timer,
        },
        base: LocalBodies {
            bodies: base,
            timer: cfg.timer,
        },
        cand_iters,
        base_iters,
        pair_index: 0,
        copies,
    };
    // In-process pair sampling has no failure mode: the source error path
    // belongs to worker children. An internal invariant may assert.
    let stats = pair_loop(&mut pairs, cand_iters, base_iters, copies, cfg)
        .expect("in-process pairs cannot fail");
    pair_outcome(
        stats,
        copies,
        cand_iters,
        base_iters,
        cfg,
        Some(usage_before),
    )
}

/// Wrap one pair loop's statistics into an [`AbOutcome`]: the loop's
/// settled verdict and stop reason as they stand, the per-copy evidence
/// fields of a duplicated draw, and the kernel-time share over the sampling
/// window.
fn pair_outcome(
    stats: PairStats,
    copies: usize,
    cand_iters: u64,
    base_iters: u64,
    cfg: &MeasureConfig,
    usage_before: Option<rusage::Snapshot>,
) -> AbOutcome {
    let sampled_wall_ns = stats
        .cand_ns
        .iter()
        .chain(&stats.base_ns)
        .fold(0u64, |acc, ns| acc.saturating_add(*ns));
    // The kernel share is a fraction of wall time: the accumulated
    // sample values on wall-clock runs, or the loop's wall window on
    // CPU-clock runs, whose sample values carry CPU time.
    let kernel_base_ns = match cfg.timer {
        Timer::Wall => sampled_wall_ns,
        Timer::Cpu => stats.wall_ns,
    };
    let duplicated = copies >= 2;
    AbOutcome {
        id: String::new(),
        candidate: String::new(),
        baseline: String::new(),
        cand_iters,
        base_iters,
        cand_mean: stats.cand_mean,
        cand_ci: stats.cand_ci,
        diff_mean: stats.diff_mean,
        pct: percent(stats.diff_mean, stats.base_mean),
        ci: stats.ci,
        confidence: cfg.confidence,
        verdict: stats.verdict,
        inconclusive_reason: stats.inconclusive_reason,
        confirmation: None,
        layout_copies: duplicated.then_some(copies),
        copy_pcts: duplicated.then(|| stats.copy_evidence.iter().map(|c| c.pct).collect()),
        copy_pairs: duplicated.then(|| stats.copy_evidence.iter().map(|c| c.pairs).collect()),
        pairs: stats.pairs,
        cand_samples: stats.cand_ns,
        base_samples: stats.base_ns,
        kernel_share: usage_before.and_then(|before| {
            rusage::kernel_share(before, rusage::Snapshot::take(), kernel_base_ns)
        }),
    }
}

/// Cross-session fallback comparison (loaded mode):
/// Welch t-interval on the stored baseline's raw samples against the
/// fresh candidate run's raw samples, per-iteration normalized. No
/// pairing is possible, so cross-session machine drift is not cancelled;
/// every report surface must label the outcome low-confidence
/// (`mode: LoadedCrossSession`).
///
/// `a` is the candidate (fresh) sample set, `b` the baseline; the sign
/// convention matches `compare_live`. `pairs` is the smaller sample
/// count, the comparable volume. The sides may have been measured with
/// different iteration counts; `iters` in the outcome reports the
/// candidate's. Fewer than two samples on either side degenerate the
/// interval to the point difference, which carries no spread evidence
/// and therefore no verdict; an interval overlapping the noise band has
/// no verdict either: there is no further sampling to sharpen it, so
/// both report `Inconclusive`.
#[must_use]
pub fn compare_loaded(a: &SampleSet, b: &SampleSet, cfg: &MeasureConfig) -> ComparisonOutcome {
    // Programmer error: the result type cannot carry the error, and
    // silence would read as a verdict.
    if let Err(err) = super::validate_cfg(cfg) {
        panic!("{err}");
    }
    let per_iter = |set: &SampleSet| {
        let iters = set.iters.max(1) as f64;
        set.ns
            .iter()
            .map(move |&ns| ns as f64 / iters)
            .collect::<Vec<f64>>()
    };
    let mut cand = stats::Welford::new();
    cand.extend(&per_iter(a));
    let mut base = stats::Welford::new();
    base.extend(&per_iter(b));
    let diff_mean = cand.mean() - base.mean();
    let ci = match stats::welch_interval(&cand, &base, cfg.confidence) {
        Ok(w) => (w.lo, w.hi),
        Err(_) => (diff_mean, diff_mean),
    };
    let base_mean = base.mean();
    let threshold = cfg.noise_threshold * base_mean.abs();
    // A degenerate point interval (a single sample on a side, or zero
    // variance) reads as a definite verdict under the CI rule, but the
    // point difference carries no spread evidence. One sample per side
    // stays inconclusive; more samples with a genuinely constant clock
    // are evidence and verdict by sign.
    let verdict = if cand.count() < 2 || base.count() < 2 {
        Verdict::Inconclusive
    } else {
        verdict_from_ci(ci, threshold).unwrap_or(Verdict::Inconclusive)
    };
    ComparisonOutcome {
        a: String::new(),
        b: String::new(),
        baseline_note: None,
        baseline_config_hash: None,
        diff_mean,
        pct: percent(diff_mean, base_mean),
        ci,
        confidence: cfg.confidence,
        verdict,
        mode: CompareMode::LoadedCrossSession,
        // No sequential sampling happened, so no cap can be named; the
        // verdict stands without a stop reason.
        inconclusive_reason: None,
        confirmation: None,
        baseline_config_differs: false,
        pairs: a.ns.len().min(b.ns.len()),
        iters: a.iters,
        // The stored sample sets are the raw data of this mode: the
        // outcome carries them per side, in sample order.
        a_samples: a.ns.clone(),
        b_samples: b.ns.clone(),
    }
}

/// Per-copy evidence of a duplicated draw over the kept pairs: the copy's
/// percent effect relative to its own baseline
/// mean, and its kept pair count. One entry per copy with a kept pair,
/// in copy order.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CopyEvidence {
    pub pct: f64,
    pub pairs: usize,
}

/// One collected pair of a running loop: both sides' raw sample times
/// and their per-iteration values.
#[derive(Debug, Clone, Copy)]
pub(super) struct Collected {
    pub cand_ns: u64,
    pub base_ns: u64,
    /// Per-iteration candidate time, ns.
    pub cand: f64,
    /// Per-iteration baseline time, ns.
    pub base: f64,
    /// Per-iteration diff (candidate minus baseline), ns.
    pub diff: f64,
    /// Layout copy the pair measured.
    pub copy: usize,
}

/// Collected pairs of one loop in pair order, with per-copy diff
/// accumulators over every collected pair: a copy's mean centers the
/// Tukey trim on that copy's own pairs (see [`kept_pairs`]). An
/// unduplicated draw carries one copy.
#[derive(Debug)]
pub(super) struct PairLog {
    pub pairs: Vec<Collected>,
    /// One accumulator per layout copy of the draw.
    pub centers: Vec<stats::Welford>,
}

impl PairLog {
    pub(super) fn new(copies: usize) -> Self {
        PairLog {
            pairs: Vec::new(),
            centers: (0..copies.max(1)).map(|_| stats::Welford::new()).collect(),
        }
    }

    /// Collect one pair: `div_cand`/`div_base` are the sides' iteration
    /// counts the raw samples normalize by.
    pub(super) fn push(&mut self, pair: &Pair, div_cand: f64, div_base: f64) {
        let cand = pair.cand_ns as f64 / div_cand;
        let base = pair.base_ns as f64 / div_base;
        if let Some(center) = self.centers.get_mut(pair.copy) {
            center.push(cand - base);
        }
        self.pairs.push(Collected {
            cand_ns: pair.cand_ns,
            base_ns: pair.base_ns,
            cand,
            base,
            diff: cand - base,
            copy: pair.copy,
        });
    }

    pub(super) fn len(&self) -> usize {
        self.pairs.len()
    }
}

/// Estimate of the paired diffs over a kept set of pairs.
#[derive(Debug)]
pub(super) struct DiffEstimate {
    /// Point estimate: the random-effects pooled mean of the per-copy
    /// means when the draw is duplicated and at least two copies carry
    /// spread, the trimmed pooled mean otherwise.
    pub mean: f64,
    /// t-interval on `mean`, `(lo, hi)`.
    pub ci: (f64, f64),
    /// Half-width the interval converges to as within-copy sampling
    /// error vanishes: `Some` only when the copies demonstrably
    /// disagree (the heterogeneity test at the 0.1% level and
    /// DerSimonian-Laird `tau2 > 0`); `None` when every pair still
    /// shrinks the interval or the copy means agree within their
    /// standard errors.
    pub converged_half: Option<f64>,
    /// Indices of the kept pairs, ascending.
    pub kept: Vec<usize>,
    /// Per-copy evidence over the kept pairs; empty when unduplicated.
    pub copies: Vec<CopyEvidence>,
}

/// Collected result of a sequential pair loop: the shared statistics of
/// both interleaved measurement paths, before the caller wraps them into
/// a `ComparisonOutcome` (worker pairs) or an `AbOutcome` (in-process
/// pairs). `cand_ns`/`base_ns` are the raw wall times per pair.
/// `copy_evidence` carries one entry per measured layout copy of a
/// duplicated draw, in copy order; empty when the
/// draw ran unduplicated. `diff_mean` and `ci` are the kept-set
/// estimate ([`DiffEstimate`]) at the stop.
#[derive(Debug)]
pub(super) struct PairStats {
    pub verdict: Verdict,
    /// Stop reason when `verdict` is `Inconclusive`: `Some(Cap)` when the
    /// sampling cap fired, `Some(Placement)` when the copies' spread
    /// left the interval straddling the noise band with no sampling left
    /// to shrink it (see [`placement_limited`]), `None` otherwise (an
    /// exhausted source has no further sampling to wait for, so the loop
    /// never records the cap for it).
    pub inconclusive_reason: Option<InconclusiveReason>,
    /// Mean per-iteration diff (candidate minus baseline), ns.
    pub diff_mean: f64,
    pub ci: (f64, f64),
    /// Baseline per-iteration mean over the kept pairs (the same kept
    /// set that trims `diff_mean`), ns.
    pub base_mean: f64,
    /// Candidate per-iteration mean over the kept pairs, ns.
    pub cand_mean: f64,
    /// t-interval on `cand_mean`, `(lo, hi)`; the point pair when fewer
    /// than two kept pairs give an interval.
    pub cand_ci: (f64, f64),
    pub pairs: usize,
    pub cand_ns: Vec<u64>,
    pub base_ns: Vec<u64>,
    /// Wall time of the whole loop window, ns: the kernel-share
    /// denominator on CPU-clock runs, whose sample values carry CPU
    /// time.
    pub wall_ns: u64,
    pub copy_evidence: Vec<CopyEvidence>,
}

/// Sequential pair loop over an injected source: collect one batch of
/// pairs, then check the stopping rules
/// against the t-CI on the per-iteration diffs. Each side's sample is
/// normalized by its own iteration count (`cand_iters`/`base_iters`,
/// equal in the worker path, independent for cross-implementation
/// pairs), so asymmetric arms pair per-iteration. On a duplicated draw
/// (`copies >= 2`) the interval is the random-effects one over the
/// per-copy means (see [`estimate`]), so the between-copy spread widens
/// it. Stopping rules:
///
/// 1. Precision reached (CI half-width under the target relative to the baseline mean) or early
///    verdict (CI entirely outside the noise band): stop with the verdict implied by the CI
///    position. On a duplicated draw an early change verdict additionally waits until every copy
///    holds at least `MIN_CHANGE_PAIRS_PER_COPY` pairs, unless the first sweep's change also holds
///    at `FIRST_SWEEP_CONFIDENCE` over the same pairs. An ambiguous CI (overlapping a band edge)
///    stops nothing; the loop samples on until the CI settles or the cap fires — except when the
///    draw is placement-limited (see [`placement_limited`]): the copies disagree, the interval has
///    converged to a width more pairs cannot shrink, and that width still straddles the band, so
///    the loop stops with `Inconclusive` and the stop reason `Placement` once every copy holds
///    `PLACEMENT_MIN_PAIRS_PER_COPY` pairs. The estimate behind the check is recomputed on a
///    doubling pair-count schedule (4, 8, 16, ... pairs), keeping the total analysis cost linear in
///    the pair count. `cfg.min_samples` floors both verdict stops: a draw landing in one mode of a
///    multimodal body settles a misleadingly tight CI on that mode alone, so the caller's floor
///    keeps the loop sampling toward the other modes. The cap is not floored.
/// 2. Hard cap on the accumulated budget, and the pair count capped at `MAX_PAIRS`: stop with
///    `Inconclusive`, never silently pretending confidence. On wall-clock runs the budget counts
///    both sides' sample times plus the parent-side overhead the sample values do not carry (worker
///    RPC round-trips, the checks' own analysis). On CPU-clock runs the sample values carry CPU
///    time, so a parallel wall window over the loop keeps the cap a wall bound on wait-dominated
///    arms.
///
/// A zero baseline mean degenerates the noise band to a point (threshold
/// 0: any CI entirely below or above zero is a verdict) and leaves the
/// precision ratio undefined, so only the early-verdict rule can stop
/// the loop.
pub(super) fn pair_loop(
    src: &mut dyn PairSource,
    cand_iters: u64,
    base_iters: u64,
    copies: usize,
    cfg: &MeasureConfig,
) -> Result<PairStats, Error> {
    let (div_cand, div_base) = (cand_iters.max(1) as f64, base_iters.max(1) as f64);
    // One measured timer tick in per-iteration units: a pair diff
    // normalizes both sides' samples by their own iteration counts, so
    // the coarser side's tick is the largest per-iteration quantization
    // the fences must survive.
    let iqr_floor_ns = cfg.timer_resolution_ns as f64 / cand_iters.min(base_iters).max(1) as f64;
    let mut log = PairLog::new(copies);
    let mut base_acc = stats::Welford::new();
    let mut elapsed_ns = 0u64;
    // Wall window of a CPU-clock run: the sample values carry CPU time,
    // so the accumulated budget caps CPU work; the window keeps the cap
    // a wall bound on the loop for wait-dominated arms. Wall-clock runs
    // budget their own sample values, which already are wall time.
    let wall_started = Instant::now();
    let wall_deadline =
        (cfg.timer == Timer::Cpu).then(|| wall_started + Duration::from_nanos(cfg.max_time_ns));
    // Parent-side wall time the sample values do not carry: worker RPC
    // round-trips and the stopping checks' own analysis. Budgeted like
    // sample time so `--max-time` bounds the whole loop.
    let mut overhead_ns = 0u64;
    // Pair count at the next stopping check (doubling schedule).
    let mut next_check = BATCH_PAIRS;
    let (mut cap_hit, mut placement_hit) = (false, false);
    let verdict = 'stop: loop {
        for _ in 0..BATCH_PAIRS {
            let call = Instant::now();
            let Some(pair) = src.next_pair()? else {
                // Source exhausted: verdict from whatever CI exists.
                break 'stop assess(&log, &base_acc, iqr_floor_ns, cfg)
                    .0
                    .unwrap_or(Verdict::Inconclusive);
            };
            // An in-process source costs exactly its reported samples;
            // worker sources add the RPC round-trip, which the
            // saturating subtraction leaves as the overhead share.
            overhead_ns = overhead_ns.saturating_add(
                (call.elapsed().as_nanos() as u64)
                    .saturating_sub(pair.cand_ns.saturating_add(pair.base_ns)),
            );
            base_acc.push(pair.base_ns as f64 / div_base);
            log.push(&pair, div_cand, div_base);
            elapsed_ns = elapsed_ns
                .saturating_add(pair.cand_ns)
                .saturating_add(pair.base_ns);
        }
        if log.len() >= next_check {
            next_check *= 2;
            let call = Instant::now();
            let (verdict, est, abs_base) = assess(&log, &base_acc, iqr_floor_ns, cfg);
            overhead_ns = overhead_ns.saturating_add(call.elapsed().as_nanos() as u64);
            // The sweep is complete once every copy holds the pairs a
            // layout-based verdict rests on: one for the copy means of
            // any verdict (the sweep is the duplication's whole point),
            // two for a change verdict at the configured confidence,
            // eight for the between-copy spread of a placement stop. A
            // change verdict below its floor settles only under the
            // confirming strict interval, which costs a second estimate
            // and is therefore not asked for once the floor is reached.
            let per_copy = log.len() / copies.max(1);
            let threshold = cfg.noise_threshold * abs_base;
            let change_settled = |v| {
                per_copy >= 1
                    && log.len() >= cfg.min_samples
                    && (per_copy >= MIN_CHANGE_PAIRS_PER_COPY
                        || first_sweep_confirms(&log, iqr_floor_ns, v, threshold, cfg.confidence))
            };
            let half = (est.ci.1 - est.ci.0) / 2.0;
            match verdict {
                Some(v @ (Verdict::Improved | Verdict::Regressed)) if change_settled(v) => {
                    break 'stop v;
                },
                Some(Verdict::Unchanged)
                    if per_copy >= 1
                        && half < cfg.precision * abs_base
                        && log.len() >= cfg.min_samples =>
                {
                    break 'stop Verdict::Unchanged;
                },
                None if per_copy >= PLACEMENT_MIN_PAIRS_PER_COPY
                    && placement_limited(&est, threshold) =>
                {
                    placement_hit = true;
                    break 'stop Verdict::Inconclusive;
                },
                _ => {},
            }
        }
        if elapsed_ns.saturating_add(overhead_ns) > cfg.max_time_ns
            || wall_deadline.is_some_and(|deadline| Instant::now() > deadline)
            || log.len() > MAX_PAIRS
        {
            cap_hit = true;
            break 'stop Verdict::Inconclusive;
        }
    };
    let est = assess(&log, &base_acc, iqr_floor_ns, cfg).1;
    // Trimmed per-arm means over the kept set: the kept
    // pairs that trim the diff also trim the candidate and baseline
    // means, so an outlying pair leaves all three together instead of
    // widening the candidate interval and skewing the percent
    // denominator while the diff was already trimmed.
    let mut cand_kept = stats::Welford::new();
    let mut base_kept = stats::Welford::new();
    for &i in &est.kept {
        let pair = &log.pairs[i];
        cand_kept.push(pair.cand);
        base_kept.push(pair.base);
    }
    let cand_mean = cand_kept.mean();
    let cand_ci = match stats::t_interval(
        cand_mean,
        cand_kept.variance(),
        cand_kept.count(),
        cfg.confidence,
    ) {
        Ok(ci) => ci,
        // Fewer than two kept pairs: the interval is undefined, the
        // point pair stands.
        Err(_) => (cand_mean, cand_mean),
    };
    Ok(PairStats {
        verdict,
        inconclusive_reason: cap_hit
            .then_some(InconclusiveReason::Cap)
            .or(placement_hit.then_some(InconclusiveReason::Placement)),
        diff_mean: est.mean,
        ci: est.ci,
        base_mean: base_kept.mean(),
        cand_mean,
        cand_ci,
        pairs: log.len(),
        cand_ns: log.pairs.iter().map(|p| p.cand_ns).collect(),
        base_ns: log.pairs.iter().map(|p| p.base_ns).collect(),
        wall_ns: wall_started.elapsed().as_nanos() as u64,
        copy_evidence: est.copies,
    })
}

/// Whether the first sweep's change verdict `verdict` may stop the
/// loop: the same kept pairs re-estimated at `FIRST_SWEEP_CONFIDENCE`
/// (or the configured confidence, when stricter) imply the same verdict
/// relative to the noise band `threshold`. Only a check below
/// `MIN_CHANGE_PAIRS_PER_COPY` pairs per copy calls this, so the loop
/// pays the second estimate solely on the first sweep of a change.
fn first_sweep_confirms(
    log: &PairLog,
    iqr_floor_ns: f64,
    verdict: Verdict,
    threshold: f64,
    confidence: f64,
) -> bool {
    let strict = estimate(log, iqr_floor_ns, confidence.max(FIRST_SWEEP_CONFIDENCE));
    verdict_from_ci(strict.ci, threshold) == Some(verdict)
}

/// One stopping check: the kept-set estimate ([`estimate`]) with the
/// verdict its CI implies relative to the noise band, and the absolute
/// baseline per-iteration mean over every collected pair. `iqr_floor_ns`
/// is the measured timer tick scaled to per-iteration units (see
/// [`pair_loop`]).
pub(super) fn assess(
    log: &PairLog,
    base_acc: &stats::Welford,
    iqr_floor_ns: f64,
    cfg: &MeasureConfig,
) -> (Option<Verdict>, DiffEstimate, f64) {
    let est = estimate(log, iqr_floor_ns, cfg.confidence);
    let abs_base = base_acc.mean().abs();
    let threshold = cfg.noise_threshold * abs_base;
    (verdict_from_ci(est.ci, threshold), est, abs_base)
}

/// Kept-set estimate over the collected pairs of `log`: the Tukey trim
/// picks the kept pairs ([`kept_pairs`]) and [`estimate_kept`] pools
/// them. `iqr_floor_ns` is the measured timer tick scaled to
/// per-iteration units.
fn estimate(log: &PairLog, iqr_floor_ns: f64, confidence: f64) -> DiffEstimate {
    let kept = kept_pairs(log, iqr_floor_ns);
    estimate_kept(log, &kept, confidence)
}

/// Indices of the pairs the symmetric Tukey trim keeps, ascending: the
/// kept pairs select the candidate and baseline
/// means too, so the whole reported trio (cand mean, base mean, diff)
/// rests on one kept set. The fences judge each diff's deviation from
/// its own copy's mean over every collected pair of that copy, so they
/// see within-copy outliers only: a copy sitting far from the others is
/// placement spread the pooled interval must carry, and on pooled diffs
/// its pairs would read as a cluster of outliers and vanish. A copy with
/// a single pair carries no within-copy reference and keeps it. An
/// unduplicated draw (one copy) centers on the pooled mean, which the
/// translation-invariant fences reduce to the plain trim on the diffs.
/// Up to `TRIM_MIN_PAIRS` pairs feed the interval; above that the fences
/// trim. `iqr_floor_ns` is the measured timer tick scaled to
/// per-iteration units, so sub-resolution noise on near-constant diffs
/// cannot collapse the fences.
fn kept_pairs(log: &PairLog, iqr_floor_ns: f64) -> Vec<usize> {
    let d = &log.pairs;
    if d.len() <= TRIM_MIN_PAIRS {
        return (0..d.len()).collect();
    }
    let unduplicated = log.centers.len() < 2;
    let pooled = unduplicated.then(|| {
        let mut acc = stats::Welford::new();
        acc.extend(&d.iter().map(|p| p.diff).collect::<Vec<_>>());
        acc.mean()
    });
    let mut centered: Vec<(f64, usize)> = Vec::with_capacity(d.len());
    let mut kept: Vec<usize> = Vec::new();
    for (i, pair) in d.iter().enumerate() {
        let center = pooled.or_else(|| {
            log.centers
                .get(pair.copy)
                .filter(|center| center.count() >= 2)
                .map(stats::Welford::mean)
        });
        match center {
            Some(center) => centered.push((pair.diff - center, i)),
            None => kept.push(i),
        }
    }
    centered.sort_by(|a, b| a.0.total_cmp(&b.0));
    let sorted: Vec<f64> = centered.iter().map(|&(x, _)| x).collect();
    let (lo, hi) = stats::tukey_trim(&sorted, iqr_floor_ns);
    kept.extend(centered[lo..hi].iter().map(|&(_, i)| i));
    kept.sort_unstable();
    kept
}

/// Estimate over the kept pairs. A duplicated draw pools the per-copy
/// means of the kept pairs with the random-effects model: placement
/// perturbs each copy's diff by a fixed offset, so the copy means are
/// the K draws of a sweep and their between-copy spread is the sweep's
/// own standard error about the placement-averaged effect — more pairs
/// shrink each copy's sampling error and never that spread. The
/// per-copy sampling errors come from the within-copy variance pooled
/// over the copies, since every copy runs the same body on the same
/// machine; the pooled mean weights each copy by `1 / (tau2 + se2_k)`
/// and the interval is Student-t on `K - 1` degrees of freedom
/// ([`stats::random_effects_interval`]). `converged_half` reports the
/// width the interval converges to, and only when the copies
/// demonstrably disagree (the heterogeneity test at the 0.1% level): a
/// between-copy variance read off a few pairs per copy is otherwise as
/// likely a sampling fluke, and a converged interval built on it would
/// end agreeing copies as placement-limited. The pool needs
/// one copy with two kept pairs (a within-copy variance) and at least
/// two copies with a kept pair; otherwise, and on an unduplicated draw,
/// the estimate is the trimmed pooled mean with its plain t-interval.
fn estimate_kept(log: &PairLog, kept: &[usize], confidence: f64) -> DiffEstimate {
    let d = &log.pairs;
    let duplicated = log.centers.len() >= 2;
    // Per-copy accumulators over the kept pairs: the diff side feeds the
    // pool, the baseline side the per-copy percent.
    let empty = || stats::Welford::new();
    let mut copy_diff: Vec<stats::Welford> = log.centers.iter().map(|_| empty()).collect();
    let mut copy_base: Vec<stats::Welford> = log.centers.iter().map(|_| empty()).collect();
    let mut pooled = stats::Welford::new();
    for &i in kept {
        let pair = &d[i];
        pooled.push(pair.diff);
        if let (Some(diff), Some(base)) =
            (copy_diff.get_mut(pair.copy), copy_base.get_mut(pair.copy))
        {
            diff.push(pair.diff);
            base.push(pair.base);
        }
    }
    // Pooled within-copy variance: the estimate carries the sweep's
    // K (n_k - 1) degrees of freedom instead of each copy's n_k - 1. A
    // two-pair variance on its own is noise, and per-copy variances
    // would collapse the pooled interval onto whichever copy happened
    // to draw two close pairs.
    let within_ss: f64 = copy_diff.iter().map(stats::Welford::sum_squared_devs).sum();
    let within_dof: u64 = copy_diff
        .iter()
        .map(|acc| acc.count().saturating_sub(1))
        .sum();
    let groups: Vec<stats::GroupMean> = if within_dof >= 1 {
        let within_var = within_ss / within_dof as f64;
        copy_diff
            .iter()
            .filter(|acc| acc.count() >= 1)
            .map(|acc| stats::GroupMean {
                mean: acc.mean(),
                se2: within_var / acc.count() as f64,
            })
            .filter(|group| group.se2 > 0.0)
            .collect()
    } else {
        Vec::new()
    };
    let (mean, ci, converged_half) = match stats::random_effects_interval(&groups, confidence) {
        Ok(re) if duplicated => {
            let converged_half =
                stats::heterogeneous(re.q, groups.len()).then_some(re.t * re.converged_se2.sqrt());
            (re.mean, (re.lo, re.hi), converged_half)
        },
        _ => {
            let mean = pooled.mean();
            // Fewer than two kept diffs: the interval is undefined,
            // report the point estimate; the caller keeps sampling or
            // exits at the cap.
            let ci = stats::t_interval(mean, pooled.variance(), pooled.count(), confidence)
                .unwrap_or((mean, mean));
            (mean, ci, None)
        },
    };
    let copies = if duplicated {
        copy_diff
            .iter()
            .zip(&copy_base)
            .filter(|(diff, _)| diff.count() > 0)
            .map(|(diff, base)| CopyEvidence {
                pct: percent(diff.mean(), base.mean()),
                pairs: diff.count() as usize,
            })
            .collect()
    } else {
        Vec::new()
    };
    DiffEstimate {
        mean,
        ci,
        converged_half,
        kept: kept.to_vec(),
        copies,
    }
}

/// Within-copy share of the pooled variance below which the interval has
/// converged: one more batch halves every copy's sampling error, so at
/// this share it shrinks the half-width by about five percent, and
/// asymptotically toward the between-copy limit that no sampling
/// reaches.
const PLACEMENT_CONVERGED_SHARE: f64 = 0.20;

/// Whether a straddling interval is placement-limited: the copies
/// disagree (`converged_half` set), the interval has converged (its
/// within-copy variance share is under `PLACEMENT_CONVERGED_SHARE`), and
/// the converged interval itself still straddles the noise band. More
/// sampling cannot settle such a draw, so the loop stops with
/// `inconclusive (placement)` instead of running to the cap: a larger
/// budget will not help, the spread is a property of the binary's
/// layout copies.
fn placement_limited(est: &DiffEstimate, threshold: f64) -> bool {
    let Some(h_inf) = est.converged_half else {
        return false;
    };
    let half = (est.ci.1 - est.ci.0) / 2.0;
    h_inf * h_inf >= (1.0 - PLACEMENT_CONVERGED_SHARE) * half * half
        && verdict_from_ci((est.mean - h_inf, est.mean + h_inf), threshold).is_none()
}

/// Verdict implied by the CI position relative to the noise band:
/// entirely below `-threshold` (candidate faster),
/// entirely above `+threshold`, or entirely inside the band. A CI
/// overlapping a band edge settles nothing and returns `None`.
fn verdict_from_ci(ci: (f64, f64), threshold: f64) -> Option<Verdict> {
    if ci.1 < -threshold {
        Some(Verdict::Improved)
    } else if ci.0 > threshold {
        Some(Verdict::Regressed)
    } else if ci.0 >= -threshold && ci.1 <= threshold {
        Some(Verdict::Unchanged)
    } else {
        None
    }
}

/// Percent effect relative to the baseline mean. A zero baseline mean
/// leaves the percent undefined; report 0 alongside the signed diff.
fn percent(diff_mean: f64, base_mean: f64) -> f64 {
    if base_mean == 0.0 { 0.0 } else { diff_mean / base_mean * 100.0 }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)] // test assertions on valid inputs
mod tests {
    use super::*;

    fn cfg(max_time_ns: u64) -> MeasureConfig {
        MeasureConfig {
            slice_ns: 1_000,
            precision: 0.02,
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

    /// Precomputed (candidate, baseline) pair stream. `copies` cycles the
    /// reported copy like the live source does (pair `i` is copy
    /// `i % copies`).
    struct MockSource {
        pairs: Vec<(u64, u64)>,
        pos: usize,
        copies: usize,
    }

    impl MockSource {
        fn new(pairs: Vec<(u64, u64)>) -> Self {
            Self {
                pairs,
                pos: 0,
                copies: 1,
            }
        }

        fn cycling(pairs: Vec<(u64, u64)>, copies: usize) -> Self {
            Self {
                pairs,
                pos: 0,
                copies,
            }
        }
    }

    impl PairSource for MockSource {
        fn next_pair(&mut self) -> Result<Option<Pair>, Error> {
            if self.pos >= self.pairs.len() {
                return Ok(None);
            }
            let (cand_ns, base_ns) = self.pairs[self.pos];
            let copy = self.pos % self.copies.max(1);
            self.pos += 1;
            Ok(Some(Pair {
                cand_ns,
                base_ns,
                copy,
            }))
        }
    }

    /// SampleClient recording the global request order and the requested
    /// copy across both sides.
    struct RecordingClient {
        name: &'static str,
        ns: u64,
        log: std::rc::Rc<std::cell::RefCell<Vec<(&'static str, usize)>>>,
    }

    impl SampleClient for RecordingClient {
        fn sample(&mut self, _iters: u64, copy: usize) -> Result<u64, Error> {
            self.log.borrow_mut().push((self.name, copy));
            Ok(self.ns)
        }

        fn finish(&mut self) -> Result<(), Error> {
            Ok(())
        }
    }

    #[test]
    fn pair_is_micro_requires_both_arms_far_under_the_slice_scale() {
        // The probe sizes one sample to the slice target, so iterations
        // per sample are the slice-relative cost: both arms need at
        // least eight per sample (one execution of either arm at most
        // an eighth of the slice scale); a slice-scale arm (one
        // iteration per sample) never classifies micro, and one
        // expensive arm is enough to keep the pair at today's rigor.
        assert!(pair_is_micro(8, 100_000));
        assert!(!pair_is_micro(7, 100_000));
        assert!(
            !pair_is_micro(1, 100_000),
            "a slice-scale arm keeps the rigor"
        );
        assert!(
            !pair_is_micro(100_000, 1),
            "a slice-scale arm keeps the rigor"
        );
        assert!(!pair_is_micro(1, 1));
    }

    #[test]
    fn micro_sample_budget_is_the_slice_over_the_divisor() {
        // Default slice on a fine clock: a thousand ticks (20 µs) sit far
        // under an eighth of 5 ms, so the budget is exactly slice / 8
        // and the count scales with it — a 5000-iteration arm (1 µs per
        // execution) samples 625 executions, 625 µs per sample.
        let cfg = MeasureConfig {
            slice_ns: 5_000_000,
            timer_resolution_ns: 20,
            ..cfg(u64::MAX)
        };
        assert_eq!(micro_sample_ns(&cfg), 625_000);
        assert_eq!(micro_sample_iters(5_000, &cfg), 625);
        assert_eq!(
            micro_sample_iters(8, &cfg),
            1,
            "an arm barely over the line"
        );
        // Rounding up: the sample never falls under the budget, so nine
        // iterations per slice sample two executions, never one.
        assert_eq!(micro_sample_iters(9, &cfg), 2);
        assert_eq!(micro_sample_iters(6_404, &cfg), 801);
        assert_eq!(
            micro_sample_iters(0, &cfg),
            1,
            "a degenerate probe still samples"
        );
        // An uncalibrated resolution (programmatic callers) leaves the
        // floor at zero.
        let uncalibrated = MeasureConfig {
            timer_resolution_ns: 0,
            ..cfg
        };
        assert_eq!(micro_sample_ns(&uncalibrated), 625_000);
    }

    #[test]
    fn micro_sample_budget_stays_above_the_clock_floor_and_below_the_slice() {
        // Explicit 100 µs slice on a 20 ns clock: an eighth (12.5 µs)
        // sits under the thousand-tick floor (20 µs), so the budget is
        // the floor and the count follows it — eight iterations per slice
        // (12.5 µs each) need two executions to span 20 µs.
        let small = MeasureConfig {
            slice_ns: 100_000,
            timer_resolution_ns: 20,
            ..cfg(u64::MAX)
        };
        assert_eq!(micro_sample_ns(&small), 20_000);
        assert_eq!(micro_sample_iters(8, &small), 2);
        assert_eq!(micro_sample_iters(50, &small), 10);
        assert_eq!(micro_sample_iters(1_000, &small), 200);
        // A coarse clock whose floor exceeds an explicit slice: the
        // budget never grows past the slice, so the pair keeps its full
        // probe count.
        let coarse = MeasureConfig {
            slice_ns: 5_000_000,
            timer_resolution_ns: 200_000,
            ..cfg(u64::MAX)
        };
        assert_eq!(micro_sample_ns(&coarse), 5_000_000);
        assert_eq!(micro_sample_iters(5_000, &coarse), 5_000);
    }

    #[test]
    fn min_samples_floor_holds_both_verdict_stops() {
        // The decisive diff of `early_accept_on_obvious_difference`
        // stops after one batch by default; a floor of 9 holds the
        // change-verdict stop (and the precision stop) until the
        // doubling check at 16 covers it, so a draw landing in one mode
        // of a multimodal body cannot settle on that mode's CI alone.
        let mut src = MockSource::new(vec![(800, 1000); 1000]);
        let floored = MeasureConfig {
            min_samples: 9,
            ..cfg(u64::MAX)
        };
        let out = pair_loop(&mut src, 1, 1, 1, &floored).unwrap();
        assert_eq!(out.verdict, Verdict::Improved);
        assert_eq!(out.pairs, 16, "the change-verdict stop waits for the floor");

        // The precision stop is held too.
        let jitter = [(1001, 1000), (999, 1000), (1002, 1000), (998, 1000)];
        let pairs: Vec<(u64, u64)> = (0..100).map(|i| jitter[i % 4]).collect();
        let mut src = MockSource::new(pairs);
        let out = pair_loop(&mut src, 1, 1, 1, &floored).unwrap();
        assert_eq!(out.verdict, Verdict::Unchanged);
        assert_eq!(out.pairs, 16, "the precision stop waits for the floor");

        // Source exhaustion is not floored: the stream ends before the
        // floor and the verdict falls back to the last CI.
        let mut src = MockSource::new(vec![(800, 1000); 8]);
        let out = pair_loop(&mut src, 1, 1, 1, &floored).unwrap();
        assert_eq!(out.pairs, 8);
        assert_eq!(out.verdict, Verdict::Improved);
    }

    #[test]
    fn early_accept_on_obvious_difference() {
        // Constant -200 ns per-iter diff, noise band 10 ns: the CI is a
        // point below the band, so the early-verdict rule stops after one
        // batch.
        let mut src = MockSource::new(vec![(800, 1000); 1000]);
        let out = pair_loop(&mut src, 1, 1, 1, &cfg(u64::MAX)).unwrap();
        assert_eq!(out.pairs, 4);
        assert_eq!(out.verdict, Verdict::Improved);
        // Raw paired samples, in pair order.
        assert_eq!(out.cand_ns, vec![800; 4]);
        assert_eq!(out.base_ns, vec![1000; 4]);
        // Sign convention: candidate - baseline, negative = faster.
        assert_close(out.diff_mean, -200.0, 1e-12);
        assert_close(percent(out.diff_mean, out.base_mean), -20.0, 1e-12);
        assert!(out.ci.1 < -10.0, "CI {out:?}");
    }

    #[test]
    fn precision_stop_needs_a_tight_ci() {
        // Tiny jitter around a zero diff: the CI lands inside the noise
        // band immediately and meets the precision target, so one batch
        // is enough.
        let mut src = MockSource::new(vec![(1001, 1000), (999, 1000), (1002, 1000), (998, 1000)]);
        let out = pair_loop(&mut src, 1, 1, 1, &cfg(u64::MAX)).unwrap();
        assert_eq!(out.verdict, Verdict::Unchanged);
        assert_eq!(out.pairs, 4);
        assert_close(out.diff_mean, 0.0, 1e-12);
        assert_close(percent(out.diff_mean, out.base_mean), 0.0, 1e-12);
    }

    #[test]
    fn precision_stop_after_multiple_batches() {
        // Noisy first batch leaves the CI straddling the band edge, so
        // the loop samples on until the CI shrinks inside the band and
        // under the precision target.
        let mut pairs = vec![(970, 1000), (1030, 1000), (970, 1000), (1030, 1000)];
        pairs.extend(std::iter::repeat_n((1000, 1000), 96));
        let mut src = MockSource::new(pairs);
        let out = pair_loop(&mut src, 1, 1, 1, &cfg(u64::MAX)).unwrap();
        assert_eq!(out.verdict, Verdict::Unchanged);
        assert_eq!(out.pairs, 16);
        assert_close(out.diff_mean, 0.0, 1e-12);
    }

    #[test]
    fn wall_time_cap_reports_inconclusive() {
        // Alternating +-1000 ns diffs keep the CI ambiguous; 8000 ns of
        // accumulated sample time exceeds the 7999 ns cap after the
        // first batch.
        let mut src = MockSource::new(vec![(0, 1000), (2000, 1000), (0, 1000), (2000, 1000)]);
        let out = pair_loop(&mut src, 1, 1, 1, &cfg(7_999)).unwrap();
        assert_eq!(out.verdict, Verdict::Inconclusive);
        assert_eq!(out.pairs, 4);
        assert_close(out.diff_mean, 0.0, 1e-12);
    }

    #[test]
    fn cap_counts_the_stopping_checks_own_time() {
        // Zero-time pairs under a 10 ns budget: the sampled time alone
        // never reaches the cap, but the checks' own wall time does, so
        // the loop stops after one batch instead of running the source
        // to exhaustion.
        let mut src = MockSource::new(vec![(0, 0); MAX_PAIRS + BATCH_PAIRS]);
        let out = pair_loop(&mut src, 1, 1, 1, &cfg(10)).unwrap();
        assert_eq!(out.verdict, Verdict::Inconclusive);
        assert_eq!(out.inconclusive_reason, Some(InconclusiveReason::Cap));
        assert_eq!(out.pairs, 4);
    }

    #[test]
    fn stopping_checks_recompute_on_a_doubling_schedule() {
        // Alternating +-104 ns diffs tighten under the 2% precision
        // target from 108 pairs, but the doubling schedule holds the
        // next power of two: per-batch re-analysis would stop at 108.
        let pairs: Vec<(u64, u64)> = (0..1000)
            .map(|i| (if i % 2 == 0 { 1104 } else { 896 }, 1000))
            .collect();
        let mut src = MockSource::new(pairs);
        let noisy = MeasureConfig {
            noise_threshold: 0.05,
            min_samples: 0,
            ..cfg(u64::MAX)
        };
        let out = pair_loop(&mut src, 1, 1, 1, &noisy).unwrap();
        assert_eq!(out.verdict, Verdict::Unchanged);
        assert_eq!(out.pairs, 128);
        assert!(out.diff_mean.abs() < 1e-9, "diff_mean {}", out.diff_mean);
    }

    #[test]
    fn pair_count_cap_reports_inconclusive() {
        // Antisymmetric diffs of growing magnitude keep the CI
        // straddling the noise band at every check, and every pair
        // reports time, so only the pair-count cap ends the loop.
        let pairs: Vec<(u64, u64)> = (0..MAX_PAIRS + 2 * BATCH_PAIRS)
            .map(|i| {
                let mag = i64::try_from(100 + (i / 2) % 900).expect("fits i64");
                let diff = if i % 2 == 0 { mag } else { -mag };
                ((1000 + diff) as u64, 1000)
            })
            .collect();
        let mut src = MockSource::new(pairs);
        let narrow_band = MeasureConfig {
            noise_threshold: 0.0005,
            min_samples: 0,
            ..cfg(u64::MAX)
        };
        let out = pair_loop(&mut src, 1, 1, 1, &narrow_band).unwrap();
        assert_eq!(out.verdict, Verdict::Inconclusive);
        assert_eq!(out.inconclusive_reason, Some(InconclusiveReason::Cap));
        assert_eq!(out.pairs, MAX_PAIRS + BATCH_PAIRS);
    }

    /// Pair log over precomputed `(candidate, baseline)` pairs at one
    /// iteration per side, cycling `copies` like the live source.
    fn log_of(pairs: &[(u64, u64)], copies: usize) -> PairLog {
        let mut log = PairLog::new(copies);
        for (i, &(cand_ns, base_ns)) in pairs.iter().enumerate() {
            log.push(
                &Pair {
                    cand_ns,
                    base_ns,
                    copy: i % copies.max(1),
                },
                1.0,
                1.0,
            );
        }
        log
    }

    #[test]
    fn diff_iqr_floor_scales_down_by_the_iteration_count() {
        // 5000 iterations per side on a 20 ns-tick clock: one sample
        // tick is 0.004 ns/iter. A single 5 ns/iter outlier among 32
        // diffs: the scaled floor keeps the fences tight and the outlier
        // is trimmed.
        let mut pairs: Vec<(u64, u64)> = vec![(15_000, 15_000); 32];
        pairs[7] = (15_000 + 5 * 5_000, 15_000);
        let mut log = PairLog::new(1);
        for (cand_ns, base_ns) in pairs {
            log.push(
                &Pair {
                    cand_ns,
                    base_ns,
                    copy: 0,
                },
                5_000.0,
                5_000.0,
            );
        }
        assert_eq!(kept_pairs(&log, 20.0 / 5_000.0).len(), 31);
        let est = estimate(&log, 20.0 / 5_000.0, 0.95);
        assert_close(est.mean, 0.0, 1e-9);
        // The unscaled per-sample tick widens the fences to +-30 ns/iter
        // and keeps the outlier.
        assert_eq!(kept_pairs(&log, 20.0).len(), 32);
    }

    #[test]
    fn pair_loop_scales_the_iqr_floor_by_the_iteration_count() {
        // 5000 iterations per side on a 20 ns-tick clock: per-iteration
        // diffs sit at hundredths of a nanosecond, far below one tick.
        // Two 4x outliers among 32 pairs: with the floor scaled to
        // per-iteration units they are trimmed and the diff mean stays
        // on the inliers; the unscaled tick would widen the fences to
        // +-30 ns/iter and drag the mean to the outliers. A zero noise
        // band keeps the CI straddling, so the loop runs to the source
        // end and the final estimate tells them apart.
        let jitter = [100i64, -100, 0, 0];
        let pairs: Vec<(u64, u64)> = (0..32)
            .map(|i| {
                let cand =
                    if i == 15 || i == 31 { 60_000 } else { (15_000 + jitter[i % 4]) as u64 };
                (cand, 15_000)
            })
            .collect();
        let mut src = MockSource::new(pairs);
        let tick_cfg = MeasureConfig {
            noise_threshold: 0.0,
            min_samples: 0,
            timer_resolution_ns: 20,
            ..cfg(u64::MAX)
        };
        let out = pair_loop(&mut src, 5_000, 5_000, 1, &tick_cfg).unwrap();
        assert_eq!(out.verdict, Verdict::Inconclusive);
        assert_eq!(out.pairs, 32);
        assert!(out.diff_mean.abs() < 1e-9, "diff_mean {}", out.diff_mean);
        assert!(out.ci.1 < 0.01 && out.ci.0 > -0.01, "ci {:?}", out.ci);
    }

    #[test]
    fn asymmetric_iteration_counts_normalize_per_side() {
        // The candidate runs 10 iterations per sample, the baseline 20:
        // equal per-iteration work (1000 ns) must pair to a zero diff
        // despite the different raw sample scales.
        let mut src = MockSource::new(vec![(10_000, 20_000); 1000]);
        let out = pair_loop(&mut src, 10, 20, 1, &cfg(u64::MAX)).unwrap();
        assert_eq!(out.verdict, Verdict::Unchanged);
        assert_close(out.diff_mean, 0.0, 1e-12);
        assert_close(percent(out.diff_mean, out.base_mean), 0.0, 1e-12);
        assert_eq!(out.cand_ns, vec![10_000; 4]);
        assert_eq!(out.base_ns, vec![20_000; 4]);

        // A genuinely slower candidate (1200 vs 1000 ns/iter) regresses
        // even across the asymmetric iteration counts.
        let mut src = MockSource::new(vec![(12_000, 20_000); 1000]);
        let out = pair_loop(&mut src, 10, 20, 1, &cfg(u64::MAX)).unwrap();
        assert_eq!(out.verdict, Verdict::Regressed);
        assert_close(out.diff_mean, 200.0, 1e-12);
        assert_close(percent(out.diff_mean, out.base_mean), 20.0, 1e-12);
    }

    #[test]
    fn exhausted_stream_verdicts_from_last_ci() {
        // The stream ends mid-batch with the CI still straddling the band
        // edge; the verdict falls back to Inconclusive on the last CI.
        let mut src = MockSource::new(vec![
            (970, 1000),
            (1030, 1000),
            (970, 1000),
            (1030, 1000),
            (1000, 1000),
            (1000, 1000),
        ]);
        let out = pair_loop(&mut src, 1, 1, 1, &cfg(u64::MAX)).unwrap();
        assert_eq!(out.pairs, 6);
        assert_eq!(out.verdict, Verdict::Inconclusive);
    }

    #[test]
    fn copy_cycling_sweeps_the_placement_draw_per_pair() {
        use std::{cell::RefCell, rc::Rc};

        // A duplicated draw routes pair i to copy i % copies of both arms,
        // keeping the request order alternating per pair.
        let log = Rc::new(RefCell::new(Vec::new()));
        let pairs = AlternatingPairs {
            cand: RecordingClient {
                name: "A",
                ns: 1000,
                log: Rc::clone(&log),
            },
            base: RecordingClient {
                name: "B",
                ns: 1000,
                log: Rc::clone(&log),
            },
            cand_iters: 1,
            base_iters: 1,
            pair_index: 0,
            copies: 4,
        };
        let mut pairs = pairs;
        for _ in 0..8 {
            pairs.next_pair().unwrap().unwrap();
        }
        assert_eq!(*log.borrow(), [
            ("A", 0),
            ("B", 0),
            ("B", 1),
            ("A", 1),
            ("A", 2),
            ("B", 2),
            ("B", 3),
            ("A", 3),
            ("A", 0),
            ("B", 0),
            ("B", 1),
            ("A", 1),
            ("A", 2),
            ("B", 2),
            ("B", 3),
            ("A", 3),
        ]);
    }

    #[test]
    fn pair_loop_groups_per_copy_evidence() {
        // Eight pairs over four copies: copies 0 and 1 read +10%, copies
        // 2 and 3 read -10%, one pair per copy per sweep. Constant
        // per-copy diffs carry a zero variance, so their intervals
        // degenerate and report `None`.
        let mut src = MockSource::cycling(
            vec![
                (1100, 1000),
                (900, 1000),
                (1100, 1000),
                (900, 1000),
                (1100, 1000),
                (900, 1000),
                (1100, 1000),
                (900, 1000),
            ],
            4,
        );
        let out = pair_loop(&mut src, 1, 1, 4, &cfg(u64::MAX)).unwrap();
        assert_eq!(out.pairs, 8);
        assert_eq!(out.copy_evidence.len(), 4, "one entry per measured copy");
        assert_close(out.copy_evidence[0].pct, 10.0, 1e-12);
        assert_close(out.copy_evidence[1].pct, -10.0, 1e-12);
        assert_close(out.copy_evidence[2].pct, 10.0, 1e-12);
        assert_close(out.copy_evidence[3].pct, -10.0, 1e-12);
        assert_eq!(
            out.copy_evidence
                .iter()
                .map(|c| c.pairs)
                .collect::<Vec<_>>(),
            vec![2, 2, 2, 2],
            "two pairs per copy over two sweeps"
        );
        // Unmeasured copies report no entry: five copies, one batch of
        // four pairs covers copies 0..4 only.
        let mut src = MockSource::cycling(vec![(1000, 1000); 4], 5);
        let out = pair_loop(&mut src, 1, 1, 5, &cfg(u64::MAX)).unwrap();
        assert_eq!(out.copy_evidence.len(), 4, "copy 4 stays unmeasured");
    }

    #[test]
    fn kept_trim_selects_the_whole_reported_trio() {
        // Twenty pairs with one outlying pair (candidate 60x, baseline
        // 2x): the trim on the paired diffs selects the kept set, and
        // the candidate and baseline means rest on the same kept pairs,
        // so the outlier leaves the trio together instead of widening
        // the candidate interval and skewing the percent denominator
        // while the diff was already trimmed. A zero noise band keeps
        // the CI straddling, so the loop runs to the source end and the
        // final estimates tell the kept set apart.
        let jitter = [100i64, -100, 0, 0];
        let mut pairs: Vec<(u64, u64)> = (0..20)
            .map(|i| (1000u64.saturating_add_signed(jitter[i % 4]), 1000))
            .collect();
        pairs[7] = (60_000, 2000);
        let mut src = MockSource::new(pairs);
        let zero_band = MeasureConfig {
            noise_threshold: 0.0,
            min_samples: 0,
            ..cfg(u64::MAX)
        };
        let out = pair_loop(&mut src, 1, 1, 1, &zero_band).unwrap();
        assert_eq!(out.pairs, 20);
        // The kept set excludes the outlier pair on every side.
        assert_close(out.cand_mean, 1000.0, 1e-12);
        assert_close(out.base_mean, 1000.0, 1e-12);
        assert!(out.diff_mean.abs() < 1e-9, "diff_mean {}", out.diff_mean);
        assert!(out.cand_ci.1 - out.cand_ci.0 > 0.0, "kept pairs jitter");
        // At or below the trim threshold every pair is kept, so short
        // runs report raw means.
        let short = log_of(&[(1, 0), (2, 0), (3, 0)], 1);
        assert_eq!(kept_pairs(&short, 0.0), vec![0, 1, 2]);
    }

    #[test]
    fn duplicated_change_verdict_settles_on_the_first_sweep_under_the_strict_interval() {
        // A constant -200 ns diff over four copies: every interval over
        // the first sweep's four copy diffs sits below the band, at
        // 99.9% as at 95%, so the change verdict stops after one batch
        // with one pair per copy. Unduplicated draws keep the one-batch
        // stop as before.
        let mut src = MockSource::cycling(vec![(800, 1000); 8], 4);
        let out = pair_loop(&mut src, 1, 1, 4, &cfg(u64::MAX)).unwrap();
        assert_eq!(out.verdict, Verdict::Improved);
        assert_eq!(out.pairs, 4, "the strict interval confirms the first sweep");
        let per_copy = out
            .copy_evidence
            .iter()
            .map(|c| c.pairs)
            .collect::<Vec<_>>();
        assert_eq!(per_copy, vec![1; 4], "one pair per copy");
        let mut src = MockSource::new(vec![(800, 1000); 8]);
        let plain = pair_loop(&mut src, 1, 1, 1, &cfg(u64::MAX)).unwrap();
        assert_eq!(plain.verdict, Verdict::Improved);
        assert_eq!(
            plain.pairs, 4,
            "an unduplicated draw keeps the one-batch stop"
        );

        // Copy diffs of -30, -20, -25 and -25 ns: the 95% interval over
        // the four diffs clears the -10 ns band edge (half-width
        // t_{0.975, 3} * 4.08 / 2 = 6.5 ns), the 99.9% one straddles it
        // (half-width 26.4 ns), so the first sweep does not stop and
        // the configured confidence decides once every copy holds two
        // pairs.
        let round = [(970, 1000), (980, 1000), (975, 1000), (975, 1000)];
        let pairs: Vec<(u64, u64)> = round.iter().cycle().take(8).copied().collect();
        let mut src = MockSource::cycling(pairs, 4);
        let out = pair_loop(&mut src, 1, 1, 4, &cfg(u64::MAX)).unwrap();
        assert_eq!(out.verdict, Verdict::Improved);
        assert_eq!(
            out.pairs, 8,
            "an unconfirmed first sweep waits for two pairs per copy"
        );
    }

    #[test]
    fn cap_outranks_a_gated_change_verdict() {
        // The same decisive diff with a cap the first batch already
        // exceeds: the gated verdict cannot stop the loop, and the cap
        // fires with one pair per copy.
        let pairs = vec![(0, 1000), (4000, 1000), (0, 1000), (4000, 1000)];
        let mut src = MockSource::cycling(pairs, 4);
        let out = pair_loop(&mut src, 1, 1, 4, &cfg(9_999)).unwrap();
        assert_eq!(out.verdict, Verdict::Inconclusive);
        assert_eq!(out.inconclusive_reason, Some(InconclusiveReason::Cap));
        assert_eq!(out.pairs, 4);
    }

    #[test]
    fn unchanged_and_precision_stops_ignore_the_copy_gate() {
        // The gate belongs to change verdicts only: a precise
        // `Unchanged` stops after one batch even with one pair per copy.
        let pairs = vec![(1001, 1000), (999, 1000), (1002, 1000), (998, 1000)];
        let mut src = MockSource::cycling(pairs, 4);
        let out = pair_loop(&mut src, 1, 1, 4, &cfg(u64::MAX)).unwrap();
        assert_eq!(out.verdict, Verdict::Unchanged);
        assert_eq!(out.pairs, 4);
    }

    #[test]
    fn duplicated_draw_shares_the_wall_time_cap() {
        // The copy sweep shares the draw's cap: the same accumulated
        // sample time that fires the cap for an unduplicated draw fires
        // it for a duplicated one, with one batch of four pairs leaving
        // one pair per copy.
        let mut src =
            MockSource::cycling(vec![(0, 1000), (2000, 1000), (0, 1000), (2000, 1000)], 4);
        let out = pair_loop(&mut src, 1, 1, 4, &cfg(7_999)).unwrap();
        assert_eq!(out.verdict, Verdict::Inconclusive);
        assert_eq!(out.inconclusive_reason, Some(InconclusiveReason::Cap));
        assert_eq!(out.pairs, 4, "the cap fires after one batch, copies or not");
        assert_eq!(out.copy_evidence.len(), 4);
        assert_close(out.copy_evidence[0].pct, -100.0, 1e-12);
        assert_close(out.copy_evidence[1].pct, 100.0, 1e-12);
    }

    /// Pairs for `sweeps` rounds over four copies at a 1000 ns baseline,
    /// alternating the two given patterns per round (`patterns[round %
    /// 2][copy]` is the candidate time), repeated once more so a stop
    /// pre-empts the source.
    fn duplicated_pairs(patterns: [[u64; 4]; 2], sweeps: usize) -> Vec<(u64, u64)> {
        let mut pairs: Vec<(u64, u64)> = (0..sweeps)
            .flat_map(|round| patterns[round % 2].iter().map(|&cand_ns| (cand_ns, 1000)))
            .collect();
        let spare = pairs.clone();
        pairs.extend(spare);
        pairs
    }

    #[test]
    fn duplicated_placement_spread_widens_the_interval_and_stops_placement_limited() {
        // Three copies read about -20%, the fourth about +5%, each with
        // a two-pair jitter: the copy means disagree far beyond their
        // sampling error, so the random-effects interval keeps the
        // between-copy spread around the copy-mean average (-137.5 ns,
        // the far copy's pairs included) instead of collapsing onto the
        // -200 ns a pooled trim would leave, and it straddles the
        // -50 ns band edge: half-width t_{0.975, 3} * sqrt(se2) =
        // 198.9 ns, the copy means' variance over K. More pairs cannot
        // shrink the spread, so once every copy holds the eight pairs
        // the placement stop rests on the loop stops with
        // `inconclusive (placement)` rather than running to the cap.
        let pairs = duplicated_pairs([[790, 795, 1040, 798], [810, 805, 1060, 802]], 8);
        let mut src = MockSource::cycling(pairs, 4);
        let wide = MeasureConfig {
            noise_threshold: 0.05,
            ..cfg(u64::MAX)
        };
        let out = pair_loop(&mut src, 1, 1, 4, &wide).unwrap();
        assert_eq!(out.verdict, Verdict::Inconclusive);
        assert_eq!(out.inconclusive_reason, Some(InconclusiveReason::Placement));
        assert_eq!(
            out.pairs, 32,
            "the placement stop waits for eight pairs per copy"
        );
        assert_close(out.diff_mean, -137.5, 1e-9);
        let half = (out.ci.1 - out.ci.0) / 2.0;
        assert_close(half, 198.9, 1e-3);
        assert!(
            out.ci.0 < -50.0 && out.ci.1 > -50.0,
            "straddles the band: {:?}",
            out.ci
        );
        assert_close(out.copy_evidence[2].pct, 5.0, 1e-9);
    }

    #[test]
    fn duplicated_real_effect_with_placement_spread_settles_changed() {
        // Copies reading -30%, -20%, -25% and -25% of a real -25%
        // effect: the 99.9% interval over the first sweep's four copy
        // diffs straddles the band edge, so the loop samples on, and the
        // spread widens the pooled interval to a 65 ns half-width (the
        // copy means' variance 416.7 over K = 4), still entirely below
        // the -10 ns band edge, so the verdict settles Improved on the
        // placement-averaged effect at the completed two-pair sweep.
        let pairs = duplicated_pairs([[690, 795, 740, 745], [710, 805, 760, 755]], 4);
        let mut src = MockSource::cycling(pairs, 4);
        let out = pair_loop(&mut src, 1, 1, 4, &cfg(u64::MAX)).unwrap();
        assert_eq!(out.verdict, Verdict::Improved);
        assert_eq!(out.inconclusive_reason, None);
        assert_eq!(out.pairs, 8);
        assert_close(out.diff_mean, -250.0, 1e-9);
        let half = (out.ci.1 - out.ci.0) / 2.0;
        assert_close(half, 64.96, 1e-3);
        assert!(out.ci.1 < -10.0, "clears the band: {:?}", out.ci);
        let pcts = out.copy_evidence.iter().map(|c| c.pct).collect::<Vec<_>>();
        assert_close(pcts[0], -30.0, 1e-9);
        assert_close(pcts[1], -20.0, 1e-9);
    }

    #[test]
    fn pair_outcome_assembles_copy_fields() {
        // Deterministic assembly coverage for the duplicated pair path:
        // the AbOutcome carries the per-copy evidence fields of a
        // duplicated draw and the loop's verdict as it stands.
        let copies = [-50.0, -48.0, -51.0, -49.0].map(|pct| CopyEvidence { pct, pairs: 2 });
        let out = pair_outcome(
            PairStats {
                verdict: Verdict::Improved,
                inconclusive_reason: None,
                diff_mean: -495.0,
                ci: (-560.0, -430.0),
                base_mean: 1000.0,
                cand_mean: 505.0,
                cand_ci: (460.0, 540.0),
                pairs: 8,
                cand_ns: vec![5_000; 8],
                base_ns: vec![10_000; 8],
                wall_ns: 0,
                copy_evidence: copies.to_vec(),
            },
            4,
            10,
            20,
            &cfg(u64::MAX),
            None,
        );
        assert_eq!(out.verdict, Verdict::Improved);
        assert_eq!(out.inconclusive_reason, None);
        assert_eq!(out.layout_copies, Some(4));
        assert_eq!(out.copy_pcts, Some(vec![-50.0, -48.0, -51.0, -49.0]));
        assert_eq!(out.copy_pairs, Some(vec![2, 2, 2, 2]));
        assert_eq!(out.cand_iters, 10);
        assert_eq!(out.base_iters, 20);
        assert_close(out.diff_mean, -495.0, 1e-12);
        assert_close(out.pct, -49.5, 1e-12);
        assert_eq!(out.pairs, 8);
        assert_eq!(out.cand_samples, vec![5_000; 8]);
        assert_eq!(out.base_samples, vec![10_000; 8]);
        assert_eq!(out.confirmation, None);
        assert!(out.id.is_empty() && out.candidate.is_empty() && out.baseline.is_empty());
        assert_eq!(out.kernel_share, None, "no rusage window was passed");

        // A placement stop carries its reason into the outcome.
        let out = pair_outcome(
            PairStats {
                verdict: Verdict::Inconclusive,
                inconclusive_reason: Some(InconclusiveReason::Placement),
                diff_mean: -137.95,
                ci: (-260.4, -15.5),
                base_mean: 1000.0,
                cand_mean: 862.05,
                cand_ci: (800.0, 925.0),
                pairs: 8,
                cand_ns: vec![900; 8],
                base_ns: vec![1000; 8],
                wall_ns: 0,
                copy_evidence: copies.to_vec(),
            },
            4,
            1,
            1,
            &cfg(u64::MAX),
            None,
        );
        assert_eq!(out.verdict, Verdict::Inconclusive);
        assert_eq!(out.inconclusive_reason, Some(InconclusiveReason::Placement));

        // An unduplicated draw reports no copy fields.
        let out = pair_outcome(
            PairStats {
                verdict: Verdict::Unchanged,
                inconclusive_reason: None,
                diff_mean: 0.0,
                ci: (-10.0, 10.0),
                base_mean: 1000.0,
                cand_mean: 1000.0,
                cand_ci: (990.0, 1010.0),
                pairs: 4,
                cand_ns: vec![1000; 4],
                base_ns: vec![1000; 4],
                wall_ns: 0,
                copy_evidence: Vec::new(),
            },
            1,
            1,
            1,
            &cfg(u64::MAX),
            None,
        );
        assert_eq!(out.verdict, Verdict::Unchanged);
        assert_eq!(out.layout_copies, None);
        assert_eq!(out.copy_pcts, None);
        assert_eq!(out.copy_pairs, None);
    }

    #[test]
    fn request_order_alternates_per_pair() {
        use std::{cell::RefCell, rc::Rc};

        let log = Rc::new(RefCell::new(Vec::new()));
        let pairs = AlternatingPairs {
            cand: RecordingClient {
                name: "A",
                ns: 1000,
                log: Rc::clone(&log),
            },
            base: RecordingClient {
                name: "B",
                ns: 1000,
                log: Rc::clone(&log),
            },
            cand_iters: 1,
            base_iters: 1,
            pair_index: 0,
            copies: 1,
        };
        let mut pairs = pairs;
        for _ in 0..4 {
            pairs.next_pair().unwrap().unwrap();
        }
        assert_eq!(*log.borrow(), [
            ("A", 0),
            ("B", 0),
            ("B", 0),
            ("A", 0),
            ("A", 0),
            ("B", 0),
            ("B", 0),
            ("A", 0)
        ]);
    }

    #[test]
    #[should_panic(expected = "confidence must be within")]
    fn infallible_compare_entries_panic_on_invalid_configs() {
        // The infallible pair and loaded entry points cannot carry the
        // error, so an invalid knob fails loud with the validated
        // message instead of silently degrading into a verdict.
        let bad = MeasureConfig {
            confidence: 1.5,
            ..cfg(u64::MAX)
        };
        let a = SampleSet {
            iters: 1,
            ns: vec![1000],
        };
        let b = SampleSet {
            iters: 1,
            ns: vec![1000],
        };
        let _ = compare_loaded(&a, &b, &bad);
    }

    #[test]
    fn loaded_matches_hand_computed_welch() {
        // Same datasets as the stats-module Welch test: diff 2.42,
        // se 1.133559, Welch-Satterthwaite df 11.94626. The CI overlaps
        // the 1% noise band, so no verdict is derivable.
        let cand: [f64; 10] = [27.5, 21.0, 19.0, 23.6, 17.0, 17.9, 16.9, 20.1, 21.9, 22.6];
        let base: [f64; 10] = [17.2, 20.8, 19.5, 18.5, 16.4, 17.7, 16.9, 19.3, 19.1, 17.9];
        let a = SampleSet {
            iters: 100,
            ns: cand.iter().map(|&x| (x * 100.0).round() as u64).collect(),
        };
        let b = SampleSet {
            iters: 100,
            ns: base.iter().map(|&x| (x * 100.0).round() as u64).collect(),
        };
        let out = compare_loaded(&a, &b, &cfg(u64::MAX));
        assert_eq!(out.mode, CompareMode::LoadedCrossSession);
        assert_eq!(out.pairs, 10);
        // Loaded mode carries the two input sets' raw samples per side.
        assert_eq!(out.a_samples, a.ns);
        assert_eq!(out.b_samples, b.ns);
        assert_close(out.diff_mean, 2.42, 1e-9);
        let base_mean = base.iter().sum::<f64>() / base.len() as f64;
        assert_close(out.pct, 2.42 / base_mean * 100.0, 1e-9);
        let mut wa = stats::Welford::new();
        wa.extend(&cand);
        let mut wb = stats::Welford::new();
        wb.extend(&base);
        let w = stats::welch_interval(&wa, &wb, 0.95).unwrap();
        assert_close(out.ci.0, w.lo, 1e-9);
        assert_close(out.ci.1, w.hi, 1e-9);
        assert_eq!(out.verdict, Verdict::Inconclusive);
        assert_eq!(out.confidence, 0.95);
    }

    #[test]
    fn loaded_constant_sets_verdicts_by_sign() {
        let b = SampleSet {
            iters: 1,
            ns: vec![1000; 10],
        };
        let slow = SampleSet {
            iters: 1,
            ns: vec![2000; 10],
        };
        let out = compare_loaded(&slow, &b, &cfg(u64::MAX));
        assert_eq!(out.verdict, Verdict::Regressed);
        // Zero variance degenerates the Welch interval to the difference.
        assert_eq!(out.ci, (1000.0, 1000.0));
        assert_close(out.diff_mean, 1000.0, 1e-12);
        assert_close(out.pct, 100.0, 1e-12);

        let fast = SampleSet {
            iters: 1,
            ns: vec![800; 10],
        };
        let out = compare_loaded(&fast, &b, &cfg(u64::MAX));
        assert_eq!(out.verdict, Verdict::Improved);
        assert_close(out.pct, -20.0, 1e-12);

        // pairs is the smaller sample count.
        let few = SampleSet {
            iters: 1,
            ns: vec![800; 4],
        };
        let out = compare_loaded(&few, &b, &cfg(u64::MAX));
        assert_eq!(out.pairs, 4);
    }

    #[test]
    fn loaded_single_sample_sides_stay_inconclusive() {
        // One sample on either side degenerates the interval to the
        // point difference: a point outside the noise band would read
        // as a definite verdict with no spread evidence behind it, so a
        // small-sample loaded comparison stays inconclusive, in both
        // directions.
        let single = SampleSet {
            iters: 1,
            ns: vec![2000],
        };
        let many = SampleSet {
            iters: 1,
            ns: vec![1000; 4],
        };
        let out = compare_loaded(&single, &many, &cfg(u64::MAX));
        assert_eq!(out.verdict, Verdict::Inconclusive);
        let out = compare_loaded(&many, &single, &cfg(u64::MAX));
        assert_eq!(out.verdict, Verdict::Inconclusive);
        // Two or more samples with a constant clock carry spread
        // evidence; zero-variance intervals verdict by sign.
        let steady = SampleSet {
            iters: 1,
            ns: vec![2000; 2],
        };
        let out = compare_loaded(&steady, &many, &cfg(u64::MAX));
        assert_eq!(out.verdict, Verdict::Regressed);
    }

    #[test]
    fn loaded_normalizes_per_iteration() {
        // Sides measured with different iteration counts compare on
        // per-iteration times: 8000/10 vs 20000/20 is 800 vs 1000.
        let a = SampleSet {
            iters: 10,
            ns: vec![8000; 10],
        };
        let b = SampleSet {
            iters: 20,
            ns: vec![20000; 10],
        };
        let out = compare_loaded(&a, &b, &cfg(u64::MAX));
        assert_eq!(out.verdict, Verdict::Improved);
        assert_close(out.diff_mean, -200.0, 1e-12);
        assert_eq!(out.iters, 10);
    }

    #[test]
    fn loaded_zero_baseline_degenerates_band() {
        // A zero baseline mean leaves the percent undefined (reported 0)
        // and the noise band a point: any nonzero diff is significant.
        let b = SampleSet {
            iters: 1,
            ns: vec![0; 10],
        };
        let a = SampleSet {
            iters: 1,
            ns: vec![500; 10],
        };
        let out = compare_loaded(&a, &b, &cfg(u64::MAX));
        assert_eq!(out.verdict, Verdict::Regressed);
        assert_eq!(out.pct, 0.0);
        assert_close(out.diff_mean, 500.0, 1e-12);
    }
}
