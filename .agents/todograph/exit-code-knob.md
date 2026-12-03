---
id: exit-code-knob
description: "implement the regressed-exit knob: CLI flag gating exit-1-on-regressed, default keeps exit 1"
status: done
priority: 2
type: task
tags: [cli, compare]
assignee: lane-cli
created_at: 2026-12-03T04:34:15.202970458Z
updated_at: 2026-12-03T05:12:50.140978664Z
done_at: 2026-12-03T05:12:50.140978664Z
---
Settled in loaded-regression-exit-code (2026-12-03): the exit code on a regressed verdict becomes a CLI knob instead of hardcoded. Default keeps the current exit-1 behavior so existing CI setups are unaffected; a --no-fail-on-regressed style flag disables the nonzero exit (table verdicts unchanged). Applies to both comparison modes; the LoadedCrossSession low-confidence caveat stays documented on the report surface regardless of the knob state.