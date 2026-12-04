//! Run dispatch and orchestration: the process entry (worker mode or the
//! normal run), plan construction, and the run loop that measures the
//! selected benches and A/B pairs, persists results as they complete, pairs
//! each row against its stored baseline, and reports the tables and the JSON
//! run document.

use std::time::{Duration, Instant, SystemTime};

use crate::{
    __private, AbPairSpec, BenchSpec, Error, RegistryBuilder, StartBody, StartPair, Throughput,
    WORKER_ARG, cli,
    compare_target::{
        CompareTarget, baseline_or_skip, compare_bench, compare_label, resolve_comparison,
    },
    engine, environment, history, json, registry, report,
    run_meta::{
        RunIdentity, discover_run_state, elapsed_ns, elapsed_ns_since, env_hash_matches,
        nanos_saturated, persist_run_start, redacted_argv, run_cache_hash, run_measure_config,
        run_start_meta, tracked_env_values, unix_nanos, unix_secs,
    },
    stdio,
    types::{
        AbOutcome, BenchFn, BenchMeta, BenchOutcome, BenchRow, CompareMode, ConfirmPath,
        Confirmation, InconclusiveReason, MeasureConfig, Note, SampleSet, Settleable, Verdict,
    },
    workspace::workspace_root,
};

/// One planned benchmark: identity plus the start thunks producing the
/// per-iteration body runner and, for entries whose timed body clones a
/// harness-built value per execution (`bench_with_setup_mut`, the
/// `ab_pair_mut` arms, `args` attribute entries), the clone probe: one
/// call of the probe body performs exactly one clone (and drop) of that
/// value, so the run can report the clone's share of the per-iteration
/// estimate. `None` for every other entry, by-ref shared input included.
struct PlannedBench {
    meta: BenchMeta,
    /// Throughput, resolved only after selection (see
    /// [`DeferredThroughput`]): plan construction and worker processes
    /// must not pay every entry's setup.
    throughput: Option<DeferredThroughput>,
    /// Per-bench sample floor (see [`BenchSpec::min_samples`]) or, for
    /// attribute benches, the `min_samples` option.
    min_samples: Option<usize>,
    start: StartBody,
    clone_probe: Option<StartBody>,
}

/// Throughput of a planned bench, deferred past plan construction.
/// Attribute thunks may reference an entry's lazily built `args` value,
/// so evaluating them at composition or plan time would build every
/// entry's argument values in every process — worker subprocesses
/// included, even though one worker serves a single bench. The
/// dispatch layer resolves the selected benches' slots when their
/// rows are reported.
#[derive(Clone)]
enum DeferredThroughput {
    /// Attribute thunk from the registry (see
    /// `RegistryEntry::throughput_thunk`).
    Thunk(fn() -> Throughput),
    /// Programmatic value, already built by the caller at
    /// registration.
    Value(Throughput),
}

impl DeferredThroughput {
    fn eval(self) -> Throughput {
        match self {
            Self::Thunk(thunk) => thunk(),
            Self::Value(value) => value,
        }
    }
}

/// One planned A/B pair: the pair's own identity, the
/// two arm identities (ordinary planned benches, measured and cached like
/// any other), and the start thunk building both arms' bodies for the
/// interleaved measurement. The pair itself is not worker-addressable: it
/// lives in the parent process only.
struct PlannedAbPair {
    meta: BenchMeta,
    candidate: BenchMeta,
    baseline: BenchMeta,
    start: StartPair,
    /// Explicit layout-copy count of the pair; `None` follows the CLI
    /// default.
    layout_copies: Option<usize>,
    /// Explicit floor on collected pairs (see [`AbPairSpec::min_pairs`]).
    min_pairs: Option<usize>,
    /// Explicit confirmation-draw count (see [`AbPairSpec::confirm_draws`]).
    confirm_draws: Option<usize>,
}

/// Dispatch the process: worker mode first (hidden argv marker), then the
/// normal run. Returns the process exit code: 0 normal,
/// 1 when any comparison regressed, 2 on usage/IO errors.
pub(crate) fn run(builder: Option<RegistryBuilder>) -> i32 {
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
    if cli.version {
        // The same string `meta.json` and the JSON run document record
        // as `harness_version`, so scripts get one version source.
        println!("{}", env!("CARGO_PKG_VERSION"));
        return 0;
    }

    let (benches, pairs) = plan(builder);
    if let Some(id) = duplicate_id(&benches) {
        eprintln!(
            "error: duplicate canonical bench id `{id}` registered by two entries; their results \
             files and baseline lookups would overwrite each other — rename one entry"
        );
        return 2;
    }
    if cli.log {
        // `--log` reads the workspace history store, which may hold runs
        // of other bench binaries of the workspace, so it browses
        // independently of this binary's registry — including an empty
        // one.
        print_run_log();
        return 0;
    }
    if benches.is_empty() {
        // stderr: stdout stays reserved for report tables and the
        // `--json -` document, which must stay pure JSON on every path.
        eprintln!(
            "no benches registered — if your benches are in src/, run with --features bench (see \
             the tourbillon README)"
        );
        return 0;
    }
    if cli.list {
        let metas: Vec<BenchMeta> = benches
            .iter()
            .filter(|bench| selected_by(&cli, &bench.meta))
            .map(|bench| bench.meta.clone())
            .chain(
                pairs
                    .iter()
                    .filter(|pair| selected_by(&cli, &pair.meta))
                    .map(|pair| pair.meta.clone()),
            )
            .collect();
        let stdout = std::io::stdout();
        let mut out = stdout.lock();
        if let Err(err) = report::report_list(&mut out, &metas, cli.color) {
            let _ = report::report_error(&mut std::io::stderr(), &Error::Io(err), cli.color);
            return 2;
        }
        return 0;
    }
    run_benches(&cli, benches, pairs)
}

/// Worker mode: serve a single benchmark over the compare RPC.
/// `index` addresses the full, unfiltered plan, so parent and
/// worker agree without sharing CLI state. The plan holds benches only:
/// A/B pairs are not worker-addressable, though their arm benches are.
fn run_worker(index: Option<&str>, builder: Option<RegistryBuilder>) -> i32 {
    let Some(Ok(index)) = index.map(str::parse::<usize>) else {
        eprintln!("worker error: invalid plan index {index:?}");
        return 2;
    };
    let Some(bench) = plan(builder).0.into_iter().nth(index) else {
        eprintln!("worker error: no benchmark at plan index {index}");
        return 2;
    };
    // The spawn site carries the run's `--timer` choice through the
    // reserved internal environment; a missing key (a bare worker
    // invocation) keeps the wall clock, and an unreadable one is a
    // programmer error that fails loud instead of silently mixing
    // clocks.
    let timer = match std::env::var(engine::WORKER_TIMER_KEY) {
        Ok(raw) => engine::Timer::from_name(&raw).unwrap_or_else(|| {
            eprintln!(
                "worker error: unknown timer `{raw}` in {}",
                engine::WORKER_TIMER_KEY
            );
            std::process::exit(2);
        }),
        Err(_) => engine::Timer::Wall,
    };
    // Body I/O isolation, before any body code can run: the real
    // stdin/stdout — the parent's RPC pipes — are duplicated for the
    // protocol, stdin points at the null device and stdout at stderr.
    // A bench body that prints reaches the user on stderr instead of
    // corrupting the channel, and one that reads stdin sees EOF instead
    // of consuming `probe`/`run` commands or deadlocking on the global
    // stdin lock. The frame token passed by the parent (engine `Frame`)
    // keeps stray output on the channel itself — code that ran before
    // this entry point — from being parsed as protocol either.
    let frame = engine::Frame::from_env();
    let isolated = stdio::isolate_worker_stdio();
    let mut body = (bench.start)();
    let result = match isolated {
        Ok((reader, writer)) => engine::worker_serve(
            reader,
            writer,
            &bench.meta.id,
            timer,
            frame.as_ref(),
            &mut *body,
        ),
        Err(err) => {
            eprintln!(
                "worker warning: cannot isolate stdio ({err}); the bench body's own I/O may \
                 disturb the RPC channel"
            );
            engine::worker_serve(
                std::io::stdin().lock(),
                std::io::stdout().lock(),
                &bench.meta.id,
                timer,
                frame.as_ref(),
                &mut *body,
            )
        },
    };
    match result {
        Ok(()) => 0,
        Err(err) => {
            eprintln!("{err}");
            2
        },
    }
}

/// The full run plan: all benchmarks in dispatch order —
/// statically registered entries first, then programmatic ones, then the
/// arm benches of the registered A/B pairs (candidate before baseline) —
/// plus the A/B pairs themselves. The order is deterministic for a given
/// binary and builder, so parent and worker processes agree on plan
/// indexes. Pair ids are not part of the bench plan: the recorded plan is
/// the worker-addressable surface, which pairs never are.
fn plan(builder: Option<RegistryBuilder>) -> (Vec<PlannedBench>, Vec<PlannedAbPair>) {
    // Registry entries carry a deferred throughput thunk: the plan's
    // meta holds the identity only, and the dispatch layer resolves
    // the slot after selection (a worker process builds the plan and
    // must not force every entry's `args` value to serve one bench).
    let mut benches: Vec<PlannedBench> = registry::entries()
        .map(|entry| PlannedBench {
            meta: BenchMeta {
                id: entry.id.clone(),
                group: entry.group.clone(),
                tags: entry.tags.clone(),
                index: entry.index,
                throughput: None,
            },
            throughput: entry.throughput_thunk().map(DeferredThroughput::Thunk),
            min_samples: entry.min_samples,
            start: Box::new(move || entry.runner()),
            clone_probe: entry
                .clone_probe()
                .map(|probe| -> StartBody { Box::new(move || probe()) }),
        })
        .collect();
    let mut pairs: Vec<PlannedAbPair> = Vec::new();
    if let Some(builder) = builder {
        for spec in builder.specs {
            let index = __private::next_index();
            let BenchSpec {
                id,
                group,
                tags,
                throughput,
                runner,
                clone_probe,
                min_samples,
            } = spec;
            benches.push(PlannedBench {
                meta: BenchMeta {
                    id,
                    group,
                    tags,
                    index,
                    throughput: None,
                },
                throughput: throughput.map(DeferredThroughput::Value),
                min_samples,
                start: runner,
                clone_probe,
            });
        }
        pairs = builder
            .pairs
            .into_iter()
            .map(|spec| {
                // Plan indexes must stay dense and match the bench plan's
                // positions: workers are addressed by position, and a
                // pair that is not part of the plan must never open a
                // gap. Pair indexes are therefore allocated in a second
                // pass, after every arm bench has its dense index; they
                // serve only identity, never addressing.
                let (cand_name, base_name) = spec
                    .arm_names
                    .clone()
                    .unwrap_or_else(|| ("candidate".to_owned(), "baseline".to_owned()));
                let arm = |suffix: &str| BenchMeta {
                    id: format!("{}/{}", spec.id, suffix),
                    group: spec.group.clone(),
                    tags: spec.tags.clone(),
                    index: __private::next_index(),
                    throughput: None,
                };
                let candidate = arm(&cand_name);
                let baseline = arm(&base_name);
                let arm_throughput = spec.throughput.map(DeferredThroughput::Value);
                benches.push(PlannedBench {
                    meta: candidate.clone(),
                    throughput: arm_throughput.clone(),
                    min_samples: None,
                    start: spec.candidate,
                    clone_probe: spec.candidate_probe,
                });
                benches.push(PlannedBench {
                    meta: baseline.clone(),
                    throughput: arm_throughput,
                    min_samples: None,
                    start: spec.baseline,
                    clone_probe: spec.baseline_probe,
                });
                let AbPairSpec {
                    id,
                    group,
                    tags,
                    throughput,
                    candidate: _,
                    baseline: _,
                    candidate_probe: _,
                    baseline_probe: _,
                    pair,
                    layout_copies,
                    min_pairs,
                    confirm_draws,
                    arm_names: _,
                } = spec;
                PlannedAbPair {
                    meta: BenchMeta {
                        id,
                        group,
                        tags,
                        index: 0,
                        throughput,
                    },
                    candidate,
                    baseline,
                    start: pair,
                    layout_copies,
                    min_pairs,
                    confirm_draws,
                }
            })
            .collect();
        for pair in &mut pairs {
            pair.meta.index = __private::next_index();
        }
    }
    (benches, pairs)
}

/// Order row records and pair records by group path then id — the
/// same order the tables render — so the JSON document and the printed
/// run agree row for row.
fn order_for_report(rows: &mut [BenchRow], ab_rows: &mut [(BenchMeta, AbOutcome)]) {
    rows.sort_by(|a, b| {
        a.meta
            .group
            .cmp(&b.meta.group)
            .then_with(|| a.meta.id.cmp(&b.meta.id))
    });
    ab_rows.sort_by(|a, b| a.0.group.cmp(&b.0.group).then_with(|| a.0.id.cmp(&b.0.id)));
}

/// Run document metadata: the same best-effort annotations
/// as `meta.json`, plus the resolved and user-facing baseline labels of
/// a compare run. All informational; none participates in any key.
fn json_run_info(inputs: RunInfoInputs<'_>, cli: &cli::Cli) -> json::RunInfo {
    json::RunInfo {
        session_start: Some(inputs.session_start),
        session_end: Some(SystemTime::now()),
        fingerprint: inputs.fingerprint.map(history::Fingerprint::to_hex),
        harness_version: env!("CARGO_PKG_VERSION").to_owned(),
        // Not observable without spawning a compiler; left null rather
        // than guessed, matching `meta.json`.
        toolchain: None,
        // Redacted like `meta.json`: the persisted document may carry
        // worker-environment secrets via `--worker-env`.
        argv: redacted_argv(),
        bench_ids: inputs.bench_ids,
        config_hash: inputs.config_hash.to_hex(),
        compare_baseline: inputs.compare.map(|target| target.fp.to_hex()),
        // Only a resolved comparison carries a label: a --compare-bin run
        // that fell back to solo (no recorded run) must not name a
        // baseline it is not comparing against.
        compare_baseline_label: inputs.compare.map(|_| compare_label(cli).to_owned()),
        removed: inputs.removed,
        // Analysis-only annotation band: never hashed into config_hash,
        // recorded so archived runs' annotation thresholds compare.
        share_threshold: cli.share_threshold,
        config: inputs.config,
        environment_warnings: inputs.environment_warnings,
        skipped: inputs.skipped,
    }
}

/// Report a fatal error and produce exit code 2.
fn report_fatal(err: &Error, color: cli::ColorMode) -> i32 {
    let _ = report::report_error(&mut std::io::stderr(), err, color);
    2
}

/// One run: filter, resume-or-measure each selected bench, persist each
/// result as it completes, pair each one against its stored baseline
/// when `--compare` is requested, then report the TUI table and/or the
/// JSON run document.
fn run_benches(cli: &cli::Cli, benches: Vec<PlannedBench>, pairs: Vec<PlannedAbPair>) -> i32 {
    // Whole-suite wall clock: the `--max-suite-time` budget bounds this
    // run from dispatch on, and the `--progress` ETA reuses the same
    // running mean. The budget is analysis-only (never hashed into
    // `config_hash`): it changes which benches a run measures, never
    // what a measured number means.
    let mut suite = SuiteClock::new(cli.max_suite_time);
    // The plan, not the filtered selection, is the run's identity: it is
    // what `meta.json` records (so run summaries describe the full plan)
    // and what baseline-only benches are resolved against, so a
    // positional filter does not fabricate `removed` rows.
    let plan_ids: Vec<String> = benches.iter().map(|bench| bench.meta.id.clone()).collect();
    let plan_id_set: std::collections::HashSet<&str> =
        plan_ids.iter().map(String::as_str).collect();
    // `--no-ab` skips the pair measurements of the run: a convenience
    // for runs that only want the solo arm numbers, which stay ordinary
    // benches measured, cached, and reported as usual.
    let selected_pairs: Vec<PlannedAbPair> = if cli.no_ab {
        Vec::new()
    } else {
        pairs
            .into_iter()
            .filter(|pair| selected_by(cli, &pair.meta))
            .collect()
    };
    let selected: Vec<PlannedBench> = benches
        .into_iter()
        .filter(|bench| selected_by(cli, &bench.meta))
        .collect();
    if selected.is_empty() && selected_pairs.is_empty() {
        eprintln!(
            "warning: no benches matched the filter{}; nothing to measure",
            cli.filter
                .as_ref()
                .map_or_else(String::new, |filter| format!(" `{filter}`"))
        );
    }

    // Run-start environment census: one warning line
    // per unstable CPU frequency policy, once per run, on stderr; the
    // warnings also persist with the run (meta.json, run document).
    let env_warnings = environment::collect();
    for warning in &env_warnings {
        eprintln!("warning: {warning}");
    }

    let resolution_ns = engine::measure_resolution(cli.timer);
    let cfg = run_measure_config(cli, resolution_ns);
    // The cache key hashes the knobs the user requested; the
    // effective values persist with the run (meta.json, run document)
    // instead, so re-measuring the clock never invalidates cached
    // results.
    let chash = run_cache_hash(cli);
    // Tracked-environment identity (`--track-env`): the recorded values
    // persist with the run's metadata, the hash gates resume and compare
    // in parallel to `config_hash`. Runs that track no keys carry `None`,
    // so stored results of untracked runs stay valid until their suite
    // opts in.
    let tracked_env = tracked_env_values(&cli.track_env);
    let identity = RunIdentity {
        config: chash,
        env: (!tracked_env.is_empty()).then(|| history::env_hash(&tracked_env)),
    };
    let session_start = SystemTime::now();

    let (exe, fp, ws_root, history) = discover_run_state();

    // Comparison target, resolved before the loop so
    // `latest` names a run completed before this one. A missing `latest`
    // is a normal cold start — the run measures solo with a warning —
    // while an unmatched or ambiguous fingerprint prefix is a usage
    // error the user must fix.
    let mut compare = match resolve_comparison(cli, history.as_ref(), fp, exe.as_deref()) {
        Ok(target) => target,
        Err(err) => {
            let _ = report::report_error(&mut std::io::stderr(), &err, cli.color);
            return 2;
        },
    };

    // Run-start persistence: the in-progress
    // `meta.json` (session_end null) keeps an interrupted run
    // discoverable by `--compare latest` and usable as a replay
    // baseline, and the executable is cached under the fingerprint the
    // run measured, verified byte-identical — a copy already present
    // under the same fingerprint is reused, so a fully-cached run
    // costs no large-file I/O. The comparison target's candidate
    // workers spawn from the verified copy, so the bytes a replay
    // compares are the bytes the fingerprint named. The compare target
    // resolved first: its bench ids are read before this run's own
    // `meta.json` can overwrite the same file (a same-fingerprint
    // compare). An empty selection measures nothing, so it rewrites no
    // metadata either.
    let run = history
        .as_ref()
        .zip(fp)
        .filter(|_| !selected.is_empty() || !selected_pairs.is_empty())
        .map(|(history, fp)| {
            let meta = run_start_meta(
                fp,
                &plan_ids,
                &cfg,
                &env_warnings,
                &tracked_env,
                &ws_root,
                session_start,
            );
            persist_run_start(history, fp, exe.as_deref(), &meta);
            (history, fp, meta)
        });
    if let (Some(target), Some(history), Some(fp)) = (compare.as_mut(), history.as_ref(), fp)
        && let Some(cached) = history.cached_executable(&fp)
    {
        target.cand_exe = cached;
    }

    // Measurement lock: one run measures at a time
    // per workspace, so concurrent runs cannot contaminate each other's
    // numbers or race the same result files. Advisory: a held lock
    // means this run proceeds contended, warned once here.
    let measure_lock = history
        .as_ref()
        .and_then(history::History::try_acquire_measure_lock);
    if measure_lock.is_none() && history.is_some() {
        eprintln!(
            "warning: another tourbillon run is measuring this workspace; this run's numbers are \
             contended"
        );
    }

    let mut rows: Vec<BenchRow> = Vec::with_capacity(selected.len());
    // Per-draw layout pad lengths for spawned comparison workers
    // (Mytkowicz): one RNG per run, so every draw samples a fresh
    // length.
    let mut layout_pad = engine::LayoutPadRng::from_clock();
    // Body I/O isolation for the in-process measurement section (solo
    // benches, clone probes, and A/B pair arms run here): stdout points
    // at stderr for as long as any body can run, so a bench body's
    // `println!` lands on stderr and stdout stays reserved for the
    // report tables and the `--json -` document. Restored before the
    // reports are written below.
    let stdout_guard = measurement_stdout_guard();
    let total = selected.len() + selected_pairs.len();
    let mut done = 0usize;
    // Benches and pairs the suite budget skipped, in dispatch order;
    // they render in no table, persist nothing, and are named here, on
    // the `--progress` lines, and in the JSON `skipped` array.
    let mut skipped: Vec<String> = Vec::new();
    for bench in selected {
        done += 1;
        let cap = suite.cap_fired();
        if cli.progress {
            if cap {
                eprintln!(
                    "[{done}/{total}] {} (skipped: suite time budget)",
                    bench.meta.id
                );
            } else {
                eprintln!(
                    "[{done}/{total}] {}{}",
                    bench.meta.id,
                    suite.eta_suffix(total + 1 - done)
                );
            }
        }
        if cap {
            skipped.push(bench.meta.id);
            continue;
        }
        let item_started = Instant::now();
        let row = match measure_bench(
            bench,
            cli,
            &cfg,
            identity,
            history.as_ref(),
            fp,
            compare.as_ref(),
            &mut layout_pad,
        ) {
            Ok(row) => row,
            Err(err) => return report_fatal(&err, cli.color),
        };
        suite.record_item(item_started.elapsed());
        rows.push(row);
    }

    // Baseline-only benches, from the ids the comparison target
    // captured at resolution time (before this run's `meta.json` was
    // written over the same file on a same-fingerprint compare).
    let removed: Vec<String> = match &compare {
        Some(target) => target
            .bench_ids
            .iter()
            .filter(|id| !plan_id_set.contains(id.as_str()))
            .cloned()
            .collect(),
        None => Vec::new(),
    };

    // The plan ids feed the JSON run document, which records the full plan.
    let plan_ids_for_json = plan_ids.clone();
    // A/B pairs: every selected pair measures fresh,
    // interleaved in this process, regardless of `--compare`; the pair
    // record goes to the run document only (see `run_ab_pairs`).
    let mut ab_rows = run_ab_pairs(
        cli,
        selected_pairs,
        &cfg,
        &mut layout_pad,
        total,
        &mut done,
        &mut suite,
        &mut skipped,
    );

    order_for_report(&mut rows, &mut ab_rows);

    // Rows that resumed this run: pairs never resume, so the solo rows
    // are the whole count. Computed once for the run-end metadata and
    // the summary line below.
    let cached_rows = rows.iter().filter(|row| row.outcome.cached).count();

    // Run-end bookkeeping: the session end is
    // recorded after the A/B pairs — the pairs are part of the run —
    // and the opportunistic bin gc follows. Warnings only: cache
    // problems never fail a run.
    if let Some((history, fp, mut meta)) = run {
        let ended = SystemTime::now();
        meta.session_end = Some(unix_secs(ended));
        meta.session_end_ns = Some(unix_nanos(ended));
        meta.cached_rows = Some(cached_rows);
        if let Err(err) = history.save_meta(&fp, &meta) {
            eprintln!("warning: cannot persist run metadata: {err}");
        }
        let keep = cli.gc.unwrap_or(history::DEFAULT_KEEP_BINS);
        history.gc(keep);
    }
    // Measurement is over (and the bin gc ran): release the workspace
    // measurement lock before the reports.
    drop(measure_lock);

    // A regressed verdict — compare rows and A/B pairs alike — exits 1
    // so `--compare` works as a CI gate; `--no-fail-on-regressed`
    // keeps the verdicts in the table and JSON but exits 0.
    let exit = i32::from(
        !cli.no_fail_on_regressed
            && (rows.iter().any(|row| {
                row.comparison
                    .as_ref()
                    .is_some_and(|comparison| comparison.verdict == Verdict::Regressed)
            }) || ab_rows
                .iter()
                .any(|(_, outcome)| outcome.verdict == Verdict::Regressed)),
    );
    // Measurement is over: stdout carries the reports again.
    drop(stdout_guard);

    // TUI table. Suppressed by `--quiet`, and by `--json -` so stdout
    // carries exactly one machine-readable document. A failed report
    // write (a closed pipe, a full disk) never overwrites the verdict
    // exit code: the run measured, decided, and persisted.
    if !cli.quiet && cli.json.as_deref() != Some("-") {
        let stdout = std::io::stdout();
        let mut out = stdout.lock();
        let table_opts = report::TableOpts {
            width: cli.width,
            wide: cli.wide,
            share_threshold: cli.share_threshold,
        };
        let reported = if let Some(target) = &compare {
            // The header names what was compared against: the user-facing
            // spec (`--compare` spec or `--compare-bin` path) plus a
            // fingerprint prefix, so an archived table row can be mapped
            // back to the exact baseline run.
            let label = format!("{} ({})", compare_label(cli), &target.fp.to_hex()[..8]);
            report::report_compare(
                &mut out,
                &report_rows(&rows, &removed),
                &label,
                table_opts,
                cli.color,
            )
        } else {
            report::report_solo(&mut out, &rows, table_opts, cli.color)
        };
        if let Err(err) = reported {
            let _ = report::report_error(&mut std::io::stderr(), &Error::Io(err), cli.color);
            return exit;
        }
        if !ab_rows.is_empty()
            && let Err(err) = report::report_ab(&mut out, &ab_rows, table_opts, cli.color)
        {
            let _ = report::report_error(&mut std::io::stderr(), &Error::Io(err), cli.color);
            return exit;
        }
    }

    if let Some(path) = &cli.json {
        let info = json_run_info(
            RunInfoInputs {
                session_start,
                fingerprint: fp,
                config_hash: chash,
                compare: compare.as_ref(),
                removed,
                bench_ids: plan_ids_for_json,
                config: cfg,
                environment_warnings: env_warnings,
                skipped: skipped.clone(),
            },
            cli,
        );
        let entries: Vec<json::ReportEntry> = rows
            .iter()
            .map(|row| json::ReportEntry {
                id: row.meta.id.as_str(),
                tags: row.meta.tags.as_slice(),
                outcome: &row.outcome,
                comparison: row.comparison.as_ref(),
                throughput: row.meta.throughput,
            })
            .collect();
        let doc = json::run_document_with_ab(&info, &entries, &ab_rows);
        if let Err(err) = json::write_run_document(path, &doc) {
            let _ = report::report_error(&mut std::io::stderr(), &Error::Io(err), cli.color);
            return exit;
        }
    }

    // Resume summary (stderr, after the reports): a fully-resumed run is
    // otherwise indistinguishable from a fresh one at run granularity,
    // and the per-row `cached` note is invisible under `--quiet` and
    // dropped from narrow tables. Printed only when rows actually
    // resumed, so fresh runs stay silent.
    if cached_rows > 0 {
        eprintln!(
            "{cached_rows} of {} rows served from cache; --no-resume re-measures, --rerun \
             <pattern> picks rows",
            rows.len()
        );
    }
    // The suite-budget counterpart of the resume summary: a truncated
    // run must stay distinguishable from a finished one at run
    // granularity, and the skipped ids are the record of what the run
    // did not do.
    if !skipped.is_empty() {
        eprintln!(
            "--max-suite-time skipped {} of {} benches and pairs: {}",
            skipped.len(),
            total,
            skipped.join(", ")
        );
    }

    exit
}

/// Compact wall-time text for the `--progress` ETA and the suite-budget
/// lines: `250ms`, `4.2s`, `2m10s`, `1h05m`. Rounded, not exact — these
/// lines inform, they never key anything.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn approx_wall(secs: f64) -> String {
    if !(0.0..60.0).contains(&secs) {
        let whole = secs.floor() as u64;
        if whole < 3600 {
            format!("{}m{}s", whole / 60, whole % 60)
        } else {
            format!("{}h{:02}m", whole / 3600, whole % 3600 / 60)
        }
    } else if secs < 1.0 {
        format!("{}ms", (secs * 1000.0).round() as u64)
    } else {
        format!("{secs:.1}s")
    }
}

/// Whole-suite wall clock of one run: the `--max-suite-time` budget
/// and the `--progress` ETA. The clock starts at run dispatch, before
/// selection, history work, and comparisons, so the budget bounds the
/// run's wall time as the user experiences it. Stopping semantics: the
/// cap is checked between items, the item running when it fires always
/// finishes, and every later item is skipped whole — resume loads and
/// comparisons included — keeping the bound simple and predictable.
struct SuiteClock {
    started: Instant,
    /// `--max-suite-time`; `None` runs without a budget (ETA only).
    limit: Option<Duration>,
    /// Whether the exhausted warning already printed; it fires once.
    warned: bool,
    /// Wall cost of every completed item, cached and measured alike —
    /// both are real suite time and both predict future items roughly.
    items: u64,
    cost_ns_total: u64,
}

impl SuiteClock {
    fn new(limit: Option<Duration>) -> Self {
        Self {
            started: Instant::now(),
            limit,
            warned: false,
            items: 0,
            cost_ns_total: 0,
        }
    }

    /// Whether the suite budget is exhausted; false without one. The
    /// first exhausted check announces the skip rule once, so a silent
    /// tail is never mistaken for finished work.
    fn cap_fired(&mut self) -> bool {
        let Some(limit) = self.limit else {
            return false;
        };
        let elapsed = self.started.elapsed();
        let fired = elapsed >= limit;
        if fired && !self.warned {
            self.warned = true;
            eprintln!(
                "warning: --max-suite-time {} exhausted after {}; the remaining benches and pairs \
                 skip measurement",
                approx_wall(limit.as_secs_f64()),
                approx_wall(elapsed.as_secs_f64())
            );
        }
        fired
    }

    /// Fold one completed item's wall cost into the ETA running mean.
    fn record_item(&mut self, elapsed: Duration) {
        self.cost_ns_total = self.cost_ns_total.saturating_add(nanos_saturated(elapsed));
        self.items += 1;
    }

    /// Progress-line ETA for `remaining` items counting the one about to
    /// run: the running mean over completed items, projected onto the
    /// rest of the suite. The mean is a rough predictor — cached rows
    /// skew it down, pairs up — so the text is marked `est.`. Empty
    /// until the first item completes.
    fn eta_suffix(&self, remaining: usize) -> String {
        if self.items == 0 {
            return String::new();
        }
        #[allow(clippy::cast_precision_loss)]
        let mean_ns = self.cost_ns_total as f64 / self.items as f64;
        #[allow(clippy::cast_precision_loss)]
        let left_secs = mean_ns * remaining as f64 / 1e9;
        format!(" (est. ~{} left)", approx_wall(left_secs))
    }
}

/// `run_benches`'s measurement guard: redirects stdout to stderr while
/// bench bodies run. `None` — with a warning, never a failed run — when
/// the platform redirect is unavailable, leaving body output able to
/// mix into stdout.
fn measurement_stdout_guard() -> Option<stdio::StdoutRedirect> {
    match stdio::StdoutRedirect::new() {
        Ok(guard) => Some(guard),
        Err(err) => {
            eprintln!(
                "warning: cannot redirect stdout during measurement ({err}); bench bodies' output \
                 may mix into it"
            );
            None
        },
    }
}

/// Attach the clone share of a cloning shared-input entry:
/// measure the per-execution clone cost once with the same probe
/// machinery as the solo run and record its share of the per-iteration
/// estimate. The measurement stays work+clone; the share informs, it
/// never adjusts the estimate. A degenerate estimate (sub-timer-resolution
/// samples) leaves the share undefined.
fn attach_clone_share(probe: Option<StartBody>, outcome: &mut BenchOutcome, cfg: &MeasureConfig) {
    let Some(probe) = probe else {
        return;
    };
    if outcome.note == Note::TooFast
        || !outcome.estimate.mean.is_finite()
        || outcome.estimate.mean <= 0.0
    {
        return;
    }
    let mut clone = probe();
    let cost = engine::measure_clone_cost(&mut *clone, cfg);
    outcome.clone_share = Some(cost / outcome.estimate.mean);
}

/// First canonical bench id registered by more than one planned entry:
/// duplicate ids would silently overwrite each other's results files
/// and resume from the wrong stored row, and baseline pairing by id
/// would reach the wrong body. `args`/`types` duplicates are rejected
/// at macro expansion; this check covers everything else (renamed
/// attribute benches, programmatic specs, pair arms colliding with
/// handwritten ids). Pair ids themselves are not results-file keys, so
/// only bench ids (pair arms included) are checked.
fn duplicate_id(benches: &[PlannedBench]) -> Option<&str> {
    let mut seen = std::collections::HashSet::with_capacity(benches.len());
    for bench in benches {
        if !seen.insert(bench.meta.id.as_str()) {
            return Some(bench.meta.id.as_str());
        }
    }
    None
}

/// Filter semantics: `cli::pattern_selects` on the entry's identity —
/// an id pattern matches the canonical id, a `tag:` pattern matches
/// any of the entry's tags (anchors apply per tag, untagged entries
/// never match). `--skip` excludes (any of them matches), the
/// positional filter includes.
fn selected_by(cli: &cli::Cli, meta: &BenchMeta) -> bool {
    if cli
        .skip
        .iter()
        .any(|skip| cli::pattern_selects(skip, &meta.id, &meta.tags))
    {
        return false;
    }
    if let Some(filter) = &cli.filter
        && !cli::pattern_selects(filter, &meta.id, &meta.tags)
    {
        return false;
    }
    true
}

/// The run facts gathered once at run start, grouped so
/// [`json_run_info`]'s call site stays flat.
struct RunInfoInputs<'a> {
    session_start: SystemTime,
    fingerprint: Option<history::Fingerprint>,
    config_hash: history::ConfigHash,
    compare: Option<&'a CompareTarget>,
    removed: Vec<String>,
    bench_ids: Vec<String>,
    config: MeasureConfig,
    environment_warnings: Vec<String>,
    /// Benches and pairs skipped by the `--max-suite-time` budget.
    skipped: Vec<String>,
}

/// The A/B pair section of one run: every selected pair measures fresh,
/// interleaved in this process, regardless of `--compare` — the pair ratio
/// is its own question (arm vs arm), and the record goes to the run
/// document only: the arms persist their solo results like any bench, and
/// the ratio is meaningless to resume. Pairs are whole-suite-budget items
/// like benches: once the `--max-suite-time` cap fires, a not-yet-started
/// pair is skipped and named.
///
/// Rigor resolution per pair, in the ownership order — the pair's
/// explicit spec knob, an explicit CLI flag, then the default:
///
/// - Layout copies: the requested count at every cost class (spec, flag, or
///   [`cli::DEFAULT_LAYOUT_COPIES`]). The sweep's between-copy spread widens a tiny effect's
///   interval honestly instead of collapsing it into `inconclusive (placement)`.
/// - Confirmation draws: the spec count, the flag, else 1. The path follows the cost class
///   ([`engine::pair_is_micro`]): a cheap-and-micro pair redraws in-process over freshly built
///   bodies of the same compiled layout copies — no worker spawn, the redraw's sampling is its
///   whole cost — and the settled record carries the in-process grade (`confirmed-in-process`),
///   distinct from a fresh-process confirmation; any other pair redraws in fresh worker processes.
/// - Sample budget: a cheap-and-micro pair samples each arm at the scaled budget
///   ([`engine::micro_sample_iters`]); any other pair samples at its full probe count.
///
/// The cost estimate is free: both arms probe before the pair loop
/// anyway, and the probe results classify the pair, size its samples and
/// feed the pair draw directly ([`engine::compare_arms_probed`]).
fn run_ab_pairs(
    cli: &cli::Cli,
    pairs: Vec<PlannedAbPair>,
    cfg: &MeasureConfig,
    layout_pad: &mut engine::LayoutPadRng,
    total: usize,
    done: &mut usize,
    suite: &mut SuiteClock,
    skipped: &mut Vec<String>,
) -> Vec<(BenchMeta, AbOutcome)> {
    let mut ab_rows: Vec<(BenchMeta, AbOutcome)> = Vec::with_capacity(pairs.len());
    for pair in pairs {
        *done += 1;
        let cap = suite.cap_fired();
        let PlannedAbPair {
            meta,
            candidate,
            baseline,
            mut start,
            layout_copies,
            min_pairs,
            confirm_draws,
        } = pair;
        if cli.progress {
            if cap {
                eprintln!(
                    "[{done}/{total}] pair {} (skipped: suite time budget)",
                    meta.id
                );
            } else {
                eprintln!(
                    "[{done}/{total}] pair {}{}",
                    meta.id,
                    suite.eta_suffix(total + 1 - *done)
                );
            }
        }
        if cap {
            skipped.push(meta.id);
            continue;
        }
        let item_started = Instant::now();
        // Effective pair floor: an explicit `--min-samples` value raised by
        // the pair's own opt-in. The CLI default solo floor resolves inside
        // measure_config and stops at the solo loop, so only an explicit
        // flag reaches the pair path.
        let mut pair_cfg = *cfg;
        pair_cfg.min_samples = cli.min_samples.unwrap_or(0).max(min_pairs.unwrap_or(0));
        // Copy count: the pair spec, an explicit flag, or the default;
        // 0 disables the sweep.
        let copies = layout_copies
            .or(cli.layout_copies)
            .unwrap_or(cli::DEFAULT_LAYOUT_COPIES)
            .max(1);
        // Probe one body per arm before materializing the sweep: the
        // cost classification runs on the probe results, an
        // unduplicated draw (an explicit count of 1) reuses the probed
        // bodies and their warm-up, and the confirmation redraw's
        // workers run at the two counts. A duplicated draw builds a fresh
        // sweep whose every copy starts from the same unmeasured state,
        // with the copy priming inside the pair loop settling steady
        // state — the probed body would otherwise carry a longer warm-up
        // than the other copies.
        let (mut cand_probe, mut base_probe) = start(1);
        let cand_iters = engine::probe_arm(&mut *cand_probe[0], &pair_cfg);
        let base_iters = engine::probe_arm(&mut *base_probe[0], &pair_cfg);
        let micro = engine::pair_is_micro(cand_iters, base_iters);
        // Sample budget: a cheap-and-micro pair samples each arm at the
        // scaled count; any other pair keeps its full-slice probe count.
        let (cand_iters, base_iters) = if micro {
            (
                engine::micro_sample_iters(cand_iters, &pair_cfg),
                engine::micro_sample_iters(base_iters, &pair_cfg),
            )
        } else {
            (cand_iters, base_iters)
        };
        let (mut cand_bodies, mut base_bodies) =
            if copies == 1 { (cand_probe, base_probe) } else { start(copies) };
        let cand: Vec<BenchFn> = cand_bodies
            .iter_mut()
            .map(|body| &mut **body as BenchFn)
            .collect();
        let base: Vec<BenchFn> = base_bodies
            .iter_mut()
            .map(|body| &mut **body as BenchFn)
            .collect();
        let started = Instant::now();
        let mut outcome =
            engine::compare_arms_probed(cand, base, cand_iters, base_iters, &pair_cfg);
        let first_cost_ns = elapsed_ns_since(started);
        let (draws, confirm_path) =
            confirm_draws_resolution(confirm_draws, cli.confirm_draws, micro);
        // Both redraw paths run at the first draw's counts — the
        // fresh-process one through `redraw_pair`'s explicit iteration
        // arguments, the in-process one through `compare_arms_probed`'s
        // — so every draw's samples land at the same budget without
        // re-probing.
        match confirm_path {
            ConfirmPath::InProcess => settle_outcome(
                &mut outcome,
                &meta.id,
                first_cost_ns,
                copies,
                draws,
                confirm_path,
                &pair_cfg,
                || {
                    // A micro pair's redraw pays no ceremony: freshly
                    // built bodies of the same compiled layout copies,
                    // no worker spawn, no layout pad. The cost is the
                    // sampling alone, and the record carries the
                    // in-process grade.
                    let (mut cand_bodies, mut base_bodies) = start(copies);
                    let cand: Vec<BenchFn> = cand_bodies
                        .iter_mut()
                        .map(|body| &mut **body as BenchFn)
                        .collect();
                    let base: Vec<BenchFn> = base_bodies
                        .iter_mut()
                        .map(|body| &mut **body as BenchFn)
                        .collect();
                    let redrawn =
                        engine::compare_arms_probed(cand, base, cand_iters, base_iters, &pair_cfg);
                    Ok(engine::ConfirmDraw::from(&redrawn))
                },
            ),
            ConfirmPath::FreshProcess => settle_outcome(
                &mut outcome,
                &meta.id,
                first_cost_ns,
                copies,
                draws,
                confirm_path,
                &pair_cfg,
                || {
                    let pad_len = Some(layout_pad.next_pad_len());
                    redraw_pair(
                        &candidate, &baseline, copies, cand_iters, base_iters, &pair_cfg, pad_len,
                    )
                    .map(|drawn| engine::ConfirmDraw::from(&drawn))
                },
            ),
        }
        outcome.id.clone_from(&meta.id);
        outcome.candidate.clone_from(&candidate.id);
        outcome.baseline.clone_from(&baseline.id);
        suite.record_item(item_started.elapsed());
        ab_rows.push((meta, outcome));
    }
    ab_rows
}

/// Confirmation-draw resolution of one pair in the ownership order: the
/// pair's explicit spec count, an explicit `--confirm-draws` flag, then
/// the default count. The path follows the pair's cost class: an
/// explicit knob asks for the fresh-process redraw whatever the arms
/// cost, while the default confirms a cheap-and-micro pair in-process
/// (the redraw's sampling is its whole cost) and any other pair in
/// fresh worker processes. Returns the draw count and the redraw's
/// path.
fn confirm_draws_resolution(
    pair: Option<usize>,
    cli: Option<usize>,
    micro: bool,
) -> (usize, ConfirmPath) {
    if let Some(draws) = pair.or(cli) {
        return (draws, ConfirmPath::FreshProcess);
    }
    let path = if micro { ConfirmPath::InProcess } else { ConfirmPath::FreshProcess };
    (cli::DEFAULT_CONFIRM_DRAWS, path)
}

/// One bench of the run: resume-or-measure,
/// checkpoint the result, pair it against its stored baseline, and
/// enrich the persisted record with the comparison. Returns the bench's
/// row record (`comparison` `None` when the row renders without one);
/// a measurement error (an invalid engine config) propagates to the run
/// loop.
fn measure_bench(
    bench: PlannedBench,
    cli: &cli::Cli,
    cfg: &MeasureConfig,
    identity: RunIdentity,
    history: Option<&history::History>,
    fp: Option<history::Fingerprint>,
    compare: Option<&CompareTarget>,
    layout_pad: &mut engine::LayoutPadRng,
) -> Result<BenchRow, Error> {
    // Effective sample floor of this bench: the CLI's resolved floor raised
    // by the bench's own opt-in, which rides the binary fingerprint and
    // never enters the config hash. The comparison's pair loop below builds
    // its own floor from the explicit flag and this opt-in.
    let bench_min_samples = bench.min_samples;
    let cfg = bench_measure_config(cfg, bench.min_samples);
    // Selection is past, so the deferred throughput can resolve
    // safely: only measured or reported benches evaluate their
    // thunks (see [`DeferredThroughput`]).
    let throughput = bench.throughput.map(DeferredThroughput::eval);
    let mut meta = bench.meta;
    meta.throughput = throughput;
    let key = history::bench_key(&meta.id);
    // Stored baseline entry of this bench, read
    // before the resume decision: a loaded cross-session comparison
    // needs the candidate freshly measured. The entry must record
    // this bench's id and carry a resolvable timing — a degenerate
    // (`too_fast`) baseline has a zero mean, and any positive
    // candidate mean would fake a regressed verdict against it.
    let baseline = baseline_or_skip(
        compare
            .zip(history)
            .and_then(|(target, history)| history.load_result(&target.fp, &key)),
        &meta,
    );
    // A loaded comparison pairs this run's fresh samples with the
    // stored baseline; a resumed outcome would pair two stored
    // records, so such a bench re-measures.
    let loaded_compare = baseline.is_some()
        && compare.is_some_and(|target| {
            target.exe.is_none() || target.base_index(&meta.id, meta.index).is_none()
        });
    let mut stored_result: Option<history::StoredResult> = None;
    // Resume: a stored result under the same
    // fingerprint and measurement config renders as cached;
    // `--no-resume` and `--rerun` force re-measurement.
    let outcome = if !cli.no_resume
        && !rerun_matches(cli, &meta)
        && !loaded_compare
        && let Some((history, fp)) = history.zip(fp)
        && let Some(stored) = history.load_result(&fp, &key)
        && stored.config_hash == identity.config
        && stored.id == meta.id
        && env_hash_matches(stored.env_hash, identity.env)
    {
        stored_result = Some(stored.clone());
        stored.into_outcome()
    } else {
        let mut body = (bench.start)();
        let started = SystemTime::now();
        let mut outcome = engine::measure(&meta, &mut *body, &cfg)?;
        attach_clone_share(bench.clone_probe, &mut outcome, &cfg);
        if let Some((history, fp)) = history.zip(fp) {
            let result = history::StoredResult::new(
                meta.id.clone(),
                identity.config,
                outcome.clone(),
                unix_secs(started),
                elapsed_ns(started),
                Some(cfg.timer_resolution_ns),
                cfg.timer,
            )
            .with_env_hash(identity.env);
            // A failed checkpoint never fails the run; the next run
            // simply re-measures.
            if let Err(err) = history.save_result(&fp, &key, &result) {
                eprintln!("warning: cannot persist `{}`: {err}", meta.id);
            }
            stored_result = Some(result);
        }
        outcome
    };
    // Pairing: only benches with a stored
    // baseline result are compared; the others render as added rows.
    // A worker failure during sampling costs exactly one row's
    // comparison — a dash where the verdict would sit — never the
    // whole run.
    let mut comparison = None;
    let mut baseline_iters = 0;
    if let (Some(target), Some(stored)) = (compare, baseline.as_ref()) {
        baseline_iters = stored.outcome.samples.iters;
        // Comparison pair-loop floor: an explicit `--min-samples` value
        // raised by the bench's own opt-in (the comparison samples the
        // same body). Like the pair path, only an explicit flag reaches
        // here, not the CLI default solo floor.
        let pair_cfg = MeasureConfig {
            min_samples: cli
                .min_samples
                .unwrap_or(0)
                .max(bench_min_samples.unwrap_or(0)),
            ..cfg
        };
        // A tracking run comparing against a baseline recorded under
        // different tracked values: the pairing still happens (the
        // user asked for this baseline), but the crossing is named.
        if let Some(current) = identity.env
            && stored.env_hash != Some(current)
        {
            let recorded = match stored.env_hash {
                Some(_) => "the baseline was measured under different --track-env values",
                None => {
                    "the baseline recorded no --track-env values, so its environment is unknown"
                },
            };
            eprintln!(
                "warning: baseline of `{}`: {recorded}; the delta may mix two environments",
                meta.id
            );
        }
        comparison = match compare_bench(
            target,
            &meta,
            &outcome,
            stored,
            &pair_cfg,
            &cli.worker_env,
            layout_pad,
            cli.confirm_draws.unwrap_or(cli::DEFAULT_CONFIRM_DRAWS),
        ) {
            // Baseline pairing is by fingerprint and bench id only, so a
            // baseline measured under different knobs (e.g. --max-time)
            // still pairs; the annotation keeps the mixed-config delta
            // from reading as an apples-to-apples one.
            Ok(comparison) => comparison.map(|mut outcome| {
                outcome.baseline_config_differs = stored.config_hash != identity.config;
                outcome
            }),
            Err(err) => {
                eprintln!(
                    "warning: comparison of `{}` failed: {err}; rendering the row without \\
                     a baseline comparison",
                    meta.id
                );
                None
            },
        };
        // Annotate the comparison with the stored baseline's own
        // quality note and config hash: the run document and the
        // persisted record then show what was compared against
        // without needing the baseline's results file.
        if let Some(comparison) = comparison.as_mut() {
            comparison.baseline_note = Some(stored.outcome.note);
            comparison.baseline_config_hash = Some(stored.config_hash.to_hex());
        }
    }
    // The comparison record persists with the per-bench result file
    // (raw paired samples included), so later runs
    // can re-analyze the pairing. The plain result was already
    // checkpointed for resume; this enriching rewrite is a cache
    // problem at worst.
    if let (Some(result), Some(comparison)) = (stored_result.as_mut(), comparison.as_ref())
        && let Some((history, fp)) = history.zip(fp)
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
    Ok(BenchRow {
        meta,
        outcome,
        comparison,
    })
}

/// Settle a change verdict against confirmation draws, writing the
/// settled verdict, the confirmation record, and — when a redraw
/// downgraded the verdict to `inconclusive` — the `Unconfirmed`
/// reason into `outcome`. The first-draw verdict stands unless a
/// redraw disagreed, which downgrades it to `inconclusive`. A failed
/// redraw keeps the single-draw verdict under a warning: the failure
/// is environmental. `draws` is the resolved confirmation-draw count
/// (0 disables); `path` picks the redraw's execution and the record's
/// grade (see [`types::ConfirmPath`]).
pub(crate) fn settle_outcome<O: Settleable>(
    outcome: &mut O,
    id: &str,
    first_cost_ns: u64,
    copies: usize,
    draws: usize,
    path: ConfirmPath,
    cfg: &MeasureConfig,
    redraw: impl FnMut() -> Result<engine::ConfirmDraw, Error>,
) {
    let (verdict, first_pct) = outcome.first_draw();
    let Some(record) = engine::confirm_verdict(
        verdict,
        first_pct,
        first_cost_ns,
        copies,
        draws,
        cfg,
        path,
        redraw,
    ) else {
        return;
    };
    if let Confirmation::Failed { reason, .. } = &record {
        eprintln!(
            "warning: layout confirmation draw of `{id}` failed: {reason}; keeping the \
             single-draw verdict"
        );
    }
    let unconfirmed = matches!(record, Confirmation::Unconfirmed { .. });
    let settled = if unconfirmed { Verdict::Inconclusive } else { verdict };
    let (verdict_slot, confirmation_slot, reason_slot) = outcome.settle_slots();
    *verdict_slot = settled;
    *confirmation_slot = Some(record);
    if unconfirmed {
        *reason_slot = Some(InconclusiveReason::Unconfirmed);
    }
}

/// One confirmation draw of an A/B pair: both arms served by worker
/// processes of this binary, so the placement of the two bodies is a
/// fresh address-space draw instead of the parent's. A duplicated
/// pair spawns one worker per copy of each arm, so the redraw cycles
/// the same copy sweep as the first draw; an
/// unduplicated pair passes no copy key, so the workers serve the
/// plain dyn-dispatched body — the same shape the first draw ran. The
/// workers run at the first draw's iteration counts (`cand_iters`,
/// `base_iters`, the arms' probe results) instead of probing again.
/// The workers share one random-length layout pad (`pad_len`), like any
/// other draw.
fn redraw_pair(
    candidate: &BenchMeta,
    baseline: &BenchMeta,
    copies: usize,
    cand_iters: u64,
    base_iters: u64,
    cfg: &MeasureConfig,
    pad_len: Option<u16>,
) -> Result<AbOutcome, Error> {
    let exe = std::env::current_exe()?;
    let read_timeout = engine::worker_read_timeout(cfg);
    let spawn = |meta: &BenchMeta, copy: usize| -> Result<engine::Worker, Error> {
        // `copies < 2` runs the pair unduplicated, matching the first
        // draw's plain-body shape; a copy key would route the worker
        // through a `body_copy` instantiation the first draw never
        // measured, a shape change unrelated to layout.
        let arm_copy = (copies >= 2).then_some(copy);
        engine::Worker::spawn(
            &exe,
            meta.index,
            &meta.id,
            cfg.timer,
            &[],
            pad_len,
            arm_copy,
            read_timeout,
        )
    };
    let cand = (0..copies)
        .map(|k| spawn(candidate, k))
        .collect::<Result<Vec<_>, _>>()?;
    let base = (0..copies)
        .map(|k| spawn(baseline, k))
        .collect::<Result<Vec<_>, _>>()?;
    engine::compare_live_copies(cand, base, cand_iters, base_iters, cfg)
}

/// The bench's effective measure config: `cfg` with the sample floor
/// raised to the bench's opt-in. The CLI floor is hashed into
/// `config_hash` as part of `cfg`; the per-bench floor rides the binary
/// fingerprint (a change rebuilds and re-fingerprints), so raising it
/// here never changes the stored hash.
fn bench_measure_config(cfg: &MeasureConfig, min_samples: Option<usize>) -> MeasureConfig {
    let mut cfg = *cfg;
    cfg.min_samples = cfg.min_samples.max(min_samples.unwrap_or(0));
    cfg
}

/// Comparison table rows: both-sided rows with their
/// comparison, current-only benches as added, baseline-only ids as
/// removed.
fn report_rows(rows: &[BenchRow], removed: &[String]) -> Vec<report::CompareRow> {
    let mut rows: Vec<report::CompareRow> = rows
        .iter()
        .map(|row| match &row.comparison {
            Some(comparison) => report::CompareRow::Compared {
                meta: row.meta.clone(),
                outcome: row.outcome.clone(),
                comparison: comparison.clone(),
            },
            None => report::CompareRow::Added {
                meta: row.meta.clone(),
                outcome: row.outcome.clone(),
            },
        })
        .collect();
    rows.extend(removed.iter().cloned().map(report::CompareRow::Removed));
    rows
}

/// Whether `--rerun <pattern>` selects `meta` for re-measurement (same
/// pattern semantics as the filter and `--skip`: id patterns, or `tag:`
/// patterns matching any of the entry's tags).
fn rerun_matches(cli: &cli::Cli, meta: &BenchMeta) -> bool {
    cli.rerun
        .as_ref()
        .is_some_and(|pattern| cli::pattern_selects(pattern, &meta.id, &meta.tags))
}

/// The `--log` view: every recorded run of this workspace, newest
/// first, on stdout. One line per run:
/// fingerprint, session end, bench count, cached-executable marker,
/// warning count, and the recorded argv.
fn print_run_log() {
    match history::open(Some(workspace_root())) {
        Ok(history) => {
            for summary in history.run_summaries() {
                let ended = match summary.session_end {
                    Some(end) => end.to_string(),
                    None => "in progress".to_owned(),
                };
                let bin = if summary.has_bin { " bin" } else { "" };
                let warnings = if summary.warnings > 0 {
                    format!(
                        " {} warning{}",
                        summary.warnings,
                        if summary.warnings == 1 { "" } else { "s" }
                    )
                } else {
                    String::new()
                };
                println!(
                    "{}  {}  {:>3} benches{bin}{warnings}  {}",
                    summary.fp.to_hex(),
                    ended,
                    summary.bench_count,
                    summary.argv.join(" ")
                );
            }
        },
        Err(err) => eprintln!("warning: history unavailable: {err}"),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::{ab_pair, ab_pair_mut, bench_fn, types::Timer};

    /// Value counting its clones into the global below, so the args
    /// entry's per-execution clone is observable from the test body.
    struct CountingArg(Vec<u64>);

    impl Clone for CountingArg {
        fn clone(&self) -> Self {
            ARGS_CLONES.fetch_add(1, Ordering::Relaxed);
            CountingArg(self.0.clone())
        }
    }

    static ARGS_CLONES: AtomicUsize = AtomicUsize::new(0);

    #[crate::bench(args = [CountingArg(vec![1, 2, 3])])]
    fn args_entry_clones_per_call(value: CountingArg) {
        std::hint::black_box(value);
    }

    /// Canonical id of the attribute `args` entry above.
    const ARGS_BENCH_ID: &str = "args_entry_clones_per_call/CountingArg(vec![1,2,3])";

    /// Plan without this module's attribute entry, so tests asserting
    /// exact plan contents see only the specs they register themselves.
    fn own_plan(builder: RegistryBuilder) -> (Vec<PlannedBench>, Vec<PlannedAbPair>) {
        let (benches, pairs) = plan(Some(builder));
        (
            benches
                .into_iter()
                .filter(|b| b.meta.id != ARGS_BENCH_ID)
                .collect(),
            pairs,
        )
    }

    #[test]
    fn ab_pair_arms_and_pair_ids_expand_in_the_plan() {
        let builder = RegistryBuilder::new().ab_pair(ab_pair(
            "matrix/l3",
            || 0u64,
            |n: &u64| {
                std::hint::black_box(n);
            },
            |n: &u64| {
                std::hint::black_box(n);
            },
        ));
        let (benches, pairs) = own_plan(builder);
        let ids: Vec<&str> = benches.iter().map(|b| b.meta.id.as_str()).collect();
        assert_eq!(ids, ["matrix/l3/candidate", "matrix/l3/baseline"]);
        assert_eq!(pairs.len(), 1);
        assert_eq!(pairs[0].meta.id, "matrix/l3");
        assert_eq!(pairs[0].candidate.id, "matrix/l3/candidate");
        assert_eq!(pairs[0].baseline.id, "matrix/l3/baseline");
        // By-ref arms and plain attribute entries never carry probes.
        assert!(benches.iter().all(|b| b.clone_probe.is_none()));
        let builder = RegistryBuilder::new().ab_pair(ab_pair_mut(
            "matrix/l3",
            || 0u64,
            |n: u64| {
                std::hint::black_box(n);
            },
            |n: u64| {
                std::hint::black_box(n);
            },
        ));
        let (benches, _) = own_plan(builder);
        assert!(benches.iter().all(|b| b.clone_probe.is_some()));
    }

    #[test]
    fn registry_args_entries_carry_a_one_clone_probe() {
        // The attribute `args` entry registered at the top of this module:
        // its timed body clones the built value per execution, so the
        // plan carries a clone probe and one probe call clones exactly
        // once, mirroring `bench_with_setup_mut`'s probe.
        let (benches, _) = plan(None);
        let bench = benches
            .into_iter()
            .find(|b| b.meta.id.starts_with("args_entry_clones_per_call"))
            .expect("the args attribute entry is planned");
        let probe = bench.clone_probe.expect("args entries carry a clone probe");
        let mut probe = probe();
        let before = ARGS_CLONES.load(Ordering::Relaxed);
        probe();
        probe();
        assert_eq!(
            ARGS_CLONES.load(Ordering::Relaxed) - before,
            2,
            "one clone per probe call"
        );
        let mut body = (bench.start)();
        body();
        assert_eq!(
            ARGS_CLONES.load(Ordering::Relaxed) - before - 2,
            1,
            "the timed body clones once per call"
        );
    }

    #[test]
    fn custom_arm_names_reach_the_plan() {
        let builder = RegistryBuilder::new().ab_pair(
            ab_pair(
                "zstd/decode",
                || 0u64,
                |n: &u64| {
                    std::hint::black_box(n);
                },
                |n: &u64| {
                    std::hint::black_box(n);
                },
            )
            .with_arm_names("zstdx", "libzstd"),
        );
        let (benches, pairs) = own_plan(builder);
        let ids: Vec<&str> = benches.iter().map(|b| b.meta.id.as_str()).collect();
        assert_eq!(ids, ["zstd/decode/zstdx", "zstd/decode/libzstd"]);
        assert_eq!(pairs[0].candidate.id, "zstd/decode/zstdx");
        assert_eq!(pairs[0].baseline.id, "zstd/decode/libzstd");
    }

    #[test]
    fn plan_carries_the_pair_layout_copies() {
        let builder = RegistryBuilder::new().ab_pair(
            ab_pair(
                "matrix/l3",
                || 0u64,
                |n: &u64| {
                    std::hint::black_box(n);
                },
                |n: &u64| {
                    std::hint::black_box(n);
                },
            )
            .layout_copies(4),
        );
        let (_, pairs) = plan(Some(builder));
        assert_eq!(pairs[0].layout_copies, Some(4));
    }

    #[test]
    fn duplicate_ids_are_detected_across_plan_sources() {
        // Duplicate canonical ids would silently overwrite each other's
        // results files and resume from the wrong stored row, so the
        // plan names the first collision instead of running.
        let builder = RegistryBuilder::new()
            .bench(bench_fn("dup", || {}))
            .bench(bench_fn("dup", || {}));
        let (benches, _) = own_plan(builder);
        assert_eq!(benches.len(), 2);
        assert_eq!(duplicate_id(&benches), Some("dup"));
        // A pair arm colliding with a handwritten id is caught too.
        let builder = RegistryBuilder::new()
            .bench(bench_fn("coll/candidate", || {}))
            .ab_pair(ab_pair(
                "coll",
                || 0u64,
                |n: &u64| {
                    std::hint::black_box(n);
                },
                |n: &u64| {
                    std::hint::black_box(n);
                },
            ));
        let (benches, _) = plan(Some(builder));
        assert_eq!(duplicate_id(&benches), Some("coll/candidate"));
        // Distinct ids pass.
        let builder = RegistryBuilder::new()
            .bench(bench_fn("a", || {}))
            .bench(bench_fn("b", || {}));
        let (benches, _) = plan(Some(builder));
        assert_eq!(duplicate_id(&benches), None);
    }

    #[test]
    fn plan_carries_the_per_bench_and_pair_rigor_knobs() {
        let builder = RegistryBuilder::new()
            .bench(bench_fn("floored", || {}).min_samples(16))
            .ab_pair(
                ab_pair(
                    "matrix/l3",
                    || 0u64,
                    |n: &u64| {
                        std::hint::black_box(n);
                    },
                    |n: &u64| {
                        std::hint::black_box(n);
                    },
                )
                .min_pairs(9)
                .confirm_draws(2),
            );
        let (benches, pairs) = own_plan(builder);
        assert_eq!(benches[0].min_samples, Some(16));
        assert_eq!(
            (pairs[0].min_pairs, pairs[0].confirm_draws),
            (Some(9), Some(2))
        );
    }

    #[test]
    fn bench_measure_config_only_raises_the_cli_floor() {
        // The effective floor is the maximum of the CLI's hashed floor
        // and the per-bench opt-in; a lower opt-in never lowers it.
        let cfg = MeasureConfig {
            slice_ns: 1_000,
            precision: 0.02,
            confidence: 0.95,
            max_time_ns: u64::MAX,
            noise_threshold: 0.01,
            min_samples: 4,
            timer: Timer::Wall,
            timer_resolution_ns: 0,
        };
        assert_eq!(bench_measure_config(&cfg, None).min_samples, 4);
        assert_eq!(bench_measure_config(&cfg, Some(2)).min_samples, 4);
        assert_eq!(bench_measure_config(&cfg, Some(9)).min_samples, 9);
    }

    #[test]
    fn confirm_draws_resolution_follows_the_ownership_order() {
        // Explicit knobs (pair spec, then CLI flag) always win the count
        // and ask for the fresh-process redraw; only an unset pair
        // resolves to the default, whose path follows the cost class:
        // in-process on a cheap-and-micro pair, fresh processes
        // otherwise.
        assert_eq!(
            confirm_draws_resolution(Some(0), Some(2), true),
            (0, ConfirmPath::FreshProcess)
        );
        assert_eq!(
            confirm_draws_resolution(Some(3), None, true),
            (3, ConfirmPath::FreshProcess)
        );
        assert_eq!(
            confirm_draws_resolution(None, Some(2), true),
            (2, ConfirmPath::FreshProcess)
        );
        assert_eq!(
            confirm_draws_resolution(None, Some(0), true),
            (0, ConfirmPath::FreshProcess)
        );
        assert_eq!(
            confirm_draws_resolution(None, None, true),
            (1, ConfirmPath::InProcess)
        );
        assert_eq!(
            confirm_draws_resolution(None, None, false),
            (1, ConfirmPath::FreshProcess)
        );
    }

    #[test]
    fn programmatic_tags_reach_the_plan_meta() {
        // Attribute tags and programmatic tags both travel on the meta,
        // so report and JSON surfaces can read either uniformly.
        let spec = bench_fn("tagged", || {}).tags(["slow"]);
        let builder = RegistryBuilder::new().bench(spec);
        let (benches, _) = own_plan(builder);
        assert_eq!(benches[0].meta.tags, vec!["slow".to_owned()]);
    }

    #[test]
    fn pair_group_and_tags_reach_the_pair_and_its_arms() {
        let spec = ab_pair(
            "pair",
            || 0u64,
            |n: &u64| {
                std::hint::black_box(n);
            },
            |n: &u64| {
                std::hint::black_box(n);
            },
        )
        .group(["codec"])
        .tags(["core"]);
        let builder = RegistryBuilder::new().ab_pair(spec);
        let (benches, pairs) = plan(Some(builder));
        // In-crate attribute tests register into the same global registry,
        // so the plan holds benches this pair never declared: only the
        // pair's own arm benches carry the spec's group and tags.
        let arms = benches
            .iter()
            .filter(|bench| bench.meta.id.starts_with("pair/"))
            .collect::<Vec<_>>();
        assert_eq!(arms.len(), 2);
        for bench in &arms {
            assert_eq!(bench.meta.group, vec!["codec".to_owned()]);
            assert_eq!(bench.meta.tags, vec!["core".to_owned()]);
        }
        assert_eq!(pairs[0].meta.group, vec!["codec".to_owned()]);
        assert_eq!(pairs[0].meta.tags, vec!["core".to_owned()]);
    }

    #[test]
    fn plan_defers_throughput_until_selection() {
        // The plan's meta carries identity only: the deferred slot
        // resolves on the measured or reported bench, so a worker
        // process building the plan never evaluates another entry's
        // throughput thunk (which may force its `args` value).
        let builder =
            RegistryBuilder::new().bench(bench_fn("a", || {}).throughput(Throughput::Bytes(1)));
        let (benches, _) = own_plan(builder);
        assert_eq!(benches[0].meta.throughput, None);
        assert_eq!(
            benches[0].throughput.clone().map(DeferredThroughput::eval),
            Some(Throughput::Bytes(1))
        );
    }

    #[test]
    fn rerun_matches_patterns() {
        let mut cli = cli::Cli::default();
        assert!(!rerun_matches(&cli, &meta("sort/quick", &[])));
        cli.rerun = Some("sort/quick/n=1000$".to_owned());
        assert!(rerun_matches(&cli, &meta("sort/quick/n=1000", &[])));
        assert!(!rerun_matches(&cli, &meta("sort/quick/n=100000", &[])));
        // A tag pattern re-measures by tag; untagged benches never match.
        cli.rerun = Some("tag:^slow$".to_owned());
        assert!(rerun_matches(&cli, &meta("sort/quick/n=1000", &["slow"])));
        assert!(!rerun_matches(&cli, &meta("sort/quick/n=1000", &["fast"])));
        assert!(!rerun_matches(&cli, &meta("sort/quick/n=1000", &[])));
    }

    #[test]
    fn selection_matches_patterns_with_anchors() {
        let mut cli = cli::Cli::default();
        assert!(selected_by(&cli, &meta("sort/quick/n=1000", &[])));
        cli.filter = Some("quick".to_owned());
        assert!(selected_by(&cli, &meta("sort/quick/n=1000", &[])));
        assert!(!selected_by(&cli, &meta("sort/insertion", &[])));
        // An end anchor stops the substring over-match.
        cli.filter = Some("sort/quick/n=1000$".to_owned());
        assert!(selected_by(&cli, &meta("sort/quick/n=1000", &[])));
        assert!(!selected_by(&cli, &meta("sort/quick/n=100000", &[])));
        // `--skip` repeats, and any of them excludes.
        cli.filter = None;
        cli.skip = vec!["insertion".to_owned(), "^setup".to_owned()];
        assert!(!selected_by(&cli, &meta("sort/insertion/n=10", &[])));
        assert!(!selected_by(&cli, &meta("setup_bench", &[])));
        assert!(selected_by(&cli, &meta("sort/quick/n=1000", &[])));
        // A `tag:` pattern matches any tag, never the id; untagged
        // benches never match one.
        cli.skip = vec!["tag:slow".to_owned()];
        assert!(!selected_by(&cli, &meta("sort/quick/n=1000", &["slow"])));
        assert!(selected_by(&cli, &meta("tag:slow", &[])));
        cli.skip = Vec::new();
        cli.filter = Some("tag:slow".to_owned());
        assert!(selected_by(
            &cli,
            &meta("sort/insertion", &["fast", "slow"])
        ));
        assert!(!selected_by(&cli, &meta("sort/insertion", &["fast"])));
        assert!(!selected_by(&cli, &meta("sort/insertion", &[])));
        // A tagged bench is still reachable by id patterns too.
        cli.filter = Some("insertion".to_owned());
        assert!(selected_by(&cli, &meta("sort/insertion", &["slow"])));
    }

    /// Minimal `BenchMeta` for the selection tests.
    fn meta(id: &str, tags: &[&str]) -> BenchMeta {
        BenchMeta {
            id: id.to_owned(),
            group: Vec::new(),
            tags: tags.iter().map(|&tag| tag.to_owned()).collect(),
            index: 0,
            throughput: None,
        }
    }

    #[test]
    fn suite_clock_cap_and_eta() {
        // No budget: the clock serves the ETA only.
        let mut free = SuiteClock::new(None);
        assert!(!free.cap_fired());
        assert_eq!(free.eta_suffix(3), "", "no item completed yet");
        free.record_item(Duration::from_millis(100));
        free.record_item(Duration::from_millis(300));
        // Mean 200ms over 2 remaining items (counting the current one).
        assert_eq!(free.eta_suffix(2), " (est. ~400ms left)");
        assert_eq!(free.eta_suffix(0), " (est. ~0ms left)");
        // The mean scales into seconds and minutes units.
        free.record_item(Duration::from_secs(3));
        assert_eq!(free.eta_suffix(1), " (est. ~1.1s left)");
        // A spent budget fires; the warning prints once.
        let mut spent = SuiteClock::new(Some(Duration::from_nanos(1)));
        spent.started = Instant::now()
            .checked_sub(Duration::from_secs(1))
            .expect("now is past the epoch start by a wide margin");
        assert!(spent.cap_fired());
        assert!(spent.cap_fired(), "still fired");
        assert!(spent.warned, "the exhausted warning printed once");
        let mut unspent = SuiteClock::new(Some(Duration::from_secs(3600)));
        assert!(!unspent.cap_fired());
        assert!(!unspent.warned);
    }

    #[test]
    fn approx_wall_uses_adaptive_units() {
        assert_eq!(approx_wall(0.25), "250ms");
        assert_eq!(approx_wall(0.0), "0ms");
        assert_eq!(approx_wall(4.16), "4.2s");
        assert_eq!(approx_wall(59.99), "60.0s");
        assert_eq!(approx_wall(130.0), "2m10s");
        assert_eq!(approx_wall(3660.0), "1h01m");
    }
}
