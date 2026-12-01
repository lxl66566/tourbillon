---
id: review-triage-history
description: "Review triage history/lifecycle lane: P1-1..7,13; P2-9..14,24..27; P3-3..6,10; one verdict per item"
status: done
priority: 1
type: task
tags: [review]
assignee: lane-history
created_at: 2026-12-02T08:12:57.865612571Z
updated_at: 2026-12-02T08:49:41.253104301Z
done_at: 2026-12-02T08:49:41.253104301Z
---
Verdict + fix decision per item, in review doc order (P1 first, then P2, then P3). Append per-item outcomes here as work proceeds.

P1-1 worker error downgrade; P1-2 loaded fallback identity/config/too_fast validation; P1-3 run-start meta/bin/session_end lifecycle; P1-4 cached note preservation; P1-5 host identity; P1-6 concurrency lock + GC tombstone; P1-7 relink fingerprint bytes; P1-13 config_hash vs measured slice.
P2-9 empty-registry/list JSON purity; P2-10 first --compare latest cold start; P2-11 empty selection + exit code overwrite; P2-12 corrupt/future result handling, iters=0; P2-13 cache dir perms; P2-14 sync_all vs crash docs; P2-24 Mach-O fat/universal masking; P2-25 macOS cache path; P2-26 workspace root fallback; P2-27 latest ordering granularity.
P3-3 history browsing; P3-4 --compare-bin; P3-5 --no-replay; P3-6 progress/ETA; P3-10 git annotation.
## Per-item verdicts (round 1)

- P1-4 note preservation — real bug — fixed 5991240: outcome carries a `cached` provenance flag, note keeps imprecise/too_fast; table composes "cached, imprecise"; JSON provenance reads the flag. Cross-lane overlap: report/mod.rs note_label and json.rs provenance touched minimally.
- P1-1 worker error downgrade — real bug — fixed efc72a3: spawn/hello failures map to the loaded fallback; mid-sampling worker failures degrade to that bench's dash row (comparison absent), the run continues.
- P1-2 loaded-fresh + baseline validation — real bug — fixed efc72a3: statically loaded benches re-measure (never pair two stored records), a fallback reached with a resumed candidate skips the comparison naming --rerun, baseline validated (id, not too_fast). config_hash mismatch on the baseline deliberately allowed (cross-config loaded compare is the documented cross-session semantics); JSON baseline_note/config_hash observability deferred — todo review-json-baseline-annotation.
- P1-3 run lifecycle — real bug — fixed 78ff59c: run-start meta.json with null session_end, finalize after A/B pairs, exe cached at run start only when absent.
- P1-7 relink byte identity — real bug — fixed 78ff59c: fresh cached copies are hash-verified before install; candidate workers spawn from the verified copy. Residual: pair confirmation redraws still spawn from current_exe() (hello guards plan changes only).
- P1-13 config_hash of measured slice — real bug — fixed 78ff59c: hash covers the requested knobs; resolution and effective slice recorded in meta.json host facts.
- P1-5 host identity — real bug — fixed 75370dc: workspace.json records a stable host id, foreign caches refused (degrade to stateless), meta.json records host id + Linux boot id.
- P1-6 concurrency + gc — real bug — fixed 75370dc: advisory workspace measure.lock (pid + stale reclaim), gc via tombstone rename, interrupted-gc tombstones swept.
## Per-item verdicts (round 2)

- history-backfill-iqr-floor — fixed ca822eb: result files persist timer_resolution_ns; the extreme-field backfill reproduces the fresh one-tick IQR floor (resolution/iters); legacy records keep the zero floor. Todo done.
- P2-9 — real bug — fixed 4ff98bc: empty-registry hint to stderr; --list/--json mutually exclusive with a usage error.
- P2-10 — real bug — fixed 4ff98bc: cold-start --compare latest measures solo with a warning; unmatched/ambiguous prefixes still exit 2.
- P2-11 — real bug — fixed 4ff98bc: empty selection warns and rewrites no history (no meta/bin churn); failed report writes keep the verdict exit code.
- P2-12 — real bug — fixed 4ff98bc: present-but-unusable result files warn once per file (corrupt JSON / future schema / corrupt fields); iters=0 and empty samples parse as corrupt.
- P2-13 — real bug — fixed 4ff98bc: history subtree created 0700 on Unix; argv persisted with --worker-env values redacted.
- P2-14 — misreported (docs overstated) — fixed 4ff98bc: the write discipline is process-crash-safe by rename atomicity, documented as such; no fsync added (a sync per result write costs more than a re-measuring cache loses).
- P2-24 — real bug — fixed 4ff98bc: fat/universal Mach-O traversal masks every slice's LC_UUID (fat32 + fat64 fixtures); real-macOS relink bring-up remains untestable from this lane, tracked with compare-lane P3-12 (CI platform validation).
- P2-25 — real bug — fixed 4ff98bc: macOS defaults to ~/Library/Caches (XDG override still honored); missing LOCALAPPDATA on Windows warns before falling back.
- P2-26 — partially fixed 4ff98bc: the cwd-fallback warns. CARGO_MANIFEST_DIR rejected: at macro/library expansion time it names tourbillon's own source dir, never the user's crate, so it cannot scope a user cache.
- P2-27 — partially fixed 4ff98bc: latest orders by nanosecond session ends (additive session_*_ns fields). measured_at/last_seen split rejected: a fully-cached run is legitimately the latest run; per-bench measured times already persist per result (started_at).
## Per-item verdicts (round 3)

- P3-3 history browsing — feature opportunity — implemented 28dd7f1: --log lists runs newest first (fp, session end/in-progress, bench count, bin marker, warnings, argv); History::run_summaries + print_run_log.
- P3-4 --compare-bin — feature opportunity — deferred: todo compare-bin-flag (needs plan-index semantics for an unrecorded baseline; design sketch in the todo).
- P3-5 --no-replay — feature opportunity — implemented 28dd7f1: DESIGN had promised the flag since v1; forces loaded mode (compare_target exe:None), e2e-pinned.
- P3-6 progress/ETA — feature opportunity — partially implemented 28dd7f1: --progress prints one stderr line per bench/pair ([i/total] id); ETA and --max-suite-time deferred: todo suite-time-budget.
- P3-10 git annotation — feature opportunity — implemented (meta half) 28dd7f1: meta.json records git branch/commit (linked-worktree gitdir pointer and packed-refs handled), never part of any key. The report-footer half belongs to the report lane (report/mod.rs footer + json.rs RunInfo) — flagged in the lane report.