//! Run identity and metadata: the run's resume-and-compare identity
//! (measurement-knob hash plus tracked-environment hash), run-state discovery,
//! the run's `meta.json` record and its persistence, and the small time and
//! argv helpers the run loop and the metadata share.

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::{
    cli, engine, history,
    types::MeasureConfig,
    workspace::{git_annotation, workspace_root},
};

/// Run-start clock calibration: the measured
/// granularity feeds the probe clamp, the Tukey IQR floor, and the
/// `too_fast` detection; the default slice follows the clock on a
/// coarse machine, an explicit `--slice` stands as parsed.
pub(crate) fn run_measure_config(cli: &cli::Cli, resolution_ns: u64) -> MeasureConfig {
    let mut cfg = cli.measure_config();
    cfg.timer_resolution_ns = resolution_ns;
    if cli.slice == cli::DEFAULT_SLICE {
        cfg.slice_ns = cfg.slice_ns.max(engine::slice_floor_ns(resolution_ns));
    }
    cfg
}

/// Cache key of the run: the measurement-affecting
/// knobs the user requested. The effective slice a coarse clock raises
/// and the measured resolution are host facts — they persist with the
/// run instead of entering the key, so re-measuring the clock never
/// invalidates cached results.
pub(crate) fn run_cache_hash(cli: &cli::Cli) -> history::ConfigHash {
    history::config_hash(&cli.measure_config())
}

/// Resume-and-compare identity of the current run: the measurement-knob
/// hash plus the optional tracked-environment hash. Both gate resume; a
/// differing knob hash also annotates the compare rows, a differing
/// tracked-env hash warns at pairing time.
#[derive(Clone, Copy)]
pub(crate) struct RunIdentity {
    pub(crate) config: history::ConfigHash,
    pub(crate) env: Option<history::EnvHash>,
}

/// Values of the `--track-env` keys in this process's environment, keyed
/// and sorted. A key that is not set records `None` — the recorded
/// document shows the unset key, and absence hashes apart from an empty
/// value. Non-UTF-8 values are recorded lossily; env keys steering a
/// bench grid are configuration strings.
pub(crate) fn tracked_env_values(
    keys: &[String],
) -> std::collections::BTreeMap<String, Option<String>> {
    keys.iter()
        .map(|key| {
            (
                key.clone(),
                std::env::var_os(key).map(|value| value.to_string_lossy().into_owned()),
            )
        })
        .collect()
}

/// Whether a stored result's tracked-env hash matches the current run's.
/// A run that tracks no keys imposes no environment constraint, so it
/// resumes from and compares against every record; a tracking run
/// matches only records measured under the same tracked values — older
/// records carry `None` and re-measure once, which is the opt-in.
pub(crate) fn env_hash_matches(
    stored: Option<history::EnvHash>,
    current: Option<history::EnvHash>,
) -> bool {
    current.is_none_or(|current| stored == Some(current))
}

/// Run-state discovery, done once per run: the running executable and
/// its fingerprint, the workspace root, and the history store. Warnings
/// only — a broken history or an unfingerprintable executable never
/// fails the run; it degrades to stateless, without resume or
/// persistence. The same root opens the history store and annotates the
/// run's git facts, so any discovery warning prints once.
pub(crate) fn discover_run_state() -> (
    Option<std::path::PathBuf>,
    Option<history::Fingerprint>,
    std::path::PathBuf,
    Option<history::History>,
) {
    let exe = std::env::current_exe().ok();
    let fp = exe
        .as_ref()
        .and_then(|exe| match history::hash_executable(exe) {
            Ok(fp) => Some(fp),
            Err(err) => {
                eprintln!("warning: cannot fingerprint the running executable: {err}");
                None
            },
        });
    let ws_root = workspace_root();
    let history = match history::open(Some(ws_root.clone())) {
        Ok(history) => Some(history),
        Err(err) => {
            eprintln!("warning: history unavailable: {err}");
            None
        },
    };
    (exe, fp, ws_root, history)
}

/// The run's `meta.json` record at run start: session bookkeeping, the measurement knobs and
/// environment census, the full plan, and the tracked-environment identity. Annotations
/// are best-effort and never part of any key; the toolchain is not
/// observable without spawning a compiler, so it is left null rather
/// than guessed.
pub(crate) fn run_start_meta(
    fp: history::Fingerprint,
    plan_ids: &[String],
    cfg: &MeasureConfig,
    env_warnings: &[String],
    tracked_env: &std::collections::BTreeMap<String, Option<String>>,
    ws_root: &std::path::Path,
    session_start: SystemTime,
) -> history::RunMeta {
    history::RunMeta {
        fingerprint: fp,
        harness_version: env!("CARGO_PKG_VERSION").to_owned(),
        toolchain: None,
        argv: redacted_argv(),
        session_start: unix_secs(session_start),
        session_end: None,
        session_start_ns: unix_nanos(session_start),
        session_end_ns: None,
        bench_ids: plan_ids.to_vec(),
        timer: cfg.timer,
        timer_resolution_ns: cfg.timer_resolution_ns,
        effective_slice_ns: cfg.slice_ns,
        environment_warnings: env_warnings.to_vec(),
        cached_rows: None,
        tracked_env: tracked_env.clone(),
        git: git_annotation(ws_root),
    }
}

/// Run-start bookkeeping: the in-progress
/// `meta.json` (`session_end: null`, the session start stands in for
/// `latest` ordering while the run is open) and the verified executable
/// copy for replay interleave. Warnings only: cache problems never
/// fail a run. `bench_ids` records the full plan, independent of the
/// run's filter, so the run summary describes the binary's whole bench
/// list; `meta` comes pre-built so the run-start and run-end writes
/// share one record.
pub(crate) fn persist_run_start(
    history: &history::History,
    fp: history::Fingerprint,
    exe: Option<&std::path::Path>,
    meta: &history::RunMeta,
) {
    if let Err(err) = history.save_meta(&fp, meta) {
        eprintln!("warning: cannot persist run metadata: {err}");
    }
    if let Some(exe) = exe
        && let Err(err) = history.cache_executable(&fp, exe)
    {
        eprintln!("warning: cannot cache the executable for replay: {err}");
    }
}

/// Unix seconds of `t`; 0 on pre-epoch clock skew.
pub(crate) fn unix_secs(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// Unix nanoseconds of `t`; 0 on pre-epoch clock skew. The `latest`
/// ordering key of a run.
pub(crate) fn unix_nanos(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).map_or(0, nanos_saturated)
}

/// The recorded argv with `--worker-env` values redacted: both `meta.json`
/// and the `--json` run document are informational records that may carry
/// worker-environment secrets, so the keys stay (they name the knob under
/// test) and the values go.
pub(crate) fn redacted_argv() -> Vec<String> {
    redacted_argv_from(std::env::args())
}

fn redacted_argv_from(raw: impl Iterator<Item = String>) -> Vec<String> {
    let mut argv: Vec<String> = raw.collect();
    let mut i = 0;
    while i < argv.len() {
        if argv[i] == "--worker-env"
            && let Some(value) = argv.get(i + 1)
            && let Some((key, _)) = value.split_once('=')
        {
            argv[i + 1] = format!("{key}=<redacted>");
            i += 2;
        } else {
            i += 1;
        }
    }
    argv
}

/// Nanoseconds clamped to `u64::MAX` (`u64::MAX` ns covers ~584 years;
/// the cast cannot truncate after the clamp).
#[allow(clippy::cast_possible_truncation)]
pub(crate) fn nanos_saturated(d: Duration) -> u64 {
    d.as_nanos().min(u128::from(u64::MAX)) as u64
}

/// Wall time since `started`, ns; 0 when the clock reports backwards
/// time.
pub(crate) fn elapsed_ns(started: SystemTime) -> u64 {
    started.elapsed().map_or(0, nanos_saturated)
}

/// Monotonic nanoseconds since `started`, saturating at `u64::MAX`.
pub(crate) fn elapsed_ns_since(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX)
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacted_argv_keeps_worker_env_keys_and_drops_their_values() {
        let sanitize = |args: &[&str]| redacted_argv_from(args.iter().map(|arg| (*arg).to_owned()));
        assert_eq!(
            sanitize(&["bench", "--slice", "1ms"]),
            ["bench", "--slice", "1ms"],
            "ordinary argv passes through untouched"
        );
        assert_eq!(
            sanitize(&["bench", "--worker-env", "API_TOKEN=secret", "--quiet"]),
            ["bench", "--worker-env", "API_TOKEN=<redacted>", "--quiet"],
            "the key stays, the value goes"
        );
        assert_eq!(
            sanitize(&[
                "bench",
                "--worker-env",
                "RAYON_NUM_THREADS=1",
                "--worker-env",
                "X=",
            ]),
            [
                "bench",
                "--worker-env",
                "RAYON_NUM_THREADS=<redacted>",
                "--worker-env",
                "X=<redacted>"
            ],
            "clearing forms redact the same way"
        );
        // Degenerate tails never panic.
        assert_eq!(sanitize(&["bench", "--worker-env"]), [
            "bench",
            "--worker-env"
        ]);
    }

    #[test]
    fn coarse_clocks_raise_the_effective_slice_without_changing_the_cache_key() {
        let cli = cli::Cli::default();
        // A fine clock leaves the default slice alone; a coarse one
        // raises it to a thousand measured ticks.
        let fine = run_measure_config(&cli, 25);
        assert_eq!(fine.slice_ns, 5_000_000);
        assert_eq!(fine.timer_resolution_ns, 25);
        let coarse = run_measure_config(&cli, 50_000);
        assert_eq!(coarse.slice_ns, 50_000_000);
        assert_eq!(coarse.timer_resolution_ns, 50_000);
        // Both runs hash the same requested knobs: the raised slice and
        // the measured resolution are host facts, never key inputs.
        assert_eq!(
            run_cache_hash(&cli),
            history::config_hash(&cli.measure_config())
        );
        // An explicit slice is the user's call: part of the key and
        // never raised.
        let explicit = cli::parse_from(["--slice", "20ms"]).expect("parse");
        let effective = run_measure_config(&explicit, 50_000);
        assert_eq!(effective.slice_ns, 20_000_000);
        assert_ne!(run_cache_hash(&explicit), run_cache_hash(&cli));
    }

    #[test]
    fn env_hash_matches_only_under_tracking() {
        let h = history::EnvHash(0x1234);
        // An untracked run imposes no constraint: every record resumes.
        assert!(env_hash_matches(None, None));
        assert!(env_hash_matches(Some(h), None));
        // A tracking run matches only records with the same tracked
        // values; pre-tracking records (`None`) re-measure once.
        assert!(env_hash_matches(Some(h), Some(h)));
        assert!(!env_hash_matches(None, Some(h)));
        assert!(!env_hash_matches(Some(h), Some(history::EnvHash(0x5678))));
    }
}
