//! tourbillon: a lean, adaptive benchmarking harness.
//!
//! tourbillon replaces criterion-style benchmarking with three ideas:
//!
//! - Adaptive measurement: sample counts are driven by a confidence target, not fixed budgets;
//!   obvious answers finish in seconds, marginal ones stop when the CI is tight enough, with a hard
//!   cap.
//! - Drift-resistant comparison: interleaved paired A/B execution cancels machine drift, with
//!   sequential stopping rules.
//! - Persistent history: results are fingerprint-keyed, so the same code is never measured twice,
//!   interrupted runs resume, and any branch compares against any historical baseline without
//!   user-named baselines.
//!
//! # Quick start
//!
//! Bench binary (`benches/example.rs`), with exactly one
//! `[[bench]] harness = false` stanza in `Cargo.toml`:
//!
//! ```ignore
//! #[tourbillon::bench]
//! fn my_bench() {
//!     // measured body
//! }
//!
//! #[tourbillon::bench(args = [100, 10_000])]    // one entry per value
//! fn takes_n(n: u64) { /* ... */ }
//!
//! #[tourbillon::bench(types = [u32, u64])]      // one entry per type
//! fn generic<T: Default>() { /* ... */ }
//!
//! #[tourbillon::bench_group(name = "sort")]     // id and group prefix
//! mod sort {
//!     #[tourbillon::bench]
//!     fn insertion() { /* ... */ }
//! }
//!
//! #[tourbillon::main]
//! fn main() {}
//! ```
//!
//! or `fn main() { tourbillon::main() }`. Run with `cargo bench`. Output is
//! one human TUI table per run plus an optional machine-readable JSON
//! document.
//!
//! Benches on private code in `src/` need the framework as an optional
//! regular dependency: `#[cfg_attr(feature = "bench", tourbillon::bench)]`
//! plus `cargo bench --features bench`. An empty registry prints that hint.
//!
//! For cases the attribute cannot express, register programmatically with
//! [`bench_fn`] / [`bench_with_setup`] and start via [`main_with`].
//!
//! # Bench function contract
//!
//! The bench body runs inside the timing loop; everything it does,
//! including allocations, is measured. Inputs and results must pass
//! through `std::hint::black_box` at the boundary (the attribute macros
//! do this for `args` values and the body result; plain bodies call it
//! themselves). Iteration counts are fixed for a whole run, so bodies
//! must be deterministic: comparison pairs two builds of the binary and
//! fair pairing assumes identical work. For expensive setup outside the
//! timing loop, use [`bench_with_setup`].

use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[doc(hidden)]
pub mod __private;
pub mod cli;
pub mod engine;
pub mod error;
pub mod history;
pub mod json;
pub mod registry;
pub mod report;
pub mod types;

pub use tourbillon_macros::{bench, bench_group, main};

/// Hidden argv marker dispatching a subprocess of this binary into worker
/// mode (DESIGN section 5.1): the parent passes the plan index of the bench
/// to serve as the next argument. The parent/child protocol is owned by the
/// engine; this crate only dispatches.
pub use crate::engine::WORKER_ARG;
pub use crate::{
    error::Error,
    types::{
        BenchFn, BenchMeta, BenchOutcome, CompareMode, ComparisonOutcome, Estimate, MeasureConfig,
        Note, SampleSet, Verdict,
    },
};

/// Per-iteration body runner produced by an entry's start thunk.
type Body = Box<dyn FnMut() + 'static>;
/// Start thunk: runs entry-level setup once and returns the body runner.
type StartBody = Box<dyn FnOnce() -> Body>;

/// One programmatically registered benchmark, produced by [`bench_fn`] or
/// [`bench_with_setup`] and consumed by [`main_with`].
pub struct BenchSpec {
    /// Canonical bench id (`group/.../name`).
    pub id: String,
    /// Group path; v1 sets this directly on the spec.
    pub group: Vec<String>,
    /// Tags reserved for filtering (no v1 CLI effect).
    pub tags: Vec<String>,
    runner: Box<dyn FnOnce() -> Body>,
}

impl BenchSpec {
    fn from_runner(id: &str, runner: Box<dyn FnOnce() -> Body>) -> Self {
        Self {
            id: id.to_owned(),
            group: Vec::new(),
            tags: Vec::new(),
            runner,
        }
    }
}

/// Register a benchmark programmatically: `f` performs one execution of the
/// bench body per call. Feed the returned spec to [`main_with`].
pub fn bench_fn(id: &str, f: impl FnMut() + 'static) -> BenchSpec {
    BenchSpec::from_runner(id, Box::new(move || Box::new(f)))
}

/// Register a benchmark with expensive setup: `setup` runs once at entry
/// start, outside the timing loop; the returned body calls `routine` once
/// per iteration with a clone of the built input (the clone and the result
/// pass through `black_box` at the boundary), so the input type must be
/// `Clone + 'static`. Feed the returned spec to [`main_with`].
pub fn bench_with_setup<I>(
    id: &str,
    setup: impl FnOnce() -> I + 'static,
    mut routine: impl FnMut(I) + 'static,
) -> BenchSpec
where
    I: Clone + 'static,
{
    BenchSpec::from_runner(
        id,
        Box::new(move || {
            let input = std::hint::black_box(setup());
            Box::new(move || routine(std::hint::black_box(input.clone()))) as Body
        }),
    )
}

/// Accumulates [`BenchSpec`]s for [`main_with`].
#[derive(Default)]
pub struct RegistryBuilder {
    specs: Vec<BenchSpec>,
}

impl RegistryBuilder {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Register one programmatically defined benchmark.
    #[must_use]
    pub fn bench(mut self, spec: BenchSpec) -> Self {
        self.specs.push(spec);
        self
    }
}

/// Bench binary entry point: parse the CLI, walk the static registry,
/// measure, persist, and report.
pub fn main() {
    std::process::exit(run(None));
}

/// [`main`] with programmatically registered benchmarks appended after the
/// statically registered ones. The builder must produce the same benches on
/// every run: worker subprocesses re-execute the same entry point and rely
/// on identical plan indexes.
pub fn main_with(builder: RegistryBuilder) {
    std::process::exit(run(Some(builder)));
}

/// One planned benchmark: identity plus the start thunk producing the
/// per-iteration body runner.
struct PlannedBench {
    meta: BenchMeta,
    start: StartBody,
}

/// Dispatch the process: worker mode first (hidden argv marker), then the
/// normal run. Returns the process exit code (DESIGN section 9): 0 normal,
/// 1 when any comparison regressed, 2 on usage/IO errors.
fn run(builder: Option<RegistryBuilder>) -> i32 {
    let mut argv = std::env::args().skip(1);
    if argv.next().as_deref() == Some(WORKER_ARG) {
        return run_worker(argv.next().as_deref(), builder);
    }

    let cli = match cli::parse() {
        Ok(cli) => cli,
        Err(err) => {
            let _ = report::report_error(&mut std::io::stderr(), &err, cli::ColorMode::Auto);
            return 2;
        },
    };
    if cli.help {
        print!("{}", cli::HELP);
        return 0;
    }

    let benches = plan_benches(builder);
    if benches.is_empty() {
        println!(
            "no benches registered — if your benches are in src/, run with --features bench (see \
             the tourbillon README)"
        );
        return 0;
    }
    if cli.list {
        let metas: Vec<BenchMeta> = benches
            .iter()
            .filter(|bench| selected_by(&cli, &bench.meta.id))
            .map(|bench| bench.meta.clone())
            .collect();
        let stdout = std::io::stdout();
        let mut out = stdout.lock();
        if let Err(err) = report::report_list(&mut out, &metas, cli.color) {
            let _ = report::report_error(&mut std::io::stderr(), &Error::Io(err), cli.color);
            return 2;
        }
        return 0;
    }
    run_benches(&cli, benches)
}

/// Worker mode: serve a single benchmark over the compare RPC (DESIGN
/// section 5.1). `index` addresses the full, unfiltered plan, so parent and
/// worker agree without sharing CLI state.
fn run_worker(index: Option<&str>, builder: Option<RegistryBuilder>) -> i32 {
    let Some(Ok(index)) = index.map(str::parse::<usize>) else {
        eprintln!("worker error: invalid plan index {index:?}");
        return 2;
    };
    let Some(bench) = plan_benches(builder).into_iter().nth(index) else {
        eprintln!("worker error: no benchmark at plan index {index}");
        return 2;
    };
    let mut body = (bench.start)();
    // stdin/stdout are the parent's pipes (DESIGN section 5.1): the serve
    // loop reads commands from stdin and writes replies to stdout. The
    // bench id is part of the handshake, so a parent addressing the
    // wrong plan index is rejected instead of serving the wrong body.
    match engine::worker_serve(
        std::io::stdin().lock(),
        std::io::stdout().lock(),
        &bench.meta.id,
        &mut *body,
    ) {
        Ok(()) => 0,
        Err(err) => {
            eprintln!("{err}");
            2
        },
    }
}

/// All benchmarks in dispatch order: statically registered entries first,
/// then programmatic ones. The order is deterministic for a given binary
/// and builder, so parent and worker processes agree on plan indexes.
fn plan_benches(builder: Option<RegistryBuilder>) -> Vec<PlannedBench> {
    let mut plan: Vec<PlannedBench> = registry::entries()
        .map(|entry| PlannedBench {
            meta: entry.meta(),
            start: Box::new(move || entry.runner()),
        })
        .collect();
    if let Some(builder) = builder {
        for spec in builder.specs {
            let index = __private::next_index();
            let BenchSpec {
                id,
                group,
                tags: _,
                runner,
            } = spec;
            plan.push(PlannedBench {
                meta: BenchMeta { id, group, index },
                start: runner,
            });
        }
    }
    plan
}

/// One run: filter, resume-or-measure each selected bench, persist each
/// result as it completes, pair each one against its stored baseline
/// when `--compare` is requested, then report the TUI table and/or the
/// JSON run document.
fn run_benches(cli: &cli::Cli, benches: Vec<PlannedBench>) -> i32 {
    // The plan, not the filtered selection, is the run's identity: it is
    // what `meta.json` records (so run summaries describe the full plan)
    // and what baseline-only benches are resolved against, so a
    // positional filter does not fabricate `removed` rows.
    let plan_ids: Vec<String> = benches.iter().map(|bench| bench.meta.id.clone()).collect();
    let plan_id_set: std::collections::HashSet<&str> =
        plan_ids.iter().map(String::as_str).collect();
    let selected: Vec<PlannedBench> = benches
        .into_iter()
        .filter(|bench| selected_by(cli, &bench.meta.id))
        .collect();

    let cfg = cli.measure_config();
    let chash = history::config_hash(&cfg);
    let session_start = SystemTime::now();

    // A broken history or an unfingerprintable executable must never fail
    // the run (DESIGN section 12): the run degrades to stateless, without
    // resume or persistence.
    let exe = std::env::current_exe().ok();
    let fp = exe
        .as_ref()
        .and_then(|exe| match history::hash_executable(exe) {
            Ok(fp) => Some(fp),
            Err(err) => {
                eprintln!("warning: cannot fingerprint the running executable: {err}");
                None
            },
        });
    let history = match history::open(Some(workspace_root())) {
        Ok(history) => Some(history),
        Err(err) => {
            eprintln!("warning: history unavailable: {err}");
            None
        },
    };

    // Comparison target (DESIGN section 6.6), resolved before the loop so
    // `latest` names a run completed before this one.
    let compare = match cli.compare.as_deref() {
        Some(spec) => match compare_target(history.as_ref(), fp, exe.as_deref(), spec) {
            Ok(target) => Some(target),
            Err(err) => {
                let _ = report::report_error(&mut std::io::stderr(), &err, cli.color);
                return 2;
            },
        },
        None => None,
    };

    let mut results: Vec<(BenchMeta, BenchOutcome)> = Vec::with_capacity(selected.len());
    let mut comparisons: Vec<Option<ComparisonOutcome>> = Vec::with_capacity(selected.len());
    for bench in selected {
        let meta = bench.meta;
        let key = history::bench_key(&meta.id);
        let mut stored_result: Option<history::StoredResult> = None;
        // Resume (DESIGN section 6.4): a stored result under the same
        // fingerprint and measurement config renders as cached;
        // `--no-resume` and `--rerun` force re-measurement.
        let outcome = if !cli.no_resume
            && !rerun_matches(cli, &meta.id)
            && let Some((history, fp)) = history.as_ref().zip(fp)
            && let Some(stored) = history.load_result(&fp, &key)
            && stored.config_hash == chash
            && stored.id == meta.id
        {
            stored_result = Some(stored.clone());
            stored.into_outcome()
        } else {
            let mut body = (bench.start)();
            let started = SystemTime::now();
            let outcome = engine::measure(&meta, &mut *body, &cfg);
            if let Some((history, fp)) = history.as_ref().zip(fp) {
                let result = history::StoredResult::new(
                    meta.id.clone(),
                    chash,
                    outcome.clone(),
                    unix_secs(started),
                    elapsed_ns(started),
                );
                // A failed checkpoint never fails the run; the next run
                // simply re-measures.
                if let Err(err) = history.save_result(&fp, &key, &result) {
                    eprintln!("warning: cannot persist `{}`: {err}", meta.id);
                }
                stored_result = Some(result);
            }
            outcome
        };
        // Pairing (DESIGN sections 5-6.6): only benches with a stored
        // baseline result are compared; the others render as added rows.
        let mut comparison = None;
        let mut baseline_iters = 0;
        if let (Some(target), Some(history)) = (&compare, history.as_ref())
            && let Some(stored) = history.load_result(&target.fp, &key)
        {
            baseline_iters = stored.outcome.samples.iters;
            comparison =
                match compare_bench(target, &meta, &outcome, &stored, &cfg, &cli.worker_env) {
                    Ok(comparison) => Some(comparison),
                    Err(err) => {
                        let _ = report::report_error(&mut std::io::stderr(), &err, cli.color);
                        return 2;
                    },
                };
        }
        // The comparison record persists with the per-bench result file
        // (DESIGN section 6.3), raw paired samples included, so later runs
        // can re-analyze the pairing. The plain result was already
        // checkpointed for resume; this enriching rewrite is a cache
        // problem at worst.
        if let (Some(result), Some(comparison)) = (stored_result.as_mut(), comparison.as_ref())
            && let Some((history, fp)) = history.as_ref().zip(fp)
        {
            // The stored sample sets add each side's iteration count: the
            // shared pair count in replay mode, the baseline's own count
            // in loaded mode.
            let b_iters = match comparison.mode {
                CompareMode::ReplayInterleave => comparison.iters,
                CompareMode::LoadedCrossSession => baseline_iters,
            };
            result.comparison = Some(history::StoredComparison {
                outcome: comparison.clone(),
                a_samples: SampleSet {
                    iters: comparison.iters,
                    ns: comparison.a_samples.clone(),
                },
                b_samples: SampleSet {
                    iters: b_iters,
                    ns: comparison.b_samples.clone(),
                },
            });
            if let Err(err) = history.save_result(&fp, &key, result) {
                eprintln!("warning: cannot persist `{}`: {err}", meta.id);
            }
        }
        comparisons.push(comparison);
        results.push((meta, outcome));
    }

    // Baseline-only benches, read before this run's own `meta.json`
    // can overwrite the same file (a same-fingerprint compare).
    let removed: Vec<String> = match (&compare, history.as_ref()) {
        (Some(target), Some(history)) => history
            .run_bench_ids(&target.fp)
            .into_iter()
            .filter(|id| !plan_id_set.contains(id.as_str()))
            .collect(),
        _ => Vec::new(),
    };

    if let Some((history, fp)) = history.as_ref().zip(fp) {
        persist_run(history, fp, exe.as_deref(), session_start, plan_ids, cli);
    }

    // Any regressed verdict exits 1 (DESIGN section 9).
    let exit = i32::from(
        comparisons
            .iter()
            .flatten()
            .any(|comparison| comparison.verdict == Verdict::Regressed),
    );

    // TUI table. Suppressed by `--quiet`, and by `--json -` so stdout
    // carries exactly one machine-readable document.
    if !cli.quiet && cli.json.as_deref() != Some("-") {
        let stdout = std::io::stdout();
        let mut out = stdout.lock();
        let reported = if compare.is_some() {
            report::report_compare(
                &mut out,
                &report_rows(&results, &comparisons, &removed),
                cli.compare.as_deref().unwrap_or_default(),
                cli.color,
            )
        } else {
            report::report_solo(&mut out, &results, cli.color)
        };
        if let Err(err) = reported {
            let _ = report::report_error(&mut std::io::stderr(), &Error::Io(err), cli.color);
            return 2;
        }
    }

    if let Some(path) = &cli.json {
        let info = json::RunInfo {
            session_start: Some(session_start),
            fingerprint: fp.map(history::Fingerprint::to_hex),
            config: cfg,
            compare_baseline: compare.as_ref().map(|target| target.fp.to_hex()),
        };
        let entries: Vec<json::ReportEntry> = results
            .iter()
            .zip(&comparisons)
            .map(|((meta, outcome), comparison)| json::ReportEntry {
                id: meta.id.as_str(),
                outcome,
                comparison: comparison.as_ref(),
            })
            .collect();
        let doc = json::run_document(&info, &entries);
        if let Err(err) = json::write_run_document(path, &doc) {
            let _ = report::report_error(&mut std::io::stderr(), &Error::Io(err), cli.color);
            return 2;
        }
    }

    exit
}

/// Filter semantics (DESIGN section 9): substring match on the canonical
/// id; `--skip` excludes, the positional filter includes.
fn selected_by(cli: &cli::Cli, id: &str) -> bool {
    if let Some(skip) = &cli.skip
        && id.contains(skip.as_str())
    {
        return false;
    }
    if let Some(filter) = &cli.filter
        && !id.contains(filter.as_str())
    {
        return false;
    }
    true
}

/// Resolved comparison target (DESIGN section 6.6).
struct CompareTarget {
    /// Baseline fingerprint.
    fp: history::Fingerprint,
    /// Cached baseline executable for replay interleave; `None` selects
    /// the loaded cross-session fallback.
    exe: Option<std::path::PathBuf>,
    /// Bench ids recorded in the baseline run's `meta.json`: the baseline
    /// binary's plan in dispatch order. The baseline worker's plan index
    /// is resolved by id against this list, so a plan change between
    /// builds can never mispair two different bench bodies.
    bench_ids: Vec<String>,
    /// Candidate executable and fingerprint: worker spawn source and the
    /// `a` side label.
    cand_exe: std::path::PathBuf,
    cand_fp: history::Fingerprint,
}

impl CompareTarget {
    /// Baseline-side plan index for `id`, resolved against the recorded
    /// baseline plan.
    fn base_index(&self, id: &str) -> Option<usize> {
        self.bench_ids.iter().position(|bench| bench == id)
    }
}

/// Resolve `--compare <fp-prefix|latest>` into a [`CompareTarget`].
/// Comparison needs the candidate's own identity, so a stateless run (no
/// history or fingerprint) cannot compare.
fn compare_target(
    history: Option<&history::History>,
    fp: Option<history::Fingerprint>,
    exe: Option<&std::path::Path>,
    spec: &str,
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
        exe: history.cached_executable(&fp),
        bench_ids: history.run_bench_ids(&fp),
        fp,
        cand_exe: cand_exe.to_owned(),
        cand_fp,
    })
}

/// Compare one bench against its stored baseline entry (DESIGN sections 5
/// and 6.6): replay interleave when the baseline executable is cached,
/// otherwise the loaded cross-session fallback.
///
/// The baseline worker's plan index is resolved by canonical id against
/// the baseline run's recorded plan, never borrowed from the candidate:
/// a plan change between builds must re-pair by id, not mispair by
/// position. Both workers then identify the served bench in the `hello`
/// handshake (DESIGN section 5.1), so a desynced index is rejected loudly.
/// A protocol mismatch — including a bench the recorded plan does not
/// list, or a plan that disagrees with the cached executable — downgrades
/// to the loaded fallback with a warning (DESIGN 5.1), never to an
/// unverified pairing. `worker_env` overrides apply to the candidate
/// worker only, so the replayed baseline keeps the parent's environment;
/// they have no effect in the loaded fallback, where the candidate side
/// is the parent's own fresh run.
fn compare_bench(
    target: &CompareTarget,
    meta: &BenchMeta,
    outcome: &BenchOutcome,
    stored: &history::StoredResult,
    cfg: &MeasureConfig,
    worker_env: &[engine::WorkerEnv],
) -> Result<ComparisonOutcome, Error> {
    let loaded = || {
        let mut comparison = engine::compare_loaded(&outcome.samples, &stored.outcome.samples, cfg);
        comparison.a = target.cand_fp.to_hex();
        comparison.b = target.fp.to_hex();
        comparison
    };
    let Some(base_exe) = &target.exe else {
        return Ok(loaded());
    };
    let Some(base_index) = target.base_index(&meta.id) else {
        eprintln!(
            "warning: baseline run does not list `{}` in its plan; falling back to a \
             cross-session comparison",
            meta.id
        );
        return Ok(loaded());
    };
    // Both workers identify the served bench in the hello handshake
    // (DESIGN section 5.1). A protocol mismatch — a desynced plan, a
    // baseline built by an older protocol — falls back to the labeled
    // loaded comparison with a warning instead of failing the run;
    // wrong bodies can never reach the pairing loop.
    let live = || -> Result<ComparisonOutcome, Error> {
        let cand = engine::Worker::spawn(&target.cand_exe, meta.index, &meta.id, worker_env)?;
        let base = engine::Worker::spawn(base_exe, base_index, &meta.id, &[])?;
        let mut comparison = engine::compare_live(cand, base, cfg)?;
        comparison.a = target.cand_fp.to_hex();
        comparison.b = target.fp.to_hex();
        Ok(comparison)
    };
    Ok(match live() {
        Ok(comparison) => comparison,
        Err(Error::Protocol(msg)) => {
            eprintln!("warning: {msg}; falling back to a cross-session comparison");
            loaded()
        },
        Err(err) => return Err(err),
    })
}

/// Comparison table rows (DESIGN section 5): both-sided rows with their
/// comparison, current-only benches as added, baseline-only ids as
/// removed.
fn report_rows(
    results: &[(BenchMeta, BenchOutcome)],
    comparisons: &[Option<ComparisonOutcome>],
    removed: &[String],
) -> Vec<report::CompareRow> {
    let mut rows: Vec<report::CompareRow> = results
        .iter()
        .zip(comparisons)
        .map(|((meta, outcome), comparison)| match comparison {
            Some(comparison) => report::CompareRow::Compared {
                meta: meta.clone(),
                outcome: outcome.clone(),
                comparison: comparison.clone(),
            },
            None => report::CompareRow::Added {
                meta: meta.clone(),
                outcome: outcome.clone(),
            },
        })
        .collect();
    rows.extend(removed.iter().cloned().map(report::CompareRow::Removed));
    rows
}

/// Whether `--rerun <substr>` selects `id` for re-measurement.
fn rerun_matches(cli: &cli::Cli, id: &str) -> bool {
    cli.rerun
        .as_ref()
        .is_some_and(|substr| id.contains(substr.as_str()))
}

/// End-of-run bookkeeping (DESIGN sections 6.3-6.5): `meta.json`, the
/// cached executable copy for replay interleave, and opportunistic bin
/// gc. Warnings only: cache problems never fail a run. `bench_ids`
/// records the full plan, independent of the run's filter, so the run
/// summary describes the binary's whole bench list.
fn persist_run(
    history: &history::History,
    fp: history::Fingerprint,
    exe: Option<&std::path::Path>,
    session_start: SystemTime,
    bench_ids: Vec<String>,
    cli: &cli::Cli,
) {
    let meta = history::RunMeta {
        fingerprint: fp,
        harness_version: env!("CARGO_PKG_VERSION").to_owned(),
        // Not observable without spawning a compiler; left null rather
        // than guessed. meta.json annotations are best-effort and never
        // part of any key.
        toolchain: None,
        argv: std::env::args().collect(),
        session_start: unix_secs(session_start),
        session_end: Some(unix_secs(SystemTime::now())),
        bench_ids,
    };
    if let Err(err) = history.save_meta(&fp, &meta) {
        eprintln!("warning: cannot persist run metadata: {err}");
    }
    if let Some(exe) = exe
        && let Err(err) = history.cache_executable(&fp, exe)
    {
        eprintln!("warning: cannot cache the executable for replay: {err}");
    }
    let keep = cli.gc.unwrap_or(history::DEFAULT_KEEP_BINS);
    if let Err(err) = history.gc(keep) {
        eprintln!("warning: history gc failed: {err}");
    }
}

/// Unix seconds of `t`; 0 on pre-epoch clock skew.
fn unix_secs(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// Nanoseconds clamped to `u64::MAX` (`u64::MAX` ns covers ~584 years;
/// the cast cannot truncate after the clamp).
#[allow(clippy::cast_possible_truncation)]
pub(crate) fn nanos_saturated(d: Duration) -> u64 {
    d.as_nanos().min(u128::from(u64::MAX)) as u64
}

/// Wall time since `started`, ns; 0 when the clock reports backwards
/// time.
fn elapsed_ns(started: SystemTime) -> u64 {
    started.elapsed().map_or(0, nanos_saturated)
}

/// Workspace root: the nearest ancestor directory of the cwd whose
/// `Cargo.toml` declares a `[workspace]` table; the cwd itself when none
/// does. Used to scope the machine-local history cache.
fn workspace_root() -> std::path::PathBuf {
    let mut dir = std::env::current_dir().unwrap_or_else(|err| {
        eprintln!("warning: cannot resolve the cwd, using `.`: {err}");
        std::path::PathBuf::from(".")
    });
    loop {
        if let Ok(manifest) = std::fs::read_to_string(dir.join("Cargo.toml"))
            && manifest
                .lines()
                .any(|line| line.trim_start().starts_with("[workspace]"))
        {
            return dir;
        }
        if !dir.pop() {
            return dir;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    #[test]
    fn bench_fn_body_runs_once_per_call() {
        static CALLS: AtomicUsize = AtomicUsize::new(0);
        let spec = bench_fn("prog", || {
            CALLS.fetch_add(1, Ordering::Relaxed);
        });
        assert_eq!(spec.id, "prog");
        let mut body = (spec.runner)();
        body();
        body();
        assert_eq!(CALLS.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn bench_with_setup_runs_setup_once_at_entry_start() {
        static SETUPS: AtomicUsize = AtomicUsize::new(0);
        static CALLS: AtomicUsize = AtomicUsize::new(0);
        let spec = bench_with_setup(
            "setup",
            || {
                SETUPS.fetch_add(1, Ordering::Relaxed);
                vec![1, 2, 3]
            },
            |input: Vec<i32>| {
                assert_eq!(input.len(), 3);
                CALLS.fetch_add(1, Ordering::Relaxed);
            },
        );
        assert_eq!(SETUPS.load(Ordering::Relaxed), 0, "setup is lazy");
        let mut body = (spec.runner)();
        assert_eq!(SETUPS.load(Ordering::Relaxed), 1);
        body();
        body();
        assert_eq!(CALLS.load(Ordering::Relaxed), 2);
        assert_eq!(SETUPS.load(Ordering::Relaxed), 1, "setup runs once");
    }

    #[test]
    fn selection_is_substring_based() {
        let mut cli = cli::Cli::default();
        assert!(selected_by(&cli, "sort/quick/n=1000"));
        cli.filter = Some("quick".to_owned());
        assert!(selected_by(&cli, "sort/quick/n=1000"));
        assert!(!selected_by(&cli, "sort/insertion"));
        cli.skip = Some("insertion".to_owned());
        assert!(!selected_by(&cli, "sort/insertion/n=10"));
        assert!(selected_by(&cli, "sort/quick/n=1000"));
    }
}
