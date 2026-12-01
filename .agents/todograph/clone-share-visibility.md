---
id: clone-share-visibility
description: "surface the per-iteration clone-share of shared inputs on by-value benches: a row annotation and JSON field, no semantic change"
status: done
priority: 1
type: task
assignee: lane-cloneshare
created_at: 2026-12-01T18:13:50.430235095Z
updated_at: 2026-12-01T18:22:47.607347948Z
done_at: 2026-12-01T18:22:47.607347948Z
---
Raised by the zstdx consumer (same session as by-ref input passing). For in-place-mutating bodies (sorts, compress-in-place) the per-execution clone stays inside the timing loop by design: the body needs a fresh input each execution, so the clone is part of the honest measurement. But the harness today reports nothing about how much of a measured iteration that clone is, so a bench author cannot tell a clean cell from a clone-dominated one without profiling.

# Direction

Measurement honesty, not subtraction: the harness measures the clone cost of the shared input once per bench (one untimed setup-built input, timed clone, existing measurement machinery), computes the clone's share of the per-iteration estimate, and surfaces it without changing any semantics:

- A note or annotation on the row when the share is significant (threshold pickable by the implementer, e.g. >=5% of the per-iteration estimate — but decide based on what the report can carry cleanly; if the report structure makes a per-row annotation awkward, a stderr/JSON field is acceptable).
- The share must land in the JSON document (schema-additive) so CI can catch a bench whose clone share crept up.
- Applies to `bench_with_setup` and the by-value `ab_pair` arms. By-ref entries (see by-ref todo) read zero clone share by construction; they can report nothing or an explicit zero.
- Explicitly rejected: statistically subtracting clone time from the estimate. The clone's bandwidth/cache interference is not time-additive, and subtracting noise inflates the CI. The measurement stays work+clone; the annotation only informs.

# Acceptance

A test feeds a bench whose clone cost is a known large fraction of its body (e.g. body = a few ns on a MB-scale input) and asserts the annotation/JSON field appears with a sane share; a cheap-clone bench asserts no annotation. No verdict, estimate, or CI of any existing bench changes.
