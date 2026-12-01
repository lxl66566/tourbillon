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

#[tourbillon::bench(bytes = 4096)]
fn with_bytes() {}

#[tourbillon::bench(elements = 1024)]
fn with_elements() {}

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
        "with_elements",
        "renamed",
        "takes_value/10",
        "takes_value/100",
        "generic/i32",
        "generic/u64",
        "counted",
        "arg_probe/7",
        "sort/insertion",
        "sort/nested/leaf",
    ] {
        assert!(ids.contains(&expected), "missing `{expected}` in {ids:?}");
    }
    assert_eq!(ids.len(), 12);
}

#[test]
fn throughput_attributes_attach_to_entries() {
    assert_eq!(find("plain").throughput, None);
    assert_eq!(find("with_bytes").throughput, Some(Throughput::Bytes(4096)));
    assert_eq!(
        find("with_elements").throughput,
        Some(Throughput::Elements(1024))
    );
    assert_eq!(
        find("with_bytes").meta().throughput,
        Some(Throughput::Bytes(4096))
    );
}

#[test]
fn groups_compose_from_nested_bench_group() {
    assert_eq!(find("plain").group, Vec::<String>::new());
    assert_eq!(find("sort/insertion").group, vec!["sort".to_owned()]);
    let leaf = find("sort/nested/leaf");
    assert_eq!(leaf.group, vec!["sort".to_owned(), "nested".to_owned()]);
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
