---
id: json-run-info-param-struct
description: "json_run_info takes 10 args under #[allow(too_many_arguments)]; group them into a parameter struct"
status: done
priority: 3
type: task
tags: [refactor]
created_at: 2026-12-02T11:17:29.245992856Z
updated_at: 2026-12-02T11:32:19.845522273Z
done_at: 2026-12-02T11:32:19.845522273Z
---
lib.rs json_run_info(session_start, fingerprint, config_hash, compare, cli, removed, bench_ids, config, environment_warnings) needs an allow for clippy::too_many_arguments and callers thread each value by hand. A small `RunInfoInputs` struct (or reusing RunMeta fields already computed in run_benches) removes the allow and the per-field plumbing; run_benches already builds most of these values twice (once for RunMeta, once for json::RunInfo).