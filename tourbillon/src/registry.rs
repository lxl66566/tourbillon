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
    __private::{bench_raws, group_raws},
    types::{BenchMeta, Throughput},
};

/// One collected benchmark.
#[derive(Debug, Clone)]
pub struct RegistryEntry {
    /// Canonical bench id (`group/subgroup/.../function[/arg|/type]`).
    pub id: String,
    /// Group path derived from `#[bench_group]` nesting.
    pub group: Vec<String>,
    /// Tags declared on the bench and its enclosing groups; stored, reserved
    /// for filtering, no CLI effect in v1.
    pub tags: Vec<String>,
    /// Optional per-iteration work volume for throughput reporting.
    /// Attribute-declared expressions are evaluated once at registry
    /// composition (per entry for `args`/`types` benches); a bench-level
    /// declaration overrides its group's.
    pub throughput: Option<Throughput>,
    /// Erased entry point; one call performs one execution of the bench
    /// body.
    ///
    /// Calling convention: `f(run)` executes the bench body once and invokes
    /// `run` exactly once per body execution. The dispatch passes a
    /// per-iteration hook (a no-op in v1), keeping the erased shape uniform
    /// across attribute-generated and programmatic entries. Generated `args`
    /// entries build the argument value once (lazily, on first use), clone
    /// it per execution, and wrap both the cloned input and the bench result
    /// in `black_box` at the boundary (DESIGN section 10).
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
            index: self.index,
            throughput: self.throughput,
        }
    }

    /// Per-iteration body runner: one call performs one execution of the
    /// bench body. Entry-level state (`args` values) is built lazily inside
    /// the entry, so starting a runner needs no separate setup step.
    pub fn runner(&self) -> Box<dyn FnMut() + 'static> {
        let f = self.f;
        Box::new(move || f(&mut || ()))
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

    /// Iterate all registered entries in registration order.
    pub fn entries(&self) -> impl Iterator<Item = &'static RegistryEntry> {
        entries()
    }
}

/// Iterate all registered entries in registration order.
///
/// Group paths are composed from the collected `#[bench_group]` statics by
/// module-path matching, so nesting composes without attribute rewriting.
/// The composition runs once on the first call and is cached for the
/// process; programmatic registration through `RegistryBuilder` is consumed
/// by `main_with` before the first call.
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
            // innermost enclosing group's; thunks run once here, so an
            // `args` expression referencing the entry's value is
            // evaluated exactly once per entry.
            let throughput = bench
                .raw
                .throughput
                .or(matched.last().and_then(|g| g.throughput))
                .map(|f| f());
            RegistryEntry {
                id,
                group,
                tags,
                throughput,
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
