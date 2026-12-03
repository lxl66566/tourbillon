//! Paired sampling and statistics of the interleaved A/B comparison
//! (DESIGN section 5).

use std::time::{Duration, Instant};

use super::{confirm::settle_copies, rusage, stats, time_n, worker::Worker};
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
    /// layout copy a copy-cycling draw requests (DESIGN section 5.3);
    /// single-copy clients ignore it.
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
/// duplicated pair (DESIGN section 5.3), a single body otherwise.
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
/// at the pair's layout copy (DESIGN section 5.3; copy 0 for an
/// unduplicated pair).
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
/// asymmetry cancels over the run (DESIGN section 5.2). The two sides may
/// run at different iteration counts: each side's `sample` call passes
/// its own count, so asymmetric arms pair without forcing a shared one.
/// A duplicated draw (`copies >= 2`) sweeps the layout placement: pair
/// `i` measures copy `i % copies` of both arms, so the pair loop stays
/// interleaved and drift-cancelled while the address relationship of
/// the two arms sweeps the placement draw (DESIGN section 5.3).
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
/// the t-distribution is defined (DESIGN section 5.3).
pub(super) const BATCH_PAIRS: usize = 4;

/// Hard cap on pair count, symmetric with solo's sample cap: bounds the
/// loop even when every sample reports zero wall time.
const MAX_PAIRS: usize = 100_000;

/// Tukey trimming on paired diffs engages only above this many pairs:
/// fences on a handful of values are unstable, so short runs use the raw
/// diffs.
const TRIM_MIN_PAIRS: usize = 16;

/// Minimum pairs per layout copy before an early change verdict may
/// stop a duplicated pair loop (`copies >= 2`). A per-copy percent
/// effect built from a single pair is pure jitter, so the loop samples
/// on (one more batch at the default copy count) until every copy holds
/// at least this many pairs. The precision stop, `Unchanged`, the cap,
/// and unduplicated draws are not gated by this.
const MIN_CHANGE_PAIRS_PER_COPY: usize = 2;

/// Interleaved paired comparison over two live worker children (DESIGN
/// sections 5.2-5.3, replay-interleave mode).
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
    let a_iters = a_child.probe(cfg.slice_ns, cfg.timer_resolution_ns)?;
    let b_iters = b_child.probe(cfg.slice_ns, cfg.timer_resolution_ns)?;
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

/// Confirmation-redraw counterpart of [`compare_arms_copies`] over
/// spawned workers (DESIGN sections 5.3 and 5.5): each side holds one
/// worker process per layout copy — a fresh address-space draw per
/// spawn, each serving its fixed copy — and pair `i` measures copy
/// `i % copies` of both arms, so the redraw cycles the same sweep as
/// the duplicated first draw. Every worker probes its own body; a side
/// runs its copies at the smallest count any of its workers probed to,
/// so asymmetric arms keep independent iteration counts. Returns the
/// pair-shaped outcome so the redraw feeds the same [`ConfirmDraw`]
/// machinery; label fields are left empty.
pub fn compare_live_copies(
    mut cand_children: Vec<Worker>,
    mut base_children: Vec<Worker>,
    cfg: &MeasureConfig,
) -> Result<AbOutcome, Error> {
    super::validate_cfg(cfg)?;
    let copies = cand_children.len().min(base_children.len());
    debug_assert_eq!(
        cand_children.len(),
        base_children.len(),
        "both arms carry one worker per copy"
    );
    let probe_side = |children: &mut Vec<Worker>, label: &str| -> Result<u64, Error> {
        let mut iters = u64::MAX;
        for (copy, child) in children.iter_mut().enumerate() {
            child.set_label(&format!("{label}/copy{copy}"));
            // The raw clock granularity: the worker's probe applies the
            // timing clamp itself, so passing an already-clamped floor
            // here would clamp twice on a fine clock.
            iters = iters.min(child.probe(cfg.slice_ns, cfg.timer_resolution_ns)?);
        }
        Ok(iters.max(1))
    };
    let cand_iters = probe_side(&mut cand_children, "candidate")?;
    let base_iters = probe_side(&mut base_children, "baseline")?;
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
    // reports no kernel share (DESIGN section 4.5).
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
/// floors, re-probe rounds, the confirmation redraw).
const MICRO_ITERS_PER_SAMPLE: u64 = 8;

/// Whether a pair's probe results classify it cheap-and-micro: both
/// arms probe to at least `MICRO_ITERS_PER_SAMPLE` iterations per
/// sample, so one execution of either arm costs at most an eighth of
/// the slice scale and the draw's cost sits in the fixed ceremony
/// (spawn floors, re-probe rounds, the confirmation redraw) rather
/// than in the measurement itself. Cheap-and-micro pairs trigger the
/// cost-adaptive pair defaults (unduplicated layout, no confirmation
/// redraw); slice-scale draws (one iteration per sample) always keep
/// today's rigor. Explicit knobs (pair spec or CLI) are never adjusted
/// by this classification — the caller owns that resolution.
#[must_use]
pub fn pair_is_micro(cand_iters: u64, base_iters: u64) -> bool {
    cand_iters >= MICRO_ITERS_PER_SAMPLE && base_iters >= MICRO_ITERS_PER_SAMPLE
}

/// Probe one arm body of an in-process pair and return the iteration
/// count its samples run at: the same probe as the solo flow, sizing one
/// sample to the slice target, with the probe rounds as the warm-up. The
/// dispatch layer probes each arm once, feeds the results into
/// [`compare_arms_probed`], and classifies the pair's cost from them
/// (see [`pair_is_micro`]) — the estimate reuses a probe the pair loop
/// needs anyway, so it is free. Under the CPU clock the probe carries a
/// wall budget of the run's `max_time`: CPU-cost sizing cannot see the
/// wall waits a wait-dominated arm spends, so every round request is
/// clamped by the body's observed wall cost.
pub fn probe_arm(f: BenchFn<'_>, cfg: &MeasureConfig) -> u64 {
    super::run_probe(&mut |iters| time_n(cfg.timer, iters, f), cfg)
}

/// Interleaved paired measurement of two in-process callables (DESIGN
/// section 5.5): the cross-implementation A/B primitive. Both arms probe
/// their own bodies independently, so asymmetric arms run at their own
/// iteration counts; per-pair diffs are per-iteration normalized, so
/// drift cancels exactly as in the worker-based replay interleave. The
/// pair alternates request order per pair and stops under the same
/// sequential rules as a comparison.
///
/// `a` is the candidate and `b` the baseline of the pair; the diff sign
/// convention matches `compare_live` (negative diff means the candidate
/// is faster). Label fields are left empty; the dispatch layer fills the
/// pair and arm ids.
#[must_use]
pub fn compare_arms(a: BenchFn<'_>, b: BenchFn<'_>, cfg: &MeasureConfig) -> AbOutcome {
    compare_arms_copies(vec![a], vec![b], cfg)
}

/// Interleaved paired measurement of two in-process arms, each
/// optionally duplicated at `copies` layout addresses (DESIGN sections
/// 5.3 and 5.5): `cand` and `base` carry one body per copy (equal
/// lengths), and pair `i` measures copy `i % copies` of both arms, so
/// the draw sweeps the placement fixed at link time while the loop
/// stays interleaved and drift-cancelled. The arms probe their first
/// copy independently and then prime every copy once — the worker path
/// probes every copy for the same reason — so copies 1..K-1 start
/// steady instead of warming up inside the first sampling batch; an
/// early change verdict waits until every copy holds at least two
/// pairs, and stands unless a copy's CI excludes the pooled diff
/// behind a tolerance-level percent disagreement. Label fields are
/// left empty; the dispatch layer fills them.
#[must_use]
pub fn compare_arms_copies(
    mut cand: Vec<BenchFn<'_>>,
    mut base: Vec<BenchFn<'_>>,
    cfg: &MeasureConfig,
) -> AbOutcome {
    // The result type cannot carry the error and the caller is
    // programmatic, so an invalid knob is programmer error: fail loud
    // with the validated message instead of silently degrading.
    if let Err(err) = super::validate_cfg(cfg) {
        panic!("{err}");
    }
    let cand_iters = probe_arm(&mut *cand[0], cfg);
    let base_iters = probe_arm(&mut *base[0], cfg);
    compare_arms_probed(cand, base, cand_iters, base_iters, cfg)
}

/// [`compare_arms_copies`] over pre-probed arms: `cand_iters` and
/// `base_iters` are the probe results of the two arms' first copies
/// (see [`probe_arm`]), so a caller that probed to classify the pair's
/// cost reuses the same warm-up for the measurement instead of probing
/// twice. Priming, the pair loop, and the outcome match
/// [`compare_arms_copies`].
#[must_use]
pub fn compare_arms_probed(
    mut cand: Vec<BenchFn<'_>>,
    mut base: Vec<BenchFn<'_>>,
    cand_iters: u64,
    base_iters: u64,
    cfg: &MeasureConfig,
) -> AbOutcome {
    // Programmer error, as in `compare_arms_copies`: the result type
    // cannot carry the error, and silence would read as a verdict.
    if let Err(err) = super::validate_cfg(cfg) {
        panic!("{err}");
    }
    let copies = cand.len().min(base.len());
    debug_assert_eq!(
        cand.len(),
        base.len(),
        "both arms carry the same copy count"
    );
    // Prime every copy once, like the worker path probes every copy:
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
    // (warm-up, DESIGN section 4.5).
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

/// Wrap one pair loop's statistics into an [`AbOutcome`], settling a
/// change verdict against its per-copy evidence (DESIGN section 5.3):
/// a change verdict stands unless a measured copy's percents disagree
/// beyond the confirmation tolerance and its CI excludes the pooled
/// diff, which downgrades it to `Inconclusive` with the stop reason
/// `Placement`.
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
    let (verdict, placement) = settle_copies(stats.verdict, &stats.copy_evidence, stats.diff_mean);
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
        verdict,
        inconclusive_reason: stats.inconclusive_reason.or(placement),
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

/// Cross-session fallback comparison (DESIGN section 5, loaded mode):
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
    // Programmer error, as in `compare_arms_copies`: the result type
    // cannot carry the error, and silence would read as a verdict.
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

/// Per-copy evidence of a duplicated draw (DESIGN section 5.3): the
/// copy's percent effect relative to its own baseline mean, its
/// collected pair count, and the t-CI on its per-iteration diffs. The
/// interval is `None` with fewer than two pairs or zero variance: a
/// single sample or a degenerate interval carries no spread
/// information, so it can never exclude the pooled effect.
#[derive(Debug, Clone, Copy)]
pub struct CopyEvidence {
    pub pct: f64,
    pub pairs: usize,
    pub ci: Option<(f64, f64)>,
}

/// Collected result of a sequential pair loop: the shared statistics of
/// both interleaved measurement paths, before the caller wraps them into
/// a `ComparisonOutcome` (worker pairs) or an `AbOutcome` (in-process
/// pairs). `cand_ns`/`base_ns` are the raw wall times per pair.
/// `copy_evidence` carries one entry per measured layout copy of a
/// duplicated draw (DESIGN section 5.3), in copy order; empty when the
/// draw ran unduplicated.
#[derive(Debug)]
pub(super) struct PairStats {
    pub verdict: Verdict,
    /// Stop reason when `verdict` is `Inconclusive`: `Some(Cap)` when the
    /// sampling cap fired, `None` otherwise (an exhausted source has no
    /// further sampling to wait for, so the loop never records the cap
    /// for it).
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

/// Sequential pair loop over an injected source (DESIGN sections
/// 5.2-5.3): collect one batch of pairs, then check the stopping rules
/// against the t-CI on the per-iteration diffs. Each side's sample is
/// normalized by its own iteration count (`cand_iters`/`base_iters`,
/// equal in the worker path, independent for cross-implementation
/// pairs), so asymmetric arms pair per-iteration. A duplicated draw
/// (`copies >= 2`) additionally groups the diffs per pair copy for the
/// copy-agreement verdict rule. Stopping rules:
///
/// 1. Precision reached (CI half-width under the target relative to the baseline mean) or early
///    verdict (CI entirely outside the noise band): stop with the verdict implied by the CI
///    position. On a duplicated draw an early change verdict additionally waits until every copy
///    holds at least `MIN_CHANGE_PAIRS_PER_COPY` pairs. An ambiguous CI (overlapping a band edge)
///    stops nothing; the loop samples on until the CI settles or the cap fires. The trimmed
///    estimate behind the check is recomputed on a doubling pair-count schedule (4, 8, 16, ...
///    pairs), keeping the total analysis cost linear in the pair count. `cfg.min_samples` floors
///    both verdict stops: a draw landing in one mode of a multimodal body settles a misleadingly
///    tight CI on that mode alone, so the caller's floor keeps the loop sampling toward the other
///    modes. The cap is not floored.
/// 2. Hard cap on the accumulated budget, and the pair count capped at
///    `MAX_PAIRS`: stop with `Inconclusive`, never silently pretending confidence.
///    On wall-clock runs the budget counts both sides' sample times plus the
///    parent-side overhead the sample values do not carry (worker RPC round-trips,
///    the checks' own analysis). On CPU-clock runs the sample values carry CPU
///    time, so a parallel wall window over the loop keeps the cap a wall bound
///    on wait-dominated arms.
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
    let mut d: Vec<f64> = Vec::new();
    let mut a_ns: Vec<u64> = Vec::new();
    let mut b_ns: Vec<u64> = Vec::new();
    let mut base_acc = stats::Welford::new();
    // Per-copy accumulators of a duplicated draw (DESIGN section 5.3):
    // the diff and baseline means of each copy feed the per-copy evidence
    // of the copy-agreement verdict rule; copies with no collected pair
    // report no entry.
    let mut copy_diff = (0..copies)
        .map(|_| stats::Welford::new())
        .collect::<Vec<_>>();
    let mut copy_base = (0..copies)
        .map(|_| stats::Welford::new())
        .collect::<Vec<_>>();
    let mut elapsed_ns = 0u64;
    // Wall window of a CPU-clock run: the sample values carry CPU time,
    // so the accumulated budget caps CPU work; the window keeps the cap
    // a wall bound on the loop for wait-dominated arms. Wall-clock runs
    // budget their own sample values, which already are wall time.
    let wall_started = Instant::now();
    let wall_deadline = (cfg.timer == Timer::Cpu)
        .then(|| wall_started + Duration::from_nanos(cfg.max_time_ns));
    // Parent-side wall time the sample values do not carry: worker RPC
    // round-trips and the stopping checks' own analysis. Budgeted like
    // sample time so `--max-time` bounds the whole loop.
    let mut overhead_ns = 0u64;
    // Pair count at the next stopping check (doubling schedule).
    let mut next_check = BATCH_PAIRS;
    let mut cap_hit = false;
    let verdict = 'stop: loop {
        for _ in 0..BATCH_PAIRS {
            let call = Instant::now();
            let Some(pair) = src.next_pair()? else {
                // Source exhausted: verdict from whatever CI exists.
                break 'stop assess(&d, &base_acc, iqr_floor_ns, cfg)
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
            let diff = pair.cand_ns as f64 / div_cand - pair.base_ns as f64 / div_base;
            d.push(diff);
            a_ns.push(pair.cand_ns);
            b_ns.push(pair.base_ns);
            base_acc.push(pair.base_ns as f64 / div_base);
            if let Some((diff_acc, base_acc)) = copy_diff
                .get_mut(pair.copy)
                .zip(copy_base.get_mut(pair.copy))
            {
                diff_acc.push(diff);
                base_acc.push(pair.base_ns as f64 / div_base);
            }
            elapsed_ns = elapsed_ns
                .saturating_add(pair.cand_ns)
                .saturating_add(pair.base_ns);
        }
        if d.len() >= next_check {
            next_check *= 2;
            let call = Instant::now();
            let (verdict, ci, abs_base) = assess(&d, &base_acc, iqr_floor_ns, cfg);
            overhead_ns = overhead_ns.saturating_add(call.elapsed().as_nanos() as u64);
            match verdict {
                Some(v @ (Verdict::Improved | Verdict::Regressed))
                    if d.len() / copies.max(1) >= MIN_CHANGE_PAIRS_PER_COPY
                        && d.len() >= cfg.min_samples =>
                {
                    break 'stop v;
                },
                Some(Verdict::Unchanged)
                    if (ci.1 - ci.0) / 2.0 < cfg.precision * abs_base
                        && d.len() >= cfg.min_samples =>
                {
                    break 'stop Verdict::Unchanged;
                },
                _ => {},
            }
        }
        if elapsed_ns.saturating_add(overhead_ns) > cfg.max_time_ns
            || wall_deadline.is_some_and(|deadline| Instant::now() > deadline)
            || d.len() > MAX_PAIRS
        {
            cap_hit = true;
            break 'stop Verdict::Inconclusive;
        }
    };
    let (diff_mean, ci) = diff_estimate(&d, cfg.confidence, iqr_floor_ns);
    // Trimmed per-arm means over the kept set (DESIGN 5.3): the kept
    // pairs that trim the diff also trim the candidate and baseline
    // means, so an outlying pair leaves all three together instead of
    // widening the candidate interval and skewing the percent
    // denominator while the diff was already trimmed.
    let kept = kept_by_diff_trim(&d, iqr_floor_ns);
    let mut cand_kept = stats::Welford::new();
    let mut base_kept = stats::Welford::new();
    for &i in &kept {
        cand_kept.push(a_ns[i] as f64 / div_cand);
        base_kept.push(b_ns[i] as f64 / div_base);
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
    let copy_evidence = copy_diff
        .iter()
        .zip(&copy_base)
        .filter(|(diff, _)| diff.count() > 0)
        .map(|(diff, base)| {
            let variance = diff.variance();
            CopyEvidence {
                pct: percent(diff.mean(), base.mean()),
                pairs: diff.count() as usize,
                ci: if variance > 0.0 {
                    stats::t_interval(diff.mean(), variance, diff.count(), cfg.confidence).ok()
                } else {
                    None
                },
            }
        })
        .collect();
    Ok(PairStats {
        verdict,
        inconclusive_reason: cap_hit.then_some(InconclusiveReason::Cap),
        diff_mean,
        ci,
        base_mean: base_kept.mean(),
        cand_mean,
        cand_ci,
        pairs: d.len(),
        cand_ns: a_ns,
        base_ns: b_ns,
        wall_ns: wall_started.elapsed().as_nanos() as u64,
        copy_evidence,
    })
}

/// One stopping check: the (possibly trimmed) point estimate and CI on the
/// paired diffs, the absolute baseline per-iteration mean, and the
/// verdict implied by the CI position relative to the noise band.
/// `iqr_floor_ns` is the measured timer tick scaled to per-iteration
/// units (see [`pair_loop`]).
pub(super) fn assess(
    d: &[f64],
    base_acc: &stats::Welford,
    iqr_floor_ns: f64,
    cfg: &MeasureConfig,
) -> (Option<Verdict>, (f64, f64), f64) {
    let (_, ci) = diff_estimate(d, cfg.confidence, iqr_floor_ns);
    let abs_base = base_acc.mean().abs();
    let threshold = cfg.noise_threshold * abs_base;
    (verdict_from_ci(ci, threshold), ci, abs_base)
}

/// Indices of the pairs kept by the symmetric Tukey trim on the paired
/// diffs (DESIGN section 5.3), sorted by their diff value: the kept
/// pairs select the candidate and baseline means too, so the whole
/// reported trio (cand mean, base mean, diff) rests on one kept set.
/// Up to `TRIM_MIN_PAIRS` raw diffs feed the interval; above that the
/// fences trim. `iqr_floor_ns` is the measured timer tick scaled to
/// per-iteration units, so sub-resolution noise on near-constant diffs
/// cannot collapse the fences.
fn kept_by_diff_trim(d: &[f64], iqr_floor_ns: f64) -> Vec<usize> {
    let mut order: Vec<usize> = (0..d.len()).collect();
    order.sort_by(|&a, &b| d[a].total_cmp(&d[b]));
    if d.len() > TRIM_MIN_PAIRS {
        let sorted: Vec<f64> = order.iter().map(|&i| d[i]).collect();
        let (lo, hi) = stats::tukey_trim(&sorted, iqr_floor_ns);
        order.drain(hi..);
        order.drain(..lo);
    }
    order
}

/// Point estimate and t-CI for the paired diffs over the kept set of
/// [`kept_by_diff_trim`].
fn diff_estimate(d: &[f64], confidence: f64, iqr_floor_ns: f64) -> (f64, (f64, f64)) {
    let kept = kept_by_diff_trim(d, iqr_floor_ns);
    let kept_values: Vec<f64> = kept.iter().map(|&i| d[i]).collect();
    let mut acc = stats::Welford::new();
    acc.extend(&kept_values);
    let mean = acc.mean();
    let ci = match stats::t_interval(mean, acc.variance(), acc.count(), confidence) {
        Ok(ci) => ci,
        // Fewer than two kept diffs: the interval is undefined, report the
        // point estimate; the caller keeps sampling or exits at the cap.
        Err(_) => (mean, mean),
    };
    (mean, ci)
}

/// Verdict implied by the CI position relative to the noise band (DESIGN
/// section 5.3): entirely below `-threshold` (candidate faster),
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
    use std::time::Duration;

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

    /// Busy-spin for `micros` of wall time per call: a body with a real,
    /// scheduler-visible cost, unlike the synthetic pair streams.
    fn spin(micros: u64) -> impl FnMut() {
        move || {
            let deadline = Instant::now() + Duration::from_micros(micros);
            while Instant::now() < deadline {}
            std::hint::black_box(0u64);
        }
    }

    /// Config for the real-spin pair tests: a 1 ms slice fits several
    /// 60/150 µs calls per sample, the 25% noise band tolerates spin
    /// jitter, and the 500 ms cap bounds a loaded machine's stretched
    /// samples.
    fn spin_cfg() -> MeasureConfig {
        MeasureConfig {
            slice_ns: 1_000_000,
            precision: 0.02,
            confidence: 0.95,
            max_time_ns: 500_000_000,
            noise_threshold: 0.25,
            min_samples: 0,
            timer: Timer::Wall,
            timer_resolution_ns: 0,
        }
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

    #[test]
    fn diff_iqr_floor_scales_down_by_the_iteration_count() {
        // 5000 iterations per side on a 20 ns-tick clock: one sample
        // tick is 0.004 ns/iter. A single 5 ns/iter outlier among 32
        // diffs: the scaled floor keeps the fences tight and the outlier
        // is trimmed.
        let mut d = vec![0.0; 32];
        d[7] = 5.0;
        let (mean, ci) = diff_estimate(&d, 0.95, 20.0 / 5_000.0);
        assert_eq!(mean, 0.0);
        assert_eq!(ci, (0.0, 0.0));
        // The unscaled per-sample tick widens the fences to +-30 ns/iter
        // and keeps the outlier.
        let (mean, ci) = diff_estimate(&d, 0.95, 20.0);
        assert_close(mean, 5.0 / 32.0, 1e-12);
        assert_ne!(ci, (0.0, 0.0));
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
    fn compare_arms_probes_and_samples_real_bodies() {
        // Two genuinely different implementations timed for real in
        // this process: the candidate spins ~60 µs per call, the
        // baseline ~150 µs. Verdicts and magnitudes derived from real
        // spin times are load-sensitive: under a loaded CPU the
        // scheduler preempts mid-sample and collapses the measured
        // ratio toward parity, so this test asserts only invariants a
        // loaded machine cannot break, and the verdict arithmetic is
        // covered deterministically by the MockSource and synthetic
        // pair_outcome tests. What only real bodies can cover stays
        // here: the probe sizing batches from wall clock, the
        // interleaved collection, and the outcome's bookkeeping.
        let cand_calls = std::cell::Cell::new(0u64);
        let base_calls = std::cell::Cell::new(0u64);
        let mut cand = {
            let calls = &cand_calls;
            let mut body = spin(60);
            move || {
                calls.set(calls.get() + 1);
                body();
            }
        };
        let mut base = {
            let calls = &base_calls;
            let mut body = spin(150);
            move || {
                calls.set(calls.get() + 1);
                body();
            }
        };
        let out = compare_arms(&mut cand, &mut base, &spin_cfg());
        assert!(
            out.pairs >= BATCH_PAIRS,
            "the loop collects at least one batch: {}",
            out.pairs
        );
        assert_eq!(out.cand_samples.len(), out.pairs);
        assert_eq!(out.base_samples.len(), out.pairs);
        assert!(out.cand_samples.iter().all(|&ns| ns > 0));
        assert!(out.base_samples.iter().all(|&ns| ns > 0));
        // The kept trio rests on one kept set: the outcome carries
        // only the candidate mean and the diff, so the implied baseline
        // mean `cand_mean - diff_mean` feeds the percent, and the two
        // must agree with the reported `pct`.
        let implied_base = out.cand_mean - out.diff_mean;
        assert!(implied_base > 0.0, "implied baseline {implied_base}");
        assert_close(out.pct, out.diff_mean / implied_base * 100.0, 1e-9);
        assert_eq!(out.layout_copies, None, "a plain pair runs unduplicated");
        assert_eq!(out.copy_pcts, None);
        assert_eq!(out.copy_pairs, None);
        assert_eq!(out.id, "", "labels are filled by the dispatch layer");
        assert_eq!(out.candidate, "");
        assert_eq!(out.baseline, "");
        // Every reported pair timed `cand_iters` executions of the
        // candidate body, so the body's call count accounts for all
        // pairs plus the fixed warm-up: one arm prime, the probe's
        // discarded priming call, and at least one probe search round.
        let cand_measured = out.pairs as u64 * out.cand_iters;
        assert!(
            cand_calls.get() >= cand_measured + 3,
            "candidate body ran {} calls for {} pairs x {} iters",
            cand_calls.get(),
            out.pairs,
            out.cand_iters
        );
        let base_measured = out.pairs as u64 * out.base_iters;
        assert!(
            base_calls.get() >= base_measured + 3,
            "baseline body ran {} calls for {} pairs x {} iters",
            base_calls.get(),
            out.pairs,
            out.base_iters
        );
    }

    #[test]
    #[ignore = "spawns four spinner threads per core; run via `cargo test --lib -- --ignored \
                real_body`"]
    fn real_body_pair_tests_hold_under_cpu_spinners() {
        // Gated demonstration of the historical failure mode: scheduler
        // preemption under a full set of CPU spinners lands mid-sample
        // and collapses the measured ratio toward parity, so verdict
        // assertions on real spin bodies used to flip to
        // Unchanged/Inconclusive on loaded machines while quiet
        // machines passed. The real-body tests now assert only
        // load-independent invariants; this run re-executes both under
        // four spinner threads per core to pin that they hold. The
        // barrier holds the tests until every spinner is running, so
        // the load is applied before the first sample.
        use std::{
            sync::{
                Arc, Barrier,
                atomic::{AtomicBool, Ordering},
            },
            thread::available_parallelism,
        };
        let stop = Arc::new(AtomicBool::new(false));
        let cores = available_parallelism().map_or(4, std::num::NonZero::get);
        let ready = Arc::new(Barrier::new(cores * 4 + 1));
        let spinners: Vec<_> = (0..cores * 4)
            .map(|_| {
                let stop = Arc::clone(&stop);
                let ready = Arc::clone(&ready);
                std::thread::spawn(move || {
                    ready.wait();
                    while !stop.load(Ordering::Relaxed) {}
                })
            })
            .collect();
        ready.wait();
        compare_arms_probes_and_samples_real_bodies();
        compare_arms_copies_reports_per_copy_bookkeeping();
        stop.store(true, Ordering::Relaxed);
        for spinner in spinners {
            spinner.join().expect("spinner thread joins");
        }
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
        // keeping the request order alternating per pair (DESIGN 5.3).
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
        assert!(
            out.copy_evidence.iter().all(|c| c.ci.is_none()),
            "constant per-copy diffs carry no interval"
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
        let kept = kept_by_diff_trim(&[1.0, 2.0, 3.0], 0.0);
        assert_eq!(kept, vec![0, 1, 2]);
    }

    #[test]
    fn duplicated_change_verdict_waits_for_two_pairs_per_copy() {
        // A decisive change verdict after one batch leaves one pair per
        // copy under the default copy count; per-copy percents from a
        // single pair are pure jitter, so the loop samples a second
        // batch before stopping. Unduplicated draws keep the one-batch
        // stop.
        let mut src = MockSource::cycling(vec![(800, 1000); 8], 4);
        let out = pair_loop(&mut src, 1, 1, 4, &cfg(u64::MAX)).unwrap();
        assert_eq!(out.verdict, Verdict::Improved);
        assert_eq!(
            out.pairs, 8,
            "the change verdict waits for two pairs per copy"
        );
        let mut src = MockSource::new(vec![(800, 1000); 8]);
        let plain = pair_loop(&mut src, 1, 1, 1, &cfg(u64::MAX)).unwrap();
        assert_eq!(plain.verdict, Verdict::Improved);
        assert_eq!(
            plain.pairs, 4,
            "an unduplicated draw keeps the one-batch stop"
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

    #[test]
    fn duplicated_change_verdict_settles_on_a_copy_ci_excluding_the_pooled_diff() {
        // Three copies read a -20% effect, the fourth reads +5%: when
        // the fourth copy's two-pair interval is tight enough to
        // exclude the pooled -137.5 ns, the sign flip is confirmed and
        // the change verdict downgrades to `inconclusive (placement)`;
        // when its pairs jitter wide enough for the interval to cover
        // the pooled diff, the same sign flip stays unconfirmed noise
        // and the verdict stands.
        let decisive = vec![
            (800, 1000),
            (800, 1000),
            (1045, 1000),
            (800, 1000),
            (800, 1000),
            (800, 1000),
            (1055, 1000),
            (800, 1000),
        ];
        let mut src = MockSource::cycling(decisive, 4);
        let out = pair_loop(&mut src, 1, 1, 4, &cfg(u64::MAX)).unwrap();
        assert_eq!(out.verdict, Verdict::Improved);
        assert_eq!(out.pairs, 8, "two pairs per copy before the verdict stops");
        assert_close(out.diff_mean, -137.5, 1e-12);
        let (verdict, placement) = settle_copies(out.verdict, &out.copy_evidence, out.diff_mean);
        assert_eq!(
            (verdict, placement),
            (Verdict::Inconclusive, Some(InconclusiveReason::Placement))
        );
        // The same layout with copy 2 jittering to 0% and +10%: the mean
        // still reads +5%, but the wide interval covers the pooled
        // effect, so the sign flip stays noise and the verdict stands.
        let noisy = vec![
            (800, 1000),
            (800, 1000),
            (1000, 1000),
            (800, 1000),
            (800, 1000),
            (800, 1000),
            (1100, 1000),
            (800, 1000),
        ];
        let mut src = MockSource::cycling(noisy, 4);
        let out = pair_loop(&mut src, 1, 1, 4, &cfg(u64::MAX)).unwrap();
        assert_eq!(out.verdict, Verdict::Improved);
        let (verdict, placement) = settle_copies(out.verdict, &out.copy_evidence, out.diff_mean);
        assert_eq!((verdict, placement), (Verdict::Improved, None));
    }

    #[test]
    fn pair_outcome_settles_agreement_and_assembles_copy_fields() {
        // Deterministic verdict coverage for the duplicated pair path:
        // the real-body tests assert only load-independent bookkeeping
        // (see `compare_arms_copies_reports_per_copy_bookkeeping`), so
        // the copy-agreement rule and the AbOutcome assembly rest on
        // synthetic pair statistics here. Four agreeing copies keep
        // the change verdict; a copy whose sign-flipped percent is
        // confirmed by its own CI downgrades the pooled verdict to
        // inconclusive (placement) while the copy fields still report
        // the evidence.
        let agreeing = vec![
            CopyEvidence {
                pct: -50.0,
                pairs: 2,
                ci: Some((-55.0, -45.0)),
            },
            CopyEvidence {
                pct: -48.0,
                pairs: 2,
                ci: Some((-52.0, -44.0)),
            },
            CopyEvidence {
                pct: -51.0,
                pairs: 2,
                ci: Some((-56.0, -46.0)),
            },
            CopyEvidence {
                pct: -49.0,
                pairs: 2,
                ci: Some((-53.0, -45.0)),
            },
        ];
        let out = pair_outcome(
            PairStats {
                verdict: Verdict::Improved,
                inconclusive_reason: None,
                diff_mean: -500.0,
                ci: (-560.0, -440.0),
                base_mean: 1000.0,
                cand_mean: 500.0,
                cand_ci: (460.0, 540.0),
                pairs: 8,
                cand_ns: vec![5_000; 8],
                base_ns: vec![10_000; 8],
                wall_ns: 0,
                copy_evidence: agreeing,
            },
            4,
            10,
            20,
            &cfg(u64::MAX),
            None,
        );
        assert_eq!(out.verdict, Verdict::Improved);
        assert_eq!(out.layout_copies, Some(4));
        assert_eq!(out.copy_pcts, Some(vec![-50.0, -48.0, -51.0, -49.0]));
        assert_eq!(out.copy_pairs, Some(vec![2, 2, 2, 2]));
        assert_eq!(out.cand_iters, 10);
        assert_eq!(out.base_iters, 20);
        assert_close(out.diff_mean, -500.0, 1e-12);
        assert_close(out.pct, -50.0, 1e-12);
        assert_eq!(out.pairs, 8);
        assert_eq!(out.cand_samples, vec![5_000; 8]);
        assert_eq!(out.base_samples, vec![10_000; 8]);
        assert_eq!(out.inconclusive_reason, None);
        assert_eq!(out.confirmation, None);
        assert!(out.id.is_empty() && out.candidate.is_empty() && out.baseline.is_empty());
        assert_eq!(out.kernel_share, None, "no rusage window was passed");

        // Copy 2's percent sign flips and its tight two-pair CI
        // excludes the pooled diff, so the pooled change verdict
        // downgrades and names the placement.
        let disagreeing = vec![
            CopyEvidence {
                pct: -20.0,
                pairs: 2,
                ci: Some((-25.0, -15.0)),
            },
            CopyEvidence {
                pct: -20.0,
                pairs: 2,
                ci: Some((-25.0, -15.0)),
            },
            CopyEvidence {
                pct: 5.0,
                pairs: 2,
                ci: Some((4.5, 5.5)),
            },
            CopyEvidence {
                pct: -20.0,
                pairs: 2,
                ci: Some((-25.0, -15.0)),
            },
        ];
        let out = pair_outcome(
            PairStats {
                verdict: Verdict::Improved,
                inconclusive_reason: None,
                diff_mean: -137.5,
                ci: (-200.0, -75.0),
                base_mean: 1000.0,
                cand_mean: 862.5,
                cand_ci: (800.0, 925.0),
                pairs: 8,
                cand_ns: vec![900; 8],
                base_ns: vec![1000; 8],
                wall_ns: 0,
                copy_evidence: disagreeing,
            },
            4,
            1,
            1,
            &cfg(u64::MAX),
            None,
        );
        assert_eq!(out.verdict, Verdict::Inconclusive);
        assert_eq!(out.inconclusive_reason, Some(InconclusiveReason::Placement));
        assert_eq!(out.copy_pcts, Some(vec![-20.0, -20.0, 5.0, -20.0]));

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
    fn compare_arms_copies_reports_per_copy_bookkeeping() {
        // Four layout copies of two genuinely different arms, timed
        // for real in this process. Per-copy sign agreement is a
        // property of the measured ratio, which a loaded machine
        // collapses toward parity, so this test asserts the
        // load-independent plumbing: every collected pair is
        // accounted to a measured copy, and an unduplicated run
        // reports no copy fields. The agreement rule and the verdict
        // it settles rest on the synthetic pair_outcome test and the
        // MockSource copy tests.
        let arms_cfg = spin_cfg();
        let mut cand_bodies: Vec<Box<dyn FnMut()>> = (0..4)
            .map(|_| Box::new(spin(60)) as Box<dyn FnMut()>)
            .collect();
        let mut base_bodies: Vec<Box<dyn FnMut()>> = (0..4)
            .map(|_| Box::new(spin(150)) as Box<dyn FnMut()>)
            .collect();
        let cand = cand_bodies
            .iter_mut()
            .map(|b| &mut **b as BenchFn)
            .collect::<Vec<_>>();
        let base = base_bodies
            .iter_mut()
            .map(|b| &mut **b as BenchFn)
            .collect::<Vec<_>>();
        let out = compare_arms_copies(cand, base, &arms_cfg);
        assert_eq!(out.layout_copies, Some(4));
        let copy_pairs = out
            .copy_pairs
            .expect("a duplicated draw carries per-copy pair counts");
        assert_eq!(
            copy_pairs.len(),
            4,
            "one batch already covers every copy: {copy_pairs:?}"
        );
        assert_eq!(
            copy_pairs.iter().sum::<usize>(),
            out.pairs,
            "every collected pair is accounted to a copy"
        );
        let copy_pcts = out
            .copy_pcts
            .expect("a duplicated draw carries per-copy pcts");
        assert_eq!(copy_pcts.len(), copy_pairs.len());
        assert_eq!(out.cand_samples.len(), out.pairs);
        assert_eq!(out.base_samples.len(), out.pairs);
        let implied_base = out.cand_mean - out.diff_mean;
        assert!(implied_base > 0.0, "implied baseline {implied_base}");
        assert_close(out.pct, out.diff_mean / implied_base * 100.0, 1e-9);
        // An unduplicated draw keeps today's shape: no copy fields.
        let mut cand = spin(60);
        let mut base = spin(150);
        let plain = compare_arms(&mut cand, &mut base, &arms_cfg);
        assert_eq!(plain.layout_copies, None);
        assert_eq!(plain.copy_pcts, None);
        assert_eq!(plain.copy_pairs, None);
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
