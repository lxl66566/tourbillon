---
id: compare-config-mismatch-surface
description: --compare pairs baselines measured under a different MeasureConfig (e.g. --max-time) with no annotation; surface the config_hash mismatch
status: done
priority: 2
type: task
tags: [compare, honesty]
assignee: lane-cli
created_at: 2026-12-02T19:48:48.677403226Z
updated_at: 2026-12-03T05:12:50.141455673Z
done_at: 2026-12-03T05:12:50.141455673Z
---
Field feedback (AbsoluteX, 2026-12-03): --compare pairs a historical baseline against the current run even when the baseline was measured under a different budget (--max-time), so the reported delta mixes two configs and misleads. max_time and precision ARE part of config_hash (history/fingerprint.rs config_hash covers all MeasureConfig fields) — the hash prevents *resume* across configs, but the compare path never checks the two hashes against each other.

Current behavior: lib.rs baseline_or_skip() (~1370) validates the stored id and timing only; compare_bench pairs by fingerprint + bench key. StoredResult.config_hash is available on the baseline side (history/mod.rs).

Fix shape: when the baseline's config_hash differs from the current run's, surface it — a warning line and/or a note on the affected compare rows (`baseline config differs`), plus a JSON annotation; decide whether a strict mode should refuse to pair instead of annotating. max_time staying in config_hash is correct (it gates resume and shapes outcomes); the gap is the un-annotated compare.

Related: review-json-baseline-annotation (open) tracks the JSON observability half (baseline_note/baseline_config_hash fields in the run document); land the human-facing half together with it.
