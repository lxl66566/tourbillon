//! Comparison-target resolution and pairing: resolving `--compare` /
//! `--compare-bin` into the stored baseline run, validating the stored
//! baseline entries, and pairing one bench's outcome against its baseline —
//! replay interleave when the baseline executable is cached, the loaded
//! cross-session comparison otherwise.

use std::time::Instant;

use crate::{
    Error, cli, engine, history,
    run::settle_outcome,
    run_meta::elapsed_ns_since,
    types::{BenchMeta, BenchOutcome, ComparisonOutcome, ConfirmPath, MeasureConfig, Note},
};

/// Validated baseline entry of one bench: the
/// stored record must carry this bench's id and a resolvable timing.
/// A degenerate (`too_fast`) baseline has a zero mean, and any positive
/// candidate mean would fake a regressed verdict against it; an id
/// mismatch means a corrupt or misfiled record. Both skip the row's
/// comparison with a warning instead of failing the run.
pub(crate) fn baseline_or_skip(
    stored: Option<history::StoredResult>,
    meta: &BenchMeta,
) -> Option<history::StoredResult> {
    match stored {
        Some(stored) if stored.id != meta.id => {
            eprintln!(
                "warning: baseline entry of `{}` records id `{}`; skipping its comparison",
                meta.id, stored.id
            );
            None
        },
        Some(stored) if stored.outcome.note == Note::TooFast => {
            eprintln!(
                "warning: baseline of `{}` measured below timer resolution; skipping its \
                 comparison",
                meta.id
            );
            None
        },
        stored => stored,
    }
}

/// Resolved comparison target: the stored baseline run — fingerprint,
/// cached executable, recorded plan — that the run's benches pair
/// against.
pub(crate) struct CompareTarget {
    /// Baseline fingerprint.
    pub(crate) fp: history::Fingerprint,
    /// Cached baseline executable for replay interleave; `None` selects
    /// the loaded cross-session fallback.
    pub(crate) exe: Option<std::path::PathBuf>,
    /// Bench ids recorded in the baseline run's `meta.json`: the baseline
    /// binary's plan in dispatch order. The baseline worker's plan index
    /// is resolved by id against this list, so a plan change between
    /// builds can never mispair two different bench bodies.
    pub(crate) bench_ids: Vec<String>,
    /// Candidate executable and fingerprint: worker spawn source and the
    /// `a` side label.
    pub(crate) cand_exe: std::path::PathBuf,
    pub(crate) cand_fp: history::Fingerprint,
}

impl CompareTarget {
    /// Baseline-side plan index for `id`, resolved against the recorded
    /// baseline plan. When the baseline recorded no plan at all (a
    /// missing or unreadable `meta.json`), the candidate's own index
    /// is returned as a positional guess: the worker `hello` handshake
    /// names the bench each side serves, so a plan disagreement aborts
    /// the pairing and downgrades to the loaded comparison instead of
    /// mispairing two bodies — the guess can never pair wrong work.
    /// A recorded plan that does not list `id` stays `None`, so an
    /// edited plan falls back loudly instead of silently guessing.
    pub(crate) fn base_index(&self, id: &str, cand_index: usize) -> Option<usize> {
        if self.bench_ids.is_empty() {
            return Some(cand_index);
        }
        self.bench_ids.iter().position(|bench| bench == id)
    }
}

/// Resolve the run's comparison target from whichever flag named a
/// baseline: `--compare-bin <path>` (an arbitrary binary by path) or
/// `--compare <fp-prefix|latest>` (a stored run). `Ok(None)` measures
/// solo — no flag, a cold-start `latest`, or a `--compare-bin` path with
/// no recorded run; `Err` is reported by the caller with exit 2.
pub(crate) fn resolve_comparison(
    cli: &cli::Cli,
    history: Option<&history::History>,
    fp: Option<history::Fingerprint>,
    exe: Option<&std::path::Path>,
) -> Result<Option<CompareTarget>, Error> {
    if let Some(bin) = cli.compare_bin.as_deref() {
        return compare_bin_target(history, fp, exe, bin, cli.no_replay);
    }
    let Some(spec) = cli.compare.as_deref() else {
        return Ok(None);
    };
    match compare_target(history, fp, exe, spec, cli.no_replay) {
        Ok(target) => Ok(Some(target)),
        Err(err) if spec.eq_ignore_ascii_case("latest") => {
            eprintln!("warning: no previous run to compare against ({err}); measuring solo");
            Ok(None)
        },
        Err(err) => Err(err),
    }
}

/// Resolve `--compare <fp-prefix|latest>` into a [`CompareTarget`].
/// Comparison needs the candidate's own identity,
/// so a stateless run (no history or fingerprint) cannot compare.
fn compare_target(
    history: Option<&history::History>,
    fp: Option<history::Fingerprint>,
    exe: Option<&std::path::Path>,
    spec: &str,
    no_replay: bool,
) -> Result<CompareTarget, Error> {
    let Some((history, cand_fp)) = history.zip(fp) else {
        return Err(Error::Compare(
            "comparison requires a readable history and an executable fingerprint".into(),
        ));
    };
    let Some(cand_exe) = exe else {
        return Err(Error::Compare(
            "comparison requires the running executable's path".into(),
        ));
    };
    let fp = history.resolve_compare(spec)?;
    Ok(CompareTarget {
        // `--no-replay` forces the loaded comparison:
        // restricted CI environments may not execute cached binaries.
        exe: if no_replay { None } else { history.cached_executable(&fp) },
        bench_ids: history.run_bench_ids(&fp),
        fp,
        cand_exe: cand_exe.to_owned(),
        cand_fp,
    })
}

/// Resolve `--compare-bin <path>`: compare against an arbitrary bench
/// binary — a colleague's build, a released artifact — without
/// hand-copying it into the cache. The path is hashed with the same
/// volatile masking as the running executable, so the binary's own
/// fingerprint names its recorded run; the baseline's plan and
/// results are read from history under that fingerprint, and the
/// baseline replay workers spawn from the path itself. Without a
/// recorded run under that fingerprint the run measures solo with a
/// warning: the loaded fallback pairs stored baseline samples against
/// a fresh run, and only a recorded run has the samples. `--no-replay`
/// downgrades to that loaded comparison exactly like with `--compare`.
fn compare_bin_target(
    history: Option<&history::History>,
    fp: Option<history::Fingerprint>,
    exe: Option<&std::path::Path>,
    path: &str,
    no_replay: bool,
) -> Result<Option<CompareTarget>, Error> {
    let Some((history, cand_fp)) = history.zip(fp) else {
        return Err(Error::Compare(
            "comparison requires a readable history and an executable fingerprint".into(),
        ));
    };
    let Some(cand_exe) = exe else {
        return Err(Error::Compare(
            "comparison requires the running executable's path".into(),
        ));
    };
    let path = std::path::Path::new(path);
    let base_fp = history::hash_executable(path).map_err(|err| {
        Error::Compare(format!(
            "cannot fingerprint --compare-bin `{}`: {err}",
            path.display()
        ))
    })?;
    if !history.has_run(&base_fp) {
        eprintln!(
            "warning: --compare-bin `{}` (fingerprint {}) has no recorded run in this workspace; \
             measuring solo — run that binary here once to record its results, or name a stored \
             run with --compare",
            path.display(),
            base_fp.to_hex()
        );
        return Ok(None);
    }
    Ok(Some(CompareTarget {
        // The whole point of the flag: the baseline workers replay from
        // the user's path, never from a cache copy the user would have
        // to assemble by hand. The candidate side still measures this
        // run's own binary.
        exe: if no_replay { None } else { Some(path.to_owned()) },
        bench_ids: history.run_bench_ids(&base_fp),
        fp: base_fp,
        cand_exe: cand_exe.to_owned(),
        cand_fp,
    }))
}

/// User-facing baseline label: the `--compare` spec or the
/// `--compare-bin` path, whichever named the baseline.
pub(crate) fn compare_label(cli: &cli::Cli) -> &str {
    cli.compare
        .as_deref()
        .or(cli.compare_bin.as_deref())
        .unwrap_or("")
}

/// Compare one bench against its stored baseline entry:
/// replay interleave when the baseline executable is cached,
/// otherwise the loaded cross-session fallback. `Ok(None)` leaves the
/// bench without a comparison for this run — a degenerate side, or a
/// fallback that would pair two stored records — so the row renders
/// without a baseline verdict; a worker failure during sampling returns
/// `Err` and the caller downgrades that one row instead of the run.
///
/// The baseline worker's plan index is resolved by canonical id against
/// the baseline run's recorded plan, never borrowed from the candidate:
/// a plan change between builds must re-pair by id, not mispair by
/// position. Both workers then identify the served bench in the `hello`
/// handshake, so a desynced index is rejected loudly.
/// A protocol mismatch — including a bench the recorded plan does not
/// list, a plan that disagrees with the cached executable, or a spawn
/// failure — downgrades to the loaded fallback with a warning, never to
/// an unverified pairing. `worker_env` overrides apply to
/// the candidate worker only, so the replayed baseline keeps the
/// parent's environment; they have no effect in the loaded fallback,
/// where the candidate side is the parent's own fresh run.
pub(crate) fn compare_bench(
    target: &CompareTarget,
    meta: &BenchMeta,
    outcome: &BenchOutcome,
    stored: &history::StoredResult,
    cfg: &MeasureConfig,
    worker_env: &[engine::WorkerEnv],
    layout_pad: &mut engine::LayoutPadRng,
    confirm_draws: usize,
) -> Result<Option<ComparisonOutcome>, Error> {
    // Loaded cross-session fallback. Both sides
    // must be real measurements: sub-resolution (`too_fast`) samples
    // carry no resolvable timing against the other side, and a resumed
    // candidate would pair two stored records — the run re-measures
    // statically loaded benches, and this guard covers a fallback
    // taken after a replay attempt failed.
    let loaded = || -> Option<ComparisonOutcome> {
        if stored.timer != cfg.timer {
            eprintln!(
                "warning: `{}` baseline measured with the {} timer, this run uses {}; skipping \
                 the cross-session comparison",
                meta.id,
                stored.timer.name(),
                cfg.timer.name()
            );
            return None;
        }
        if outcome.note == Note::TooFast {
            eprintln!(
                "warning: `{}` measured below timer resolution; skipping its cross-session \
                 comparison",
                meta.id
            );
            return None;
        }
        if outcome.cached {
            eprintln!(
                "warning: `{}` fell back to a cross-session comparison, but its candidate samples \
                 are a stored record; re-measure with `--rerun {}` for a fresh comparison",
                meta.id, meta.id
            );
            return None;
        }
        let mut comparison = engine::compare_loaded(&outcome.samples, &stored.outcome.samples, cfg);
        comparison.a = target.cand_fp.to_hex();
        comparison.b = target.fp.to_hex();
        Some(comparison)
    };
    let Some(base_exe) = &target.exe else {
        return Ok(loaded());
    };
    let Some(base_index) = target.base_index(&meta.id, meta.index) else {
        eprintln!(
            "warning: baseline run does not list `{}` in its plan; falling back to a \
             cross-session comparison",
            meta.id
        );
        return Ok(loaded());
    };
    // Both workers identify the served bench in the hello handshake.
    // A protocol mismatch — a desynced plan, a
    // baseline built by an older protocol — falls back to the labeled
    // loaded comparison with a warning instead of failing the run;
    // wrong bodies can never reach the pairing loop.
    let mut live = || -> Result<(ComparisonOutcome, u64), Error> {
        // One pad length per draw, shared by both workers so the pair
        // stays fair.
        let pad_len = Some(layout_pad.next_pad_len());
        let read_timeout = engine::worker_read_timeout(cfg);
        // Spawn and first hello are setup, not sampling: any failure
        // there — a cached executable deleted mid-run, a worker that
        // crashes at startup, an unreadable binary — downgrades to the
        // loaded fallback below instead of failing the whole run.
        let cand = engine::Worker::spawn(
            &target.cand_exe,
            meta.index,
            &meta.id,
            cfg.timer,
            worker_env,
            pad_len,
            None,
            read_timeout,
        )
        .map_err(|err| Error::Protocol(format!("cannot spawn the candidate worker: {err}")))?;
        let base = engine::Worker::spawn(
            base_exe,
            base_index,
            &meta.id,
            cfg.timer,
            &[],
            pad_len,
            None,
            read_timeout,
        )
        .map_err(|err| Error::Protocol(format!("cannot spawn the baseline worker: {err}")))?;
        let started = Instant::now();
        let mut comparison = engine::compare_live(cand, base, cfg)?;
        comparison.a = target.cand_fp.to_hex();
        comparison.b = target.fp.to_hex();
        Ok((comparison, elapsed_ns_since(started)))
    };
    let (mut comparison, first_cost_ns) = match live() {
        Ok(drawn) => drawn,
        Err(Error::Protocol(msg)) => {
            eprintln!("warning: {msg}; falling back to a cross-session comparison");
            return Ok(loaded());
        },
        Err(err) => return Err(err),
    };
    settle_outcome(
        &mut comparison,
        &meta.id,
        first_cost_ns,
        1,
        confirm_draws,
        ConfirmPath::FreshProcess,
        cfg,
        || live().map(|(drawn, _)| engine::ConfirmDraw::from(&drawn)),
    );
    Ok(Some(comparison))
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{Estimate, SampleSet, Timer};

    /// Stored-result fixture whose note is the caller's choice.
    fn stored_with(note: Note) -> history::StoredResult {
        history::StoredResult::new(
            "sort/quick",
            history::ConfigHash(0x1234),
            BenchOutcome {
                estimate: Estimate {
                    mean: 10.0,
                    median: 10.0,
                    mad: 0.1,
                    min: 9.9,
                    max: 10.1,
                    fenced_lo: 9.9,
                    fenced_hi: 10.1,
                    ci: (9.8, 10.2),
                    confidence: 0.95,
                    trimmed: 0,
                },
                samples: SampleSet {
                    iters: 4,
                    ns: vec![40, 39, 41, 40],
                },
                note,
                halves_ratio: None,
                clone_share: None,
                kernel_share: None,
                cached: false,
            },
            1_700_000_000,
            1_000,
            Some(25),
            Timer::Wall,
        )
    }

    #[test]
    fn baseline_validation_skips_degenerate_and_misfiled_records() {
        let meta = BenchMeta {
            id: "sort/quick".to_owned(),
            group: Vec::new(),
            index: 0,
            throughput: None,
            tags: Vec::new(),
        };
        // A resolvable baseline passes through untouched.
        assert!(baseline_or_skip(Some(stored_with(Note::None)), &meta).is_some());
        // An imprecise baseline is usable: wider, but a real timing.
        assert!(baseline_or_skip(Some(stored_with(Note::Imprecise)), &meta).is_some());
        // A degenerate baseline has a zero mean and would fake a
        // regressed verdict against any positive candidate mean.
        assert!(baseline_or_skip(Some(stored_with(Note::TooFast)), &meta).is_none());
        // A record filed under another bench's key is corrupt; it
        // never stands in for this bench's baseline.
        let mut misfiled = stored_with(Note::None);
        misfiled.id = "other/bench".to_owned();
        assert!(baseline_or_skip(Some(misfiled), &meta).is_none());
        // No stored record means no comparison, without warnings.
        assert!(baseline_or_skip(None, &meta).is_none());
    }

    #[test]
    fn base_index_resolves_by_id_and_guesses_positionally_without_a_plan() {
        let target = || CompareTarget {
            fp: history::Fingerprint(0),
            exe: None,
            bench_ids: vec!["a".to_owned(), "b".to_owned()],
            cand_exe: std::path::PathBuf::new(),
            cand_fp: history::Fingerprint(0),
        };
        let recorded = target();
        assert_eq!(recorded.base_index("a", 7), Some(0));
        assert_eq!(recorded.base_index("b", 7), Some(1));
        // A recorded plan that does not list the id falls back loudly.
        assert_eq!(recorded.base_index("c", 7), None);
        // Without a recorded plan the candidate's index is the positional
        // guess, and the worker hello handshake guards it.
        let mut no_plan = target();
        no_plan.bench_ids.clear();
        assert_eq!(no_plan.base_index("c", 7), Some(7));
    }
}
