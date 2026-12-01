---
id: report-lane-doc-cross-check
description: "Post-merge doc check: report-lane docs reference lane-A features (--no-replay, cross-machine refusal, toolchain annotation)"
status: done
priority: 2
type: task
tags: [review]
assignee: lane-report
created_at: 2026-12-02T08:36:01.366338798Z
updated_at: 2026-12-02T09:44:33.706519224Z
done_at: 2026-12-02T09:44:33.706519224Z
---
Cross-lane dependency flagged by the report lane (P2-23 alignment):

- DESIGN 6.6 keeps `--no-replay` in the loaded-comparison trigger list (line ~170) because lane A is implementing it now; if lane A's implementation renames or drops the flag, update that line (and add it to the 7.3 flag list if it ships).
- README.md/README-zh_CN.md 'Cross-machine comparisons are rejected' stays as the documented direction pending lane A's host-id cross-machine refusal; usage.md line 83 says the same.
- The run document now carries toolchain (null today, best-effort), host os/arch, argv, bench_ids, config_hash, session_end. If lane A fills meta.json's toolchain annotation (rustc -vV probing), json_run_info in lib.rs should share the same value instead of hardcoding None.
- cli.rs `--gc` help still says 'keeping the newest n fingerprints' while it only prunes cached executables (review P2-34, owned by another lane); usage.md already states the correct semantics.