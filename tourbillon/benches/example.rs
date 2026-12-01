//! Example benchmark suite; doubles as the public API example.
//!
//! Build and run with `cargo bench` (the `[[bench]] harness = false`
//! stanza in `Cargo.toml` points here). These benches cover the time
//! scales the harness targets: nanoseconds (`popcount`), microseconds
//! (`sum_u64s`), milliseconds (`sort/random_100k`), plus `args`,
//! `types`, `bench_group`, programmatic registration, and an A/B pair of
//! two implementations of one workload.
//!
//! Bench bodies must be deterministic: comparison pairs this binary
//! against cached baselines, and fair pairing assumes identical work
//! (DESIGN section 5.4).

use std::{hint::black_box, sync::LazyLock};

#[tourbillon::bench]
fn popcount() {
    black_box(black_box(0xdead_beef_u64).count_ones());
}

#[tourbillon::bench]
fn sum_u64s() {
    static DATA: LazyLock<Vec<u64>> = LazyLock::new(|| (0..8192u64).map(|i| i * 2 / 3).collect());
    black_box(DATA.iter().sum::<u64>());
}

/// One registry entry per arg value; the value is built once (lazily)
/// and cloned per execution. The wrapping ops keep the loop real work:
/// LLVM folds a plain `(0..n).sum()` into a closed form.
#[tourbillon::bench(args = [100, 10_000])]
fn takes_n(n: u64) {
    let mut acc = 0u64;
    for i in 0..n {
        acc = acc.wrapping_mul(31).wrapping_add(i);
    }
    black_box(acc);
}

#[tourbillon::bench_group(name = "sort", tags = ["core"])]
mod sort {
    use super::*;

    #[tourbillon::bench]
    fn insertion() {
        let mut v: Vec<u32> = (0..64).rev().collect();
        for i in 1..v.len() {
            let mut j = i;
            while j > 0 && v[j - 1] > v[j] {
                v.swap(j - 1, j);
                j -= 1;
            }
        }
        black_box(v);
    }

    #[tourbillon::bench(tags = ["slow"])]
    fn random_100k() {
        // Fixed LCG values: deterministic input (fair pairing), but no
        // presorted pattern for pdqsort to shortcut, so the sort stays
        // millisecond-scale work.
        static DATA: LazyLock<Vec<u32>> = LazyLock::new(|| {
            let mut x = 0x1234_5678_u32;
            (0..100_000)
                .map(|_| {
                    x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    x
                })
                .collect()
        });
        let mut v = DATA.clone();
        v.sort_unstable();
        black_box(v);
    }
}

/// Generic monomorphization: one registry entry per listed type.
#[tourbillon::bench(types = [u32, u64])]
fn accumulate<T: Default + std::ops::Add<Output = T> + From<u8> + Copy>() {
    let mut acc = T::default();
    for i in 0..512u32 {
        acc = acc + T::from(u8::try_from(i % 256).expect("i % 256 is a u8"));
    }
    black_box(acc);
}

fn main() {
    // Programmatic registration: setup runs once outside the timing
    // loop, the body sums per execution.
    let programmatic = tourbillon::RegistryBuilder::new()
        .bench(tourbillon::bench_with_setup(
            "setup_sum",
            || (0..65_536u32).map(u64::from).collect::<Vec<u64>>(),
            |data: Vec<u64>| {
                black_box(data.iter().sum::<u64>());
            },
        ))
        // A/B pair of two implementations of the same workload: `sum`'s
        // loop vs the iterator sum, on one shared input. The pair runs in
        // every invocation of `cargo bench`; the arms also measure and
        // cache as ordinary benches.
        .ab_pair(tourbillon::ab_pair(
            "sum_styles",
            || (0..8192u64).map(|i| i * 2 / 3).collect::<Vec<u64>>(),
            |data: Vec<u64>| {
                let mut acc = 0u64;
                for &x in &data {
                    acc = acc.wrapping_add(x);
                }
                black_box(acc);
            },
            |data: Vec<u64>| {
                black_box(data.iter().sum::<u64>());
            },
        ));
    tourbillon::main_with(programmatic);
}
