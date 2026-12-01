---
id: by-ref-input-passing
description: "general by-ref input passing for shared-input benches and ab_pair arms: setup builds once, bodies receive &I, zero cloning"
status: done
priority: 1
type: task
deps: [ab-cross-implementation]
assignee: lane-byref
created_at: 2026-12-01T18:13:50.426262388Z
updated_at: 2026-12-01T18:19:34.026087085Z
done_at: 2026-12-01T18:19:34.026087085Z
---
Raised by the zstdx consumer after porting its cross-implementation codec suite onto `ab_pair` (zstdx vs libzstd on 32 MiB corpus payloads).

# Problem

Every shared-input mechanism today passes the input **by value per execution, cloned inside the timing loop**: `bench_with_setup` clones per call, `ab_pair` clones per execution into each arm. For read-only workloads (decode, encode, hash, parse) this injects three measurement artifacts:

1. **Cost bias**: measured = work + clone, and for pair verdicts the clone is injected symmetrically on both arms, pulling the ratio toward 1.0. A real 40% gap between two arms whose inputs cost as much to clone as the bodies cost to run reads as `unchanged`.
2. **Bandwidth/cache interference**: for bandwidth-bound bodies the clone traffic competes with the workload for the same memory bandwidth, and the clone warms the input into cache, making genuinely cold-input cells unmeasurable. This artifact survives any attempt to subtract clone time: it is not additive.
3. **Allocator noise**: a `Vec` clone walks the allocator on every execution; for micro-scale bodies the allocator becomes part of the measured object.

The current zstdx workaround is hand-rolled: shared inputs are `Copy` handles into static corpus data (`&'static [u8]` through `LazyLock`), which makes the clone free but is per-consumer boilerplate, defeats the setup API, and only works for data that can live in a static.

# Direction (implementer's call on exact names/API)

Make by-ref input passing a general mechanism across the shared-input APIs, not an `ab_pair`-only special case: `bench_with_setup` deserves the same mode. A `ab_pair_ref(id, setup, candidate, baseline)` where the routines are `Fn(&I)` (setup builds once, arms receive a reference, zero cloning) also promotes the "arms must not modify the input" rule from a documented convention to a compile-time guarantee — `&I` cannot be written through. Decide and document what `I` must satisfy (likely nothing beyond `'static` since nothing is cloned), how the input is kept alive (the SharedInput cell already holds one built value), and how the black_box boundary applies to a reference (black_box the reference itself).

Design questions worth settling explicitly in the commit/skills:
- Whether the by-value forms stay as-is (yes expected: in-place-mutating bodies like sorts genuinely need a fresh clone per execution and the clone is then part of the honest measurement).
- Whether an input-type-level distinction or a separate function family is the right surface (additive-only: tourbillon 0.2.0 is on crates.io, no breaking changes).
- The consumer migration: zstdx replaces its `Copy`-handle workaround with the new by-ref API (tracked in the zstdx repo's todograph, `tourbillon-micro-byref-migration`).

# Notes

- The by-value forms' docs should cross-reference the by-ref forms so users pick by input mutability, not by accident.
- Update README/skills/DESIGN together with the code per repo conventions.
