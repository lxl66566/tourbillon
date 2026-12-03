---
id: public-surface-trim
description: pub mod engine/json/history/report/cli and WORKER_ARG are exposed public API; doc-hide or privatize internals before 1.0; unify spec builder ergonomics
status: done
priority: 2
type: task
tags: [review]
assignee: lane-surface-r2
created_at: 2026-12-03T06:16:16.545795274Z
updated_at: 2026-12-03T07:06:21.57833715Z
done_at: 2026-12-03T07:06:21.57833715Z
---

Fresh review of main (public API surface):

- lib.rs declares `pub mod cli; pub mod engine; pub mod history; pub mod json; pub mod report;` — worker RPC, probe, stats internals become semver-stable surface and docs.rs clutter. `pub use crate::engine::WORKER_ARG` is visible without `#[doc(hidden)]` (unlike `__private`). Suggest doc-hide or privatize internals; keep types/error + top-level builders as the surface.
- Builder ergonomics are inconsistent: `throughput`/`min_samples`/`with_arm_names` are chain methods, but `group`/`tags` are raw public fields with no builder method; `AbPairSpec` has no tags at all and pair arm benches hardcode `tags: Vec::new()`, so pairs are untaggable.
- Programmatic-entry `id` vs `group` relationship (attribute ids embed the group prefix) is undocumented in writing-benches.md.
- Also worth folding in: a `--version` flag (version only reachable via JSON/meta today) and registration-time builder panics (`layout_copies`, `confirm_draws`, `with_arm_names`) documented as `# Panics`.


Resolution (lane-surface-r2, commit 22f8629): documented surface is `types`, `error`, and the top-level registration functions. `cli`, `history`, `json`, `layout`, `report` became `pub(crate)`; `engine` and `registry` stay `pub` but `#[doc(hidden)]` (the integration tests read `engine::WORKER_ARG` via the doc-hidden top-level re-export and `registry::{entries, RegistryEntry}` — doc-hidden items are outside the semver contract). Privatization surfaced test-only and dead helpers, resolved in the same commit: `StoredResult::with_comparison` removed (callers assign the field), `json::run_document`/`json::read` moved into the tests module, `History::gc` lost its always-Ok `Result`. Engine dead code noticed but not touched (`engine::compare_arms`, `compare_arms_copies`, `LayoutPadRng::from_state` are unused in-crate; masked by doc-hidden pub): left for the engine lane to avoid overlapping its worktree. Builder ergonomics: `BenchSpec.group`/`tags` are private fields behind `#[must_use]` chain methods `.group()`/`.tags()`; `AbPairSpec` gained `.group()`/`.tags()` and a tags field carried by the pair and both arm benches, with the pair's tags as an additive field on `ab` JSON records; programmatic id-vs-group relationship documented in lib.rs and writing-benches.md. No builder panics: group/tags carry no invariants.