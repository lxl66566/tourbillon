---
id: loaded-regression-exit-code
description: "decision: loaded cross-session 'regressed' verdicts are low-confidence (drift/layout luck not cancelled) yet still set exit 1; gate or add a knob?"
status: done
priority: 2
type: decision
created_at: 2026-12-03T03:20:30.015576151Z
updated_at: 2026-12-03T04:34:13.593691526Z
done_at: 2026-12-03T04:34:13.593691526Z
---
The Windows CI failure of loaded_comparison_when_baseline_bin_is_gone showed a +106% layout-luck flip on a byte-identical arm (ab/layout/baseline) failing the run via the exit-1-on-regressed policy, while --noise-threshold is capped below 100%.

Current state: test worked around it by skipping ab/layout in the compare run (commit pending); product behavior unchanged.

Options to settle:
- keep exit 1 (exit is the point of --compare) and document the low-confidence caveat;
- exclude CompareMode::LoadedCrossSession regressions from the exit code;
- add --fail-on/--no-fail-on-regressed knob.

2026-12-03 maintainer verdict: add a knob — make the regressed-exit behavior configurable instead of hardcoding either side. Scope for the implementation task: a CLI flag (naming in the --fail-on-regressed / --no-fail-on-regressed family) controlling whether a regressed verdict sets exit 1, defaulting to the current behavior (exit 1) so existing CI setups are unaffected; the low-confidence caveat of LoadedCrossSession still gets documented on the report surface. Cross-session regressions keep reporting in the table either way; only the exit code is gated.