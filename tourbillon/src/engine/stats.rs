//! Hand-rolled statistics: Welford, R-7 quantiles, MAD, Tukey fences,
//! t confidence intervals, and the DerSimonian-Laird random-effects
//! pool.
//!
//! NaN/Inf discipline: `Welford` is the single filtering point. Non-finite
//! samples are dropped at entry and reported via `Welford::filtered`, so
//! estimates built on an accumulator never see them. Slice-taking functions
//! expect the sorted, finite output of that filtering; a non-finite value
//! that slips through propagates as NaN, never panics, and never produces
//! a false significant result. Scalar-based interval functions validate
//! their inputs and return `StatsError` instead of panicking.

// The engine lanes consuming this module (solo, compare) are implemented
// separately; keep the full API compiled until they land.
#![allow(dead_code)]

use std::fmt;

/// Interval-function input validation error. Invalid input returns an
/// error instead of panicking.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum StatsError {
    /// `confidence` outside the open interval `(0, 1)`.
    InvalidConfidence(f64),
    /// Fewer than 2 samples (or groups) where 2 or more are required.
    TooFewSamples(u64),
    /// A scalar input (mean or variance) is not finite, or variance < 0.
    NonFiniteInput,
    /// A group mean carries a zero standard error: no spread to pool.
    ZeroStandardError,
}

impl fmt::Display for StatsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StatsError::InvalidConfidence(c) => {
                write!(f, "confidence level must be in (0, 1), got {c}")
            },
            StatsError::TooFewSamples(n) => {
                write!(f, "need at least 2 samples, got {n}")
            },
            StatsError::NonFiniteInput => {
                write!(f, "mean or variance input is not finite")
            },
            StatsError::ZeroStandardError => {
                write!(f, "a group mean carries a zero standard error")
            },
        }
    }
}

impl std::error::Error for StatsError {}

/// Online mean/variance accumulator (Welford). Non-finite samples pushed
/// via `push`/`extend` are dropped and counted in `filtered`.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(super) struct Welford {
    n: u64,
    mean: f64,
    m2: f64,
    filtered: usize,
}

impl Welford {
    pub(super) fn new() -> Self {
        Self::default()
    }

    /// Push one sample. Non-finite values are dropped and counted.
    pub(super) fn push(&mut self, x: f64) {
        if !x.is_finite() {
            self.filtered += 1;
            return;
        }
        self.n += 1;
        let delta = x - self.mean;
        self.mean += delta / self.n as f64;
        self.m2 += delta * (x - self.mean);
    }

    pub(super) fn extend(&mut self, samples: &[f64]) {
        for &x in samples {
            self.push(x);
        }
    }

    /// Merge `other` into `self` (Chan-Golub-LeVeque combination).
    /// Filtered counts add up.
    pub(super) fn merge(&mut self, other: &Welford) {
        if other.n == 0 {
            self.filtered += other.filtered;
            return;
        }
        if self.n == 0 {
            self.n = other.n;
            self.mean = other.mean;
            self.m2 = other.m2;
            self.filtered += other.filtered;
            return;
        }
        let (na, nb) = (self.n as f64, other.n as f64);
        let n = na + nb;
        let delta = other.mean - self.mean;
        self.mean += delta * nb / n;
        self.m2 += other.m2 + delta * delta * na * nb / n;
        self.n += other.n;
        self.filtered += other.filtered;
    }

    /// Number of finite samples accumulated.
    pub(super) fn count(&self) -> u64 {
        self.n
    }

    /// Number of non-finite samples dropped at entry.
    pub(super) fn filtered(&self) -> usize {
        self.filtered
    }

    /// Running mean; 0.0 when empty.
    pub(super) fn mean(&self) -> f64 {
        self.mean
    }

    /// Sample variance (n-1 denominator); 0.0 when fewer than 2 samples.
    pub(super) fn variance(&self) -> f64 {
        if self.n < 2 { 0.0 } else { self.m2 / (self.n - 1) as f64 }
    }

    /// Sum of squared deviations from the mean; 0.0 when fewer than 2
    /// samples. The numerator a pooled variance sums over several
    /// accumulators.
    pub(super) fn sum_squared_devs(&self) -> f64 {
        if self.n < 2 { 0.0 } else { self.m2 }
    }
}

/// R-7 linear-interpolation percentile of a sorted sample, matching
/// criterion's quantile method. `p` is clamped to `[0, 100]`. Empty input
/// yields 0.0.
pub(super) fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    if sorted.len() == 1 {
        return sorted[0];
    }
    let p = p.clamp(0.0, 100.0);
    let idx = p / 100.0 * (sorted.len() - 1) as f64;
    let lo = idx.floor() as usize;
    let frac = idx - lo as f64;
    if frac == 0.0 { sorted[lo] } else { sorted[lo] + frac * (sorted[lo + 1] - sorted[lo]) }
}

/// Median of a sorted sample; 0.0 when empty.
pub(super) fn median(sorted: &[f64]) -> f64 {
    percentile(sorted, 50.0)
}

/// Median absolute deviation scaled by 1.4826 (the normal-consistency
/// factor). Input must be sorted; empty or single-element input yields 0.0.
pub(super) fn mad(sorted: &[f64]) -> f64 {
    if sorted.len() < 2 {
        return 0.0;
    }
    let m = median(sorted);
    let mut dev: Vec<f64> = sorted.iter().map(|&x| (x - m).abs()).collect();
    dev.sort_by(f64::total_cmp);
    median(&dev) * 1.4826
}

/// Tukey fences `(lo, hi)` at 1.5 x IQR. `iqr_floor` sets a minimum IQR:
/// pass one timer tick in ns so sub-resolution noise on a constant sample
/// cannot collapse the fences; pass 0.0 to disable. Empty input yields
/// `(0.0, 0.0)`.
pub(super) fn tukey_fences(sorted: &[f64], iqr_floor: f64) -> (f64, f64) {
    if sorted.is_empty() {
        return (0.0, 0.0);
    }
    let q1 = percentile(sorted, 25.0);
    let q3 = percentile(sorted, 75.0);
    let iqr = (q3 - q1).max(iqr_floor);
    (q1 - 1.5 * iqr, q3 + 1.5 * iqr)
}

/// Indices `(lo, hi)` into a sorted copy such that `&sorted[lo..hi]` keeps
/// exactly the samples inside the Tukey fences. Empty input yields
/// `(0, 0)`.
pub(super) fn tukey_trim(sorted: &[f64], iqr_floor: f64) -> (usize, usize) {
    let (flo, fhi) = tukey_fences(sorted, iqr_floor);
    let lo = sorted.iter().take_while(|&&x| x < flo).count();
    let hi = sorted.len() - sorted.iter().rev().take_while(|&&x| x > fhi).count();
    (lo, hi)
}

/// Tukey-fenced extremes `(lo, hi)` of a sorted sample
/// (pytest-benchmark's `ld15iqr`/`hd15iqr`): the lowest and highest sample
/// inside the 1.5-IQR fences — robust extremes that keep the fences
/// instead of deleting anything. `iqr_floor` as in [`tukey_fences`].
/// Empty input yields `(0.0, 0.0)`; an empty kept set falls back to the
/// raw extremes, keeping `fenced_lo <= min` and `fenced_hi <= max`.
pub(super) fn fenced_extremes(sorted: &[f64], iqr_floor: f64) -> (f64, f64) {
    let (Some(&min), Some(&max)) = (sorted.first(), sorted.last()) else {
        return (0.0, 0.0);
    };
    let (lo, hi) = tukey_trim(sorted, iqr_floor);
    if lo >= hi {
        return (min, max);
    }
    (sorted[lo], sorted[hi - 1])
}

/// ln(Gamma(x)) for x > 0 (Numerical Recipes 6.1 series).
fn ln_gamma(xx: f64) -> f64 {
    const COF: [f64; 6] = [
        76.180_091_729_471_46,
        -86.505_320_329_416_77,
        24.014_098_240_830_91,
        -1.231_739_572_450_155,
        0.120_865_097_386_617_9e-2,
        -0.539_523_938_495_3e-5,
    ];
    let x = xx;
    let mut tmp = x + 5.5;
    tmp -= (x + 0.5) * tmp.ln();
    let mut ser = 1.000_000_000_190_015;
    let mut y = xx;
    for &c in &COF {
        y += 1.0;
        ser += c / y;
    }
    -tmp + ((2.0 * std::f64::consts::PI).sqrt() * ser / xx).ln()
}

/// Continued fraction for the regularized incomplete beta function
/// (Numerical Recipes 6.4). Requires 0 < x < 1, a > 0, b > 0.
// Single-character names follow the published Numerical Recipes notation.
#[allow(clippy::many_single_char_names)]
fn betacf(a: f64, b: f64, x: f64) -> f64 {
    const MAX_IT: usize = 200;
    const EPS: f64 = 3.0e-14;
    const FP_MIN: f64 = 1.0e-300;
    let qab = a + b;
    let qap = a + 1.0;
    let qam = a - 1.0;
    let mut c = 1.0;
    let mut d = 1.0 - qab * x / qap;
    if d.abs() < FP_MIN {
        d = FP_MIN;
    }
    d = 1.0 / d;
    let mut h = d;
    for i in 1..=MAX_IT {
        let m = i as f64;
        let m2 = 2.0 * m;
        let mut aa = m * (b - m) * x / ((qam + m2) * (a + m2));
        d = 1.0 + aa * d;
        if d.abs() < FP_MIN {
            d = FP_MIN;
        }
        c = 1.0 + aa / c;
        if c.abs() < FP_MIN {
            c = FP_MIN;
        }
        d = 1.0 / d;
        h *= d * c;
        aa = -(a + m) * (qab + m) * x / ((a + m2) * (qap + m2));
        d = 1.0 + aa * d;
        if d.abs() < FP_MIN {
            d = FP_MIN;
        }
        c = 1.0 + aa / c;
        if c.abs() < FP_MIN {
            c = FP_MIN;
        }
        d = 1.0 / d;
        h *= d * c;
        if (c - 1.0).abs() < EPS {
            break;
        }
    }
    h
}

/// Regularized incomplete beta function I_x(a, b) (Numerical Recipes 6.4).
fn betai(a: f64, b: f64, x: f64) -> f64 {
    if x <= 0.0 {
        return 0.0;
    }
    if x >= 1.0 {
        return 1.0;
    }
    let bt = (ln_gamma(a + b) - ln_gamma(a) - ln_gamma(b) + a * x.ln() + b * (1.0 - x).ln()).exp();
    if x < (a + 1.0) / (a + b + 2.0) {
        bt * betacf(a, b, x) / a
    } else {
        1.0 - bt * betacf(b, a, 1.0 - x) / b
    }
}

/// CDF of Student's t distribution with `df > 0` degrees of freedom.
/// `t` of +-infinity yields 1.0 / 0.0; NaN `t` yields NaN.
pub(super) fn t_cdf(t: f64, df: f64) -> f64 {
    if t.is_nan() {
        return f64::NAN;
    }
    if t == f64::INFINITY {
        return 1.0;
    }
    if t == f64::NEG_INFINITY {
        return 0.0;
    }
    let x = df / (df + t * t);
    let two_tail = betai(df / 2.0, 0.5, x);
    if t > 0.0 { 1.0 - 0.5 * two_tail } else { 0.5 * two_tail }
}

/// Quantile of Student's t distribution: the `t` with
/// `t_cdf(t, df) == p`. Requires `p` in `(0, 1)` and `df > 0`. Numeric
/// inversion by bisection; 60 iterations reach f64 resolution for the
/// bracket that matters.
pub(super) fn t_quantile(p: f64, df: f64) -> f64 {
    debug_assert!((0.0..1.0).contains(&p) && df > 0.0);
    if p < 0.5 {
        return -t_quantile(1.0 - p, df);
    }
    let mut hi = 1.0;
    while t_cdf(hi, df) < p {
        hi *= 2.0;
        if hi.is_infinite() {
            break;
        }
    }
    let mut lo = 0.0f64;
    for _ in 0..60 {
        let mid = f64::midpoint(lo, hi);
        if t_cdf(mid, df) < p {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    f64::midpoint(lo, hi)
}

/// Two-sided t confidence interval on the mean.
///
/// `variance` is the sample variance (n-1 denominator). Requires `n >= 2`,
/// finite `mean`, non-negative finite `variance`, and `confidence` in the
/// open interval `(0, 1)`; anything else returns `StatsError`. Zero
/// variance yields the degenerate interval `(mean, mean)`.
pub(super) fn t_interval(
    mean: f64,
    variance: f64,
    n: u64,
    confidence: f64,
) -> Result<(f64, f64), StatsError> {
    if !(0.0 < confidence && confidence < 1.0) {
        return Err(StatsError::InvalidConfidence(confidence));
    }
    if n < 2 {
        return Err(StatsError::TooFewSamples(n));
    }
    if !mean.is_finite() || !variance.is_finite() || variance < 0.0 {
        return Err(StatsError::NonFiniteInput);
    }
    if variance == 0.0 {
        return Ok((mean, mean));
    }
    let df = (n - 1) as f64;
    let half = t_quantile(1.0 - (1.0 - confidence) / 2.0, df) * (variance / n as f64).sqrt();
    Ok((mean - half, mean + half))
}

/// Welch t-interval for the difference of two independent sample means.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct WelchInterval {
    /// Lower bound of the CI on `mean_a - mean_b`.
    pub lo: f64,
    /// Upper bound of the CI on `mean_a - mean_b`.
    pub hi: f64,
    /// Welch-Satterthwaite degrees of freedom.
    pub df: f64,
}

/// Two-sided Welch confidence interval on `a.mean - b.mean`. Both
/// accumulators must hold at least 2 finite samples (non-finite input was
/// already filtered and counted at entry). A zero pooled variance yields
/// the degenerate interval around the difference with `df = 0`.
pub(super) fn welch_interval(
    a: &Welford,
    b: &Welford,
    confidence: f64,
) -> Result<WelchInterval, StatsError> {
    if !(0.0 < confidence && confidence < 1.0) {
        return Err(StatsError::InvalidConfidence(confidence));
    }
    if a.count() < 2 || b.count() < 2 {
        return Err(StatsError::TooFewSamples(a.count().min(b.count())));
    }
    let diff = a.mean() - b.mean();
    if !diff.is_finite() {
        return Err(StatsError::NonFiniteInput);
    }
    let (na, nb) = (a.count() as f64, b.count() as f64);
    let va = a.variance() / na;
    let vb = b.variance() / nb;
    let se2 = va + vb;
    if se2 == 0.0 {
        return Ok(WelchInterval {
            lo: diff,
            hi: diff,
            df: 0.0,
        });
    }
    let df = se2 * se2 / (va * va / (na - 1.0) + vb * vb / (nb - 1.0));
    let half = t_quantile(1.0 - (1.0 - confidence) / 2.0, df) * se2.sqrt();
    Ok(WelchInterval {
        lo: diff - half,
        hi: diff + half,
        df,
    })
}

/// One group's mean summary feeding [`random_effects_interval`]: the
/// sample mean and its squared standard error (`variance / n`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct GroupMean {
    pub mean: f64,
    pub se2: f64,
}

/// Upper 0.1% critical values of the chi-square distribution on 1 to
/// `MAX_LAYOUT_COPIES - 1` degrees of freedom: the heterogeneity
/// statistic `Q` of a pool of `K` groups exceeds the `K - 1` entry when
/// the group means differ beyond what their standard errors explain at
/// a level a repeated stopping check can lean on.
pub(super) const HETEROGENEITY_Q_CRITICAL: [f64; 7] =
    [10.828, 13.816, 16.266, 18.467, 20.515, 22.458, 24.322];
const _: () = assert!(HETEROGENEITY_Q_CRITICAL.len() == crate::layout::MAX_LAYOUT_COPIES - 1);

/// Whether `q` rejects equal group means for a pool of `k >= 2` groups:
/// the heterogeneity test on `k - 1` degrees of freedom against
/// [`HETEROGENEITY_Q_CRITICAL`]. A `k` beyond the table (more copies
/// than the binary compiles) reads the last entry.
pub(super) fn heterogeneous(q: f64, k: usize) -> bool {
    q > HETEROGENEITY_Q_CRITICAL[k.clamp(2, HETEROGENEITY_Q_CRITICAL.len() + 1) - 2]
}

/// Random-effects pooled estimate of `K >= 2` group means.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct RandomEffectsInterval {
    /// Inverse-variance weighted mean under the random-effects model.
    pub mean: f64,
    pub lo: f64,
    pub hi: f64,
    /// Heterogeneity statistic: the weighted squared spread of the
    /// group means around the fixed-effects mean, chi-square on `K - 1`
    /// degrees of freedom when the groups agree.
    pub q: f64,
    /// DerSimonian-Laird between-group variance: `0.0` when the group
    /// means agree within their standard errors.
    pub tau2: f64,
    /// Variance of `mean`: `1 / sum(1 / (tau2 + se2_k))`.
    pub se2: f64,
    /// Variance `se2` converges to as the groups' own standard errors
    /// vanish with more sampling: `tau2 / K`. Sampling shrinks the
    /// interval toward it and never below.
    pub converged_se2: f64,
    /// Student-t multiplier the interval carries: the `(1 + confidence)`
    /// / 2 quantile on `K - 1` degrees of freedom.
    pub t: f64,
}

/// Random-effects interval on the mean of `K >= 2` group means
/// (DerSimonian-Laird): the between-group variance `tau2` is estimated
/// from the fixed-effects heterogeneity statistic `Q` and truncates at
/// zero; the pooled mean weights each group by `1 / (tau2 + se2_k)`;
/// the interval is Student-t on `K - 1` degrees of freedom, the
/// uncertainty the K groups carry about `tau2` itself. Every group needs
/// a finite mean and a finite positive `se2` (a group without spread
/// cannot inform the pool); anything else returns `StatsError`.
///
/// With agreeing groups (`tau2 == 0`) the weights are the fixed-effects
/// ones and the t multiplier still exceeds the normal quantile: the
/// interval stays continuous in `tau2` and never narrows abruptly when
/// a heterogeneity estimate truncates to zero at a stopping check.
pub(super) fn random_effects_interval(
    groups: &[GroupMean],
    confidence: f64,
) -> Result<RandomEffectsInterval, StatsError> {
    if !(0.0 < confidence && confidence < 1.0) {
        return Err(StatsError::InvalidConfidence(confidence));
    }
    let k = groups.len();
    if k < 2 {
        return Err(StatsError::TooFewSamples(k as u64));
    }
    if groups
        .iter()
        .any(|g| !g.mean.is_finite() || !g.se2.is_finite() || g.se2 < 0.0)
    {
        return Err(StatsError::NonFiniteInput);
    }
    if groups.iter().any(|g| g.se2 == 0.0) {
        return Err(StatsError::ZeroStandardError);
    }
    // Fixed-effects weights: the pooled mean and the heterogeneity of
    // the group means around it, in standard-error units.
    let fe_weights: Vec<f64> = groups.iter().map(|g| 1.0 / g.se2).collect();
    let fe_sum = fe_weights.iter().sum::<f64>();
    let fe_mean = groups
        .iter()
        .zip(&fe_weights)
        .map(|(g, w)| w * g.mean)
        .sum::<f64>()
        / fe_sum;
    let q: f64 = groups
        .iter()
        .zip(&fe_weights)
        .map(|(g, w)| w * (g.mean - fe_mean) * (g.mean - fe_mean))
        .sum();
    // `C` normalizes the excess of `Q` over its expectation `K - 1`
    // under homogeneity into a variance; positive for `K >= 2`.
    let c = fe_sum - fe_weights.iter().map(|w| w * w).sum::<f64>() / fe_sum;
    let tau2 = ((q - (k as f64 - 1.0)) / c).max(0.0);
    let re_weights: Vec<f64> = groups.iter().map(|g| 1.0 / (tau2 + g.se2)).collect();
    let re_sum = re_weights.iter().sum::<f64>();
    let mean = groups
        .iter()
        .zip(&re_weights)
        .map(|(g, w)| w * g.mean)
        .sum::<f64>()
        / re_sum;
    let se2 = 1.0 / re_sum;
    let t = t_quantile(f64::midpoint(1.0, confidence), k as f64 - 1.0);
    let half = t * se2.sqrt();
    Ok(RandomEffectsInterval {
        mean,
        lo: mean - half,
        hi: mean + half,
        q,
        tau2,
        se2,
        converged_se2: tau2 / k as f64,
        t,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)] // test assertions on valid inputs
mod tests {
    use super::*;

    fn assert_close(actual: f64, expected: f64, rel: f64) {
        assert!(
            (actual - expected).abs() <= rel * expected.abs(),
            "actual {actual}, expected {expected}"
        );
    }

    #[test]
    fn welford_empty() {
        let w = Welford::new();
        assert_eq!(w.count(), 0);
        assert_eq!(w.filtered(), 0);
        assert_eq!(w.mean(), 0.0);
        assert_eq!(w.variance(), 0.0);
    }

    #[test]
    fn welford_single_sample() {
        let mut w = Welford::new();
        w.push(7.5);
        assert_eq!(w.count(), 1);
        assert_eq!(w.mean(), 7.5);
        assert_eq!(w.variance(), 0.0);
    }

    #[test]
    fn welford_identical_values() {
        let mut w = Welford::new();
        w.extend(&[3.0, 3.0, 3.0, 3.0]);
        assert_eq!(w.count(), 4);
        assert_eq!(w.mean(), 3.0);
        assert_eq!(w.variance(), 0.0);
    }

    #[test]
    fn welford_matches_two_pass() {
        let sets: [&[f64]; 3] = [
            &[2.0, 4.0, 4.0, 4.0, 5.0, 5.0, 7.0, 9.0],
            &[1.5, -2.0, 0.25, 3.75, 10.0, -0.5, 2.25, 8.125],
            &(0..=100).map(f64::from).collect::<Vec<f64>>(),
        ];
        for samples in sets {
            let n = samples.len() as f64;
            let mean = samples.iter().sum::<f64>() / n;
            let var = samples.iter().map(|x| (x - mean) * (x - mean)).sum::<f64>() / (n - 1.0);
            let mut w = Welford::new();
            w.extend(samples);
            assert_close(w.mean(), mean, 1e-12);
            assert_close(w.variance(), var, 1e-12);
        }
    }

    #[test]
    fn welford_merge_matches_direct() {
        let samples: Vec<f64> = (0..21)
            .map(|i| f64::from((i * i) % 13) - 6.5 + f64::from(i) * 0.25)
            .collect();
        let (left, right) = samples.split_at(8);
        let mut direct = Welford::new();
        direct.extend(&samples);
        let mut merged = Welford::new();
        merged.extend(left);
        let mut tail = Welford::new();
        tail.extend(right);
        merged.merge(&tail);
        assert_eq!(merged.count(), direct.count());
        assert_close(merged.mean(), direct.mean(), 1e-12);
        assert_close(merged.variance(), direct.variance(), 1e-12);

        // Merging an empty accumulator is a no-op; merging into an empty
        // one copies.
        let mut into_empty = Welford::new();
        into_empty.merge(&direct);
        assert_eq!(into_empty.count(), direct.count());
        assert_close(into_empty.mean(), direct.mean(), 1e-15);
        let mut unchanged = direct;
        unchanged.merge(&Welford::new());
        assert_eq!(unchanged.count(), direct.count());
        assert_close(unchanged.mean(), direct.mean(), 1e-15);
    }

    #[test]
    fn welford_filters_non_finite() {
        let mut w = Welford::new();
        w.extend(&[1.0, f64::NAN, 3.0, f64::INFINITY, 5.0, f64::NEG_INFINITY]);
        assert_eq!(w.count(), 3);
        assert_eq!(w.filtered(), 3);
        assert_close(w.mean(), 3.0, 1e-15);
        // Sample variance of [1, 3, 5] is 4.
        assert_close(w.variance(), 4.0, 1e-12);
    }

    #[test]
    fn percentile_golden_r7() {
        // R-7 golden values for [15, 20, 35, 40, 50].
        let s = [15.0, 20.0, 35.0, 40.0, 50.0];
        for (p, want) in [
            (0.0, 15.0),
            (10.0, 17.0),
            (25.0, 20.0),
            (37.5, 27.5),
            (50.0, 35.0),
            (75.0, 40.0),
            (90.0, 46.0),
            (100.0, 50.0),
        ] {
            assert_close(percentile(&s, p), want, 1e-12);
        }
    }

    #[test]
    fn percentile_guards() {
        assert_eq!(percentile(&[], 50.0), 0.0);
        assert_eq!(percentile(&[42.0], 0.0), 42.0);
        assert_eq!(percentile(&[42.0], 100.0), 42.0);
        // p clamped to [0, 100].
        assert_eq!(percentile(&[1.0, 2.0, 3.0], -5.0), 1.0);
        assert_eq!(percentile(&[1.0, 2.0, 3.0], 200.0), 3.0);
        // No len-1 underflow: two elements interpolate between them.
        assert_close(percentile(&[1.0, 2.0], 50.0), 1.5, 1e-15);
    }

    #[test]
    fn median_even_and_odd() {
        assert_close(median(&[1.0, 2.0, 3.0, 4.0]), 2.5, 1e-15);
        assert_close(median(&[1.0, 2.0, 3.0]), 2.0, 1e-15);
        assert_eq!(median(&[]), 0.0);
    }

    #[test]
    fn mad_matches_hand_computation() {
        // Median 3.5, deviations |x - 3.5| = [2.5, 1.5, 0.5, 0.5, 1.5, 96.5],
        // their median is 1.5, scaled by 1.4826.
        let s = [1.0, 2.0, 3.0, 4.0, 5.0, 100.0];
        assert_close(mad(&s), 1.5 * 1.4826, 1e-12);
        assert_eq!(mad(&[]), 0.0);
        assert_eq!(mad(&[7.0]), 0.0);
        assert_eq!(mad(&[7.0, 7.0, 7.0]), 0.0);
    }

    #[test]
    fn tukey_trim_removes_outliers() {
        // Symmetric outliers: q1 = 11.5, q3 = 16.5, IQR = 5,
        // fences (4, 24).
        let s = [
            -50.0, 10.0, 11.0, 12.0, 13.0, 14.0, 15.0, 16.0, 17.0, 18.0, 200.0,
        ];
        assert_close(tukey_fences(&s, 0.0).0, 4.0, 1e-12);
        assert_close(tukey_fences(&s, 0.0).1, 24.0, 1e-12);
        assert_eq!(tukey_trim(&s, 0.0), (1, 10));
        assert_eq!(&s[1..10], &[
            10.0, 11.0, 12.0, 13.0, 14.0, 15.0, 16.0, 17.0, 18.0
        ]);

        // One-sided high outlier: q1 = 12.25, q3 = 16.75, fences (5.5, 23.5).
        let s = [10.0, 11.0, 12.0, 13.0, 14.0, 15.0, 16.0, 17.0, 18.0, 200.0];
        assert_eq!(tukey_trim(&s, 0.0), (0, 9));

        assert_eq!(tukey_trim(&[], 1.0), (0, 0));
    }

    #[test]
    fn tukey_floor_blocks_resolution_degeneracy() {
        // Constant sample with one sub-resolution noise sample: IQR = 0.
        // Without a floor the fences collapse to (q1, q3) = (5, 5) and the
        // noise sample is trimmed away.
        let s = [5.0, 5.0, 5.0, 5.0, 5.4];
        assert_eq!(tukey_trim(&s, 0.0), (0, 4));
        // With a one-tick floor the fences widen to (3.5, 6.5) and keep it.
        assert_eq!(tukey_trim(&s, 1.0), (0, 5));
    }

    #[test]
    fn fenced_extremes_keep_the_inlier_ends() {
        // Clean set: fences span everything, fenced equals raw.
        let s = [10.0, 11.0, 12.0, 13.0, 14.0];
        assert_eq!(fenced_extremes(&s, 0.0), (10.0, 14.0));

        // Outliers on both ends: fences (4, 24) drop -50 and 200, and the
        // fenced extremes are the inlier ends.
        let s = [
            -50.0, 10.0, 11.0, 12.0, 13.0, 14.0, 15.0, 16.0, 17.0, 18.0, 200.0,
        ];
        assert_eq!(tukey_trim(&s, 0.0), (1, 10));
        assert_eq!(fenced_extremes(&s, 0.0), (10.0, 18.0));

        // Constant set: IQR = 0 collapses the fences onto the value; every
        // sample equals it, so both trim and extremes keep all of it, with
        // and without the one-tick floor.
        let s = [7.0; 8];
        assert_eq!(fenced_extremes(&s, 0.0), (7.0, 7.0));
        assert_eq!(fenced_extremes(&s, 1.0), (7.0, 7.0));

        // Guards: empty input, single sample.
        assert_eq!(fenced_extremes(&[], 1.0), (0.0, 0.0));
        assert_eq!(fenced_extremes(&[42.0], 0.0), (42.0, 42.0));
    }

    #[test]
    fn t_interval_matches_published_tables() {
        // Critical values for two-sided confidence 0.90 / 0.95 / 0.99,
        // five significant digits, across df 1..30.
        const TABLE: &[(f64, f64, f64, f64)] = &[
            (1.0, 6.31375, 12.70620, 63.65674),
            (2.0, 2.91999, 4.30265, 9.92484),
            (3.0, 2.35336, 3.18245, 5.84091),
            (4.0, 2.13185, 2.77645, 4.60409),
            (5.0, 2.01505, 2.57058, 4.03214),
            (6.0, 1.94318, 2.44691, 3.70743),
            (10.0, 1.81246, 2.22814, 3.16927),
            (15.0, 1.75305, 2.13145, 2.94671),
            (20.0, 1.72472, 2.08596, 2.84534),
            (25.0, 1.70814, 2.05954, 2.78744),
            (30.0, 1.69726, 2.04227, 2.74999),
        ];
        for &(df, t90, t95, t99) in TABLE {
            let n = df as u64 + 1;
            for (conf, want) in [(0.90, t90), (0.95, t95), (0.99, t99)] {
                let (lo, hi) = t_interval(0.0, 1.0, n, conf).unwrap();
                // mean 0, variance 1: half-width = t_crit / sqrt(n).
                assert_close((hi - lo) / 2.0, want / (n as f64).sqrt(), 1e-4);
                assert_close(lo, -hi, 1e-12);
            }
        }
    }

    #[test]
    fn t_quantile_closed_forms_df_1_and_2() {
        for p in [0.6, 0.75, 0.9, 0.95, 0.975, 0.99] {
            // df = 1 (Cauchy): quantile = tan(pi * (p - 0.5)).
            let want = (std::f64::consts::PI * (p - 0.5)).tan();
            assert_close(t_quantile(p, 1.0), want, 1e-9);
            // df = 2: F(t) = 0.5 + t / (2 sqrt(2 + t^2)) inverts to
            // t = sqrt(2) u / sqrt(1 - u^2) with u = 2p - 1.
            let u = 2.0 * p - 1.0;
            let want = std::f64::consts::SQRT_2 * u / (1.0 - u * u).sqrt();
            assert_close(t_quantile(p, 2.0), want, 1e-9);
        }
    }

    #[test]
    fn t_cdf_inverts_t_quantile() {
        for &(df, p) in &[(5.5, 0.9), (13.25, 0.975), (30.0, 0.99), (1.5, 0.999)] {
            let t = t_quantile(p, df);
            assert_close(t_cdf(t, df), p, 1e-9);
            assert_close(t_cdf(-t, df), 1.0 - p, 1e-9);
        }
        assert_eq!(t_cdf(0.0, 7.0), 0.5);
        assert_eq!(t_cdf(f64::INFINITY, 7.0), 1.0);
        assert_eq!(t_cdf(f64::NEG_INFINITY, 7.0), 0.0);
        assert!(t_cdf(f64::NAN, 7.0).is_nan());
    }

    #[test]
    fn t_interval_validates_input() {
        assert_eq!(
            t_interval(0.0, 1.0, 10, 0.0),
            Err(StatsError::InvalidConfidence(0.0))
        );
        assert_eq!(
            t_interval(0.0, 1.0, 10, 1.0),
            Err(StatsError::InvalidConfidence(1.0))
        );
        assert_eq!(
            t_interval(0.0, 1.0, 10, 1.5),
            Err(StatsError::InvalidConfidence(1.5))
        );
        assert_eq!(
            t_interval(0.0, 1.0, 10, -0.2),
            Err(StatsError::InvalidConfidence(-0.2))
        );
        assert!(matches!(
            t_interval(0.0, 1.0, 10, f64::NAN),
            Err(StatsError::InvalidConfidence(_))
        ));
        assert_eq!(
            t_interval(0.0, 1.0, 1, 0.95),
            Err(StatsError::TooFewSamples(1))
        );
        assert_eq!(
            t_interval(0.0, 1.0, 0, 0.95),
            Err(StatsError::TooFewSamples(0))
        );
        assert_eq!(
            t_interval(f64::NAN, 1.0, 10, 0.95),
            Err(StatsError::NonFiniteInput)
        );
        assert_eq!(
            t_interval(f64::INFINITY, 1.0, 10, 0.95),
            Err(StatsError::NonFiniteInput)
        );
        assert_eq!(
            t_interval(0.0, f64::NAN, 10, 0.95),
            Err(StatsError::NonFiniteInput)
        );
        assert_eq!(
            t_interval(0.0, -1.0, 10, 0.95),
            Err(StatsError::NonFiniteInput)
        );
        // Zero variance degenerates to a point interval.
        assert_eq!(t_interval(5.0, 0.0, 10, 0.95), Ok((5.0, 5.0)));
    }

    #[test]
    fn welch_interval_matches_hand_computation() {
        let a = [27.5, 21.0, 19.0, 23.6, 17.0, 17.9, 16.9, 20.1, 21.9, 22.6];
        let b = [17.2, 20.8, 19.5, 18.5, 16.4, 17.7, 16.9, 19.3, 19.1, 17.9];
        let mut wa = Welford::new();
        wa.extend(&a);
        let mut wb = Welford::new();
        wb.extend(&b);
        let w = welch_interval(&wa, &wb, 0.95).unwrap();
        // Hand computation: diff = 2.42, se = 1.133559,
        // Welch-Satterthwaite df = 11.94626.
        assert_close(f64::midpoint(w.lo, w.hi), 2.42, 1e-9);
        assert_close(w.df, 11.94626, 1e-5);
        let t_stat = (w.hi - w.lo) / 2.0 / 1.133_558_7;
        // Brackets the table values t_{0.975, 12} = 2.17881 and
        // t_{0.975, 11} = 2.20099.
        assert!(t_stat > 2.17881 && t_stat < 2.20099, "t_stat {t_stat}");
        assert_close(t_cdf(t_stat, w.df), 0.975, 1e-6);
    }

    #[test]
    fn welch_constant_samples_and_validation() {
        let mut a = Welford::new();
        a.extend(&[7.0; 5]);
        let mut b = Welford::new();
        b.extend(&[7.0; 4]);
        assert_eq!(welch_interval(&a, &b, 0.95).unwrap(), WelchInterval {
            lo: 0.0,
            hi: 0.0,
            df: 0.0
        });
        let single = Welford::new();
        assert_eq!(
            welch_interval(&single, &b, 0.95),
            Err(StatsError::TooFewSamples(0))
        );
        assert_eq!(
            welch_interval(&a, &b, 0.0),
            Err(StatsError::InvalidConfidence(0.0))
        );
    }

    #[test]
    fn random_effects_matches_hand_computation() {
        let group = |mean, se2| GroupMean { mean, se2 };
        // Four balanced groups (se2 = 1) at 10, 12, 11, 13: fixed-effects
        // mean 11.5, Q = 5, C = 3, tau2 = (5 - 3) / 3 = 2/3; equal
        // random-effects weights 0.6 leave the mean at 11.5 with
        // se2 = 1 / 2.4; the half-width is t_{0.975, 3} * sqrt(1 / 2.4).
        let re = random_effects_interval(
            &[
                group(10.0, 1.0),
                group(12.0, 1.0),
                group(11.0, 1.0),
                group(13.0, 1.0),
            ],
            0.95,
        )
        .unwrap();
        assert_close(re.tau2, 2.0 / 3.0, 1e-12);
        assert_close(re.mean, 11.5, 1e-12);
        assert_close(re.se2, 1.0 / 2.4, 1e-12);
        assert_close(re.converged_se2, 1.0 / 6.0, 1e-12);
        assert_close(
            (re.hi - re.lo) / 2.0,
            3.182_45 * (1.0 / 2.4f64).sqrt(),
            1e-4,
        );
        assert_close(f64::midpoint(re.lo, re.hi), 11.5, 1e-12);
        // Q = 5 on three degrees of freedom is a positive tau2 the
        // truncation keeps, yet far from heterogeneity at the 0.1%
        // level (critical 16.266): a placement stop needs the test,
        // not tau2.
        assert_close(re.q, 5.0, 1e-12);
        assert!(!heterogeneous(re.q, 4));
        assert!(heterogeneous(HETEROGENEITY_Q_CRITICAL[2] + 1e-3, 4));
        assert!(heterogeneous(HETEROGENEITY_Q_CRITICAL[0] + 1e-3, 2));
        // Seven degrees of freedom is the table's last entry; a pool
        // beyond it reads the same value.
        assert!(!heterogeneous(HETEROGENEITY_Q_CRITICAL[6], 8));
        assert!(heterogeneous(HETEROGENEITY_Q_CRITICAL[6] + 1e-3, 8));

        // Agreeing groups: Q below K - 1 truncates tau2 to zero, the
        // weights turn fixed-effects, and the t multiplier on K - 1
        // degrees of freedom still exceeds the normal quantile.
        let agree = random_effects_interval(
            &[
                group(10.0, 1.0),
                group(10.2, 1.0),
                group(9.9, 1.0),
                group(10.1, 1.0),
            ],
            0.95,
        )
        .unwrap();
        assert_eq!(agree.tau2, 0.0);
        assert_close(agree.mean, 10.05, 1e-12);
        assert_close(agree.se2, 0.25, 1e-12);
        assert_eq!(agree.converged_se2, 0.0);
        assert!((agree.hi - agree.lo) / 2.0 > 1.96 * 0.5);

        // Two groups, K - 1 = 1 degree of freedom: t_{0.975, 1} = 12.706.
        // The precise group dominates: Q stays under 1, tau2 truncates
        // to zero, and the interval is the fixed-effects one widened by
        // the one-degree-of-freedom multiplier.
        let two = random_effects_interval(&[group(10.0, 1.0), group(20.0, 100.0)], 0.95).unwrap();
        assert_eq!(two.tau2, 0.0);
        assert_close(two.mean, 10.2 / 1.01, 1e-12);
        assert_close(two.se2, 1.0 / 1.01, 1e-12);
        assert_close(
            (two.hi - two.lo) / 2.0,
            12.706_20 * (1.0 / 1.01f64).sqrt(),
            1e-4,
        );
    }

    #[test]
    fn random_effects_validates_input() {
        let group = |mean, se2| GroupMean { mean, se2 };
        let good = [group(1.0, 1.0), group(2.0, 1.0)];
        assert_eq!(
            random_effects_interval(&good, 1.0),
            Err(StatsError::InvalidConfidence(1.0))
        );
        assert_eq!(
            random_effects_interval(&good[..1], 0.95),
            Err(StatsError::TooFewSamples(1))
        );
        assert_eq!(
            random_effects_interval(&[], 0.95),
            Err(StatsError::TooFewSamples(0))
        );
        assert_eq!(
            random_effects_interval(&[group(f64::NAN, 1.0), group(2.0, 1.0)], 0.95),
            Err(StatsError::NonFiniteInput)
        );
        assert_eq!(
            random_effects_interval(&[group(1.0, -1.0), group(2.0, 1.0)], 0.95),
            Err(StatsError::NonFiniteInput)
        );
        // A group without spread cannot inform the pool.
        assert_eq!(
            random_effects_interval(&[group(1.0, 0.0), group(2.0, 1.0)], 0.95),
            Err(StatsError::ZeroStandardError)
        );
    }

    #[test]
    fn slice_fns_do_not_panic_on_non_finite() {
        let s = [1.0, f64::NAN, 3.0];
        assert!(percentile(&s, 50.0).is_nan());
        assert!(mad(&s).is_nan());
        let _ = tukey_fences(&s, 1.0);
        let _ = tukey_trim(&s, 1.0);
        let _ = fenced_extremes(&s, 1.0);
    }
}
