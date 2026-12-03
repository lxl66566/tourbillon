//! Registry composition via the attribute macros: pre-main collection,
//! id composition, group paths from `bench_group` nesting, tag storage.
//!
//! Each integration-test binary owns its registry: the `#[bench]` items in
//! this file are collected by their pre-main constructors before the test
//! harness runs, so the tests below observe exactly these entries.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use tourbillon::{
    Throughput,
    registry::{self, RegistryEntry},
};

#[tourbillon::bench]
fn plain() {}

#[tourbillon::bench(min_samples = 32)]
fn floored() {}

#[tourbillon::bench(bytes = 4096)]
fn with_bytes() {}

#[tourbillon::bench(bytes_decimal = 1000)]
fn with_decimal_bytes() {}

#[tourbillon::bench(bits = 8000)]
fn with_bits() {}

#[tourbillon::bench(elements = 1024)]
fn with_elements() {}

#[tourbillon::bench(args = [2, 10], bytes = 4 * n)]
fn per_arg_bytes(n: u64) {
    std::hint::black_box(n + 1);
}

#[tourbillon::bench(types = [u32, u64], bytes = ::std::mem::size_of::<T>() as u64 * 4)]
fn per_type_bytes<T>() {
    std::hint::black_box(::std::mem::size_of::<T>());
}

#[tourbillon::bench(name = "renamed", tags = ["slow", "nightly"])]
fn named() {}

#[tourbillon::bench(args = [10, 100])]
fn takes_value(n: u64) {
    std::hint::black_box(n + 1);
}

#[tourbillon::bench(types = [i32, u64])]
fn generic<T: Default>() {
    std::hint::black_box(T::default());
}

#[tourbillon::bench]
fn counted() {
    COUNTER.fetch_add(1, Ordering::Relaxed);
}

#[tourbillon::bench(args = [7])]
fn arg_probe(n: u64) {
    ARG_SEEN.store(n, Ordering::SeqCst);
}

#[tourbillon::bench_group(name = "sort", tags = ["core"])]
mod sort {
    #[tourbillon::bench]
    fn insertion() {}

    #[tourbillon::bench_group(name = "nested")]
    mod deep {
        #[tourbillon::bench]
        fn leaf() {}
    }
}

#[tourbillon::bench_group(name = "shapes", bytes = 4096)]
mod shapes {
    #[tourbillon::bench]
    fn inherits() {}

    #[tourbillon::bench(bytes = 8)]
    fn overrides() {}

    #[tourbillon::bench(elements = 4)]
    fn overrides_unit() {}

    #[tourbillon::bench_group]
    mod r#type {
        #[tourbillon::bench]
        fn inner() {}
    }
}

#[tourbillon::bench_group]
mod r#match {
    #[tourbillon::bench]
    fn leaf() {}
}

#[tourbillon::bench_group(name = "outer", bits = 1)]
mod outer {
    #[tourbillon::bench]
    fn from_outer() {}

    #[tourbillon::bench_group(name = "inner", bits = 2)]
    mod inner {
        #[tourbillon::bench]
        fn from_inner() {}
    }
}

static COUNTER: AtomicUsize = AtomicUsize::new(0);
static ARG_SEEN: AtomicU64 = AtomicU64::new(0);

fn find(id: &str) -> &'static RegistryEntry {
    registry::entries()
        .find(|entry| entry.id == id)
        .unwrap_or_else(|| panic!("missing registry entry `{id}`"))
}

#[test]
fn registers_every_attribute_entry() {
    let ids: Vec<&str> = registry::entries().map(|entry| entry.id.as_str()).collect();
    for expected in [
        "plain",
        "with_bytes",
        "with_decimal_bytes",
        "with_bits",
        "with_elements",
        "per_arg_bytes/2",
        "per_arg_bytes/10",
        "per_type_bytes/u32",
        "per_type_bytes/u64",
        "renamed",
        "takes_value/10",
        "takes_value/100",
        "generic/i32",
        "generic/u64",
        "counted",
        "arg_probe/7",
        "sort/insertion",
        "sort/nested/leaf",
        "shapes/inherits",
        "shapes/overrides",
        "shapes/overrides_unit",
        "outer/from_outer",
        "outer/inner/from_inner",
        "match/leaf",
        "shapes/type/inner",
    ] {
        assert!(ids.contains(&expected), "missing `{expected}` in {ids:?}");
    }
    assert_eq!(ids.len(), 26);
}

#[test]
fn min_samples_option_attaches_to_the_entry() {
    // The `min_samples` attribute option reaches the registry entry as
    // the per-bench sample floor; entries without the option carry
    // `None` and follow the CLI floor only.
    assert_eq!(find("plain").min_samples, None);
    assert_eq!(find("floored").min_samples, Some(32));
}

#[test]
fn throughput_attributes_attach_to_entries() {
    assert_eq!(find("plain").throughput(), None);
    assert_eq!(
        find("with_bytes").throughput(),
        Some(Throughput::Bytes(4096))
    );
    assert_eq!(
        find("with_decimal_bytes").throughput(),
        Some(Throughput::BytesDecimal(1000))
    );
    assert_eq!(find("with_bits").throughput(), Some(Throughput::Bits(8000)));
    assert_eq!(
        find("with_elements").throughput(),
        Some(Throughput::Elements(1024))
    );
    assert_eq!(
        find("with_bytes").meta().throughput,
        Some(Throughput::Bytes(4096))
    );
}

#[test]
fn group_throughput_applies_and_the_bench_level_overrides() {
    // The group's declaration covers every contained bench.
    assert_eq!(
        find("shapes/inherits").throughput(),
        Some(Throughput::Bytes(4096))
    );
    // A bench-level declaration overrides the group's, unit included.
    assert_eq!(
        find("shapes/overrides").throughput(),
        Some(Throughput::Bytes(8))
    );
    assert_eq!(
        find("shapes/overrides_unit").throughput(),
        Some(Throughput::Elements(4))
    );
    // Among nested groups the innermost wins; benches outside stay
    // untouched.
    assert_eq!(
        find("outer/from_outer").throughput(),
        Some(Throughput::Bits(1))
    );
    assert_eq!(
        find("outer/inner/from_inner").throughput(),
        Some(Throughput::Bits(2))
    );
    assert_eq!(find("sort/insertion").throughput(), None);
}

#[test]
fn throughput_reads_are_stable_across_repeats() {
    // The thunk evaluates at most once per process per entry; repeated
    // reads return the cached value. Evaluation is deferred past
    // composition (a worker process builds the plan without forcing
    // every entry's `args` value), so this accessor is the only
    // evaluation path.
    for _ in 0..3 {
        assert_eq!(
            find("per_arg_bytes/2").throughput(),
            Some(Throughput::Bytes(8))
        );
    }
    assert_eq!(
        find("per_arg_bytes/2").meta().throughput,
        Some(Throughput::Bytes(8))
    );
}

#[test]
fn per_arg_throughput_evaluates_per_value() {
    // The expression references the arg parameter and is evaluated per
    // entry against the same lazily built value the entry runs with.
    assert_eq!(
        find("per_arg_bytes/2").throughput(),
        Some(Throughput::Bytes(8))
    );
    assert_eq!(
        find("per_arg_bytes/10").throughput(),
        Some(Throughput::Bytes(40))
    );
}

#[test]
fn per_type_throughput_substitutes_the_type() {
    assert_eq!(
        find("per_type_bytes/u32").throughput(),
        Some(Throughput::Bytes(16))
    );
    assert_eq!(
        find("per_type_bytes/u64").throughput(),
        Some(Throughput::Bytes(32))
    );
}

#[test]
fn groups_compose_from_nested_bench_group() {
    assert_eq!(find("plain").group, Vec::<String>::new());
    assert_eq!(find("sort/insertion").group, vec!["sort".to_owned()]);
    let leaf = find("sort/nested/leaf");
    assert_eq!(leaf.group, vec!["sort".to_owned(), "nested".to_owned()]);
    // Raw-identifier modules group like any other: the display name
    // strips the `r#` prefix while the registered module path keeps
    // it, matching what `module_path!()` prints inside the module.
    assert_eq!(find("match/leaf").group, vec!["match".to_owned()]);
    assert_eq!(find("shapes/type/inner").group, vec![
        "shapes".to_owned(),
        "type".to_owned()
    ]);
}

#[test]
fn tags_merge_group_and_bench_tags() {
    assert_eq!(find("plain").tags, [] as [String; 0]);
    assert_eq!(find("renamed").tags, vec![
        "slow".to_owned(),
        "nightly".to_owned()
    ]);
    assert_eq!(find("sort/insertion").tags, vec!["core".to_owned()]);
    assert_eq!(find("sort/nested/leaf").tags, vec!["core".to_owned()]);
}

#[test]
fn tags_reach_the_meta() {
    // The meta carries the merged tags of bench and enclosing groups,
    // like the registry entry does.
    assert_eq!(find("renamed").meta().tags, vec![
        "slow".to_owned(),
        "nightly".to_owned()
    ]);
    assert_eq!(find("sort/nested/leaf").meta().tags, vec![
        "core".to_owned()
    ]);
}

#[test]
fn entries_are_sorted_by_registration_index() {
    let indexes: Vec<usize> = registry::entries().map(|entry| entry.index).collect();
    let mut sorted = indexes.clone();
    sorted.sort_unstable();
    assert_eq!(
        indexes, sorted,
        "entries must iterate in registration order"
    );
}

#[test]
fn runner_executes_the_body_once_per_call() {
    let mut runner = find("counted").runner();
    runner();
    runner();
    assert_eq!(COUNTER.load(Ordering::Relaxed), 2);
}

#[test]
fn args_entry_passes_the_instantiated_value() {
    let mut runner = find("arg_probe/7").runner();
    runner();
    assert_eq!(ARG_SEEN.load(Ordering::SeqCst), 7);
}
