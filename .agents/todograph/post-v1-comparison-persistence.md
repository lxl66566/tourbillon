---
id: post-v1-comparison-persistence
description: Persist per-bench comparison records (DESIGN 6.3); compare_live must surface raw paired samples. Add exit-1 regressed-path test with two binaries.
status: done
priority: 2
type: task
assignee: lane-persist
created_at: 2026-12-01T14:05:38.9403717Z
updated_at: 2026-12-01T14:28:15.2781252Z
done_at: 2026-12-01T14:28:15.2781252Z
---
Deferred from the integrate phase: (1) per-bench persistence of comparison records into results/<bench-key>.json - the pinned compare_live signature returns no raw paired sample vectors, and the run document currently carries full comparison records instead; (2) the exit-1 path for a regressed verdict has no automated end-to-end test (requires two different binaries; verdict logic itself is unit-tested).