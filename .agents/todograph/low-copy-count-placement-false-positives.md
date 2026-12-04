---
id: low-copy-count-placement-false-positives
description: "explicit --layout-copies 4: the 3-dof heterogeneity gate reads sampling spread as placement in 3.5-35% of simulated draws; scale the bar with K"
status: open
priority: 2
type: task
tags: [ab, statistics, rigor]
created_at: 2026-12-04T15:12:05.380330511Z
updated_at: 2026-12-04T20:15:56.330964574Z
---
Simulation duplicated_placement_findings at K=4 (sigma 30 ns, 1000 ns baseline): false placement stops in 3.5-35% of trials against at most 0.2% at K=8, because the chi-square heterogeneity test on 3 degrees of freedom and the tau2 estimate from 4 copy means are both noisy. The default is 8; an explicit lower count is the user's call, but the placement stop's evidence bar should scale with K (more pairs per copy, or a stricter level) so a low count does not trade one false verdict for another.Lane r3-placement aborted: the model provider (tokenhub-eu/GLM-5.3) repeatedly drops the connection mid-generation (UND_ERR_SOCKET, 3 attempts each); no code changes were made. Next slice: unchanged — implement the heterogeneity-level scaling with K (see body), acceptance clarified as: no K=8 cell regresses its baseline (0.1/0.1/0.4/4.3%), bring every K=4 cell to the same order as K=8.