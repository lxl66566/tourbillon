---
id: compare-rpc-module-split
description: "Split engine/compare.rs (3268 lines): worker RPC (Frame/Worker/worker_serve), pair statistics (pair_loop/assess/trim), confirmation (confirm_verdict)"
status: done
priority: 3
type: task
tags: [refactor]
created_at: 2026-12-02T11:17:29.239527948Z
updated_at: 2026-12-02T11:32:19.844942788Z
done_at: 2026-12-02T11:32:19.844942788Z
---
compare.rs mixes three concerns with different change rates and test fixtures: the line-JSON worker RPC (Frame, Worker, worker_serve, read/write loops), the paired sampling statistics and stopping rules (pair_loop, assess, kept_by_diff_trim, diff_estimate, CopyEvidence), and confirmation/layout settling (confirm_verdict, settle_copies, copies_agree). Suggested split: engine/worker.rs (RPC), engine/pair.rs (pair_loop + stats), engine/confirm.rs. Relatedly, lib.rs hosts git_annotation_at/read_git_ref/workspace_root, which are workspace-discovery concerns unrelated to bench registration and could live next to history/environment.