---
id: clone-share-followups
description: "possible clone-share refinements: annotation threshold as a CLI knob, share surfaced on compare/pair rows"
status: open
priority: 3
type: task
created_at: 2026-12-01T18:23:09.918777217Z
updated_at: 2026-12-01T18:23:09.918777217Z
---
Follow-ups to clone-share-visibility (landed, DESIGN 4.4), none blocking:

- The annotation threshold is a fixed 5% of the per-iteration estimate. If consumers need a different band for CI gates, add an analysis-only CLI knob (never hashed into config_hash, like --noise-threshold is today) and expose it in the JSON document header so thresholds are comparable across runs.
- Compare-mode rows and A/B pair rows currently show the share only through the arms' solo rows. If a consumer asks, the compare table could carry the share directly; pair rows intentionally carry none because both arms clone the same input and the share cancels in the ratio.
- The clone-cost probe adds one batch of slice-scale samples per measured shared-input entry. If that ever shows up in wall-time-sensitive runs, a lazy variant (measure only when a single timed clone could plausibly reach the threshold) is the fallback; today the JSON needs the exact share regardless, so the eager measurement is the simpler honest default.