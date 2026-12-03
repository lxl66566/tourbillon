---
id: worker-probe-wall-budget
description: worker probes under --timer cpu could take a wall budget in the probe command instead of waiting out the read timeout
status: done
priority: 3
type: task
tags: [engine]
created_at: 2026-12-03T07:08:12.83171251Z
updated_at: 2026-12-03T11:39:04.762254457Z
done_at: 2026-12-03T11:39:04.762254457Z
---
The worker-side probe (`worker_serve`'s `probe` command handler) runs the plain doubling search even under `--timer cpu`, so a wait-dominated arm stretches a probe round until the parent's per-reply read timeout (`worker_read_timeout`) kills the worker and aborts that bench's comparison. Bounded, but the failure is a lost comparison and up to `read_timeout` of wasted wall per probe command (a K-copy redraw probes 2K workers sequentially). Candidate shape: an additive `wall_budget_ns` field on the probe command (mirroring `resolution_ns`), with the worker running the budgeted search when present — same style as the in-process fix that gave the CPU-clock probe its wall budget.
2026-12-03 maintainer decision: scheduled (approved for a future round, no immediate slot). The candidate shape stands: an additive wall_budget_ns field on the probe command, with the worker running the budgeted search when present.