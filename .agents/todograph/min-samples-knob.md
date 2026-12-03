---
id: min-samples-knob
description: "per-bench/pair opt-in sample floor (plus a global --min-samples): bimodal slow-mode draws stop at 4-8 samples with a misleadingly tight CI"
status: done
priority: 1
type: task
tags: [cli, statistics, rigor]
assignee: lane-ab
created_at: 2026-12-02T19:48:32.931416965Z
updated_at: 2026-12-03T05:40:37.259506995Z
done_at: 2026-12-03T05:40:37.259506995Z
---
Field feedback (AbsoluteX, 2026-12-03) calls this the biggest practical gap, with reproducible evidence: bimodal benches report tourbillon 3548-3724 us (std_mpsc_unbounded/100000) and 930/966/3960 us across three runs (youpipe_mpmc/100000) where criterion sits at 1190-1268 and 1097-1196 us. Cause is not the timer: when a whole draw lands in the slow mode, that mode is itself stable, so 4-8 samples meet the +-1-2% precision target and the loop stops before the fast mode is ever sampled. --precision cannot fix it (the slow mode genuinely is tight); a sample-count floor can.

Maintainer direction (2026-12-03): the floor is the caller's call, not a raised global default. Not every bench needs one — a floor costs wall time on every well-behaved bench — and the author knows their workload's characteristics (bimodal channels, allocator warm-up) while the harness cannot. Design consequences:

- Primary surface: per-bench opt-in. A BenchSpec builder method plus an attribute option (mirroring how throughput already has builder + attribute forms), and a per-pair floor on AbPairSpec for the pair loop. Being part of the bench definition it rides the binary fingerprint for free: changing it rebuilds and re-fingerprints the binary, so no MeasureConfig change, no config_hash churn, and no suite-wide cache invalidation.
- CLI `--min-samples N` stays as a global floor override; it is measurement-affecting, so it hashes into MeasureConfig like precision (pick the combination semantics, e.g. effective floor = max(cli, per-bench)). Caveats: adding a MeasureConfig field invalidates every stored config_hash once, and the implementation must check how MeasureConfig reaches worker processes today (RPC payload vs re-parsed argv) so the floor survives the worker path.
- Default: unchanged (first precision check at the existing 4-sample batch). Only sequential-stop-coverage-simulation can later argue for a default floor, and it must weigh the wall-time cost on well-behaved benches, not just coverage.

Pair side (min-pairs), choose cautiously — a floor scales pair cost linearly, and the pair loop keeps both arms interleaved, so extra pairs buy more evidence but never guarantee the fast mode is sampled. Per-pair opt-in on AbPairSpec first; a `--min-pairs` CLI floor only if a real consumer asks. Do not mirror the solo knob blindly.

A floor is honest, not magic: on a bimodal body it keeps the loop sampling and may end `imprecise` at the cap rather than guessing one mode — that is the correct failure mode.

Shared ground with pair-micro-budget (tag `rigor`): both decide who owns rigor. The common primitive is per-target author opt-in (AbPairSpec already carries per-pair `layout_copies`; a per-pair confirm-draws knob is a candidate on the same surface); harness defaults stay cheap and global flags only raise floors. Settle the pair-micro-budget decision in these same terms.
