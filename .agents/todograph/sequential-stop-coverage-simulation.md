---
id: sequential-stop-coverage-simulation
description: "Review P3-8: tourbillon-specific coverage simulation for batch-of-4 sequential stopping vs pilot-then-discard; min-sample floors; empirical-Bernstein option"
status: done
priority: 3
type: task
tags: [review, p3, statistics]
assignee: lane-report
created_at: 2026-12-02T08:44:24.768135411Z
updated_at: 2026-12-03T05:49:24.86451951Z
done_at: 2026-12-03T05:49:24.86451951Z
---
The DESIGN already documents that the reported CI is conditional on the batch-granularity stopping rule (nanobench's 92.9% vs 96.0% as external evidence, see done todo stopping-coverage-note). The follow-up is a tourbillon-specific simulation on realistic noise models (batch-of-4 sequential stopping, the doubling recompute schedule, and the pair path's gating rules) to replace external numbers with measured ones, plus deciding on a min-sample floor (8-16) before any precision stop and whether an empirical-Bernstein confidence sequence is worth adopting at --precision <= 1. Batch growth (analysis recompute) is already done by the P0 doubling schedule; t-quantile caching was evaluated and rejected (total analysis cost is linear in samples since the schedule change; per-check t_interval is ~126 us and checks are O(log n)).