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
//! pair `i` at copy `i % copies` of both arms.
//!
//! The copies are monomorphizations of [`body_copy`]/[`body_copy_mut`]
//! over a const copy index: LLVM inlines the concrete arm closure into
//! every instantiation, so each copy is a complete, separately addressed
//! body. The never-taken branch to the copy-specific cold marker keeps
//! the instantiations' code distinct, so identical-code folding cannot
//! merge the copies back into one address (verified by disassembly on
//! the example suite: K distinct `body_copy::<k>` symbols, each
//! containing the inlined body).

use std::{hint::black_box, sync::Arc};

use crate::{Body, SharedInput};

/// Maximum number of layout copies one pair arm can request. The copies
/// are compile-time instantiations, so the cap is a constant; each copy
/// is one more physically distinct body per arm in the binary.
pub const MAX_LAYOUT_COPIES: usize = 8;

/// Internal environment key selecting the layout copy a spawned worker
/// serves (DESIGN section 5.3): the redraw spawn sites set it to one
/// copy index, so a worker process serves that copy of a duplicated arm.
/// The `__TOURBILLON_` prefix cannot collide with a sane
/// `--worker-env` key. Unset (or malformed): the plain, unduplicated
/// body.
pub(crate) const ARM_COPY_KEY: &str = "__TOURBILLON_ARM_COPY";

/// Copy index requested through [`ARM_COPY_KEY`]: `None` when the key
/// is unset or malformed (the plain body), `Some(k)` for copy `k`.
pub(crate) fn arm_copy_from_env() -> Option<usize> {
    arm_copy_from(std::env::var(ARM_COPY_KEY).ok())
}

/// Parse one copy request; `None` (malformed or unset) names the plain
/// body, any parsed index names that copy. An index above the pair's
/// copy count would panic in the dispatch; spawn sites derive it from
/// the same count, so the panic marks a harness bug, never user input.
fn arm_copy_from(raw: Option<String>) -> Option<usize> {
    raw.and_then(|raw| raw.parse().ok())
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

/// Copy-specific cold callee keeping the copies' code distinct (see the
/// [module docs](self)); never runs.
#[cold]
#[inline(never)]
fn copy_marker<const K: usize>() -> ! {
    panic!("layout copy {K} marker must never run")
}

/// One physically distinct copy of a read-only arm body: the concrete
/// closure inlines into this monomorphization, and the never-taken
/// marker branch keeps the copy's code (and so its address) unique.
#[inline(never)]
pub(crate) fn body_copy<const K: usize, I, F>(f: &F, x: &I)
where
    I: 'static,
    F: Fn(&I) + 'static,
{
    f(black_box(x));
    if black_box(false) {
        copy_marker::<K>();
    }
}

/// One physically distinct copy of an in-place-mutating arm body (the
/// `ab_pair_mut` form): the input arrives by value, like the plain arm
/// body.
#[inline(never)]
pub(crate) fn body_copy_mut<const K: usize, I, F>(f: &F, x: I)
where
    I: 'static,
    F: Fn(I) + 'static,
{
    f(black_box(x));
    if black_box(false) {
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
        // The worker process of a plain (unduplicated) draw runs with the
        // key unset in its own environment.
        assert_eq!(arm_copy_from_env(), None);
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
