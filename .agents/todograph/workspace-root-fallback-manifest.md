---
id: workspace-root-fallback-manifest
description: workspace_root falls back to the filesystem root when no [workspace] ancestor exists, sharing one history store across all workspace-less projects
status: done
priority: 1
type: task
created_at: 2026-12-02T18:00:07.098670809Z
updated_at: 2026-12-02T18:25:48.221328046Z
done_at: 2026-12-02T18:25:48.221328046Z
---
# Problem (reproduced 2026-12-02)

`workspace_root()` walks ancestors for a `Cargo.toml` with an explicit `[workspace]` table. A single-crate project — the common case — has none, so the walk reaches the filesystem root and scopes the history cache to `/`. The `/`-keyed store on this machine already aggregates runs from at least 7 different projects (simd-json5, tb-swap, tb-scratch, tb-layout, abzx, ab-scratch, example): any two of them sharing a bench id can cross-pollinate via `latest`/loaded comparison.

Secondary defects in the same function:
- The warning message says "the cwd (`/`) scopes the history cache" — `/` is not the cwd.
- The doc comment claims "the cwd itself when none does" — also false, the code returns `/`.
- The warning prints twice per run: `workspace_root()` is called independently by `git_annotation()` and `history::open(Some(...))`.

# Fix

Fall back to the nearest ancestor containing any `Cargo.toml` (the crate root), matching cargo's implicit-workspace semantics: stable from any launch subdir, one store per project, no warning needed. Only when no manifest exists anywhere up the tree (bare binary invocation) fall back to the actual cwd and keep the warning. Compute the root once per run and pass it to both consumers so the warning cannot duplicate.

Old `/`-store history orphans — acceptable per DESIGN 6 (relink is future work). The [workspace] workaround in simd-json5's AGENTS becomes unnecessary but is harmless.


## Resolution (2026-12-02)

Fixed in workspace.rs: `workspace_root` now returns the nearest ancestor with any `Cargo.toml` (the crate root) when no `[workspace]` ancestor exists, and the start directory itself — with a truthful warning — when no manifest exists at all. `git_annotation` takes the root from its caller; the run path discovers the root once and passes it to both `history::open` and the git annotation, so the warning prints once. Covered by `workspace_root_picks_workspace_then_crate_root_then_start`.