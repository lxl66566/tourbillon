//! Shared contract types, frozen during the parallel implementation phase.
//! Interface changes go through the supervisor.

/// Point estimate of the per-iteration time, in nanoseconds.
#[derive(Debug, Clone, PartialEq)]
pub struct Estimate {
    /// Trimmed mean of per-iteration times.
    pub mean: f64,
    /// Median of per-iteration times.
    pub median: f64,
    /// Median absolute deviation scaled by 1.4826 (robust spread signal).
    pub mad: f64,
    /// Lowest raw per-iteration sample, ns. The least-contaminated single
    /// wall-clock number hyperfine reports as its `min` column.
    pub min: f64,
    /// Highest raw per-iteration sample, ns.
    pub max: f64,
    /// Lowest kept sample inside the Tukey fences, ns
    /// (pytest-benchmark's `ld15iqr`): a robust extreme that keeps the
    /// fences instead of deleting data.
    pub fenced_lo: f64,
    /// Highest kept sample inside the Tukey fences, ns (`hd15iqr`).
    pub fenced_hi: f64,
    /// Confidence interval on the mean, `(lo, hi)`.
    pub ci: (f64, f64),
    /// Confidence level in `[0, 1]`.
    pub confidence: f64,
    /// Number of samples removed by Tukey trimming.
    pub trimmed: usize,
}

/// Raw, untrimmed samples. Every sample is `iters` executions of the bench
/// body, so per-iteration time is `ns[i] / iters`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SampleSet {
    /// Fixed iteration count used for every sample.
    pub iters: u64,
    /// Measured wall times, in nanoseconds.
    pub ns: Vec<u64>,
}

/// Result of a solo measurement.
#[derive(Debug, Clone, PartialEq)]
pub struct BenchOutcome {
    pub estimate: Estimate,
    pub samples: SampleSet,
    pub note: Note,
    /// Ratio of the second-half mean to the first-half mean of the raw
    /// samples in collection order: above 1 the bench slowed across the
    /// run (machine drift, a thermal ramp), below 1 it sped up (a warm-up
    /// gap the probe rounds did not absorb). `None` when either half is
    /// empty or the first-half mean is zero, so a degenerate (`too_fast`)
    /// sample set reports no ratio. Informational only: it never gates a
    /// verdict.
    pub halves_ratio: Option<f64>,
    /// Clone share of the per-iteration estimate: the fraction of one
    /// measured iteration spent cloning the shared input, for entries
    /// whose bodies consume a fresh clone per execution.
    /// `None` for entries that do not receive a fresh clone
    /// (by-ref shared input included) and when the estimate is
    /// degenerate (`Note::TooFast`).
    /// Informational only: it never adjusts the estimate.
    pub clone_share: Option<f64>,
    /// Kernel-time share of the sampling's wall time: the fraction this
    /// process spent in kernel mode during the bench's sampling, on
    /// Unix (`getrusage`). The wall quantity the share divides is the
    /// accumulated sample values on wall-clock runs and the sampling
    /// window's wall duration on CPU-clock runs, whose samples carry
    /// CPU time. `None` on other platforms
    /// and when nothing was sampled. A significant share means the measured
    /// clock counted kernel work — page faults, syscalls — not the bench
    /// body. Informational only: it never adjusts the estimate.
    pub kernel_share: Option<f64>,
    /// Provenance: true when this run loaded the outcome from the
    /// fingerprint history instead of measuring it.
    /// The note keeps the original measurement quality (`imprecise`,
    /// `too_fast`), so a quality warning survives a cached render; it is
    /// never persisted — every stored record was measured once.
    pub cached: bool,
}

/// Annotation on a measured benchmark.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Note {
    /// Measured normally.
    None,
    /// Hard cap hit before the target precision was reached.
    Imprecise,
    /// All samples within timer resolution.
    TooFast,
    /// Loaded from history without re-measurement.
    Cached,
}

/// Result of a paired A/B comparison.
#[derive(Debug, Clone, PartialEq)]
pub struct ComparisonOutcome {
    /// Candidate side label (fingerprint hex or binary identity).
    pub a: String,
    /// Baseline side label.
    pub b: String,
    /// Quality note of the stored baseline record (`None` when the
    /// comparison carries no baseline metadata): a baseline that hit
    /// its sampling cap reports `imprecise`, so an archived comparison
    /// shows the quality of both sides, not just the candidate's.
    pub baseline_note: Option<Note>,
    /// Hex of the measurement config the baseline was measured under
    /// (`None` when unknown): a mismatch with the candidate's own
    /// config hash means the reported delta mixes two measurement
    /// budgets. Informational raw field — nothing gates on it.
    pub baseline_config_hash: Option<String>,
    /// Mean per-iteration difference (candidate minus baseline), in ns.
    pub diff_mean: f64,
    /// Percent effect relative to the baseline mean.
    pub pct: f64,
    /// Confidence interval on `diff_mean`, `(lo, hi)`.
    pub ci: (f64, f64),
    /// Confidence level in `[0, 1]`.
    pub confidence: f64,
    pub verdict: Verdict,
    pub mode: CompareMode,
    /// Stop reason when `verdict` is `Inconclusive`:
    /// the sampling cap, or the layout confirmation downgrade. `None`
    /// when no reason was recorded (a verdict other than `Inconclusive`,
    /// or a degenerate interval with no further sampling).
    pub inconclusive_reason: Option<InconclusiveReason>,
    /// Record of the layout confirmation draw:
    /// `None` when no confirmation was attempted (the first verdict was
    /// not a change verdict).
    pub confirmation: Option<Confirmation>,
    /// The baseline run's `config_hash` differs from the current run's:
    /// the pairing crossed measurement configs (e.g. a different
    /// `--max-time`). Informational — the verdict stands — but the
    /// mixed-config fact must stay visible in the table, the run
    /// document, and the persisted comparison record, so the delta is
    /// not read as an apples-to-apples one.
    pub baseline_config_differs: bool,
    /// Number of collected pairs.
    pub pairs: usize,
    /// Fixed iteration count shared by both sides.
    pub iters: u64,
    /// Raw candidate-side wall time per pair, in ns, in pair order.
    /// Loaded-mode outcomes carry the candidate's raw sample array.
    pub a_samples: Vec<u64>,
    /// Raw baseline-side wall time per pair, in ns, in pair order.
    /// Loaded-mode outcomes carry the baseline's raw sample array.
    pub b_samples: Vec<u64>,
}

/// One measured bench of a run: its identity, outcome, and its
/// comparison against the stored baseline when the run compared.
#[derive(Debug, Clone, PartialEq)]
pub struct BenchRow {
    pub meta: BenchMeta,
    pub outcome: BenchOutcome,
    pub comparison: Option<ComparisonOutcome>,
}

/// A verdict-bearing record of a comparison or A/B pair whose change
/// verdict the confirmation settles.
pub(crate) trait Settleable {
    /// The first-draw verdict and percent effect.
    fn first_draw(&self) -> (Verdict, f64);
    /// The slots the settlement writes: the settled verdict, the
    /// confirmation record, and the inconclusive reason.
    fn settle_slots(
        &mut self,
    ) -> (
        &mut Verdict,
        &mut Option<Confirmation>,
        &mut Option<InconclusiveReason>,
    );
}

impl Settleable for ComparisonOutcome {
    fn first_draw(&self) -> (Verdict, f64) {
        (self.verdict, self.pct)
    }

    fn settle_slots(
        &mut self,
    ) -> (
        &mut Verdict,
        &mut Option<Confirmation>,
        &mut Option<InconclusiveReason>,
    ) {
        (
            &mut self.verdict,
            &mut self.confirmation,
            &mut self.inconclusive_reason,
        )
    }
}

impl Settleable for AbOutcome {
    fn first_draw(&self) -> (Verdict, f64) {
        (self.verdict, self.pct)
    }

    fn settle_slots(
        &mut self,
    ) -> (
        &mut Verdict,
        &mut Option<Confirmation>,
        &mut Option<InconclusiveReason>,
    ) {
        (
            &mut self.verdict,
            &mut self.confirmation,
            &mut self.inconclusive_reason,
        )
    }
}

/// Comparison verdict, derived from the reported CI position.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Improved,
    Regressed,
    Unchanged,
    Inconclusive,
}

/// Why a comparison stopped at [`Verdict::Inconclusive`].
/// The three call for different actions: a larger budget can help
/// the cap, never an unconfirmed or placement-disagreement draw.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InconclusiveReason {
    /// The sampling cap fired before the CI left the noise band.
    Cap,
    /// A change verdict was downgraded: the confirmation draw did not
    /// reproduce it.
    Unconfirmed,
    /// A change verdict was downgraded: the per-copy layout effects of
    /// a duplicated A/B pair disagreed.
    Placement,
}

/// One confirmation draw's reply: the re-measurement's verdict and the
/// fields the magnitude check compares.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ConfirmDraw {
    pub verdict: Verdict,
    /// Percent effect of the draw.
    pub pct: f64,
    /// t-interval on the draw's diff, `(lo, hi)`.
    pub ci: (f64, f64),
}

impl From<&ComparisonOutcome> for ConfirmDraw {
    fn from(outcome: &ComparisonOutcome) -> Self {
        Self {
            verdict: outcome.verdict,
            pct: outcome.pct,
            ci: outcome.ci,
        }
    }
}

impl From<&AbOutcome> for ConfirmDraw {
    fn from(outcome: &AbOutcome) -> Self {
        Self {
            verdict: outcome.verdict,
            pct: outcome.pct,
            ci: outcome.ci,
        }
    }
}

/// Which execution path a confirmation redraw takes, decided by the
/// cost-adaptive resolution: the record's grade depends on it (see
/// [`Confirmation`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfirmPath {
    /// The redraw spawns fresh worker processes: each draw adds an
    /// address-space placement resample (ASLR page offset, initial stack
    /// layout) on top of the compiled copy sweep, and its spawn cost
    /// counts against the confirmation budget. The settled record is
    /// graded plain [`Confirmation::Confirmed`] /
    /// [`Confirmation::Unconfirmed`].
    FreshProcess,
    /// The redraw reruns the pair loop in this process over freshly
    /// built bodies of the same compiled layout copies: the cost is the
    /// sampling alone, and the draw resamples measurement noise and
    /// drift but never the process-level placement a fresh worker draw
    /// adds. The settled record carries the in-process grade
    /// ([`Confirmation::ConfirmedInProcess`] /
    /// [`Confirmation::UnconfirmedInProcess`]), distinct from a
    /// fresh-process confirmation.
    InProcess,
}

/// Record of the layout confirmation draw on a comparison or A/B pair
/// outcome: what happened when the change verdict
/// was re-measured.
#[derive(Debug, Clone, PartialEq)]
pub enum Confirmation {
    /// Every redraw reproduced the verdict and its magnitude; the
    /// first-draw verdict stands. `second_pct`/`second_ci` describe the
    /// last draw; `draws` lists every redraw in order.
    Confirmed {
        second_pct: f64,
        second_ci: (f64, f64),
        draws: Vec<ConfirmDraw>,
    },
    /// Same outcome as [`Confirmation::Confirmed`] on a redraw that ran
    /// in-process ([`ConfirmPath::InProcess`]): every redraw reproduced
    /// the verdict and its magnitude over freshly sampled pairs of the
    /// same compiled layout copies, so the verdict holds against
    /// measurement noise and drift. The evidence grade differs from a
    /// fresh-process confirmation: a fresh worker draw additionally
    /// resamples the process-level placement, an axis this record does
    /// not check, and every report surface names the grade.
    ConfirmedInProcess {
        second_pct: f64,
        second_ci: (f64, f64),
        draws: Vec<ConfirmDraw>,
    },
    /// A redraw disagreed; the verdict was downgraded to `Inconclusive`
    /// with reason [`InconclusiveReason::Unconfirmed`].
    /// `second_*` describe the first disagreeing draw; `draws` lists
    /// the redraws up to and including it.
    Unconfirmed {
        second_verdict: Verdict,
        second_pct: f64,
        second_ci: (f64, f64),
        draws: Vec<ConfirmDraw>,
    },
    /// Same outcome as [`Confirmation::Unconfirmed`] on a redraw that ran
    /// in-process ([`ConfirmPath::InProcess`]): the first in-process
    /// redraw disagreed, and the downgraded verdict records that the
    /// disagreement was settled without a fresh-process draw.
    UnconfirmedInProcess {
        second_verdict: Verdict,
        second_pct: f64,
        second_ci: (f64, f64),
        draws: Vec<ConfirmDraw>,
    },
    /// A redraw failed (spawn, protocol, worker crash); the failure is
    /// environmental, so the single-draw verdict stands, under a
    /// stderr warning. `draws` lists the redraws that completed before
    /// the failure.
    Failed {
        reason: String,
        draws: Vec<ConfirmDraw>,
    },
    /// The draws would cost more than the confirmation budget; the
    /// single-draw verdict stands.
    Skipped,
    /// A confirmation the cost-adaptive resolution skipped: the pair's
    /// probes classified it cheap-and-micro, so the redraw's fixed
    /// ceremony (process spawns, priming executions) would dominate the
    /// measurement. The single-draw change verdict stands at a lower
    /// rigor level, which the report names. Distinct from an explicit
    /// `--confirm-draws 0`: that is the caller's choice, this one is the
    /// harness's.
    SkippedForCost,
}

/// How a comparison was executed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompareMode {
    /// Both sides executed interleaved in the same seconds (primary path).
    ReplayInterleave,
    /// Stored raw samples against a fresh run; labeled low-confidence.
    LoadedCrossSession,
}

/// Result of an interleaved A/B measurement of two implementations in
/// one process. Unlike [`ComparisonOutcome`], the
/// two sides run at independent per-arm iteration counts, so the raw
/// samples are normalized by their own arm's count.
#[derive(Debug, Clone, PartialEq)]
pub struct AbOutcome {
    /// A/B pair id; filled by the dispatch layer.
    pub id: String,
    /// Candidate arm bench id; filled by the dispatch layer.
    pub candidate: String,
    /// Baseline arm bench id; filled by the dispatch layer.
    pub baseline: String,
    /// Fixed iteration count of the candidate arm's samples.
    pub cand_iters: u64,
    /// Fixed iteration count of the baseline arm's samples.
    pub base_iters: u64,
    /// Candidate per-iteration mean over the interleaved samples, ns.
    pub cand_mean: f64,
    /// t-interval on `cand_mean`, `(lo, hi)`.
    pub cand_ci: (f64, f64),
    /// Mean per-iteration difference (candidate minus baseline), in ns.
    pub diff_mean: f64,
    /// Percent effect relative to the baseline mean.
    pub pct: f64,
    /// Confidence interval on `diff_mean`, `(lo, hi)`.
    pub ci: (f64, f64),
    /// Confidence level in `[0, 1]`.
    pub confidence: f64,
    pub verdict: Verdict,
    /// Stop reason when `verdict` is `Inconclusive`; same meaning as on
    /// [`ComparisonOutcome`].
    pub inconclusive_reason: Option<InconclusiveReason>,
    /// Record of the layout confirmation draw; same meaning as on
    /// [`ComparisonOutcome`].
    pub confirmation: Option<Confirmation>,
    /// Number of layout copies the pair ran each arm at:
    /// `Some(copies)` for a duplicated draw, `None` when the pair
    /// ran unduplicated.
    pub layout_copies: Option<usize>,
    /// Per-copy percent effects of a duplicated draw, one entry per
    /// measured copy, in copy order (a copy with no collected pair has
    /// no entry); `None` when the pair ran unduplicated.
    pub copy_pcts: Option<Vec<f64>>,
    /// Per-copy pair counts of a duplicated draw, one entry per measured
    /// copy, in copy order, aligned with `copy_pcts`; `None` when the
    /// pair ran unduplicated.
    pub copy_pairs: Option<Vec<usize>>,
    /// Number of collected pairs.
    pub pairs: usize,
    /// Raw candidate-side wall time per pair, in ns, in pair order.
    pub cand_samples: Vec<u64>,
    /// Raw baseline-side wall time per pair, in ns, in pair order.
    pub base_samples: Vec<u64>,
    /// Kernel-time share of the pair's sampling wall time, measured
    /// around the whole interleaved pair measurement (`getrusage`);
    /// `None` on non-Unix platforms.
    pub kernel_share: Option<f64>,
}

/// Which clock the timing loop reads. `Wall` is the monotonic wall
/// clock (`Instant`, QPC / CLOCK_MONOTONIC / mach_absolute_time);
/// `Cpu` is the measuring thread's CPU time
/// (CLOCK_THREAD_CPUTIME_ID), separating CPU work from wall waits
/// (scheduler preemption, page faults, lock sleeps) at the cost of
/// excluding them from the estimate. The choice changes what the
/// numbers mean, so it is a measurement-affecting knob hashed into
/// `config_hash`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Timer {
    /// Monotonic wall clock; the default and the historical behavior.
    #[default]
    Wall,
    /// Measuring thread's CPU time (Unix only).
    Cpu,
}

impl Timer {
    /// Wire/JSON name.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Wall => "wall",
            Self::Cpu => "cpu",
        }
    }

    /// Parse a wire/JSON name.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "wall" => Some(Self::Wall),
            "cpu" => Some(Self::Cpu),
            _ => None,
        }
    }
}

/// Measurement-affecting knobs plus the measured clock granularity.
/// The knobs (slice, precision, confidence, max-time, noise threshold,
/// min-samples, and the timer choice) are hashed into `config_hash`;
/// analysis-only knobs (color, verbosity, output paths) are excluded.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MeasureConfig {
    /// Target slice duration for the iteration probe, in ns (default 5 ms).
    pub slice_ns: u64,
    /// Target relative CI half-width (default 0.02).
    pub precision: f64,
    /// Confidence level for all CIs, in `[0, 1]` (default 0.95).
    pub confidence: f64,
    /// Hard wall-time cap per benchmark or pair, in ns (default 10 s).
    /// Wall-clock runs budget their sampled values plus the stopping
    /// checks' analysis time; CPU-clock runs, whose samples carry CPU
    /// time, additionally bound the whole run's wall time (probe
    /// included) through a parallel wall window, so the cap stays a
    /// wall bound under both clocks.
    pub max_time_ns: u64,
    /// Noise band for comparison verdicts, as a fraction (default 0.01).
    pub noise_threshold: f64,
    /// Floor on collected samples (solo benches) or pairs (comparisons
    /// and A/B pairs) before the sequential stopping rules may stop the
    /// loop. A whole draw landing in one mode of a multimodal body meets
    /// the precision target on that mode alone; the floor keeps the loop
    /// sampling toward the other modes, at the cost of wall time on every
    /// well-behaved target. The loop still exits at the cap when the
    /// floor exceeds it. 0 disables the floor (default). Per-bench and
    /// per-pair floors raised on top of this one ride the binary
    /// fingerprint instead of this hash; this field carries the CLI's
    /// global floor only.
    pub min_samples: usize,
    /// Which clock the timing loop reads. A knob, not a host fact: it
    /// is hashed into `config_hash` because it changes what the numbers
    /// mean, so switching it re-measures instead of mixing wall-time
    /// and CPU-time records under one key.
    pub timer: Timer,
    /// Measured granularity in ns of the clock named by `timer`
    /// (`engine::clock`): machine state, not a knob — it feeds the probe
    /// clamp, the Tukey IQR floor, the `too_fast` detection, and (when
    /// the user left the default) the slice target, but stays out of
    /// `config_hash` like every other host fact, so cache hits survive
    /// re-measuring the same machine's clock.
    pub timer_resolution_ns: u64,
}

/// Per-iteration work volume used to derive throughput from the measured
/// time/iter. The unit taxonomy follows criterion: binary (IEC 1024) bytes
/// under `Bytes`, SI 1000 bytes under `BytesDecimal`, SI 1000 bits under
/// `Bits`, and SI 1000 elements under `Elements`. `Bytes` follows the IEC
/// convention of memory sizes (a `bytes = 1024` bench reading `1 KiB/s`),
/// so network-style decimal rates belong in `BytesDecimal`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Throughput {
    /// Bytes processed per iteration, IEC 1024-based
    /// (B/s, KiB/s, MiB/s, GiB/s, TiB/s, PiB/s).
    Bytes(u64),
    /// Bytes processed per iteration, SI 1000-based
    /// (B/s, KB/s, MB/s, GB/s, TB/s, PB/s).
    BytesDecimal(u64),
    /// Bits processed per iteration, SI 1000-based
    /// (b/s, Kb/s, Mb/s, Gb/s, Tb/s, Pb/s).
    Bits(u64),
    /// Elements processed per iteration, SI 1000-based
    /// (elem/s, Kelem/s, Melem/s, Gelem/s, Telem/s, Pelem/s).
    Elements(u64),
}

impl Throughput {
    /// Work volume per iteration.
    #[must_use]
    pub const fn count(self) -> u64 {
        match self {
            Self::Bytes(n) | Self::BytesDecimal(n) | Self::Bits(n) | Self::Elements(n) => n,
        }
    }

    /// Throughput rate (units per second) for a per-iteration mean in
    /// nanoseconds. Returns `None` when the count is zero or `mean_ns` is
    /// non-positive or non-finite.
    #[must_use]
    #[allow(clippy::cast_precision_loss)]
    pub fn per_sec(self, mean_ns: f64) -> Option<f64> {
        let count = self.count();
        if count == 0 || !mean_ns.is_finite() || mean_ns <= 0.0 {
            return None;
        }
        let rate = count as f64 * 1e9 / mean_ns;
        rate.is_finite().then_some(rate)
    }

    /// Rate CI `(lo, hi)` mapped monotonically from the time CI on the
    /// mean: `count * 1e9 / ci.hi .. count * 1e9 / ci.lo`. Returns `None`
    /// when the count is zero or either time bound is non-positive or
    /// non-finite, so degenerate estimates fall back to the point rate.
    #[must_use]
    #[allow(clippy::cast_precision_loss)]
    pub fn per_sec_ci(self, ci: (f64, f64)) -> Option<(f64, f64)> {
        let count = self.count();
        if count == 0 || !ci.0.is_finite() || !ci.1.is_finite() || ci.0 <= 0.0 || ci.1 <= 0.0 {
            return None;
        }
        let lo = count as f64 * 1e9 / ci.1;
        let hi = count as f64 * 1e9 / ci.0;
        (lo.is_finite() && hi.is_finite()).then_some((lo, hi))
    }
}

/// Identity of one benchmark within a run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BenchMeta {
    /// Canonical id (`group/subgroup/.../function[/arg]`).
    pub id: String,
    /// Group path derived from `#[bench_group]` nesting.
    pub group: Vec<String>,
    /// Tags declared on the bench and its enclosing groups (attribute
    /// and programmatic entries alike); listed by `--list`, carried as
    /// a `tags` array in the JSON run document, and matched by `tag:`
    /// patterns (filter, `--skip`, `--rerun`).
    pub tags: Vec<String>,
    /// Registration order within the binary.
    pub index: usize,
    /// Optional per-iteration work volume for throughput reporting.
    pub throughput: Option<Throughput>,
}

/// Erased benchmark body passed to the engine as a plain mutable callable.
/// The registry stores erased entry points and the dispatch site reborrows
/// them as this type, so neither lane owns the other's types.
pub type BenchFn<'a> = &'a mut (dyn FnMut() + 'a);
