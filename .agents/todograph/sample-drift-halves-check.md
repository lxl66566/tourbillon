---
id: sample-drift-halves-check
description: "Review P3-8: report the first-half/second-half mean ratio (or CI) per bench to expose in-run drift and warm-up gaps"
status: open
priority: 3
type: task
tags: [review, p3, statistics]
created_at: 2026-12-02T08:44:24.774123019Z
updated_at: 2026-12-02T08:44:24.774123019Z
---
Drift detection candidate from the review (P3-8 item 4): split each bench's samples into time halves and report the ratio/CI so a drifting run (governor ramp, thermal, background load) or a warm-up gap (probe as the only warm-up) is visible instead of folded into a wide CI. Needs an estimate-field addition (additive in per-bench results and JSON) and a rendering decision; possibly also a noisy-run hint note.