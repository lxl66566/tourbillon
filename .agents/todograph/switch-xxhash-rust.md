---
id: switch-xxhash-rust
description: "Replace twox-hash with xxhash-rust (divan#101 rationale: faster, lower MSRV); pin outputs with official XXH3-128 reference vectors."
status: done
priority: 2
type: task
assignee: lane-xxhash
created_at: 2026-12-01T15:28:41.3864922Z
updated_at: 2026-12-01T15:30:44.6349373Z
done_at: 2026-12-01T15:30:44.6349373Z
---
In flight (lane-xxhash). Fingerprints/bench keys/config hashes switch to xxhash-rust; reference-vector tests pin algorithm output. Equivalence with twox-hash outputs is recorded, not a hard gate: 0.1.0 is unreleased, invalidating local history is acceptable.