//! Example benchmark suite; doubles as the public API example.
//!
//! Build and run with `cargo bench` (the `[[bench]] harness = false`
//! stanza in `Cargo.toml` points here). These benches cover the time
//! scales the harness targets: nanoseconds (`popcount`), microseconds
//! (`sum_u64s`), milliseconds (`sort/random_100k`), plus `args`,
//! `types`, `bench_group`, programmatic registration, and A/B pairs in
//! both shared-input modes (read-only bodies borrow the input,
//! in-place-mutating bodies receive a fresh clone per execution) and the
//! stateful-arm mode (per-draw factories build fresh state per
//! measurement).
//!
//! Bench bodies must be deterministic: comparison pairs this binary
//! against cached baselines, and fair pairing assumes identical work
//! (DESIGN section 5.4).

use std::{
    hint::black_box,
    sync::{Arc, LazyLock},
};

#[tourbillon::bench]
fn popcount() {
    black_box(black_box(0xdead_beef_u64).count_ones());
}

#[tourbillon::bench(bytes = 8192 * 8)]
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
    // loop, the body borrows the input per execution (read-only bodies
    // take a reference; nothing is cloned inside the timing loop).
    let programmatic = tourbillon::RegistryBuilder::new()
        .bench(
            tourbillon::bench_with_setup(
                "setup_sum",
                || (0..65_536u32).map(u64::from).collect::<Vec<u64>>(),
                |data: &Vec<u64>| {
                    black_box(data.iter().sum::<u64>());
                },
            )
            .throughput(tourbillon::Throughput::Elements(65_536)),
        )
        // A/B pair of two implementations of the same read-only workload
        // (`sum`'s loop vs the iterator sum): routines take a reference
        // to one shared input, so the clone cost never enters the
        // measured ratio. The pair runs in every invocation of
        // `cargo bench`; the arms also measure and cache as ordinary
        // benches.
        .ab_pair(tourbillon::ab_pair(
            "sum_styles",
            || (0..8192u64).map(|i| i * 2 / 3).collect::<Vec<u64>>(),
            |data: &Vec<u64>| {
                let mut acc = 0u64;
                for &x in data {
                    acc = acc.wrapping_add(x);
                }
                black_box(acc);
            },
            |data: &Vec<u64>| {
                black_box(data.iter().sum::<u64>());
            },
        ))
        // A/B pair of two in-place sorts: the bodies modify their input,
        // so they opt into the cloning form (`ab_pair_mut`) and receive a
        // fresh clone per execution — the clone is part of the honest
        // measurement, symmetric on both arms.
        .ab_pair(tourbillon::ab_pair_mut(
            "sort_styles",
            || {
                let mut x = 0x1234_5678_u32;
                (0..20_000)
                    .map(|_| {
                        x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                        x
                    })
                    .collect::<Vec<u32>>()
            },
            |mut data: Vec<u32>| {
                data.sort_unstable();
                black_box(data);
            },
            |mut data: Vec<u32>| {
                heapsort(&mut data);
                black_box(data);
            },
        ))
        // A/B pair with stateful arms: both routines count set bits, but
        // each keeps mutable state across a draw's iterations (a reused
        // output buffer, a reused accumulator) — the shape the `Fn` pair
        // contracts cannot express, so the arms are per-draw factories
        // that build fresh state for every measurement. The custom arm
        // names make the ids read `sum_styles_state/buffered` and
        // `sum_styles_state/accumulated`; the first routine keeps the
        // candidate role.
        .ab_pair(
            tourbillon::ab_pair_state(
                "sum_styles_state",
                || (0..8192u64).map(|i| i * 2 / 3).collect::<Vec<u64>>(),
                |data: Arc<Vec<u64>>| {
                    let mut out: Vec<u32> = Vec::with_capacity(data.len());
                    move || {
                        out.clear();
                        out.extend(data.iter().map(|x| x.count_ones()));
                        black_box(&out);
                    }
                },
                |data: Arc<Vec<u64>>| {
                    let mut total = 0u32;
                    move || {
                        total = total.wrapping_add(data.iter().map(|x| x.count_ones()).sum());
                        black_box(total);
                    }
                },
            )
            .with_arm_names("buffered", "accumulated"),
        );
    tourbillon::main_with(programmatic);
}

/// Hand-rolled heapsort: a genuinely different in-place sort for the
/// `sort_styles` pair.
fn heapsort<T: Ord>(v: &mut [T]) {
    let len = v.len();
    for start in (0..len / 2).rev() {
        sift_down(v, start, len);
    }
    for end in (1..len).rev() {
        v.swap(0, end);
        sift_down(v, 0, end);
    }
}

fn sift_down<T: Ord>(v: &mut [T], root: usize, len: usize) {
    let mut root = root;
    loop {
        let child = 2 * root + 1;
        if child >= len {
            return;
        }
        let mut swap = root;
        if v[swap] < v[child] {
            swap = child;
        }
        if child + 1 < len && v[swap] < v[child + 1] {
            swap = child + 1;
        }
        if swap == root {
            return;
        }
        v.swap(root, swap);
        root = swap;
    }
}
