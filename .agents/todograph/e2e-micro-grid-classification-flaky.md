---
id: e2e-micro-grid-classification-flaky
description: e2e micro_pair_grid fails when the ab/asym baseline probe lands under 8 iters under load
status: done
priority: 2
type: task
tags: [e2e, tests]
created_at: 2026-12-03T05:20:54.926597584Z
updated_at: 2026-12-03T05:50:46.607270416Z
done_at: 2026-12-03T05:50:46.607270416Z
---
`micro_pair_grid_drops_the_fixed_ceremony` asserts the cost-adaptive micro classification for the `ab/asym` pair (`confirmation.status == "skipped-for-cost"`). At the e2e KNOBS slice of 1 ms the halving baseline (~105 us/call) probes to ~10 iterations per sample quiet, right above the `MICRO_ITERS_PER_SAMPLE` threshold of 8, so any transient probe inflation flips the classification to expensive: observed one full-suite run where a concurrent load spike landed `base_iters: 6`, the adaptive run kept the full ceremony (`confirmed`, `layout_copies: 4`), and the assertion failed; the suite passed on retry.

Candidate fixes: move the `skipped-for-cost` assertion to a clearly-micro pair (arms far under the threshold, e.g. the `ab/mut` class), shrink the `ab/asym` corpus so both arms probe well above 8, or widen the KNOBS slice for this test.
