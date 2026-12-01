---
id: stopping-coverage-note
description: "Decide what the 95% CI covers under batch-granularity sequential stopping (nanobench: 92.9% vs 96% two-stage); document it, consider pilot-then-discard"
status: done
priority: 2
type: task
tags: [statistics]
assignee: lane-timing
created_at: 2026-12-02T04:48:08.6037078Z
updated_at: 2026-12-02T05:25:59.065013834Z
done_at: 2026-12-02T05:25:59.065013834Z
---

2026-12-02 (lane-timing, closing): DESIGN 4.2 and 5.3 now state the tradeoff: the CI is conditional on the batch-granularity stopping rule, batch granularity bounds (not removes) the peeking, nanobench's 92.9% vs 96.0% simulation numbers are cited as external evidence, publish-grade discipline is `--precision 1` plus the confirmation draw, and pilot-then-discard stays a documented candidate rejected for forfeiting early-stop speed on obvious answers. No tourbillon-specific coverage number was fabricated. Follow-up candidate recorded here: a tourbillon-specific coverage simulation (batch-of-4 sequential stopping vs pilot+discard, on realistic noise models) to replace the external evidence with measured numbers.