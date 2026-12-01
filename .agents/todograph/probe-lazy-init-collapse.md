---
id: probe-lazy-init-collapse
description: probe collapses to iters=1 when the first body call includes one-time lazy init, defeating its warm-up role
status: done
priority: 1
type: task
assignee: lane-probe
created_at: 2026-12-01T17:34:46.34691284Z
updated_at: 2026-12-01T17:38:09.46314297Z
done_at: 2026-12-01T17:38:09.46314297Z
---
Found while porting the zstdx corpus benches (32 MiB payloads behind `LazyLock`).

# Problem

The probe's doubling search converges to `iters = 1` as soon as one measured call exceeds `--slice` (default 5 ms). When the first body call includes one-time lazy initialization (reading a multi-MiB corpus into a `LazyLock`, building a reused buffer), the probe's first rounds are dominated by that init, per-iter stays above the slice, and the whole run samples single calls with the probe as the only warm-up. The README's claim "a one-time init amortizes away across samples and the probe catches the steady state" does not hold once the init call alone exceeds the slice.

# Evidence

zstdx corpus cell first call ~15 ms (LazyLock file read) > 5 ms slice, so every corpus-backed cell ran `iters = 1` in both solo and compare-worker mode. Solo numbers still looked stable on quiet cells, but each sample is a single cold-ish call, and the compare worker protocol inherits the same collapse (both sides probe, take min iters).

# Direction (implementer's call)

Candidate ideas: drop the first probe measurement round before the doubling search, add an untimed priming call before probing (contract change: needs care because "everything in the body is timed" is documented), let the probe discard the first timing and re-estimate from the second, or document the pattern and provide an escape hatch (e.g. per-bench setup hook that is allowed to prime lazy state outside timing). Whatever the choice, the steady-state contract for first-call-expensive bodies should become a test, and the README/skills wording should match the implemented behavior.
