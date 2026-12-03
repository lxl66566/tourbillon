---
id: repeatable-skip
description: --skip holds one substring (a second flag overwrites); make it repeatable so a run can exclude several id groups
status: done
priority: 3
type: task
assignee: lane-cli
created_at: 2026-12-03T03:20:33.767602833Z
updated_at: 2026-12-03T05:12:50.140779484Z
done_at: 2026-12-03T05:12:50.140779484Z
---
cli.skip is Option<String>; parse keeps the last --skip. Accumulating into Vec<String> lets a run exclude multiple benches (e2e currently has to split skips across two child runs to exclude lazy_bench and ab/layout together).