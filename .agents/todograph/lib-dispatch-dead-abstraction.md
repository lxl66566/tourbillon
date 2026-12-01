---
id: lib-dispatch-dead-abstraction
description: Remove the trivial serve() middle-man in lib.rs; run_worker can call engine::worker_serve directly (types already match)
status: done
priority: 3
type: task
tags: [refactor]
created_at: 2026-12-02T11:17:25.870101091Z
updated_at: 2026-12-02T11:32:19.845355435Z
done_at: 2026-12-02T11:32:19.845355435Z
---
lib.rs `fn serve<...\>` is a one-line pure delegation to engine::worker_serve with doc `"run_worker's serve call, generic over the protocol streams"`. The genericity is already in worker_serve; the wrapper adds only an indirection. Delete it and call engine::worker_serve at both call sites (or keep only if a real seam is needed later).