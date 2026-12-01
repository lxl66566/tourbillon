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
    path::PathBuf,
    process::{Command, Output},
    sync::{
        LazyLock,
        atomic::{AtomicU64, Ordering},
    },
};

// Bench bodies are microsecond-scale so `--compare` verdicts are robust
// against inter-process jitter (per-iteration nanosecond bodies leave
// the relative noise band below the jitter floor).

#[tourbillon::bench(args = [4096])]
fn takes_n(n: u64) {
    black_box((0..n).sum::<u64>());
}

#[tourbillon::bench_group(name = "grp")]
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
/// the programmatic ones registered in [`e2e_registry`].
const ALL_IDS: &[&str] = &[
    "takes_n/4096",
    "grp/inner",
    "generic/u32",
    "prog",
    "setup_bench",
    "env_bench",
    "lazy_bench",
];

fn e2e_registry() -> tourbillon::RegistryBuilder {
    tourbillon::RegistryBuilder::new()
        .bench(tourbillon::bench_fn("prog", || {
            let data = [7u64; 2048];
            black_box(data.iter().sum::<u64>());
        }))
        .bench(tourbillon::bench_with_setup(
            "setup_bench",
            || (0..4096u32).map(u64::from).collect::<Vec<u64>>(),
            |data: Vec<u64>| {
                black_box(data.iter().sum::<u64>());
            },
        ))
        .bench(tourbillon::bench_fn("env_bench", || {
            // Runtime-configuration divergence for the regressed-verdict
            // test: --worker-env sets TOURBILLON_E2E_SLOW_MS in the
            // candidate worker only, so the replayed baseline worker runs
            // the fast body.
            static SLOW_MS: LazyLock<u64> = LazyLock::new(|| {
                std::env::var("TOURBILLON_E2E_SLOW_MS")
                    .ok()
                    .and_then(|raw| raw.parse().ok())
                    .unwrap_or(0)
            });
            black_box((0..2048u64).map(|i| i * 3 / 2).sum::<u64>());
            let deadline = std::time::Instant::now() + std::time::Duration::from_millis(*SLOW_MS);
            while std::time::Instant::now() < deadline {}
        }))
        .bench(tourbillon::bench_fn("lazy_bench", || {
            // First-call one-time init above the 1 ms test slice (a
            // LazyLock corpus read in real benches): the probe's priming
            // round must absorb it, or the run collapses to one
            // iteration per sample (the only warm-up it ever gets).
            static INIT: LazyLock<()> = LazyLock::new(|| {
                let deadline = std::time::Instant::now() + std::time::Duration::from_millis(3);
                while std::time::Instant::now() < deadline {}
            });
            LazyLock::force(&INIT);
            black_box(0u64);
        }))
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // `cargo test` runs the binary with no arguments: run the tests.
    // Anything else dispatches into the harness, so child subprocesses
    // exercise the real entry, including the worker argv.
    if args.is_empty() {
        std::process::exit(run_tests());
    }
    tourbillon::main_with(e2e_registry());
}

// Fast, noise-immune knobs for every child run (DESIGN section 12:
// real timing only where unavoidable, wide tolerances). The 25%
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
        let mut args = KNOBS.to_vec();
        args.extend_from_slice(extra);
        Command::new(std::env::current_exe().expect("current exe"))
            .args(&args)
            .current_dir(&self.0)
            .env("LOCALAPPDATA", self.0.join("cache"))
            .env("XDG_CACHE_HOME", self.0.join("cache"))
            // Piped stdout would fall back to the 80-column default; a
            // wide fixed width keeps ids untruncated for assertions.
            .env("COLUMNS", "200")
            .output()
            .expect("spawn child run")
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
        ("solo_run_reports_table", solo_run_reports_table),
        (
            "json_document_covers_all_results",
            json_document_covers_all_results,
        ),
        (
            "second_run_resumes_from_history",
            second_run_resumes_from_history,
        ),
        (
            "no_resume_remeasures_everything",
            no_resume_remeasures_everything,
        ),
        (
            "rerun_remeasures_only_matching",
            rerun_remeasures_only_matching,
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
        ("gc_prunes_cached_bins", gc_prunes_cached_bins),
        (
            "removed_baseline_rows_list_ghost_benches",
            removed_baseline_rows_list_ghost_benches,
        ),
        (
            "compare_rejects_plan_disagreement_in_worker_handshake",
            compare_rejects_plan_disagreement_in_worker_handshake,
        ),
        ("regressed_verdict_exits_one", regressed_verdict_exits_one),
        (
            "lazy_init_bench_reaches_steady_state",
            lazy_init_bench_reaches_steady_state,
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

fn list_lists_all_benches() {
    let ws = TempWorkspace::new("list");
    let out = ws.run(&["--list"]);
    assert_success(&out);
    let text = stdout(&out);
    // Tree listing (DESIGN 7.1): group headers plus leaf lines.
    for token in [
        "takes_n/4096",
        "grp",
        "inner",
        "generic/u32",
        "prog",
        "setup_bench",
    ] {
        assert!(text.contains(token), "missing `{token}` in:\n{text}");
    }
    assert!(!text.contains('\u{1b}'), "non-tty listing must not color");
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
        "env_bench",
    ] {
        assert!(text.contains(token), "`{token}` missing from:\n{text}");
    }
    assert!(!text.contains('\u{1b}'), "--color never must not emit ANSI");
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

fn no_resume_remeasures_everything() {
    let ws = TempWorkspace::new("no-resume");
    assert_success(&ws.run(&[]));
    let out = ws.run(&["--no-resume", "--json", "-"]);
    assert_success(&out);
    for result in &results_of(&json_stdout(&out)) {
        assert_eq!(result["provenance"], "measured", "{result}");
    }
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
        assert_eq!(comparison["verdict"], "unchanged", "{result}");
        assert!(
            comparison["pairs"].as_u64().expect("pairs") >= 4,
            "{result}"
        );
        // Side labels are fingerprint hexes.
        assert_eq!(comparison["candidate"].as_str().map(str::len), Some(32));
        assert_eq!(comparison["baseline"].as_str().map(str::len), Some(32));
    }
    // The comparison record persists in the per-bench results file,
    // raw paired samples included (DESIGN section 6.3).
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
    // The table renders the delta column against the CLI label.
    let out = ws.run(&["--compare", "latest"]);
    let text = stdout(&out);
    assert!(text.contains("Δ vs latest"), "{text}");
    assert!(text.contains("unchanged"), "{text}");
}

fn loaded_comparison_when_baseline_bin_is_gone() {
    let ws = TempWorkspace::new("loaded");
    assert_success(&ws.run(&[]));
    let bin = ws.run_dir().join("bin");
    assert!(bin.join("bench-exec").is_file(), "executable was cached");
    std::fs::remove_dir_all(&bin).expect("remove cached bin");
    // JSON to a file so the table stays visible on stdout.
    let out = ws.run(&["--compare", "latest", "--json", "run.json"]);
    assert_success(&out);
    let text = stdout(&out);
    assert!(text.contains("cross-session"), "{text}");
    let bytes = std::fs::read(ws.0.join("run.json")).expect("json file written");
    let doc: serde_json::Value = serde_json::from_slice(&bytes).expect("run document parses");
    for result in &results_of(&doc) {
        let comparison = &result["comparison"];
        assert_eq!(comparison["mode"], "loaded_cross_session", "{result}");
        assert_eq!(comparison["confidence"], "low", "{result}");
    }
}

fn gc_prunes_cached_bins() {
    let ws = TempWorkspace::new("gc");
    assert_success(&ws.run(&[]));
    let bin = ws.run_dir().join("bin");
    assert!(bin.join("bench-exec").is_file(), "executable was cached");
    assert_success(&ws.run(&["--gc", "0"]));
    assert!(!bin.exists(), "gc 0 removed the cached bin");
}

fn regressed_verdict_exits_one() {
    let ws = TempWorkspace::new("regressed");
    // Run 1 without the knob: measures every bench and caches the
    // executable (fast body) under the current fingerprint.
    assert_success(&ws.run(&[]));
    // Run 2 compares the same binary against that cached baseline, with
    // the candidate worker slowed via --worker-env: identical bytes,
    // different runtime behavior, so the paired comparison yields a
    // real regressed verdict and the run exits 1.
    let out = ws.run(&[
        "--compare",
        "latest",
        "--worker-env",
        "TOURBILLON_E2E_SLOW_MS=5",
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
    let mut regressed = 0;
    for result in &results_of(&doc) {
        let comparison = &result["comparison"];
        assert_eq!(comparison["mode"], "replay_interleave", "{result}");
        if result["id"] == "env_bench" {
            assert_eq!(comparison["verdict"], "regressed", "{result}");
            regressed += 1;
        } else {
            assert_eq!(comparison["verdict"], "unchanged", "{result}");
        }
    }
    assert_eq!(regressed, 1, "exactly the env-divergent bench regressed");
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
    let out = ws.run(&["--compare", "latest"]);
    assert_success(&out);
    let text = stdout(&out);
    assert!(text.contains("ghost/bench"), "{text}");
    assert!(text.contains("removed"), "{text}");
}

fn compare_rejects_plan_disagreement_in_worker_handshake() {
    let ws = TempWorkspace::new("plan-guard");
    assert_success(&ws.run(&[]));
    // Corrupt the recorded baseline plan so id-based index resolution
    // addresses a different body than the cached executable serves
    // (swap plan indexes 3 and 4 — the programmatic `prog`/
    // `setup_bench` pair, the deterministic tail of the plan; static
    // registration order is linker-dependent). This is the state a plan
    // change between two builds produces on the baseline side. The
    // pre-fix code borrowed the candidate's plan index for the baseline
    // worker and had no identity check, so a plan disagreement silently
    // timed wrong bodies and fabricated verdicts; with the guard it can
    // never reach the pairing loop.
    let meta_path = ws.run_dir().join("meta.json");
    let meta_text = std::fs::read_to_string(&meta_path).expect("read meta.json");
    let mut meta: serde_json::Value = serde_json::from_str(&meta_text).expect("parse meta.json");
    meta["bench_ids"]
        .as_array_mut()
        .expect("bench_ids array")
        .swap(3, 4);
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
        // comparison falls back to the labeled cross-session samples
        // instead of fabricating a verdict. Unshifted benches keep
        // replay interleave.
        let expected = if id == "prog" || id == "setup_bench" {
            "loaded_cross_session"
        } else {
            "replay_interleave"
        };
        assert_eq!(
            result["comparison"]["mode"].as_str().expect("mode"),
            expected,
            "{result}"
        );
    }
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("falling back to a cross-session comparison"),
        "the fallback must be announced:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}
