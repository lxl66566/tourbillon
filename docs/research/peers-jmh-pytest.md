# JMH and pytest-benchmark: measurement-technique inventory for tourbillon

> Historical snapshot: written against the tree at research time; facts about external projects hold as written, while tourbillon-specific references (code paths, documents) may have drifted since.

Research for the tourbillon benchmark framework. Sources read in sparse clones (deleted after research):

- JMH, `openjdk/jmh` master: `jmh-core` (runner, results, statistics, util) and `jmh-samples`.
- pytest-benchmark, `ionelmc/pytest-benchmark` master: `fixture.py`, `plugin.py`, `stats.py`, `table.py`, `session.py`, `utils.py`, `storage/file.py`.

Tourbillon cross-references checked against the working tree: `docs/DESIGN.md`, the layout-confirmation design review (a note since removed from the tree), `tourbillon/src/engine/{solo,compare,stats}.rs`.
All claims cite code; where a circulated doc claim could not be confirmed in code, it says so.

## 1. JMH (Java Microbenchmark Harness)

### 1.1 The fork model

`@Fork` (`jmh-core/src/main/java/org/openjdk/jmh/annotations/Fork.java:51-54`) carries `value()` (measurement fork count) and `warmups()` (forks whose results are discarded), plus per-benchmark JVM executable/args overrides.
Defaults do not live in the annotation but in `runner/Defaults.java`:

- `MEASUREMENT_FORKS = 5` (`Defaults.java:88`), `WARMUP_FORKS = 0` (`Defaults.java:93`)
- warmup: 5 iterations x 10 s (`Defaults.java:43,58`); measurement: 5 iterations x 10 s (`Defaults.java:63,78`)

A default JMH benchmark therefore costs 5 forks x (50 s warmup + 50 s measurement), roughly 8+ minutes of pure sampling per benchmark — the fixed-budget rigidity tourbillon rejects. What matters below is what that cost buys.

What forking defends against, in JMH's own words and code:

- **Profile pollution.** `JMHSample_12_Forking.java:46-50`: "JVMs are notoriously good at profile-guided optimizations. This is bad for benchmarks, because different tests can mix their profiles together, and then render the 'uniformly bad' code for every test."
- The sample's demonstration: two identical counter classes measured in one JVM with `@Fork(0)`; Counter1 is fast alone, then slow again after Counter2 ran in the same JVM, while the forked runs are "flawless" (`JMHSample_12_Forking.java:150-152`). This is JIT profile cross-contamination; Rust has no in-process JIT, but the analog (cache/branch-predictor/allocator state left by the previous bench) is why tourbillon runs each bench in its own worker-able process line and why pairing uses fresh workers.
- **Run-to-run variance estimation.** `JMHSample_13_RunToRun.java:54-60`: "Forking also allows to estimate run-to-run variance. JVMs are complex systems, and the non-determinism is inherent... Luckily, forking aggregates the results across several JVM launches."
- The sample measures a random 0-1000 ms sleep: `@Fork(1)` produces a nonsense single-draw number, while `@Fork(5)`/`@Fork(20)` recover ~500 ms. This is the closest ancestor of tourbillon's layout-confirmation draw: process-level replication turns per-process fixed effects (JIT tiering, address layout) into a sampled variable.
- **Deoptimization, classloading, inline caches.** A fresh fork resets interpreter state, classloader order, and megamorphic call sites per trial. The `-f 0` CLI warning names the stakes: "Warning: disabling forking may have detrimental impact on benchmark and infrastructure reliability, you might want to use different warmup mode instead" (`runner/options/CommandLineOptions.java:168-170`).
- Note: the often-quoted JMH advice "be an expert or use more forks" is not in this repo's code or samples; the code-level statements are the warning above and the two samples. Docs circulate it; code does not contain it.
- **Warmup forks.** `-wf N` (`CommandLineOptions.java:174-177`, default 0): forks whose iterations "are not counted towards the benchmark score". `Runner` loops `totalForks = warmupForkCount + forkCount` (`runner/Runner.java:621-625`) and discards warmup forks at `Runner.java:682` (`if (!warmupFork) results.put(...)`). Purpose: a paid-up-front discarded trial absorbing first-fork anomalies (harness classloading, OS page cache warmup).

### 1.2 Iteration structure

Each fork runs warmup iterations then measurement iterations; each iteration is a fixed time window (default 10 s) in which the body is called back-to-back. `SYNC_ITERATIONS = true` by default (`Defaults.java:103`): worker threads spin on dummy work until all reach steady state before the window starts — "there are no guarantees the worker threads will start at the same time... skewing the result" (`JMHSample_17_SyncIterations.java:60-68`); disabling it draws "***WARNING: Synchronize iterations are disabled!***" (`runner/format/TextReportFormat.java:119-123`).

### 1.3 Modes (`annotations/Mode.java:36-100`)

- `thrpt` (Throughput): ops/time accumulated over the window.
- `avgt` (AverageTime): window duration / ops; inverse of throughput, different aggregation.
- `sample` (SampleTime): per-op latencies sampled within the window into `SampleBuffer` (`util/SampleBuffer.java:33-53`) — an HDR-histogram-style bucketed counter (power-of-two buckets x 10 precision bits, with a `half()` decay hook). Percentiles `p0.00..p1.00` are derivative results (`results/SampleTimeResult.java:69-76`).
- `ss` (SingleShotTime): one op per iteration, work-based; defaults change to 0 warmup / 1 measurement iteration (`Defaults.java:48,68`). For cold-start and pause measurement.

### 1.4 Multi-fork aggregation — the honest verdict

- **Pooling, not fork-level statistics.** `RunResult.getAggregatedResult()` (`results/RunResult.java:69-87`) concatenates the iteration results of all forks into one flat list; `BenchmarkResult.getPrimaryResult()` (`results/BenchmarkResult.java:64-91`) feeds every iteration's primary score through the mode's iteration aggregator. For avgt that aggregator (`results/AverageTimeResult.java:60-77`) collects per-iteration scores into a `ListStatistics`.
- **No between-fork variance is computed, and no fork-disagreement warning exists anywhere in jmh-core.** Verified by search: the only "warning" strings near results are a perf-profiler event-count heuristic (`profile/AbstractPerfAsmProfiler.java:674`). A fork with a shifted mean widens the pooled std dev — and thus the reported error — but the shift is never named or attributed. Tourbillon's confirmation draw, which *acts* on cross-process disagreement, is strictly stronger than JMH's reporting here.
- **Score and error.** With `AggregationPolicy.AVG`, score = mean of pooled iteration scores (`results/Result.java:110-115`); the printed "±" is `getMeanErrorAt(0.999)` — a t-based standard error, `TDistribution(n-1).quantile * stddev / sqrt(n)` (`util/AbstractStatistics.java:63-69`; CI builder at `AbstractStatistics.java:41-52`). The default confidence is 99.9%, hard-coded at the call sites. The headline renders as `"score ±(99.9%) unit"` (`Result.java:203-210`), and the extended print discloses the assumption: "(min, avg, max) = ..., stdev = ...; CI (99.9%): [lo, hi] (assumes normal distribution)" (`Result.java:226-240`).
  Caveat worth recording: pooled n counts *iterations*, not forks, so 5 forks x 5 iterations yields n=25 treating fork effects as ordinary within-sample noise. Honest in the variance-inflation sense only.
- **Raw data in machine output.** `jmh.json.rawData` defaults to true: the JSON result format emits raw per-iteration scores per fork and histogram data (`results/format/JSONResultFormat.java:45,109-113,159+`), alongside env/params blocks (`JSONResultFormat.java:72-82`).
- **Secondary results.** With `-prof gc`, each iteration emits `gc.count`, `gc.time`, `gc.alloc.rate`, `gc.alloc.rate.norm` (bytes allocated per op) as secondary results (`profile/GCProfiler.java:167-208`), aggregated through the same machinery and printed as "Secondary result" lines (`TextReportFormat.java:191-208`). Per-iteration GC counts make allocation bursts visible in the primary data stream.
- **Unused machinery.** `Statistics.isDifferent` is a real Welch-style t-test (`AbstractStatistics.java:57-59`, `TestUtils.tTest`), but no runner or output-format code calls it — comparison tooling in core is absent.

### 1.5 Environment honesty

`TextReportFormat.startBenchmark` (`TextReportFormat.java:62-128`) prints before every benchmark:

- JMH version; VM name/version **with a support-level triage**: "WARNING: JMH support for this VM is experimental. Be extra careful..." / "WARNING: This VM is not supported by JMH. The produced benchmark data can be completely wrong." (`TextReportFormat.java:68-77`, via `SupportedVMs.supportLevel`).
- VM invoker path, full VM options, compiler-hint warnings.
- Warmup/measurement structure (or "Warmup: <none>"), iteration timeout with a warning when the timeout is below the iteration time (`TextReportFormat.java:95-99`), thread count/layout, sync-iterations warning, mode, @Param values.
- At end of run: "REMEMBER: The numbers below are just data. To gain reusable insights, you need to follow up on why the numbers are the way they are... Do not assume the numbers tell you what you want them to tell." (`TextReportFormat.java:236-246`).

**Notably absent:** CPU model/frequency, thermal/turbo handling, pinning. JMH core does nothing about CPU frequency (verified by search; the only "frequency" hits are perf-profiler sampling frequency). Its answer to hardware nondeterminism is replication (forks) plus external profilers.

### 1.6 Benchmark death mid-run

`doFork` (`Runner.java:716-789`): child stdout/stderr drain to temp files; on non-zero exit the parent prints `<forked VM failed with exit code N>` plus the last 20 lines of both streams (`Runner.java:748-764`), then throws `BenchmarkException`. Protocol-level failures (including the per-iteration timeout `-to`, "JMH will try to interrupt the running tasks. Non-cooperating benchmarks may ignore this timeout", `CommandLineOptions.java:127-131`) propagate identically. `runBenchmark` then **clears the failed benchmark's partial results** and either rethrows (`-foe`; default `FAIL_ON_ERROR = false`, `Defaults.java:98`, `Runner.java:702-705`) or continues to the next benchmark (`Runner.java:697-710`). Net behavior: a mid-run death drops only the failed benchmark, prints a bounded diagnostic, never fabricates a score. Temp files are proactively deleted (`Runner.java:686-688`).

### 1.7 Pitfall infrastructure (samples)

- Dead-code elimination: `JMHSample_08_DeadCode.java:40-51` — returning the result routes it through Blackholes, or the optimizer deletes the work.
- Blackholes for multiple results: `JMHSample_09_Blackholes` (sink every output or DCE strikes).
- Constant folding: `JMHSample_10_ConstantFold` — hoisting a constant input folds the computation.
- Hand-written loops inside the body: `JMHSample_11_Loops.java:41-53` — "Don't buy this argument; you will see there is more magic happening when we allow optimizers to merge the loop iterations." The harness owns the loop; the body does one op.
These map to tourbillon's `black_box` at the boundary plus the harness-owned timing loop (`engine/solo.rs:13-19`: "the `dyn FnMut` closure boundary already defeats inlining for typical bodies"), already contract in DESIGN section 10.

## 2. pytest-benchmark

### 2.1 Calibration and rounds (fixed budget, adjustable loops)

`BenchmarkFixture._raw` (`src/pytest_benchmark/fixture.py:217-263`):

1. `_calibrate_timer` (`fixture.py:397-433`) measures the timer's own resolution once (`compute_timer_precision`), sets the target round time `min_time = max(--benchmark-min-time [default 5 µs, `plugin.py:178`], timer_precision * calibration_precision)`, then searches the loop count: run with `loops = 1`; if below `min_time * 5 / calibration_precision`, x10 the loops; once in the estimate zone, jump to `ceil(min_time * loops / duration)`. Result: a loop count making each timed round approximately the target time — **calibration to a fixed per-round time from a measured timer resolution, not a fixed total.**
2. `rounds = ceil(max_time / duration)` floored at `--benchmark-min-rounds` (default 5, `plugin.py:194`) with `max_time` default **1.0 s** (`plugin.py:185`). Fixed per-bench budget, JMH's design at a cheaper price point.
3. Warmup: calibration doubles as warmup. When warmup is active (`--benchmark-warmup`, default 'auto' = on for PyPy only, `plugin.py:224,232`; capped by `--benchmark-warmup-iterations`, default 100000, `plugin.py:229-243`), the calibration loop re-runs and keeps the minimum duration seen (`fixture.py:413-424`), and a warmup pass runs again before measurement (`fixture.py:238-243`).
4. Optional precision mode: with `--benchmark-precision` (default disabled, `plugin.py:201`), `_run_until_precise` (`fixture.py:265-290`) runs rounds one at a time with inline Welford, computes `rel_margin = z * stddev / sqrt(n) / mean` at `--benchmark-confidence` (default 0.99, `plugin.py:210`), and stops when `rel_margin <= precision` (`fixture.py:286`) — bounded below by `min_rounds` and above by the rounds budget. **This is exactly tourbillon's sequential stopping, offered as an option on top of a fixed budget rather than as the primary protocol** — independent validation that the approach is sound and practical.
5. `PauseInstrumentation` (`fixture.py:38-53`): every measurement phase calls `sys.settrace(None)` / `sys.setprofile(None)` and restores afterwards — measurement turns off coverage/debugger/profiler hooks in-process. JMH solves the same contamination by forking.
6. GC: rounds disable the collector when `--benchmark-disable-gc` is passed (default off), restoring prior state in `finally` (`fixture.py:140-146`).
7. `pedantic` mode (`fixture.py:200-214,293-360`): manual rounds/iterations/warmup_rounds with per-round setup/teardown — the escape hatch tourbillon answers with programmatic registration.

### 2.2 Statistics and outlier display

`Stats` (`src/pytest_benchmark/stats.py:17-190`) reports min, max, mean, stddev, rounds, median, iqr, q1, q3, ops, total, plus:

- `iqr_outliers`: count beyond Q1-1.5·IQR / Q3+1.5·IQR (`stats.py:170-183`).
- `stddev_outliers`: count beyond mean±1 sd (`stats.py:80-92`).
- `outliers`: combined display string "stddev;iqr" (`stats.py:174-176`).
- `ld15iqr` / `hd15iqr`: "Tukey-style Lowest/Highest Datum within 1.5 IQR" (`stats.py:101-129`) — one-sided fenced extremes: robust min/max that keep the fences instead of deleting anything.

The table prints every column, green/red best/worst per group, and a legend: "Outliers: 1 Standard Deviation from Mean; 1.5 IQR (InterQuartile Range) from 1st Quartile and 3rd Quartile" (`table.py:143-144`). pytest-benchmark never trims: outliers are counted, displayed, and left in the data — honesty by disclosure, vs tourbillon's honesty by trimming-with-disclosure.

### 2.3 History, comparison, honest failure

- Storage: one JSON per run, numbered `<NNNN>_<tag>.json` under `.benchmarks/<machine-id>/` (`storage/file.py:30-53`); `--benchmark-compare=NUM|glob` loads previous runs (`session.py:197-222`).
- Every saved run carries `machine_info` (node, processor, machine, python compiler/version/build, release, full `cpuinfo` dump — `plugin.py:441-465`) and `commit_info` (git describe --dirty --always, commit/author timestamps, branch — `utils.py:134-160`). At compare time, a machine_info difference prints a warning (`plugin.py:343-351`); comparison proceeds, flagged not refused.
- Regression gate: `--benchmark-compare-fail=EXPR`, EXPR = `field:5%` or `field:0.002` over `min,max,mean,median,stddev,iqr` (`utils.py:247-261`). Checks are point-statistic deltas (`PercentageRegressionCheck` / `DifferenceRegressionCheck`, `utils.py:220-244`) producing per-bench messages like "Field 'mean' has failed PercentageRegressionCheck: 5.123 > 5.000". `check_regressions` (`session.py:252-261`) collects all failures and raises `PerformanceRegression` with the itemized list, driving a non-zero pytest exit.
  Weakness worth recording: no CI, no significance test, cross-session comparison against a stored point statistic — the same weakness tourbillon's `LoadedCrossSession` path has, minus the honesty label tourbillon requires.
- Comparison tables render stored vs current rows with per-metric deltas colored green/red (`table.py:256-257`, and the `CompareBetweenResults` class, `table.py:147-260`).

## 3. Adoptable into tourbillon

Numbered by value. Goals: E = reduce measurement error, H = report honestly, S = keep speed. "Cost" = estimated extra wall time per bench.

1. **Direction+magnitude agreement across confirmation draws.** Mechanism: require the second draw to agree in sign *and* magnitude (`|pct1-pct2| <= tol * max(|pct1|,|pct2|)`), not just verdict enum equality. JMH's pooling never even detects disagreement (`RunResult.java:69-87`), so tourbillon is already ahead; this upgrade makes the draw worth its cost. Goals: E. Cost: 0 (same draws, better predicate). Tourbillon: not present (`engine/compare.rs:896+` compares verdicts only). Top code-level change this research motivates.
2. **Report the draw distribution, not a single bit.** When the confirmation draw disagrees, emit both draws' pct and CI and a stop reason (`unconfirmed` vs `cap`) instead of folding into one `inconclusive`. JMH's counterexample — pooled forks with no attribution — is exactly what to avoid (review findings F3/F5). Goals: H. Cost: 0 (data already collected). Tourbillon: partial (draw happens; nothing about either draw is reported).
3. **Measure the timer's actual resolution at run start and calibrate against it.** pytest-benchmark's `min_time = max(min_time, timer_precision * calibration_precision)` (`fixture.py:397-406`) is the model. Tourbillon's probe clamps at 1 µs (tango-derived) but never measures `Instant`'s real granularity; a one-time ~100-call precision probe (< 1 ms) makes `slice_ns` auto-adjustable and `too_fast` detection exact. Goals: E. Cost: < 1 ms per run. Tourbillon: not present. Cheap; adopt.
4. **Configurable confirmation draws with honest survival framing.** JMH exposes fork count per bench and its sample 13 shows K=5/K=20 recovering a noisy effect that K=1 misreports. A `--confirm-draws` knob (default 1) buys p^K false-verdict survival for strict gates; the review's table quantifies it. Goals: E. Cost: K-1 extra draws at ~1x the first draw each (plus 2 process spawns for replay compares). Tourbillon: single draw only.
5. **Budget the confirmation draw on the cap's clock plus a spawn-cost floor.** JMH's accounting is trivially consistent because every iteration is a fixed 10 s window; tourbillon currently compares first-draw wall time (incl. probes) against a sample-time cap (review F4). Goals: S (prevents 10x surprises on light benches). Cost: 0. Tourbillon: bug to fix.
6. **Tukey-fenced extremes (`ld15iqr`/`hd15iqr`) as robustness signals.** Next to median/MAD, report the lowest/highest sample within the 1.5 IQR fences — directly interpretable, free from the already-sorted sample set, and no data deleted. Goals: H. Cost: 0. Tourbillon: trimmed count exists (`Estimate.trimmed`); fenced extremes do not.
7. **Label the CI's confidence level and normality assumption, plus the per-process caveat.** JMH prints "±(99.9%)" and "CI ... (assumes normal distribution)" on every result (`Result.java:203-240`). Tourbillon's table prints a 95% CI; adopt the inline confidence label in JSON and a stated assumption, plus the layout-confirmation review's point that the CI is conditional on the current process placement. Goals: H. Cost: 0. Tourbillon: partial (confidence in DESIGN 7.2).
8. **End-of-run failure summary on non-zero exit.** pytest-benchmark raises `PerformanceRegression` with an itemized list of every regressed bench and both numbers (`session.py:252-261`, `utils.py:228-231`). Tourbillon exits 1 on any `regressed` verdict (CI-based, stronger than a point-statistic threshold) but has no explicit failure summary block. Goals: H. Cost: 0. Tourbillon: partial.
9. **Bounded crash diagnostics in the JSON document.** JMH prints the child's exit code plus last 20 lines of stdout/stderr and drops only the failed benchmark (`Runner.java:748-764,697-710`). Tourbillon aborts the comparison with a diagnostic (DESIGN 5.1) and resumes other benches, but the stderr tail and a distinct `confirmation: {status: failed}` record (review F2) are missing. Goals: H. Cost: 0. Tourbillon: partial.
10. **machine_info drift warning at load time.** pytest-benchmark warns when the stored run's machine_info differs from the current machine (`plugin.py:343-351`). Tourbillon stores host info in `meta.json` and refuses cross-machine comparison outright (stronger); the adoptable nuance is warning when host info changed under the same machine key. Goals: H. Cost: 0 (string compare). Tourbillon: partial.
11. **Per-op allocation count as a secondary result.** JMH's `gc.alloc.rate.norm` (bytes/op, `GCProfiler.java:193-206`) is the honest sibling of the time number. Rust analog: counting-allocator pass after sampling. DESIGN already reserves the JSON surface; post-v1. Goals: H. Cost: one extra short pass if implemented; 0 now. Tourbillon: planned/reserved, absent.
12. **Considered and rejected: warmup forks** (JMH `-wf`, `Runner.java:621-682`). A discarded full first run would absorb first-run anomalies, but tourbillon's probe already discards a priming call and its own timings (DESIGN 4.1); cost (~1 extra run) buys little for a deterministic native harness. Goals: S. Cost: ~1x run. Reject.
13. **Considered and rejected: JMH's fixed time-window iteration structure** (10 s x 5 + 5, 5 forks ≈ 8 min/bench, `Defaults.java:43-88`). Everything adoptable above is compatible with adaptive stopping; pytest-benchmark's optional precision mode (`fixture.py:265-290`) independently validates that sequential stopping works, and its default-disabled state shows most ecosystems dare not make it default. Tourbillon's adaptive protocol is the advantage; keep it.
14. **Already equivalent — no action:** raw sample persistence (JMH `jmh.json.rawData`, tourbillon DESIGN 6.3), black_box/DCE defenses (samples 08-11 vs DESIGN 10), harness-owned timing loop, per-bench process isolation, precision-gated stopping (pytest-benchmark vs DESIGN 4.2), min-rounds floor (BATCH_LEN=4), GC-disable n/a (no GC in Rust; counting covered by 11).

Top items: 1, 2, 3, 4, 5, 6 — all zero or near-zero wall-time cost, none touch the adaptive-stopping speed advantage.
