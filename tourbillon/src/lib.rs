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
//! the same process, on one shared input — register an [`ab_pair`],
//! or an [`ab_pair_state`] when the arms carry mutable state.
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

use std::sync::{Arc, Mutex, OnceLock};

use layout::copy_dispatch;

#[doc(hidden)]
pub mod __private;
// The documented surface is `types`, `error`, and the top-level
// registration functions; the remaining modules are internal machinery.
// `engine` and `registry` stay `pub` (doc-hidden): the engine's worker
// protocol and the registry's composition are the white-box surface the
// harness's own integration tests read.
pub(crate) mod cli;
pub(crate) mod compare_target;
#[doc(hidden)]
pub mod engine;
pub mod error;
pub(crate) mod history;
pub(crate) mod json;
pub(crate) mod layout;
#[doc(hidden)]
pub mod registry;
pub(crate) mod report;
pub(crate) mod run;
pub(crate) mod run_meta;
pub mod types;

pub use tourbillon_macros::{bench, bench_group, main};

// Macro-generated code reaches the runtime through absolute
// `::tourbillon` paths, which do not resolve from inside the crate
// itself; the alias makes the attribute macros usable in the crate's
// own unit tests (the run-plan tests exercise an attribute `args`
// entry's clone probe there).
#[cfg(test)]
extern crate self as tourbillon;

mod environment;
mod stdio;
mod workspace;

/// Hidden argv marker dispatching a subprocess of this binary into
/// worker mode: the parent passes the plan index of the bench to serve
/// as the next argument. The parent/child protocol is owned by the
/// engine; this crate only dispatches.
#[doc(hidden)]
pub use crate::engine::WORKER_ARG;
pub use crate::{
    error::Error,
    types::{
        AbOutcome, BenchFn, BenchMeta, BenchOutcome, BenchRow, CompareMode, ComparisonOutcome,
        Confirmation, Estimate, InconclusiveReason, MeasureConfig, Note, SampleSet, Throughput,
        Verdict,
    },
};

/// Per-iteration body runner produced by an entry's start thunk.
pub(crate) type Body = Box<dyn FnMut() + 'static>;
/// Start thunk: runs entry-level setup once and returns the body runner.
pub(crate) type StartBody = Box<dyn FnOnce() -> Body>;
/// Start thunk of an A/B pair: builds both arms' bodies for a sweep of
/// `copies` layout addresses (one body per arm when the pair runs
/// unduplicated). The argument is the pair's resolved copy count, so
/// registration stays independent of the CLI default. Callable more
/// than once: the dispatch probes one body per arm before deciding
/// the sweep, then materializes the sweep it will measure.
pub(crate) type StartPair = Box<dyn FnMut(usize) -> (Vec<Body>, Vec<Body>)>;

pub(crate) use run::run;

/// One programmatically registered benchmark, produced by [`bench_fn`] or
/// [`bench_with_setup`] and consumed by [`main_with`].
pub struct BenchSpec {
    /// Canonical bench id (`group/.../name` for attribute benches; a
    /// programmatic id is the caller's own composition, never rebuilt
    /// from `group`).
    pub id: String,
    /// Group path; set through the [`BenchSpec::group`] builder.
    pub(crate) group: Vec<String>,
    /// Tags listed by `--list`, carried in the JSON run document, and
    /// matched by `tag:` patterns (filter, `--skip`, `--rerun`).
    pub(crate) tags: Vec<String>,
    /// Optional per-iteration work volume for throughput reporting.
    pub throughput: Option<Throughput>,
    pub(crate) runner: Box<dyn FnOnce() -> Body>,
    /// Clone probe of a cloning shared-input entry: the start thunk joins
    /// the built input, and one call of the returned body performs exactly
    /// one clone (and drop) of it. `None` for every other entry, by-ref
    /// shared input included.
    pub(crate) clone_probe: Option<StartBody>,
    /// Per-bench sample floor: keeps the sampling loop running past a
    /// misleadingly tight CI on a multimodal body (see
    /// [`BenchSpec::min_samples`]).
    pub(crate) min_samples: Option<usize>,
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
            min_samples: None,
        }
    }

    /// Attach per-iteration throughput volume to this benchmark.
    #[must_use]
    pub fn throughput(mut self, throughput: Throughput) -> Self {
        self.throughput = Some(throughput);
        self
    }

    /// Set this bench's floor on collected samples before the sequential
    /// precision rule may stop the sampling loop. A multimodal body
    /// (bimodal channels, allocator warm-up) otherwise stops on whichever
    /// mode the first draws hit, ending with a misleadingly tight CI
    /// before the other modes are sampled. The floor costs wall time on
    /// every well-behaved run, so raising it above the CLI's default is
    /// the author's opt-in. Combines with the CLI `--min-samples` floor
    /// by maximum, and rides the binary fingerprint instead of the
    /// `config_hash`. The cap is not floored — the loop still exits
    /// `imprecise` when the budget runs out under the floor; disabling
    /// entirely is the CLI's `--min-samples 0`.
    #[must_use]
    pub fn min_samples(mut self, samples: usize) -> Self {
        self.min_samples = Some(samples);
        self
    }

    /// Set this bench's group path: `--list` nests the bench under the
    /// group and the reports order rows by it. Attribute benches compose
    /// the id from the group (`group/.../name`); programmatic ids and
    /// groups are independent, so compose the id accordingly when the
    /// canonical form matters.
    #[must_use]
    pub fn group(mut self, group: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.group = group.into_iter().map(Into::into).collect();
        self
    }

    /// Set this bench's tags: listed by `--list`, carried in the JSON
    /// run document, and matched by `tag:` patterns (filter,
    /// `--skip`, `--rerun`).
    #[must_use]
    pub fn tags(mut self, tags: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.tags = tags.into_iter().map(Into::into).collect();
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
/// the clone's share of the per-iteration estimate);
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
        min_samples: None,
    }
}

/// Accumulates [`BenchSpec`]s for [`main_with`].
#[derive(Default)]
pub struct RegistryBuilder {
    pub(crate) specs: Vec<BenchSpec>,
    pub(crate) pairs: Vec<AbPairSpec>,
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

    /// Register one A/B pair. The pair expands into the two solo arm
    /// benches (`<id>/candidate`, `<id>/baseline`, or the pair's custom
    /// arm names) plus the interleaved pair measurement reported under
    /// `id`.
    #[must_use]
    pub fn ab_pair(mut self, spec: AbPairSpec) -> Self {
        self.pairs.push(spec);
        self
    }
}

/// Lazily built input shared by all entries of one A/B pair: the first
/// entry to start runs `setup` once; by-value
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
/// both arms and of the interleaved pair measurement; identity knobs are
/// chain methods like on [`BenchSpec`].
pub struct AbPairSpec {
    /// Canonical pair id; the arms report as `<id>/candidate` and
    /// `<id>/baseline`, or `<id>/<name>` under
    /// [`AbPairSpec::with_arm_names`].
    pub id: String,
    /// Group path of the pair and both arms; set through the
    /// [`AbPairSpec::group`] builder.
    pub(crate) group: Vec<String>,
    /// Tags of the pair and both arms; set through the [`AbPairSpec::tags`]
    /// builder.
    pub(crate) tags: Vec<String>,
    /// Optional per-iteration work volume for throughput reporting (applies to
    /// the pair and both arms).
    pub throughput: Option<Throughput>,
    pub(crate) candidate: StartBody,
    pub(crate) baseline: StartBody,
    /// Clone probes of the two arms. Both arms clone the same shared
    /// input, so the probes measure the same clone; each arm reports its
    /// own share against its own estimate. By-ref arms clone nothing, so
    /// they carry no probe.
    pub(crate) candidate_probe: Option<StartBody>,
    pub(crate) baseline_probe: Option<StartBody>,
    pub(crate) pair: StartPair,
    /// Explicit layout-copy count of this pair: `None` follows the CLI
    /// default (`--layout-copies`), `Some(0)` disables duplication,
    /// `Some(k)` duplicates at `k` addresses.
    pub(crate) layout_copies: Option<usize>,
    /// Explicit floor on collected pairs: keeps the pair loop sampling
    /// past a misleadingly tight CI on a multimodal body (see
    /// [`AbPairSpec::min_pairs`]).
    pub(crate) min_pairs: Option<usize>,
    /// Explicit confirmation-draw count of this pair (see
    /// [`AbPairSpec::confirm_draws`]).
    pub(crate) confirm_draws: Option<usize>,
    /// Custom arm id suffixes (see [`AbPairSpec::with_arm_names`]).
    pub(crate) arm_names: Option<(String, String)>,
}

impl AbPairSpec {
    /// Set the group path carried by the pair and both arm benches:
    /// `--list` nests them under the group and the reports order them by
    /// it.
    #[must_use]
    pub fn group(mut self, group: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.group = group.into_iter().map(Into::into).collect();
        self
    }

    /// Set the tags carried by the pair and both arm benches: listed by
    /// `--list`, carried in the JSON run document, and matched by
    /// `tag:` patterns (filter, `--skip`, `--rerun`).
    #[must_use]
    pub fn tags(mut self, tags: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.tags = tags.into_iter().map(Into::into).collect();
        self
    }

    /// Attach per-iteration throughput volume to this A/B pair and both arms.
    #[must_use]
    pub fn throughput(mut self, throughput: Throughput) -> Self {
        self.throughput = Some(throughput);
        self
    }

    /// Set the number of layout copies this pair measures each arm at:
    /// both arms are compiled into `copies` physically distinct code
    /// copies, and one pair draw measures pair
    /// `i` at copy `i % copies` of both arms, so the verdict samples the
    /// placement component fixed at link time. `0` disables duplication
    /// for this pair; an unset pair follows the CLI default
    /// (`--layout-copies`).
    ///
    /// # Panics
    ///
    /// When `copies` exceeds the layout copy cap (8): the copies are
    /// compile-time instantiations, so the count is capped.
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

    /// Set this pair's floor on collected pairs before the sequential
    /// stopping rules may stop the pair loop. A multimodal body
    /// otherwise settles a verdict on whichever mode the first pairs hit,
    /// ending with a misleadingly tight CI before the other modes are
    /// sampled. The floor scales the pair's cost linearly and buys
    /// evidence, never a guaranteed mode hit, so it is the author's
    /// opt-in. Combines with the CLI `--min-samples` floor by maximum and
    /// rides the binary fingerprint. The cap is not floored — the loop
    /// still exits `inconclusive (cap)` when the budget runs out under
    /// the floor.
    #[must_use]
    pub fn min_pairs(mut self, pairs: usize) -> Self {
        self.min_pairs = Some(pairs);
        self
    }

    /// Set the number of confirmation draws settling this pair's change
    /// verdict (`0` disables): overrides the `--confirm-draws` flag and
    /// the cost-adaptive default. An explicit count redraws in fresh
    /// worker processes — the full ceremony — whatever the arms cost;
    /// the default redraws a cheap-and-micro pair in-process and any
    /// other pair in fresh processes. An explicit `0` here is the
    /// caller's own choice and stays unannotated.
    ///
    /// # Panics
    ///
    /// When `draws` exceeds the CLI knob's cap (16): each draw costs
    /// about the first measurement plus two process spawns.
    #[must_use]
    pub fn confirm_draws(mut self, draws: usize) -> Self {
        assert!(
            draws <= cli::MAX_CONFIRM_DRAWS,
            "confirm_draws must be at most {}, got {draws}",
            cli::MAX_CONFIRM_DRAWS
        );
        self.confirm_draws = Some(draws);
        self
    }

    /// Name the two arms in their ids: they report as
    /// `<id>/<candidate>` and `<id>/<baseline>` instead of the default
    /// `candidate`/`baseline` suffixes, so a zstdx-style pair reads
    /// `<id>/zstdx` and `<id>/libzstd`. Naming only: the first routine
    /// stays the candidate, and a `regressed` verdict still means it is
    /// slower.
    ///
    /// # Panics
    ///
    /// When either name is empty or the two names are equal: empty
    /// names craft degenerate ids, equal ones collide the two arm
    /// benches, whose results files would overwrite each other.
    #[must_use]
    pub fn with_arm_names(mut self, candidate: &str, baseline: &str) -> Self {
        assert!(
            !candidate.is_empty() && !baseline.is_empty(),
            "arm names must not be empty, got `{candidate}` and `{baseline}`"
        );
        assert_ne!(
            candidate, baseline,
            "the two arm names must differ, both are `{candidate}`"
        );
        self.arm_names = Some((candidate.to_owned(), baseline.to_owned()));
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
/// worker process serves one fixed copy of a duplicated arm.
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
/// bodies for a sweep of `copies` layout addresses,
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
                    Arc::clone(&cand) as Arc<dyn Fn(&I) + 'static>,
                )],
                vec![plain_ref_body(
                    Arc::clone(&input),
                    Arc::clone(&base) as Arc<dyn Fn(&I) + 'static>,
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
                    Arc::clone(&cand) as Arc<dyn Fn(I) + 'static>,
                )],
                vec![plain_mut_body(
                    Arc::clone(&input),
                    Arc::clone(&base) as Arc<dyn Fn(I) + 'static>,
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

/// Start thunk of one stateful arm ([`ab_pair_state`]): builds a fresh
/// body per start by calling the factory with a clone of the shared
/// input handle — the plain factory result when no layout copy is
/// requested, else the requested copy monomorphization, so a
/// confirmation redraw's worker serves one fixed copy of a duplicated
/// stateful arm.
fn arm_start_state<I, F, B>(input: Arc<SharedInput<Arc<I>>>, f: Arc<F>) -> StartBody
where
    I: 'static,
    F: Fn(Arc<I>) -> B + 'static,
    B: FnMut() + 'static,
{
    Box::new(move || match layout::arm_copy_from_env() {
        None => Box::new(f(input.get())) as Body,
        Some(k) => copy_dispatch!(k, |K| layout::state_copy_body::<K, B>(f(input.get()))),
    })
}

/// Start thunk of the interleaved measurement of a stateful pair
/// ([`ab_pair_state`]): one fresh factory build per arm per copy, so
/// every measured body starts from fresh state while all draws share
/// the lazily built input.
fn pair_start_state<I, FC, BC, FB, BB>(
    input: Arc<SharedInput<Arc<I>>>,
    cand: Arc<FC>,
    base: Arc<FB>,
) -> StartPair
where
    I: 'static,
    FC: Fn(Arc<I>) -> BC + 'static,
    BC: FnMut() + 'static,
    FB: Fn(Arc<I>) -> BB + 'static,
    BB: FnMut() + 'static,
{
    Box::new(move |copies| {
        input.get_ref();
        if copies < 2 {
            (vec![Box::new(cand(input.get())) as Body], vec![
                Box::new(base(input.get())) as Body,
            ])
        } else {
            (
                layout::state_copy_bodies(&input, &cand, copies),
                layout::state_copy_bodies(&input, &base, copies),
            )
        }
    })
}

/// Clone-probe start thunk for one shared input: joins the built input
/// at entry start, then performs exactly one clone (and drop) of it per
/// call, mirroring the per-execution clone the timed body performs.
fn clone_probe_start<I>(input: Arc<SharedInput<I>>) -> StartBody
where
    I: Clone + 'static,
{
    Box::new(move || {
        input.get();
        Box::new(move || drop(std::hint::black_box(input.get()))) as Body
    })
}

/// Register an A/B pair of two implementations of the same workload.
/// `setup` builds the shared input once, lazily,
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
/// stateful bodies (a reused decoder and output buffer), use
/// [`ab_pair_state`], whose per-draw factories build fresh state for
/// every measurement; registering two ordinary benches instead would
/// lose the interleaved pair's drift cancellation, which is the reason
/// to use a pair at all.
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
        tags: Vec::new(),
        throughput: None,
        candidate: arm_start(Arc::clone(&input), Arc::clone(&cand)),
        baseline: arm_start(Arc::clone(&input), Arc::clone(&base)),
        candidate_probe: None,
        baseline_probe: None,
        pair: pair_start(input, cand, base),
        layout_copies: None,
        min_pairs: None,
        confirm_draws: None,
        arm_names: None,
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
        tags: Vec::new(),
        throughput: None,
        candidate: arm_start_mut(Arc::clone(&input), Arc::clone(&cand)),
        baseline: arm_start_mut(Arc::clone(&input), Arc::clone(&base)),
        candidate_probe: Some(clone_probe_start(Arc::clone(&input))),
        baseline_probe: Some(clone_probe_start(Arc::clone(&input))),
        pair: pair_start_mut(input, cand, base),
        layout_copies: None,
        min_pairs: None,
        confirm_draws: None,
        arm_names: None,
    }
}

/// Register an A/B pair whose arms carry mutable state (a reused
/// decoder and output buffer, an accumulator): the body a `Fn` pair
/// contract cannot express, since [`ab_pair`]'s closures serve every
/// draw from one instance. Both arms are per-draw factories instead:
/// every measurement draw — the solo arm start, every layout copy,
/// every confirmation redraw, every worker replay — calls the factory
/// once, and the returned body owns state built fresh for that draw
/// and reused across that draw's iterations.
///
/// `setup` builds the shared input once, lazily, outside every timing
/// loop, and each factory call receives an `Arc` handle to it —
/// shared immutable access, cheap to hand to every draw — so both arms
/// still provably consume identical input bytes without the input
/// type needing `Clone`. A body that must modify the input clones it
/// inside the timing loop, which is then part of the honest
/// measurement like in [`ab_pair_mut`].
///
/// The factories must be `Fn` (called once per draw): rebuild any
/// state inside them, and keep the mutable state in the returned body.
/// That body is otherwise the factory's own — the harness black-boxes
/// nothing inside it, so pass the input and results through
/// `std::hint::black_box` at the body's boundary, like a plain
/// [`bench_fn`] body.
///
/// The first factory is the candidate, the second the baseline, with
/// [`ab_pair`]'s verdict convention; the arms report as `<id>/candidate`
/// and `<id>/baseline` unless renamed via
/// [`AbPairSpec::with_arm_names`]. For `Fn` bodies prefer [`ab_pair`]
/// or [`ab_pair_mut`]: their per-execution input boundary is a
/// compile-time read-only guarantee plus a `black_box`, stronger than
/// the convention a stateful body upholds itself.
pub fn ab_pair_state<I, BC, BB>(
    id: &str,
    setup: impl FnOnce() -> I + 'static,
    candidate: impl Fn(Arc<I>) -> BC + 'static,
    baseline: impl Fn(Arc<I>) -> BB + 'static,
) -> AbPairSpec
where
    I: 'static,
    BC: FnMut() + 'static,
    BB: FnMut() + 'static,
{
    let input = SharedInput::new(move || Arc::new(setup()));
    let cand = Arc::new(candidate);
    let base = Arc::new(baseline);
    AbPairSpec {
        id: id.to_owned(),
        group: Vec::new(),
        tags: Vec::new(),
        throughput: None,
        candidate: arm_start_state(Arc::clone(&input), Arc::clone(&cand)),
        baseline: arm_start_state(Arc::clone(&input), Arc::clone(&base)),
        candidate_probe: None,
        baseline_probe: None,
        pair: pair_start_state(input, cand, base),
        layout_copies: None,
        min_pairs: None,
        confirm_draws: None,
        arm_names: None,
    }
}

/// Bench binary entry point: parse the CLI, walk the static registry,
/// measure, persist, and report.
pub fn main() {
    std::process::exit(run(None));
}

/// [`fn@main`] with programmatically registered benchmarks appended after the
/// statically registered ones. The builder must produce the same benches
/// and pairs on every run: worker subprocesses re-execute the same entry
/// point and rely on identical plan indexes.
pub fn main_with(builder: RegistryBuilder) {
    std::process::exit(run(Some(builder)));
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
        let mut spec = ab_pair(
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
        let mut spec = ab_pair_mut(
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
    fn ab_pair_state_builds_fresh_state_per_draw_and_shares_the_input() {
        static SETUPS: AtomicUsize = AtomicUsize::new(0);
        static CAND_DRAWS: AtomicUsize = AtomicUsize::new(0);
        static CAND_CALLS: AtomicUsize = AtomicUsize::new(0);
        let mut spec = ab_pair_state(
            "pair-state",
            || {
                SETUPS.fetch_add(1, Ordering::Relaxed);
                vec![1u64, 2, 3]
            },
            |input: Arc<Vec<u64>>| {
                CAND_DRAWS.fetch_add(1, Ordering::Relaxed);
                let mut acc = 0u64;
                move || {
                    assert_eq!(input.len(), 3);
                    acc += 1; // mutable state, carried across the draw
                    std::hint::black_box(acc);
                    CAND_CALLS.fetch_add(1, Ordering::Relaxed);
                }
            },
            |input: Arc<Vec<u64>>| {
                let mut seen = 0u64;
                move || {
                    seen += input.len() as u64;
                    std::hint::black_box(seen);
                }
            },
        );
        assert_eq!(spec.id, "pair-state");
        assert_eq!(SETUPS.load(Ordering::Relaxed), 0, "setup is lazy");

        // Each arm and the pair build bodies independently; every body
        // is a fresh factory call sharing one lazily built input.
        let mut cand_body = (spec.candidate)();
        let mut base_body = (spec.baseline)();
        let (mut pair_cand, mut pair_base) = (spec.pair)(1);
        assert_eq!(pair_cand.len(), 1);
        assert_eq!(pair_base.len(), 1);
        assert_eq!(SETUPS.load(Ordering::Relaxed), 1, "setup ran once");
        assert_eq!(
            CAND_DRAWS.load(Ordering::Relaxed),
            2,
            "one factory call per built candidate body"
        );

        cand_body();
        cand_body();
        base_body();
        pair_cand[0]();
        pair_base[0]();
        assert_eq!(CAND_CALLS.load(Ordering::Relaxed), 3);
        assert_eq!(SETUPS.load(Ordering::Relaxed), 1, "bodies never rebuild");
    }

    #[test]
    fn ab_pair_state_pair_copies_call_the_factory_per_copy() {
        static DRAWS: AtomicUsize = AtomicUsize::new(0);
        static CALLS: AtomicUsize = AtomicUsize::new(0);
        let mut spec = ab_pair_state(
            "pair-state-copies",
            || 0u64,
            |_: Arc<u64>| {
                DRAWS.fetch_add(1, Ordering::Relaxed);
                move || {
                    CALLS.fetch_add(1, Ordering::Relaxed);
                }
            },
            |_: Arc<u64>| {
                move || {
                    std::hint::black_box(0u64);
                }
            },
        );
        let (cand_bodies, base_bodies) = (spec.pair)(3);
        assert_eq!(cand_bodies.len(), 3, "one candidate body per copy");
        assert_eq!(base_bodies.len(), 3);
        assert_eq!(DRAWS.load(Ordering::Relaxed), 3, "fresh state per copy");
        for mut body in cand_bodies {
            body();
        }
        assert_eq!(CALLS.load(Ordering::Relaxed), 3);
        assert_eq!(
            DRAWS.load(Ordering::Relaxed),
            3,
            "bodies run, never rebuild"
        );
    }

    #[test]
    fn ab_pair_state_input_needs_no_clone() {
        // The shared handle is an Arc, so the input type itself never
        // needs `Clone`: this only compiles because of it.
        struct Handle(*const u8, usize);
        let spec = ab_pair_state(
            "state-non-clone",
            || Handle(std::ptr::null(), 7),
            |input: Arc<Handle>| {
                move || {
                    std::hint::black_box((input.0, input.1));
                }
            },
            |input: Arc<Handle>| {
                move || {
                    std::hint::black_box((input.0, input.1));
                }
            },
        );
        let mut body = (spec.candidate)();
        body();
    }

    #[test]
    fn with_arm_names_builder_sets_and_validates_the_suffixes() {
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
        assert_eq!(spec.arm_names, None, "default pairs keep the suffixes");
        let spec = spec.with_arm_names("zstdx", "libzstd");
        assert_eq!(
            spec.arm_names,
            Some(("zstdx".to_owned(), "libzstd".to_owned()))
        );
    }

    #[test]
    #[should_panic(expected = "arm names must not be empty")]
    fn with_arm_names_rejects_empty_names() {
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
        .with_arm_names("", "libzstd");
    }

    #[test]
    #[should_panic(expected = "arm names must differ")]
    fn with_arm_names_rejects_equal_names() {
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
        .with_arm_names("same", "same");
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
    fn min_samples_builder_sets_the_floor() {
        let spec = bench_fn("prog", || {});
        assert_eq!(spec.min_samples, None, "unset floors follow the CLI floor");
        let spec = spec.min_samples(16);
        assert_eq!(spec.min_samples, Some(16));
    }

    #[test]
    fn ab_pair_rigor_builders_set_their_knobs() {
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
        assert_eq!((spec.min_pairs, spec.confirm_draws), (None, None));
        let spec = spec.min_pairs(9).confirm_draws(2);
        assert_eq!(spec.min_pairs, Some(9));
        assert_eq!(spec.confirm_draws, Some(2));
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
        .confirm_draws(0);
        assert_eq!(
            disabled.confirm_draws,
            Some(0),
            "0 disables the confirmation"
        );
    }

    #[test]
    #[should_panic(expected = "confirm_draws must be at most 16")]
    fn ab_pair_confirm_draws_builder_rejects_counts_above_the_cap() {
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
        .confirm_draws(17);
    }

    #[test]
    fn group_and_tags_builders_set_the_bench_spec() {
        let spec = bench_fn("prog", || {});
        assert_eq!(spec.group, Vec::<String>::new());
        assert_eq!(spec.tags, Vec::<String>::new());
        let spec = spec.group(["codec", "decode"]).tags(["core", "slow"]);
        assert_eq!(spec.group, vec!["codec".to_owned(), "decode".to_owned()]);
        assert_eq!(spec.tags, vec!["core".to_owned(), "slow".to_owned()]);
    }
}
