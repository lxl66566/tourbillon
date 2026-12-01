# Peer framework research: synthesis and adoption decisions

> Historical snapshot: written against the tree at research time; facts about external projects hold as written, while tourbillon-specific references (code paths, documents) may have drifted since.

Covers eight frameworks beyond the already-researched tango (`tango.md`) and criterion 0.8.2's comparison method (the layout-confirmation design review (a note since removed from the tree)):

- `peers-criterion-divan-nanobench.md` — criterion's solo protocol (warm-up overshoot, linear iteration ramp, quick mode, slope estimator), divan (tuning stage, loop-overhead subtraction, no A/B at all), nanobench (clock-driven epochs, err%, paired compare, anti-peeking pilot).
- `peers-hyperfine-gbench-counters.md` — hyperfine (env randomization, getrusage, Iglewicz-Hoaglin outlier census), google benchmark (repetitions, random interleaving, scaling-governor warning), gungraun (ex-iai-callgrind, deterministic counters).
- `peers-jmh-pytest.md` — JMH's fork model and pooled-fork aggregation, pytest-benchmark (timer calibration, precision mode, honest regression failure).

## What the survey confirmed

- Nothing surveyed beats adaptive stopping on the speed axis: hyperfine fills 3 s with a floor of 10 runs, gbench grows iterations against a 0.5 s heuristic, criterion runs 3 s warm-up + 5 s measurement (with up to 2x warm-up overshoot), JMH defaults to ~8 min per benchmark. pytest-benchmark ships sequential stopping as an opt-in (`--benchmark-precision`), which independently validates the design without anyone daring to default it.
- divan has no A/B mode at all and no uncertainty of any kind (four point estimates). criterion's comparison is unpaired post-hoc bootstrap against stored samples. hyperfine prints bold factor claims with no in-binary test. Tourbillon's interleaved pairing with CI-position verdicts is ahead of every peer.
- JMH — the framework with the closest ancestor of our layout confirmation (forks) — pools all forks' iteration scores into one sample set and computes no between-fork variance (`RunResult.java:69-87`); a fork with a shifted mean just widens the pooled error, never named. Our draw-then-compare is already stronger; the gap is that we compare a single verdict bit and report nothing about either draw.

## Adopt (ordered by value; all zero or near-zero wall cost unless noted)

1. **Sign+magnitude agreement in the confirmation draw** (review F5). `second == first` on the verdict enum validates the sign and leaves the headline pct as unreliable as before. Require `|pct1 − pct2| ≤ tol · max(|pct1|, |pct2|)`. Zero cost.
2. **Confirmation budget on the cap's clock plus a spawn floor** (review F4). The first draw's wall time (probes included) is currently gated against a sample-time cap; the redraw additionally pays two process spawns. Gate on sampled time + a fixed spawn floor and state the real cost honestly.
3. **Confirmation surfacing** (review F2/F3, todo `layout-confirm-surface`). A failed redraw currently keeps the verdict with one stderr line; `inconclusive` conflates cap-hit with unconfirmed. Record a confirmation status (confirmed/unconfirmed/failed/skipped) with both draws' pct and CI in JSON, a stop reason (`cap` | `unconfirmed`) next to `inconclusive`, and an e2e test provoking the downgrade.
4. **Randomized env-size padding on worker spawns** (Mytkowicz 2009, via hyperfine's `HYPERFINE_RANDOMIZED_ENVIRONMENT_OFFSET`). Pad both workers of a draw with the same random-length env var: the pair stays fair, and draws sample the intra-page placement component that ASLR's page-granular shifts never touch. Directly strengthens the weak one-draw confirmation (review F1). Zero cost.
5. **Measured timer resolution at startup** (divan, nanobench, pytest-benchmark all measure it). `TIMER_TICK_NS = 1.0` and the 1 µs probe clamp are fiction on coarse clocks (VMs) and over-floors on fine ones. One ~1 ms probe feeds the Tukey IQR floor, `too_fast` detection, and the default slice; nanobench's entire speed profile comes from sizing epochs as `clock_resolution × 1000`.
6. **Once-per-run environment stability check** (nanobench sysfs governor/turbo/scaling, gbench's scaling warning) → warning line + `meta.json` field. ~1 ms once.
7. **getrusage distortion signal** (tango's idea, hyperfine's per-run user/system time): warn when kernel time is a significant fraction of wall time. Two syscalls per bench.
8. **Surface sample extremes** (hyperfine's min/max columns, pytest-benchmark's `ld15iqr`/`hd15iqr` Tukey-fenced extremes). The minimum is the least-contaminated single wall-clock number; raw samples are already persisted, so this is a reporting change only.
9. **`--confirm-draws K`** (JMH's fork-count knob; its sample 13 shows K=1 misreporting what K=5 recovers). Default 1; strict gates pay K−1 extra draws for p^K false-verdict survival.
10. **Document what the 95% CI covers under sequential stopping** (nanobench's anti-peeking argument: their simulation shows two-stage pilot+discard covering 96.0% at nominal 95% vs 92.9% for stop-on-one-growing-sample). Our batch granularity (checks every 4 samples/pairs) softens this but does not remove it. DESIGN must state what the interval means; pilot-then-discard is the candidate fix for tight precision targets.

## Considered and rejected

- **Slope-through-origin estimator** (criterion's `typical()`): exploits a varying iteration ramp; our fixed-iters design has no regression to run. Fixed-iters + per-iteration normalization stands; loop overhead is handled below.
- **Loop-overhead subtraction from wall samples** (divan): the subtracted quantity is a noisy minimum and nanobench deliberately refuses it for wall time. At most a reported diagnostic later; at `iters ≥ 1000` the bias is < 0.1%.
- **Epoch-length iteration jitter** (nanobench's `1 + 0.2·random`): breaks per-sample comparability of a fixed-iters run. A batch-pacing jitter preserves it, but touches the pairing loop; revisit only with evidence of periodic-noise lockstep.
- **JMH-style fork pooling / warmup forks**: pooling is the dishonesty we are fixing; warmup forks buy nothing for a deterministic native harness whose probe already discards a priming call.
- **Bench-order shuffle in solo** (gbench issue #1051, ~40% variance reduction): targets temporal carryover, not placement, and makes single runs order-dependent. Revisit only if solo gains a cross-run comparison story.
- **Counter mode** (gungraun): deterministic `Ir`/cache-miss counts are the strongest known answer to the link-time bias that no fresh-address draw can see, but they need a runner binary, entry-point toggling, non-inlined benches, and Valgrind — a framework, not a flag on a lean wall-clock harness. Stays a documented non-goal with gungraun named as the complementary tool; the JSON schema keeps additive room for a future `counters` object.
- **In-binary `perf_event_open` counters** (hyperfine, gbench): Linux-only surface and unsafe code for one platform; credible post-v1 as an annotation explaining suspicious verdicts.
- **MdAPE-style err% column** (nanobench): we report a CI plus MAD already; the missing piece (an "unstable" flag with a suggested fix) folds into the timer-resolution and environment-signal work.

## Priority mapping to todos

Round 1 (this round, on top of the staged layout confirmation): items 1-4 — the confirmation upgrade (sign+magnitude, sample-clock budget, status surfacing, e2e) and the env-size padding, landing with todo `layout-confirm-surface` done. Items 5-10 are recorded as open todos for later rounds; none touches the adaptive-stopping speed advantage.
