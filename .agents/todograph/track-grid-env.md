---
id: track-grid-env
description: "Env-driven bench grids are invisible to history: identical binaries across different env values resume and compare as if the workload matched"
status: done
priority: 3
type: task
tags: [env, cache, compare]
assignee: lane-cli
created_at: 2026-12-02T19:48:45.551666111Z
updated_at: 2026-12-03T05:12:50.141723825Z
done_at: 2026-12-03T05:12:50.141723825Z
---
Field feedback (AbsoluteX, 2026-12-03): users legitimately drive bench grids from environment variables (ZSTD_SHAPE_NS, ZSTD_SEEDS, ...). The registry itself cannot read env: worker subprocesses re-execute the same entry point with mutated environments (--worker-env, internal layout pad/copy keys) and rely on plan indexes matching the parent (lib.rs main_with contract), so env-dependent registration breaks worker dispatch. The reporter keeps the grid envs stable and documents that --compare sides must share them.

Gap: nothing records these user env keys. The binary fingerprint is unchanged by env values, so a stored result measured under one grid value resumes (byte-identical numbers) and pairs in compare under a different grid value — silently wrong for env-dependent benches. RunMeta records argv (redacted) but no general environment.

Fix shape: `--track-env KEY` (repeatable) records KEY's current value in meta.json and folds it into the resume/compare identity (config_hash or a parallel env hash checked at resume and compare time), warning on mismatch. This gives env-dependent suites a way to opt their grid knobs into the correctness the cache assumes.
