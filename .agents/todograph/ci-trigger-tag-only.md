---
id: ci-trigger-tag-only
description: CI runs only on tag pushes, so main-branch breakage accumulates until a release
status: done
priority: 2
type: decision
tags: [ci, review]
created_at: 2026-12-03T17:58:39.67829647Z
updated_at: 2026-12-03T18:04:09.490752378Z
done_at: 2026-12-03T18:04:09.490752378Z
---
The CI workflow triggers on tags (v*) and workflow_dispatch only: PRs and main pushes run nothing. Evidence from the v0.4.0 tag run: five landing commits carried four distinct breakages (a workflow syntax change never executed before, an MSRV-only borrow error, a Windows-only unit test, two load-sensitive e2e fixtures), and the macos-fingerprint job shipped in 95f4275 with a cargo invocation its author had never executed. Failures surface only at release time, when they are four commits deep and one is already tagged. Decision needed: trigger CI on pushes to main as well (cost: a CI run per push, contention handled by the existing concurrency group), or keep tags-only and accept that fixes need local verification discipline.
2026-12-03 maintainer decision: keep tags-only. No CI on main pushes; landing discipline relies on local verification.
