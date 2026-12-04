//! End-to-end tests over the full run loop: CLI, registry, engine,
//! history, report, and JSON, exercised by spawning this binary as a
//! child process.
//!
//! The target has `harness = false`, so the binary doubles as a real
//! bench binary: `cargo test` invokes it with no arguments to run the
//! hand-rolled test list below, while the tests re-exec it with bench
//! arguments (including the hidden worker argv), going through the
//! production entry `tourbillon::main_with`. Each test redirects the
//! machine-local cache (`LOCALAPPDATA`/`XDG_CACHE_HOME`) and the
//! workspace root into a temp directory, so runs are hermetic and the
//! real user cache is never touched.

use std::{
    collections::HashSet,
    hint::black_box,
    io::Read,
    path::PathBuf,
    process::{Command, Output, Stdio},
    sync::{
        Arc, LazyLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

// Bench bodies are microsecond-scale so `--compare` verdicts are robust
// against inter-process jitter (per-iteration nanosecond bodies leave
// the relative noise band below the jitter floor).

#[tourbillon::bench(args = [4096], tags = ["smoke"])]
fn takes_n(n: u64) {
    let mut acc = 0u64;
    for i in 0..n {
        acc = acc.wrapping_mul(31).wrapping_add(i);
    }
    black_box(acc);
}

/// Clone-heavy value for the attribute `args` entry: the per-execution
/// clone of the lazily built 1 MB value dominates the trivial body, so
/// the entry annotates its clone share like `setup_mb` while its
/// probe settles on a multi-digit iteration count.
fn heavy_input() -> Vec<u8> {
    vec![0u8; 1 << 20]
}

#[tourbillon::bench(args = [heavy_input()])]
fn args_mb(data: Vec<u8>) {
    black_box(data);
}

#[tourbillon::bench_group(name = "grp", tags = ["unit"])]
mod grp {
    use std::{hint::black_box, sync::LazyLock};

    #[tourbillon::bench]
    fn inner() {
        static DATA: LazyLock<Vec<u64>> =
            LazyLock::new(|| (0..2048u64).map(|i| i * 3 / 2).collect());
        black_box(DATA.iter().sum::<u64>());
    }
}

#[tourbillon::bench(types = [u32])]
fn generic<T: Default + std::ops::Add<Output = T> + From<u8> + Copy>() {
    let mut acc = T::default();
    for i in 0..4096u32 {
        acc = acc + T::from(u8::try_from(i % 256).expect("i % 256 is a u8"));
    }
    black_box(acc);
}

/// Every bench id a child run plans: the attribute entries above plus
/// the programmatic ones registered in [`e2e_registry`]. A/B pairs add
/// their two arm benches each; the pair ids themselves are not part of
/// the worker-addressable plan.
const ALL_IDS: &[&str] = &[
    "takes_n/4096",
    "args_mb/heavy_input()",
    "grp/inner",
    "generic/u32",
    "prog",
    "setup_bench",
    "setup_mut_bench",
    "ref_nonclone",
    "env_bench",
    "lazy_bench",
    "setup_mb",
    "setup_tiny",
    "noisy_bench",
    "ab/asym/candidate",
    "ab/asym/baseline",
    "ab/mut/candidate",
    "ab/mut/baseline",
    "ab/env/candidate",
    "ab/env/baseline",
    "ab/layout/candidate",
    "ab/layout/baseline",
    "ab/state/candidate",
    "ab/state/baseline",
    "ab/names/zstdx",
    "ab/names/libzstd",
];

/// Input type without `Clone`: registering it through the by-ref
/// `bench_with_setup` only compiles because the harness passes a
/// reference — nothing is ever cloned, structurally, not just by
/// convention.
struct NonCloneCorpus {
    data: Vec<u64>,
}

fn e2e_registry() -> tourbillon::RegistryBuilder {
    tourbillon::RegistryBuilder::new()
        .bench(tourbillon::bench_fn("prog", || {
            let data = [7u64; 2048];
            black_box(data.iter().sum::<u64>());
        }))
        .bench(tourbillon::bench_with_setup(
            "setup_bench",
            || (0..4096u32).map(u64::from).collect::<Vec<u64>>(),
            |data: &Vec<u64>| {
                black_box(data.iter().sum::<u64>());
            },
        ))
        .bench(tourbillon::bench_with_setup_mut(
            "setup_mut_bench",
            || (0..4096u64).map(|i| i * 3 / 2).collect::<Vec<u64>>(),
            |mut data: Vec<u64>| {
                data.sort_unstable();
                black_box(data);
            },
        ))
        .bench(tourbillon::bench_with_setup(
            "ref_nonclone",
            || NonCloneCorpus {
                data: (0..4096u64)
                    .map(|i| i.wrapping_mul(2_654_435_761))
                    .collect(),
            },
            |corpus: &NonCloneCorpus| {
                black_box(corpus.data.iter().sum::<u64>());
            },
        ))
        .bench(tourbillon::bench_fn("env_bench", || {
            // Runtime-configuration divergence for the regressed-verdict
            // test: --worker-env sets TOURBILLON_E2E_SLOW_ROUNDS in the
            // candidate worker only, so the replayed baseline worker runs
            // the fast body. The slowdown is proportional (extra rounds
            // of the same work): a fixed busy-wait made the percent
            // effect depend on the sub-microsecond baseline, and the
            // confirmation draws then disagreed on magnitude under load.
            static SLOW_ROUNDS: LazyLock<u64> = LazyLock::new(|| {
                std::env::var("TOURBILLON_E2E_SLOW_ROUNDS")
                    .ok()
                    .and_then(|raw| raw.parse().ok())
                    .unwrap_or(1)
                    .max(1)
            });
            for _ in 0..*SLOW_ROUNDS {
                black_box((0..2048u64).map(|i| i * 3 / 2).sum::<u64>());
            }
        }))
        .bench(tourbillon::bench_fn("lazy_bench", || {
            // First-call one-time init above the 1 ms test slice (a
            // LazyLock corpus read in real benches): the probe's priming
            // round must absorb it, or the run collapses to one
            // iteration per sample (the only warm-up it ever gets).
            static INIT: LazyLock<()> = LazyLock::new(|| {
                let deadline = Instant::now() + Duration::from_millis(3);
                while Instant::now() < deadline {}
            });
            LazyLock::force(&INIT);
            black_box(0u64);
        }))
        // Clone-share visibility: a nanosecond-scale body
        // over a 4 MB shared input is clone-dominated, while a u64 input
        // with a microsecond-scale body stays far under the annotation
        // threshold.
        .bench(tourbillon::bench_with_setup_mut(
            "setup_mb",
            || vec![0u8; 4 << 20],
            |data: Vec<u8>| {
                black_box(data.len());
            },
        ))
        .bench(
            tourbillon::bench_with_setup_mut(
                "setup_tiny",
                || 0xfeed_u64,
                |n: u64| {
                    let mut acc = 0u64;
                    for i in 0..4096u64 {
                        acc = acc.wrapping_mul(31).wrapping_add(n + i);
                    }
                    black_box(acc);
                },
            )
            .tags(["tiny"]),
        )
        .bench(tourbillon::bench_fn("noisy_bench", || {
            // Body I/O contract: the body prints to stdout and, in worker
            // mode, reads stdin — before stdio isolation either broke the
            // comparison (a non-JSON reply, a stolen probe command) or
            // deadlocked the worker on its stdin lock. Both are harmless
            // now and stay visible on stderr.
            static NOISED: AtomicBool = AtomicBool::new(false);
            if !NOISED.swap(true, Ordering::Relaxed) {
                println!("noisy_bench says hello");
                if std::env::args().any(|a| a == tourbillon::WORKER_ARG) {
                    let mut line = String::new();
                    let _ = std::io::stdin().read_line(&mut line);
                }
            }
            let mut acc = black_box(0u64);
            for i in 0..4096u64 {
                acc = acc.wrapping_mul(31).wrapping_add(i);
            }
            black_box(acc);
        }))
        // Cross-implementation A/B pairs. Both pairs share
        // one input build; both arms count the set bits of identical
        // input bytes by genuinely different implementations: popcount
        // vs a divide-by-two loop (~75x slower, so the arms probe to
        // independent iteration counts). The corpus stays small
        // enough that even the halving baseline probes an order of
        // magnitude above the micro-classification threshold, so a
        // load-inflated probe cannot flip the pair to expensive.
        .ab_pair(tourbillon::ab_pair(
            "ab/asym",
            || {
                (0..1024u64)
                    .map(|i| i.wrapping_mul(2_654_435_761))
                    .collect::<Vec<u64>>()
            },
            |data: &Vec<u64>| {
                black_box(data.iter().map(|x| x.count_ones()).sum::<u32>());
            },
            |data: &Vec<u64>| {
                // Same result via repeated halving: a real alternative
                // implementation, not a synthetic delay.
                let mut total = 0u32;
                for &x in data {
                    let mut x = x;
                    while x != 0 {
                        total += (x & 1) as u32;
                        x >>= 1;
                    }
                }
                black_box(total);
            },
        ))
        // In-place-mutating pair: the arms sort their input, so they opt
        // into the cloning form and receive a fresh clone per execution
        // (symmetric on both arms; the clone is part of the honest
        // measurement). The corpus keeps the heapsort baseline at a
        // large fraction of the 1 ms test slice, so the pair probes far
        // under the cheap-and-micro line (8 iterations per sample) on
        // every CI runner and keeps the four-copy ceremony the tests
        // assert.
        .ab_pair(tourbillon::ab_pair_mut(
            "ab/mut",
            || {
                (0..16384u64)
                    .map(|i| i.wrapping_mul(2_654_435_761))
                    .collect::<Vec<u64>>()
            },
            |mut data: Vec<u64>| {
                data.sort_unstable();
                black_box(data);
            },
            |mut data: Vec<u64>| {
                heapsort(&mut data);
                black_box(data);
            },
        ))
        // Verdict-direction pair: identical work, but the candidate arm
        // repeats its rounds TOURBILLON_E2E_SLOW_ROUNDS times when the
        // variable is set in this process. Default: unchanged; with the
        // knob: regressed and the run exits 1. Pair arms run in the
        // parent process, so --worker-env (candidate worker only) never
        // disturbs it.
        .ab_pair(tourbillon::ab_pair(
            "ab/env",
            || {
                (0..4096u64)
                    .map(|i| i.wrapping_mul(2_654_435_761))
                    .collect::<Vec<u64>>()
            },
            |data: &Vec<u64>| {
                // Same proportional knob as `env_bench`: rounds of real
                // work keep the percent effect stable across draws.
                static SLOW_ROUNDS: LazyLock<u64> = LazyLock::new(|| {
                    std::env::var("TOURBILLON_E2E_SLOW_ROUNDS")
                        .ok()
                        .and_then(|raw| raw.parse().ok())
                        .unwrap_or(1)
                        .max(1)
                });
                for _ in 0..*SLOW_ROUNDS {
                    black_box(data.iter().map(|x| x.count_ones()).sum::<u32>());
                }
            },
            |data: &Vec<u64>| {
                black_box(data.iter().map(|x| x.count_ones()).sum::<u32>());
            },
        ))
        // Worker-mode-aware pair: the candidate arm does extra work only
        // when the process is not a worker. The in-process first draw
        // (pair arms run in the parent) regresses; the confirmation
        // redraw serves both arms in fresh worker processes, where the
        // bodies are identical, so the verdict fails to reproduce and
        // downgrades to `inconclusive (unconfirmed)`. The explicit
        // per-pair `confirm_draws(1)` asks for the fresh-process redraw
        // — the pair is micro-cheap, so the cost-adaptive default would
        // settle it in-process, where the candidate's extra work
        // reproduces and no downgrade happens.
        .ab_pair(
            tourbillon::ab_pair(
                "ab/layout",
                || {
                    (0..4096u64)
                        .map(|i| i.wrapping_mul(2_654_435_761))
                        .collect::<Vec<u64>>()
                },
                |data: &Vec<u64>| {
                    static IS_WORKER: LazyLock<bool> =
                        LazyLock::new(|| std::env::args().any(|a| a == tourbillon::WORKER_ARG));
                    let popcount = |data: &Vec<u64>| {
                        black_box(data.iter().map(|x| x.count_ones()).sum::<u32>())
                    };
                    if *IS_WORKER {
                        popcount(data);
                    } else {
                        black_box(popcount(data).wrapping_add(popcount(data)));
                    }
                },
                |data: &Vec<u64>| {
                    black_box(data.iter().map(|x| x.count_ones()).sum::<u32>());
                },
            )
            .confirm_draws(1),
        )
        // Stateful pair: both arms are per-draw factories whose bodies
        // carry reused mutable state (an output buffer, an accumulator) —
        // the shape the `Fn` pair contracts cannot express. Every
        // measurement draw builds fresh state; the shared input is one
        // lazily built corpus. The arms keep `ab/asym`'s popcount vs
        // halving asymmetry so the pair settles `improved`.
        .ab_pair(tourbillon::ab_pair_state(
            "ab/state",
            || {
                // Smaller corpus than `ab/asym`'s: the halving baseline must
                // probe well above the 8-iteration cheap-and-micro
                // threshold, or the adaptive default flips with machine
                // load and the micro-grid assertions go flaky.
                (0..1024u64)
                    .map(|i| i.wrapping_mul(2_654_435_761))
                    .collect::<Vec<u64>>()
            },
            |data: Arc<Vec<u64>>| {
                let mut out: Vec<u32> = Vec::with_capacity(data.len());
                move || {
                    out.clear();
                    out.extend(data.iter().map(|x| x.count_ones()));
                    black_box(&out);
                }
            },
            |data: Arc<Vec<u64>>| {
                let mut total = 0u32;
                move || {
                    // Same result via repeated halving, matching
                    // `ab/asym`'s baseline: a real alternative
                    // implementation, not a synthetic delay.
                    for &x in data.iter() {
                        let mut x = x;
                        while x != 0 {
                            total += (x & 1) as u32;
                            x >>= 1;
                        }
                    }
                    black_box(total);
                }
            },
        ))
        // Custom arm names: identical popcount work under implementation
        // names, so the ids read `ab/names/zstdx` and `ab/names/libzstd`
        // while the first routine keeps the candidate role.
        .ab_pair(
            tourbillon::ab_pair(
                "ab/names",
                || {
                    (0..4096u64)
                        .map(|i| i.wrapping_mul(2_654_435_761))
                        .collect::<Vec<u64>>()
                },
                |data: &Vec<u64>| {
                    black_box(data.iter().map(|x| x.count_ones()).sum::<u32>());
                },
                |data: &Vec<u64>| {
                    black_box(data.iter().map(|x| x.count_ones()).sum::<u32>());
                },
            )
            .with_arm_names("zstdx", "libzstd")
            .tags(["codec"]),
        )
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // `cargo test` runs the binary with no arguments: run the tests.
    // Arguments cargo's libtest integration passes through (`cargo test
    // -- --nocapture`) also reach the test runner, never the bench CLI.
    // Anything else dispatches into the harness, so child subprocesses
    // exercise the real entry, including the worker argv.
    if args.is_empty() || only_libtest_args(&args) {
        std::process::exit(run_tests());
    }
    tourbillon::main_with(e2e_registry());
}

/// Whether every argument is one cargo's libtest integration passes to
/// the test binary — a flag from its option set, or the separated value
/// of one of its valued options. A harness=false target receives them
/// verbatim (`cargo test --test e2e -- --nocapture`), and forwarding
/// them to the bench CLI would turn every such invocation into a usage
/// error (exit 2) with no tests run.
fn only_libtest_args(args: &[String]) -> bool {
    /// Flag-form libtest options.
    const FLAGS: &[&str] = &[
        "--nocapture",
        "--show-output",
        "--exact",
        "--quiet",
        "--ignored",
        "--include-ignored",
        "--list",
        "--report-time",
        "--ensure-time",
        "-q",
        "-Z",
        "unstable-options",
    ];
    /// Options that may carry their value as a separate argument.
    const VALUED: &[&str] = &[
        "--test-threads",
        "--logfile",
        "--skip",
        "--format",
        "--color",
    ];
    let is_flag = |arg: &str| {
        FLAGS.contains(&arg)
            || VALUED
                .iter()
                .any(|flag| arg == *flag || arg.starts_with(&format!("{flag}=")))
    };
    let mut expects_value = false;
    for arg in args {
        if expects_value {
            expects_value = false;
            continue;
        }
        if !is_flag(arg) {
            return false;
        }
        expects_value = VALUED.iter().any(|flag| arg == *flag);
    }
    true
}

/// Hand-rolled heapsort: the baseline arm of the in-place-mutating pair.
fn heapsort<T: Ord>(v: &mut [T]) {
    let len = v.len();
    for start in (0..len / 2).rev() {
        sift_down(v, start, len);
    }
    for end in (1..len).rev() {
        v.swap(0, end);
        sift_down(v, 0, end);
    }
}

fn sift_down<T: Ord>(v: &mut [T], root: usize, len: usize) {
    let mut root = root;
    loop {
        let child = 2 * root + 1;
        if child >= len {
            return;
        }
        let mut swap = root;
        if v[swap] < v[child] {
            swap = child;
        }
        if child + 1 < len && v[swap] < v[child + 1] {
            swap = child + 1;
        }
        if swap == root {
            return;
        }
        v.swap(root, swap);
        root = swap;
    }
}

// Fast, noise-immune knobs for every child run: real timing only
// where unavoidable, wide tolerances. The 25%
// noise band absorbs per-process layout bias (each worker side draws
// its own ASLR, which can shift hot-loop alignment by >5%) and CI
// contention bursts on the microsecond-scale bodies; verdict
// assertions only need the statistical machinery, which unit tests
// cover with synthetic streams.
const KNOBS: &[&str] = &[
    "--slice",
    "1ms",
    "--max-time",
    "2s",
    "--precision",
    "10",
    "--noise-threshold",
    "25",
];

static DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Temp workspace removed on drop: child cwd, machine-local cache, and
/// a `Cargo.toml` with a `[workspace]` table pinning the workspace root.
struct TempWorkspace(PathBuf);

impl TempWorkspace {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "tourbillon-e2e-{tag}-{}-{}",
            std::process::id(),
            DIR_COUNTER.fetch_add(1, Ordering::Relaxed),
        ));
        std::fs::create_dir_all(&dir).expect("create workspace");
        std::fs::write(dir.join("Cargo.toml"), "[workspace]\n").expect("write manifest");
        Self(dir)
    }

    /// Run this binary in bench mode: the fast knobs plus `extra`. The
    /// cache and cwd are redirected into the workspace.
    fn run(&self, extra: &[&str]) -> Output {
        self.run_env(extra, &[])
    }

    /// [`TempWorkspace::run`] with environment overrides on the child
    /// process.
    fn run_env(&self, extra: &[&str], env: &[(&str, &str)]) -> Output {
        let mut args = KNOBS.to_vec();
        args.extend_from_slice(extra);
        let mut command = Command::new(std::env::current_exe().expect("current exe"));
        command.args(&args).current_dir(&self.0);
        for (key, value) in env {
            command.env(key, value);
        }
        command
            .env("LOCALAPPDATA", self.0.join("cache"))
            .env("XDG_CACHE_HOME", self.0.join("cache"))
            // Piped stdout would fall back to the 80-column default; a
            // wide fixed width keeps ids untruncated for assertions.
            .env("COLUMNS", "200")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        run_with_deadline(command, CHILD_TIMEOUT)
    }

    /// All `runs/<fingerprint>` directories under the redirected cache.
    fn run_dirs(&self) -> Vec<PathBuf> {
        let workspaces = self.0.join("cache").join("tourbillon").join("workspaces");
        let mut dirs = Vec::new();
        let Ok(workspaces) = std::fs::read_dir(&workspaces) else {
            return dirs;
        };
        for workspace in workspaces.flatten() {
            let runs = workspace.path().join("runs");
            let Ok(runs) = std::fs::read_dir(&runs) else {
                continue;
            };
            for run in runs.flatten() {
                dirs.push(run.path());
            }
        }
        dirs
    }

    /// The sole recorded run directory.
    fn run_dir(&self) -> PathBuf {
        let mut dirs = self.run_dirs();
        assert_eq!(dirs.len(), 1, "expected exactly one recorded run");
        dirs.remove(0)
    }
}

impl Drop for TempWorkspace {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Wall-clock budget for one child run: generous against machine load,
/// small against a hang (a worker deadlock or a runaway bench body must
/// fail the suite, never stall it indefinitely).
const CHILD_TIMEOUT: Duration = Duration::from_secs(300);

/// Run `command` to completion under a wall-clock deadline. The output
/// pipes drain on reader threads, so a chatty child cannot fill the pipe
/// buffer and block itself; past the deadline the child is killed and the
/// run fails with a message instead of hanging the suite.
fn run_with_deadline(mut command: Command, deadline: Duration) -> Output {
    let mut child = command.spawn().expect("spawn child run");
    let stdout = spawn_pipe_reader(child.stdout.take().expect("piped stdout"));
    let stderr = spawn_pipe_reader(child.stderr.take().expect("piped stderr"));
    let started = Instant::now();
    let status;
    loop {
        match child.try_wait().expect("wait for child run") {
            Some(exit) => {
                status = exit;
                break;
            },
            None if started.elapsed() > deadline => {
                let _ = child.kill();
                let _ = child.wait();
                panic!(
                    "child run exceeded the {}s wall-clock deadline; killed (likely a hang)",
                    deadline.as_secs()
                );
            },
            None => thread::sleep(Duration::from_millis(50)),
        }
    }
    let stdout = stdout.join().expect("stdout reader");
    let stderr = stderr.join().expect("stderr reader");
    Output {
        status,
        stdout,
        stderr,
    }
}

/// Reader thread for one piped child stream: collects it to the end
/// while the parent polls the exit status.
fn spawn_pipe_reader(mut pipe: impl Read + Send + 'static) -> thread::JoinHandle<Vec<u8>> {
    thread::spawn(move || {
        let mut buf = Vec::new();
        pipe.read_to_end(&mut buf).expect("read child output");
        buf
    })
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn assert_success(output: &Output) {
    assert_eq!(
        output.status.code(),
        Some(0),
        "expected exit 0, got {:?}\n--stdout--\n{}\n--stderr--\n{}",
        output.status.code(),
        stdout(output),
        String::from_utf8_lossy(&output.stderr),
    );
}

/// Parse the child's stdout as the run document; `--json -` must leave
/// stdout exactly one JSON document.
fn json_stdout(output: &Output) -> serde_json::Value {
    let text = stdout(output);
    serde_json::from_str(text.trim())
        .unwrap_or_else(|err| panic!("stdout is not a JSON document ({err}): {text}"))
}

fn results_of(doc: &serde_json::Value) -> Vec<&serde_json::Value> {
    doc["results"]
        .as_array()
        .expect("results array")
        .iter()
        .collect()
}

fn run_tests() -> i32 {
    // Keep failure output on one line; the failing assertions already
    // embed the child output.
    std::panic::set_hook(Box::new(|info| eprintln!("    {info}")));
    let tests: &[(&str, fn())] = &[
        ("list_lists_all_benches", list_lists_all_benches),
        (
            "version_flag_prints_the_harness_version",
            version_flag_prints_the_harness_version,
        ),
        (
            "libtest_flags_reach_the_test_runner",
            libtest_flags_reach_the_test_runner,
        ),
        ("solo_run_reports_table", solo_run_reports_table),
        (
            "width_flag_overrides_the_probe_and_announces_drops",
            width_flag_overrides_the_probe_and_announces_drops,
        ),
        (
            "wide_flag_adds_estimate_columns",
            wide_flag_adds_estimate_columns,
        ),
        (
            "json_document_covers_all_results",
            json_document_covers_all_results,
        ),
        (
            "json_document_archives_run_metadata_and_raw_samples",
            json_document_archives_run_metadata_and_raw_samples,
        ),
        (
            "json_document_redacts_worker_env_values",
            json_document_redacts_worker_env_values,
        ),
        (
            "second_run_resumes_from_history",
            second_run_resumes_from_history,
        ),
        (
            "resume_summary_announces_cached_rows",
            resume_summary_announces_cached_rows,
        ),
        (
            "no_resume_remeasures_everything",
            no_resume_remeasures_everything,
        ),
        (
            "cpu_timer_annotates_the_document_and_remeasures",
            cpu_timer_annotates_the_document_and_remeasures,
        ),
        (
            "rerun_remeasures_only_matching",
            rerun_remeasures_only_matching,
        ),
        (
            "track_env_records_values_and_gates_resume",
            track_env_records_values_and_gates_resume,
        ),
        (
            "filtered_run_keeps_full_plan_in_meta",
            filtered_run_keeps_full_plan_in_meta,
        ),
        (
            "compare_latest_replays_interleave",
            compare_latest_replays_interleave,
        ),
        (
            "loaded_comparison_when_baseline_bin_is_gone",
            loaded_comparison_when_baseline_bin_is_gone,
        ),
        (
            "corrupt_baseline_bin_degrades_to_a_warning",
            corrupt_baseline_bin_degrades_to_a_warning,
        ),
        ("gc_prunes_cached_bins", gc_prunes_cached_bins),
        (
            "fully_cached_run_skips_the_executable_copy",
            fully_cached_run_skips_the_executable_copy,
        ),
        (
            "compare_latest_on_a_cold_start_measures_solo",
            compare_latest_on_a_cold_start_measures_solo,
        ),
        (
            "empty_selection_warns_and_writes_no_history",
            empty_selection_warns_and_writes_no_history,
        ),
        (
            "removed_baseline_rows_list_ghost_benches",
            removed_baseline_rows_list_ghost_benches,
        ),
        (
            "compare_rejects_plan_disagreement_in_worker_handshake",
            compare_rejects_plan_disagreement_in_worker_handshake,
        ),
        (
            "no_replay_forces_the_loaded_comparison",
            no_replay_forces_the_loaded_comparison,
        ),
        (
            "compare_annotates_baseline_config_mismatch",
            compare_annotates_baseline_config_mismatch,
        ),
        (
            "compare_bin_replays_from_the_given_path",
            compare_bin_replays_from_the_given_path,
        ),
        (
            "compare_bin_without_a_record_measures_solo",
            compare_bin_without_a_record_measures_solo,
        ),
        (
            "compare_bin_replays_positionally_when_the_baseline_plan_is_unreadable",
            compare_bin_replays_positionally_when_the_baseline_plan_is_unreadable,
        ),
        (
            "compare_and_compare_bin_conflict_is_a_usage_error",
            compare_and_compare_bin_conflict_is_a_usage_error,
        ),
        (
            "max_suite_time_skips_remaining_benches_and_pairs",
            max_suite_time_skips_remaining_benches_and_pairs,
        ),
        (
            "progress_lines_estimate_the_remaining_suite_time",
            progress_lines_estimate_the_remaining_suite_time,
        ),
        ("log_lists_the_recorded_runs", log_lists_the_recorded_runs),
        (
            "progress_lines_cover_every_bench_and_pair",
            progress_lines_cover_every_bench_and_pair,
        ),
        ("regressed_verdict_exits_one", regressed_verdict_exits_one),
        (
            "lazy_init_bench_reaches_steady_state",
            lazy_init_bench_reaches_steady_state,
        ),
        (
            "noisy_body_output_stays_off_the_report_channels",
            noisy_body_output_stays_off_the_report_channels,
        ),
        (
            "ab_pairs_measure_report_and_json",
            ab_pairs_measure_report_and_json,
        ),
        ("ab_pair_regression_exits_one", ab_pair_regression_exits_one),
        (
            "ab_layout_confirmation_downgrades_unreproduced_verdict",
            ab_layout_confirmation_downgrades_unreproduced_verdict,
        ),
        (
            "ab_arms_resume_but_pairs_remeasure",
            ab_arms_resume_but_pairs_remeasure,
        ),
        ("ab_pairs_list_and_filter", ab_pairs_list_and_filter),
        (
            "repeatable_skip_and_anchored_patterns",
            repeatable_skip_and_anchored_patterns,
        ),
        ("tag_patterns_filter_and_skip", tag_patterns_filter_and_skip),
        ("tag_patterns_drive_rerun", tag_patterns_drive_rerun),
        (
            "state_arms_pair_runs_copies_and_replays_through_workers",
            state_arms_pair_runs_copies_and_replays_through_workers,
        ),
        (
            "custom_arm_names_render_in_tables_json_and_list",
            custom_arm_names_render_in_tables_json_and_list,
        ),
        (
            "no_ab_skips_pair_measurement_and_reports_solo_arms",
            no_ab_skips_pair_measurement_and_reports_solo_arms,
        ),
        (
            "confirm_draws_knob_runs_and_lists_every_requested_draw",
            confirm_draws_knob_runs_and_lists_every_requested_draw,
        ),
        (
            "min_samples_floor_covers_solo_and_pair_loops",
            min_samples_floor_covers_solo_and_pair_loops,
        ),
        (
            "micro_pair_grid_confirms_in_process_without_worker_spawns",
            micro_pair_grid_confirms_in_process_without_worker_spawns,
        ),
        (
            "clone_share_measures_annotates_and_persists",
            clone_share_measures_annotates_and_persists,
        ),
        (
            "share_threshold_knob_annotates_and_never_invalidates",
            share_threshold_knob_annotates_and_never_invalidates,
        ),
        (
            "layout_copies_pairs_run_and_report",
            layout_copies_pairs_run_and_report,
        ),
    ];
    let mut failed = 0;
    for (name, test) in tests {
        print!("test {name} ... ");
        if let Ok(()) = std::panic::catch_unwind(test) {
            println!("ok");
        } else {
            failed += 1;
            println!("FAILED");
        }
    }
    println!();
    println!("{} passed; {} failed", tests.len() - failed, failed);
    i32::from(failed != 0)
}

fn libtest_flags_reach_the_test_runner() {
    // Pure classification: every libtest flag runs the tests, every
    // bench CLI argument reaches the harness.
    for arg in [
        "--nocapture",
        "--show-output",
        "--exact",
        "--quiet",
        "--ignored",
        "--test-threads=4",
        "--skip=some_filter",
        "-Z",
        "unstable-options",
    ] {
        assert!(only_libtest_args(&[arg.to_owned()]), "{arg}");
    }
    assert!(only_libtest_args(&[
        "--nocapture".to_owned(),
        "--test-threads".to_owned(),
        "2".to_owned(),
        "--skip".to_owned(),
        "some_filter".to_owned(),
    ]));
    assert!(!only_libtest_args(&["--slice".to_owned()]));
    assert!(!only_libtest_args(&["1ms".to_owned()]));
    assert!(!only_libtest_args(&[
        "--nocapture".to_owned(),
        "takes_n".to_owned(),
    ]));
}

fn list_lists_all_benches() {
    let ws = TempWorkspace::new("list");
    let out = ws.run(&["--list"]);
    assert_success(&out);
    let text = stdout(&out);
    // Tree listing: group headers plus leaf lines, with
    // declared tags appended in brackets.
    for token in [
        "takes_n/4096",
        "grp",
        "inner [unit]",
        "generic/u32",
        "prog",
        "setup_bench",
        "setup_mut_bench",
        "ref_nonclone",
    ] {
        assert!(text.contains(token), "missing `{token}` in:\n{text}");
    }
    assert!(!text.contains('\u{1b}'), "non-tty listing must not color");
}

/// `--version` prints the harness version — the same string
/// `meta.json` and the JSON document record as `harness_version` — and
/// exits 0 without measuring.
fn version_flag_prints_the_harness_version() {
    let ws = TempWorkspace::new("version");
    let out = ws.run(&["--version"]);
    assert_success(&out);
    assert_eq!(stdout(&out).trim(), env!("CARGO_PKG_VERSION"));
}

fn solo_run_reports_table() {
    let ws = TempWorkspace::new("solo");
    let out = ws.run(&["--color", "never"]);
    assert_success(&out);
    let text = stdout(&out);
    assert!(text.contains('┼'), "open-grid table:\n{text}");
    assert!(text.contains("time/iter"), "{text}");
    assert!(text.contains("95% CI"), "{text}");
    for token in [
        "takes_n/4096",
        "grp",
        "└─ inner",
        "generic/u32",
        "prog",
        "setup_bench",
        "setup_mut_bench",
        "ref_nonclone",
        "env_bench",
    ] {
        assert!(text.contains(token), "`{token}` missing from:\n{text}");
    }
    assert!(!text.contains('\u{1b}'), "--color never must not emit ANSI");
}

/// `--width <cols>` overrides the terminal probe, and the stderr notice
/// names what the width policy removed.
fn width_flag_overrides_the_probe_and_announces_drops() {
    let ws = TempWorkspace::new("width");
    let out = ws.run(&["--width", "40", "--color", "never"]);
    assert_success(&out);
    let text = stdout(&out);
    assert!(!text.contains("samples"), "samples column kept:\n{text}");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("note: table narrowed to 40 columns; dropped:"),
        "drop notice missing:\n{err}"
    );
}

/// `--wide` adds the min/median/trimmed% estimate columns to the table.
fn wide_flag_adds_estimate_columns() {
    let ws = TempWorkspace::new("wide");
    let out = ws.run(&["--wide", "--color", "never"]);
    assert_success(&out);
    let text = stdout(&out);
    for token in ["min", "median", "trimmed%"] {
        assert!(text.contains(token), "`{token}` missing from:\n{text}");
    }
    // Without the flag the columns stay absent.
    let out = ws.run(&["--color", "never"]);
    assert_success(&out);
    let text = stdout(&out);
    assert!(
        !text.contains("trimmed%"),
        "wide column without --wide:\n{text}"
    );
}

fn json_document_covers_all_results() {
    let ws = TempWorkspace::new("json");
    let out = ws.run(&["--json", "-"]);
    assert_success(&out);
    let doc = json_stdout(&out);
    assert_eq!(doc["schema_version"], 1);
    assert_eq!(
        doc["fingerprint"].as_str().map(str::len),
        Some(32),
        "fingerprint is 32 hex digits: {doc}"
    );
    let results = results_of(&doc);
    let ids: HashSet<&str> = results
        .iter()
        .map(|result| result["id"].as_str().expect("id"))
        .collect();
    let expected: HashSet<&str> = ALL_IDS.iter().copied().collect();
    assert_eq!(ids, expected);
    for result in &results {
        assert_eq!(result["provenance"], "measured", "{result}");
        assert!(result["estimate"]["mean_ns"].as_f64().is_some(), "{result}");
        // Every measured entry carries the in-run drift ratio: the
        // µs-scale bodies are never `too_fast`, so both halves always
        // hold positive samples.
        assert!(
            result["halves_ratio"].as_f64().is_some_and(f64::is_finite),
            "{result}"
        );
    }
    // Tags surface per result: declared tags list in the entry, tag-less
    // benches carry no field.
    let inner = results
        .iter()
        .find(|result| result["id"] == "grp/inner")
        .expect("grp/inner measured");
    assert_eq!(inner["tags"], serde_json::json!(["unit"]), "{inner}");
    let plain = results
        .iter()
        .find(|result| result["id"] == "prog")
        .expect("prog measured");
    assert!(plain.get("tags").is_none(), "{plain}");
}

/// The run document is the CI archive: run metadata mirrors `meta.json`
/// (session window, harness version, host facts, argv, the full plan),
/// results carry their raw sample arrays, and results list in the same
/// group-then-id order the tables render.
fn json_document_archives_run_metadata_and_raw_samples() {
    let ws = TempWorkspace::new("json-meta");
    let out = ws.run(&["--json", "-"]);
    assert_success(&out);
    let doc = json_stdout(&out);
    assert_eq!(doc["harness_version"], env!("CARGO_PKG_VERSION"), "{doc}");
    assert_eq!(doc["host"]["os"], std::env::consts::OS, "{doc}");
    assert_eq!(doc["host"]["arch"], std::env::consts::ARCH, "{doc}");
    assert!(
        doc["argv"]
            .as_array()
            .is_some_and(|argv| argv.iter().any(|arg| arg == "--json")),
        "{doc}"
    );
    // `bench_ids` records the binary's full plan (registration order,
    // independent of any filter): same id set as the plan.
    let mut bench_ids: Vec<&str> = doc["bench_ids"]
        .as_array()
        .expect("bench_ids")
        .iter()
        .map(|id| id.as_str().expect("string id"))
        .collect();
    let mut expected: Vec<&str> = ALL_IDS.to_vec();
    bench_ids.sort_unstable();
    expected.sort_unstable();
    assert_eq!(bench_ids, expected, "bench_ids record the full plan");
    assert!(
        doc["config_hash"].as_str().map(str::len) == Some(32),
        "config hash is 32 hex digits: {doc}"
    );
    let session_start = doc["session_start"].as_u64().expect("session_start");
    let session_end = doc["session_end"].as_u64().expect("session_end");
    assert!(session_end >= session_start, "{doc}");
    for result in results_of(&doc) {
        let count = result["samples"]["count"].as_u64().expect("count");
        assert_eq!(
            result["samples"]["ns"]
                .as_array()
                .expect("raw samples")
                .len() as u64,
            count,
            "{result}"
        );
    }
    // Results list in table order: group path, then id.
    let ids: Vec<&str> = results_of(&doc)
        .iter()
        .map(|result| result["id"].as_str().expect("id"))
        .collect();
    let mut expected: Vec<&str> = ALL_IDS.to_vec();
    expected.sort_by_key(|id| (group_of(id).to_vec(), id.to_string()));
    assert_eq!(ids, expected, "{doc}");
}

/// The run document persists to disk like `meta.json`, so `--worker-env`
/// values redact in its argv the same way (the key names the knob under
/// test, the value may be a secret).
fn json_document_redacts_worker_env_values() {
    let ws = TempWorkspace::new("json-redact");
    let out = ws.run(&[
        "--worker-env",
        "TOURBILLON_E2E_SLOW_ROUNDS=40",
        "--json",
        "-",
    ]);
    assert_success(&out);
    let doc = json_stdout(&out);
    let argv = doc["argv"].as_array().expect("argv array");
    assert!(
        argv.iter()
            .any(|arg| arg == "TOURBILLON_E2E_SLOW_ROUNDS=<redacted>"),
        "the key survives redaction: {doc}"
    );
    assert!(
        argv.iter().all(|arg| {
            !arg.as_str()
                .is_some_and(|arg| arg.contains("SLOW_ROUNDS=40"))
        }),
        "the secret value never persists: {doc}"
    );
}

/// Group path of an e2e bench id as the plan records it: `grp/inner`
/// sits in the `grp` group, every other id at the top level.
fn group_of(id: &str) -> &[&str] {
    match id {
        "grp/inner" => &["grp"],
        _ => &[],
    }
}

fn second_run_resumes_from_history() {
    let ws = TempWorkspace::new("resume");
    assert_success(&ws.run(&[]));
    let out = ws.run(&["--json", "-"]);
    assert_success(&out);
    let doc = json_stdout(&out);
    let results = results_of(&doc);
    assert_eq!(results.len(), ALL_IDS.len());
    for result in &results {
        assert_eq!(result["provenance"], "cached", "{result}");
    }
}

/// Run-level resume visibility: a fresh run prints nothing, a resumed
/// run announces how many rows came from cache on stderr — one line,
/// after the reports, visible under `--quiet` — and names the recovery
/// knobs. `meta.json` carries the same count for browsing after the
/// fact.
fn resume_summary_announces_cached_rows() {
    let ws = TempWorkspace::new("resume-summary");
    let first = ws.run(&[]);
    assert_success(&first);
    assert!(!String::from_utf8_lossy(&first.stderr).contains("served from cache"));
    let meta = read_meta(&ws);
    assert_eq!(meta["cached_rows"], 0, "a fresh run caches nothing: {meta}");

    // Fully resumed, table suppressed: the summary is still the last
    // thing on stderr and names both recovery knobs.
    let out = ws.run(&["--quiet"]);
    assert_success(&out);
    let err = String::from_utf8_lossy(&out.stderr);
    let total = ALL_IDS.len();
    assert!(
        err.contains(&format!("{total} of {total} rows served from cache")),
        "{err}"
    );
    assert!(err.contains("--no-resume"), "{err}");
    assert!(err.contains("--rerun <pattern>"), "{err}");
    let meta = read_meta(&ws);
    assert_eq!(meta["cached_rows"], total, "{meta}");

    // `--rerun` re-measures one row: the summary counts the rest.
    let out = ws.run(&["--rerun", "takes_n", "--quiet"]);
    assert_success(&out);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains(&format!("{} of {total} rows served from cache", total - 1)),
        "{err}"
    );
}

/// The finalized `meta.json` of the workspace's sole recorded run.
fn read_meta(ws: &TempWorkspace) -> serde_json::Value {
    let text = std::fs::read_to_string(ws.run_dir().join("meta.json")).expect("read meta.json");
    serde_json::from_str(&text).expect("parse meta.json")
}

fn no_resume_remeasures_everything() {
    let ws = TempWorkspace::new("no-resume");
    assert_success(&ws.run(&[]));
    let out = ws.run(&["--no-resume", "--json", "-"]);
    assert_success(&out);
    for result in &results_of(&json_stdout(&out)) {
        assert_eq!(result["provenance"], "measured", "{result}");
    }
}

/// `--timer cpu` (Unix): the run document records the clock, and
/// switching the timer re-measures instead of resuming — the choice is
/// its own dimension in `config_hash`, because a CPU-time record and a
/// wall-time record are numbers about different quantities.
#[cfg(unix)]
fn cpu_timer_annotates_the_document_and_remeasures() {
    let ws = TempWorkspace::new("cpu-timer");
    assert_success(&ws.run(&[]));
    let out = ws.run(&["--timer", "cpu", "--json", "-"]);
    assert_success(&out);
    let doc = json_stdout(&out);
    assert_eq!(doc["config"]["timer"], "cpu", "{doc}");
    for result in &results_of(&doc) {
        assert_eq!(result["provenance"], "measured", "{result}");
        // CPU time of a busy-loop body is the body itself; a positive
        // per-iteration mean is the smoke check that the thread CPU
        // clock actually advanced.
        assert!(result["estimate"]["mean_ns"].as_f64().expect("mean") > 0.0);
    }
    // Switching back to wall time re-measures too: the two clocks share
    // no cache dimension.
    let out = ws.run(&["--json", "-"]);
    assert_success(&out);
    for result in &results_of(&json_stdout(&out)) {
        assert_eq!(result["provenance"], "measured", "{result}");
    }
    // A plain rerun of the wall config resumes, proving the timer is
    // the only thing that changed in the key.
    let out = ws.run(&["--json", "-"]);
    assert_success(&out);
    for result in &results_of(&json_stdout(&out)) {
        assert_eq!(result["provenance"], "cached", "{result}");
    }
}

#[cfg(not(unix))]
fn cpu_timer_annotates_the_document_and_remeasures() {
    // The thread CPU clock is Unix-only; the flag itself is rejected at
    // parse time on the other platforms (unit-tested in the CLI).
}

fn rerun_remeasures_only_matching() {
    let ws = TempWorkspace::new("rerun");
    assert_success(&ws.run(&[]));
    let out = ws.run(&["--rerun", "takes_n", "--json", "-"]);
    assert_success(&out);
    for result in &results_of(&json_stdout(&out)) {
        let id = result["id"].as_str().expect("id");
        let expected = if id.contains("takes_n") { "measured" } else { "cached" };
        assert_eq!(result["provenance"], expected, "{id}");
    }
}

/// `--track-env` opts an env-driven suite into cache correctness: the
/// run records the key's value in `meta.json`, resumes only when the
/// value is unchanged, and warns when a comparison crosses tracked
/// values. The knob never sets the variable anywhere — worker dispatch
/// and the bench environment are untouched.
fn track_env_records_values_and_gates_resume() {
    let track = ["takes_n", "--track-env", "TOURBILLON_E2E_GRID"];
    let ws = TempWorkspace::new("track-env");
    let out = ws.run_env(&track, &[("TOURBILLON_E2E_GRID", "1")]);
    assert_success(&out);
    let meta = read_meta(&ws);
    assert_eq!(
        meta["tracked_env"]["TOURBILLON_E2E_GRID"], "1",
        "the tracked value is recorded: {meta}"
    );
    // Unchanged value: the resume path holds.
    let out = ws.run_env(
        &[
            "takes_n",
            "--track-env",
            "TOURBILLON_E2E_GRID",
            "--json",
            "-",
        ],
        &[("TOURBILLON_E2E_GRID", "1")],
    );
    assert_success(&out);
    assert_eq!(
        result_by_id(&json_stdout(&out), "takes_n/4096")["provenance"],
        "cached"
    );
    // Changed value: the parallel env hash invalidates resume and the
    // run re-measures under the new grid.
    let out = ws.run_env(
        &[
            "takes_n",
            "--track-env",
            "TOURBILLON_E2E_GRID",
            "--json",
            "-",
        ],
        &[("TOURBILLON_E2E_GRID", "2")],
    );
    assert_success(&out);
    let doc = json_stdout(&out);
    assert_eq!(result_by_id(&doc, "takes_n/4096")["provenance"], "measured");
    assert_eq!(read_meta(&ws)["tracked_env"]["TOURBILLON_E2E_GRID"], "2");
    // A comparison crossing tracked values warns, pairing still happens.
    let out = ws.run_env(
        &[
            "takes_n",
            "--track-env",
            "TOURBILLON_E2E_GRID",
            "--compare",
            "latest",
            "--no-replay",
            "--json",
            "-",
        ],
        &[("TOURBILLON_E2E_GRID", "3")],
    );
    assert_success(&out);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("baseline of `takes_n/4096`"),
        "the warning names the bench:\n{err}"
    );
    assert!(
        err.contains("--track-env"),
        "the warning names the crossed knob:\n{err}"
    );
    let doc = json_stdout(&out);
    let result = result_by_id(&doc, "takes_n/4096");
    assert!(
        result["comparison"]
            .get("baseline_config_differs")
            .is_none(),
        "an env crossing is a warning, not a config annotation: {result}"
    );
}

fn filtered_run_keeps_full_plan_in_meta() {
    let ws = TempWorkspace::new("meta-plan");
    assert_success(&ws.run(&[]));
    // A filtered run must not rewrite the run's identity down to the
    // selection: `meta.json` describes the binary's full plan, so
    // run summaries and compare's removed-row detection keep seeing
    // every bench.
    assert_success(&ws.run(&["takes_n"]));
    let meta_text =
        std::fs::read_to_string(ws.run_dir().join("meta.json")).expect("read meta.json");
    let meta: serde_json::Value = serde_json::from_str(&meta_text).expect("parse meta.json");
    let ids: HashSet<&str> = meta["bench_ids"]
        .as_array()
        .expect("bench_ids array")
        .iter()
        .map(|id| id.as_str().expect("string id"))
        .collect();
    let expected: HashSet<&str> = ALL_IDS.iter().copied().collect();
    assert_eq!(ids, expected);
}

fn compare_latest_replays_interleave() {
    let ws = TempWorkspace::new("compare");
    assert_success(&ws.run(&[]));
    // Baseline = this very binary, cached: both sides execute the same
    // code through real worker subprocesses (replay interleave).
    let out = ws.run(&["--compare", "latest", "--json", "-"]);
    assert_success(&out);
    let doc = json_stdout(&out);
    assert_eq!(
        doc["compare_baseline"].as_str().map(str::len),
        Some(32),
        "resolved baseline fingerprint: {doc}"
    );
    for result in &results_of(&doc) {
        let comparison = &result["comparison"];
        assert_eq!(comparison["mode"], "replay_interleave", "{result}");
        assert_eq!(comparison["confidence"], "high", "{result}");
        // A jittery first verdict (setup_mb's iters=1 samples swing by
        // multiples of their mean) may be downgraded to inconclusive by
        // its confirmation draw; an unchanged verdict needs no redraw
        // and stays exact.
        assert!(
            comparison["verdict"] == "unchanged" || comparison["verdict"] == "inconclusive",
            "{result}"
        );
        assert!(
            comparison["pairs"].as_u64().expect("pairs") >= 4,
            "{result}"
        );
        // Side labels are fingerprint hexes.
        assert_eq!(comparison["candidate"].as_str().map(str::len), Some(32));
        assert_eq!(comparison["baseline"].as_str().map(str::len), Some(32));
        // Baseline annotation: the stored baseline's own quality note
        // and config hash travel with every comparison. Both runs used
        // the default knobs, so the baseline hash equals the run's own.
        assert_eq!(comparison["baseline_note"], "none", "{result}");
        assert_eq!(
            comparison["baseline_config_hash"], doc["config_hash"],
            "{result}"
        );
    }
    // The comparison record persists in the per-bench results file,
    // raw paired samples included.
    let results_dir = ws.run_dir().join("results");
    let files: Vec<_> = std::fs::read_dir(&results_dir)
        .expect("results dir")
        .flatten()
        .map(|entry| entry.path())
        .collect();
    assert_eq!(files.len(), ALL_IDS.len(), "one results file per bench");
    for path in files {
        let value: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).expect("read result"))
                .expect("result file parses");
        let comparison = &value["comparison"];
        assert_eq!(comparison["mode"], "replay_interleave", "{value}");
        let pairs = usize::try_from(comparison["pairs"].as_u64().expect("pairs"))
            .expect("pair count fits usize");
        assert_eq!(
            comparison["a_samples"]["samples"]
                .as_array()
                .expect("raw candidate samples")
                .len(),
            pairs,
            "{value}"
        );
        assert_eq!(
            comparison["b_samples"]["samples"]
                .as_array()
                .expect("raw baseline samples")
                .len(),
            pairs,
            "{value}"
        );
    }
    // The resolved baseline fingerprint and the user-facing spec travel
    // as two JSON fields, and the table header names both.
    assert_eq!(doc["compare_baseline_label"], "latest", "{doc}");
    assert!(doc.get("removed").is_none(), "no baseline-only ids: {doc}");
    assert!(
        doc["config_hash"].as_str().map(str::len) == Some(32),
        "{doc}"
    );
    for result in &results_of(&doc) {
        let comparison = &result["comparison"];
        let pairs = comparison["pairs"].as_u64().expect("pairs");
        assert_eq!(
            comparison["a_samples"]
                .as_array()
                .expect("raw candidate samples")
                .len() as u64,
            pairs,
            "{result}"
        );
        assert_eq!(
            comparison["b_samples"]
                .as_array()
                .expect("raw baseline samples")
                .len() as u64,
            pairs,
            "{result}"
        );
    }
    // The table renders the delta column against the CLI label plus a
    // fingerprint prefix, so an archived row maps to the baseline run.
    let out = ws.run(&["--compare", "latest"]);
    let text = stdout(&out);
    assert!(text.contains("Δ vs latest ("), "{text}");
    assert!(text.contains("unchanged"), "{text}");
}

fn loaded_comparison_when_baseline_bin_is_gone() {
    let ws = TempWorkspace::new("loaded");
    // Cross-session comparison does not cancel host drift; a 95% band
    // on both runs keeps the config_hash identical (so resume bypass is
    // still exercised) while absorbing VM frequency swings. Selection
    // knobs never enter the config hash, so the two runs may skip
    // different benches: repeatable --skip excludes both noise sources
    // in one run here. `lazy_bench`'s per-iteration mean shifts with the
    // probe's iteration choice (lazy init amortized over a varying
    // iters count), and the `ab/layout` pair and its arms are
    // byte-identical loops whose fresh draw can swing past 100% —
    // beyond any `--noise-threshold`. None of them stores a baseline,
    // so the compare run below renders them as added rows, which carry
    // no verdict.
    assert_success(&ws.run(&[
        "--noise-threshold",
        "95",
        "--skip",
        "lazy_bench",
        "--skip",
        "ab/layout",
    ]));
    let bin = ws.run_dir().join("bin");
    assert!(bin.join("bench-exec").is_file(), "executable was cached");
    std::fs::remove_dir_all(&bin).expect("remove cached bin");
    let out = ws.run(&[
        "--compare",
        "latest",
        "--noise-threshold",
        "95",
        "--json",
        "run.json",
    ]);
    assert_success(&out);
    let text = stdout(&out);
    assert!(text.contains("cross-session"), "{text}");
    let bytes = std::fs::read(ws.0.join("run.json")).expect("json file written");
    let doc: serde_json::Value = serde_json::from_slice(&bytes).expect("run document parses");
    for result in &results_of(&doc) {
        assert_eq!(result["provenance"], "measured", "{result}");
        let comparison = &result["comparison"];
        if comparison.is_null() {
            // Only a bench without a stored baseline renders without a
            // comparison: the added rows — `lazy_bench` plus the
            // `ab/layout` arms, all skipped in the baseline run.
            assert!(
                result["id"].as_str().is_some_and(|id| {
                    matches!(
                        id,
                        "lazy_bench" | "ab/layout/candidate" | "ab/layout/baseline"
                    )
                }),
                "{result}"
            );
            continue;
        }
        // A loaded comparison pairs this run's fresh samples with the
        // stored baseline; a resumed outcome would pair two stored
        // records, so every compared bench re-measures.
        assert_eq!(comparison["mode"], "loaded_cross_session", "{result}");
        assert_eq!(comparison["confidence"], "low", "{result}");
    }
}

fn corrupt_baseline_bin_degrades_to_a_warning() {
    let ws = TempWorkspace::new("corrupt-bin");
    assert_success(&ws.run(&[]));
    let bin = ws.run_dir().join("bin");
    // A cached baseline whose bytes no longer execute: spawn or first
    // hello fails, and the run downgrades every comparison instead of
    // discarding the whole table (exit 2 was the old behavior).
    std::fs::write(bin.join("bench-exec"), b"not an executable").expect("corrupt the cached bin");
    let out = ws.run(&["takes_n", "--compare", "latest", "--json", "-"]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "worker failure must degrade the comparisons, not the run:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    for result in &results_of(&json_stdout(&out)) {
        assert!(
            result.get("comparison").is_none(),
            "a stored-vs-stored pairing never renders as a comparison:\n{result}"
        );
    }
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("--rerun"),
        "the degraded run names the recovery:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn gc_prunes_cached_bins() {
    let ws = TempWorkspace::new("gc");
    assert_success(&ws.run(&[]));
    let bin = ws.run_dir().join("bin");
    assert!(bin.join("bench-exec").is_file(), "executable was cached");
    assert_success(&ws.run(&["--gc", "0"]));
    assert!(!bin.exists(), "gc 0 removed the cached bin");
}

fn compare_latest_on_a_cold_start_measures_solo() {
    let ws = TempWorkspace::new("cold-compare");
    // No run has ever been recorded: `latest` names nothing, which is a
    // normal cold start — the run measures solo with a warning instead of
    // discarding the whole measurement.
    let out = ws.run(&["--compare", "latest", "--json", "-"]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "a missing `latest` must not fail the run:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        results_of(&json_stdout(&out)).len(),
        ALL_IDS.len(),
        "every bench measured"
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("measuring solo"),
        "the cold start must be announced:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // An unmatched fingerprint prefix is a user error, not a cold start.
    let out = ws.run(&["--compare", "ffffffff"]);
    assert_eq!(out.status.code(), Some(2), "unmatched prefixes stay errors");
}

fn empty_selection_warns_and_writes_no_history() {
    let ws = TempWorkspace::new("empty-selection");
    assert_success(&ws.run(&[]));
    let results_dir = ws.run_dir().join("results");
    let before: Vec<std::ffi::OsString> = std::fs::read_dir(&results_dir)
        .expect("results dir")
        .flatten()
        .map(|entry| entry.file_name())
        .collect();
    let out = ws.run(&["matches-nothing"]);
    assert_success(&out);
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("nothing to measure"),
        "an empty selection is announced:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // Nothing was measured, so nothing changed: no new results, no meta
    // rewrite, no cached-executable churn.
    let after: Vec<std::ffi::OsString> = std::fs::read_dir(&results_dir)
        .expect("results dir")
        .flatten()
        .map(|entry| entry.file_name())
        .collect();
    assert_eq!(before, after, "an empty selection persists nothing");
}

fn fully_cached_run_skips_the_executable_copy() {
    let ws = TempWorkspace::new("cached-bin");
    assert_success(&ws.run(&[]));
    let bin = ws.run_dir().join("bin").join("bench-exec");
    let before = std::fs::metadata(&bin)
        .expect("cached bin")
        .modified()
        .expect("mtime");
    thread::sleep(Duration::from_millis(20));
    assert_success(&ws.run(&[]));
    // The fingerprint is the content identity: an identical copy is
    // never rewritten, so a fully-cached run costs no large-file I/O.
    let after = std::fs::metadata(&bin)
        .expect("cached bin")
        .modified()
        .expect("mtime");
    assert_eq!(
        before, after,
        "the cached executable must not be recopied for identical bytes"
    );
}

fn no_replay_forces_the_loaded_comparison() {
    let ws = TempWorkspace::new("no-replay");
    assert_success(&ws.run(&["--noise-threshold", "95"]));
    let out = ws.run(&[
        "takes_n",
        "--compare",
        "latest",
        "--no-replay",
        "--noise-threshold",
        "95",
        "--json",
        "-",
    ]);
    assert_success(&out);
    for result in &results_of(&json_stdout(&out)) {
        assert_eq!(
            result["comparison"]["mode"], "loaded_cross_session",
            "--no-replay must not spawn the cached baseline: {result}"
        );
        assert_eq!(
            result["provenance"], "measured",
            "a loaded comparison pairs fresh samples: {result}"
        );
    }
}

/// Pairing a baseline that was measured under different knobs: the
/// row's note column carries `baseline config differs`, the footnote
/// explains the mixed-config caveat, and the JSON comparison record
/// keeps the annotation for CI consumers. A same-config pair stays
/// clean on all three surfaces.
fn compare_annotates_baseline_config_mismatch() {
    let ws = TempWorkspace::new("cfg-mismatch");
    assert_success(&ws.run(&["takes_n"]));
    // The baseline measured under the KNOBS budget (--max-time 2s); this
    // run requests 5s, so the two configs hash apart. --no-replay keeps
    // the loaded path, where the stored baseline samples shape the
    // delta the annotation warns about.
    let out = ws.run(&[
        "takes_n",
        "--compare",
        "latest",
        "--no-replay",
        "--max-time",
        "5s",
        "--json",
        "run.json",
    ]);
    assert_success(&out);
    let text = stdout(&out);
    assert!(text.contains("baseline config differs"), "{text}");
    assert!(
        text.contains("baseline config differs: the baseline run measured under different knobs"),
        "the footnote explains the annotation:\n{text}"
    );
    let bytes = std::fs::read(ws.0.join("run.json")).expect("json file written");
    let doc: serde_json::Value = serde_json::from_slice(&bytes).expect("run document parses");
    let result = result_by_id(&doc, "takes_n/4096");
    assert_eq!(
        result["comparison"]["baseline_config_differs"], true,
        "{result}"
    );
    // The annotation persists with the per-bench comparison record.
    let results_dir = ws.run_dir().join("results");
    let stored: Vec<_> = std::fs::read_dir(&results_dir)
        .expect("results dir")
        .flatten()
        .map(|entry| entry.path())
        .collect();
    let mut annotated = 0;
    for path in stored {
        let value: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).expect("read result"))
                .expect("result file parses");
        if value["comparison"]["baseline_config_differs"] == true {
            annotated += 1;
        }
    }
    assert_eq!(
        annotated, 1,
        "the one compared bench carries the annotation"
    );

    // Same config on both sides: every surface stays clean.
    let out = ws.run(&[
        "takes_n",
        "--compare",
        "latest",
        "--no-replay",
        "--max-time",
        "5s",
        "--json",
        "run2.json",
    ]);
    assert_success(&out);
    let doc: serde_json::Value =
        serde_json::from_slice(&std::fs::read(ws.0.join("run2.json")).expect("json file written"))
            .expect("run document parses");
    let comparison = &result_by_id(&doc, "takes_n/4096")["comparison"];
    assert!(
        comparison.get("baseline_config_differs").is_none(),
        "a same-config pair keeps the old shape: {comparison}"
    );
    assert!(!stdout(&out).contains("baseline config differs"));
}

/// `--compare-bin <path>`: an arbitrary binary by path. The warm run
/// records this binary; the compare-bin run reaches the same bytes by
/// path, so the fingerprint lookup pairs and the baseline replay
/// workers spawn from the given path.
fn compare_bin_replays_from_the_given_path() {
    let ws = TempWorkspace::new("compare-bin");
    assert_success(&ws.run(&["takes_n"]));
    let exe = std::env::current_exe()
        .expect("current exe")
        .to_string_lossy()
        .into_owned();
    let out = ws.run(&["takes_n", "--compare-bin", &exe, "--json", "-"]);
    assert_success(&out);
    let doc = json_stdout(&out);
    assert_eq!(
        doc["compare_baseline"].as_str().map(str::len),
        Some(32),
        "resolved baseline fingerprint: {doc}"
    );
    assert_eq!(doc["compare_baseline_label"], exe.as_str(), "{doc}");
    let results = results_of(&doc);
    assert_eq!(results.len(), 1, "positional filter selected one bench");
    let comparison = &results[0]["comparison"];
    assert_eq!(comparison["mode"], "replay_interleave", "{doc}");
    // Side labels are the two fingerprint hexes; here both binaries are
    // the same bytes, so the comparison is the no-op verdict.
    assert_eq!(
        comparison["baseline"].as_str().map(str::len),
        Some(32),
        "{doc}"
    );
    assert!(
        comparison["verdict"] == "unchanged" || comparison["verdict"] == "inconclusive",
        "{doc}"
    );
}

/// A `--compare-bin` path whose fingerprint has no recorded run in this
/// workspace cannot pair: the loaded fallback needs stored baseline
/// samples, so the run warns and measures solo.
fn compare_bin_without_a_record_measures_solo() {
    let ws = TempWorkspace::new("compare-bin-cold");
    std::fs::write(
        ws.0.join("stranger.bin"),
        b"not a bench binary this workspace ever ran",
    )
    .expect("write stranger");
    let out = ws.run(&["takes_n", "--compare-bin", "stranger.bin", "--json", "-"]);
    assert_success(&out);
    let doc = json_stdout(&out);
    assert!(doc["compare_baseline"].is_null(), "solo run: {doc}");
    let results = results_of(&doc);
    assert_eq!(results.len(), 1, "positional filter selected one bench");
    assert!(
        results[0].get("comparison").is_none(),
        "no baseline paired: {doc}"
    );
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("measuring solo"), "{err}");
    assert!(
        err.contains("stranger.bin"),
        "the warning names the path: {err}"
    );
}

/// The baseline worker's plan index without a recorded plan: the
/// candidate's index is the positional guess, and the hello handshake
/// verifies the served id. A corrupt baseline `meta.json` therefore
/// still replays (same binary, agreeing plan) instead of degrading.
fn compare_bin_replays_positionally_when_the_baseline_plan_is_unreadable() {
    let ws = TempWorkspace::new("compare-bin-noplan");
    assert_success(&ws.run(&["takes_n"]));
    std::fs::write(ws.run_dir().join("meta.json"), "corrupt meta")
        .expect("corrupt the baseline meta");
    let exe = std::env::current_exe()
        .expect("current exe")
        .to_string_lossy()
        .into_owned();
    let out = ws.run(&["takes_n", "--compare-bin", &exe, "--json", "-"]);
    assert_success(&out);
    let doc = json_stdout(&out);
    let results = results_of(&doc);
    assert_eq!(results.len(), 1);
    assert_eq!(
        results[0]["comparison"]["mode"], "replay_interleave",
        "the positional guess replayed: {doc}"
    );
    assert!(
        doc.get("removed").is_none(),
        "no baseline plan was readable, so no removed rows: {doc}"
    );
}

/// `--compare` and `--compare-bin` name one baseline; both is a usage
/// error.
fn compare_and_compare_bin_conflict_is_a_usage_error() {
    let ws = TempWorkspace::new("compare-bin-clash");
    let out = ws.run(&["--compare", "latest", "--compare-bin", "whatever"]);
    assert_eq!(out.status.code(), Some(2), "usage error exits 2");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("only one of them"), "{err}");
    assert!(
        err.contains("(see --help)"),
        "every usage error names the help: {err}"
    );
}

fn log_lists_the_recorded_runs() {
    let ws = TempWorkspace::new("log");
    assert_success(&ws.run(&[]));
    let out = ws.run(&["--log"]);
    assert_success(&out);
    let text = stdout(&out);
    let fp = ws
        .run_dir()
        .file_name()
        .expect("run dir")
        .to_string_lossy()
        .into_owned();
    assert!(text.contains(&fp), "the fingerprint is listed:\n{text}");
    assert!(
        text.contains(&format!("{} benches", ALL_IDS.len())),
        "the bench count is listed:\n{text}"
    );
    assert!(
        text.contains("bin"),
        "the cached executable is marked:\n{text}"
    );
    assert!(
        text.contains("bench"),
        "the recorded argv is listed:\n{text}"
    );
    assert!(
        !text.contains("in progress"),
        "the completed run shows its session end:\n{text}"
    );
}

fn progress_lines_cover_every_bench_and_pair() {
    let ws = TempWorkspace::new("progress");
    let out = ws.run(&["--progress", "--json", "-"]);
    assert_success(&out);
    // Every planned bench plus the six A/B pairs, in one total.
    let total = ALL_IDS.len() + 6;
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains(&format!("[1/{total}] ")), "{stderr}");
    assert!(
        stderr.contains(&format!("[{total}/{total}] pair ")),
        "{stderr}"
    );
    assert!(
        stderr.contains("ab/asym"),
        "the pair progress names its id:\n{stderr}"
    );
}

/// `--max-suite-time`: a generous budget never fires, and a budget
/// already spent at run dispatch skips every item — nothing measures,
/// nothing persists, and the skips are named on stderr and in the JSON
/// `skipped` array.
fn max_suite_time_skips_remaining_benches_and_pairs() {
    let ws = TempWorkspace::new("suite-time");
    // ALL_IDS covers every solo bench including pair arms; the six
    // A/B pairs are planned as their own items.
    let total = ALL_IDS.len() + 6;
    // Generous budget: the selection measures in full, no `skipped`
    // field appears, and the knob never touches the exit code.
    let out = ws.run(&["takes_n", "--max-suite-time", "10m", "--json", "-"]);
    assert_success(&out);
    let doc = json_stdout(&out);
    assert_eq!(
        results_of(&doc).len(),
        1,
        "positional filter selected one bench"
    );
    assert!(doc.get("skipped").is_none(), "nothing was skipped: {doc}");
    // A 1ns budget is spent before the first item: startup alone
    // (clock calibration, history open, executable copy) exceeds it.
    let out = ws.run(&["--max-suite-time", "1ns", "--progress", "--json", "-"]);
    assert_success(&out);
    let doc = json_stdout(&out);
    assert!(results_of(&doc).is_empty(), "nothing measured: {doc}");
    let skipped: Vec<&str> = doc["skipped"]
        .as_array()
        .expect("skipped array")
        .iter()
        .map(|id| id.as_str().expect("string id"))
        .collect();
    assert_eq!(
        skipped.len(),
        total,
        "every bench and pair is accounted: {skipped:?}"
    );
    assert!(skipped.contains(&"takes_n/4096"), "{skipped:?}");
    assert!(
        skipped.contains(&"ab/asym"),
        "pairs are gated too: {skipped:?}"
    );
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("exhausted after"),
        "the first skip announces the rule: {err}"
    );
    assert!(err.contains("skip measurement"), "{err}");
    assert!(
        err.contains(&format!(
            "[1/{total}] takes_n/4096 (skipped: suite time budget)"
        )),
        "progress names each skipped item:\n{err}"
    );
    assert!(
        err.contains(&format!(
            "--max-suite-time skipped {total} of {total} benches and pairs"
        )),
        "the run-end summary counts and lists the skips:\n{err}"
    );
    // The budget skipped, not corrupted: a following run without the
    // knob sees the plan and history untouched.
    let out = ws.run(&["takes_n", "--json", "-"]);
    assert_success(&out);
    assert_eq!(results_of(&json_stdout(&out)).len(), 1);
}

/// The `--progress` lines carry an ETA from a running mean over the
/// completed items, marked as an estimate.
fn progress_lines_estimate_the_remaining_suite_time() {
    let ws = TempWorkspace::new("progress-eta");
    let out = ws.run(&["setup", "--progress"]);
    assert_success(&out);
    let err = String::from_utf8_lossy(&out.stderr);
    let first = err
        .lines()
        .find(|line| line.starts_with("[1/"))
        .expect("first progress line");
    assert!(
        !first.contains("est."),
        "no item completed yet, no estimate:\n{err}"
    );
    assert!(
        err.contains("est. ~"),
        "the second and later progress lines carry a marked estimate:\n{err}"
    );
}

fn regressed_verdict_exits_one() {
    let ws = TempWorkspace::new("regressed");
    // Run 1 without the knob: measures every bench and caches the
    // executable (fast body) under the current fingerprint.
    assert_success(&ws.run(&[]));
    // Run 2 compares the same binary against that cached baseline, with
    // the candidate worker slowed via --worker-env: identical bytes,
    // different runtime behavior, so the paired comparison yields a
    // real regressed verdict and the run exits 1. setup_mb and args_mb
    // stay skipped: their near-100% clone shares leave iters=1 samples
    // swinging by multiples of their mean, so a random pair of draws
    // can agree on a fake regressed verdict — session noise, unrelated
    // to the knob this test pins.
    let out = ws.run(&[
        "--compare",
        "latest",
        "--skip",
        "setup_mb",
        "--skip",
        "args_mb",
        "--worker-env",
        "TOURBILLON_E2E_SLOW_ROUNDS=40",
        "--json",
        "-",
    ]);
    assert_eq!(
        out.status.code(),
        Some(1),
        "a regressed verdict must exit 1\n--stdout--\n{}\n--stderr--\n{}",
        stdout(&out),
        String::from_utf8_lossy(&out.stderr),
    );
    let doc = json_stdout(&out);
    let mut regressed = Vec::new();
    for result in &results_of(&doc) {
        let comparison = &result["comparison"];
        assert_eq!(comparison["mode"], "replay_interleave", "{result}");
        if comparison["verdict"] == "regressed" {
            regressed.push(result["id"].as_str().expect("id").to_owned());
        } else {
            // A confirmation draw may downgrade a jittery first verdict
            // to inconclusive (setup_mb's iters=1 samples swing by
            // multiples of their mean); only a confirmed regressed
            // verdict enters the list, and only the env-divergent
            // benches are allowed one.
            assert!(
                comparison["verdict"] == "unchanged" || comparison["verdict"] == "inconclusive",
                "{result}"
            );
        }
    }
    // Two benches read the knob: `env_bench` and the `ab/env` pair's
    // candidate arm (an ordinary bench whose body slows under the
    // candidate worker's env). The A/B pair itself stays unchanged: it
    // runs in the parent, where the knob is not set.
    regressed.sort();
    assert_eq!(
        regressed,
        ["ab/env/candidate", "env_bench"],
        "exactly the env-divergent benches regressed"
    );
    assert_eq!(
        ab_record(&doc, "ab/env")["verdict"],
        "unchanged",
        "pairs run in the parent process"
    );

    // The knob: the same regressed verdict exits 0 while the table and
    // JSON keep it. The filter narrows the run to the regressing bench;
    // selection knobs never enter the config hash, so the compare still
    // resolves the same baseline and the env knob still diverges the
    // candidate worker.
    let out = ws.run(&[
        "env_bench",
        "--compare",
        "latest",
        "--worker-env",
        "TOURBILLON_E2E_SLOW_ROUNDS=40",
        "--no-fail-on-regressed",
        "--json",
        "run.json",
    ]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "--no-fail-on-regressed must not fail the run\n--stdout--\n{}\n--stderr--\n{}",
        stdout(&out),
        String::from_utf8_lossy(&out.stderr),
    );
    let text = stdout(&out);
    assert!(
        text.contains("regressed"),
        "the table keeps the verdict:\n{text}"
    );
    let bytes = std::fs::read(ws.0.join("run.json")).expect("json file written");
    let doc: serde_json::Value = serde_json::from_slice(&bytes).expect("run document parses");
    assert_eq!(
        result_by_id(&doc, "env_bench")["comparison"]["verdict"],
        "regressed",
        "the verdict is unchanged by the knob: {doc}"
    );
}

fn noisy_body_output_stays_off_the_report_channels() {
    let ws = TempWorkspace::new("noisy");
    // Solo: the body's `println!` must not mix into the `--json -`
    // document — stdout is redirected to stderr for the measurement.
    let out = ws.run(&["noisy_bench", "--json", "-"]);
    assert_success(&out);
    json_stdout(&out);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("noisy_bench says hello"),
        "the body's print must stay visible on stderr:\n{err}"
    );
    // Compare: both sides serve the same body in real worker subprocesses,
    // where the print and the stdin read hit the RPC channel's doorstep —
    // isolation keeps them off the channel, so the replay pairing runs to
    // an unchanged verdict instead of a malformed reply, a stolen command,
    // or a deadlock on the worker's stdin lock.
    let out = ws.run(&["noisy_bench", "--compare", "latest", "--json", "-"]);
    assert_success(&out);
    let doc = json_stdout(&out);
    let results = results_of(&doc);
    assert_eq!(results.len(), 1, "positional filter selected one bench");
    let comparison = &results[0]["comparison"];
    assert_eq!(comparison["mode"], "replay_interleave", "{doc}");
    assert_eq!(comparison["verdict"], "unchanged", "{doc}");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("noisy_bench says hello"),
        "both workers' prints must stay visible on stderr:\n{err}"
    );
}

fn lazy_init_bench_reaches_steady_state() {
    let ws = TempWorkspace::new("lazy");
    // Solo: the first call's 3 ms init exceeds the 1 ms slice, so the
    // probe must size batches from the primed steady state instead of
    // collapsing to one iteration per sample.
    let out = ws.run(&["lazy_bench", "--json", "-"]);
    assert_success(&out);
    let doc = json_stdout(&out);
    let results = results_of(&doc);
    assert_eq!(results.len(), 1, "positional filter selected one bench");
    let iters = results[0]["samples"]["iters"].as_u64().expect("solo iters");
    assert!(iters > 1, "solo probe collapsed to iters={iters}");
    // Compare: both sides probe through worker children and pair at the
    // smaller iteration count, so the same collapse would poison the
    // pairing. Both probes must escape it.
    let out = ws.run(&["lazy_bench", "--compare", "latest", "--json", "-"]);
    assert_success(&out);
    let doc = json_stdout(&out);
    let results = results_of(&doc);
    assert_eq!(results.len(), 1, "positional filter selected one bench");
    let iters = results[0]["comparison"]["iters"]
        .as_u64()
        .expect("comparison iters");
    assert!(iters > 1, "worker probes collapsed to iters={iters}");
}

fn removed_baseline_rows_list_ghost_benches() {
    let ws = TempWorkspace::new("removed");
    assert_success(&ws.run(&[]));
    // A baseline-only id (present in the baseline's meta, with no
    // counterpart in the current plan) renders as a removed row.
    let meta_path = ws.run_dir().join("meta.json");
    let meta_text = std::fs::read_to_string(&meta_path).expect("read meta.json");
    let mut meta: serde_json::Value = serde_json::from_str(&meta_text).expect("parse meta.json");
    meta["bench_ids"]
        .as_array_mut()
        .expect("bench_ids array")
        .push("ghost/bench".into());
    std::fs::write(
        &meta_path,
        serde_json::to_string_pretty(&meta).expect("serialize meta"),
    )
    .expect("write meta.json");
    // One run covers both surfaces: the table shows the removed row, and
    // the run document lists the baseline-only ids in `removed`. A second
    // compare run would overwrite meta.json's plan with the clean plan
    // and lose the ghost.
    let out = ws.run(&["--compare", "latest", "--json", "run.json"]);
    assert_success(&out);
    let text = stdout(&out);
    assert!(text.contains("ghost/bench"), "{text}");
    assert!(text.contains("removed"), "{text}");
    let bytes = std::fs::read(ws.0.join("run.json")).expect("json file written");
    let doc: serde_json::Value = serde_json::from_slice(&bytes).expect("run document parses");
    assert_eq!(doc["removed"], serde_json::json!(["ghost/bench"]), "{doc}");
}

fn compare_rejects_plan_disagreement_in_worker_handshake() {
    let ws = TempWorkspace::new("plan-guard");
    assert_success(&ws.run(&[]));
    // Corrupt the recorded baseline plan so id-based index resolution
    // addresses a different body than the cached executable serves
    // (swap the plan indexes of the programmatic `prog`/`setup_bench`
    // pair, the deterministic tail of the plan; static registration
    // order is linker-dependent, so the indexes are located by id).
    // This is the state a plan change between two builds produces on
    // the baseline side. The pre-fix code borrowed the candidate's
    // plan index for the baseline worker and had no identity check, so
    // a plan disagreement silently timed wrong bodies and fabricated
    // verdicts; with the guard it can never reach the pairing loop.
    let meta_path = ws.run_dir().join("meta.json");
    let meta_text = std::fs::read_to_string(&meta_path).expect("read meta.json");
    let mut meta: serde_json::Value = serde_json::from_str(&meta_text).expect("parse meta.json");
    let bench_ids = meta["bench_ids"].as_array_mut().expect("bench_ids array");
    let index_of = |id: &str| {
        bench_ids
            .iter()
            .position(|entry| entry.as_str() == Some(id))
            .unwrap_or_else(|| panic!("`{id}` in the recorded plan: {bench_ids:?}"))
    };
    let (prog, setup) = (index_of("prog"), index_of("setup_bench"));
    bench_ids.swap(prog, setup);
    std::fs::write(
        &meta_path,
        serde_json::to_string_pretty(&meta).expect("serialize meta"),
    )
    .expect("write meta.json");
    let out = ws.run(&["--compare", "latest", "--json", "-"]);
    assert_success(&out);
    let doc = json_stdout(&out);
    for result in &results_of(&doc) {
        let id = result["id"].as_str().expect("id");
        // Benches whose recorded position shifted resolve into the
        // wrong body: the handshake guard rejects the pairing and the
        // comparison is skipped — the loaded fallback would pair this
        // run's resumed (stored) samples with the stored baseline,
        // fabricating a verdict from one measurement — so the row
        // renders without a comparison and the recovery is named.
        // Unshifted benches keep replay interleave.
        if id == "prog" || id == "setup_bench" {
            assert!(
                result.get("comparison").is_none(),
                "no fabricated comparison for a plan disagreement:\n{result}"
            );
        } else {
            assert_eq!(
                result["comparison"]["mode"].as_str().expect("mode"),
                "replay_interleave",
                "{result}"
            );
        }
    }
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("--rerun"),
        "the skipped comparison must name its recovery:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A/B pair records of a child run, keyed by pair id.
fn ab_records(doc: &serde_json::Value) -> Vec<&serde_json::Value> {
    doc["ab"].as_array().expect("ab array").iter().collect()
}

/// Worker-process spawns a pair record implies: the first draw runs
/// in-process, so a fresh-process confirmation redraw spawns workers —
/// one per layout copy of each arm per completed draw — while an
/// in-process redraw spawns none. The confirmation ceremony's structural
/// price.
fn worker_spawns(record: &serde_json::Value) -> u64 {
    let copies = record
        .get("layout_copies")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(1);
    let draws = match record.get("confirmation") {
        None => 0,
        Some(conf) => {
            if matches!(
                conf["status"].as_str(),
                Some("confirmed-in-process" | "unconfirmed-in-process")
            ) {
                // An in-process redraw runs in the parent process.
                0
            } else {
                match conf.get("draws").and_then(|draws| draws.as_array()) {
                    Some(list) => list.len() as u64,
                    None => u64::from(matches!(
                        conf["status"].as_str(),
                        Some("confirmed" | "unconfirmed" | "failed")
                    )),
                }
            }
        },
    };
    copies * 2 * draws
}

fn ab_record<'a>(doc: &'a serde_json::Value, id: &str) -> &'a serde_json::Value {
    ab_records(doc)
        .into_iter()
        .find(|record| record["id"].as_str().expect("pair id") == id)
        .unwrap_or_else(|| panic!("pair {id} missing from doc: {doc}"))
}

fn ab_pairs_measure_report_and_json() {
    let ws = TempWorkspace::new("ab");
    let out = ws.run(&["--json", "-"]);
    assert_success(&out);
    let doc = json_stdout(&out);
    let records = ab_records(&doc);
    assert_eq!(records.len(), 6, "one record per pair: {doc}");
    for record in &records {
        assert!(record["pairs"].as_u64().expect("pairs") >= 4, "{record}");
        // Raw per-pair samples match the pair count on both sides.
        assert_eq!(
            record["cand_samples"].as_array().expect("samples").len() as u64,
            record["pairs"].as_u64().expect("pairs")
        );
        assert_eq!(
            record["base_samples"].as_array().expect("samples").len() as u64,
            record["pairs"].as_u64().expect("pairs")
        );
    }
    // Default-named pairs carry the conventional arm suffixes; the
    // custom-named pair carries its own.
    for id in ["ab/asym", "ab/mut", "ab/env", "ab/layout", "ab/state"] {
        let record = ab_record(&doc, id);
        assert_eq!(record["candidate"], format!("{id}/candidate"), "{record}");
        assert_eq!(record["baseline"], format!("{id}/baseline"), "{record}");
    }
    // Asymmetric arms: the ~75x slower baseline probes to fewer
    // iterations than the candidate, and the candidate wins — for the
    // stateful pair exactly as for the `Fn` pair.
    for id in ["ab/asym", "ab/state"] {
        let asym = ab_record(&doc, id);
        let (cand_iters, base_iters) = (
            asym["cand_iters"].as_u64().expect("cand_iters"),
            asym["base_iters"].as_u64().expect("base_iters"),
        );
        assert!(
            cand_iters > base_iters,
            "asymmetric arms must probe independently: {asym}"
        );
        assert_eq!(asym["verdict"], "improved");
        assert!(asym["pct"].as_f64().expect("pct") < -50.0, "{asym}");
    }
    // The `ab/asym` arms probe cheap-and-micro, so the cost-adaptive
    // default settles the change verdict through the in-process
    // confirmation redraw and names the grade in the record.
    let confirmation = &ab_record(&doc, "ab/asym")["confirmation"];
    assert_eq!(confirmation["status"], "confirmed-in-process", "{doc}");
    // Equal-work pair: unchanged inside the noise band.
    assert_eq!(ab_record(&doc, "ab/env")["verdict"], "unchanged");
    // The cloning pair measures too, without asserting a verdict between
    // two sort algorithms.
    assert!(ab_record(&doc, "ab/mut")["pairs"].as_u64().expect("pairs") >= 4);
    // The custom-named pair reports its arm names.
    let names = ab_record(&doc, "ab/names");
    assert_eq!(names["candidate"], "ab/names/zstdx", "{names}");
    assert_eq!(names["baseline"], "ab/names/libzstd", "{names}");
    // The arms are ordinary benches: present in the results with solo
    // measurements.
    let ids: HashSet<&str> = results_of(&doc)
        .iter()
        .map(|result| result["id"].as_str().expect("id"))
        .collect();
    for id in [
        "ab/asym/candidate",
        "ab/asym/baseline",
        "ab/env/candidate",
        "ab/mut/candidate",
        "ab/mut/baseline",
        "ab/state/candidate",
        "ab/state/baseline",
        "ab/names/zstdx",
        "ab/names/libzstd",
    ] {
        assert!(ids.contains(id), "{id} missing from results");
    }
    // The human table renders the A/B section with ratio and verdict.
    let out = ws.run(&["--color", "never"]);
    let text = stdout(&out);
    assert!(text.contains("A/B pairs"), "{text}");
    assert!(text.contains("Δ vs baseline"), "{text}");
    assert!(text.contains("improved"), "{text}");
    assert!(text.contains("ab/names/zstdx"), "{text}");
}

fn ab_pair_regression_exits_one() {
    let ws = TempWorkspace::new("ab-regressed");
    // The knob slows only the `ab/env` pair's candidate arm (pairs run
    // in the parent process), so the pair regresses while the rest of
    // the run stays clean. Unduplicated pairs: the redraw's fresh
    // worker processes can place each copy's slowed body differently
    // enough to trip the per-copy placement rule, which would downgrade
    // the redraw's verdict and lose the exit-1 verdict this test pins.
    // The draw count is pinned the same way: on a fast runner the
    // slowed arm still classifies cheap-and-micro and the cost-adaptive
    // default would settle the confirmation in-process instead.
    let out = ws.run_env(
        &[
            "--layout-copies",
            "1",
            "--confirm-draws",
            "1",
            "--json",
            "-",
        ],
        &[("TOURBILLON_E2E_SLOW_ROUNDS", "40")],
    );
    assert_eq!(
        out.status.code(),
        Some(1),
        "a regressed A/B verdict must exit 1\n--stdout--\n{}\n--stderr--\n{}",
        stdout(&out),
        String::from_utf8_lossy(&out.stderr),
    );
    let doc = json_stdout(&out);
    assert_eq!(ab_record(&doc, "ab/env")["verdict"], "regressed");
    // The workers spawned by the confirmation redraw inherit the knob,
    // so the regressed verdict reproduces and stays confirmed.
    assert_eq!(
        ab_record(&doc, "ab/env")["confirmation"]["status"],
        "confirmed"
    );
    // Both signs coexist in one run; the exit code is the union.
    assert_eq!(ab_record(&doc, "ab/asym")["verdict"], "improved");

    // The knob covers the A/B gate too: the same confirmed pair verdict
    // exits 0 and the table keeps it. Layout copies stay at 1 so the
    // redraw's verdict is not downgraded by placement disagreement, and
    // the draw count stays pinned for the same reason as above.
    let out = ws.run_env(
        &[
            "ab/env",
            "--layout-copies",
            "1",
            "--confirm-draws",
            "1",
            "--no-fail-on-regressed",
            "--json",
            "run.json",
        ],
        &[("TOURBILLON_E2E_SLOW_ROUNDS", "40")],
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "--no-fail-on-regressed must not fail the A/B run\n--stdout--\n{}\n--stderr--\n{}",
        stdout(&out),
        String::from_utf8_lossy(&out.stderr),
    );
    let text = stdout(&out);
    assert!(
        text.contains("regressed"),
        "the table keeps the verdict:\n{text}"
    );
    let bytes = std::fs::read(ws.0.join("run.json")).expect("json file written");
    let doc: serde_json::Value = serde_json::from_slice(&bytes).expect("run document parses");
    let record = ab_record(&doc, "ab/env");
    assert_eq!(record["verdict"], "regressed", "{record}");
    assert_eq!(record["confirmation"]["status"], "confirmed", "{record}");
}

/// Layout-confirmation downgrade path: the `ab/layout` pair regresses
/// in the parent-process first draw (the candidate arm skips its extra
/// work only in worker mode), the confirmation redraw serves both arms
/// in fresh worker processes where the bodies are identical, and the
/// unreproduced verdict downgrades to `inconclusive` with the
/// `unconfirmed` stop reason — so the run exits 0.
fn ab_layout_confirmation_downgrades_unreproduced_verdict() {
    let ws = TempWorkspace::new("ab-layout");
    let out = ws.run(&["--json", "-"]);
    assert_success(&out);
    let doc = json_stdout(&out);
    let record = ab_record(&doc, "ab/layout");
    assert_eq!(record["verdict"], "inconclusive", "{record}");
    assert_eq!(record["inconclusive_reason"], "unconfirmed", "{record}");
    // The headline numbers stay the first draw's: the candidate arm
    // doubled its work in the parent process.
    assert!(
        record["pct"].as_f64().expect("pct") > 50.0,
        "first draw must regress clearly: {record}"
    );
    let confirmation = &record["confirmation"];
    assert_eq!(confirmation["status"], "unconfirmed", "{record}");
    // The redraw measured identical bodies in fresh workers.
    let second_pct = confirmation["second_pct"].as_f64().expect("second_pct");
    assert!(
        second_pct.abs() < 25.0,
        "the redraw compares identical work: {confirmation}"
    );
    // The human table tells the downgrade apart from a cap hit.
    let out = ws.run(&["--color", "never"]);
    assert_success(&out);
    let text = stdout(&out);
    assert!(
        text.contains("inconclusive (unconfirmed)"),
        "the downgrade must be distinguishable in the table:\n{text}"
    );
}

/// Pattern selection end to end: `--skip` repeats (a bench matching
/// any of them is excluded), and `$` keeps a pattern from
/// over-matching ids that merely extend it — the pair id `ab/asym` is
/// a substring of its arm ids, the anchored form is not.
fn repeatable_skip_and_anchored_patterns() {
    let ws = TempWorkspace::new("patterns");
    // Repeatable skips in one run: both id groups disappear from the
    // listing.
    let out = ws.run(&["--skip", "takes_n", "--skip", "grp", "--list"]);
    assert_success(&out);
    let text = stdout(&out);
    assert!(!text.contains("takes_n"), "{text}");
    assert!(!text.contains("inner"), "{text}");
    assert!(text.contains("prog"), "{text}");
    // Unanchored, `ab/asym` matches the pair id and both arm ids, so
    // all three go; the other pairs keep one `candidate` arm each
    // (`ab/names` carries custom arm names, so it never counts).
    let candidate_rows = |text: &str| {
        text.lines()
            .filter(|line| line.contains("candidate"))
            .count()
    };
    let out = ws.run(&["--skip", "ab/asym", "--list"]);
    assert_success(&out);
    let text = stdout(&out);
    assert!(!text.contains("ab/asym"), "{text}");
    assert_eq!(
        candidate_rows(&text),
        4,
        "asym's arms are gone too:\n{text}"
    );
    // The `$` anchor excludes only the pair: its arm benches stay,
    // rendered under their `ab/asym` group header.
    let out = ws.run(&["--skip", "ab/asym$", "--list"]);
    assert_success(&out);
    let text = stdout(&out);
    assert!(
        text.contains("ab/asym"),
        "the arms keep their header:\n{text}"
    );
    assert_eq!(
        candidate_rows(&text),
        5,
        "the anchored skip keeps the arms:\n{text}"
    );
}

/// Tag-pattern selection end to end: `tag:` switches a pattern's match
/// target from the id to the entry's tags (attribute benches,
/// programmatic specs, and pair arms inheriting the pair's tags), a
/// bench matches when any of its tags matches, and untagged benches
/// never match a tag pattern.
fn tag_patterns_filter_and_skip() {
    let ws = TempWorkspace::new("tag-patterns");
    // The positional filter keeps only the tagged benches: the
    // attribute-tagged `takes_n` stays, untagged benches and other
    // tags' benches never match.
    let out = ws.run(&["tag:smoke", "--list"]);
    assert_success(&out);
    let text = stdout(&out);
    assert!(
        text.contains("takes_n/4096"),
        "the tagged bench lists:\\n{text}"
    );
    assert!(
        !text.contains("prog"),
        "untagged benches never match:\\n{text}"
    );
    assert!(
        !text.contains("setup_tiny"),
        "other tags never match:\\n{text}"
    );
    // A programmatic spec's tag selects it; anchors apply within the
    // tag, so the anchored form keeps out a tag that merely extends
    // it.
    let out = ws.run(&["tag:^tiny", "--list"]);
    assert_success(&out);
    let text = stdout(&out);
    assert!(
        text.contains("setup_tiny"),
        "the programmatic tag selects:\\n{text}"
    );
    let out = ws.run(&["tag:^tiny2$", "--list"]);
    assert_success(&out);
    assert!(!stdout(&out).contains("setup_tiny"));
    // A pair's tags reach its arms, so one tag pattern selects the
    // pair and both arm benches.
    let out = ws.run(&["tag:codec", "--list"]);
    assert_success(&out);
    let text = stdout(&out);
    for id in ["ab/names", "ab/names/zstdx", "ab/names/libzstd"] {
        assert!(
            text.contains(id),
            "`{id}` must inherit the pair tag:\\n{text}"
        );
    }
    assert!(
        !text.contains("ab/asym"),
        "untagged pairs never match:\\n{text}"
    );
    // `--skip tag:` hides the tagged benches and leaves the untagged
    // ones visible.
    let out = ws.run(&["--skip", "tag:smoke", "--list"]);
    assert_success(&out);
    let text = stdout(&out);
    assert!(
        !text.contains("takes_n"),
        "the tagged bench is hidden:\\n{text}"
    );
    assert!(
        text.contains("prog"),
        "the untagged bench stays visible:\\n{text}"
    );
    assert!(
        text.contains("inner [unit]"),
        "other tags' benches stay visible:\\n{text}"
    );
    let out = ws.run(&["--skip", "tag:codec", "--list"]);
    assert_success(&out);
    let text = stdout(&out);
    assert!(
        !text.contains("ab/names"),
        "the pair and its arms are hidden:\\n{text}"
    );
    assert!(
        text.contains("ab/asym"),
        "untagged pairs stay visible:\\n{text}"
    );
}

/// `--rerun tag:` re-measures the tagged benches and resumes the rest.
fn tag_patterns_drive_rerun() {
    let ws = TempWorkspace::new("tag-rerun");
    assert_success(&ws.run(&[]));
    let out = ws.run(&["--rerun", "tag:smoke", "--json", "-"]);
    assert_success(&out);
    let doc = json_stdout(&out);
    let takes_n = result_by_id(&doc, "takes_n/4096");
    assert_eq!(takes_n["provenance"], "measured", "{takes_n}");
    let prog = result_by_id(&doc, "prog");
    assert_eq!(
        prog["provenance"], "cached",
        "untagged benches resume: {prog}"
    );
}

fn ab_arms_resume_but_pairs_remeasure() {
    let ws = TempWorkspace::new("ab-resume");
    assert_success(&ws.run(&[]));
    let out = ws.run(&["--json", "-"]);
    assert_success(&out);
    let doc = json_stdout(&out);
    // The arms are ordinary benches: the second run loads them as
    // cached solo results...
    for id in ["ab/asym/candidate", "ab/asym/baseline", "ab/env/candidate"] {
        let result = results_of(&doc)
            .into_iter()
            .find(|result| result["id"].as_str().expect("id") == id)
            .unwrap_or_else(|| panic!("{id} missing from doc: {doc}"));
        assert_eq!(result["provenance"], "cached", "{result}");
    }
    // ...but every pair still re-measures: the interleaved ratio is a
    // fresh pairing, never a difference of cached arm results.
    for record in ab_records(&doc) {
        assert!(record["pairs"].as_u64().expect("pairs") >= 4, "{record}");
    }
    assert_eq!(ab_record(&doc, "ab/env")["verdict"], "unchanged");
}

fn ab_pairs_list_and_filter() {
    let ws = TempWorkspace::new("ab-list");
    // --list shows the pair ids alongside their arm benches.
    let out = ws.run(&["--list"]);
    assert_success(&out);
    let text = stdout(&out);
    for id in ["ab/asym", "ab/asym/candidate", "ab/mut", "ab/env/baseline"] {
        assert!(text.contains(id), "`{id}` missing from:\n{text}");
    }
    // A filter on the pair id selects the pair and its arms (substring
    // match); the env pair stays out of the selection.
    let out = ws.run(&["ab/asym", "--json", "-"]);
    assert_success(&out);
    let doc = json_stdout(&out);
    assert_eq!(ab_records(&doc).len(), 1);
    assert_eq!(ab_record(&doc, "ab/asym")["id"], "ab/asym");
    let ids: HashSet<&str> = results_of(&doc)
        .iter()
        .map(|result| result["id"].as_str().expect("id"))
        .collect();
    assert_eq!(
        ids,
        HashSet::from(["ab/asym/candidate", "ab/asym/baseline"]),
        "{doc}"
    );
}

/// Stateful pair arms through the full machinery: the pair measures
/// interleaved from fresh factory state, a duplicated draw serves one
/// fresh state build per copy, the confirmation redraw replays both
/// state arms in worker processes, and a follow-up compare run replays
/// the arms through the worker RPC like any bench.
fn state_arms_pair_runs_copies_and_replays_through_workers() {
    let ws = TempWorkspace::new("ab-state");
    // Duplicated and confirmed: the improved verdict's redraw serves
    // both stateful arms in fresh worker processes, one worker per
    // copy.
    let out = ws.run(&[
        "ab/state",
        "--layout-copies",
        "2",
        "--confirm-draws",
        "1",
        "--json",
        "-",
    ]);
    assert_success(&out);
    let doc = json_stdout(&out);
    let record = ab_record(&doc, "ab/state");
    assert_eq!(record["layout_copies"], 2, "{record}");
    assert_eq!(record["verdict"], "improved", "{record}");
    let confirmation = &record["confirmation"];
    assert_eq!(confirmation["status"], "confirmed", "{record}");
    assert!(
        confirmation["second_pct"].as_f64().expect("second_pct") < -50.0,
        "the redraw reads the same difference: {confirmation}"
    );
    // Compare run: the state arms replay through worker processes like
    // any bench.
    let out = ws.run(&["ab/state", "--compare", "latest", "--json", "-"]);
    assert_success(&out);
    let doc = json_stdout(&out);
    for id in ["ab/state/candidate", "ab/state/baseline"] {
        let result = result_by_id(&doc, id);
        assert_eq!(
            result["comparison"]["mode"], "replay_interleave",
            "{result}"
        );
    }
}

/// Custom arm names through the full CLI-to-JSON path: the pair record
/// carries the named arm ids, the arms measure as ordinary benches
/// under them, and the human table and `--list` render them.
fn custom_arm_names_render_in_tables_json_and_list() {
    let ws = TempWorkspace::new("ab-names");
    let out = ws.run(&["ab/names", "--json", "-"]);
    assert_success(&out);
    let doc = json_stdout(&out);
    let record = ab_record(&doc, "ab/names");
    assert_eq!(record["candidate"], "ab/names/zstdx", "{record}");
    assert_eq!(record["baseline"], "ab/names/libzstd", "{record}");
    // Naming only: identical work keeps the unchanged verdict under the
    // first-routine-is-candidate convention.
    assert_eq!(record["verdict"], "unchanged", "{record}");
    for id in ["ab/names/zstdx", "ab/names/libzstd"] {
        assert_eq!(result_by_id(&doc, id)["provenance"], "measured");
    }
    let out = ws.run(&["ab/names", "--color", "never"]);
    assert_success(&out);
    let text = stdout(&out);
    assert!(text.contains("ab/names/zstdx"), "{text}");
    assert!(text.contains("ab/names/libzstd"), "{text}");
    let out = ws.run(&["ab/names", "--list"]);
    assert_success(&out);
    let text = stdout(&out);
    assert!(text.contains("ab/names/zstdx"), "{text}");
    assert!(text.contains("ab/names/libzstd"), "{text}");
}

/// `--no-ab` skips the pair measurements of the run: the `ab` array is
/// omitted from the document, no progress line names a pair, and the
/// arms still measure and report as ordinary solo benches.
fn no_ab_skips_pair_measurement_and_reports_solo_arms() {
    let ws = TempWorkspace::new("no-ab");
    let out = ws.run(&["--no-ab", "--progress", "--json", "-"]);
    assert_success(&out);
    let doc = json_stdout(&out);
    assert!(doc.get("ab").is_none(), "no pair records: {doc}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!stderr.contains("] pair "), "pairs skipped: {stderr}");
    let total = ALL_IDS.len();
    assert!(
        stderr.contains(&format!("[{total}/{total}] ")),
        "progress totals cover benches only: {stderr}"
    );
    // The arms still measure as ordinary solo benches.
    for id in [
        "ab/asym/candidate",
        "ab/asym/baseline",
        "ab/state/baseline",
        "ab/names/zstdx",
    ] {
        assert_eq!(result_by_id(&doc, id)["provenance"], "measured");
    }
    let out = ws.run(&["--no-ab", "--color", "never"]);
    assert_success(&out);
    let text = stdout(&out);
    assert!(!text.contains("A/B pairs"), "no A/B section: {text}");
    assert!(text.contains("ab/asym/candidate"), "{text}");
}

/// The run result of one bench id.
fn result_by_id<'a>(doc: &'a serde_json::Value, id: &str) -> &'a serde_json::Value {
    results_of(doc)
        .into_iter()
        .find(|result| result["id"].as_str() == Some(id))
        .unwrap_or_else(|| panic!("`{id}` missing from doc: {doc}"))
}

/// Layout copies and the confirmation grade through the full CLI-to-JSON
/// path: with no explicit knob every pair runs the default sweep (eight
/// copies, the micro pairs included — the random-effects interval
/// carries the between-copy spread, so the sweep cannot collapse a tiny
/// effect into `inconclusive (placement)`); a cheap-and-micro pair's
/// change verdict settles through the in-process confirmation redraw
/// (annotated `confirmed-in-process`); an expensive pair confirms its
/// change verdict. Explicit flags override the defaults.
fn layout_copies_pairs_run_and_report() {
    let ws = TempWorkspace::new("ab-copies");
    // Default run: every pair duplicated, every copy read. The cap is
    // raised so the expensive pair's confirmation fits its budget rule
    // on a slow runner too (the redraw floors scale with the copies).
    let out = ws.run(&["--max-time", "4s", "--json", "-"]);
    assert_success(&out);
    let doc = json_stdout(&out);
    for record in ab_records(&doc) {
        assert_eq!(record["layout_copies"], 8, "{record}");
        let pcts = record["copy_pcts"].as_array().expect("copy pcts");
        assert!(!pcts.is_empty(), "at least one copy measured: {record}");
        assert!(record["copy_pct_spread"].as_f64().is_some(), "{record}");
    }
    // The equal-work micro pair settles unchanged, and the genuinely
    // different one keeps its change verdict — the in-process
    // confirmation reproduces it without a worker spawn, annotated with
    // its grade, and every copy reads the real difference.
    assert_eq!(ab_record(&doc, "ab/env")["verdict"], "unchanged");
    let asym = ab_record(&doc, "ab/asym");
    assert_eq!(asym["verdict"], "improved", "{asym}");
    assert_eq!(
        asym["confirmation"]["status"], "confirmed-in-process",
        "the in-process grade must be its own annotation: {asym}"
    );
    assert!(
        asym["copy_pcts"]
            .as_array()
            .expect("copy pcts")
            .iter()
            .all(|pct| pct.as_f64().expect("pct") < -50.0),
        "every copy reads the real difference: {asym}"
    );
    // The expensive pair confirms its change verdict in fresh workers.
    let heavy = ab_record(&doc, "ab/mut");
    assert_eq!(heavy["layout_copies"], 8, "{heavy}");
    assert_eq!(heavy["confirmation"]["status"], "confirmed", "{heavy}");
    // An explicit count is never adjusted by the default.
    let out = ws.run(&["--layout-copies", "4", "--json", "-"]);
    assert_success(&out);
    let doc = json_stdout(&out);
    for record in ab_records(&doc) {
        assert_eq!(record["layout_copies"], 4, "{record}");
        let pcts = record["copy_pcts"].as_array().expect("copy pcts");
        assert_eq!(pcts.len(), 4, "every copy measured: {record}");
    }
    let asym = ab_record(&doc, "ab/asym");
    assert!(
        asym["copy_pcts"]
            .as_array()
            .expect("copy pcts")
            .iter()
            .all(|pct| pct.as_f64().expect("pct") < -50.0),
        "every copy reads the real difference: {asym}"
    );
    // An explicit confirmation flag also wins: the micro pair's change
    // verdict is confirmed in fresh workers instead of skipped.
    let out = ws.run(&["--confirm-draws", "1", "--json", "-"]);
    assert_success(&out);
    let doc = json_stdout(&out);
    let asym = ab_record(&doc, "ab/asym");
    assert_eq!(asym["verdict"], "improved", "{asym}");
    assert_eq!(asym["confirmation"]["status"], "confirmed", "{asym}");
    assert!(
        asym["confirmation"]["second_pct"]
            .as_f64()
            .expect("second_pct")
            < -50.0,
        "the redraw reads the same difference: {asym}"
    );
    // Disabling returns the unduplicated record shape, and the equal-work
    // pair still passes unchanged.
    let out = ws.run(&["--layout-copies", "0", "--json", "-"]);
    assert_success(&out);
    let doc = json_stdout(&out);
    for record in ab_records(&doc) {
        assert!(record.get("layout_copies").is_none(), "{record}");
        assert!(record.get("copy_pcts").is_none(), "{record}");
    }
    assert_eq!(ab_record(&doc, "ab/env")["verdict"], "unchanged");
}

/// The `--confirm-draws` knob through the full CLI-to-JSON path: K
/// requested draws all run, the record lists each one, and `second_*`
/// describe the last; `0` disables the confirmation entirely. The
/// explicit knob asks for the fresh-process redraw; the cap is raised
/// because the redraw's spawn and probe floors scale with the eight
/// default copies (336 ms per draw) and two draws must fit a quarter of
/// the cap.
fn confirm_draws_knob_runs_and_lists_every_requested_draw() {
    let ws = TempWorkspace::new("confirm-draws");
    let out = ws.run(&[
        "ab/asym",
        "--confirm-draws",
        "2",
        "--max-time",
        "4s",
        "--json",
        "-",
    ]);
    assert_success(&out);
    let doc = json_stdout(&out);
    let asym = ab_record(&doc, "ab/asym");
    assert_eq!(asym["verdict"], "improved", "{asym}");
    let confirmation = &asym["confirmation"];
    assert_eq!(confirmation["status"], "confirmed", "{confirmation}");
    let draws = confirmation["draws"].as_array().expect("draws list");
    assert_eq!(draws.len(), 2, "every requested draw ran: {confirmation}");
    assert_eq!(confirmation["second_pct"], draws[1]["pct"]);
    assert_eq!(confirmation["second_ci"], draws[1]["ci"]);

    // `0` disables: no confirmation attempted, the first-draw verdict
    // stands on its own.
    let out = ws.run(&["ab/asym", "--confirm-draws", "0", "--json", "-"]);
    assert_success(&out);
    let doc = json_stdout(&out);
    let asym = ab_record(&doc, "ab/asym");
    assert_eq!(asym["verdict"], "improved");
    assert!(
        asym.get("confirmation").is_none(),
        "no confirmation without draws: {asym}"
    );
}

/// The `--min-samples` floor through the full CLI-to-JSON path: the
/// explicit floor covers the solo sampling loop (a bench's raw sample
/// count) and the pair loop (the record's pair count) — an explicit 8
/// replaces the solo default floor of 16, and both loops otherwise
/// stop early on a tight body.
fn min_samples_floor_covers_solo_and_pair_loops() {
    let ws = TempWorkspace::new("min-samples");
    let out = ws.run(&[
        "ab/asym",
        "--layout-copies",
        "0",
        "--min-samples",
        "8",
        "--json",
        "-",
    ]);
    assert_success(&out);
    let doc = json_stdout(&out);
    // The pair loop keeps pairing until the floor is covered: the
    // decisive pair would otherwise settle after one batch of four.
    let asym = ab_record(&doc, "ab/asym");
    assert!(
        asym["pairs"].as_u64().expect("pairs") >= 8,
        "the pair floor holds the verdict stops: {asym}"
    );
    // The solo sampling loop of the same run keeps sampling past the
    // first batch too: the floor of 8 gates the arms' precision stop.
    for id in ["ab/asym/candidate", "ab/asym/baseline"] {
        let result = result_by_id(&doc, id);
        assert!(
            result["samples"]["count"].as_u64().expect("sample count") >= 8,
            "the solo floor holds the precision stop: {result}"
        );
    }
    // Without the flag the pair loop keeps its one-batch stop: the solo
    // default floor of 16 leaves the pair stop semantics untouched.
    // Unduplicated, so one batch completes the sweep and the change
    // verdict stops there, where the default eight copies need a second
    // batch.
    let out = ws.run(&["ab/asym", "--layout-copies", "0", "--json", "-"]);
    assert_success(&out);
    let doc = json_stdout(&out);
    let asym = ab_record(&doc, "ab/asym");
    assert_eq!(
        asym["pairs"].as_u64().expect("pairs"),
        4,
        "the default solo floor leaves the pair stops at the batch of four: {asym}"
    );
}

/// Pair defaults on a micro pair grid (the microsecond-scale `ab` pairs
/// stand in for AbsoluteX's grid): the adaptive default pass keeps the
/// copy sweep on every pair — the random-effects interval carries the
/// between-copy spread, so the historical `inconclusive (placement)`
/// collapse of the copy-agreement veto must not recur — and settles
/// change verdicts through the in-process confirmation redraw (the
/// `confirmed-in-process` grade, no worker spawn). The ceremony's price
/// is counted structurally, not by wall time: only a fresh-process
/// confirmation redraw spawns worker processes, so the adaptive pass
/// spawns only what an explicit per-pair knob asks for, and the forced
/// ceremony spawns more. The cheap-and-micro pairs sample at the scaled
/// budget (about an eighth of the slice per sample, read off the arms'
/// solo probe counts) without paying for it in verdicts: pair counts
/// hold, no pair hits the cap, and no arm reads `too_fast` or
/// `imprecise`.
fn micro_pair_grid_confirms_in_process_without_worker_spawns() {
    let ws = TempWorkspace::new("micro-grid");
    let out = ws.run(&["ab", "--confirm-draws", "1", "--json", "-"]);
    assert_success(&out);
    let forced_doc = json_stdout(&out);

    let out = ws.run(&["ab", "--json", "-"]);
    assert_success(&out);
    let doc = json_stdout(&out);
    for record in ab_records(&doc) {
        assert_eq!(record["layout_copies"], 8, "{record}");
        assert_ne!(record["inconclusive_reason"], "placement", "{record}");
        assert_ne!(record["inconclusive_reason"], "cap", "{record}");
        let pcts = record["copy_pcts"].as_array().expect("copy pcts");
        assert_eq!(pcts.len(), 8, "every copy measured: {record}");
    }
    for result in results_of(&doc) {
        assert_ne!(result["note"], "too_fast", "{result}");
        assert_ne!(result["note"], "imprecise", "{result}");
    }
    let asym = ab_record(&doc, "ab/asym");
    assert_eq!(
        asym["confirmation"]["status"], "confirmed-in-process",
        "the in-process grade is its own annotation: {asym}"
    );
    // The human table names the grade too.
    let out = ws.run(&["ab", "--color", "never"]);
    assert_success(&out);
    let text = stdout(&out);
    assert!(
        text.contains("improved (confirm in-process)"),
        "the in-process grade reaches the table:\n{text}"
    );
    assert!(
        !text.contains("confirm skipped"),
        "no cost-adaptive skip annotation:\n{text}"
    );
    // Pair counts hold at the scaled budget: a decisive change
    // settles on the first sweep under the strict interval, an
    // unchanged one within two sweeps of the copy grid.
    assert_eq!(asym["pairs"], 8, "{asym}");
    let env_pairs = ab_record(&doc, "ab/env")["pairs"].as_u64().expect("pairs");
    assert!((8..=16).contains(&env_pairs), "ab/env pairs {env_pairs}");
    // The scaled sample budget: each micro arm samples at about a
    // MICRO_SAMPLE_DIVISOR-th of its full-slice probe count, which the
    // arm's solo probe of the same run reports. Separate probes of the
    // same body differ by a few percent, so the band is a factor of two
    // either way.
    for (pair, cand, base) in [
        ("ab/asym", "ab/asym/candidate", "ab/asym/baseline"),
        ("ab/env", "ab/env/candidate", "ab/env/baseline"),
    ] {
        let record = ab_record(&doc, pair);
        for (field, arm) in [("cand_iters", cand), ("base_iters", base)] {
            let pair_iters = record[field].as_u64().expect("pair sample count");
            let solo_iters = result_by_id(&doc, arm)["samples"]["iters"]
                .as_u64()
                .expect("solo probe count");
            let scaled = pair_iters * tourbillon::engine::MICRO_SAMPLE_DIVISOR;
            assert!(
                scaled * 2 >= solo_iters && scaled <= solo_iters * 2,
                "{pair} {arm}: pair samples {pair_iters} against solo probe {solo_iters}"
            );
        }
    }
    // The ceremony the forced pass still pays: the change verdicts
    // confirmed through worker redraws.
    assert_eq!(
        ab_record(&forced_doc, "ab/asym")["confirmation"]["status"],
        "confirmed",
        "{forced_doc}"
    );
    let total_spawns = |doc: &serde_json::Value| -> u64 {
        ab_records(doc)
            .iter()
            .map(|record| worker_spawns(record))
            .sum()
    };
    // The adaptive pass spawns workers only where a pair is not
    // cheap-and-micro (`ab/mut` runs at the slice scale, so its
    // confirmation redraw stays fresh-process) or an explicit per-pair
    // knob asks for the ceremony (`ab/layout`): the micro pairs' change
    // verdicts settled in-process and spawned nothing.
    let layout_spawns = worker_spawns(ab_record(&doc, "ab/layout"));
    let mut_spawns = worker_spawns(ab_record(&doc, "ab/mut"));
    assert!(
        layout_spawns > 0,
        "the explicit knob still pays the ceremony"
    );
    assert!(
        mut_spawns > 0,
        "the slice-scale pair keeps the fresh-process redraw"
    );
    assert_eq!(
        total_spawns(&doc),
        layout_spawns + mut_spawns,
        "the in-process redraws spawn no workers: {doc}"
    );
    assert!(
        total_spawns(&forced_doc) > total_spawns(&doc),
        "the forced ceremony ({}) must spawn more workers than the adaptive pass ({})",
        total_spawns(&forced_doc),
        total_spawns(&doc)
    );
}

fn clone_share_measures_annotates_and_persists() {
    let ws = TempWorkspace::new("clone-share");
    // Run 1: measured. The 4 MB input dwarfs the nanosecond-scale body,
    // so the clone dominates the iteration; the u64 input clones for
    // nanoseconds against a microsecond-scale body.
    let out = ws.run(&["--json", "-"]);
    assert_success(&out);
    let doc = json_stdout(&out);
    let heavy = result_by_id(&doc, "setup_mb");
    assert_eq!(heavy["provenance"], "measured", "{heavy}");
    let heavy_pct = heavy["clone_share_pct"]
        .as_f64()
        .expect("shared-input entry carries the share");
    // The numerator (clone cost) and the denominator (clone + body) come
    // from separate probe runs, so the ratio reads past 100% and, on a
    // loaded CI runner, by multiples; the lower bound is the assertion
    // (the clone dominates), and an upper bound would only re-test load.
    assert!(heavy_pct > 30.0, "sane clone-dominated share: {heavy_pct}");
    let tiny_pct = result_by_id(&doc, "setup_tiny")["clone_share_pct"]
        .as_f64()
        .expect("shared-input entry carries the share");
    assert!(
        tiny_pct < 5.0,
        "cheap clone must stay under the annotation threshold: {tiny_pct}"
    );
    // No harness-performed clone: no field at all. A plain attribute
    // entry clones nothing per execution, while the `args` entries do:
    // the u64 value stays far under the annotation threshold, and the
    // 1 MB value dominates its trivial body.
    assert!(
        result_by_id(&doc, "grp/inner")
            .get("clone_share_pct")
            .is_none()
    );
    let takes_n_pct = result_by_id(&doc, "takes_n/4096")["clone_share_pct"]
        .as_f64()
        .expect("args entries carry the share");
    assert!(
        takes_n_pct < 5.0,
        "a u64 clone must stay under the annotation threshold: {takes_n_pct}"
    );
    let args_pct = result_by_id(&doc, "args_mb/heavy_input()")["clone_share_pct"]
        .as_f64()
        .expect("the args entry carries the share");
    // Same separate-probe construction as the shared-input share above.
    assert!(
        args_pct > 30.0,
        "sane clone-dominated args share: {args_pct}"
    );
    // The by-ref pair arms borrow the shared input per execution, so
    // they carry no clone share at all; the pair record carries none
    // either (the symmetric clone of the `_mut` form cancels in the
    // interleaved ratio).
    assert!(
        result_by_id(&doc, "ab/asym/candidate")
            .get("clone_share_pct")
            .is_none()
    );
    assert!(ab_record(&doc, "ab/asym").get("clone_share_pct").is_none());

    // The table annotates the heavy row and leaves the cheap row clean.
    let out = ws.run(&["--color", "never"]);
    assert_success(&out);
    let text = stdout(&out);
    let row = |id: &str| {
        text.lines()
            .find(|line| line.contains(id))
            .unwrap_or_else(|| panic!("`{id}` missing from:\n{text}"))
            .to_owned()
    };
    assert!(
        row("setup_mb").contains("clone "),
        "clone-dominated row must annotate:\n{text}"
    );
    assert!(
        row("args_mb").contains("clone "),
        "clone-dominated args row must annotate:\n{text}"
    );
    assert!(
        !row("setup_tiny").contains("clone "),
        "cheap-clone row must stay clean:\n{text}"
    );
    assert!(
        !row("takes_n/4096").contains("clone "),
        "cheap-clone args row must stay clean:\n{text}"
    );

    // Run 2: every row cached. The persisted share renders without
    // re-measuring and keeps its value.
    let out = ws.run(&["--color", "never"]);
    assert_success(&out);
    let text = stdout(&out);
    let heavy_row = text
        .lines()
        .find(|line| line.contains("setup_mb"))
        .expect("row rendered")
        .to_owned();
    assert!(
        heavy_row.contains("cached") && heavy_row.contains("clone "),
        "cached row must carry the persisted share: {heavy_row}"
    );
    let args_row = text
        .lines()
        .find(|line| line.contains("args_mb"))
        .expect("args row rendered")
        .to_owned();
    assert!(
        args_row.contains("cached") && args_row.contains("clone "),
        "cached args row must carry the persisted share: {args_row}"
    );
    let out = ws.run(&["--json", "-"]);
    assert_success(&out);
    let doc = json_stdout(&out);
    let heavy = result_by_id(&doc, "setup_mb");
    assert_eq!(heavy["provenance"], "cached", "{heavy}");
    let cached_pct = heavy["clone_share_pct"].as_f64().expect("share persisted");
    assert_eq!(
        cached_pct, heavy_pct,
        "cached rows must not re-measure the clone"
    );
    let cached_args_pct = result_by_id(&doc, "args_mb/heavy_input()")["clone_share_pct"]
        .as_f64()
        .expect("args share persisted");
    assert_eq!(
        cached_args_pct, args_pct,
        "cached args rows must not re-measure the clone"
    );
}

/// `--share-threshold` moves the note-annotation band (0 annotates every
/// measured share) and surfaces in the run document header; it is
/// analysis-only, so a run with a moved band resumes every cached result
/// unchanged.
fn share_threshold_knob_annotates_and_never_invalidates() {
    let ws = TempWorkspace::new("share-threshold");
    assert_success(&ws.run(&["--color", "never"]));
    let out = ws.run(&["--json", "-"]);
    assert_success(&out);
    let doc = json_stdout(&out);
    assert_eq!(doc["share_threshold"], 0.05);

    // Threshold 0: the tiny clone share renders where the default band
    // hides it.
    let out = ws.run(&["--share-threshold", "0", "--color", "never"]);
    assert_success(&out);
    let text = stdout(&out);
    let tiny = text
        .lines()
        .find(|line| line.contains("tiny"))
        .expect("setup_tiny row rendered");
    assert!(tiny.contains("clone"), "{text}");

    // Analysis-only: the knob never enters config_hash, so the same
    // fingerprint and measurement config resume as cached.
    let out = ws.run(&["--share-threshold", "0", "--json", "-"]);
    assert_success(&out);
    let doc = json_stdout(&out);
    assert_eq!(doc["share_threshold"], 0.0);
    for result in &results_of(&doc) {
        assert_eq!(result["provenance"], "cached", "{result}");
    }
}
