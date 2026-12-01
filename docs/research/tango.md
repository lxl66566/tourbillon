# Tango (bazhenov/tango) research notes for tourbillon

> Historical snapshot: written against the tree at research time; facts about external projects hold as written, while tourbillon-specific references (code paths, documents) may have drifted since.

Source studied: `bazhenov/tango` at commit `6226638` (release 0.9.0), sparse clone in temp, deleted after research. Key files: `tango-bench/src/lib.rs` (sampling + statistics), `tango-bench/src/cli.rs` (runner/compare loop), `tango-bench/src/worker.rs` (child measurement loop), `tango-bench/src/commpage.rs` (lock-step sync), `doc/commpage.md`, `doc/metrics.md`, plus the author's blog post "Paired benchmarking. How to measure performance" (bazhenov.me).

## Mechanism walkthrough

### Process architecture

Tango's compare mode runs three processes: a runner (the candidate bench binary invoked as `compare <baseline-path>`) and two children — candidate and baseline — each a spawned copy of a benchmark executable running a hidden `__worker` subcommand. Control and sample data flow over newline JSON-RPC on stdin/stdout; a small shared-memory region, the "commpage", carries only two atomic u64 cursors (per-child sample counters, bit 63 reused as a DONE flag) plus a STOP flag. The commpage exists purely to give the two children a zero-syscall, sub-microsecond per-sample barrier; the runner is passive during measurement. Cursors are padded to separate cache lines to avoid false sharing.

Two properties matter for us:

- Full isolation of the two measured functions: separate address spaces, separate processes, so cross-contamination between A and B is limited to shared machine state (frequency, thermal, memory subsystem), never private process state (heap, allocator, JIT-like warm caches of *each other's* data).
- Both children receive the same RNG seed, and `prepare_state(seed)` builds a fresh sampler per RPC call, so A and B measure identical input payloads. This seeded-state API is what makes pairing *fair* in the statistical sense (paired differences cancel input variance, not just machine drift).

### Iterations per sample

There is no warmup phase at all. The only pre-measurement work is an iteration estimate, which doubles as incidental warming:

```
# ErasedSampler::estimate_iterations(time_ms), target slice 10 ms (TIME_SLICE)
iters = 1
for _ in 0..5:
    t = max(measure(iters), 1_000ns)   # never trust sub-microsecond timings
    per_iter = max(t / iters, 1)
    next = target_ns / per_iter
    if next < 2 * iters: return next    # same order of magnitude is good enough
    iters = next
return iters
```

The runner asks both children for a 10 ms estimate and takes the minimum, clamped to at least 1: `iters = min(max(c_iters,1), max(b_iters,1))`. This count is then **fixed for every sample of the whole run** — a deliberate design decision documented in `doc/commpage.md` ("fixed iteration count per benchmark run"): constant `iters` keeps per-sample times comparable and keeps the lock-step barrier meaningful. A sample is one wall-clock `u64` (ns) covering `iters` calls of the benchmark function; each call result goes through `black_box`. The `≥1µs` clamp inside the estimate prevents absurd iteration counts from timer jitter.

Historical note: earlier tango versions offered `--sampler flat|linear|random` (flat = constant count; linear = sweep 1..max; random = uniform random count per sample, argued to be more representative of varied cache states) and a `--parallel` mode running both sides on two threads. All of that was deleted in the 0.9.0 rewrite; the README still documents `-p/--parallel`, so the docs are ahead of the code. Only flat sampling survives.

### The interleaved core loop

Per benchmark pair (candidate, baseline) with the same name:

```
# runner side
c_iters = child_c.estimate_iterations(index, seed, 10ms)
b_iters = child_b.estimate_iterations(index, seed, 10ms)
iters = min(c_iters, b_iters).max(1)
commpage.reset()
child_c.start_benchmark(index, seed, iters, budget)   # async
child_b.start_benchmark(index, seed, iters, budget)   # async
wait until both DONE or wall-clock budget expires -> commpage.set_stop()
samples_b = child_c.finish_benchmark().samples         # via JSON-RPC
samples_c = child_b.finish_benchmark().samples
pairs = zip(samples_b, samples_c)                       # pairing by sample index

# child side (worker.rs), identical structure in both processes:
sync: set own cursor = 1, spin-wait until peer cursor >= 1
while (budget_mode == samples && n < samples) or (budget_mode == time && !STOP):
    t = measure(iters)              # ns for `iters` invocations
    samples.push(t)
    set own cursor = n+2
    spin-wait until peer cursor >= n+2   # lock-step barrier
mark_done()
```

So the scheme is **strict alternation in lock-step**, not block randomization and not randomized order: in every round, child X measures its sample (nanosecond-precision timer around the whole batch) while child Y busy-spins, then they swap. Each pair (b_i, c_i) is collected back-to-back in time, which is the drift-cancellation mechanism: any machine-state change slower than one sample (frequency transitions, thermal envelopes, background load) hits both sides of the pair almost equally and cancels in the difference. The blog post proposed randomized A/B order within a run to cancel order asymmetry, but the implementation does not randomize — order is deterministic (whoever wins the start race first). A `stack-randomize` feature can offset each child's stack by a random 0..64 bytes via `alloca` to defeat address-aliasing bias; it is off by default.

Stop conditions: either a fixed sample count (`-s N`) or a wall-clock budget (`-t seconds`, **default 100 ms per benchmark pair**; README examples use `-t 1`). In time mode the runner polls every 50 ms, then sets the STOP flag; children check the flag only between samples, so a single sample can overshoot the budget. There is no per-benchmark early exit when the answer is already clear; `--fail-fast` only aborts the rest of the *suite* on the first significant regression, after that benchmark's full budget was spent.

## Statistical method

Per pair, tango forms the normalized difference `d_i = (c_i - b_i) / iters` (per-iteration nanoseconds), then:

```
mean_d = mean(d); sd_d = sample_sd(d); se = sd_d / sqrt(n)
z = mean_d / se
pct = mean_d / mean_b * 100
significant = |z| >= 2.6 and |pct| > noise_threshold
```

Details worth recording:

- **Location estimator: the arithmetic mean** of the paired differences, not median, not ratio. Tango estimates an additive difference, then converts to a percentage by dividing by the baseline mean for reporting only. All summaries (mean, variance, min, max) come from a single-pass running algorithm (Welford, cited as TAOCP Vol. 2 p. 232) — cheap, streaming, no stored raw vectors needed at report time beyond the sample arrays themselves.
- **Stopping rule: none.** This is the biggest surprise given tango's reputation for speed: the statistical test is entirely **post-hoc**. The confidence machinery is a fixed one-sample z-test on the differences evaluated once after the budget expires. There is no sequential test, no SPRT, no CI-width criterion, no peeking. Speed comes from the *variance reduction of pairing*, not from smart stopping: with 10 ms samples and a 1 s budget you get ~100 pairs, and paired-difference variance is small enough that a 1% effect clears |z| ≥ 2.6.
- z ≥ 2.6 is a two-sided ~99% level; significance additionally requires the effect to exceed a noise threshold (code default 1.0%, README claims 0.5% — another doc/code drift). So tango conflates "statistically distinguishable" with "practically relevant" by design.
- **Optional outlier filtering** (`-o`, off by default): Tukey 1.5×IQR fences computed on the *differences*, with a floor of IQR ≥ 1 ns against timer-resolution degeneracy, and equal counts trimmed from both tails (symmetric removal, keeping baseline/candidate/diff arrays aligned). A thoughtful touch: outliers are filtered from the differences, and only when the paired data supports "both sides see similar outliers".
- Reporting shows `[baseline mean ... candidate mean] +pct%*` with `*` marking significance; exit code is FAILURE on a significant regression (CI usage). Verbose mode adds min/max/stddev and auxiliary metrics.
- **Auxiliary metrics**: `cpu_sys` and `cpu_usr` (via `getrusage`/`GetProcessTimes`) are accumulated once per run (not per sample) to warn when a side spent >5% of wall time in kernel mode — a cheap, honest "your measurement is distorted" signal we should steal.

## Speed vs criterion

Claims, from the README and the blog: "1 second, 1 percent, 1 error" — tango is designed to detect a 1% change within 1 second in ≥9 of 10 runs, and the default per-pair budget is only 100 ms. The blog's experiments on a t3.micro found paired testing detects sub-1% effects with 1e4–1e5 iterations, is robust under deliberate parallel load (md5sum on every core), and that the minimum-time metric stabilizes at ~100 paired observations vs ~1000 unpaired. By contrast, criterion's defaults are 3 s warmup + 5 s measurement with a minimum of 10 samples — roughly 10–80× more wall time per benchmark, and criterion's warm-up doubling loop can overshoot by up to 100% of the configured time (see our criterion review, P1). The `tango-compare/` directory contains a full AWS experiment harness (criterion vs tango alternating in the same loop, five experiment variants), but the collected result data is not in the repo.

## Known weaknesses

1. **Fixed budget, post-hoc test**: no early stop when the difference is blindingly obvious (wasted time), no "keep going until confident" when it is marginal (you just get "?" after 100 ms). This is precisely the gap tourbillon's "confidence target as fast as possible" goal addresses.
2. **Long-running iterations**: pairing cancels drift only at sample granularity. With a slow benchmark (a single call >10 ms) pairs become sparse, drift between the two halves of a pair leaks in, and the 10 ms estimate slice forces `iters = 1` so each pair spans two long windows. Order asymmetry (B always after C) can matter at that scale, and the unrandomized order makes any systematic bias unobservable rather than canceled.
3. **Two-process machinery is heavy**: shared memory, JSON-RPC, spin-wait. The busy spin burns the peer core for the whole run (fine on idle multicore, bad on CI runners with 1–2 cores and SMT siblings); each child measures on a different core, so pairing cancels *global* machine state but not per-core state (core migration, sibling load).
4. **No history, no identity**: compare requires a live baseline executable; there is no persistence, no fingerprint, no way to compare against last Tuesday's run except by keeping old binaries around manually (`cargo-export` in the README is exactly that workaround).
5. **Mean-only estimator**: paired-difference mean is sensitive to outliers, and the IQR filter is off by default. No CI is reported at all — just a binary significant/not flag plus point estimates.
6. **Solo mode is primitive**: pointwise mean/min/max/stddev with a time or sample budget, no confidence machinery whatsoever.
7. Doc/code drift: README documents removed flags (`-p`, `--sampler`), wrong noise-threshold default (0.5% vs 1.0% in code), and the `Error::UnknownSamplerType` message mentions samplers that no longer exist.

## What we should adopt in tourbillon

1. **Interleaved pairing as the primary comparison protocol.** It is the single highest-leverage idea here: paired differences cancel machine drift that no amount of warmup or sample count fixes in pointwise mode. Keep the two-process architecture with identical seeds for both sides — it is what makes the pairing fair and contaminant-free.
2. **Fixed iterations-per-sample via a doubling probe.** `estimate_iterations` is small, robust (1 µs clamp, early stop at same magnitude, capped at 5 rounds), and doubles as the only warmup. Adopt as-is conceptually, with a tunable target slice.
3. **Running (Welford) summaries.** Single-pass mean/variance is a prerequisite for cheap sequential stopping and costs nothing. Keep it as the core accumulator everywhere.
4. **Seed-driven state API.** Benchmarks receive a seed; both comparison sides get the same seed; a fresh sampler per run keeps state resettable and reproducible.
5. **Auxiliary cpu_sys/cpu_usr per run** with a warning when kernel time exceeds a fraction of wall time — an honest-distortion signal that costs two syscalls per run.
6. **Commpage-style sync if we keep two processes**: zero-syscall atomic barrier, cursor + DONE bit + STOP flag layout, cache-line separation. If we ever implement multi-process A/B, this design is sound and battle-tested; the GitHub workflows run it across macOS/Linux/Windows.
7. **Significance + practical threshold as separate concepts** (z-score and noise threshold are two different checks) — keep them separate in our reporting too, but replace the opaque `z ≥ 2.6` with a real CI.

## What we must do differently

### Interleaved A/B vs a stored historical baseline

Tango's power comes from A and B executing in the same seconds. Tourbillon's headline use case is "current run vs stored baseline under a code fingerprint", where the baseline is usually *not* running live. Three levels, in decreasing order of statistical power:

- **Live-replay baseline (primary mode).** Make the history store able to reproduce the baseline *binary*, not just its numbers: when a benchmark's fingerprint changes, cache the built bench executable (plus config/seed) keyed by fingerprint, in a tourbillon-managed cache directory. A comparison run restores the baseline binary and runs true interleaved A/B — exactly tango's model, with the baseline binary supplied from history instead of the user's `target/benchmarks`. This preserves drift cancellation and tango-class speed, and directly implements "compare any branch against any historical baseline". Cost: cache management and a policy for stale caches (toolchain change should invalidate or rebuild). This is tango's `cargo-export` workflow, made first-class and automatic.
- **Two-sample comparison (fallback).** When replay is impossible (different machine, binary lost, cross-machine), compare the current run's estimate against the stored estimate with a two-sample procedure and mark the result lower-confidence in both TUI and JSON. Drift cannot be canceled here; the honest move is to flag it, not to fake precision.
- **Point estimate with CI (solo runs).** A solo run stores a location estimate with a CI (see below) plus the fingerprint; it never claims cross-run comparability by itself.

Design consequence: history entries must store not only the summary but the *raw paired samples* (b_i, c_i vectors, iters, seed, fingerprint) so any later statistical procedure can be recomputed without re-running — tango's CSV dump (`-d`) shows the author needed this too.

### Sequential stopping instead of a fixed budget

Tourbillon's goal "meet a confidence target as fast as possible" is exactly tango's missing piece. Concretely: with the Welford accumulator over paired differences, after each sample (or each small batch) compute a CI for the mean difference — a t-based closed-form interval is fine at these n; bootstrap only if the diff distribution turns out to be pathological. Stop when any of:

- CI half-width < target relative precision (e.g. ±0.5% of baseline mean) — "we know the answer to the requested resolution", regardless of significance; or
- the CI excludes both the noise threshold band around zero and ±threshold in a consistent direction — early accept/reject, SPRT-like, for the common "clearly different" case tango wastes budget on; or
- a hard wall-clock/iteration cap for pathological cases (drifting machine, enormous variance), after which the result is reported as inconclusive-with-evidence rather than silently weak.

This costs nothing beyond the accumulator tango already runs and turns tango's fixed 100 ms–1 s budget into "usually faster, occasionally longer but *always* at the requested confidence". The estimate-probe's 10 ms slice remains the per-sample granularity; for sub-microsecond benchmarks the slice can shrink (more pairs per second, finer sequential granularity), for slow benchmarks `iters = 1` and pairs are simply expensive — the cap handles it.

### Robustness of the estimator

Report the mean diff (throughput-relevant, as the blog argues) but compute the CI on a robust location or on the differences with outlier handling enabled by default; keep tango's insight of filtering *on the paired differences* (symmetric, hypothesis-aware) rather than on each side's marginals separately. Randomize A/B order per round — the blog's original proposal, never implemented — to cancel order asymmetry instead of hiding it.

## Related works (brief)

- **Java JMH**: the JVM gold standard. Explicit `@Warmup` iterations to reach JIT steady state, forks a fresh JVM per trial (isolation similar in spirit to tango's processes), modes for throughput/average-time/sampling, rigorous dead-code-elimination defeat. But its budgets are fixed iteration counts, comparisons are cross-trial (never interleaved), and warmup is mandatory rather than adaptive — the exact rigidity tourbillon wants to avoid. Worth borrowing: forking-isolation and treating "steady state" as an observable to detect rather than a fixed tax to pay.
- **hyperfine** (sharkdp): command-line A/B benchmarking for shell commands. 3 warmup runs + 10 timed runs per command, mean ± std with outlier warning, Mann–Whitney U test for "X is N× faster". Commands run blockwise (all runs of one, then the other), so no interleaving and no drift cancellation; sampling is not adaptive. Good model for UX (the "N× faster, p=…" one-liner) but statistically shallower than either criterion or tango.
- **Google Benchmark** has `--benchmark_enable_random_interleaving=true`, which randomly permutes interleaved repetitions of related benchmarks to cancel machine drift — the closest mainstream relative of tango's idea, at repetition granularity rather than sample granularity, and without paired statistics.
- **"Quartet"**: could not be identified. Searched GitHub and crates.io for a software-performance framework by this name and found nothing relevant (only genomics/music/quantum projects and a u4-slice crate). Flagging for the designer — if a specific tool or paper was meant, please point me at it and this section will be completed.

## Open questions for the designer

1. What does "Quartet" refer to? No benchmarking framework by that name could be found; needs the designer's source to write up.
2. Baseline binary cache policy: where do fingerprint-keyed baseline executables live (project `target/` vs a user-level cache), what invalidates them (toolchain fingerprint? config change?), and do we build-on-save so comparisons never wait on a rebuild?
3. Confidence target semantics: is the product-level goal a CI half-width on the *percentage difference* (e.g. "±0.5% of baseline"), or a decision ("changed / unchanged beyond X%") with controlled error rates (SPRT-style)? These lead to different stopping rules and different JSON schemas.
4. How much raw data does history persist per run: full paired sample vectors (b_i, c_i) plus iters/seed/fingerprint, or summaries only? Full vectors enable recomputation and later method upgrades; sizes are small (hundreds of u64s per benchmark).
5. Machine identity and cross-machine comparison: refuse, warn, or calibrate (measure a fixed calibration suite on both machines to estimate a speed factor)? Tango sidesteps this by only ever comparing live-on-this-machine.
6. Execution topology for pairing: tango's two processes with spin-wait burn a core and assume a multicore idle machine; its older in-process single-thread interleaving (pre-0.9) was lighter but contaminated by shared address space. Which topology does tourbillon commit to, and what degrades on 2-core CI runners?
7. Should the estimate probe's slice (10 ms in tango) be adaptive to the benchmark class (e.g. 1 ms for sub-µs functions to get finer sequential granularity), and is there a floor on iterations-per-sample when timer resolution (and the 1 µs clamp) starts to lie?
