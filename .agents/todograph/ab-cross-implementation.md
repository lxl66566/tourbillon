---
id: ab-cross-implementation
description: support interleaved A/B pairing of two different implementations (not just two builds of the same bench id)
status: done
priority: 1
type: task
deps: [compare-baseline-index-mispair]
assignee: lane-ab
created_at: 2026-12-01T17:34:46.343667944Z
updated_at: 2026-12-01T17:53:06.571503641Z
done_at: 2026-12-01T17:53:06.571503641Z
---
Raised by the zstdx consumer: tourbillon can only pair the same bench id across two builds of the same binary. The primary daily question of a codec benchmark is "library A vs library B on identical input" (zstdx vs libzstd), which no current mechanism expresses: `--compare` pairs builds, `--worker-env` pairs runtime configs of the same build, and putting both sides in one bench body measures them as one indivisible sample.

# What interleaved cross-implementation A/B needs

- Two arms (different implementations of the same workload) measured alternately in the same process, same seconds, so drift hits both sides and per-pair ratios cancel it — the same property the replay-interleave compare mode already delivers across processes.
- Per-arm iteration counts: asymmetric arms (microseconds vs seconds per call) need independent probe/slice scaling, unlike the current compare worker protocol which forces one shared `iters`.
- Verdict semantics equivalent to compare: ratio/percent, CI, noise threshold, exit 1 on regression. Which arm is "candidate" vs "baseline" needs an explicit convention.
- A registration shape that scales to a matrix without writing 2N closure pairs by hand (the zstdx suite is shape x level x size cells, each with a zstdx side and a libzstd side).
- History story: arms live inside one bench binary, so the fingerprint covers both sides and solo caching works unchanged; but cached-solo arm samples are session-stale and the interleaved ratio must be re-measured, like compare.

# Constraints

- Benching cross-implementation arms needs a dev-dependency on the other library, which is exactly what `bench_with_setup`/`bench_fn` can express today; the gap is the pairing/measurement layer, not registration of the two bodies.
- Fairness: both arms must consume identical input bytes (cheap for bulk buffers; clone-in-loop patterns must not leak into the faster arm).
- This is also a chance to fold the generic "interleaved paired measurement of two arbitrary callables" primitive into one place, instead of growing a second measurement engine beside `engine::compare`.

# Direction (implementer's call)

Whether this lands as an `arms` concept on the registry (one bench, N arms, solo mode reports the ratio), a programmatic `ab_pair(id_a, id_b)` API, or a `--ab` CLI mode that interleaves two already-registered benches, is open. API stability matters: v1 is on crates.io, so additive surface only. Validate against a real dual-implementation workload (e.g. two different hash/sort/compress implementations), not only synthetic closures. If a design question needs a human call, record a `decision` todo instead of guessing.
