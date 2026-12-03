---
id: compare-bin-flag
description: "Code review P3-4: --compare-bin <path> to compare against an arbitrary binary (colleague build, released artifact) without hand-copying the cache"
status: done
priority: 3
type: task
tags: [review]
assignee: lane-cli
created_at: 2026-12-02T08:48:00.777473492Z
updated_at: 2026-12-03T05:12:50.141963191Z
done_at: 2026-12-03T05:12:50.141963191Z
---
Design sketch: hash the given path (mask_volatile) to its fingerprint, resolve the baseline's meta/results from history under that fingerprint, and force replay workers from the path itself; when no record exists for that fingerprint, warn and measure solo (the loaded fallback needs stored samples, which the fp lookup provides). Deferred from the history triage lane: it is a feature with real semantic decisions (which plan indexes the baseline worker uses without a recorded plan) and the lane kept to fixes first.