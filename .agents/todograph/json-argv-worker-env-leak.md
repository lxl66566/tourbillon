---
id: json-argv-worker-env-leak
description: Run document (--json) records unredacted argv while meta.json redacts --worker-env values; --worker-env secrets leak into the JSON file
status: done
priority: 2
type: task
created_at: 2026-12-02T11:27:28.532919141Z
updated_at: 2026-12-02T13:19:47.716330215Z
done_at: 2026-12-02T13:19:47.716330215Z
---
lib.rs json_run_info sets `argv: std::env::args().collect()` (unredacted), while RunMeta.argv uses redacted_argv() with the documented rationale that the record may carry worker-environment secrets. The --json run document persists to disk just like meta.json, so --worker-env KEY=secret values leak into it. Fix: route the run document's argv through the same redaction. Note: the field is informational and never part of any key, so redaction changes no semantics.