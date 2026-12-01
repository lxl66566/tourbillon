---
id: worktree-shared-history
description: Derive ws-key from the git main-worktree root (parse the linked-worktree .git file) so worktrees share one history tree; fall back to path key outside git.
status: done
priority: 2
type: task
assignee: lane-persist
created_at: 2026-12-01T14:18:02.8933715Z
updated_at: 2026-12-01T14:28:15.2764992Z
done_at: 2026-12-01T14:28:15.2764992Z
---
The .git file of a linked worktree contains 'gitdir: <main>/.git/worktrees/<name>'; strip the tail to recover the main repo root and use it for the ws-key. Non-git directories keep the current path-keyed behavior. Covered by a test creating a real temporary git worktree. Concurrent access from multiple worktrees stays safe via the existing per-file atomic writes (last-writer-wins).