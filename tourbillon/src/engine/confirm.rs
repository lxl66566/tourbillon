//! Confirmation draws and per-copy agreement of the comparison engine.

use crate::{
    error::Error,
    types::{ConfirmDraw, ConfirmPath, Confirmation, MeasureConfig, Verdict},
};

/// Magnitude agreement of two percent effects:
/// `|a - b| <= CONFIRM_MAGNITUDE_TOL * max(|a|, |b|)`, the shared
/// predicate of the confirmation draw between processes and of the
/// table's copy-range hint within one duplicated draw. A zero baseline
/// mean degenerates both percents to zero, and zero against zero
/// agrees, leaving the sign check to decide.
fn magnitudes_agree(a: f64, b: f64) -> bool {
    (a - b).abs() <= CONFIRM_MAGNITUDE_TOL * a.abs().max(b.abs())
}

/// Whether the per-copy percent effects of a duplicated draw agree:
/// same sign (zero agrees with any sign) and magnitudes within the
/// confirmation tolerance of the largest. This is the table's
/// layout-sensitivity hint (the `copies range` annotation), a
/// descriptive heuristic; the verdict rests on the random-effects
/// interval over the per-copy means, which carries the between-copy
/// spread. An empty or single-entry list agrees.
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

/// Fraction of `max_time_ns` the confirmation sequence may cost: the
/// requested draws run in full while `draws` times the projected
/// per-draw cost stays within it.
const CONFIRM_BUDGET_DIVISOR: u64 = 4;

/// Fixed spawn-cost floor per layout copy (one worker pair) the
/// fresh-process path adds to the first draw's wall time in the
/// confirmation budget: every redraw spawns its workers fresh — exec,
/// dynamic linking, plan construction and the hello handshake — before
/// the first sample, whatever the arms measure. Measured at about 1-2 ms
/// per copy on Linux (repeated eight-copy redraws, release and
/// unoptimized binaries alike); held roughly ten times above that
/// because CI platforms create processes several times slower (most of
/// all on Windows). The in-process path pays no spawn floor: its cost
/// is the sampling alone.
const SPAWN_FLOOR_NS: u64 = 15_000_000;

/// Magnitude tolerance of the confirmation: the two draws agree when
/// `|pct1 - pct2| <= CONFIRM_MAGNITUDE_TOL * max(|pct1|, |pct2|)`
/// (magnitudes within a factor of about two). Placement bias perturbs
/// both the sign and the magnitude of the effect, while genuine effects
/// are magnitude-stable across draws, so sign agreement alone would
/// keep a verdict whose headline number is placement-dependent. A zero
/// baseline mean degenerates both percents to zero, and zero against
/// zero agrees under this rule, leaving verdict equality to decide.
const CONFIRM_MAGNITUDE_TOL: f64 = 0.5;

/// Settle a change verdict against independent confirmation draws.
///
/// The per-process placement of the two bodies is a fixed effect: identical
/// machine code at two addresses has measured from about one percent to a
/// 1.9x difference. Interleaving cancels drift, and more pairs only tighten
/// the CI around a biased mean. A change verdict (`Improved`/`Regressed`)
/// is therefore confirmed when `redraw` — the same measurement again,
/// executed per `path` — reproduces both its verdict and its magnitude;
/// any other reply downgrades it to `Inconclusive`.
/// `Unchanged` and `Inconclusive` stand as measured. `draws` redraws run
/// under that rule (`--confirm-draws`, default 1): a false verdict whose
/// per-draw survival probability is `p` survives `K` draws with
/// probability `p^K`, so strict gates pay for extra draws. `draws == 0`
/// disables the confirmation.
///
/// `path` picks the redraw's execution and the record's grade
/// ([`ConfirmPath`]): a fresh-process redraw repeats the first draw's
/// measurement in freshly spawned workers, one pair of processes per
/// layout copy — a new address-space placement per draw; an in-process
/// redraw reruns the pair loop over freshly built bodies of the same
/// compiled layout copies, resampling the measurement noise and drift
/// but never the process-level placement. The pair redraw runs at the
/// first draw's iteration counts and primes its bodies the way the
/// first draw primed its copies, and a `--compare` redraw repeats the
/// probe its first draw's cost already carries, so the projected cost
/// of a draw is the first draw's wall time plus — on the fresh-process
/// path only — `SPAWN_FLOOR_NS` per copy. The whole sequence runs only
/// while `draws` times that cost stays within
/// `max_time_ns / CONFIRM_BUDGET_DIVISOR`:
/// light bodies always confirm, and an expensive draw keeps its
/// single-draw verdict instead of multiplying a long measurement. The
/// rule is all-or-nothing: the requested draw count runs in full or the
/// confirmation is `Skipped`, so the recorded draw count never quietly
/// falls short of the survival math.
///
/// The returned record tells what happened ([`Confirmation`]); the caller
/// derives the settled verdict from it. `None` means no confirmation was
/// attempted.
pub fn confirm_verdict(
    first: Verdict,
    first_pct: f64,
    first_cost_ns: u64,
    copies: usize,
    draws: usize,
    cfg: &MeasureConfig,
    path: ConfirmPath,
    mut redraw: impl FnMut() -> Result<ConfirmDraw, Error>,
) -> Option<Confirmation> {
    if !matches!(first, Verdict::Improved | Verdict::Regressed) || draws == 0 {
        return None;
    }
    let copies = copies.max(1) as u64;
    // The projected cost of one redraw: the first draw's wall time plus,
    // on the fresh-process path, the spawn floor per layout copy — one
    // worker pair per copy, each spawned and primed before its first
    // sample. An in-process redraw reruns the pair loop over bodies of
    // the same compiled copies, so its cost is the sampling alone.
    let per_draw_ns = match path {
        ConfirmPath::FreshProcess => {
            first_cost_ns.saturating_add(SPAWN_FLOOR_NS.saturating_mul(copies))
        },
        ConfirmPath::InProcess => first_cost_ns,
    };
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
                    // The record's grade names the path the disagreement
                    // was settled on: a fresh-process draw resamples the
                    // process-level placement, an in-process one does
                    // not.
                    let dissenter = completed[completed.len() - 1];
                    return Some(match path {
                        ConfirmPath::FreshProcess => Confirmation::Unconfirmed {
                            second_verdict: dissenter.verdict,
                            second_pct: dissenter.pct,
                            second_ci: dissenter.ci,
                            draws: completed,
                        },
                        ConfirmPath::InProcess => Confirmation::UnconfirmedInProcess {
                            second_verdict: dissenter.verdict,
                            second_pct: dissenter.pct,
                            second_ci: dissenter.ci,
                            draws: completed,
                        },
                    });
                }
            },
        }
    }
    let last = completed[completed.len() - 1];
    Some(match path {
        ConfirmPath::FreshProcess => Confirmation::Confirmed {
            second_pct: last.pct,
            second_ci: last.ci,
            draws: completed,
        },
        ConfirmPath::InProcess => Confirmation::ConfirmedInProcess {
            second_pct: last.pct,
            second_ci: last.ci,
            draws: completed,
        },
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

    #[test]
    fn confirm_verdict_spawn_floor_scales_with_copies() {
        // A duplicated redraw spawns one worker pair per copy, so the
        // budget gate adds the spawn floor per copy: the same free first
        // draw attempts for one copy and skips for eight, where the
        // eight floors overrun the quarter of the cap.
        let cap = SPAWN_FLOOR_NS
            .saturating_mul(8)
            .saturating_mul(CONFIRM_BUDGET_DIVISOR)
            .saturating_sub(1);
        let skipped = confirm_verdict(
            Verdict::Regressed,
            1.0,
            0,
            8,
            1,
            &cfg(cap),
            ConfirmPath::FreshProcess,
            || panic!("no confirmation draw"),
        );
        assert_eq!(skipped, Some(Confirmation::Skipped));
        let attempted = confirm_verdict(
            Verdict::Regressed,
            1.0,
            0,
            1,
            1,
            &cfg(cap),
            ConfirmPath::FreshProcess,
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
    fn confirm_verdict_budget_ignores_the_slice() {
        // The redraw never probes: it runs at the first draw's iteration
        // counts, so the slice is no part of the projected cost and a
        // raised --slice leaves the gate where a small one leaves it.
        for slice_ns in [1_000, 100_000_000] {
            let sized = MeasureConfig {
                slice_ns,
                ..cfg(240_000_000)
            };
            let attempted = confirm_verdict(
                Verdict::Regressed,
                1.0,
                0,
                1,
                1,
                &sized,
                ConfirmPath::FreshProcess,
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
                "slice {slice_ns} ns: {attempted:?}"
            );
        }
    }

    #[test]
    fn confirm_verdict_keeps_non_change_verdicts_without_redraw() {
        for verdict in [Verdict::Unchanged, Verdict::Inconclusive] {
            let record = confirm_verdict(
                verdict,
                1.0,
                0,
                1,
                1,
                &cfg(10_000),
                ConfirmPath::FreshProcess,
                || panic!("no confirmation draw for {verdict:?}"),
            );
            assert_eq!(record, None);
        }
    }

    #[test]
    fn confirm_verdict_skips_expensive_draws() {
        // The budget gate compares the first draw's wall time plus the
        // spawn floor against a quarter of the cap: the redraw pays one
        // more draw on top of the first, plus its worker spawns.
        let budget = 60_000_000u64;
        let skipped = confirm_verdict(
            Verdict::Regressed,
            1.0,
            budget - SPAWN_FLOOR_NS + 1,
            1,
            1,
            &cfg(budget * CONFIRM_BUDGET_DIVISOR),
            ConfirmPath::FreshProcess,
            || panic!("no confirmation draw"),
        );
        assert_eq!(skipped, Some(Confirmation::Skipped));
        let attempted = confirm_verdict(
            Verdict::Regressed,
            1.0,
            budget - SPAWN_FLOOR_NS - 1,
            1,
            1,
            &cfg(budget * CONFIRM_BUDGET_DIVISOR),
            ConfirmPath::FreshProcess,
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
            let record = confirm_verdict(
                Verdict::Regressed,
                1.6,
                0,
                1,
                1,
                &cfg(240_000_000),
                ConfirmPath::FreshProcess,
                || Ok(second),
            );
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
                ConfirmPath::FreshProcess,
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
        let record = confirm_verdict(
            Verdict::Improved,
            0.0,
            0,
            1,
            1,
            &cfg(240_000_000),
            ConfirmPath::FreshProcess,
            || {
                Ok(ConfirmDraw {
                    verdict: Verdict::Improved,
                    pct: 0.0,
                    ci: (0.0, 0.0),
                })
            },
        );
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
        let record = confirm_verdict(
            Verdict::Improved,
            1.0,
            0,
            1,
            1,
            &cfg(240_000_000),
            ConfirmPath::FreshProcess,
            || Err(Error::Worker("crashed".to_owned())),
        );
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
            ConfirmPath::FreshProcess,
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
            ConfirmPath::FreshProcess,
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
        let budget = 60_000_000u64;
        let skipped = confirm_verdict(
            Verdict::Regressed,
            1.0,
            budget - SPAWN_FLOOR_NS - 1,
            1,
            3,
            &cfg(budget * CONFIRM_BUDGET_DIVISOR),
            ConfirmPath::FreshProcess,
            || panic!("no confirmation draw"),
        );
        assert_eq!(skipped, Some(Confirmation::Skipped));
    }

    #[test]
    fn confirm_verdict_zero_draws_disable_the_confirmation() {
        let record = confirm_verdict(
            Verdict::Regressed,
            1.0,
            0,
            1,
            0,
            &cfg(240_000_000),
            ConfirmPath::FreshProcess,
            || panic!("no confirmation draw"),
        );
        assert_eq!(record, None);
    }

    #[test]
    fn confirm_verdict_in_process_pays_no_spawn_floor() {
        // An in-process redraw's cost is the sampling alone, so the same
        // budget that the eight spawn floors push over the quarter-cap
        // on the fresh-process path admits the in-process draw, and a
        // zero-cost first draw fits any cap.
        let cap = SPAWN_FLOOR_NS
            .saturating_mul(8)
            .saturating_mul(CONFIRM_BUDGET_DIVISOR)
            .saturating_sub(1);
        let fresh = confirm_verdict(
            Verdict::Regressed,
            1.0,
            0,
            8,
            1,
            &cfg(cap),
            ConfirmPath::FreshProcess,
            || panic!("the fresh-process path keeps its spawn floor"),
        );
        assert_eq!(fresh, Some(Confirmation::Skipped));
        let in_process = confirm_verdict(
            Verdict::Regressed,
            1.0,
            0,
            8,
            1,
            &cfg(cap),
            ConfirmPath::InProcess,
            || {
                Ok(ConfirmDraw {
                    verdict: Verdict::Regressed,
                    pct: 1.0,
                    ci: (0.0, 2.0),
                })
            },
        );
        assert_eq!(
            in_process,
            Some(Confirmation::ConfirmedInProcess {
                second_pct: 1.0,
                second_ci: (0.0, 2.0),
                draws: vec![ConfirmDraw {
                    verdict: Verdict::Regressed,
                    pct: 1.0,
                    ci: (0.0, 2.0),
                }],
            })
        );
    }

    #[test]
    fn confirm_verdict_in_process_records_its_grade_on_disagreement() {
        // An in-process dissenter downgrades the verdict under the
        // in-process grade: the record names the path the disagreement
        // was settled on.
        let record = confirm_verdict(
            Verdict::Regressed,
            1.6,
            0,
            8,
            1,
            &cfg(240_000_000),
            ConfirmPath::InProcess,
            || {
                Ok(ConfirmDraw {
                    verdict: Verdict::Unchanged,
                    pct: 0.0,
                    ci: (0.0, 0.0),
                })
            },
        );
        assert_eq!(
            record,
            Some(Confirmation::UnconfirmedInProcess {
                second_verdict: Verdict::Unchanged,
                second_pct: 0.0,
                second_ci: (0.0, 0.0),
                draws: vec![ConfirmDraw {
                    verdict: Verdict::Unchanged,
                    pct: 0.0,
                    ci: (0.0, 0.0),
                }],
            })
        );
    }
}
