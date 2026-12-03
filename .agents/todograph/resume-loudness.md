---
id: resume-loudness
description: Resumed rows replay byte-identical numbers with only a yellow `cached` cell; add a run-level resume summary and hint --no-resume/--rerun
status: done
priority: 2
type: task
tags: [cache, honesty]
assignee: lane-cli
created_at: 2026-12-02T19:48:42.416574167Z
updated_at: 2026-12-03T05:12:50.141189215Z
done_at: 2026-12-03T05:12:50.141189215Z
---
Field feedback (AbsoluteX, 2026-12-03): repeated runs without --no-resume return byte-identical numbers, and the only signal is the yellow `cached` note cell; the reporter burned a first comparison round before realizing the rows were served from cache. "Same binary + same config reuses stored results" is intended, but its visibility is too weak for a trap this easy to fall into.

Analysis (2026-12-03): the per-row `cached` note is necessary but not sufficient.
- The note column is itself droppable under width pressure (same mechanism as table-column-drop-notice) — and it is invisible under --quiet and in --json runs.
- A fully-resumed run and a fresh run are indistinguishable at run granularity; "this number was not measured by this process" is provenance the honesty principle (too_fast/imprecise/cached) says to surface.

Scope narrowed (original body suggested forcing fresh candidates under --compare — dropped after verifying the code): compare verdicts and deltas are always freshly measured. The loaded cross-session mode forces the candidate to re-measure (lib.rs measure_bench: "a resumed outcome would pair two stored records, so such a bench re-measures"), the replay-interleave mode re-measures both arms in workers, and pairs never resume. The trap is confined to solo rows and to manual diffing of two run documents — a pure observability gap, so the fix is informational only.

Fix: one stderr summary line after the report, printed only when rows actually resumed: "N of M rows served from cache; --no-resume re-measures, --rerun <substr> picks rows". Zero noise for fresh runs, visible under --quiet. Optional additive extra: a cached-count field in RunMeta / the run document. The per-row table note stays as is.
