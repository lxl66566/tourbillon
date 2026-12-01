---
id: cache-executable-unix-perms
description: Preserve executable permissions on cached bench binary on Unix
status: done
priority: 1
type: task
tags: [bug, history, unix]
created_at: 2026-12-01T16:06:20.266598757Z
updated_at: 2026-12-01T16:53:51.561462881Z
done_at: 2026-12-01T16:53:51.561462881Z
---
`history::cache_executable` copies the bench binary through `copy_streamed` (`File::create`), which leaves `bin/bench-exec` non-executable (`0644`) on Unix. Spawning the cached baseline during replay-interleave comparison then fails with `Permission denied (os error 13)`, breaking `compare_latest_replays_interleave`, `removed_baseline_rows_list_ghost_benches`, and `regressed_verdict_exits_one` on Linux/macOS. Copy source file permissions onto the temp file before `install_tmp`.