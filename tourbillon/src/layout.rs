//! K-address arm duplication for A/B pairs (DESIGN sections 5.3 and
//! 5.5).
//!
//! A component of the two bodies' placement is fixed at link time —
//! loop alignment, instruction-cache sets, predictor aliasing — so it
//! reproduces in every process of one binary: interleaving cancels
//! drift, and a fresh process redraws only the page-granular image
//! base, never the intra-image address relationship of the two arms. A
//! duplicated pair samples that component by compiling each arm into
//! [`MAX_LAYOUT_COPIES`] physically distinct code copies and measuring
//! pair `i` at copy `i % copies` of both arms. Each copy carries a
//! K-scaled inline padding block (never executed), so the copies' code
//! sizes differ per index and the address relationship between the two
//! arms' measured copies varies across the sweep; copies of a uniform
//! size would sit at one fixed stride and keep the two arms' relative
//! geometry constant at every copy, sampling absolute placement only.
//!
//! The copies are monomorphizations of [`body_copy`]/[`body_copy_mut`]
//! over a const copy index: LLVM inlines the concrete arm closure into
//! every instantiation, so each copy is a complete, separately addressed
//! body. The never-taken branch to the copy-specific cold marker keeps
//! the instantiations' code distinct, so identical-code folding cannot
//! merge the copies back into one address (verified by disassembly on
//! the example suite: K distinct `body_copy::<k>` symbols, each
//! containing the inlined body). Stateful arms ([`body_copy_state`])
//! monomorphize over the concrete factory-built closure the same way,
//! with one fresh factory build per copy.

use std::{hint::black_box, sync::Arc};

use crate::{Body, SharedInput};

/// Maximum number of layout copies one pair arm can request. The copies
/// are compile-time instantiations, so the cap is a constant; each copy
/// is one more physically distinct body per arm in the binary.
pub const MAX_LAYOUT_COPIES: usize = 8;

// The copy_dispatch!/copy_padding! arms are enumerated by hand; the assertion makes a raised cap a
// compile error instead of a runtime panic.
const _: () = assert!(MAX_LAYOUT_COPIES == 8);

/// Internal environment key selecting the layout copy a spawned worker
/// serves (DESIGN section 5.3): the redraw spawn sites set it to one
/// copy index, so a worker process serves that copy of a duplicated arm.
/// The `__TOURBILLON_` prefix is reserved for the harness and rejected
/// by `--worker-env`. Unset, malformed, or out of range: the plain,
/// unduplicated body.
pub(crate) const ARM_COPY_KEY: &str = "__TOURBILLON_ARM_COPY";

/// Copy index requested through [`ARM_COPY_KEY`]: `None` when the key
/// is unset, malformed, or out of range (the plain body), `Some(k)` for
/// copy `k`.
pub(crate) fn arm_copy_from_env() -> Option<usize> {
    arm_copy_from(std::env::var(ARM_COPY_KEY).ok())
}

/// Parse one copy request; `None` (unset, malformed, or out of range)
/// names the plain body, any index below [`MAX_LAYOUT_COPIES`] names
/// that copy. Valid indexes are derived from the copy count at the
/// spawn sites, so an out-of-range value is external input (a user
/// exporting the internal key): it degrades to the plain body instead
/// of panicking in the dispatch.
fn arm_copy_from(raw: Option<String>) -> Option<usize> {
    raw.and_then(|raw| {
        let k: usize = raw.parse().ok()?;
        (k < MAX_LAYOUT_COPIES).then_some(k)
    })
}

/// Expand `$body` under each const copy index `0..MAX_LAYOUT_COPIES`,
/// selected by the runtime index `$k`: arm `$idx` binds a
/// `const $idx: usize`, so `$body` can instantiate
/// `body_copy::<$idx>` as a distinct monomorphization per arm.
macro_rules! copy_dispatch {
    ($k:expr, | $idx:ident | $body:expr) => {
        match $k {
            0 => {
                const $idx: usize = 0;
                $body
            },
            1 => {
                const $idx: usize = 1;
                $body
            },
            2 => {
                const $idx: usize = 2;
                $body
            },
            3 => {
                const $idx: usize = 3;
                $body
            },
            4 => {
                const $idx: usize = 4;
                $body
            },
            5 => {
                const $idx: usize = 5;
                $body
            },
            6 => {
                const $idx: usize = 6;
                $body
            },
            7 => {
                const $idx: usize = 7;
                $body
            },
            _ => panic!(
                "layout copy index above {}",
                $crate::layout::MAX_LAYOUT_COPIES
            ),
        }
    };
}
pub(crate) use copy_dispatch;

/// Byte length of copy `K`'s inline padding (a const fn, so the array
/// length may scale with the const generic index).
/// Byte length of one inline padding block; `pad_len` is the module
/// constant the padding below repeats per copy index.
const PAD_BLOCK: usize = 16;

/// Copy-specific cold callee keeping the copies' code distinct (see the
/// [module docs](self)); never runs.
#[cold]
#[inline(never)]
fn copy_marker<const K: usize>() -> ! {
    panic!("layout copy {K} marker must never run")
}

/// One inline 16-byte padding block of a copy's never-taken branch
/// (see `copy_padding`).
macro_rules! padding_block {
    () => {{
        let mut block = [0u8; PAD_BLOCK];
        black_box(&mut block);
    }};
}

/// Per-copy alignment padding (module docs): expands to `k` inline
/// 16-byte blocks, so the copy's never-taken branch — and with it the
/// copy's code size — grows with the copy index. Matching the const
/// generic index folds to one arm per monomorphization, exactly like
/// `copy_dispatch`; indexes at or above the maximum pad nothing.
macro_rules! copy_padding {
    ($k:expr) => {
        match $k {
            0 => {},
            1 => {
                padding_block!();
            },
            2 => {
                padding_block!();
                padding_block!();
            },
            3 => {
                padding_block!();
                padding_block!();
                padding_block!();
            },
            4 => {
                padding_block!();
                padding_block!();
                padding_block!();
                padding_block!();
            },
            5 => {
                padding_block!();
                padding_block!();
                padding_block!();
                padding_block!();
                padding_block!();
            },
            6 => {
                padding_block!();
                padding_block!();
                padding_block!();
                padding_block!();
                padding_block!();
                padding_block!();
            },
            7 => {
                padding_block!();
                padding_block!();
                padding_block!();
                padding_block!();
                padding_block!();
                padding_block!();
                padding_block!();
            },
            _ => {},
        }
    };
}

/// One physically distinct copy of a read-only arm body: the concrete
/// closure inlines into this monomorphization, and the never-taken
/// marker branch keeps the copy's code (and so its address) unique.
/// The per-copy padding in the same branch grows the copy's code size
/// with its index, varying the address distance to the other arm's
/// copy of the same index (see the [module docs](self)).
#[inline(never)]
pub(crate) fn body_copy<const K: usize, I, F>(f: &F, x: &I)
where
    I: 'static,
    F: Fn(&I) + 'static,
{
    f(black_box(x));
    if black_box(false) {
        copy_padding!(K);
        copy_marker::<K>();
    }
}

/// One physically distinct copy of an in-place-mutating arm body (the
/// `ab_pair_mut` form): the input arrives by value, like the plain arm
/// body. Carries the same per-copy padding as [`body_copy`].
#[inline(never)]
pub(crate) fn body_copy_mut<const K: usize, I, F>(f: &F, x: I)
where
    I: 'static,
    F: Fn(I) + 'static,
{
    f(black_box(x));
    if black_box(false) {
        copy_padding!(K);
        copy_marker::<K>();
    }
}

/// One per-copy body of a read-only arm: joins the shared input lazily
/// and borrows it per execution, mirroring the plain arm body.
pub(crate) fn ref_copy_body<const K: usize, I, F>(input: Arc<SharedInput<I>>, f: Arc<F>) -> Body
where
    I: 'static,
    F: Fn(&I) + 'static,
{
    Box::new(move || body_copy::<K, I, F>(&f, input.get_ref()))
}

/// All `copies` per-copy bodies of a read-only arm, in copy order.
pub(crate) fn ref_copy_bodies<I, F>(
    input: &Arc<SharedInput<I>>,
    f: &Arc<F>,
    copies: usize,
) -> Vec<Body>
where
    I: 'static,
    F: Fn(&I) + 'static,
{
    let mut bodies = Vec::with_capacity(copies);
    for k in 0..copies {
        copy_dispatch!(k, |K| {
            bodies.push(ref_copy_body::<K, I, F>(Arc::clone(input), Arc::clone(f)));
        });
    }
    bodies
}

/// One per-copy body of an in-place-mutating arm: joins the shared
/// input lazily and clones it per execution, mirroring the plain arm
/// body of the `ab_pair_mut` form.
pub(crate) fn mut_copy_body<const K: usize, I, F>(input: Arc<SharedInput<I>>, f: Arc<F>) -> Body
where
    I: Clone + 'static,
    F: Fn(I) + 'static,
{
    Box::new(move || body_copy_mut::<K, I, F>(&f, input.get()))
}

/// All `copies` per-copy bodies of an in-place-mutating arm, in copy
/// order.
pub(crate) fn mut_copy_bodies<I, F>(
    input: &Arc<SharedInput<I>>,
    f: &Arc<F>,
    copies: usize,
) -> Vec<Body>
where
    I: Clone + 'static,
    F: Fn(I) + 'static,
{
    let mut bodies = Vec::with_capacity(copies);
    for k in 0..copies {
        copy_dispatch!(k, |K| {
            bodies.push(mut_copy_body::<K, I, F>(Arc::clone(input), Arc::clone(f)));
        });
    }
    bodies
}

/// One physically distinct copy of a stateful arm body
/// (`crate::ab_pair_state`): the concrete `FnMut` closure inlines into
/// this monomorphization exactly like the `Fn`-arm copies above, so
/// each copy is a complete, separately addressed body — and the state
/// is fresh per copy, one factory build each.
#[inline(never)]
pub(crate) fn body_copy_state<const K: usize, B: FnMut()>(f: &mut B) {
    f();
    if black_box(false) {
        copy_padding!(K);
        copy_marker::<K>();
    }
}

/// One per-copy body of a stateful arm: wraps one factory-built body so
/// copy `K` runs through its own monomorphization.
pub(crate) fn state_copy_body<const K: usize, B: FnMut() + 'static>(mut body: B) -> Body {
    Box::new(move || body_copy_state::<K, B>(&mut body))
}

/// All `copies` per-copy bodies of a stateful arm, in copy order: each
/// copy is one fresh factory call, so every copy body starts from fresh
/// state.
pub(crate) fn state_copy_bodies<I, F, B>(
    input: &Arc<SharedInput<Arc<I>>>,
    f: &Arc<F>,
    copies: usize,
) -> Vec<Body>
where
    I: 'static,
    F: Fn(Arc<I>) -> B + 'static,
    B: FnMut() + 'static,
{
    let mut bodies = Vec::with_capacity(copies);
    for k in 0..copies {
        copy_dispatch!(k, |K| {
            bodies.push(state_copy_body::<K, B>(f(input.get())));
        });
    }
    bodies
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_copy_requests_parse_and_absent_means_plain() {
        assert_eq!(arm_copy_from(None), None, "unset key requests no copy");
        assert_eq!(arm_copy_from(Some("0".to_owned())), Some(0));
        assert_eq!(arm_copy_from(Some("7".to_owned())), Some(7));
        // Malformed values degrade to the plain body instead of failing
        // the run.
        assert_eq!(arm_copy_from(Some("x".to_owned())), None);
        assert_eq!(arm_copy_from(Some(String::new())), None);
        assert_eq!(arm_copy_from(Some("-1".to_owned())), None);
        // Out-of-range indexes (a user exporting the internal key)
        // degrade the same way instead of panicking in the dispatch.
        assert_eq!(arm_copy_from(Some("8".to_owned())), None);
        assert_eq!(arm_copy_from(Some("9".to_owned())), None);
        // The worker process of a plain (unduplicated) draw runs with the
        // key unset in its own environment.
        assert_eq!(arm_copy_from_env(), None);
    }

    #[test]
    fn copy_bodies_vary_the_relative_geometry_across_copies() {
        // The sweep must sample the two arms' relative geometry, their
        // address distance included: without the per-copy padding the
        // copies sit at one fixed stride and the distance stays
        // constant, so every measured pair would share one link-time
        // relationship and the sweep would move absolute addresses
        // only. Two distinct closures stand in for the two arms; the
        // deltas are the address distances between their copy
        // monomorphizations, computed from function pointers.
        fn copy_addr<const K: usize, F: Fn(&u64) + 'static>(_: &F) -> usize {
            body_copy::<K, u64, F> as *const () as usize
        }
        let candidate = |x: &u64| {
            black_box(x.wrapping_add(1));
        };
        let baseline = |x: &u64| {
            black_box(x.wrapping_sub(1));
        };
        let mut deltas = [0usize; MAX_LAYOUT_COPIES];
        for (k, slot) in deltas.iter_mut().enumerate() {
            *slot = copy_dispatch!(k, |K| {
                copy_addr::<K, _>(&baseline).wrapping_sub(copy_addr::<K, _>(&candidate))
            });
        }
        let distinct = deltas.iter().collect::<std::collections::HashSet<_>>();
        assert!(
            distinct.len() >= 2,
            "every copy shares one relative geometry: {deltas:?}"
        );
    }

    #[test]
    fn copy_bodies_run_the_arm_once_per_call_and_setup_once() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        static SETUPS: AtomicUsize = AtomicUsize::new(0);
        static CALLS: AtomicUsize = AtomicUsize::new(0);
        let spec = crate::ab_pair(
            "copies",
            || {
                SETUPS.fetch_add(1, Ordering::Relaxed);
                vec![1u64, 2, 3]
            },
            |input: &Vec<u64>| {
                assert_eq!(input.len(), 3);
                CALLS.fetch_add(1, Ordering::Relaxed);
            },
            |input: &Vec<u64>| {
                black_box(input);
            },
        );
        let (cand_bodies, base_bodies) = (spec.pair)(4);
        assert_eq!(cand_bodies.len(), 4, "one candidate body per copy");
        assert_eq!(base_bodies.len(), 4, "one baseline body per copy");
        assert_eq!(SETUPS.load(Ordering::Relaxed), 1, "setup ran once");
        // Each copy body runs the same arm closure: two calls per copy
        // body make eight candidate executions.
        let before = CALLS.load(Ordering::Relaxed);
        for mut body in cand_bodies {
            body();
            body();
        }
        assert_eq!(CALLS.load(Ordering::Relaxed) - before, 8);
        assert_eq!(SETUPS.load(Ordering::Relaxed), 1, "setup stays once");
    }

    #[test]
    fn mut_copy_bodies_clone_the_shared_input_per_call() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        static CALLS: AtomicUsize = AtomicUsize::new(0);
        let spec = crate::ab_pair_mut(
            "copies-mut",
            || vec![3u64, 1, 2],
            |mut data: Vec<u64>| {
                data.sort_unstable();
                CALLS.fetch_add(1, Ordering::Relaxed);
                black_box(data);
            },
            |mut data: Vec<u64>| {
                data.sort_unstable();
                black_box(data);
            },
        );
        let (cand_bodies, _) = (spec.pair)(2);
        assert_eq!(cand_bodies.len(), 2);
        let before = CALLS.load(Ordering::Relaxed);
        for mut body in cand_bodies {
            body();
        }
        assert_eq!(CALLS.load(Ordering::Relaxed) - before, 2);
    }
}
