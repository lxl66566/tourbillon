//! Confirmation draws and per-copy agreement of the comparison engine
//! (DESIGN sections 5.3 and 5.5).

use super::pair::CopyEvidence;
use crate::{
    error::Error,
    types::{ConfirmDraw, Confirmation, InconclusiveReason, MeasureConfig, Verdict},
};

/// Magnitude agreement of two percent effects (DESIGN section 5.3):
/// `|a - b| <= CONFIRM_MAGNITUDE_TOL * max(|a|, |b|)`, the shared
/// predicate of the confirmation draw between processes and the
/// copy-agreement rule within one duplicated draw. A zero baseline
/// mean degenerates both percents to zero, and zero against zero
/// agrees, leaving the sign check to decide.
fn magnitudes_agree(a: f64, b: f64) -> bool {
    (a - b).abs() <= CONFIRM_MAGNITUDE_TOL * a.abs().max(b.abs())
}

/// Whether the per-copy percent effects of a duplicated draw agree:
/// same sign (zero agrees with any sign) and magnitudes within the
/// confirmation tolerance of the largest. This is the table's
/// layout-sensitivity hint (the `copies range` annotation), a
/// descriptive heuristic; verdict settling is
/// [`settle_copies`], which requires a copy's CI to exclude the pooled
/// effect. An empty or single-entry list agrees.
#[must_use]
pub fn copies_agree(pcts: &[f64]) -> bool {
    let Some(&largest) = pcts.iter().max_by(|a, b| a.abs().total_cmp(&b.abs())) else {
        return true;
    };
    pcts.iter().all(|&p| {
        (p == 0.0 || largest == 0.0 || p.signum() == largest.signum())
            && magnitudes_agree(p, largest)
    })
}

/// Smallest and largest per-copy percent effect; `(0.0, 0.0)` for
/// fewer than two entries.
#[must_use]
pub fn copies_range(pcts: &[f64]) -> (f64, f64) {
    let Some(&first) = pcts.first() else {
        return (0.0, 0.0);
    };
    pcts.iter()
        .fold((first, first), |(lo, hi), &p| (lo.min(p), hi.max(p)))
}

/// Settle a duplicated draw's change verdict against its per-copy
/// evidence (DESIGN section 5.3): placement bias perturbs a copy's
/// percents the way a fresh process perturbs the whole draw, so a
/// change verdict requires the pooled effect to survive every measured
/// copy. A copy contradicts it when the per-copy percents disagree in
/// sign or magnitude (the confirmation tolerance, as rendered by
/// [`copies_agree`]) and the copy's own CI statistically confirms the
/// disagreement by fully excluding the pooled diff. Both halves are
/// load-bearing: per-copy point estimates built from a handful of
/// pairs jitter far beyond the tolerance, and downgrading on jitter
/// alone turns real regressions into silent `inconclusive (placement)`
/// rows, while a tight CI alone flags the small per-copy divergences
/// that every duplicated draw carries. `Unchanged` and `Inconclusive`
/// verdicts stand, and an unduplicated draw (no copy evidence) is
/// untouched.
#[must_use]
pub(super) fn settle_copies(
    verdict: Verdict,
    copies: &[CopyEvidence],
    pooled_diff: f64,
) -> (Verdict, Option<InconclusiveReason>) {
    let pcts: Vec<f64> = copies.iter().map(|copy| copy.pct).collect();
    let contradicts = !copies_agree(&pcts)
        && copies.iter().any(|copy| {
            copy.ci
                .is_some_and(|(lo, hi)| hi < pooled_diff || lo > pooled_diff)
        });
    if matches!(verdict, Verdict::Improved | Verdict::Regressed) && contradicts {
        (Verdict::Inconclusive, Some(InconclusiveReason::Placement))
    } else {
        (verdict, None)
    }
}

/// Fraction of `max_time_ns` a first draw may cost to earn a
/// confirmation draw.
const CONFIRM_BUDGET_DIVISOR: u64 = 4;

/// Fixed spawn-cost floor added to the first draw's wall time in the
/// confirmation budget: the redraw pays two process spawns (exec,
/// dynamic linking, plan construction, handshake) per copy on top of
/// the repeated measurement.
const SPAWN_FLOOR_NS: u64 = 30_000_000;

/// Probe-cost floor per copy in slice multiples: a redraw re-probes
/// every worker, and one probe costs up to the priming round plus five
/// doubling rounds, each at `slice_ns` scale — two arms per copy. With
/// this floor in the budget, a raised `--slice` can no longer make the
/// projected draw cost (probes scale with it) outgrow the actual draw
/// while the budget still projects it as free.
const PROBE_FLOOR_SLICES: u64 = 6;

/// Magnitude tolerance of the confirmation: the two draws agree when
/// `|pct1 - pct2| <= CONFIRM_MAGNITUDE_TOL * max(|pct1|, |pct2|)`
/// (magnitudes within a factor of about two). Placement bias perturbs
/// both the sign and the magnitude of the effect, while genuine effects
/// are magnitude-stable across draws, so sign agreement alone would
/// keep a verdict whose headline number is placement-dependent. A zero
/// baseline mean degenerates both percents to zero, and zero against
/// zero agrees under this rule, leaving verdict equality to decide.
const CONFIRM_MAGNITUDE_TOL: f64 = 0.5;

/// Settle a change verdict against independent code-layout draws.
///
/// The per-process placement of the two bodies is a fixed effect: identical
/// machine code at two addresses has measured from about one percent to a
/// 1.9x difference. Interleaving cancels drift, and more pairs only tighten
/// the CI around a biased mean. A change verdict (`Improved`/`Regressed`)
/// is therefore confirmed when `redraw`, the same measurement in a fresh
/// process (a new address-space placement), reproduces both its verdict
/// and its magnitude; any other reply downgrades it to `Inconclusive`.
/// `Unchanged` and `Inconclusive` stand as measured. `draws` redraws run
/// under that rule (`--confirm-draws`, default 1): a false verdict whose
/// per-draw survival probability is `p` survives `K` draws with
/// probability `p^K`, so strict gates pay for extra draws. `draws == 0`
/// disables the confirmation.
///
/// The returned record tells what happened ([`Confirmation`]); the caller
/// derives the settled verdict from it. `None` means no confirmation was
/// attempted. Each redraw costs about the first draw plus two process
/// spawns per copy and one probe sequence per copy of both arms — a
/// duplicated pair redraws through one worker pair per copy, and every
/// worker re-probes before sampling — so the whole sequence runs only
/// while `draws` times that projected cost stays within
/// `max_time_ns / CONFIRM_BUDGET_DIVISOR`:
/// light bodies always confirm, and an expensive draw keeps its
/// single-draw verdict instead of multiplying a long measurement. The
/// rule is all-or-nothing: the requested draw count runs in full or the
/// confirmation is `Skipped`, so the recorded draw count never quietly
/// falls short of the survival math.
pub fn confirm_verdict(
    first: Verdict,
    first_pct: f64,
    first_cost_ns: u64,
    copies: usize,
    draws: usize,
    cfg: &MeasureConfig,
    mut redraw: impl FnMut() -> Result<ConfirmDraw, Error>,
) -> Option<Confirmation> {
    if !matches!(first, Verdict::Improved | Verdict::Regressed) || draws == 0 {
        return None;
    }
    let copies = copies.max(1) as u64;
    let spawn_floor_ns = SPAWN_FLOOR_NS.saturating_mul(copies);
    // Every redraw probes every copy of both arms before sampling.
    let probe_floor_ns = cfg
        .slice_ns
        .saturating_mul(PROBE_FLOOR_SLICES)
        .saturating_mul(2)
        .saturating_mul(copies);
    let per_draw_ns = first_cost_ns
        .saturating_add(spawn_floor_ns)
        .saturating_add(probe_floor_ns);
    if per_draw_ns.saturating_mul(draws as u64) > cfg.max_time_ns / CONFIRM_BUDGET_DIVISOR {
        return Some(Confirmation::Skipped);
    }
    let mut completed: Vec<ConfirmDraw> = Vec::with_capacity(draws);
    for _ in 0..draws {
        match redraw() {
            // The failure is environmental (spawn, protocol, worker
            // crash): it decides nothing about the verdict, which stands.
            Err(err) => {
                return Some(Confirmation::Failed {
                    reason: err.to_string(),
                    draws: completed,
                });
            },
            Ok(draw) => {
                let agrees = draw.verdict == first && magnitudes_agree(draw.pct, first_pct);
                completed.push(draw);
                if !agrees {
                    return Some(Confirmation::Unconfirmed {
                        second_verdict: draw.verdict,
                        second_pct: draw.pct,
                        second_ci: draw.ci,
                        draws: completed,
                    });
                }
            },
        }
    }
    let last = completed[completed.len() - 1];
    Some(Confirmation::Confirmed {
        second_pct: last.pct,
        second_ci: last.ci,
        draws: completed,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Timer;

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

    #[test]
    fn copies_agree_requires_sign_and_magnitude() {
        // Agreement: same sign, magnitudes within the tolerance of the
        // largest (0.5x here).
        assert!(copies_agree(&[]), "no copies measured");
        assert!(copies_agree(&[10.0]), "a single copy agrees with itself");
        assert!(copies_agree(&[10.0, 12.0, 8.0]));
        assert!(copies_agree(&[-10.0, -12.0, -8.0]), "negative signs agree");
        // Sign disagreement.
        assert!(!copies_agree(&[10.0, -10.0]));
        assert!(!copies_agree(&[10.0, 12.0, -0.1]));
        // Magnitude disagreement against the largest copy; zero is a
        // magnitude like any other (only zero against zero agrees, the
        // degenerate zero-baseline case).
        assert!(!copies_agree(&[10.0, 40.0]));
        assert!(!copies_agree(&[10.0, 12.0, 60.0]));
        assert!(!copies_agree(&[0.0, 10.0]));
        assert!(!copies_agree(&[0.0, -10.0]));
        // Zero agrees on sign with anything, and zero against zero agrees.
        assert!(copies_agree(&[0.0, 0.0]));
    }

    #[test]
    fn copies_range_spans_min_to_max() {
        assert_eq!(copies_range(&[]), (0.0, 0.0));
        assert_eq!(copies_range(&[7.0]), (7.0, 7.0));
        assert_eq!(copies_range(&[10.0, -40.0, 12.0]), (-40.0, 12.0));
    }

    /// One per-copy evidence entry, for `settle_copies` assertions.
    fn copy(pct: f64, pairs: usize, ci: Option<(f64, f64)>) -> CopyEvidence {
        CopyEvidence { pct, pairs, ci }
    }

    #[test]
    fn settle_copies_downgrades_change_verdicts_a_copy_ci_excludes() {
        // A copy whose CI fully excludes the pooled diff contradicts
        // the pooled effect: the change verdict downgrades and names
        // the reason.
        let copies = &[
            copy(10.0, 8, Some((9.0, 11.0))),
            copy(-2.0, 8, Some((-2.5, -1.5))),
        ];
        assert_eq!(
            settle_copies(Verdict::Regressed, copies, 1.0),
            (Verdict::Inconclusive, Some(InconclusiveReason::Placement))
        );
        // A copy whose CI still covers the pooled effect does not
        // contradict it, however far its point estimate drifted: the
        // sign and magnitude tolerance alone never downgrades.
        let copies = &[
            copy(-10.0, 8, Some((-50.0, 30.0))),
            copy(12.0, 8, Some((10.0, 14.0))),
        ];
        assert_eq!(
            settle_copies(Verdict::Regressed, copies, 11.0),
            (Verdict::Regressed, None)
        );
        // And a tight CI alone does not either: a copy whose percent
        // stays within the tolerance keeps the verdict even when its
        // interval excludes the pooled effect.
        let copies = &[
            copy(12.0, 8, Some((11.9, 12.1))),
            copy(10.0, 8, Some((9.9, 10.1))),
        ];
        assert_eq!(
            settle_copies(Verdict::Regressed, copies, 11.0),
            (Verdict::Regressed, None)
        );
        // Copies without an interval (a single pair, or a zero variance)
        // carry no spread information and never downgrade.
        let copies = &[copy(10.0, 1, None), copy(-10.0, 2, None)];
        assert_eq!(
            settle_copies(Verdict::Regressed, copies, 1.0),
            (Verdict::Regressed, None)
        );
        // Non-change verdicts stand without a reason, and an
        // unduplicated draw carries no copy evidence and is untouched.
        let copies = &[copy(-10.0, 8, Some((-11.0, -9.0)))];
        assert_eq!(
            settle_copies(Verdict::Unchanged, copies, 1.0),
            (Verdict::Unchanged, None)
        );
        assert_eq!(
            settle_copies(Verdict::Inconclusive, copies, 1.0),
            (Verdict::Inconclusive, None)
        );
        assert_eq!(
            settle_copies(Verdict::Regressed, &[], 1.0),
            (Verdict::Regressed, None)
        );
    }

    #[test]
    fn confirm_verdict_spawn_floor_scales_with_copies() {
        // A duplicated redraw spawns one worker pair per copy, so the
        // budget gate adds the spawn floor per copy: the same first-draw
        // cost attempts for one copy and skips for four.
        let skipped = confirm_verdict(
            Verdict::Regressed,
            1.0,
            29_999_999,
            4,
            1,
            &cfg(240_000_000),
            || panic!("no confirmation draw"),
        );
        assert_eq!(skipped, Some(Confirmation::Skipped));
        let attempted = confirm_verdict(
            Verdict::Regressed,
            1.0,
            29_999_999,
            1,
            1,
            &cfg(260_000_000),
            || {
                Ok(ConfirmDraw {
                    verdict: Verdict::Regressed,
                    pct: 1.0,
                    ci: (0.0, 2.0),
                })
            },
        );
        assert!(
            matches!(attempted, Some(Confirmation::Confirmed { .. })),
            "{attempted:?}"
        );
    }

    #[test]
    fn confirm_verdict_budget_counts_the_redraw_probes() {
        // Every redraw probes each copy of both arms before sampling,
        // and one probe costs up to six slice-scale rounds: with a big
        // slice, the probe floor alone can exceed the budget even
        // though the first draw itself was cheap. The projected cost
        // must count it, or a raised --slice would buy redraws whose
        // probes do not fit.
        let big_slice = MeasureConfig {
            slice_ns: 100_000_000,
            ..cfg(240_000_000)
        };
        let skipped = confirm_verdict(Verdict::Regressed, 1.0, 0, 1, 1, &big_slice, || {
            panic!("no confirmation draw")
        });
        assert_eq!(skipped, Some(Confirmation::Skipped));
        let small = MeasureConfig {
            slice_ns: 1_000,
            ..cfg(240_000_000)
        };
        let attempted = confirm_verdict(Verdict::Regressed, 1.0, 0, 1, 1, &small, || {
            Ok(ConfirmDraw {
                verdict: Verdict::Regressed,
                pct: 1.0,
                ci: (0.0, 2.0),
            })
        });
        assert!(
            matches!(attempted, Some(Confirmation::Confirmed { .. })),
            "{attempted:?}"
        );
    }

    #[test]
    fn confirm_verdict_keeps_non_change_verdicts_without_redraw() {
        for verdict in [Verdict::Unchanged, Verdict::Inconclusive] {
            let record = confirm_verdict(verdict, 1.0, 0, 1, 1, &cfg(10_000), || {
                panic!("no confirmation draw for {verdict:?}")
            });
            assert_eq!(record, None);
        }
    }

    #[test]
    fn confirm_verdict_skips_expensive_draws() {
        // The budget gate compares the first draw's wall time plus the
        // spawn floor against a quarter of the cap: the redraw pays one
        // more draw plus two process spawns on top of the first.
        let skipped = confirm_verdict(
            Verdict::Regressed,
            1.0,
            30_000_001,
            1,
            1,
            &cfg(240_000_000),
            || panic!("no confirmation draw"),
        );
        assert_eq!(skipped, Some(Confirmation::Skipped));
        let attempted = confirm_verdict(
            Verdict::Regressed,
            1.0,
            29_999_999,
            1,
            1,
            &cfg(300_000_000),
            || {
                Ok(ConfirmDraw {
                    verdict: Verdict::Unchanged,
                    pct: 0.0,
                    ci: (0.0, 0.0),
                })
            },
        );
        assert!(
            matches!(attempted, Some(Confirmation::Unconfirmed { .. })),
            "{attempted:?}"
        );
    }

    #[test]
    fn confirm_verdict_requires_the_same_verdict_on_redraw() {
        let draw = |verdict, pct| ConfirmDraw {
            verdict,
            pct,
            ci: (pct - 0.2, pct + 0.2),
        };
        for (second, expected) in [
            (
                draw(Verdict::Regressed, 1.6),
                Some(Confirmation::Confirmed {
                    second_pct: 1.6,
                    second_ci: (1.6 - 0.2, 1.6 + 0.2),
                    draws: vec![draw(Verdict::Regressed, 1.6)],
                }),
            ),
            (
                draw(Verdict::Improved, -1.6),
                Some(Confirmation::Unconfirmed {
                    second_verdict: Verdict::Improved,
                    second_pct: -1.6,
                    second_ci: (-1.6 - 0.2, -1.6 + 0.2),
                    draws: vec![draw(Verdict::Improved, -1.6)],
                }),
            ),
            (
                draw(Verdict::Unchanged, 0.0),
                Some(Confirmation::Unconfirmed {
                    second_verdict: Verdict::Unchanged,
                    second_pct: 0.0,
                    second_ci: (-0.2, 0.2),
                    draws: vec![draw(Verdict::Unchanged, 0.0)],
                }),
            ),
        ] {
            let record =
                confirm_verdict(Verdict::Regressed, 1.6, 0, 1, 1, &cfg(240_000_000), || {
                    Ok(second)
                });
            assert_eq!(record, expected, "second draw {second:?}");
        }
    }

    #[test]
    fn confirm_verdict_requires_magnitude_agreement() {
        let confirm = |first_pct, second_pct| {
            confirm_verdict(
                Verdict::Regressed,
                first_pct,
                0,
                1,
                1,
                &cfg(240_000_000),
                || {
                    Ok(ConfirmDraw {
                        verdict: Verdict::Regressed,
                        pct: second_pct,
                        ci: (second_pct - 0.2, second_pct + 0.2),
                    })
                },
            )
        };
        // Same verdict, magnitudes within the tolerance: confirmed.
        for (first_pct, second_pct) in [(1.6, 1.1), (2.0, 3.9), (-3.0, -4.4)] {
            assert!(
                matches!(
                    confirm(first_pct, second_pct),
                    Some(Confirmation::Confirmed { .. })
                ),
                "{first_pct} vs {second_pct} must agree"
            );
        }
        // Same verdict, magnitudes beyond the tolerance: downgraded.
        for (first_pct, second_pct) in [(1.6, 0.4), (2.0, 6.1), (-3.0, -10.0), (1.0, 0.0)] {
            assert!(
                matches!(
                    confirm(first_pct, second_pct),
                    Some(Confirmation::Unconfirmed { .. })
                ),
                "{first_pct} vs {second_pct} must disagree"
            );
        }
        // Both percents degenerate to zero (a zero baseline mean):
        // verdict equality alone decides.
        let record = confirm_verdict(Verdict::Improved, 0.0, 0, 1, 1, &cfg(240_000_000), || {
            Ok(ConfirmDraw {
                verdict: Verdict::Improved,
                pct: 0.0,
                ci: (0.0, 0.0),
            })
        });
        assert_eq!(
            record,
            Some(Confirmation::Confirmed {
                second_pct: 0.0,
                second_ci: (0.0, 0.0),
                draws: vec![ConfirmDraw {
                    verdict: Verdict::Improved,
                    pct: 0.0,
                    ci: (0.0, 0.0),
                }],
            })
        );
    }

    #[test]
    fn confirm_verdict_records_a_failed_draw() {
        let record = confirm_verdict(Verdict::Improved, 1.0, 0, 1, 1, &cfg(240_000_000), || {
            Err(Error::Worker("crashed".to_owned()))
        });
        let Some(Confirmation::Failed { reason, .. }) = &record else {
            panic!("expected a failed record, got {record:?}");
        };
        assert!(reason.contains("crashed"), "{reason}");
    }

    #[test]
    fn confirm_verdict_runs_every_requested_draw() {
        // Three draws all reproduce the verdict and the magnitude: the
        // record carries all three, `second_*` describing the last.
        let drawn = std::cell::RefCell::new(0);
        let record = confirm_verdict(
            Verdict::Regressed,
            1.6,
            0,
            1,
            3,
            &cfg(1_200_000_000),
            || {
                let i = *drawn.borrow();
                *drawn.borrow_mut() += 1;
                Ok(ConfirmDraw {
                    verdict: Verdict::Regressed,
                    pct: 1.6 + f64::from(i) * 0.1,
                    ci: (1.4, 1.8),
                })
            },
        );
        let Some(Confirmation::Confirmed {
            second_pct, draws, ..
        }) = record
        else {
            panic!("expected a confirmed record");
        };
        assert_eq!(draws.len(), 3);
        assert_eq!(*drawn.borrow(), 3, "every requested draw ran");
        assert_eq!(second_pct, 1.8, "`second_*` describe the last draw");
    }

    #[test]
    fn confirm_verdict_downgrades_on_any_draw_disagreement() {
        // The second of three draws flips sign: the verdict is
        // downgraded, `second_*` describe the first dissenter, and the
        // draws list carries the sweep up to and including it.
        let drawn = std::cell::RefCell::new(0);
        let record = confirm_verdict(
            Verdict::Regressed,
            1.6,
            0,
            1,
            3,
            &cfg(1_200_000_000),
            || {
                let i = *drawn.borrow();
                *drawn.borrow_mut() += 1;
                let pct = if i == 1 { -1.6 } else { 1.6 };
                Ok(ConfirmDraw {
                    verdict: if i == 1 { Verdict::Improved } else { Verdict::Regressed },
                    pct,
                    ci: (pct - 0.2, pct + 0.2),
                })
            },
        );
        let Some(Confirmation::Unconfirmed {
            second_verdict,
            second_pct,
            draws,
            ..
        }) = record
        else {
            panic!("expected an unconfirmed record");
        };
        assert_eq!(second_verdict, Verdict::Improved);
        assert_eq!(second_pct, -1.6);
        assert_eq!(draws.len(), 2, "the sweep stops at the first dissenter");
    }

    #[test]
    fn confirm_verdict_budget_covers_the_whole_sequence() {
        // The gate multiplies the projected per-draw cost by the draw
        // count: a draw affordable once skips when three would not fit,
        // all-or-nothing so the recorded draw count never quietly falls
        // short of the requested count.
        let skipped = confirm_verdict(
            Verdict::Regressed,
            1.0,
            29_999_999,
            1,
            3,
            &cfg(260_000_000),
            || panic!("no confirmation draw"),
        );
        assert_eq!(skipped, Some(Confirmation::Skipped));
    }

    #[test]
    fn confirm_verdict_zero_draws_disable_the_confirmation() {
        let record = confirm_verdict(Verdict::Regressed, 1.0, 0, 1, 0, &cfg(240_000_000), || {
            panic!("no confirmation draw")
        });
        assert_eq!(record, None);
    }
}
