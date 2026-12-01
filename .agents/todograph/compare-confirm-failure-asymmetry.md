---
id: compare-confirm-failure-asymmetry
description: a --compare redraw protocol failure keeps the verdict while a first-draw failure downgrades to loaded; recorded rationale covers pairs only
status: done
priority: 2
type: decision
assignee: zcode-main
created_at: 2026-12-02T05:55:13.269905989Z
updated_at: 2026-12-02T07:08:40.869996234Z
done_at: 2026-12-02T07:08:40.869996234Z
---
A protocol failure on a `--compare` first draw downgrades that bench to the labeled loaded fallback (tourbillon/src/lib.rs:1310-1317, `Error::Protocol` branch of `compare_bench`'s `live`), but the same failure on a confirmation redraw keeps the change verdict with only a stderr warning (`settle`, tourbillon/src/lib.rs:1363-1370, over `confirm_verdict`'s `Err` arm, tourbillon/src/engine/compare.rs:1037-1044). docs/reviews/layout-confirmation.md F2 suggested considering a downgrade for `--compare` too; DESIGN 5.3 records the keep rule with a pair-specific rationale ("for A/B pairs the first draw ran in the parent, so the failure is environmental, never evidence about the bodies") while the code applies it to both paths. For `--compare` the first draw also ran as workers and succeeded, so keep-on-failure is defensible there, but the recorded rationale does not cover it.

Current state: behavior is consistent (keep + warn + `confirmation: {status: "failed"}`), only the recorded justification and the first-draw asymmetry are open.

Next slice: maintainer decides — either extend the DESIGN 5.3 rationale to `--compare` explicitly, or downgrade a `--compare` verdict whose redraw failed (the review's option).


## 2026-12-02 decision: option A — keep, extend the rationale
Maintainer decision: keep the current behavior for both paths. The first draw proves the mechanism works (parent process for pairs, spawned workers for --compare), so a redraw failure is environmental and the single-draw verdict stands, visibly marked `failed` in the JSON `confirmation` record so strict gates can treat unreproduced verdicts as suspect themselves. DESIGN 5.3 now records the rationale for both paths explicitly; no code change.