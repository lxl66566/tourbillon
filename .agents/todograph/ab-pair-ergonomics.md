---
id: ab-pair-ergonomics
description: "ergonomic follow-ups for ab_pair: attribute sugar, custom arm names, --no-ab convenience flag"
status: done
priority: 2
type: task
assignee: lane-ab
created_at: 2026-12-01T17:53:05.686534493Z
updated_at: 2026-12-03T05:40:37.260662989Z
done_at: 2026-12-03T05:40:37.260662989Z
---
From the ab-cross-implementation landing (DESIGN section 5.5): the programmatic `ab_pair(id, setup, candidate, baseline)` covers the matrix case (dynamic grids cannot be attributes anyway), but attribute sugar could make static pairs ergonomic. Candidate shapes, all additive:

- `#[tourbillon::ab_pair(name = "...")]` over two named fns (macro rewrites into the programmatic form; needs a two-item pairing syntax Rust attributes do not directly offer, so likely a wrapper attribute on a module or an `#[tourbillon::pair_with = "..."]` companion marker on the second fn).
- Custom arm labels: today arms are always `<id>/candidate` and `<id>/baseline`; zstdx-style suites would read better as `<id>/zstdx` and `<id>/libzstd`. An `AbPairSpec` builder method (e.g. `with_arm_names(candidate, baseline)`) would keep the verdict convention while letting ids carry implementation names.
- A `--no-ab` flag to skip pair measurement in runs that only want the solo arm numbers (pairs always re-measure today; that is the intended semantics, the flag would only be a convenience).

Ship whichever the first real consumer asks for; the shipped core does not block any of them.


2026-12-03 field feedback (AbsoluteX): custom arm names and --no-ab are still missing in 0.3.1 and are what the first real consumer asks for — priority raised 3 -> 2. The field case matches the builder sketch above exactly: ids should read `<id>/zstdx` and `<id>/libzstd` rather than candidate/baseline, keeping the verdict convention (first routine = candidate, regressed means the first is slower). --no-ab stays the convenience-only skip (report solo arms, no pair measurement).
