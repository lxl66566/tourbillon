//! Shared contract types, frozen during the parallel implementation phase
//! (DESIGN section 8). Interface changes go through the supervisor.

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
    /// Clone share of the per-iteration estimate: the fraction of one
    /// measured iteration spent cloning the shared input, for entries
    /// whose bodies consume a fresh clone per execution (DESIGN section
    /// 4.4). `None` for entries that do not receive a fresh clone
    /// (by-ref shared input included) and when the estimate is
    /// degenerate (`Note::TooFast`).
    /// Informational only: it never adjusts the estimate.
    pub clone_share: Option<f64>,
    /// Kernel-time share of the sampled wall time: the fraction this
    /// process spent in kernel mode during the bench's sampling, on
    /// Unix (`getrusage`, DESIGN section 4.5); `None` on other platforms
    /// and when nothing was sampled. A significant share means the wall
    /// clock counted kernel work — page faults, syscalls — not the bench
    /// body. Informational only: it never adjusts the estimate.
    pub kernel_share: Option<f64>,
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
    /// Stop reason when `verdict` is `Inconclusive` (DESIGN section 5.3):
    /// the sampling cap, or the layout confirmation downgrade. `None`
    /// when no reason was recorded (a verdict other than `Inconclusive`,
    /// or a degenerate interval with no further sampling).
    pub inconclusive_reason: Option<InconclusiveReason>,
    /// Record of the layout confirmation draw (DESIGN section 5.3):
    /// `None` when no confirmation was attempted (the first verdict was
    /// not a change verdict).
    pub confirmation: Option<Confirmation>,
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

/// Comparison verdict, derived from the reported CI position.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Improved,
    Regressed,
    Unchanged,
    Inconclusive,
}

/// Why a comparison stopped at [`Verdict::Inconclusive`] (DESIGN section
/// 5.3). The two call for different actions: a larger budget can help
/// the cap, never an unconfirmed draw.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InconclusiveReason {
    /// The sampling cap fired before the CI left the noise band.
    Cap,
    /// A change verdict was downgraded: the confirmation draw did not
    /// reproduce it.
    Unconfirmed,
}

/// Record of the layout confirmation draw on a comparison or A/B pair
/// outcome (DESIGN section 5.3): what happened when the change verdict
/// was re-measured in fresh processes.
#[derive(Debug, Clone, PartialEq)]
pub enum Confirmation {
    /// The second draw reproduced the verdict and its magnitude; the
    /// first-draw verdict stands.
    Confirmed {
        second_pct: f64,
        second_ci: (f64, f64),
    },
    /// The second draw disagreed; the verdict was downgraded to
    /// `Inconclusive` with reason [`InconclusiveReason::Unconfirmed`].
    Unconfirmed {
        second_verdict: Verdict,
        second_pct: f64,
        second_ci: (f64, f64),
    },
    /// The confirmation draw failed (spawn, protocol, worker crash);
    /// the failure is environmental, so the single-draw verdict stands,
    /// under a stderr warning.
    Failed { reason: String },
    /// The first draw cost too much for a confirmation; the
    /// single-draw verdict stands.
    Skipped,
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
/// one process (DESIGN section 5.5). Unlike [`ComparisonOutcome`], the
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
    /// Number of collected pairs.
    pub pairs: usize,
    /// Raw candidate-side wall time per pair, in ns, in pair order.
    pub cand_samples: Vec<u64>,
    /// Raw baseline-side wall time per pair, in ns, in pair order.
    pub base_samples: Vec<u64>,
    /// Kernel-time share of the pair's sampled wall time, measured
    /// around the whole interleaved pair measurement (`getrusage`,
    /// DESIGN section 4.5); `None` on non-Unix platforms.
    pub kernel_share: Option<f64>,
}

/// Measurement-affecting knobs plus the measured clock granularity.
/// The knobs (slice, precision, confidence, max-time, noise threshold) are
/// hashed into `config_hash` (DESIGN section 6.2); analysis-only knobs
/// (color, verbosity, output paths) are excluded.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MeasureConfig {
    /// Target slice duration for the iteration probe, in ns (default 5 ms).
    pub slice_ns: u64,
    /// Target relative CI half-width (default 0.02).
    pub precision: f64,
    /// Confidence level for all CIs, in `[0, 1]` (default 0.95).
    pub confidence: f64,
    /// Hard wall-time cap per benchmark or pair, in ns (default 10 s).
    pub max_time_ns: u64,
    /// Noise band for comparison verdicts, as a fraction (default 0.01).
    pub noise_threshold: f64,
    /// Measured wall-clock granularity in ns (`engine::clock`, DESIGN
    /// section 4.1): machine state, not a knob — it feeds the probe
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
    /// Registration order within the binary.
    pub index: usize,
    /// Optional per-iteration work volume for throughput reporting.
    pub throughput: Option<Throughput>,
}

/// Erased benchmark body passed to the engine as a plain mutable callable.
/// The registry stores erased entry points and the dispatch site reborrows
/// them as this type, so neither lane owns the other's types.
pub type BenchFn<'a> = &'a mut (dyn FnMut() + 'a);
