---
id: pair-layout-bias-verdicts
description: "Layout confirmation landed: change verdicts are re-measured in fresh processes, disagreement downgrades to inconclusive; skipped past max-time/4"
status: done
priority: 1
type: task
tags: [ab, statistics]
assignee: zcode-main
created_at: 2026-12-01T19:18:41.158607848Z
updated_at: 2026-12-01T19:47:19.669624164Z
done_at: 2026-12-01T19:47:19.669624164Z
---
Measured on the example suite (release, AMD pstate powersave box): `sum_styles` (manual sum loop vs `iter().sum()`, semantically identical work) reports `regressed +1.5..+2.1%` in 9 of 12 runs and `improved -1.1..-1.2%` in the other 3, each with a tight CI, and each `regressed` run exits 1. A control pair of one closure against itself reports pct = ±0.1% `unchanged` in 10 of 10 runs, so the bias is not iters/order/normalization: it is the per-process layout draw of the two bodies (same root cause as the e2e flakiness note, where the noise threshold had to be raised to 25% for debug builds). Interleaving cancels temporal drift, not layout bias fixed for the process lifetime.

Consequences: `cargo bench` on unchanged code can exit 1, and pairs at sub-1% effect sizes are not trustworthy without a codegen-noise floor.

Ideas: measure the noise floor per run (e.g. a self-pair or a duplicate-body probe), require the CI to clear a floor calibrated from the layout draw; or raise `--noise-threshold` guidance for sub-microsecond pairs; or document that pair verdicts below ~2% on small bodies need `--compare` between separate builds (`--compare` has the same per-process bias, so a cross-build comparison of the same body is the honest control).## 2026-12-02 decisive experiment
Scratch crate (worker-bin, release), two source-identical bodies `body_a`/`body_b` summing the same 8192-element Vec, registered twice: `twin_a_vs_b = ab_pair(body_a, body_b)` and `control_same = ab_pair(body_a, body_a)`.

- With default rustc codegen the two bodies are folded by identical-code folding into ONE function (`nm` shows a single `body_a ... call_mut` symbol), i.e. both arms share an address: reported pct 0.0%.
- With `RUSTFLAGS=-Zmerge-functions=disabled` the same machine code sits at two addresses (0x43540 and 0x436a0): 9 of 10 runs report `regressed +1.0..+1.4%` (4..56 pairs, tight CI), 1 run reports `unchanged`. `control_same` is `-0.1..+0.1%` in all 20 measured runs.

So a nonzero verdict was produced from byte-identical code purely by address placement; the harness has no way to see it, and it is fixed for the process lifetime, so interleaving cannot cancel it.## 2026-12-02 magnitude and role-swap control
Scratch binary (release, ICF disabled), three pairs in one process: `a_vs_b`, `b_vs_a` (roles swapped) and `a_vs_a`.

- The same machine code at addresses 0x43cf0 and 0x43e50: `objdump` disassembly is byte-identical (54 instructions), per-iteration 409 ns vs 782 ns -- a 1.9x difference from address placement alone, stable over 6/6 runs.
- Role swap negates only the absolute diff: `a_vs_b` diff -372.4 ns, `b_vs_a` +373.0 ns; the percentage does not mirror (-47.7% vs +91.1%) because the denominator changes. Averaging the two directions is identically zero, so it cancels real differences too -- swapping roles is not a control.
- Cancellation requires varying the address: re-exec across ASLR draws and compare per-arm means as distributions, duplicate each body at K addresses via const generics, or calibrate a per-run floor with a same-body twin pair.

## 2026-12-02 layout confirmation
`engine::confirm_verdict`: an `improved`/`regressed` verdict is re-measured once in fresh worker processes (replay: both workers respawned; A/B pairs: the arm benches served by workers of this binary) and downgraded to `inconclusive (unconfirmed)` unless the second draw reproduces both the verdict and its magnitude (`|pct1 - pct2| <= 0.5 * max(|pct1|, |pct2|)`). `unchanged`/`inconclusive` stand as measured; a failed redraw keeps the single-draw verdict under a warning. It runs only when the first draw's wall time plus a 30 ms spawn floor stays within `max_time/4`, so light bodies always confirm and an expensive draw keeps its single-draw verdict. The status and both draws' numbers are surfaced (todo `layout-confirm-surface`).

Verified: strace shows 4 worker execs in a solo example run; 6/6 runs stable (`sort_styles` improved, `sum_styles` regressed). Both draws agree on `sum_styles` +90.8% in the current build: that component is fixed at link time and confirmation cannot see it.
