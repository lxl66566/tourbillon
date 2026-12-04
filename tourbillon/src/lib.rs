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

use std::{
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use layout::copy_dispatch;

#[doc(hidden)]
pub mod __private;
// The documented surface is `types`, `error`, and the top-level
// registration functions; the remaining modules are internal machinery.
// `engine` and `registry` stay `pub` (doc-hidden): the engine's worker
// protocol and the registry's composition are the white-box surface the
// harness's own integration tests read.
pub(crate) mod cli;
#[doc(hidden)]
pub mod engine;
pub mod error;
pub(crate) mod history;
pub(crate) mod json;
pub(crate) mod layout;
#[doc(hidden)]
pub mod registry;
pub(crate) mod report;
pub mod types;

pub use tourbillon_macros::{bench, bench_group, main};

// Macro-generated code reaches the runtime through absolute
// `::tourbillon` paths, which do not resolve from inside the crate
// itself; the alias makes the attribute macros usable in the crate's
// own unit tests (the registry plan tests exercise an attribute
// `args` entry's clone probe there).
#[cfg(test)]
extern crate self as tourbillon;

mod environment;
mod stdio;
mod workspace;

use workspace::{git_annotation, workspace_root};

/// Hidden argv marker dispatching a subprocess of this binary into
/// worker mode: the parent passes the plan index of the bench to serve
/// as the next argument. The parent/child protocol is owned by the
/// engine; this crate only dispatches.
#[doc(hidden)]
pub use crate::engine::WORKER_ARG;
use crate::types::Settleable;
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
type StartBody = Box<dyn FnOnce() -> Body>;
/// Start thunk of an A/B pair: builds both arms' bodies for a sweep of
/// `copies` layout addresses (one body per arm when the pair runs
/// unduplicated). The argument is the pair's resolved copy count, so
/// registration stays independent of the CLI default. Callable more
/// than once: the dispatch probes one body per arm before deciding
/// the sweep, then materializes the sweep it will measure.
type StartPair = Box<dyn FnMut(usize) -> (Vec<Body>, Vec<Body>)>;

/// One programmatically registered benchmark, produced by [`bench_fn`] or
/// [`bench_with_setup`] and consumed by [`main_with`].
pub struct BenchSpec {
    /// Canonical bench id (`group/.../name` for attribute benches; a
    /// programmatic id is the caller's own composition, never rebuilt
    /// from `group`).
    pub id: String,
    /// Group path; set through the [`BenchSpec::group`] builder.
    group: Vec<String>,
    /// Tags listed by `--list`, carried in the JSON run document, and
    /// matched by `tag:` patterns (filter, `--skip`, `--rerun`).
    tags: Vec<String>,
    /// Optional per-iteration work volume for throughput reporting.
    pub throughput: Option<Throughput>,
    runner: Box<dyn FnOnce() -> Body>,
    /// Clone probe of a cloning shared-input entry (DESIGN section 4.4):
    /// the start thunk joins the built input, and one call of the
    /// returned body performs exactly one clone (and drop) of it. `None`
    /// for every other entry, by-ref shared input included.
    clone_probe: Option<StartBody>,
    /// Per-bench sample floor: keeps the sampling loop running past a
    /// misleadingly tight CI on a multimodal body (see
    /// [`BenchSpec::min_samples`]).
    min_samples: Option<usize>,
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
    /// precision rule may stop the sampling loop. A workload whose draws
    /// can land in distinct modes (bimodal channels, allocator warm-up)
    /// otherwise stops on whichever mode the first draws hit — that mode
    /// is itself stable, so 4-8 samples meet the precision target and
    /// the loop ends with a misleadingly tight CI before the other modes
    /// are ever sampled. The floor keeps the loop sampling toward them;
    /// it costs wall time on every well-behaved run, so raising it above
    /// the CLI's default floor is the author's opt-in. The floor only
    /// raises the effective floor: 0 leaves it at the CLI's value, so
    /// disabling entirely is the CLI's `--min-samples 0`. Combines with
    /// the CLI `--min-samples` floor by maximum, and rides the binary
    /// fingerprint: changing it rebuilds and re-fingerprints the binary,
    /// so no `config_hash` churn. The cap is not floored — the loop
    /// still exits `imprecise` when the budget runs out under the floor.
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
        min_samples: None,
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
    /// the two solo arm benches (`<id>/candidate`, `<id>/baseline`, or
    /// the pair's custom arm names) plus the interleaved pair
    /// measurement reported under `id`.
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
/// both arms and of the interleaved pair measurement; identity knobs are
/// chain methods like on [`BenchSpec`].
pub struct AbPairSpec {
    /// Canonical pair id; the arms report as `<id>/candidate` and
    /// `<id>/baseline`, or `<id>/<name>` under
    /// [`AbPairSpec::with_arm_names`].
    pub id: String,
    /// Group path of the pair and both arms; set through the
    /// [`AbPairSpec::group`] builder.
    group: Vec<String>,
    /// Tags of the pair and both arms; set through the [`AbPairSpec::tags`]
    /// builder.
    tags: Vec<String>,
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
    /// Explicit floor on collected pairs: keeps the pair loop sampling
    /// past a misleadingly tight CI on a multimodal body (see
    /// [`AbPairSpec::min_pairs`]).
    min_pairs: Option<usize>,
    /// Explicit confirmation-draw count of this pair (see
    /// [`AbPairSpec::confirm_draws`]).
    confirm_draws: Option<usize>,
    /// Custom arm id suffixes (see [`AbPairSpec::with_arm_names`]).
    arm_names: Option<(String, String)>,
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
    /// stopping rules may stop the pair loop. A pair whose draws can
    /// land in distinct modes of a multimodal body otherwise settles a
    /// verdict on whichever mode the first pairs hit — that mode is
    /// stable, so 4-8 pairs meet the CI rules and the loop ends without
    /// the other mode ever sampled. The floor keeps the loop pairing
    /// toward the other modes; it scales the pair's cost linearly and
    /// buys evidence, never a guaranteed mode hit, so it is the
    /// author's opt-in. Combines with the CLI `--min-samples` floor by
    /// maximum and rides the binary fingerprint. The cap is not
    /// floored — the loop still exits `inconclusive (cap)` when the
    /// budget runs out under the floor.
    #[must_use]
    pub fn min_pairs(mut self, pairs: usize) -> Self {
        self.min_pairs = Some(pairs);
        self
    }

    /// Set the number of confirmation draws settling this pair's change
    /// verdict (`0` disables): overrides the `--confirm-draws` flag and
    /// the cost-adaptive default (which skips the redraw on a
    /// cheap-and-micro pair). A skipped adaptive confirmation is
    /// annotated as such in the outcome; an explicit `0` here is the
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

/// [`main`] with programmatically registered benchmarks appended after the
/// statically registered ones. The builder must produce the same benches
/// and pairs on every run: worker subprocesses re-execute the same entry
/// point and rely on identical plan indexes.
pub fn main_with(builder: RegistryBuilder) {
    std::process::exit(run(Some(builder)));
}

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
    /// Explicit floor on collected pairs (see [`AbPairSpec::min_pairs`]).
    min_pairs: Option<usize>,
    /// Explicit confirmation-draw count (see [`AbPairSpec::confirm_draws`]).
    confirm_draws: Option<usize>,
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

/// Run document metadata (DESIGN 7.2): the same best-effort annotations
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

/// Report a fatal error and produce exit code 2 (DESIGN section 9).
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

    // Run-start environment census (DESIGN section 3.1): one warning line
    // per unstable CPU frequency policy, once per run, on stderr; the
    // warnings also persist with the run (meta.json, run document).
    let env_warnings = environment::collect();
    for warning in &env_warnings {
        eprintln!("warning: {warning}");
    }

    let resolution_ns = engine::measure_resolution(cli.timer);
    let cfg = run_measure_config(cli, resolution_ns);
    // The cache key hashes the knobs the user requested (DESIGN section
    // 6.2): the effective slice raised on a coarse clock is measured
    // machine state — like `timer_resolution_ns` itself, re-measuring
    // the clock must not invalidate cached results. The effective
    // values persist with the run (meta.json, run document) instead.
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

    // Comparison target (DESIGN section 6.6), resolved before the loop so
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
    // A/B pairs (DESIGN section 5.5): every selected pair measures fresh,
    // interleaved in this process, regardless of `--compare` — the pair
    // ratio is its own question (arm vs arm), independent of the
    // build-vs-build comparison, and cached arm results never stand in
    // for it. The pair record goes to the run document only: the arms
    // persist their solo results like any bench, and the ratio itself is
    // meaningless to resume (always re-measured).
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

    // Run-end bookkeeping (DESIGN sections 6.3-6.5): the session end is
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

/// Resume-and-compare identity of the current run: the measurement-knob
/// hash plus the optional tracked-environment hash. Both gate resume; a
/// differing knob hash also annotates the compare rows, a differing
/// tracked-env hash warns at pairing time.
#[derive(Clone, Copy)]
struct RunIdentity {
    config: history::ConfigHash,
    env: Option<history::EnvHash>,
}

/// Values of the `--track-env` keys in this process's environment, keyed
/// and sorted. A key that is not set records `None` — the recorded
/// document shows the unset key, and absence hashes apart from an empty
/// value. Non-UTF-8 values are recorded lossily; env keys steering a
/// bench grid are configuration strings.
fn tracked_env_values(keys: &[String]) -> std::collections::BTreeMap<String, Option<String>> {
    keys.iter()
        .map(|key| {
            (
                key.clone(),
                std::env::var_os(key).map(|value| value.to_string_lossy().into_owned()),
            )
        })
        .collect()
}

/// Whether a stored result's tracked-env hash matches the current run's.
/// A run that tracks no keys imposes no environment constraint, so it
/// resumes from and compares against every record; a tracking run
/// matches only records measured under the same tracked values — older
/// records carry `None` and re-measure once, which is the opt-in.
fn env_hash_matches(stored: Option<history::EnvHash>, current: Option<history::EnvHash>) -> bool {
    current.is_none_or(|current| stored == Some(current))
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

/// Resolved comparison target: the stored baseline run — fingerprint,
/// cached executable, recorded plan — that the run's benches pair
/// against.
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
    /// baseline plan. When the baseline recorded no plan at all (a
    /// missing or unreadable `meta.json`), the candidate's own index
    /// is returned as a positional guess: the worker `hello` handshake
    /// names the bench each side serves, so a plan disagreement aborts
    /// the pairing and downgrades to the loaded comparison instead of
    /// mispairing two bodies — the guess can never pair wrong work.
    /// A recorded plan that does not list `id` stays `None`, so an
    /// edited plan falls back loudly instead of silently guessing.
    fn base_index(&self, id: &str, cand_index: usize) -> Option<usize> {
        if self.bench_ids.is_empty() {
            return Some(cand_index);
        }
        self.bench_ids.iter().position(|bench| bench == id)
    }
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

/// Resolve the run's comparison target from whichever flag named a
/// baseline: `--compare-bin <path>` (an arbitrary binary by path) or
/// `--compare <fp-prefix|latest>` (a stored run). `Ok(None)` measures
/// solo — no flag, a cold-start `latest`, or a `--compare-bin` path with
/// no recorded run; `Err` is reported by the caller with exit 2.
fn resolve_comparison(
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

/// Resolve `--compare <fp-prefix|latest>` into a [`CompareTarget`]
/// (DESIGN section 6.6). Comparison needs the candidate's own identity,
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
        // `--no-replay` forces the loaded comparison (DESIGN section 6.6):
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
fn compare_label(cli: &cli::Cli) -> &str {
    cli.compare
        .as_deref()
        .or(cli.compare_bin.as_deref())
        .unwrap_or("")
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
        false,
        cfg,
        || live().map(|(drawn, _)| engine::ConfirmDraw::from(&drawn)),
    );
    Ok(Some(comparison))
}

/// The A/B pair section of one run: every selected pair measures fresh,
/// interleaved in this process, regardless of `--compare` — the pair ratio is its own question
/// (arm vs arm), independent of the build-vs-build comparison, and cached arm results never stand
/// in for it. The pair record goes to the run document only: the arms persist their solo results
/// like any bench, and the ratio itself is meaningless to resume (always re-measured). Pairs are
/// whole-suite-budget items like benches: once the `--max-suite-time` cap fires, a not-yet-started
/// pair is skipped and named, because its fresh interleaved measurement is exactly the kind of work
/// the budget bounds.
///
/// Rigor resolution per pair, in the established ownership order — the
/// pair's explicit spec knob, an explicit CLI flag, then the default:
///
/// - Layout copies: the requested count at every cost class (spec, flag, or
///   [`cli::DEFAULT_LAYOUT_COPIES`]). The pair engine's random-effects interval carries the
///   between-copy spread, so the sweep widens a tiny effect's interval honestly instead of
///   collapsing it into `inconclusive (placement)`, and a micro pair's sweep costs its sampling
///   floor alone.
/// - Confirmation draws: the spec count, the flag, else 1 — skipped on a cheap-and-micro pair
///   ([`engine::pair_is_micro`]), where the redraw's fixed ceremony (worker spawns, priming) would
///   dominate the measurement. The skip is recorded in the outcome
///   (`Confirmation::SkippedForCost`), never silent.
/// - Sample budget: a cheap-and-micro pair samples each arm at the scaled budget
///   ([`engine::micro_sample_iters`]): one sample lasts about a [`engine::MICRO_SAMPLE_DIVISOR`]-th
///   of the slice, never under the clock's thousand-tick floor, because the full-slice probe
///   over-delivers precision on a micro body and the loop's cost is its sampling time. Any other
///   pair samples at its full probe count.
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
        // Effective pair floor: an explicit `--min-samples` value raised
        // by the pair's own opt-in (which rides the binary fingerprint).
        // The CLI default solo floor resolves inside measure_config and
        // stops at the solo loop: the pair path keeps its own stop
        // semantics, so only a flag the user passed reaches it.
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
        let (draws, confirm_skipped_for_cost) =
            confirm_draws_resolution(confirm_draws, cli.confirm_draws, micro);
        // The redraw runs at the first draw's scaled counts through
        // `redraw_pair`'s explicit iteration arguments, so its samples
        // land at the same budget without re-probing.
        settle_outcome(
            &mut outcome,
            &meta.id,
            first_cost_ns,
            copies,
            draws,
            confirm_skipped_for_cost,
            &pair_cfg,
            || {
                let pad_len = Some(layout_pad.next_pad_len());
                redraw_pair(
                    &candidate, &baseline, copies, cand_iters, base_iters, &pair_cfg, pad_len,
                )
                .map(|drawn| engine::ConfirmDraw::from(&drawn))
            },
        );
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
/// the cost-adaptive default (1, skipped on a cheap-and-micro pair).
/// Returns the draw count and whether the adaptive default — not the
/// caller — skipped the confirmation, which the outcome must annotate.
fn confirm_draws_resolution(pair: Option<usize>, cli: Option<usize>, micro: bool) -> (usize, bool) {
    if let Some(draws) = pair.or(cli) {
        return (draws, false);
    }
    if micro { (0, true) } else { (cli::DEFAULT_CONFIRM_DRAWS, false) }
}

/// One bench of the run (DESIGN sections 6.4-6.6): resume-or-measure,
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
    // never enters the config hash. The pair loop below builds its own
    // floor from the explicit flag and the bench opt-in: the CLI default
    // resolves for the solo loop only.
    let bench_min_samples = bench.min_samples;
    let cfg = bench_measure_config(cfg, bench.min_samples);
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
        && compare.is_some_and(|target| {
            target.exe.is_none() || target.base_index(&meta.id, meta.index).is_none()
        });
    let mut stored_result: Option<history::StoredResult> = None;
    // Resume (DESIGN section 6.4): a stored result under the same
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
    // Pairing (DESIGN sections 5-6.6): only benches with a stored
    // baseline result are compared; the others render as added rows.
    // A worker failure during sampling costs exactly one row's
    // comparison — a dash where the verdict would sit — never the
    // whole run (DESIGN section 12).
    let mut comparison = None;
    let mut baseline_iters = 0;
    if let (Some(target), Some(stored)) = (compare, baseline.as_ref()) {
        baseline_iters = stored.outcome.samples.iters;
        // Comparison pair-loop floor: an explicit `--min-samples` value
        // raised by the bench's own opt-in (the comparison samples the
        // same body). The CLI default solo floor resolves inside
        // measure_config and stops at the solo loop, so the pair path
        // keeps its own stop semantics.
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
    Ok(BenchRow {
        meta,
        outcome,
        comparison,
    })
}

/// Monotonic nanoseconds since `started`, saturating at `u64::MAX`.
fn elapsed_ns_since(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX)
}

/// Settle a change verdict against confirmation draws in fresh
/// processes, writing the settled verdict, the confirmation record,
/// and — when a redraw downgraded the verdict to `inconclusive` — the
/// `Unconfirmed` reason into `outcome`. The first-draw verdict stands
/// unless a redraw disagreed, which downgrades it to `inconclusive`. A
/// failed redraw keeps the single-draw verdict under a warning: the
/// failure is environmental. `draws` is the resolved confirmation-draw
/// count (0 disables); `confirm_skipped_for_cost` marks the
/// cost-adaptive skip of a cheap-and-micro pair, whose lower-rigor
/// verdict the outcome must name instead of recording a silent `None`
/// (an explicit `--confirm-draws 0` is the caller's choice and stays
/// unannotated).
fn settle_outcome<O: Settleable>(
    outcome: &mut O,
    id: &str,
    first_cost_ns: u64,
    copies: usize,
    draws: usize,
    confirm_skipped_for_cost: bool,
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
        redraw,
    ) else {
        if confirm_skipped_for_cost && matches!(verdict, Verdict::Improved | Verdict::Regressed) {
            let (_, confirmation_slot, _) = outcome.settle_slots();
            *confirmation_slot = Some(Confirmation::SkippedForCost);
        }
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

/// Comparison table rows (DESIGN section 5): both-sided rows with their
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

/// Run-state discovery, done once per run: the running executable and
/// its fingerprint, the workspace root, and the history store. Warnings
/// only — a broken history or an unfingerprintable executable never
/// fails the run; it degrades to stateless, without resume or
/// persistence. The same root opens the history store and annotates the
/// run's git facts, so any discovery warning prints once.
fn discover_run_state() -> (
    Option<std::path::PathBuf>,
    Option<history::Fingerprint>,
    std::path::PathBuf,
    Option<history::History>,
) {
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
    let ws_root = workspace_root();
    let history = match history::open(Some(ws_root.clone())) {
        Ok(history) => Some(history),
        Err(err) => {
            eprintln!("warning: history unavailable: {err}");
            None
        },
    };
    (exe, fp, ws_root, history)
}

/// The run's `meta.json` record at run start: session bookkeeping, the measurement knobs and
/// environment census, the full plan, and the tracked-environment identity. Annotations
/// are best-effort and never part of any key; the toolchain is not
/// observable without spawning a compiler, so it is left null rather
/// than guessed.
fn run_start_meta(
    fp: history::Fingerprint,
    plan_ids: &[String],
    cfg: &MeasureConfig,
    env_warnings: &[String],
    tracked_env: &std::collections::BTreeMap<String, Option<String>>,
    ws_root: &std::path::Path,
    session_start: SystemTime,
) -> history::RunMeta {
    history::RunMeta {
        fingerprint: fp,
        harness_version: env!("CARGO_PKG_VERSION").to_owned(),
        toolchain: None,
        argv: redacted_argv(),
        session_start: unix_secs(session_start),
        session_end: None,
        session_start_ns: unix_nanos(session_start),
        session_end_ns: None,
        bench_ids: plan_ids.to_vec(),
        timer: cfg.timer,
        timer_resolution_ns: cfg.timer_resolution_ns,
        effective_slice_ns: cfg.slice_ns,
        environment_warnings: env_warnings.to_vec(),
        cached_rows: None,
        tracked_env: tracked_env.clone(),
        git: git_annotation(ws_root),
    }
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

/// The recorded argv with `--worker-env` values redacted: both `meta.json`
/// and the `--json` run document are informational records that may carry
/// worker-environment secrets, so the keys stay (they name the knob under
/// test) and the values go.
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

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::types::Timer;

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
        // Explicit knobs (pair spec, then CLI flag) always win and are
        // never marked as an adaptive skip; only an unset pair on a
        // cheap-and-micro classification resolves to the skipped
        // default.
        assert_eq!(confirm_draws_resolution(Some(0), Some(2), true), (0, false));
        assert_eq!(confirm_draws_resolution(Some(3), None, true), (3, false));
        assert_eq!(confirm_draws_resolution(None, Some(2), true), (2, false));
        assert_eq!(confirm_draws_resolution(None, Some(0), true), (0, false));
        assert_eq!(confirm_draws_resolution(None, None, true), (0, true));
        assert_eq!(confirm_draws_resolution(None, None, false), (1, false));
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
    fn group_and_tags_builders_set_the_bench_spec() {
        let spec = bench_fn("prog", || {});
        assert_eq!(spec.group, Vec::<String>::new());
        assert_eq!(spec.tags, Vec::<String>::new());
        let spec = spec.group(["codec", "decode"]).tags(["core", "slow"]);
        assert_eq!(spec.group, vec!["codec".to_owned(), "decode".to_owned()]);
        assert_eq!(spec.tags, vec!["core".to_owned(), "slow".to_owned()]);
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
    fn env_hash_matches_only_under_tracking() {
        let h = history::EnvHash(0x1234);
        // An untracked run imposes no constraint: every record resumes.
        assert!(env_hash_matches(None, None));
        assert!(env_hash_matches(Some(h), None));
        // A tracking run matches only records with the same tracked
        // values; pre-tracking records (`None`) re-measure once.
        assert!(env_hash_matches(Some(h), Some(h)));
        assert!(!env_hash_matches(None, Some(h)));
        assert!(!env_hash_matches(Some(h), Some(history::EnvHash(0x5678))));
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
