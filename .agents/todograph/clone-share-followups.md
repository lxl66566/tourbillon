---
id: clone-share-followups
description: "possible clone-share refinements: annotation threshold as a CLI knob, share surfaced on compare/pair rows"
status: done
priority: 3
type: task
assignee: lane-report
created_at: 2026-12-01T18:23:09.918777217Z
updated_at: 2026-12-03T05:49:24.864234537Z
done_at: 2026-12-03T05:49:24.864234537Z
---
Follow-ups to clone-share-visibility (landed, DESIGN 4.4), none blocking:

- The annotation threshold is a fixed 5% of the per-iteration estimate. If consumers need a different band for CI gates, add an analysis-only CLI knob (never hashed into config_hash, like --noise-threshold is today) and expose it in the JSON document header so thresholds are comparable across runs.
- Compare-mode rows and A/B pair rows currently show the share only through the arms' solo rows. If a consumer asks, the compare table could carry the share directly; pair rows intentionally carry none because both arms clone the same input and the share cancels in the ratio.
- The clone-cost probe adds one batch of slice-scale samples per measured shared-input entry. If that ever shows up in wall-time-sensitive runs, a lazy variant (measure only when a single timed clone could plausibly reach the threshold) is the fallback; today the JSON needs the exact share regardless, so the eager measurement is the simpler honest default.

2026-12-03 lane-report resolution:

- Threshold knob: landed as `--share-threshold <pct>` (default 5%, 0 annotates every measured share), analysis-only, never hashed into `config_hash`; the JSON run document header carries the effective value as `share_threshold` so archived runs' annotation bands are comparable. It moves the note-annotation band for both the clone and the kernel share (they shared the one 5% constant; one knob covers both).
- Share on compare/pair rows: evaluated, declined. Compared and added rows already surface the share through the note-column annotation (at or above the threshold) and through `clone_share_pct` in the JSON, so a dedicated column would restate visible data while adding width pressure against the squeeze policy that just landed. Pair rows keep none by design (both arms clone the same input; the share cancels in the ratio).
- Lazy probe variant: explicitly not done. The eager one-batch clone probe stays the default; the JSON needs the exact share regardless, so the eager measurement remains the simpler honest fallback until wall-time evidence demands otherwise.
