---
id: windows-platform-compile-check
description: CI never builds the Windows target; cfg(windows) code (P0-5 stdio isolation) is only check-verified manually - add a windows-msvc check job
status: done
priority: 3
type: task
tags: [ci, windows]
assignee: lane-compare
created_at: 2026-12-02T08:07:56.766575195Z
updated_at: 2026-12-02T08:32:43.882971099Z
done_at: 2026-12-02T08:32:43.882971099Z
---
P0-5 introduced cfg(windows) code in tourbillon/src/stdio.rs (stdio isolation via SetStdHandle, win FFI module). The lane verified with `cargo check/clippy --locked --target x86_64-pc-windows-msvc` (clean), but CI has no Windows or cross-target job, so regressions in cfg(windows) code would go unnoticed. Cheapest fix: a CI step running `cargo check --locked --workspace --target x86_64-pc-windows-msvc` (needs no linker or SDK), or a windows-latest job.
Resolved by the review-triage-compare lane (2026-12): premise stale. The CI test matrix already builds and runs the whole workspace (cfg(windows) stdio isolation included) on windows-latest nightly, and P1-9 added MSRV and stable coverage. No separate cross-target check job needed.
