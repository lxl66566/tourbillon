# Research: executable-lane benchmark frameworks (hyperfine, google benchmark, iai-callgrind)

> Historical snapshot: written against the tree at research time; facts about external projects hold as written, while tourbillon-specific references (code paths, documents) may have drifted since.

Read-only research for tourbillon, 2026-12.

Sources studied in sparse clones (deleted afterwards):

- `sharkdp/hyperfine` @ `c516152`
- `google/benchmark` @ `9fe0854`
- `iai-callgrind/iai-callgrind` @ master (v0.20.1)

The iai-callgrind repository has been renamed **gungraun**; its crate and workspace are all-`gungraun-*` now. Tourbillon's DESIGN already names gungraun as the deferred "benchmarks of the harness itself" lane, so the rename is worth knowing. File references are given as `file:line` from the cloned master; line numbers drift, names do not.

Judgment targets, from the task:

- (a) reduce measurement error
- (b) report honestly
- (c) keep the speed advantage (adaptive stopping, no fixed budgets)

Existing tourbillon mechanisms were checked against `engine/solo.rs`, `engine/compare.rs`, `engine/stats.rs`, `engine/probe.rs`, `lib.rs`.

## 1. hyperfine (command-level A/B tool, Rust)

### Execution model

- Blockwise sequential: command 1 is measured fully (all runs), then command 2, etc. (`src/benchmark/scheduler.rs:24-30` — each `Benchmark::run` pushes into `self.results`, and later benchmarks receive `self.results.first()` as the reference).
- **No interleaving and no paired statistics.** Comparison is a post-hoc ratio of the two block means.
- Any machine drift between the command-1 block and the command-2 block lands in the comparison uncorrected — the exact gap tourbillon's replay interleave fills.

### Warmup and run count

- `--warmup N`, default **0** (`src/options.rs:235`: `warmup_count: 0`).
- Warmup timings are discarded: the warmup loop runs `let _ = self.executor.run_command_and_measure(...)` — the `Measurement` is dropped, not pushed into the statistics (`src/benchmark/mod.rs`, warmup phase).
- Run count is budget-driven: one initial timed run is kept as the first sample, then `runs_in_min_time = min_benchmarking_time / (run_time + overheads)`, clamped to `[--min-runs (default 10), --max-runs]` (`src/benchmark/mod.rs`, "Determine number of benchmark runs"; `src/options.rs` `RunBounds::default() { min: 10 }`, `min_benchmarking_time` default 3 s).
- So the *minimum* is a fixed count (10) and the *typical* shape is "fill 3 seconds"; no confidence target exists. The initial run **is** part of the reported statistics.
- `--runs N` fixes the count exactly.
- There is **no `--fast` flag** in current master; docs claiming one are stale. Only `--min-runs` / `--max-runs` / `--min-benchmarking-time` exist.

### Outliers: detected, warned, never filtered

- Iglewicz–Hoaglin **modified Z-scores** `(x_i − median)/MAD`, threshold `1.4826 × 10.0` (`src/outlier_detection.rs:13-15`, citing Iglewicz & Hoaglin 1993; implementation `modified_zscores_f64` in `src/quantity/statistics.rs`).
- Only the **first** benchmark run is tested (`src/benchmark/mod.rs`, end-of-run block: `if scores[0] > OUTLIER_THRESHOLD` → `Warnings::InitialRunOutlier`). Rationale: the first run is where cold caches bite.
- The warning text suggests `--warmup` or `--prepare` with context-aware hints depending on which options are already in use (`src/output/warnings.rs`).
- **Nothing is filtered or trimmed.** Mean and stddev are computed over all runs, outliers included. The report says the fact; the estimate keeps the bias.
- Contrast with tourbillon: Tukey-fence trimming with a persisted trimmed count is a strictly more honest estimator, at the cost of depending on the fences being right.

### Statistics and comparison output

- Per command: `mean ± stddev, min … max` rows for every selected metric (`src/output/report.rs`).
- `Stats` in `src/metric.rs` carries `count/mean/stddev/median/min/max`; the console table shows mean/σ/min/max — median is computed but only reaches exports.
- A/B: each later benchmark compares against benchmark 1's stored measurements.
- Output is `+X.X%` colored green/red **and** a factor `"(N.Nx faster)"` printed only when the change is ≥30% in either direction (`src/metric.rs` `format_change_from` / `format_factor_from`, `mean >= 1.3 * ref || mean <= 0.7 * ref`).
- **No significance test in the binary.** `scripts/welch_ttest.py` performs Welch's t-test post-hoc on a JSON export (requires scipy).
- Consequence: a bold green "+12%" line can be printed from pure small-sample noise; σ is never compared against the difference. (The tango research note's description of an in-binary Mann–Whitney U test is outdated — current master has no test at all.)

### Environment and honesty signals

- `HYPERFINE_ITERATION` env var per run: `warmup-N` during warmup, `N` during measurement (`src/benchmark/executor.rs` `BenchmarkIteration::to_env_var_value`) — lets the measured command adapt to or detect its phase.
- `HYPERFINE_RANDOMIZED_ENVIRONMENT_OFFSET`: a random-length env var, `"X".repeat(random 0..4096)` (`src/util/randomized_environment_offset.rs`), set on **every** measured run, citing Mytkowicz 2009 ("Producing Wrong Data Without Doing Anything Obviously Wrong").
- This is a deliberate per-run randomization of a process-layout-relevant factor (environment size): run-to-run placement variance becomes sampled rather than fixed. Most directly relevant single finding for tourbillon's layout-bias problem.
- "Too fast" detection: if any run's wall time < 5 ms and a shell executor is in use, a `FastExecutionTime` warning fires (`MIN_EXECUTION_TIME`, `src/benchmark/mod.rs:41-44`). The threshold is the shell-startup calibration resolution, not the timer resolution.
- Failed commands: non-zero exit aborts the benchmark with iteration-specific context ("the first warmup run", "benchmark iteration N") unless `--ignore-failure` (`executor.rs` failure handling).
- Per-run secondary metrics, all in `Measurement` (`src/benchmark/measurement.rs`):
  - CPU user/system time via `getrusage` on Unix (`src/timer/unix_timer.rs`), `GetProcessTimes` on Windows
  - peak RSS
  - optional hardware counters — cycles, instructions, cache references/misses, branch misses — via `perf_event_open` on Linux, read in one batch (`src/timer/linux_counters.rs`, `src/timer/mod.rs`); macOS via a separate path
- The `--metrics` flag selects which metrics are reported; outlier detection follows the primary metric (`measurement.rs` `modified_zscores`).
- Shell overhead accounting: `ShellExecutor::calibrate()` runs the empty shell 50 times, averages, and **subtracts** the mean spawn time from every subsequent measurement (`src/benchmark/executor.rs` `calibrate` / `time_overhead`). The same overhead enters the run-count estimate (`min_benchmarking_time / (time + overheads)`).
- Exports: markdown/CSV/JSON written incrementally after each command so a later crash does not lose earlier results (`src/benchmark/scheduler.rs` `run_benchmarks` — "we would risk losing them"); box/whisker and histogram plots live only in external Python scripts (`scripts/plot_whisker.py` etc.), not in the binary.

### Docs vs code

- README examples (`--warmup 3`) vs default 0: consistent (0 is just the default).
- The in-binary significance-test story (none) vs the scripts (Welch): the README's framing of "faster" factors is pure mean ratio; anyone wanting a statistical claim must leave the tool.

## 2. google benchmark (in-process microbenchmark library, C++)

### Repetitions and aggregates

- `--benchmark_repetitions N` (default 1). Iteration count is computed **only in the first repetition**; later repetitions reuse it (`src/benchmark_runner.cc` `DoOneRepetition`: `!is_the_first_repetition → results_are_significant`).
- Repetitions are therefore comparable samples — the same reason tourbillon fixes `iters` for the whole run.
- Aggregates over repetitions need ≥2 successful runs; defaults are `mean`, `median`, `stddev`, `cv` (coefficient of variation, as a percentage) over real time and CPU time separately, plus every user counter (`src/statistics.cc` `ComputeStats`; default statistics registered in `src/benchmark_register.cc` `ComputeStatistics("mean"/"median"/"stddev"/"cv")`).
- A subtlety worth stealing conceptually: `data.iterations = successful_count` and `iteration_rescale_factor` — aggregates are explicitly labeled as statistics over N repetitions, not over M iterations, so the reported "time per iteration" of an aggregate stays per-repetition (`src/statistics.cc` `ComputeStats`).
- `--benchmark_report_aggregates_only` / `--benchmark_display_aggregates_only` separate machine file output from human display.

### Warmup

- `--benchmark_min_warmup_time` (default 0.0): "results gathered within this period are discarded and not used for reported result" (flag comment, `src/benchmark.cc:99-102`).
- The warmup phase uses the same iteration-growth machinery as measurement, but `FinishWarmUp(i_backup)` **restores the pre-warmup iteration count** — the comment warns that warmup-derived iters "may be a completely wrong guess since the warmup loops might be considerably slower (e.g. because of caching effects)" (`src/benchmark_runner.cc` `RunWarmUp`).
- Measurement itself grows iterations until `ShouldReportIterationResults`: accept when elapsed ≥ `--benchmark_min_time` (default **0.5 s**, `include/benchmark/benchmark_api.h:37`), or real time ≥ 5× min_time when CPU time is the target, or the iteration cap is hit (`src/benchmark_runner.cc` `ShouldReportIterationResults`).
- Growth multiplier: `min_time × 1.4 / last_seconds`, capped at 10× expansion when the last run was under 10% of min_time (`src/benchmark_runner.cc` `PredictNumItersNeeded`).
- This is "run until a heuristic time budget says the number looks stable". No confidence machinery exists anywhere in the library.

### Random interleaving — why it exists

- `--benchmark_enable_random_interleaving` (default false; `src/benchmark.cc:113-116`).
- Mechanism (`src/benchmark.cc` `RunBenchmarks`): build `repetition_indices` — one entry per repetition of every benchmark in the binary — then `std::shuffle` with `std::mt19937(random_device())` and execute repetitions in that shuffled order.
- The code comment only links issue #1051; the in-repo rationale is `docs/random_interleaving.md`: "randomly interleaves repetitions of a microbenchmark with repetitions from other microbenchmarks in the same benchmark test. Data shows it is able to lower run-to-run variance by 40% on average."
- The mechanism it attacks: when many benchmarks run in one process in a fixed order, each benchmark's repetitions are contiguous in time, so any slowly varying machine state (frequency, thermal, cache/allocator pollution left by the previous benchmark) is a fixed effect on that benchmark. Shuffling spreads the drift across all benchmarks' repetitions instead of concentrating it on the last ones.
- Two precise observations for tourbillon:
  - Interleaving is at **repetition** granularity, not sample granularity — far coarser than tourbillon's lock-step pair loop.
  - It does **not** address code placement: all repetitions still run in the same process at the same load address. The fixed layout bias (the subject of tourbillon's `layout-confirmation` review) is untouched by shuffling. Google's own docs frame the win as "system state", not layout.

### Noisy results, perf counters, dry run

- Noise handling: none beyond reporting `stddev`/`cv`. No trimming, no outlier warning, no CI. The user adds repetitions and eyeballs the cv.
- Perf counters: `--benchmark_perf_counters=CYCLES,BRANCH-MISSES,...` parsed into a `PerfCounters` group; `PerfCountersMeasurement::Start()/Stop()` take one snapshot before and after the whole measured block, with compiler memory barriers around the reads (`src/perf_counters.h:161-190`); values are reported as extra per-run counters.
- Threads + counters triggers an explicit warning that counters "will reflect the combined usage across all threads" (`src/benchmark.cc:437-446`).
- `--benchmark_dry_run`: exactly one iteration, one repetition, warmup skipped — a smoke path that never budgets real time (flag comment `src/benchmark.cc:110-112`; `BenchmarkRunner` ctor zeroes in `src/benchmark_runner.cc`).
- Environment warnings at report time: `"***WARNING*** CPU scaling is enabled, the benchmark real time measurements may be noisy"` — derived from reading `scaling_governor` per CPU on Linux (`src/reporter.cc:89-93`, `src/sysinfo.cc` `CpuScaling`); plus a thread-affinity warning during CPU-frequency estimation.
- Notably there is **no timer-quality check and no too-fast guard**: a sub-microsecond benchmark with `min_time` just burns the 0.5 s budget.
- Allocation counting: optional `MemoryManager` runs the benchmark again for ≤16 iterations to limit the impact of one-time allocations and reports `allocs_per_iter` (`src/benchmark_runner.cc` `RunMemoryManager`, "Only run a few iterations ... to reduce the impact of one-time allocations").

## 3. iai-callgrind (now gungraun): deterministic counters

### The core idea

- Run the benchmarked code **once** under Valgrind Callgrind and read deterministic event counters instead of wall time. Instruction counts are bit-identical run to run on the same binary, so a single run suffices and CI noise disappears entirely (README: "Each Valgrind benchmark is only run once").
- No timer, no samples, no stopping rules, no warmup — the measurement is a census, not an estimate. This sidesteps the entire variance apparatus of the other two frameworks at the price of a 20–50× per-run slowdown under Valgrind and **no fidelity to the real cache hierarchy, frequency, or concurrency** — Callgrind simulates caches with configurable geometry.

### Events measured

- Base: `Ir` (I-cache reads = instructions executed). With `--cache-sim=yes` (default on: `DEFAULT_CACHE_SIM = true`, `src/runner/tool/args.rs:19`): `Dr`, `Dw`, L1/LL read/write misses `I1mr, D1mr, D1mw, ILmr, DLmr, DLmw` (`crates/gungraun-runner/src/api.rs:872-910`).
- With `--branch-sim=yes` (opt-in): conditional branches executed/mispredicted, indirect branches executed/mispredicted (`api.rs:271-277`).
- **Fixed cache geometry by default**: `--I1=32768,8,64 --D1=32768,8,64 --LL=8388608,16,64` (`CallgrindArgs::default`, `src/runner/callgrind/args.rs:39-45`), with the comment that Callgrind "would take them from the CPU and make benchmark runs even more incomparable between machines" (`tool/args.rs:19-41`).
- Determinism here is a *modeling* choice: the simulated machine is fixed so counter values are comparable across runs and machines — the opposite of tourbillon's "cross-machine comparison is refused because the machine is real".
- Derived metrics: `EstimatedCycles = l1_hits + 5 × l3_hits + 35 × ram_hits` (Itamar Turner-Trauring's cycle-cost formula, cited to pythonspeed.com; `src/runner/callgrind/mod.rs` `CyclesEstimator::calculate`) plus L1/LL/RAM hit rates and per-level miss rates (`src/runner/callgrind/model.rs` `make_summary`). A crude but deterministic proxy for time, sensitive to cache behavior in a way `Ir` is not.

### Baseline comparison and regression gating

- Baselines are saved summaries; each run reports `current|baseline (change)` per event with diff percentage and factor (`summary/model.rs` `MetricChange { diff_pct, factor }`; output examples throughout `crates/gungraun/src/common.rs` docs, e.g. `Instructions: 3785|3785 (No change)`, and `N/A` + `*******` markers for new baselines).
- Regression checks: default **soft limit is `Ir` ±10%** (`src/runner/callgrind/regression.rs:17-18`); per-event hard limits are absolute counts; `fail_fast` optional; a failed check exits non-zero.
- Absolute-count hard limits are natural when the metric is an exact census — a wall-clock tool cannot express "regressed by ≥ 10_000 instructions" because its base unit is noisy. Tourbillon's percentage CI verdicts are the wall-clock-appropriate equivalent.
- Overhead accounting, two lanes:
  - Callgrind lane: `--toggle-collect=<bench fn>` + `--collect-atstart=no` — collection switches on only inside the benchmark function, so setup/teardown/harness events are **structurally excluded** from the census (`args.rs:133-135`, `docs/src/benchmarks/library_benchmarks/custom_entry_point.md`). The harness keeps the bench fn non-inlined so the toggle point survives codegen. This is the analog of tourbillon's "setup runs outside every timing loop".
  - perf lane (`PerfRunMode`): `DefaultCalibrate` runs perf **without** the benchmark first to measure harness overhead ("the mean calibration metrics are subtracted from the final benchmark metrics"); `Calibrate(Duration)` tunes the sampling window; `Direct` skips calibration when self-cost is negligible (`crates/gungraun/src/common.rs:27-72`).
- Honesty discipline worth noting: perf's JSON field `"variance"` is deliberately renamed because "the value is not a statistical variance" — it is relative standard error (`metrics/model.rs:158-165`).

### Tradeoffs

- No wall clock: cannot answer "how long", only "how much work". A change that alters cache locality in ways the fixed-geometry simulation misses, or that matters only under real memory-system contention, is invisible. `EstimatedCycles` is a heuristic, not a measurement.
- Valgrind dependency (large, painful to cross-compile, absent on Windows), single-threaded guest execution, per-run wall time multiplied 20–50× — although one census usually beats N timed runs of a noisy harness.
- Determinism means no CI-noise story is needed, but also that no drift story is possible: the tool cannot see the machine at all.

## 4. Adoptable into tourbillon

Each item: mechanism → goal (error = measurement error / honesty = honest reporting / speed = keep the speed advantage) → wall-time cost per bench → status in tourbillon today.

1. **Randomized environment-size padding on worker spawns.**
   - Mechanism: hyperfine's `HYPERFINE_RANDOMIZED_ENVIRONMENT_OFFSET` (Mytkowicz 2009): a random-length (0..4096) env var set on every measured run.
   - Goal: error (layout bias).
   - Adoption shape: pad both compare workers' environments to the same random length per draw, so a pair stays fair while different draws sample different placements. This widens what tourbillon's layout-confirmation draw actually varies: ASLR shifts whole pages, but env-size changes shift the initial stack and everything below it, sampling intra-page placement effects ASLR never touches.
   - Wall-time cost: ~0.
   - Status: not present. Directly strengthens the F1 weakness documented in the layout-confirmation design review (a note since removed from the tree); the same lever class as duplicate-bodies but without codegen tricks.
   - Caveat: a link-time-fixed bias component (loop alignment, I-cache sets) still reproduces in every draw; padding does not replace the multi-draw knob, it multiplies what each draw varies.
2. **CPU-time distortion signal via `getrusage`.**
   - Mechanism: hyperfine measures user/system time per run; the tango research note already flagged the warning variant (>5% kernel time → warn).
   - Goal: honesty.
   - Adoption shape: accumulate `ru_utime`/`ru_stime` around the solo sampling loop; a note + JSON field when system time exceeds a fraction of wall — "your measurement includes kernel noise".
   - Wall-time cost: two syscalls per bench (~µs).
   - Status: not present.
3. **Off-CPU detection: per-batch CPU-time delta.**
   - Mechanism: hyperfine's per-run user+system times make descheduling visible: CPU delta far below wall delta means the process was preempted.
   - Goal: error + honesty. Flag the batch rather than relying on Tukey fences to absorb preemption.
   - Wall-time cost: one `getrusage`/`GetProcessTimes` per batch (~µs).
   - Status: not present. Optional refinement of item 2 rather than a separate must-have.
4. **CPU scaling governor check.**
   - Mechanism: google benchmark reads `scaling_governor` per CPU on Linux and prints a noise warning (`reporter.cc:89-93`, `sysinfo.cc` `CpuScaling`).
   - Goal: honesty.
   - Adoption shape: once per run; non-`performance` governor → warning line + field in `meta.json` (host info is already persisted there).
   - Wall-time cost: ~0, once per run.
   - Status: partially — `meta.json` records host info but no scaling check exists.
5. **Shuffle bench execution order in solo mode.**
   - Mechanism: google benchmark's random interleaving (`benchmark.cc` repetition-index shuffle; issue #1051 reports 40% average run-to-run variance reduction) exists because bench N-1's leftover state (allocator arenas, warmed caches, frequency) is a fixed effect on bench N when order is fixed.
   - Goal: error.
   - Adoption shape: a per-run shuffle turns that carryover into sampled variance across runs.
   - Wall-time cost: 0.
   - Status: not present.
   - Caveats: it makes single-run results order-dependent (record that the run shuffled), and unlike gbench's trick it does not touch placement. Modest value — worth doing only when solo reports gain any cross-run comparison story.
6. **A probe-only dry-run smoke path.**
   - Mechanism: gbench `--benchmark_dry_run` runs one iteration, one repetition, skips warmup — catches broken or non-measurable benches without budgeting real time.
   - Goal: speed (CI), honesty (fail fast).
   - Adoption shape: a `--probe-only` mode running the doubling probe per selected bench, diagnosing `too_fast` without spending `--max-time`.
   - Wall-time cost: roughly one slice (~5 ms) per bench.
   - Status: no equivalent (`--list` does not execute). Low priority; the CI smoke job in DESIGN section 12 with wide `--precision` covers most of the need.
7. **NOT adopted: fixed-budget run counts.**
   - hyperfine: 3 s fill + floor of 10 runs. gbench: 0.5 s `min_time` + 1.4× growth heuristic.
   - Tourbillon's confidence-targeted sequential stopping (DESIGN 4.2/5.3) strictly dominates both: a 10-run floor is pure waste on an obvious answer, and a time-budget heuristic stops on elapsed seconds, not on evidence.
   - Recorded as a confirmed non-adoption: nothing in the surveyed tools beats adaptive stopping on this axis.
8. **NOT adopted: post-hoc unpaired significance testing.**
   - hyperfine prints factor claims with no test in the binary (Welch lives in a Python script); gbench prints stddev/cv and stops. Tourbillon's CI-based verdicts with separate significance/practical thresholds are already ahead of both.
   - Recorded so the absence of a reporting trick worth copying is an examined conclusion, not an oversight.
9. **Counter mode (`--counters` verification): out of scope for tourbillon.**
   - Judgment as asked: as a *mechanism*, deterministic counters are the strongest known answer to tourbillon's weakest point — the confirmation review's F1, "link-time components invisible to every fresh-address draw" — because instruction counts are placement-insensitive by construction and answer "did the work change" independently of wall clock.
   - As a *product*, it cannot be a tourbillon flag: gungraun needs a separate runner binary, `--toggle-collect` entry-point scoping, deliberately non-inlined bench functions, a Valgrind dependency, and fixed simulated cache geometry — a framework architecture, not a mode of a lean wall-clock harness. It contradicts the lean/speed/no-external-tool goals.
   - Right placement: a documented non-goal (DESIGN section 1 already defers it), with the README naming gungraun as the complementary tool for "did the algorithm change" verification, and the JSON schema's additive-fields contract kept so a future `counters` object can land without a version bump.
   - Estimated cost if ever attempted: one Valgrind run per bench (tens of ms to seconds), zero on every normal run.
10. **Carry-over validation for the confirmation's cost model.**
    - Both surveyed frameworks are careful to never let overhead estimates contaminate measured samples: gbench discards warmup-derived iteration counts (`RunWarmUp`/`FinishWarmUp`), hyperfine keeps shell calibration in a separate lane from timed runs.
    - Tourbillon matches this in the probe (probe timings never enter the estimate), but the layout-confirmation review's F4 found a mixed-clock bug of exactly this family — wall-clock confirmation cost gated against a sampling-time cap.
    - This is validation that F4 is real and worth fixing, not a new mechanism; fixing it costs no wall time.
11. **Surface min/max alongside the estimate.**
    - Mechanism: hyperfine's `min … max` columns; gbench's median/stddev/cv aggregates. The minimum is the least-contaminated single number in wall-clock sampling (tango's blog data: minimum stabilizes with ~100 paired observations vs ~1000 unpaired).
    - Goal: honesty. Tourbillon persists raw samples, so min/max are recomputable, but neither the estimate type nor the table surfaces them.
    - Wall-time cost: 0 at measurement time.
    - Status: not present; needs a `types.rs` change request (frozen during the parallel phase) — post-v1, JSON-additive (`min`/`max` fields).
12. **`EstimatedCycles`-style derived heuristics: not adoptable without the counter substrate** (item 9). Gungraun's `l1 + 5×l3 + 35×ram` formula is recorded here so the idea is not lost if hardware counters ever land.
13. **`perf_event_open` hardware counters in-process.**
    - Mechanism: hyperfine (`linux_counters.rs`) and gbench (`perf_counters.h`) read cycles/instructions/cache-misses/branch-misses in one batched read around the measured block.
    - Goal: error + honesty — make a suspicious wall-clock verdict *explainable* (I-cache misses, branch misses) rather than merely confirmed.
    - Wall-time cost: one batched read per sample (~µs); Linux-only; may need permissions.
    - Status: not present, not in DESIGN's v1 surface. Out of scope for v1 (platform surface + unsafe code for one platform); credible post-v1 as an optional annotation on `improved`/`regressed` verdicts. Listed so the decision is on record rather than implicit.

### Verdict on the three goals

- Error: the only genuinely new levers found are the Mytkowicz env-size randomization (item 1) and order shuffling (item 5). Everything else tourbillon already has in stronger form — paired interleaving vs hyperfine's blocks, confidence stopping vs both, probe-warmup vs gbench's warmup phase, Tukey trimming vs hyperfine's warn-only outliers.
- Honesty: cheap signals are missing — getrusage distortion, scaling governor, off-CPU flagging, min/max surfacing. All near-zero cost.
- Speed: nothing in these frameworks beats adaptive stopping. hyperfine's 3 s budget and gbench's 0.5 s floor are the anti-patterns tourbillon was designed against, and this survey confirms no competitor has closed that gap.
