//! Static benchmark registry collected by pre-main constructors
//! (DESIGN section 10).
//!
//! Generated `#[used]` statics are pushed onto atomic linked lists by
//! constructors in the platform init section (`.CRT$XCU` on windows-msvc,
//! `__mod_init_func` on Mach-O, `.init_array` on other unix). Unrecognized
//! targets fail compilation from the registration macros in
//! [`crate::__private`].

use std::sync::OnceLock;

use crate::{
    __private::{ProbeBody, bench_raws, group_raws},
    types::{BenchMeta, Throughput},
};

/// One collected benchmark.
#[derive(Debug, Clone)]
pub struct RegistryEntry {
    /// Canonical bench id (`group/subgroup/.../function[/arg|/type]`).
    pub id: String,
    /// Group path derived from `#[bench_group]` nesting.
    pub group: Vec<String>,
    /// Tags declared on the bench and its enclosing groups; listed by
    /// `--list`, carried in the JSON run document, and matched by
    /// `tag:` patterns (filter, `--skip`, `--rerun`).
    pub tags: Vec<String>,
    /// Deferred per-iteration work volume thunk (private: read it
    /// through [`throughput`](RegistryEntry::throughput) or
    /// [`throughput_thunk`]). An `args` bench's expression may
    /// reference the entry's lazily built value, so evaluating thunks at
    /// registry composition would build every entry's argument values in
    /// every process — worker subprocesses included — before any bench
    /// is selected. The plan defers evaluation to the measured benches.
    throughput: Option<fn() -> Throughput>,
    /// Cache of `throughput`'s evaluation: the expression runs at most
    /// once per process per entry, so side-effecting declarations cannot
    /// re-run per read. A bench-level declaration overrides its group's,
    /// and the resolved group thunk applies to every contained bench
    /// without its own.
    throughput_cache: OnceLock<Throughput>,
    /// Per-bench sample floor (the `min_samples` attribute option): see
    /// `BenchSpec::min_samples` for the semantics.
    pub min_samples: Option<usize>,
    /// Clone probe of an `args` entry (private: read it through
    /// [`clone_probe`](RegistryEntry::clone_probe)): one call builds a
    /// body performing exactly one clone (and drop) of the entry's
    /// lazily built value, mirroring the per-execution clone the timed
    /// entry performs. `None` on every entry that clones nothing per
    /// execution, so the run reports no clone share for it.
    clone_probe: Option<fn() -> ProbeBody>,
    /// Erased entry point; one call performs one execution of the bench
    /// body.
    ///
    /// Calling convention: `f(run)` executes the bench body once and invokes
    /// `run` exactly once per body execution. The dispatch passes a
    /// per-iteration hook (a no-op in v1), keeping the erased shape uniform
    /// across attribute-generated and programmatic entries. Generated `args`
    /// entries build the argument value once (lazily, on first use), clone
    /// it per execution, and wrap both the cloned input and the bench result
    /// in `black_box` at the boundary; the entry's clone probe mirrors that
    /// per-execution clone so the run can report its share.
    pub f: fn(&mut dyn FnMut()),
    /// Registration order within the binary.
    pub index: usize,
}

impl RegistryEntry {
    /// Shared identity consumed by the engine and the reports.
    #[must_use]
    pub fn meta(&self) -> BenchMeta {
        BenchMeta {
            id: self.id.clone(),
            group: self.group.clone(),
            tags: self.tags.clone(),
            index: self.index,
            throughput: self.throughput(),
        }
    }

    /// Per-iteration work volume, evaluated at most once per process
    /// on first use (see the field docs); `None` when the bench declares
    /// no throughput.
    #[must_use]
    pub fn throughput(&self) -> Option<Throughput> {
        self.throughput
            .map(|thunk| *self.throughput_cache.get_or_init(thunk))
    }

    /// The deferred thunk itself, for the dispatch layer's post-selection
    /// materialization (see `lib::plan`): keeps the evaluation off the
    /// composition path so unselected entries never build their `args`
    /// values.
    #[must_use]
    pub(crate) fn throughput_thunk(&self) -> Option<fn() -> Throughput> {
        self.throughput
    }

    /// Per-iteration body runner: one call performs one execution of the
    /// bench body. Entry-level state (`args` values) is built lazily inside
    /// the entry, so starting a runner needs no separate setup step.
    pub fn runner(&self) -> Box<dyn FnMut() + 'static> {
        let f = self.f;
        Box::new(move || f(&mut || ()))
    }

    /// The entry's clone-probe thunk, for the dispatch layer's plan
    /// construction: `args` entries carry one, every other entry `None`.
    #[must_use]
    pub(crate) fn clone_probe(&self) -> Option<fn() -> ProbeBody> {
        self.clone_probe
    }
}

/// Process-wide registry façade; the concrete state lives in the
/// constructor-built statics of [`crate::__private`].
pub struct Registry;

static GLOBAL: Registry = Registry;

impl Registry {
    /// The process-wide registry singleton.
    #[must_use]
    pub fn global() -> &'static Registry {
        &GLOBAL
    }

    /// Iterate the statically registered entries in registration order;
    /// see the free [`entries`] for the composition and programmatic
    /// entries' absence.
    pub fn entries(&self) -> impl Iterator<Item = &'static RegistryEntry> {
        entries()
    }
}

/// Iterate the statically registered entries in registration order:
/// the attribute macros' pre-main collection only. Programmatic
/// `RegistryBuilder` specs never appear here — `main_with` consumes the
/// builder into its own plan before the first call, and worker
/// subprocesses re-execute the same builder to reproduce the plan
/// indexes.
///
/// Group paths are composed from the collected `#[bench_group]` statics by
/// module-path matching, so nesting composes without attribute rewriting.
/// The composition runs once on the first call and is cached for the
/// process.
pub fn entries() -> impl Iterator<Item = &'static RegistryEntry> {
    static COMPOSED: OnceLock<Vec<RegistryEntry>> = OnceLock::new();
    COMPOSED.get_or_init(compose).iter()
}

/// Build the public entries: one per collected bench, with group path, tags,
/// and canonical id derived from the enclosing `#[bench_group]` statics.
fn compose() -> Vec<RegistryEntry> {
    let groups = group_raws();
    let mut entries: Vec<RegistryEntry> = bench_raws()
        .into_iter()
        .map(|bench| {
            // Enclosing groups, outermost first.
            let mut matched: Vec<&_> = groups
                .iter()
                .filter(|group| is_ancestor(group.module_path, bench.raw.module_path))
                .collect();
            matched.sort_by_key(|group| group.module_path.len());

            let group: Vec<String> = matched.iter().map(|g| g.name.to_owned()).collect();
            let tags: Vec<String> = matched
                .iter()
                .flat_map(|g| g.tags.iter())
                .chain(bench.raw.tags.iter())
                .map(|tag| (*tag).to_owned())
                .collect();
            let id = if group.is_empty() {
                bench.raw.name.to_owned()
            } else {
                format!("{}/{}", group.join("/"), bench.raw.name)
            };
            // Throughput: the bench's own declaration wins over the
            // innermost enclosing group's. The thunk stays deferred —
            // not evaluated here — so composing the registry builds no
            // entry's `args` value; the dispatch layer evaluates the
            // selected benches' thunks, and `throughput()` caches.
            let throughput = bench
                .raw
                .throughput
                .or(matched.last().and_then(|g| g.throughput));
            RegistryEntry {
                id,
                group,
                tags,
                throughput,
                throughput_cache: OnceLock::new(),
                min_samples: bench.raw.min_samples,
                clone_probe: bench.raw.clone_probe,
                f: bench.raw.f,
                index: bench.index,
            }
        })
        .collect();
    entries.sort_by_key(|entry| entry.index);
    entries
}

/// Whether `group_path` names `bench_path` itself or an ancestor module.
fn is_ancestor(group_path: &str, bench_path: &str) -> bool {
    bench_path == group_path
        || bench_path
            .strip_prefix(group_path)
            .is_some_and(|rest| rest.starts_with("::"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ancestor_matching_respects_module_boundaries() {
        assert!(is_ancestor("crate::sort", "crate::sort"));
        assert!(is_ancestor("crate::sort", "crate::sort::inner::f"));
        assert!(!is_ancestor("crate::sort", "crate::sorting::f"));
        assert!(!is_ancestor("crate::sort::inner", "crate::sort::f"));
    }
}
