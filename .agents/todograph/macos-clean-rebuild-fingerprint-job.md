---
id: macos-clean-rebuild-fingerprint-job
description: "Review P3-12 remainder: macOS CI job asserting two clean rebuilds yield one fingerprint (ad-hoc signing unverified)"
status: done
priority: 3
type: task
tags: [review, p3, ci, macos]
assignee: lane-report
created_at: 2026-12-02T08:32:52.512646987Z
updated_at: 2026-12-03T05:49:24.864976973Z
done_at: 2026-12-03T05:49:24.864976973Z
---
P3-12's Windows gap is stale (the CI test matrix already runs the full e2e, replay compare included, on windows-latest and macos-latest; P1-9 added MSRV and stable jobs). What remains unvalidated is Mach-O fingerprint stability across clean rebuilds: the mask covers LC_UUID, but ad-hoc arm64 signatures / fat binaries (P2-24, out of the compare lane's scope) are unverified. Job sketch: on macos-latest, build the example bench twice from clean target dirs, run once per build, compare the stored fingerprint hex; investigate before enabling since CI runners may legitimately re-sign differently.