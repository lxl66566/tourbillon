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
//! [`bench_fn`] / [`bench_with_setup`] and start via [`main_with`]. To
//! A/B two different implementations of one workload — interleaved in
//! the same process, on one shared input — register an [`ab_pair`].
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
//! timing loop, use [`bench_with_setup`]; pick the shared-input form by
//! input mutability — read-only bodies take a reference and nothing is
//! cloned inside the timing loop, while [`bench_with_setup_mut`] and
//! [`ab_pair_mut`] clone the input per execution for bodies that modify
//! it in place (the clone is then part of the honest measurement).
//!
//! Body I/O is free but never touches the harness's channels: bodies
//! may print and read stdin like any code — during measurement stdout
//! is redirected to stderr (the worker processes of a `--compare` run
//! do the same at startup), and a worker body reading stdin sees EOF —
//! so `println!`/`dbg!` reach the user instead of corrupting the
//! comparison, and stdout stays reserved for the report tables and the
//! `--json -` document. Writing to the timing loop's own stdout is
//! still measured like any other work, which is reason enough to keep
//! bodies quiet.

use std::{
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use layout::copy_dispatch;

#[doc(hidden)]
pub mod __private;
pub mod cli;
pub mod engine;
pub mod error;
pub mod history;
pub mod json;
pub mod layout;
pub mod registry;
pub mod report;
pub mod types;

pub use tourbillon_macros::{bench, bench_group, main};

mod environment;
mod stdio;

/// Hidden argv marker dispatching a subprocess of this binary into worker
/// mode (DESIGN section 5.1): the parent passes the plan index of the bench
/// to serve as the next argument. The parent/child protocol is owned by the
/// engine; this crate only dispatches.
pub use crate::engine::WORKER_ARG;
pub use crate::{
    error::Error,
    types::{
        AbOutcome, BenchFn, BenchMeta, BenchOutcome, CompareMode, ComparisonOutcome, Confirmation,
        Estimate, InconclusiveReason, MeasureConfig, Note, SampleSet, Throughput, Verdict,
    },
};

/// Per-iteration body runner produced by an entry's start thunk.
pub(crate) type Body = Box<dyn FnMut() + 'static>;
/// Start thunk: runs entry-level setup once and returns the body runner.
type StartBody = Box<dyn FnOnce() -> Body>;
/// Start thunk of an A/B pair: builds both arms' bodies for a sweep of
/// `copies` layout addresses (DESIGN section 5.3) — one body per arm
/// when the pair runs unduplicated. The argument is the pair's
/// resolved copy count, so registration stays independent of the CLI
/// default.
type StartPair = Box<dyn FnOnce(usize) -> (Vec<Body>, Vec<Body>)>;

/// One programmatically registered benchmark, produced by [`bench_fn`] or
/// [`bench_with_setup`] and consumed by [`main_with`].
pub struct BenchSpec {
    /// Canonical bench id (`group/.../name`).
    pub id: String,
    /// Group path; v1 sets this directly on the spec.
    pub group: Vec<String>,
    /// Tags reserved for filtering (no v1 CLI effect).
    pub tags: Vec<String>,
    /// Optional per-iteration work volume for throughput reporting.
    pub throughput: Option<Throughput>,
    runner: Box<dyn FnOnce() -> Body>,
    /// Clone probe of a cloning shared-input entry (DESIGN section 4.4):
    /// the start thunk joins the built input, and one call of the
    /// returned body performs exactly one clone (and drop) of it. `None`
    /// for every other entry, by-ref shared input included.
    clone_probe: Option<StartBody>,
}

impl BenchSpec {
    fn from_runner(id: &str, runner: Box<dyn FnOnce() -> Body>) -> Self {
        Self {
            id: id.to_owned(),
            group: Vec::new(),
            tags: Vec::new(),
            throughput: None,
            runner,
            clone_probe: None,
        }
    }

    /// Attach per-iteration throughput volume to this benchmark.
    #[must_use]
    pub fn throughput(mut self, throughput: Throughput) -> Self {
        self.throughput = Some(throughput);
        self
    }
}

/// Register a benchmark programmatically: `f` performs one execution of the
/// bench body per call. Feed the returned spec to [`main_with`].
pub fn bench_fn(id: &str, f: impl FnMut() + 'static) -> BenchSpec {
    BenchSpec::from_runner(id, Box::new(move || Box::new(f)))
}

/// Register a benchmark with expensive setup and a read-only body:
/// `setup` runs once at entry start, outside the timing loop; the
/// returned body calls `routine` once per iteration with a reference to
/// the built input, which passes through `black_box` at the boundary.
/// Nothing is cloned inside the timing loop, so the input type only
/// needs `'static`, and the `FnMut(&I)` signature makes the read-only
/// body a compile-time guarantee instead of a documented convention:
/// the reference cannot be written through. Feed the returned spec to
/// [`main_with`].
///
/// Pick the shared-input form by input mutability: bodies that modify
/// the input in place need a fresh clone per execution and belong in
/// [`bench_with_setup_mut`] (the clone is then part of the honest
/// measurement, and the entry carries a clone probe so the run reports
/// the clone's share of the per-iteration estimate, DESIGN section 4.4);
/// read-only bodies belong here, so the clone cost, memory traffic, and
/// allocator walk never enter the measurement.
pub fn bench_with_setup<I>(
    id: &str,
    setup: impl FnOnce() -> I + 'static,
    mut routine: impl FnMut(&I) + 'static,
) -> BenchSpec
where
    I: 'static,
{
    BenchSpec::from_runner(
        id,
        Box::new(move || {
            let input = std::hint::black_box(setup());
            Box::new(move || routine(std::hint::black_box(&input))) as Body
        }),
    )
}

/// Register a benchmark with expensive setup and a body that modifies
/// the input in place (sorts, in-place compression): like
/// [`bench_with_setup`], `setup` runs once at entry start, outside the
/// timing loop, but the returned body calls `routine` once per
/// iteration with a `black_box`ed clone of the built input, so the
/// input type must be `Clone + 'static`. The clone runs inside the
/// timing loop and is part of the honest measurement: such bodies need
/// a fresh input every execution, and measuring one means measuring
/// its clone too. Read-only bodies belong in [`bench_with_setup`],
/// where the clone never enters the measurement.
pub fn bench_with_setup_mut<I>(
    id: &str,
    setup: impl FnOnce() -> I + 'static,
    mut routine: impl FnMut(I) + 'static,
) -> BenchSpec
where
    I: Clone + 'static,
{
    let input = SharedInput::new(setup);
    let probe_input = Arc::clone(&input);
    BenchSpec {
        id: id.to_owned(),
        group: Vec::new(),
        tags: Vec::new(),
        throughput: None,
        runner: Box::new(move || {
            input.get();
            Box::new(move || routine(std::hint::black_box(input.get()))) as Body
        }),
        clone_probe: Some(clone_probe_start(probe_input)),
    }
}

/// Accumulates [`BenchSpec`]s for [`main_with`].
#[derive(Default)]
pub struct RegistryBuilder {
    specs: Vec<BenchSpec>,
    pairs: Vec<AbPairSpec>,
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

    /// Register one A/B pair (DESIGN section 5.5). The pair expands into
    /// the two solo arm benches (`<id>/candidate`, `<id>/baseline`) plus
    /// the interleaved pair measurement reported under `id`.
    #[must_use]
    pub fn ab_pair(mut self, spec: AbPairSpec) -> Self {
        self.pairs.push(spec);
        self
    }
}

/// Lazily built input shared by all entries of one A/B pair (DESIGN
/// section 5.5): the first entry to start runs `setup` once; by-value
/// entries then clone the built value per execution, by-ref entries
/// borrow it, so both arms provably consume identical input bytes even
/// when `setup` is expensive.
struct SharedInput<I> {
    setup: Mutex<Option<Box<dyn FnOnce() -> I + 'static>>>,
    value: OnceLock<I>,
}

impl<I> SharedInput<I> {
    fn new(setup: impl FnOnce() -> I + 'static) -> Arc<Self> {
        Arc::new(Self {
            setup: Mutex::new(Some(Box::new(setup))),
            value: OnceLock::new(),
        })
    }

    /// A reference to the shared input, running `setup` on the first
    /// call. The setup runs under its mutex, so a racing second caller
    /// either finds the value built or waits for the builder; the
    /// harness itself is single-threaded.
    fn get_ref(&self) -> &I {
        if let Some(value) = self.value.get() {
            return value;
        }
        let mut setup = self.setup.lock().expect("input setup mutex");
        if let Some(value) = self.value.get() {
            return value;
        }
        let build = setup
            .take()
            .expect("setup present while the value is unset");
        let value = std::hint::black_box(build());
        let _ = self.value.set(value);
        self.value.get().expect("the value was just set")
    }
}

impl<I: Clone> SharedInput<I> {
    /// A clone of the shared input, building it on the first call.
    fn get(&self) -> I {
        self.get_ref().clone()
    }
}

/// One programmatically registered A/B pair, produced by [`ab_pair`] and
/// consumed by [`RegistryBuilder::ab_pair`]. Carries the start thunks of
/// both arms and of the interleaved pair measurement; identity fields are
/// public so callers can set `group` like on [`BenchSpec`].
pub struct AbPairSpec {
    /// Canonical pair id; the arms report as `<id>/candidate` and
    /// `<id>/baseline`.
    pub id: String,
    /// Group path of the pair and both arms.
    pub group: Vec<String>,
    /// Optional per-iteration work volume for throughput reporting (applies to
    /// the pair and both arms).
    pub throughput: Option<Throughput>,
    candidate: StartBody,
    baseline: StartBody,
    /// Clone probes of the two arms (DESIGN section 4.4). Both arms
    /// clone the same shared input, so the probes measure the same
    /// clone; each arm reports its own share against its own estimate.
    /// By-ref arms clone nothing, so they carry no probe.
    candidate_probe: Option<StartBody>,
    baseline_probe: Option<StartBody>,
    pair: StartPair,
    /// Explicit layout-copy count of this pair (DESIGN section 5.3):
    /// `None` follows the CLI default (`--layout-copies`), `Some(0)`
    /// disables duplication, `Some(k)` duplicates at `k` addresses.
    layout_copies: Option<usize>,
}

impl AbPairSpec {
    /// Attach per-iteration throughput volume to this A/B pair and both arms.
    #[must_use]
    pub fn throughput(mut self, throughput: Throughput) -> Self {
        self.throughput = Some(throughput);
        self
    }

    /// Set the number of layout copies this pair measures each arm at
    /// (DESIGN section 5.3): both arms are compiled into `copies`
    /// physically distinct code copies, and one pair draw measures pair
    /// `i` at copy `i % copies` of both arms, so the verdict samples the
    /// placement component fixed at link time. `0` disables duplication
    /// for this pair; an unset pair follows the CLI default
    /// (`--layout-copies`).
    ///
    /// # Panics
    ///
    /// When `copies` exceeds [`layout::MAX_LAYOUT_COPIES`]: the copies
    /// are compile-time instantiations, so the count is capped.
    #[must_use]
    pub fn layout_copies(mut self, copies: usize) -> Self {
        assert!(
            copies <= layout::MAX_LAYOUT_COPIES,
            "layout_copies must be at most {}, got {copies}",
            layout::MAX_LAYOUT_COPIES
        );
        self.layout_copies = Some(copies);
        self
    }
}

/// Plain by-ref arm body: dyn dispatch at one address — the shape an
/// arm has when no layout copy is requested.
fn plain_ref_body<I>(input: Arc<SharedInput<I>>, f: Arc<dyn Fn(&I) + 'static>) -> Body
where
    I: 'static,
{
    Box::new(move || f(std::hint::black_box(input.get_ref())))
}

/// Plain by-value arm body of a cloning pair (`ab_pair_mut`): like
/// [`plain_ref_body`], but each execution receives a `black_box`ed clone
/// of the shared input.
fn plain_mut_body<I>(input: Arc<SharedInput<I>>, f: Arc<dyn Fn(I) + 'static>) -> Body
where
    I: Clone + 'static,
{
    Box::new(move || f(std::hint::black_box(input.get())))
}

/// Start thunk of one arm: builds the plain body when no layout copy is
/// requested (solo runs, pairs running unduplicated), else the requested
/// copy — the confirmation-redraw spawn sites set the copy key so a
/// worker process serves one fixed copy of a duplicated arm (DESIGN
/// section 5.3).
fn arm_start<I, F>(input: Arc<SharedInput<I>>, f: Arc<F>) -> StartBody
where
    I: 'static,
    F: Fn(&I) + 'static,
{
    Box::new(move || match layout::arm_copy_from_env() {
        None => {
            input.get_ref();
            plain_ref_body(input, f)
        },
        Some(k) => {
            copy_dispatch!(k, |K| {
                layout::ref_copy_body::<K, I, F>(Arc::clone(&input), Arc::clone(&f))
            })
        },
    })
}

/// Start thunk of one arm of a cloning pair ([`ab_pair_mut`]): like
/// [`arm_start`], but the body receives a fresh clone of the shared
/// input per execution.
fn arm_start_mut<I, F>(input: Arc<SharedInput<I>>, f: Arc<F>) -> StartBody
where
    I: Clone + 'static,
    F: Fn(I) + 'static,
{
    Box::new(move || match layout::arm_copy_from_env() {
        None => {
            input.get();
            plain_mut_body(input, f)
        },
        Some(k) => {
            copy_dispatch!(k, |K| {
                layout::mut_copy_body::<K, I, F>(Arc::clone(&input), Arc::clone(&f))
            })
        },
    })
}

/// Start thunk of the interleaved pair measurement: builds both arms'
/// bodies for a sweep of `copies` layout addresses (DESIGN section 5.3),
/// one plain body per arm when the pair runs unduplicated. Both arms
/// share one input build.
fn pair_start<I, FC, FB>(input: Arc<SharedInput<I>>, cand: Arc<FC>, base: Arc<FB>) -> StartPair
where
    I: 'static,
    FC: Fn(&I) + 'static,
    FB: Fn(&I) + 'static,
{
    Box::new(move |copies| {
        input.get_ref();
        if copies < 2 {
            (
                vec![plain_ref_body(
                    Arc::clone(&input),
                    cand as Arc<dyn Fn(&I) + 'static>,
                )],
                vec![plain_ref_body(
                    Arc::clone(&input),
                    base as Arc<dyn Fn(&I) + 'static>,
                )],
            )
        } else {
            (
                layout::ref_copy_bodies(&input, &cand, copies),
                layout::ref_copy_bodies(&input, &base, copies),
            )
        }
    })
}

/// Start thunk of the interleaved measurement of a cloning pair
/// ([`ab_pair_mut`]): like [`pair_start`], but the bodies receive a
/// fresh clone of the shared input per execution.
fn pair_start_mut<I, FC, FB>(input: Arc<SharedInput<I>>, cand: Arc<FC>, base: Arc<FB>) -> StartPair
where
    I: Clone + 'static,
    FC: Fn(I) + 'static,
    FB: Fn(I) + 'static,
{
    Box::new(move |copies| {
        input.get();
        if copies < 2 {
            (
                vec![plain_mut_body(
                    Arc::clone(&input),
                    cand as Arc<dyn Fn(I) + 'static>,
                )],
                vec![plain_mut_body(
                    Arc::clone(&input),
                    base as Arc<dyn Fn(I) + 'static>,
                )],
            )
        } else {
            (
                layout::mut_copy_bodies(&input, &cand, copies),
                layout::mut_copy_bodies(&input, &base, copies),
            )
        }
    })
}

/// Clone-probe start thunk for one shared input (DESIGN section 4.4):
/// joins the built input at entry start, then performs exactly one
/// clone (and drop) of it per call, mirroring the per-execution clone
/// the timed body performs.
fn clone_probe_start<I>(input: Arc<SharedInput<I>>) -> StartBody
where
    I: Clone + 'static,
{
    Box::new(move || {
        input.get();
        Box::new(move || drop(std::hint::black_box(input.get()))) as Body
    })
}

/// Register an A/B pair of two implementations of the same workload
/// (DESIGN section 5.5). `setup` builds the shared input once, lazily,
/// outside every timing loop; `candidate` and `baseline` each receive a
/// `black_box`ed reference to the same built value per execution, so
/// both arms provably consume identical input bytes, nothing is cloned
/// inside the timing loop, and the `Fn(&I)` signature makes the
/// read-only arm contract a compile-time guarantee: the reference
/// cannot be written through.
///
/// The first routine is the candidate, the second the baseline: a
/// `regressed` verdict means the candidate is slower, and swapping the
/// two routines flips the sign and the verdict. The run measures both
/// arms as ordinary solo benches (cached like any bench, ids
/// `<id>/candidate` and `<id>/baseline`) and reports the interleaved
/// ratio under `id`; the verdict is a fresh interleaved measurement in
/// every run, never a difference of cached arm results.
///
/// The routines must be `Fn` (no captured mutable state): the same
/// instance serves the solo arm entries and the interleaved pair. For
/// stateful bodies, register two ordinary benches instead.
///
/// Pick the pair form by input mutability: bodies that modify the input
/// in place need a fresh clone per execution and belong in
/// [`ab_pair_mut`] (the clone is then part of the honest measurement,
/// symmetric on both arms); read-only bodies (decode, encode, hash,
/// parse) belong here, so the clone cost never dilutes the measured
/// ratio and never competes with the workload for memory bandwidth.
pub fn ab_pair<I>(
    id: &str,
    setup: impl FnOnce() -> I + 'static,
    candidate: impl Fn(&I) + 'static,
    baseline: impl Fn(&I) + 'static,
) -> AbPairSpec
where
    I: 'static,
{
    let input = SharedInput::new(setup);
    let cand = Arc::new(candidate);
    let base = Arc::new(baseline);
    AbPairSpec {
        id: id.to_owned(),
        group: Vec::new(),
        throughput: None,
        candidate: arm_start(Arc::clone(&input), Arc::clone(&cand)),
        baseline: arm_start(Arc::clone(&input), Arc::clone(&base)),
        candidate_probe: None,
        baseline_probe: None,
        pair: pair_start(input, cand, base),
        layout_copies: None,
    }
}

/// Register an A/B pair of two implementations of a workload that
/// modifies its input in place (sorts, in-place compression): like
/// [`ab_pair`], `setup` builds the shared input once, lazily, outside
/// every timing loop, but `candidate` and `baseline` each receive a
/// `black_box`ed clone per execution, exactly like
/// [`bench_with_setup_mut`], so the input type must be
/// `Clone + 'static` and both arms consume identical input bytes. The
/// clone runs inside the timing loop and is part of the honest
/// measurement: symmetric on both arms, so the pair ratio still
/// compares the two implementations on equal terms. Read-only bodies
/// belong in [`ab_pair`], where the clone never enters the measurement.
pub fn ab_pair_mut<I>(
    id: &str,
    setup: impl FnOnce() -> I + 'static,
    candidate: impl Fn(I) + 'static,
    baseline: impl Fn(I) + 'static,
) -> AbPairSpec
where
    I: Clone + 'static,
{
    let input = SharedInput::new(setup);
    let cand = Arc::new(candidate);
    let base = Arc::new(baseline);
    AbPairSpec {
        id: id.to_owned(),
        group: Vec::new(),
        throughput: None,
        candidate: arm_start_mut(Arc::clone(&input), Arc::clone(&cand)),
        baseline: arm_start_mut(Arc::clone(&input), Arc::clone(&base)),
        candidate_probe: Some(clone_probe_start(Arc::clone(&input))),
        baseline_probe: Some(clone_probe_start(Arc::clone(&input))),
        pair: pair_start_mut(input, cand, base),
        layout_copies: None,
    }
}

/// Bench binary entry point: parse the CLI, walk the static registry,
/// measure, persist, and report.
pub fn main() {
    std::process::exit(run(None));
}

/// [`main`] with programmatically registered benchmarks appended after the
/// statically registered ones. The builder must produce the same benches
/// and pairs on every run: worker subprocesses re-execute the same entry
/// point and rely on identical plan indexes.
pub fn main_with(builder: RegistryBuilder) {
    std::process::exit(run(Some(builder)));
}

/// One planned benchmark: identity plus the start thunks producing the
/// per-iteration body runner and, for cloning shared-input entries, the
/// clone probe (DESIGN section 4.4).
struct PlannedBench {
    meta: BenchMeta,
    /// Throughput, resolved only after selection (see
    /// [`DeferredThroughput`]): plan construction and worker processes
    /// must not pay every entry's setup.
    throughput: Option<DeferredThroughput>,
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

/// One planned A/B pair (DESIGN section 5.5): the pair's own identity, the
/// two arm identities (ordinary planned benches, measured and cached like
/// any other), and the start thunk building both arms' bodies for the
/// interleaved measurement. The pair itself is not worker-addressable: it
/// lives in the parent process only.
struct PlannedAbPair {
    meta: BenchMeta,
    candidate: BenchMeta,
    baseline: BenchMeta,
    start: StartPair,
    /// Explicit layout-copy count of the pair (DESIGN section 5.3);
    /// `None` follows the CLI default.
    layout_copies: Option<usize>,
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

    let (benches, pairs) = plan(builder);
    if let Some(id) = duplicate_id(&benches) {
        eprintln!(
            "error: duplicate canonical bench id `{id}` registered by two entries; their results \
             files and baseline lookups would overwrite each other — rename one entry"
        );
        return 2;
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
    if cli.log {
        print_run_log();
        return 0;
    }
    if cli.list {
        let metas: Vec<BenchMeta> = benches
            .iter()
            .filter(|bench| selected_by(&cli, &bench.meta.id))
            .map(|bench| bench.meta.clone())
            .chain(
                pairs
                    .iter()
                    .filter(|pair| selected_by(&cli, &pair.meta.id))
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

/// Worker mode: serve a single benchmark over the compare RPC (DESIGN
/// section 5.1). `index` addresses the full, unfiltered plan, so parent and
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
    // Body I/O isolation, before any body code can run (DESIGN section
    // 5.1): the real stdin/stdout — the parent's RPC pipes — are
    // duplicated for the protocol, stdin points at the null device and
    // stdout at stderr. A bench body that prints reaches the user on
    // stderr instead of corrupting the channel, and one that reads stdin
    // sees EOF instead of consuming `probe`/`run` commands or
    // deadlocking on the global stdin lock. The frame token passed by
    // the parent (engine `Frame`) keeps stray output on the channel
    // itself — code that ran before this entry point — from being parsed
    // as protocol either.
    let frame = engine::Frame::from_env();
    let isolated = stdio::isolate_worker_stdio();
    let mut body = (bench.start)();
    let result = match isolated {
        Ok((reader, writer)) => serve(reader, writer, &bench.meta.id, frame.as_ref(), &mut *body),
        Err(err) => {
            eprintln!(
                "worker warning: cannot isolate stdio ({err}); the bench body's own I/O may \
                 disturb the RPC channel"
            );
            serve(
                std::io::stdin().lock(),
                std::io::stdout().lock(),
                &bench.meta.id,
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

/// `run_worker`'s serve call, generic over the protocol streams: the
/// isolated ones, or the global stdio of the degraded path.
fn serve<R: std::io::BufRead, W: std::io::Write>(
    reader: R,
    writer: W,
    bench_id: &str,
    frame: Option<&engine::Frame>,
    body: BenchFn<'_>,
) -> Result<(), Error> {
    engine::worker_serve(reader, writer, bench_id, frame, body)
}

/// The full run plan (DESIGN section 3): all benchmarks in dispatch order —
/// statically registered entries first, then programmatic ones, then the
/// arm benches of the registered A/B pairs (candidate before baseline) —
/// plus the A/B pairs themselves. The order is deterministic for a given
/// binary and builder, so parent and worker processes agree on plan
/// indexes. Pair ids are not part of the bench plan: the recorded plan is
/// the worker-addressable surface, which pairs never are (DESIGN sections
/// 5.5 and 6.3).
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
            start: Box::new(move || entry.runner()),
            clone_probe: None,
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
                let arm = |suffix: &str| BenchMeta {
                    id: format!("{}/{}", spec.id, suffix),
                    group: spec.group.clone(),
                    tags: Vec::new(),
                    index: __private::next_index(),
                    throughput: None,
                };
                let candidate = arm("candidate");
                let baseline = arm("baseline");
                let arm_throughput = spec.throughput.map(DeferredThroughput::Value);
                benches.push(PlannedBench {
                    meta: candidate.clone(),
                    throughput: arm_throughput.clone(),
                    start: spec.candidate,
                    clone_probe: spec.candidate_probe,
                });
                benches.push(PlannedBench {
                    meta: baseline.clone(),
                    throughput: arm_throughput,
                    start: spec.baseline,
                    clone_probe: spec.baseline_probe,
                });
                let AbPairSpec {
                    id,
                    group,
                    throughput,
                    candidate: _,
                    baseline: _,
                    candidate_probe: _,
                    baseline_probe: _,
                    pair,
                    layout_copies,
                } = spec;
                PlannedAbPair {
                    meta: BenchMeta {
                        id,
                        group,
                        tags: Vec::new(),
                        index: 0,
                        throughput,
                    },
                    candidate,
                    baseline,
                    start: pair,
                    layout_copies,
                }
            })
            .collect();
        for pair in &mut pairs {
            pair.meta.index = __private::next_index();
        }
    }
    (benches, pairs)
}

/// Order results and pair records by group path then id — the same
/// order the tables render — so the JSON document and the printed run
/// agree row for row.
fn order_for_report(
    results: &mut Vec<(BenchMeta, BenchOutcome)>,
    comparisons: &mut Vec<Option<ComparisonOutcome>>,
    ab_rows: &mut [(BenchMeta, AbOutcome)],
) {
    let mut zipped: Vec<_> = std::mem::take(results)
        .into_iter()
        .zip(std::mem::take(comparisons))
        .collect();
    zipped.sort_by(|a, b| {
        a.0.0
            .group
            .cmp(&b.0.0.group)
            .then_with(|| a.0.0.id.cmp(&b.0.0.id))
    });
    for ((meta, outcome), comparison) in zipped {
        results.push((meta, outcome));
        comparisons.push(comparison);
    }
    ab_rows.sort_by(|a, b| a.0.group.cmp(&b.0.group).then_with(|| a.0.id.cmp(&b.0.id)));
}

/// Run document metadata (DESIGN 7.2): the same best-effort annotations
/// as `meta.json`, plus the resolved and user-facing baseline labels of
/// a compare run. All informational; none participates in any key.
#[allow(clippy::too_many_arguments)]
fn json_run_info(
    session_start: SystemTime,
    fingerprint: Option<history::Fingerprint>,
    config_hash: history::ConfigHash,
    compare: Option<&CompareTarget>,
    cli: &cli::Cli,
    removed: Vec<String>,
    bench_ids: Vec<String>,
    config: MeasureConfig,
    environment_warnings: Vec<String>,
) -> json::RunInfo {
    json::RunInfo {
        session_start: Some(session_start),
        session_end: Some(SystemTime::now()),
        fingerprint: fingerprint.map(history::Fingerprint::to_hex),
        harness_version: env!("CARGO_PKG_VERSION").to_owned(),
        // Not observable without spawning a compiler; left null rather
        // than guessed, matching `meta.json`.
        toolchain: None,
        argv: std::env::args().collect(),
        bench_ids,
        config_hash: config_hash.to_hex(),
        compare_baseline: compare.map(|target| target.fp.to_hex()),
        compare_baseline_label: cli.compare.clone(),
        removed,
        config,
        environment_warnings,
    }
}

/// Report a fatal error and produce exit code 2 (DESIGN section 9).
fn report_fatal(err: &Error, color: cli::ColorMode) -> i32 {
    let _ = report::report_error(&mut std::io::stderr(), err, color);
    2
}

/// Measure one bench, exiting with the reported error on an invalid
/// config. The CLI validates what it parses, so the error path guards
/// programmatic use of the engine API.
fn measure_or_exit(
    meta: &BenchMeta,
    body: BenchFn<'_>,
    cfg: &MeasureConfig,
    color: cli::ColorMode,
) -> BenchOutcome {
    match engine::measure(meta, body, cfg) {
        Ok(outcome) => outcome,
        Err(err) => std::process::exit(report_fatal(&err, color)),
    }
}

/// One run: filter, resume-or-measure each selected bench, persist each
/// result as it completes, pair each one against its stored baseline
/// when `--compare` is requested, then report the TUI table and/or the
/// JSON run document.
fn run_benches(cli: &cli::Cli, benches: Vec<PlannedBench>, pairs: Vec<PlannedAbPair>) -> i32 {
    // The plan, not the filtered selection, is the run's identity: it is
    // what `meta.json` records (so run summaries describe the full plan)
    // and what baseline-only benches are resolved against, so a
    // positional filter does not fabricate `removed` rows.
    let plan_ids: Vec<String> = benches.iter().map(|bench| bench.meta.id.clone()).collect();
    let plan_id_set: std::collections::HashSet<&str> =
        plan_ids.iter().map(String::as_str).collect();
    let selected_pairs: Vec<PlannedAbPair> = pairs
        .into_iter()
        .filter(|pair| selected_by(cli, &pair.meta.id))
        .collect();
    let selected: Vec<PlannedBench> = benches
        .into_iter()
        .filter(|bench| selected_by(cli, &bench.meta.id))
        .collect();
    if selected.is_empty() && selected_pairs.is_empty() {
        eprintln!(
            "warning: no benches matched the filter{}; nothing to measure",
            cli.filter
                .as_ref()
                .map_or_else(String::new, |filter| format!(" `{filter}`"))
        );
    }

    // Run-start environment census (DESIGN section 3.1): one warning line
    // per unstable CPU frequency policy, once per run, on stderr; the
    // warnings also persist with the run (meta.json, run document).
    let env_warnings = environment::collect();
    for warning in &env_warnings {
        eprintln!("warning: {warning}");
    }

    let resolution_ns = engine::measure_resolution();
    let cfg = run_measure_config(cli, resolution_ns);
    // The cache key hashes the knobs the user requested (DESIGN section
    // 6.2): the effective slice raised on a coarse clock is measured
    // machine state — like `timer_resolution_ns` itself, re-measuring
    // the clock must not invalidate cached results. The effective
    // values persist with the run (meta.json, run document) instead.
    let chash = run_cache_hash(cli);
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
    // `latest` names a run completed before this one. A missing `latest`
    // is a normal cold start — the run measures solo with a warning —
    // while an unmatched or ambiguous fingerprint prefix is a usage
    // error the user must fix.
    let mut compare = match cli.compare.as_deref() {
        Some(spec) => {
            match compare_target(history.as_ref(), fp, exe.as_deref(), spec, cli.no_replay) {
                Ok(target) => Some(target),
                Err(err) if spec.eq_ignore_ascii_case("latest") => {
                    eprintln!(
                        "warning: no previous run to compare against ({err}); measuring solo"
                    );
                    None
                },
                Err(err) => {
                    let _ = report::report_error(&mut std::io::stderr(), &err, cli.color);
                    return 2;
                },
            }
        },
        None => None,
    };

    // Run-start persistence (DESIGN sections 6.3-6.5): the in-progress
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
            let meta = history::RunMeta {
                fingerprint: fp,
                harness_version: env!("CARGO_PKG_VERSION").to_owned(),
                // Not observable without spawning a compiler; left null
                // rather than guessed. meta.json annotations are
                // best-effort and never part of any key.
                toolchain: None,
                argv: redacted_argv(),
                session_start: unix_secs(session_start),
                session_end: None,
                session_start_ns: unix_nanos(session_start),
                session_end_ns: None,
                bench_ids: plan_ids.clone(),
                timer_resolution_ns: cfg.timer_resolution_ns,
                effective_slice_ns: cfg.slice_ns,
                environment_warnings: env_warnings.clone(),
                git: git_annotation(),
            };
            persist_run_start(history, fp, exe.as_deref(), &meta);
            (history, fp, meta)
        });
    if let (Some(target), Some(history), Some(fp)) = (compare.as_mut(), history.as_ref(), fp)
        && let Some(cached) = history.cached_executable(&fp)
    {
        target.cand_exe = cached;
    }

    // Measurement lock (DESIGN section 6.5): one run measures at a time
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

    let mut results: Vec<(BenchMeta, BenchOutcome)> = Vec::with_capacity(selected.len());
    // Per-draw layout pad lengths for spawned comparison workers
    // (Mytkowicz): one RNG per run, so every draw samples a fresh
    // length.
    let mut layout_pad = engine::LayoutPadRng::from_clock();
    let mut comparisons: Vec<Option<ComparisonOutcome>> = Vec::with_capacity(selected.len());
    // Body I/O isolation for the in-process measurement section (solo
    // benches, clone probes, and A/B pair arms run here): stdout points
    // at stderr for as long as any body can run, so a bench body's
    // `println!` lands on stderr and stdout stays reserved for the
    // report tables and the `--json -` document. Restored before the
    // reports are written below.
    let stdout_guard = measurement_stdout_guard();
    let total = selected.len() + selected_pairs.len();
    let mut done = 0usize;
    for bench in selected {
        if cli.progress {
            done += 1;
            eprintln!("[{done}/{total}] {}", bench.meta.id);
        }
        let (meta, outcome, comparison) = measure_bench(
            bench,
            cli,
            &cfg,
            chash,
            history.as_ref(),
            fp,
            compare.as_ref(),
            &mut layout_pad,
        );
        comparisons.push(comparison);
        results.push((meta, outcome));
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

    // A/B pairs (DESIGN section 5.5): every selected pair measures fresh,
    // interleaved in this process, regardless of `--compare` — the pair
    // ratio is its own question (arm vs arm), independent of the
    // build-vs-build comparison, and cached arm results never stand in
    // for it. The pair record goes to the run document only: the arms
    // persist their solo results like any bench, and the ratio itself is
    // meaningless to resume (always re-measured).
    let mut ab_rows = run_ab_pairs(cli, selected_pairs, &cfg, &mut layout_pad, total, &mut done);

    order_for_report(&mut results, &mut comparisons, &mut ab_rows);

    // Run-end bookkeeping (DESIGN sections 6.3-6.5): the session end is
    // recorded after the A/B pairs — the pairs are part of the run —
    // and the opportunistic bin gc follows. Warnings only: cache
    // problems never fail a run.
    if let Some((history, fp, mut meta)) = run {
        let ended = SystemTime::now();
        meta.session_end = Some(unix_secs(ended));
        meta.session_end_ns = Some(unix_nanos(ended));
        if let Err(err) = history.save_meta(&fp, &meta) {
            eprintln!("warning: cannot persist run metadata: {err}");
        }
        let keep = cli.gc.unwrap_or(history::DEFAULT_KEEP_BINS);
        if let Err(err) = history.gc(keep) {
            eprintln!("warning: history gc failed: {err}");
        }
    }
    // Measurement is over (and the bin gc ran): release the workspace
    // measurement lock before the reports.
    drop(measure_lock);

    // Any regressed verdict exits 1 (DESIGN section 9).
    let exit = i32::from(
        comparisons
            .iter()
            .flatten()
            .any(|comparison| comparison.verdict == Verdict::Regressed)
            || ab_rows
                .iter()
                .any(|(_, outcome)| outcome.verdict == Verdict::Regressed),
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
        let reported = if let Some(target) = &compare {
            // The header names what was compared against: the user-facing
            // spec plus a fingerprint prefix, so an archived table row can
            // be mapped back to the exact baseline run.
            let label = format!(
                "{} ({})",
                cli.compare.as_deref().unwrap_or_default(),
                &target.fp.to_hex()[..8]
            );
            report::report_compare(
                &mut out,
                &report_rows(&results, &comparisons, &removed),
                &label,
                cli.color,
            )
        } else {
            report::report_solo(&mut out, &results, cli.color)
        };
        if let Err(err) = reported {
            let _ = report::report_error(&mut std::io::stderr(), &Error::Io(err), cli.color);
            return exit;
        }
        if !ab_rows.is_empty()
            && let Err(err) = report::report_ab(&mut out, &ab_rows, cli.color)
        {
            let _ = report::report_error(&mut std::io::stderr(), &Error::Io(err), cli.color);
            return exit;
        }
    }

    if let Some(path) = &cli.json {
        let info = json_run_info(
            session_start,
            fp,
            chash,
            compare.as_ref(),
            cli,
            removed,
            plan_ids_for_json,
            cfg,
            env_warnings,
        );
        let entries: Vec<json::ReportEntry> = results
            .iter()
            .zip(&comparisons)
            .map(|((meta, outcome), comparison)| json::ReportEntry {
                id: meta.id.as_str(),
                outcome,
                comparison: comparison.as_ref(),
                throughput: meta.throughput,
            })
            .collect();
        let doc = json::run_document_with_ab(&info, &entries, &ab_rows);
        if let Err(err) = json::write_run_document(path, &doc) {
            let _ = report::report_error(&mut std::io::stderr(), &Error::Io(err), cli.color);
            return exit;
        }
    }

    exit
}

/// Run-start clock calibration (DESIGN section 4.1): the measured
/// granularity feeds the probe clamp, the Tukey IQR floor, and the
/// `too_fast` detection; the default slice follows the clock on a
/// coarse machine, an explicit `--slice` stands as parsed.
fn run_measure_config(cli: &cli::Cli, resolution_ns: u64) -> MeasureConfig {
    let mut cfg = cli.measure_config();
    cfg.timer_resolution_ns = resolution_ns;
    if cli.slice == cli::DEFAULT_SLICE {
        cfg.slice_ns = cfg.slice_ns.max(engine::slice_floor_ns(resolution_ns));
    }
    cfg
}

/// Cache key of the run (DESIGN section 6.2): the measurement-affecting
/// knobs the user requested. The effective slice a coarse clock raises
/// and the measured resolution are host facts — they persist with the
/// run instead of entering the key, so re-measuring the clock never
/// invalidates cached results.
fn run_cache_hash(cli: &cli::Cli) -> history::ConfigHash {
    history::config_hash(&cli.measure_config())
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

/// Attach the clone share of a cloning shared-input entry (DESIGN
/// section 4.4):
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

/// Validated baseline entry of one bench (DESIGN section 6.6): the
/// stored record must carry this bench's id and a resolvable timing.
/// A degenerate (`too_fast`) baseline has a zero mean, and any positive
/// candidate mean would fake a regressed verdict against it; an id
/// mismatch means a corrupt or misfiled record. Both skip the row's
/// comparison with a warning instead of failing the run.
fn baseline_or_skip(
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
        // `--no-replay` forces the loaded comparison (DESIGN section 6.6):
        // restricted CI environments may not execute cached binaries.
        exe: if no_replay { None } else { history.cached_executable(&fp) },
        bench_ids: history.run_bench_ids(&fp),
        fp,
        cand_exe: cand_exe.to_owned(),
        cand_fp,
    })
}

/// Compare one bench against its stored baseline entry (DESIGN sections 5
/// and 6.6): replay interleave when the baseline executable is cached,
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
/// handshake (DESIGN section 5.1), so a desynced index is rejected loudly.
/// A protocol mismatch — including a bench the recorded plan does not
/// list, a plan that disagrees with the cached executable, or a spawn
/// failure — downgrades to the loaded fallback with a warning (DESIGN
/// 5.1), never to an unverified pairing. `worker_env` overrides apply to
/// the candidate worker only, so the replayed baseline keeps the
/// parent's environment; they have no effect in the loaded fallback,
/// where the candidate side is the parent's own fresh run.
fn compare_bench(
    target: &CompareTarget,
    meta: &BenchMeta,
    outcome: &BenchOutcome,
    stored: &history::StoredResult,
    cfg: &MeasureConfig,
    worker_env: &[engine::WorkerEnv],
    layout_pad: &mut engine::LayoutPadRng,
    confirm_draws: usize,
) -> Result<Option<ComparisonOutcome>, Error> {
    // Loaded cross-session fallback (DESIGN section 6.6). Both sides
    // must be real measurements: sub-resolution (`too_fast`) samples
    // carry no resolvable timing against the other side, and a resumed
    // candidate would pair two stored records — the run re-measures
    // statically loaded benches, and this guard covers a fallback
    // taken after a replay attempt failed.
    let loaded = || -> Option<ComparisonOutcome> {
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
    let (settled, confirmation) = settle(
        &meta.id,
        comparison.verdict,
        comparison.pct,
        first_cost_ns,
        1,
        confirm_draws,
        cfg,
        || live().map(|(drawn, _)| engine::ConfirmDraw::from(&drawn)),
    );
    comparison.verdict = settled;
    comparison.confirmation = confirmation;
    if let (Verdict::Inconclusive, Some(Confirmation::Unconfirmed { .. })) =
        (settled, &comparison.confirmation)
    {
        comparison.inconclusive_reason = Some(InconclusiveReason::Unconfirmed);
    }
    Ok(Some(comparison))
}

/// The A/B pair section of one run (DESIGN section 5.5): every selected
/// pair measures fresh, interleaved in this process, regardless of
/// `--compare` — the pair ratio is its own question (arm vs arm),
/// independent of the build-vs-build comparison, and cached arm results
/// never stand in for it. The pair record goes to the run document only:
/// the arms persist their solo results like any bench, and the ratio
/// itself is meaningless to resume (always re-measured).
#[allow(clippy::too_many_arguments)]
fn run_ab_pairs(
    cli: &cli::Cli,
    pairs: Vec<PlannedAbPair>,
    cfg: &MeasureConfig,
    layout_pad: &mut engine::LayoutPadRng,
    total: usize,
    done: &mut usize,
) -> Vec<(BenchMeta, AbOutcome)> {
    let mut ab_rows: Vec<(BenchMeta, AbOutcome)> = Vec::with_capacity(pairs.len());
    for pair in pairs {
        if cli.progress {
            *done += 1;
            eprintln!("[{done}/{total}] pair {}", pair.meta.id);
        }
        // Resolved copy count (DESIGN section 5.3): the pair's explicit
        // setting, else the CLI default; 0 and 1 both run the pair
        // unduplicated.
        let copies = pair.layout_copies.unwrap_or(cli.layout_copies).max(1);
        let (mut cand_bodies, mut base_bodies) = (pair.start)(copies);
        let cand: Vec<BenchFn> = cand_bodies
            .iter_mut()
            .map(|body| &mut **body as BenchFn)
            .collect();
        let base: Vec<BenchFn> = base_bodies
            .iter_mut()
            .map(|body| &mut **body as BenchFn)
            .collect();
        let started = Instant::now();
        let mut outcome = engine::compare_arms_copies(cand, base, cfg);
        let first_cost_ns = elapsed_ns_since(started);
        let (settled, confirmation) = settle(
            &pair.meta.id,
            outcome.verdict,
            outcome.pct,
            first_cost_ns,
            copies,
            cli.confirm_draws,
            cfg,
            || {
                let pad_len = Some(layout_pad.next_pad_len());
                redraw_pair(&pair.candidate, &pair.baseline, copies, cfg, pad_len)
                    .map(|drawn| engine::ConfirmDraw::from(&drawn))
            },
        );
        outcome.verdict = settled;
        outcome.confirmation = confirmation;
        if let (Verdict::Inconclusive, Some(Confirmation::Unconfirmed { .. })) =
            (settled, &outcome.confirmation)
        {
            outcome.inconclusive_reason = Some(InconclusiveReason::Unconfirmed);
        }
        outcome.id.clone_from(&pair.meta.id);
        outcome.candidate.clone_from(&pair.candidate.id);
        outcome.baseline.clone_from(&pair.baseline.id);
        ab_rows.push((pair.meta, outcome));
    }
    ab_rows
}

/// One bench of the run (DESIGN sections 6.4-6.6): resume-or-measure,
/// checkpoint the result, pair it against its stored baseline, and
/// enrich the persisted record with the comparison. Returns the bench's
/// identity, outcome, and comparison (the latter `None` when the row
/// renders without one).
fn measure_bench(
    bench: PlannedBench,
    cli: &cli::Cli,
    cfg: &MeasureConfig,
    chash: history::ConfigHash,
    history: Option<&history::History>,
    fp: Option<history::Fingerprint>,
    compare: Option<&CompareTarget>,
    layout_pad: &mut engine::LayoutPadRng,
) -> (BenchMeta, BenchOutcome, Option<ComparisonOutcome>) {
    // Selection is past, so the deferred throughput can resolve
    // safely: only measured or reported benches evaluate their
    // thunks (see [`DeferredThroughput`]).
    let throughput = bench.throughput.map(DeferredThroughput::eval);
    let mut meta = bench.meta;
    meta.throughput = throughput;
    let key = history::bench_key(&meta.id);
    // Stored baseline entry of this bench (DESIGN section 6.6), read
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
    // records, so such a bench re-measures (DESIGN section 6.6).
    let loaded_compare = baseline.is_some()
        && compare
            .is_some_and(|target| target.exe.is_none() || target.base_index(&meta.id).is_none());
    let mut stored_result: Option<history::StoredResult> = None;
    // Resume (DESIGN section 6.4): a stored result under the same
    // fingerprint and measurement config renders as cached;
    // `--no-resume` and `--rerun` force re-measurement.
    let outcome = if !cli.no_resume
        && !rerun_matches(cli, &meta.id)
        && !loaded_compare
        && let Some((history, fp)) = history.zip(fp)
        && let Some(stored) = history.load_result(&fp, &key)
        && stored.config_hash == chash
        && stored.id == meta.id
    {
        stored_result = Some(stored.clone());
        stored.into_outcome()
    } else {
        let mut body = (bench.start)();
        let started = SystemTime::now();
        let mut outcome = measure_or_exit(&meta, &mut *body, cfg, cli.color);
        attach_clone_share(bench.clone_probe, &mut outcome, cfg);
        if let Some((history, fp)) = history.zip(fp) {
            let result = history::StoredResult::new(
                meta.id.clone(),
                chash,
                outcome.clone(),
                unix_secs(started),
                elapsed_ns(started),
                Some(cfg.timer_resolution_ns),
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
    // A worker failure during sampling costs exactly one row's
    // comparison — a dash where the verdict would sit — never the
    // whole run (DESIGN section 12).
    let mut comparison = None;
    let mut baseline_iters = 0;
    if let (Some(target), Some(stored)) = (compare, baseline.as_ref()) {
        baseline_iters = stored.outcome.samples.iters;
        comparison = match compare_bench(
            target,
            &meta,
            &outcome,
            stored,
            cfg,
            &cli.worker_env,
            layout_pad,
            cli.confirm_draws,
        ) {
            Ok(comparison) => comparison,
            Err(err) => {
                eprintln!(
                    "warning: comparison of `{}` failed: {err}; rendering the row without \\
                     a baseline comparison",
                    meta.id
                );
                None
            },
        };
    }
    // The comparison record persists with the per-bench result file
    // (DESIGN section 6.3), raw paired samples included, so later runs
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
    (meta, outcome, comparison)
}

/// Monotonic nanoseconds since `started`, saturating at `u64::MAX`.
fn elapsed_ns_since(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX)
}

/// Settle a change verdict against confirmation draws in fresh
/// processes. The returned record reports what the confirmation did;
/// the first-draw verdict stands unless a redraw disagreed, which
/// downgrades it to `inconclusive`. A failed redraw keeps the
/// single-draw verdict under a warning: the failure is environmental.
/// `draws` is the `--confirm-draws` count (0 disables).
fn settle(
    id: &str,
    verdict: Verdict,
    first_pct: f64,
    first_cost_ns: u64,
    copies: usize,
    draws: usize,
    cfg: &MeasureConfig,
    redraw: impl FnMut() -> Result<engine::ConfirmDraw, Error>,
) -> (Verdict, Option<Confirmation>) {
    let Some(record) = engine::confirm_verdict(
        verdict,
        first_pct,
        first_cost_ns,
        copies,
        draws,
        cfg,
        redraw,
    ) else {
        return (verdict, None);
    };
    if let Confirmation::Failed { reason, .. } = &record {
        eprintln!(
            "warning: layout confirmation draw of `{id}` failed: {reason}; keeping the \
             single-draw verdict"
        );
    }
    match &record {
        Confirmation::Unconfirmed { .. } => (Verdict::Inconclusive, Some(record)),
        _ => (verdict, Some(record)),
    }
}

/// One confirmation draw of an A/B pair: both arms served by worker
/// processes of this binary, so the placement of the two bodies is a
/// fresh address-space draw instead of the parent's. A duplicated
/// pair spawns one worker per copy of each arm, so the redraw cycles
/// the same copy sweep as the first draw (DESIGN section 5.3); an
/// unduplicated pair passes no copy key, so the workers serve the
/// plain dyn-dispatched body — the same shape the first draw ran. The
/// workers share one random-length layout pad (`pad_len`), like any
/// other draw.
fn redraw_pair(
    candidate: &BenchMeta,
    baseline: &BenchMeta,
    copies: usize,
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
    engine::compare_live_copies(cand, base, cfg)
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

/// Run-start bookkeeping (DESIGN sections 6.3-6.5): the in-progress
/// `meta.json` (`session_end: null`, the session start stands in for
/// `latest` ordering while the run is open) and the verified executable
/// copy for replay interleave. Warnings only: cache problems never
/// fail a run. `bench_ids` records the full plan, independent of the
/// run's filter, so the run summary describes the binary's whole bench
/// list; `meta` comes pre-built so the run-start and run-end writes
/// share one record.
fn persist_run_start(
    history: &history::History,
    fp: history::Fingerprint,
    exe: Option<&std::path::Path>,
    meta: &history::RunMeta,
) {
    if let Err(err) = history.save_meta(&fp, meta) {
        eprintln!("warning: cannot persist run metadata: {err}");
    }
    if let Some(exe) = exe
        && let Err(err) = history.cache_executable(&fp, exe)
    {
        eprintln!("warning: cannot cache the executable for replay: {err}");
    }
}

/// Unix seconds of `t`; 0 on pre-epoch clock skew.
fn unix_secs(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// Unix nanoseconds of `t`; 0 on pre-epoch clock skew. The `latest`
/// ordering key of a run.
fn unix_nanos(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).map_or(0, nanos_saturated)
}

/// The recorded argv with `--worker-env` values redacted: meta.json is an
/// informational record that may carry worker-environment secrets, so the
/// keys stay (they name the knob under test) and the values go.
fn redacted_argv() -> Vec<String> {
    redacted_argv_from(std::env::args())
}

fn redacted_argv_from(raw: impl Iterator<Item = String>) -> Vec<String> {
    let mut argv: Vec<String> = raw.collect();
    let mut i = 0;
    while i < argv.len() {
        if argv[i] == "--worker-env"
            && let Some(value) = argv.get(i + 1)
            && let Some((key, _)) = value.split_once('=')
        {
            argv[i + 1] = format!("{key}=<redacted>");
            i += 2;
        } else {
            i += 1;
        }
    }
    argv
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

/// The `--log` view: every recorded run of this workspace, newest
/// first, on stdout (DESIGN section 6.6 browsing). One line per run:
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

/// Best-effort git checkout annotation of the workspace root (DESIGN
/// section 6.3): the branch and commit of `.git/HEAD` and the ref it
/// names, through the `gitdir:` pointer of a linked worktree.
/// Informational only, never part of any key.
fn git_annotation() -> Option<history::GitFacts> {
    git_annotation_at(&workspace_root())
}

/// [`git_annotation`] against an explicit root; test seam.
fn git_annotation_at(root: &std::path::Path) -> Option<history::GitFacts> {
    let dotgit = root.join(".git");
    let gitdir = if dotgit.is_dir() {
        dotgit
    } else {
        let pointer = std::fs::read_to_string(&dotgit).ok()?;
        let gitdir = pointer.trim().strip_prefix("gitdir:")?.trim();
        let gitdir = std::path::PathBuf::from(gitdir);
        if gitdir.is_absolute() { gitdir } else { root.join(gitdir) }
    };
    let head = std::fs::read_to_string(gitdir.join("HEAD")).ok()?;
    let head = head.trim();
    let (branch, commit) = if let Some(reference) = head.strip_prefix("ref: ") {
        let branch = reference.strip_prefix("refs/heads/").map(str::to_owned);
        let commit = read_git_ref(&gitdir, reference)?;
        (branch, commit)
    } else {
        // Detached HEAD: the id itself.
        (None, head.to_owned())
    };
    (!commit.is_empty()).then_some(history::GitFacts { branch, commit })
}

/// The commit id a `.git/HEAD` ref names: the loose ref file first, then
/// `packed-refs`. Linked worktrees keep most refs in the main
/// repository, so the common dir (two levels above the worktree
/// gitdir) is the second lookup.
fn read_git_ref(gitdir: &std::path::Path, reference: &str) -> Option<String> {
    let common = gitdir
        .ancestors()
        .nth(2)
        .map_or_else(|| gitdir.to_path_buf(), std::path::Path::to_path_buf);
    for base in [gitdir, common.as_path()] {
        if let Ok(commit) = std::fs::read_to_string(base.join(reference)) {
            return Some(commit.trim().to_owned());
        }
        if let Ok(packed) = std::fs::read_to_string(base.join("packed-refs"))
            && let Some(commit) = packed.lines().find_map(|line| {
                let (commit, name) = line.split_once(' ')?;
                (name.trim() == reference).then(|| commit.trim().to_owned())
            })
        {
            return Some(commit);
        }
    }
    None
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
            eprintln!(
                "warning: no `[workspace]` ancestor found; the cwd (`{}`) scopes the history \
                 cache — launch from a stable directory or cached results drift to a new key",
                dir.display()
            );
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
    fn bench_with_setup_runs_setup_once_and_passes_a_reference() {
        static SETUPS: AtomicUsize = AtomicUsize::new(0);
        static CALLS: AtomicUsize = AtomicUsize::new(0);
        let spec = bench_with_setup(
            "setup",
            || {
                SETUPS.fetch_add(1, Ordering::Relaxed);
                vec![1, 2, 3]
            },
            |input: &Vec<i32>| {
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
    fn bench_with_setup_accepts_a_non_clone_input() {
        // The by-ref form clones nothing, so the input type needs no
        // `Clone` bound: this only compiles because of it.
        struct Handle(*const u8, usize);
        let spec = bench_with_setup(
            "non-clone",
            || Handle(std::ptr::null(), 7),
            |input: &Handle| {
                std::hint::black_box((input.0, input.1));
            },
        );
        let mut body = (spec.runner)();
        body();
    }

    #[test]
    fn bench_with_setup_mut_clones_per_call() {
        static SETUPS: AtomicUsize = AtomicUsize::new(0);
        static CALLS: AtomicUsize = AtomicUsize::new(0);
        let spec = bench_with_setup_mut(
            "setup-mut",
            || {
                SETUPS.fetch_add(1, Ordering::Relaxed);
                vec![1, 2, 3]
            },
            |input: Vec<i32>| {
                assert_eq!(input.len(), 3);
                CALLS.fetch_add(1, Ordering::Relaxed);
            },
        );
        let mut body = (spec.runner)();
        body();
        body();
        assert_eq!(CALLS.load(Ordering::Relaxed), 2);
        assert_eq!(SETUPS.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn ab_pair_builds_shared_input_once_and_borrows_per_call() {
        static SETUPS: AtomicUsize = AtomicUsize::new(0);
        static CAND_CALLS: AtomicUsize = AtomicUsize::new(0);
        let spec = ab_pair(
            "pair",
            || {
                SETUPS.fetch_add(1, Ordering::Relaxed);
                vec![1u64, 2, 3]
            },
            |input: &Vec<u64>| {
                assert_eq!(input.len(), 3);
                CAND_CALLS.fetch_add(1, Ordering::Relaxed);
            },
            |input: &Vec<u64>| {
                assert_eq!(input.len(), 3);
                std::hint::black_box(input);
            },
        );
        assert_eq!(spec.id, "pair");
        assert_eq!(SETUPS.load(Ordering::Relaxed), 0, "setup is lazy");

        // Each arm and the pair build bodies independently; the shared
        // input runs setup exactly once across all of them.
        let mut cand_body = (spec.candidate)();
        let mut base_body = (spec.baseline)();
        // Unduplicated pair: one body per arm.
        let (mut pair_cand, mut pair_base) = (spec.pair)(1);
        assert_eq!(pair_cand.len(), 1);
        assert_eq!(pair_base.len(), 1);
        assert_eq!(SETUPS.load(Ordering::Relaxed), 1, "setup ran once");

        cand_body();
        cand_body();
        base_body();
        pair_cand[0]();
        pair_base[0]();
        assert_eq!(CAND_CALLS.load(Ordering::Relaxed), 3);
        assert_eq!(
            SETUPS.load(Ordering::Relaxed),
            1,
            "bodies borrow, never rebuild"
        );
    }

    #[test]
    fn ab_pair_mut_builds_shared_input_once_and_clones_per_call() {
        static SETUPS: AtomicUsize = AtomicUsize::new(0);
        static CAND_CALLS: AtomicUsize = AtomicUsize::new(0);
        static BASE_CALLS: AtomicUsize = AtomicUsize::new(0);
        let spec = ab_pair_mut(
            "pair-mut",
            || {
                SETUPS.fetch_add(1, Ordering::Relaxed);
                vec![1u64, 2, 3]
            },
            |input: Vec<u64>| {
                assert_eq!(input.len(), 3);
                CAND_CALLS.fetch_add(1, Ordering::Relaxed);
            },
            |input: Vec<u64>| {
                assert_eq!(input.len(), 3);
                BASE_CALLS.fetch_add(1, Ordering::Relaxed);
            },
        );
        let mut cand_body = (spec.candidate)();
        let mut base_body = (spec.baseline)();
        let (mut pair_cand, mut pair_base) = (spec.pair)(1);
        assert_eq!(SETUPS.load(Ordering::Relaxed), 1, "setup ran once");

        cand_body();
        cand_body();
        base_body();
        pair_cand[0]();
        pair_base[0]();
        assert_eq!(CAND_CALLS.load(Ordering::Relaxed), 3);
        assert_eq!(BASE_CALLS.load(Ordering::Relaxed), 2);
        assert_eq!(
            SETUPS.load(Ordering::Relaxed),
            1,
            "bodies clone, never rebuild"
        );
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
        let (benches, pairs) = plan(Some(builder));
        let ids: Vec<&str> = benches.iter().map(|b| b.meta.id.as_str()).collect();
        assert_eq!(ids, ["matrix/l3/candidate", "matrix/l3/baseline"]);
        assert_eq!(pairs.len(), 1);
        assert_eq!(pairs[0].meta.id, "matrix/l3");
        assert_eq!(pairs[0].candidate.id, "matrix/l3/candidate");
        assert_eq!(pairs[0].baseline.id, "matrix/l3/baseline");
        // Cloning arms carry clone probes; by-ref arms and registry
        // entries never do.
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
        let (benches, _) = plan(Some(builder));
        assert!(benches.iter().all(|b| b.clone_probe.is_some()));
    }

    /// Input counting its clones into its own counter, so probe behavior
    /// is observable and parallel tests stay isolated.
    struct Counted(Arc<AtomicUsize>, Vec<u64>);

    impl Clone for Counted {
        fn clone(&self) -> Self {
            self.0.fetch_add(1, Ordering::Relaxed);
            Counted(Arc::clone(&self.0), self.1.clone())
        }
    }

    #[test]
    fn clone_probe_performs_one_clone_per_call() {
        static SETUPS: AtomicUsize = AtomicUsize::new(0);
        let clones = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&clones);
        let spec = bench_with_setup_mut(
            "probe",
            move || {
                SETUPS.fetch_add(1, Ordering::Relaxed);
                Counted(Arc::clone(&clones), vec![1, 2, 3])
            },
            |input: Counted| {
                assert_eq!(input.1.len(), 3);
            },
        );
        let mut body = (spec.runner)();
        assert_eq!(SETUPS.load(Ordering::Relaxed), 1, "setup runs once");
        let probe = spec
            .clone_probe
            .expect("cloning shared-input entries carry a clone probe");
        let mut probe = probe();
        // Starting the probe joins the already built input without
        // rebuilding it.
        assert_eq!(SETUPS.load(Ordering::Relaxed), 1);
        let before = observed.load(Ordering::Relaxed);
        body();
        body();
        assert_eq!(observed.load(Ordering::Relaxed) - before, 2, "body clones");
        probe();
        probe();
        probe();
        assert_eq!(
            observed.load(Ordering::Relaxed) - before - 2,
            3,
            "one clone per probe call"
        );
    }

    #[test]
    fn ab_pair_arm_probes_clone_per_call() {
        let clones = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&clones);
        let spec = ab_pair_mut(
            "pair",
            move || Counted(Arc::clone(&clones), vec![1, 2, 3]),
            |input: Counted| {
                std::hint::black_box(&input.1);
            },
            |input: Counted| {
                std::hint::black_box(&input.1);
            },
        );
        let mut cand_body = (spec.candidate)();
        let mut cand_probe = (spec.candidate_probe.expect("_mut arms carry probes"))();
        let mut base_probe = (spec.baseline_probe.expect("_mut arms carry probes"))();
        cand_body();
        let before = observed.load(Ordering::Relaxed);
        cand_probe();
        base_probe();
        base_probe();
        assert_eq!(
            observed.load(Ordering::Relaxed) - before,
            3,
            "one clone per probe call"
        );
    }

    #[test]
    fn layout_copies_builder_sets_and_caps_the_count() {
        let spec = ab_pair(
            "pair",
            || 0u64,
            |n: &u64| {
                std::hint::black_box(n);
            },
            |n: &u64| {
                std::hint::black_box(n);
            },
        );
        assert_eq!(
            spec.layout_copies, None,
            "unset pairs follow the CLI default"
        );
        let spec = spec.layout_copies(4);
        assert_eq!(spec.layout_copies, Some(4));
        let disabled = ab_pair(
            "pair",
            || 0u64,
            |n: &u64| {
                std::hint::black_box(n);
            },
            |n: &u64| {
                std::hint::black_box(n);
            },
        )
        .layout_copies(0);
        assert_eq!(disabled.layout_copies, Some(0), "0 disables duplication");
    }

    #[test]
    #[should_panic(expected = "layout_copies must be at most")]
    fn layout_copies_builder_rejects_counts_above_the_cap() {
        let _ = ab_pair(
            "pair",
            || 0u64,
            |n: &u64| {
                std::hint::black_box(n);
            },
            |n: &u64| {
                std::hint::black_box(n);
            },
        )
        .layout_copies(layout::MAX_LAYOUT_COPIES + 1);
    }

    #[test]
    fn arm_start_serves_the_env_requested_copy() {
        // The redraw spawn sites select a worker's copy through the
        // internal env key; the parser below carries that contract,
        // and the arm thunk dispatches through the same copy_dispatch
        // macro the pair thunk exercises.
        static SETUPS: AtomicUsize = AtomicUsize::new(0);
        static CALLS: AtomicUsize = AtomicUsize::new(0);
        let spec = ab_pair(
            "pair",
            || {
                SETUPS.fetch_add(1, Ordering::Relaxed);
                vec![1u64, 2, 3]
            },
            |input: &Vec<u64>| {
                assert_eq!(input.len(), 3);
                CALLS.fetch_add(1, Ordering::Relaxed);
            },
            |input: &Vec<u64>| {
                std::hint::black_box(input);
            },
        );
        // Unset key: the plain body, one setup, per-call borrow.
        let mut body = (spec.candidate)();
        body();
        body();
        assert_eq!(CALLS.load(Ordering::Relaxed), 2);
        assert_eq!(SETUPS.load(Ordering::Relaxed), 1, "setup ran once");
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
        let (benches, _) = plan(Some(builder));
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
    fn programmatic_tags_reach_the_plan_meta() {
        // Programmatic tags were silently discarded at plan time while
        // attribute tags were stored; both now travel on the meta, so
        // report and JSON surfaces can read either uniformly.
        let mut spec = bench_fn("tagged", || {});
        spec.tags = vec!["slow".to_owned()];
        let builder = RegistryBuilder::new().bench(spec);
        let (benches, _) = plan(Some(builder));
        assert_eq!(benches[0].meta.tags, vec!["slow".to_owned()]);
    }

    #[test]
    fn plan_defers_throughput_until_selection() {
        // The plan's meta carries identity only: the deferred slot
        // resolves on the measured or reported bench, so a worker
        // process building the plan never evaluates another entry's
        // throughput thunk (which may force its `args` value).
        let builder =
            RegistryBuilder::new().bench(bench_fn("a", || {}).throughput(Throughput::Bytes(1)));
        let (benches, _) = plan(Some(builder));
        assert_eq!(benches[0].meta.throughput, None);
        assert_eq!(
            benches[0].throughput.clone().map(DeferredThroughput::eval),
            Some(Throughput::Bytes(1))
        );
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
                clone_share: None,
                kernel_share: None,
                cached: false,
            },
            1_700_000_000,
            1_000,
            Some(25),
        )
    }

    #[test]
    fn git_annotation_reads_branch_commit_worktrees_and_detached_heads() {
        let root = std::env::temp_dir().join(format!("tourbillon-git-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        // A plain checkout: HEAD names a loose branch ref.
        let git = root.join(".git");
        std::fs::create_dir_all(git.join("refs/heads")).expect("create git dir");
        std::fs::write(git.join("HEAD"), "ref: refs/heads/feature\n").expect("HEAD");
        std::fs::write(
            git.join("refs/heads/feature"),
            "0123456789abcdef0123456789abcdef01234567\n",
        )
        .expect("ref");
        let facts = git_annotation_at(&root).expect("plain checkout annotated");
        assert_eq!(facts.branch.as_deref(), Some("feature"));
        assert_eq!(facts.commit, "0123456789abcdef0123456789abcdef01234567");
        // A packed ref resolves when the loose file is gone.
        std::fs::remove_file(git.join("refs/heads/feature")).expect("remove loose ref");
        assert_eq!(
            git_annotation_at(&root).map(|facts| facts.branch),
            None,
            "a packed-only ref has no branch name to resolve without the common dir"
        );
        std::fs::write(
            git.join("packed-refs"),
            "0123456789abcdef0123456789abcdef01234567 refs/heads/feature\n",
        )
        .expect("packed refs");
        let facts = git_annotation_at(&root).expect("packed ref annotated");
        assert_eq!(facts.branch.as_deref(), Some("feature"));
        assert_eq!(facts.commit, "0123456789abcdef0123456789abcdef01234567");
        // A detached HEAD carries the commit id and no branch.
        std::fs::write(
            git.join("HEAD"),
            "fedcba0987654321fedcba0987654321fedcba09\n",
        )
        .expect("detached HEAD");
        let facts = git_annotation_at(&root).expect("detached HEAD annotated");
        assert_eq!(facts.branch, None);
        assert_eq!(facts.commit, "fedcba0987654321fedcba0987654321fedcba09");
        // A linked worktree: `.git` is a `gitdir:` pointer, and the loose
        // ref lives in the main repository's common dir.
        let main_root = root.join("main");
        let main_git = main_root.join(".git");
        let worktree = root.join("wt");
        std::fs::create_dir_all(main_git.join("refs/heads")).expect("main git dir");
        std::fs::create_dir_all(&worktree).expect("worktree dir");
        let wt_git = main_git.join("worktrees").join("feature-wt");
        std::fs::create_dir_all(&wt_git).expect("worktree git dir");
        std::fs::write(
            worktree.join(".git"),
            format!("gitdir: {}\n", wt_git.display()),
        )
        .expect("worktree pointer");
        std::fs::write(wt_git.join("HEAD"), "ref: refs/heads/feature\n").expect("HEAD");
        std::fs::write(
            main_git.join("refs/heads/feature"),
            "0123456789abcdef0123456789abcdef01234567\n",
        )
        .expect("main ref");
        let facts = git_annotation_at(&worktree).expect("linked worktree annotated");
        assert_eq!(facts.branch.as_deref(), Some("feature"));
        assert_eq!(facts.commit, "0123456789abcdef0123456789abcdef01234567");
        // No checkout at all: no annotation, never an error.
        let bare = root.join("bare");
        std::fs::create_dir_all(&bare).expect("bare dir");
        assert_eq!(git_annotation_at(&bare), None);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn redacted_argv_keeps_worker_env_keys_and_drops_their_values() {
        let sanitize = |args: &[&str]| redacted_argv_from(args.iter().map(|arg| (*arg).to_owned()));
        assert_eq!(
            sanitize(&["bench", "--slice", "1ms"]),
            ["bench", "--slice", "1ms"],
            "ordinary argv passes through untouched"
        );
        assert_eq!(
            sanitize(&["bench", "--worker-env", "API_TOKEN=secret", "--quiet"]),
            ["bench", "--worker-env", "API_TOKEN=<redacted>", "--quiet"],
            "the key stays, the value goes"
        );
        assert_eq!(
            sanitize(&[
                "bench",
                "--worker-env",
                "RAYON_NUM_THREADS=1",
                "--worker-env",
                "X=",
            ]),
            [
                "bench",
                "--worker-env",
                "RAYON_NUM_THREADS=<redacted>",
                "--worker-env",
                "X=<redacted>"
            ],
            "clearing forms redact the same way"
        );
        // Degenerate tails never panic.
        assert_eq!(sanitize(&["bench", "--worker-env"]), [
            "bench",
            "--worker-env"
        ]);
    }

    #[test]
    fn coarse_clocks_raise_the_effective_slice_without_changing_the_cache_key() {
        let cli = cli::Cli::default();
        // A fine clock leaves the default slice alone; a coarse one
        // raises it to a thousand measured ticks.
        let fine = run_measure_config(&cli, 25);
        assert_eq!(fine.slice_ns, 5_000_000);
        assert_eq!(fine.timer_resolution_ns, 25);
        let coarse = run_measure_config(&cli, 50_000);
        assert_eq!(coarse.slice_ns, 50_000_000);
        assert_eq!(coarse.timer_resolution_ns, 50_000);
        // Both runs hash the same requested knobs: the raised slice and
        // the measured resolution are host facts, never key inputs.
        assert_eq!(
            run_cache_hash(&cli),
            history::config_hash(&cli.measure_config())
        );
        // An explicit slice is the user's call: part of the key and
        // never raised.
        let explicit = cli::parse_from(["--slice", "20ms"]).expect("parse");
        let effective = run_measure_config(&explicit, 50_000);
        assert_eq!(effective.slice_ns, 20_000_000);
        assert_ne!(run_cache_hash(&explicit), run_cache_hash(&cli));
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
}
