//! Persistent history façade: load/save/resume/gc and the binary cache
//! (DESIGN section 6). Storage lives in the machine-local user cache,
//! never under `target/` or in the repo.

mod fingerprint;
mod mask;
mod schema;

use std::{
    collections::HashSet,
    io,
    io::Write,
    path::{Path, PathBuf},
    sync::Mutex,
    time::{SystemTime, UNIX_EPOCH},
};

pub use fingerprint::{bench_key, config_hash, env_hash, hash_executable};
use xxhash_rust::xxh3::xxh3_128;

use crate::{
    error::Error,
    types::{BenchOutcome, ComparisonOutcome, SampleSet, Timer},
};

/// Identity of an executable: xxh3-128 over the masked binary
/// (DESIGN section 6.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Fingerprint(pub u128);

impl Fingerprint {
    /// Hex form used in directory names and reports.
    #[must_use]
    pub fn to_hex(self) -> String {
        format!("{:032x}", self.0)
    }
}

/// xxh3-128 of the canonical bench id; its hex form is the results filename
/// (DESIGN section 6.2), so user strings never touch the filesystem.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct BenchKey(pub u128);

impl BenchKey {
    /// Hex form used as the results filename.
    #[must_use]
    pub fn to_hex(self) -> String {
        format!("{:032x}", self.0)
    }
}

/// xxh3-128 of the measurement-affecting knobs (DESIGN section 6.2). Two
/// results are comparable for resume only when their `ConfigHash` matches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ConfigHash(pub u128);

impl ConfigHash {
    /// Hex form persisted inside each results file.
    #[must_use]
    pub fn to_hex(self) -> String {
        format!("{:032x}", self.0)
    }
}

/// Parallel identity hash of the user-tracked environment (`--track-env`):
/// xxh3-128 over the sorted (key, value-or-absent) pairs. Runs that track
/// no keys carry no hash, so adding `--track-env` invalidates only the
/// suites that opted into env identity — stored results of untracked
/// runs stay valid until then.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct EnvHash(pub u128);

impl EnvHash {
    /// Hex form persisted inside each results file.
    #[must_use]
    pub fn to_hex(self) -> String {
        format!("{:032x}", self.0)
    }
}

/// One persisted benchmark result (DESIGN section 6.3 results file): the
/// measured outcome plus the storage fields. Raw samples are stored
/// untrimmed so analysis knobs can be recomputed without re-measuring.
#[derive(Debug, Clone, PartialEq)]
pub struct StoredResult {
    pub outcome: BenchOutcome,
    /// Canonical bench id; the file itself is named by the hashed id.
    pub id: String,
    /// Config the result was measured under; the resume check (DESIGN
    /// section 6.4) compares it with the current `ConfigHash`.
    pub config_hash: ConfigHash,
    /// Tracked-environment hash (`--track-env`) of the run that measured
    /// this result; `None` when that run tracked no keys. Checked in
    /// parallel to `config_hash` at resume and compare time.
    pub env_hash: Option<EnvHash>,
    /// Wall-clock start of the measurement, unix seconds.
    pub started_at: u64,
    /// Measurement wall time, ns.
    pub duration_ns: u64,
    /// Measured timer resolution of the run, ns (DESIGN section 4.1) —
    /// persisted so the backfill of additive estimate fields reproduces
    /// the fresh run's one-tick IQR floor (`resolution / iters`).
    /// `None` on records written before the field existed.
    pub timer_resolution_ns: Option<u64>,
    /// Clock the samples were measured on (`wall` or `cpu`, DESIGN
    /// section 4.1): a loaded comparison refuses to pair samples of one
    /// clock with the other. Defaults to `Wall` on records written
    /// before the field existed.
    pub timer: Timer,
    /// Comparison record; present only in compare runs.
    pub comparison: Option<StoredComparison>,
}

impl StoredResult {
    /// New stored result for a solo run, carrying the run's measured
    /// timer resolution; attach a comparison with
    /// [`StoredResult::with_comparison`] for compare runs.
    pub fn new(
        id: impl Into<String>,
        config_hash: ConfigHash,
        outcome: BenchOutcome,
        started_at: u64,
        duration_ns: u64,
        timer_resolution_ns: Option<u64>,
        timer: Timer,
    ) -> Self {
        Self {
            outcome,
            id: id.into(),
            config_hash,
            env_hash: None,
            started_at,
            duration_ns,
            timer_resolution_ns,
            timer,
            comparison: None,
        }
    }

    /// Attach the tracked-environment hash of the measuring run.
    #[must_use]
    pub fn with_env_hash(mut self, env_hash: Option<EnvHash>) -> Self {
        self.env_hash = env_hash;
        self
    }

    /// Attach the comparison record of a compare run.
    #[must_use]
    pub fn with_comparison(mut self, comparison: StoredComparison) -> Self {
        self.comparison = Some(comparison);
        self
    }

    /// Pinned consumption contract (DESIGN section 8): a loaded result
    /// keeps its original note (`imprecise`, `too_fast` — the quality
    /// warning must survive a cached render) and flags
    /// `BenchOutcome::cached`, the separate provenance marker.
    #[must_use]
    pub fn into_outcome(mut self) -> BenchOutcome {
        self.outcome.cached = true;
        self.outcome
    }
}

/// Persisted comparison record: the summary plus both raw sample vectors
/// so later runs can re-analyze the pairing.
#[derive(Debug, Clone, PartialEq)]
pub struct StoredComparison {
    pub outcome: ComparisonOutcome,
    pub a_samples: SampleSet,
    pub b_samples: SampleSet,
}

/// Run metadata persisted as `meta.json`; informational only, never part
/// of any key (DESIGN section 6.3). Toolchain and host facts are
/// best-effort: the caller passes what it can observe.
#[derive(Debug, Clone)]
pub struct RunMeta {
    pub fingerprint: Fingerprint,
    /// Harness version; the caller passes `env!("CARGO_PKG_VERSION")`.
    pub harness_version: String,
    /// Toolchain description (e.g. `rustc -vV`); `None` when not observable.
    pub toolchain: Option<String>,
    /// Full argv of the run (informational, never part of any key).
    pub argv: Vec<String>,
    /// Session start, unix seconds.
    pub session_start: u64,
    /// Session end, unix seconds; `None` while the run is in progress.
    pub session_end: Option<u64>,
    /// Session start, nanoseconds since the epoch: the additive
    /// `latest`-ordering twin of `session_start`, so runs completing in
    /// the same second still order deterministically.
    pub session_start_ns: u64,
    /// Session end, nanoseconds since the epoch; `None` while the run is
    /// in progress. `latest` orders by this field when present.
    pub session_end_ns: Option<u64>,
    /// Benchmark ids of this run.
    pub bench_ids: Vec<String>,
    /// Clock the run measured with (`wall` or `cpu`, DESIGN section 4.1):
    /// informational like every host fact, never part of any key — the
    /// knob itself is hashed into `config_hash`, the annotation travels
    /// here so an archived run says what its numbers mean.
    pub timer: Timer,
    /// Measured timer resolution, ns — a host fact of the measurement
    /// (DESIGN section 4.1), never part of any key: results hashed from
    /// the requested knobs stay comparable while the effective slice a
    /// coarse clock raises differs from the requested one.
    pub timer_resolution_ns: u64,
    /// Effective per-sample slice, ns: the requested `--slice`, raised to
    /// the clock floor on a coarse machine. Informational host fact,
    /// never part of any key.
    pub effective_slice_ns: u64,
    /// Environment warnings from the run-start census (DESIGN section
    /// 3.1), e.g. an active CPU frequency scaling policy. Informational
    /// only: absent (empty) on a quiet machine and on non-Linux.
    pub environment_warnings: Vec<String>,
    /// Rows served from cache this run; `None` while the run is in
    /// progress (the field is filled at run end). Informational only.
    pub cached_rows: Option<usize>,
    /// Values of the `--track-env` keys at run time; a key that was not
    /// set in the environment records `None`. Informational record of the
    /// environment the run measured in; the identity those values fold
    /// into is the parallel `EnvHash` on each result file.
    pub tracked_env: std::collections::BTreeMap<String, Option<String>>,
    /// Best-effort git checkout annotation of the workspace (branch,
    /// commit); informational only, never part of any key.
    pub git: Option<GitFacts>,
}

/// Best-effort git checkout annotation of a run (DESIGN section 6.3):
/// the checked-out branch and commit id, informational only, never part
/// of any key. Computed by the caller from the workspace root and
/// persisted with the run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitFacts {
    /// Branch name; `None` for a detached HEAD.
    pub branch: Option<String>,
    /// Commit id, hex.
    pub commit: String,
}

/// One recorded run of [`History::run_summaries`] (the `--log` view).
#[derive(Debug, Clone)]
pub struct RunSummary {
    pub fp: Fingerprint,
    /// Session end, unix seconds; `None` while the run is in progress.
    pub session_end: Option<u64>,
    /// `latest` ordering rank, nanoseconds.
    pub rank: u128,
    /// Bench count of the run's recorded plan.
    pub bench_count: usize,
    /// Whether the cached executable copy survives.
    pub has_bin: bool,
    /// Environment warnings recorded with the run.
    pub warnings: usize,
    /// Recorded argv (worker-env values redacted).
    pub argv: Vec<String>,
}

/// Newest cached executables kept by [`History::gc`] (DESIGN section 6.5).
pub const DEFAULT_KEEP_BINS: usize = 8;

/// Handle to the workspace-scoped history store.
#[derive(Debug)]
pub struct History {
    /// `<user cache>/tourbillon/workspaces/<ws-key>`.
    root: PathBuf,
    /// Result files already warned about this process: a corrupt or
    /// future-version file warns once, however many load paths touch it.
    warned: Mutex<HashSet<PathBuf>>,
}

/// Open the history store for `workspace` (defaults to the current
/// directory). The cache lives under the platform user cache:
/// `LOCALAPPDATA` on Windows, else `XDG_CACHE_HOME`, else
/// `~/Library/Caches` on macOS and `~/.cache` elsewhere. A cache
/// created on another machine is refused: timing results are machine
/// state, so the marker's host identity gates every reuse (DESIGN
/// section 2 non-goals — the cross-machine refusal).
pub fn open(workspace: Option<PathBuf>) -> io::Result<History> {
    let cache = user_cache_dir().ok_or_else(|| {
        io::Error::other("no user cache directory: set LOCALAPPDATA, XDG_CACHE_HOME, or HOME")
    })?;
    // The Windows fallback off the platform-native path changes where the
    // history lives; say so instead of silently switching semantics.
    if cfg!(windows) && std::env::var_os("LOCALAPPDATA").is_none() {
        eprintln!(
            "warning: LOCALAPPDATA is not set; the history cache falls back to XDG_CACHE_HOME or \
             HOME"
        );
    }
    open_at(&cache, workspace)
}

/// `open` against an explicit cache root; test seam so unit tests never
/// touch the real user cache.
fn open_at(cache_root: &Path, workspace: Option<PathBuf>) -> io::Result<History> {
    let workspace = match workspace {
        Some(path) => path,
        None => std::env::current_dir()?,
    };
    // Absolute (canonical when it exists) so the key does not depend on how
    // the caller spelled the path.
    let abs = std::fs::canonicalize(&workspace).or_else(|_| std::path::absolute(&workspace))?;
    // Linked git worktrees share the main repository's history tree, so
    // the key path resolves through the `.git` pointer first.
    let key_path = linked_worktree_main_root(&abs).unwrap_or_else(|| abs.clone());
    let key_abs = std::fs::canonicalize(&key_path)
        .or_else(|_| std::path::absolute(&key_path))
        .unwrap_or(key_path);
    let ws_key = format!("{:032x}", xxh3_128(key_abs.as_os_str().as_encoded_bytes()));
    let root = cache_root
        .join("tourbillon")
        .join("workspaces")
        .join(&ws_key[..16]);
    std::fs::create_dir_all(&root)?;
    // The store may hold argv with `--worker-env` keys and local timing
    // data; its directories stay 0700 even when the parent cache is
    // wider (e.g. a shared XDG_CACHE_HOME).
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut dir = Some(root.as_path());
        while let Some(current) = dir {
            if current == cache_root {
                break;
            }
            let _ = std::fs::set_permissions(current, std::fs::Permissions::from_mode(0o700));
            dir = current.parent();
        }
    }
    let history = History {
        root,
        warned: Mutex::new(HashSet::new()),
    };
    // Audit record, written once per workspace (DESIGN section 6.3). A
    // marker from another machine refuses the whole store — the run
    // degrades to stateless with a warning instead of silently reusing
    // another machine's timings; a marker written before host ids
    // existed is adopted by adding the field.
    let marker = history.root.join("workspace.json");
    host_gate(&marker, &host_id())?;
    if !marker.exists() {
        write_json_atomic(
            &marker,
            &serde_json::json!({
                "root": abs.to_string_lossy(),
                "created_at": unix_now(),
                "host_id": host_id(),
            }),
        )?;
    }
    Ok(history)
}

/// Enforce the workspace marker's host identity (DESIGN section 6.3):
/// a marker recording a different host refuses the store; a marker
/// written before host ids existed is adopted (the field is added, the
/// other fields preserved); a missing marker passes and the caller
/// writes the fresh one.
fn host_gate(marker: &Path, host: &str) -> io::Result<()> {
    let Some(value) = read_json(marker) else {
        return Ok(());
    };
    match value.get("host_id").and_then(serde_json::Value::as_str) {
        Some(recorded) if recorded == host => Ok(()),
        Some(recorded) => Err(io::Error::other(format!(
            "this history belongs to another machine (host id `{recorded}`); timing results are \
             machine state and are never reused across machines"
        ))),
        _ => {
            let mut value = value;
            value["host_id"] = serde_json::json!(host);
            write_json_atomic(marker, &value)
        },
    }
}

impl History {
    /// Directory of one run: `runs/<fingerprint>/`.
    fn run_dir(&self, fp: &Fingerprint) -> PathBuf {
        self.root.join("runs").join(fp.to_hex())
    }

    /// Load a persisted result; `None` when absent, corrupt, or of an
    /// unknown schema version (DESIGN section 6.4). A present-but-unusable
    /// file warns once per process — corrupt JSON, a newer schema
    /// version, or fields that cannot describe a real measurement
    /// (`iters == 0`, empty samples) — and the bench re-measures; a
    /// broken history never aborts the run.
    #[must_use]
    pub fn load_result(&self, fp: &Fingerprint, key: &BenchKey) -> Option<StoredResult> {
        let path = self
            .run_dir(fp)
            .join("results")
            .join(format!("{}.json", key.to_hex()));
        if !path.exists() {
            return None;
        }
        let bytes = std::fs::read(&path).ok()?;
        let Some(value) = serde_json::from_slice(&bytes).ok() else {
            self.warn_skipped(&path, "corrupt JSON");
            return None;
        };
        if let Some(result) = schema::result_from_json(&value) {
            return Some(result);
        }
        let reason = match value
            .get("schema_version")
            .and_then(serde_json::Value::as_u64)
        {
            Some(version) if version != schema::SCHEMA_VERSION => {
                format!(
                    "schema version {version} is newer than {}",
                    schema::SCHEMA_VERSION
                )
            },
            _ => "corrupt fields".to_owned(),
        };
        self.warn_skipped(&path, &reason);
        None
    }

    /// One warning per unusable file per process: every load path that
    /// touches it (resume, baseline) reports it exactly once.
    fn warn_skipped(&self, path: &Path, reason: &str) {
        let mut warned = self.warned.lock().expect("history warning set");
        if warned.insert(path.to_owned()) {
            eprintln!(
                "warning: skipping {} ({reason}); the bench re-measures",
                path.display()
            );
        }
    }

    /// Persist one benchmark result immediately after it is measured, so
    /// interrupted runs resume (DESIGN section 6.4).
    pub fn save_result(
        &self,
        fp: &Fingerprint,
        key: &BenchKey,
        result: &StoredResult,
    ) -> io::Result<()> {
        let path = self
            .run_dir(fp)
            .join("results")
            .join(format!("{}.json", key.to_hex()));
        write_json_atomic(&path, &schema::result_to_json(result))
    }

    /// Persist run metadata as `meta.json`; informational only, never part
    /// of any key.
    pub fn save_meta(&self, fp: &Fingerprint, meta: &RunMeta) -> io::Result<()> {
        write_json_atomic(
            &self.run_dir(fp).join("meta.json"),
            &schema::meta_to_json(meta),
        )
    }

    /// Cache the measured executable for replay interleave (DESIGN
    /// section 6.3). A copy already present under `fp` is reused: the
    /// fingerprint is the content identity, so a fully-cached run costs
    /// no large-file I/O. A fresh copy lands in a temp file whose masked
    /// hash is verified against `fp` before installation — a binary
    /// relinked between the run's fingerprint and this copy can never
    /// cache new bytes under the old fingerprint. Executables above
    /// 512 MB are skipped with a warning: replay then falls back to a
    /// loaded comparison, which costs a false miss, not an error.
    pub fn cache_executable(&self, fp: &Fingerprint, exe: &Path) -> io::Result<()> {
        const MAX_CACHED_BYTES: u64 = 512 * 1024 * 1024;
        if self.cached_executable(fp).is_some() {
            return Ok(());
        }
        let len = std::fs::metadata(exe)?.len();
        if len > MAX_CACHED_BYTES {
            eprintln!(
                "warning: {} is larger than 512 MB, skipping the cached copy",
                exe.display()
            );
            return Ok(());
        }
        let bin_dir = self.run_dir(fp).join("bin");
        std::fs::create_dir_all(&bin_dir)?;
        let tmp = bin_dir.join(format!("bench-exec.{}.tmp", std::process::id()));
        match copy_streamed(exe, &tmp) {
            Ok(()) => match hash_executable(&tmp) {
                Ok(hashed) if hashed == *fp => install_tmp(&tmp, &bin_dir.join("bench-exec")),
                other => {
                    let _ = std::fs::remove_file(&tmp);
                    Err(io::Error::other(format!(
                        "the executable changed under `{}` mid-run (cached bytes hash as {})",
                        exe.display(),
                        other.map_or_else(|err| err.to_string(), Fingerprint::to_hex)
                    )))
                },
            },
            Err(err) => {
                let _ = std::fs::remove_file(&tmp);
                Err(err)
            },
        }
    }

    /// Cached executable of a run for replay interleave (DESIGN section
    /// 6.6); `None` when the copy is absent (gc'd, oversized, or never
    /// cached), which selects the loaded cross-session comparison.
    #[must_use]
    pub fn cached_executable(&self, fp: &Fingerprint) -> Option<PathBuf> {
        let exe = self.run_dir(fp).join("bin").join("bench-exec");
        exe.is_file().then_some(exe)
    }

    /// Benchmark ids recorded in a run's `meta.json`; empty when the
    /// metadata is unreadable, so a broken history never fails a run.
    /// Comparison uses this to list baseline-only benches as removed.
    #[must_use]
    pub fn run_bench_ids(&self, fp: &Fingerprint) -> Vec<String> {
        read_json(&self.run_dir(fp).join("meta.json"))
            .and_then(|meta| {
                let ids = meta.get("bench_ids")?.as_array()?;
                Some(
                    ids.iter()
                        .filter_map(|id| id.as_str().map(str::to_owned))
                        .collect(),
                )
            })
            .unwrap_or_default()
    }

    /// Whether any run record exists under `fp`: a `meta.json` or a
    /// stored result file in the run directory. `--compare-bin` uses
    /// this to tell a binary the workspace never ran (warn and measure
    /// solo — the loaded fallback needs the recorded samples) from a
    /// recorded run whose plan and results can pair.
    #[must_use]
    pub fn has_run(&self, fp: &Fingerprint) -> bool {
        if self.run_dir(fp).join("meta.json").is_file() {
            return true;
        }
        std::fs::read_dir(self.run_dir(fp).join("results"))
            .is_ok_and(|mut entries| entries.next().is_some())
    }

    /// Resolve `--compare <fp-prefix|latest>` (DESIGN section 6.6).
    /// `latest` picks the run with the newest session end among runs that
    /// have a `meta.json`; a hex prefix must match exactly one run or the
    /// error lists the candidates.
    pub fn resolve_compare(&self, prefix: &str) -> Result<Fingerprint, Error> {
        let runs_dir = self.root.join("runs");
        let entries = std::fs::read_dir(&runs_dir)
            .map_err(|_| Error::Compare("no history recorded for this workspace".into()))?;
        let names: Vec<String> = entries
            .flatten()
            .filter_map(|entry| entry.file_name().into_string().ok())
            .collect();
        if prefix.eq_ignore_ascii_case("latest") {
            return names
                .iter()
                .filter_map(|name| parse_fingerprint(name).map(|fp| (name, fp)))
                .filter_map(|(name, fp)| {
                    let value = read_json(&runs_dir.join(name).join("meta.json"))?;
                    Some((schema::meta_latest_rank(&value)?, fp))
                })
                .max_by_key(|&(rank, _)| rank)
                .map(|(_, fp)| fp)
                .ok_or_else(|| Error::Compare("latest: no completed runs found".into()));
        }
        let needle = prefix.to_ascii_lowercase();
        let matches: Vec<String> = names
            .into_iter()
            .filter(|name| name.starts_with(&needle))
            .collect();
        match matches.as_slice() {
            [] => Err(Error::Compare(format!(
                "no fingerprint matches prefix `{prefix}`"
            ))),
            [only] => parse_fingerprint(only)
                .ok_or_else(|| Error::Compare(format!("`{prefix}` is not a fingerprint"))),
            many => Err(Error::Compare(format!(
                "ambiguous fingerprint prefix `{prefix}`; candidates: {}",
                many.join(", ")
            ))),
        }
    }

    /// Every recorded run of the workspace, newest `latest` rank first
    /// (the `--log` view, DESIGN section 6.6 browsing): one entry per run
    /// directory with a readable `meta.json`.
    #[must_use]
    pub fn run_summaries(&self) -> Vec<RunSummary> {
        let runs_dir = self.root.join("runs");
        let Ok(entries) = std::fs::read_dir(&runs_dir) else {
            return Vec::new();
        };
        let mut summaries: Vec<RunSummary> = entries
            .flatten()
            .filter_map(|entry| {
                let fp = parse_fingerprint(&entry.file_name().to_string_lossy())?;
                let meta = read_json(&self.run_dir(&fp).join("meta.json"))?;
                if meta
                    .get("schema_version")
                    .and_then(serde_json::Value::as_u64)
                    != Some(schema::SCHEMA_VERSION)
                {
                    return None;
                }
                Some(RunSummary {
                    fp,
                    session_end: meta.get("session_end").and_then(serde_json::Value::as_u64),
                    rank: schema::meta_latest_rank(&meta)?,
                    bench_count: meta
                        .get("bench_ids")
                        .and_then(serde_json::Value::as_array)
                        .map_or(0, Vec::len),
                    has_bin: self.cached_executable(&fp).is_some(),
                    warnings: meta
                        .get("environment_warnings")
                        .and_then(serde_json::Value::as_array)
                        .map_or(0, Vec::len),
                    argv: meta
                        .get("argv")
                        .and_then(serde_json::Value::as_array)
                        .map_or_else(Vec::new, |argv| {
                            argv.iter()
                                .filter_map(|arg| arg.as_str().map(str::to_owned))
                                .collect()
                        }),
                })
            })
            .collect();
        summaries.sort_by_key(|summary| std::cmp::Reverse(summary.rank));
        summaries
    }

    /// Prune cached executable copies (`runs/<fp>/bin/`), keeping the
    /// newest `keep_bins` (DESIGN section 6.5); ordering uses the cached
    /// executable's mtime. Corrupt or unreadable entries are skipped
    /// silently. Deletion goes through a tombstone rename, so a
    /// concurrent run that already resolved the bin path sees either
    /// the full copy or nothing, never a half-deleted executable.
    /// Returns the number of pruned directories.
    pub fn gc(&self, keep_bins: usize) -> io::Result<usize> {
        let runs_dir = self.root.join("runs");
        let Ok(entries) = std::fs::read_dir(&runs_dir) else {
            return Ok(0);
        };
        let mut bins: Vec<(SystemTime, PathBuf)> = Vec::new();
        for entry in entries.flatten() {
            let run = entry.path();
            // Leftovers of a previous, interrupted gc: tombstones live
            // beside the `bin` they once were.
            if let Ok(children) = std::fs::read_dir(&run) {
                for child in children.flatten() {
                    if child.file_name().to_string_lossy().starts_with("bin.gc-") {
                        let _ = std::fs::remove_dir_all(child.path());
                    }
                }
            }
            let bin = run.join("bin");
            // The executable inside is the freshness signal; an empty bin
            // directory falls back to its own mtime.
            let metadata =
                std::fs::metadata(bin.join("bench-exec")).or_else(|_| std::fs::metadata(&bin));
            let Ok(metadata) = metadata else { continue };
            let Ok(modified) = metadata.modified() else {
                continue;
            };
            bins.push((modified, bin));
        }
        bins.sort();
        let excess = bins.len().saturating_sub(keep_bins);
        let mut pruned = 0;
        for (_, bin) in bins.iter().take(excess) {
            // Tombstone first: the rename takes the directory out of the
            // reader's path atomically, and the delete below can no longer
            // expose a partial copy.
            let Some((dir, name)) = bin.parent().zip(bin.file_name()) else {
                continue;
            };
            let tomb = dir.join(format!(
                "{}.gc-{}",
                name.to_string_lossy(),
                std::process::id()
            ));
            if std::fs::rename(bin, &tomb).is_ok() && std::fs::remove_dir_all(&tomb).is_ok() {
                pruned += 1;
            }
        }
        Ok(pruned)
    }

    /// Acquire the workspace's measurement lock (DESIGN section 6.5): one
    /// run measures at a time per workspace, so concurrent `cargo bench`
    /// invocations cannot contaminate each other's numbers or fight over
    /// the same result files. Advisory by design: a held lock never
    /// blocks — `None` means the run proceeds under contention, and the
    /// caller warns that the numbers may be noisy. A stale lock (its pid
    /// no longer alive) is reclaimed.
    #[must_use]
    pub fn try_acquire_measure_lock(&self) -> Option<MeasureLock> {
        let path = self.root.join("measure.lock");
        for _ in 0..2 {
            let acquired = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path);
            if let Ok(mut file) = acquired {
                let _ = write!(file, "{}", std::process::id());
                return Some(MeasureLock { path });
            }
            // pid liveness: the lock names its holder; a dead pid means a
            // crashed run, and the lock is reclaimed. Where liveness
            // cannot be determined the lock is treated as held.
            let held = std::fs::read_to_string(&path).ok();
            let stale = held
                .as_deref()
                .and_then(|pid| pid.trim().parse::<u32>().ok())
                .is_some_and(|pid| !pid_is_alive(pid));
            if !stale {
                return None;
            }
            let _ = std::fs::remove_file(&path);
        }
        None
    }
}

/// Best-effort process liveness probe for stale-lock reclaim. Returns
/// `false` only when the OS confirms no process holds `pid`; any
/// ambiguity (permission error, unsupported platform) returns `true` so
/// a live lock is never reclaimed.
fn pid_is_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(unix)]
    {
        let Ok(pid) = libc::pid_t::try_from(pid) else {
            return false;
        };
        // SAFETY: signal 0 probes process existence without delivering a signal.
        if unsafe { libc::kill(pid, 0) } == 0 {
            return true;
        }
        io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
    }
    #[cfg(windows)]
    {
        const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
        const STILL_ACTIVE: u32 = 259;
        const ERROR_INVALID_PARAMETER: i32 = 87;

        unsafe extern "system" {
            fn OpenProcess(
                dw_desired_access: u32,
                b_inherit_handle: i32,
                dw_process_id: u32,
            ) -> *mut std::ffi::c_void;
            fn GetExitCodeProcess(h_process: *mut std::ffi::c_void, lp_exit_code: *mut u32) -> i32;
            fn CloseHandle(h_object: *mut std::ffi::c_void) -> i32;
        }

        // SAFETY: `OpenProcess` with `PROCESS_QUERY_LIMITED_INFORMATION`
        // only queries process state; any returned handle is closed below.
        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if handle.is_null() {
            return io::Error::last_os_error().raw_os_error() != Some(ERROR_INVALID_PARAMETER);
        }
        let mut exit_code: u32 = 0;
        // SAFETY: `handle` is valid and `exit_code` is a writable `u32`.
        let queried = unsafe { GetExitCodeProcess(handle, &raw mut exit_code) } != 0;
        // SAFETY: `handle` was returned by `OpenProcess` and is not used after this call.
        unsafe {
            CloseHandle(handle);
        }
        !queried || exit_code == STILL_ACTIVE
    }
    #[cfg(not(any(unix, windows)))]
    {
        true
    }
}

/// Guard of the workspace measurement lock (DESIGN section 6.5): removes
/// the lock file on drop. A crash leaves it behind, where the stale-pid
/// reclaim of [`History::try_acquire_measure_lock`] picks it up.
#[must_use = "dropping the guard immediately releases the measurement lock"]
pub struct MeasureLock {
    path: PathBuf,
}

impl Drop for MeasureLock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Main-repository root when `workspace` is a linked git worktree: its
/// `.git` is a file containing `gitdir: <main>/.git/worktrees/<name>`;
/// stripping the `/.git/worktrees/<name>` tail recovers the main root.
/// Plain directories, real `.git` directories, and malformed pointers
/// yield `None`; the caller falls back to the workspace path and the
/// open never fails.
fn linked_worktree_main_root(workspace: &Path) -> Option<PathBuf> {
    let dotgit = workspace.join(".git");
    if !dotgit.is_file() {
        return None;
    }
    let text = std::fs::read_to_string(dotgit).ok()?;
    let gitdir = text.trim().strip_prefix("gitdir:")?.trim();
    let components: Vec<_> = Path::new(gitdir).components().collect();
    let main_len = components.len().checked_sub(3)?;
    let is_tail = matches!(
        components.get(main_len).zip(components.get(main_len + 1)),
        Some((
            std::path::Component::Normal(dotgit),
            std::path::Component::Normal(worktrees)
        )) if *dotgit == ".git" && *worktrees == "worktrees"
    );
    if !is_tail {
        return None;
    }
    let main = PathBuf::from_iter(components[..main_len].iter().copied());
    // Relative gitdir entries resolve against the worktree root.
    Some(if main.is_absolute() { main } else { workspace.join(main) })
}

/// Platform user cache directory: `LOCALAPPDATA` on Windows, else an
/// explicit `XDG_CACHE_HOME`, else `~/Library/Caches` on macOS and
/// `~/.cache` elsewhere. The explicit override outranks the platform
/// default so a deliberately set XDG path is honored everywhere.
fn user_cache_dir() -> Option<PathBuf> {
    if cfg!(windows)
        && let Some(dir) = std::env::var_os("LOCALAPPDATA")
    {
        return Some(PathBuf::from(dir));
    }
    if let Some(dir) = std::env::var_os("XDG_CACHE_HOME") {
        return Some(PathBuf::from(dir));
    }
    let home = std::env::var_os("HOME").map(PathBuf::from)?;
    Some(if cfg!(target_os = "macos") { home.join("Library/Caches") } else { home.join(".cache") })
}

/// Stable identity of the measuring machine (DESIGN section 6.3): OS,
/// arch, hostname, and CPU model, each best-effort. Stable across reboots
/// — a reboot must not invalidate a machine's own history — and distinct
/// between machines, so a cache directory shared across hosts (NFS,
/// CI runners) never reuses another machine's timings.
fn host_id() -> String {
    format!(
        "{}/{}|{}|{}",
        std::env::consts::OS,
        std::env::consts::ARCH,
        hostname(),
        cpu_model()
    )
}

/// Machine boot identity, Linux only (`/proc/sys/kernel/random/boot_id`):
/// recorded in `meta.json` as an informational host fact, so a reboot
/// between two runs is visible after the fact. Distinct from `host_id`
/// on purpose — it changes per boot and never gates reuse.
fn boot_id() -> Option<String> {
    let raw = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

/// Best-effort hostname: `COMPUTERNAME` on Windows, the kernel hostname
/// file on Linux, `unknown-host` where neither reads.
fn hostname() -> String {
    if cfg!(windows) {
        return std::env::var("COMPUTERNAME").unwrap_or_else(|_| "unknown-host".to_owned());
    }
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map_or_else(|_| "unknown-host".to_owned(), |host| host.trim().to_owned())
}

/// Best-effort CPU model string: `PROCESSOR_IDENTIFIER` on Windows,
/// the first `model name` of `/proc/cpuinfo` on Linux,
/// `unknown-cpu` where neither reads.
fn cpu_model() -> String {
    if cfg!(windows) {
        return std::env::var("PROCESSOR_IDENTIFIER").unwrap_or_else(|_| "unknown-cpu".to_owned());
    }
    let cpuinfo = std::fs::read_to_string("/proc/cpuinfo").unwrap_or_default();
    for line in cpuinfo.lines() {
        if let Some(model) = line.strip_prefix("model name") {
            return model.trim_start_matches(['\t', ' ', ':']).trim().to_owned();
        }
    }
    "unknown-cpu".to_owned()
}

/// Parse a 32-hex-digit run directory name into a fingerprint.
fn parse_fingerprint(name: &str) -> Option<Fingerprint> {
    if name.len() != 32 {
        return None;
    }
    u128::from_str_radix(name, 16).ok().map(Fingerprint)
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

/// Read one JSON document; unreadable or corrupt files yield `None` so a
/// broken history never fails a run.
fn read_json(path: &Path) -> Option<serde_json::Value> {
    let bytes = std::fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Write one JSON document atomically (DESIGN section 6.3).
fn write_json_atomic(path: &Path, value: &serde_json::Value) -> io::Result<()> {
    write_bytes_atomic(path, &serde_json::to_vec_pretty(value)?)
}

/// Temp file in the destination directory, then rename over the
/// destination (DESIGN section 6.3). A process crash at any point leaves
/// either the old file or a complete new one (rename atomicity — the
/// files are not fsynced, so a power loss may lose both; crash-durability
/// would cost a sync per result write for a cache that re-measures on
/// loss). Self-contained rather than shared with `crate::json`, which is
/// owned by the report lane.
fn write_bytes_atomic(path: &Path, data: &[u8]) -> io::Result<()> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(dir)?;
    let name = path
        .file_name()
        .map_or_else(|| "file".to_string(), |n| n.to_string_lossy().into_owned());
    let tmp = dir.join(format!("{name}.{}.tmp", std::process::id()));
    std::fs::write(&tmp, data)?;
    install_tmp(&tmp, path)
}

/// Rename `tmp` over `dest`, removing an existing `dest` first when the
/// rename refuses to replace it: the first `rename` keeps an atomic
/// replace where the platform offers one (Unix).
pub(crate) fn install_tmp(tmp: &Path, dest: &Path) -> io::Result<()> {
    let installed = if let Ok(()) = std::fs::rename(tmp, dest) {
        Ok(())
    } else {
        let _ = std::fs::remove_file(dest);
        std::fs::rename(tmp, dest)
    };
    if installed.is_err() {
        let _ = std::fs::remove_file(tmp);
    }
    installed
}

/// Streamed copy into `tmp`; the caller installs it atomically. On Unix
/// the source's permission bits are mirrored so the cached executable
/// stays runnable (`File::create` would strip the exec bit).
fn copy_streamed(src: &Path, tmp: &Path) -> io::Result<()> {
    let mut src_file = std::fs::File::open(src)?;
    let mut dst = io::BufWriter::new(std::fs::File::create(tmp)?);
    io::copy(&mut src_file, &mut dst)?;
    dst.flush()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = src_file.metadata()?.permissions().mode();
        std::fs::set_permissions(tmp, std::fs::Permissions::from_mode(mode))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{
        sync::atomic::{AtomicU64, Ordering},
        time::Duration,
    };

    use super::*;
    use crate::Note;

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    /// Temp tree cleaned up on drop. Every test opens history through
    /// `open_at` against this tree so the real user cache is never touched.
    struct TempTree(PathBuf);

    impl TempTree {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!(
                "tourbillon-history-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed),
            ));
            std::fs::create_dir_all(root.join("cache")).expect("create cache dir");
            std::fs::create_dir_all(root.join("ws")).expect("create workspace dir");
            TempTree(root)
        }

        fn cache(&self) -> PathBuf {
            self.0.join("cache")
        }

        fn ws(&self) -> PathBuf {
            self.0.join("ws")
        }
    }

    impl Drop for TempTree {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn open_history(tree: &TempTree) -> History {
        open_at(&tree.cache(), Some(tree.ws())).expect("open history")
    }

    fn sample_result(id: &str) -> StoredResult {
        StoredResult::new(
            id,
            ConfigHash(0x1234),
            BenchOutcome {
                estimate: crate::types::Estimate {
                    mean: 10.0,
                    median: 9.5,
                    mad: 0.5,
                    min: 9.5,
                    max: 10.75,
                    fenced_lo: 9.5,
                    fenced_hi: 10.75,
                    ci: (9.0, 11.0),
                    confidence: 0.95,
                    trimmed: 2,
                },
                samples: SampleSet {
                    iters: 4,
                    ns: vec![40, 39, 38, 43],
                },
                note: Note::Imprecise,
                halves_ratio: crate::engine::halves_ratio(&[40, 39, 38, 43]),
                clone_share: None,
                kernel_share: None,
                cached: false,
            },
            1_700_000_000,
            1_000_000_000,
            Some(25),
            Timer::Wall,
        )
    }

    fn meta_for(fp: Fingerprint, session_end: u64) -> RunMeta {
        RunMeta {
            fingerprint: fp,
            harness_version: "0.1.0".into(),
            toolchain: None,
            argv: vec!["bench".into()],
            session_start: 1,
            session_end: Some(session_end),
            session_start_ns: 1_000_000_000,
            session_end_ns: Some(session_end * 1_000_000_000),
            bench_ids: vec![],
            timer: Timer::Wall,
            timer_resolution_ns: 25,
            effective_slice_ns: 5_000_000,
            environment_warnings: Vec::new(),
            cached_rows: None,
            tracked_env: std::collections::BTreeMap::new(),
            git: None,
        }
    }

    #[test]
    fn has_run_detects_a_recorded_run() {
        let tree = TempTree::new();
        let history = open_history(&tree);
        let fp = Fingerprint(0x1111);
        assert!(
            !history.has_run(&fp),
            "an unrecorded fingerprint has no run"
        );
        history.save_meta(&fp, &meta_for(fp, 1)).expect("save meta");
        assert!(history.has_run(&fp), "a meta.json alone records the run");
        // A meta.json can be lost while results survive: the results are
        // the comparison substance, so they record the run too.
        std::fs::remove_file(history.run_dir(&fp).join("meta.json")).expect("remove meta");
        assert!(!history.has_run(&fp));
        let key = bench_key("sort/quick");
        history
            .save_result(&fp, &key, &sample_result("sort/quick"))
            .expect("save result");
        assert!(history.has_run(&fp));
    }

    #[test]
    fn open_writes_workspace_marker_once() {
        let tree = TempTree::new();
        let history = open_history(&tree);
        let marker = history.root.join("workspace.json");
        let value = read_json(&marker).expect("marker readable");
        assert!(value.get("root").is_some());
        assert!(value.get("created_at").is_some());
        assert!(value.get("host_id").is_some());
        // A pre-existing marker is never overwritten.
        std::fs::write(&marker, br#"{"root":"sentinel","created_at":1}"#).expect("write sentinel");
        open_history(&tree);
        let value = read_json(&marker).expect("marker readable");
        assert_eq!(
            value.get("root").and_then(serde_json::Value::as_str),
            Some("sentinel")
        );
    }

    #[test]
    fn host_gate_adopts_refuses_and_passes() {
        let tree = TempTree::new();
        let marker = tree.cache().join("marker.json");
        // A missing marker passes.
        host_gate(&marker, "host-a").expect("missing marker passes");
        // A matching marker passes.
        write_json_atomic(
            &marker,
            &serde_json::json!({"root": "/ws", "host_id": "host-a"}),
        )
        .expect("write marker");
        host_gate(&marker, "host-a").expect("matching marker passes");
        // Another machine's marker refuses the store.
        let err = host_gate(&marker, "host-b").expect_err("foreign marker refused");
        assert!(err.to_string().contains("another machine"), "got: {err}");
        // A marker written before host ids existed is adopted, other
        // fields preserved.
        write_json_atomic(
            &marker,
            &serde_json::json!({"root": "/ws", "created_at": 7}),
        )
        .expect("write legacy marker");
        host_gate(&marker, "host-a").expect("legacy marker adopted");
        let value = read_json(&marker).expect("marker readable");
        assert_eq!(
            value.get("host_id").and_then(serde_json::Value::as_str),
            Some("host-a")
        );
        assert_eq!(
            value.get("created_at").and_then(serde_json::Value::as_u64),
            Some(7)
        );
        // A garbage marker fails the gate instead of adopting blindly.
        std::fs::write(&marker, b"not json").expect("write garbage");
        // Corrupt reads as absent: the caller rewrites the fresh marker.
        host_gate(&marker, "host-a").expect("corrupt marker treated as absent");
    }

    #[test]
    fn measure_lock_is_exclusive_and_released_on_drop() {
        let tree = TempTree::new();
        let history = open_history(&tree);
        let lock = history
            .try_acquire_measure_lock()
            .expect("first acquisition");
        // A held lock is not re-acquirable.
        assert!(history.try_acquire_measure_lock().is_none());
        drop(lock);
        assert!(
            history.try_acquire_measure_lock().is_some(),
            "the lock file is removed on drop"
        );
        // A stale lock naming a dead pid is reclaimed.
        std::fs::write(history.root.join("measure.lock"), "4194304").expect("write stale lock");
        assert!(
            history.try_acquire_measure_lock().is_some(),
            "a dead holder's lock is reclaimed"
        );
    }

    #[test]
    fn gc_cleans_up_tombstones_from_interrupted_runs() {
        let tree = TempTree::new();
        let history = open_history(&tree);
        let fp = Fingerprint(0xdddd);
        let tomb = history.run_dir(&fp).join("bin.gc-4194304");
        std::fs::create_dir_all(&tomb).expect("create tombstone");
        std::fs::write(tomb.join("bench-exec"), b"exe").expect("write copy");
        assert_eq!(
            history.gc(0).expect("gc"),
            0,
            "the tombstone is not a kept bin"
        );
        assert!(!tomb.exists(), "an interrupted gc's tombstone is removed");
    }

    #[test]
    fn linked_worktree_keys_on_the_main_repository_root() {
        let tree = TempTree::new();
        let main = tree.0.join("main");
        let worktree = tree.0.join("wt");
        let gitdir = main.join(".git").join("worktrees").join("feature");
        std::fs::create_dir_all(&gitdir).expect("create main git dir");
        std::fs::create_dir_all(&worktree).expect("create worktree dir");
        std::fs::write(
            worktree.join(".git"),
            format!("gitdir: {}\n", gitdir.display()),
        )
        .expect("write .git pointer");
        let main_history = open_at(&tree.cache(), Some(main)).expect("open main");
        let linked_history = open_at(&tree.cache(), Some(worktree)).expect("open linked worktree");
        // All worktrees of one repository share a single history tree.
        assert_eq!(linked_history.root, main_history.root);
        // A second worktree of the same repo lands on the same tree too.
        let worktree2 = tree.0.join("wt2");
        std::fs::create_dir_all(&worktree2).expect("create second worktree");
        std::fs::write(
            worktree2.join(".git"),
            format!("gitdir: {}\n", gitdir.display()),
        )
        .expect("write .git pointer");
        let second_history = open_at(&tree.cache(), Some(worktree2)).expect("open second worktree");
        assert_eq!(second_history.root, main_history.root);
    }

    #[test]
    fn non_worktree_layouts_fall_back_to_the_path_key() {
        let tree = TempTree::new();
        let ws = tree.ws();
        let direct = open_history(&tree);
        // A garbage `.git` file never fails or reroutes the key.
        std::fs::write(ws.join(".git"), "not a gitdir pointer").expect("write garbage");
        assert_eq!(open_history(&tree).root, direct.root);
        // A `gitdir:` pointer without the worktrees layout falls back too.
        std::fs::write(ws.join(".git"), "gitdir: /elsewhere/repo.git\n").expect("write pointer");
        assert_eq!(open_history(&tree).root, direct.root);
        // A real `.git` directory (plain repository) keeps the path key.
        std::fs::remove_file(ws.join(".git")).expect("remove pointer");
        std::fs::create_dir(ws.join(".git")).expect("create .git dir");
        assert_eq!(open_history(&tree).root, direct.root);
    }

    #[test]
    fn result_save_load_round_trip_and_resume() {
        let tree = TempTree::new();
        let history = open_history(&tree);
        let fp = Fingerprint(0xaaaa);
        let key = bench_key("sort/quick/n=1000");
        let stored = sample_result("sort/quick/n=1000");
        history
            .save_result(&fp, &key, &stored)
            .expect("save result");
        let loaded = history.load_result(&fp, &key).expect("load result");
        assert_eq!(loaded, stored);
        // Resume semantics (DESIGN section 6.4): a matching config_hash
        // loads back, and the pinned consumption contract flags the
        // cached provenance while preserving the note.
        assert_eq!(loaded.config_hash, stored.config_hash);
        let outcome = loaded.into_outcome();
        assert_eq!(outcome.note, Note::Imprecise);
        assert!(outcome.cached);
        // Absent key yields None.
        assert!(history.load_result(&fp, &bench_key("missing")).is_none());
    }

    #[test]
    fn comparison_record_round_trips_with_raw_samples() {
        let tree = TempTree::new();
        let history = open_history(&tree);
        let fp = Fingerprint(0xabcd);
        let key = bench_key("sort/quick/n=1000");
        let comparison = ComparisonOutcome {
            a: "cand".to_owned(),
            b: "base".to_owned(),
            baseline_note: None,
            baseline_config_hash: None,
            diff_mean: 25.0,
            pct: 2.5,
            ci: (20.0, 30.0),
            confidence: 0.95,
            verdict: crate::types::Verdict::Regressed,
            mode: crate::types::CompareMode::ReplayInterleave,
            inconclusive_reason: None,
            confirmation: None,
            baseline_config_differs: false,
            pairs: 4,
            iters: 8,
            a_samples: vec![820, 824, 821, 823],
            b_samples: vec![800, 802, 799, 803],
        };
        let record = StoredComparison {
            outcome: comparison.clone(),
            a_samples: SampleSet {
                iters: 8,
                ns: comparison.a_samples.clone(),
            },
            b_samples: SampleSet {
                iters: 8,
                ns: comparison.b_samples.clone(),
            },
        };
        let stored = sample_result("sort/quick/n=1000").with_comparison(record);
        history
            .save_result(&fp, &key, &stored)
            .expect("save result");
        let loaded = history.load_result(&fp, &key).expect("load result");
        assert_eq!(loaded, stored);
        let record = loaded.comparison.expect("comparison persisted");
        assert_eq!(record.outcome.a_samples, vec![820, 824, 821, 823]);
        assert_eq!(record.outcome.b_samples, vec![800, 802, 799, 803]);
    }

    #[test]
    fn save_result_overwrites_existing_file() {
        let tree = TempTree::new();
        let history = open_history(&tree);
        let fp = Fingerprint(0xcccc);
        let key = bench_key("x");
        history
            .save_result(&fp, &key, &sample_result("x"))
            .expect("save first");
        let mut second = sample_result("x");
        second.outcome.samples.ns = vec![400, 401];
        history
            .save_result(&fp, &key, &second)
            .expect("save second");
        let loaded = history.load_result(&fp, &key).expect("load result");
        assert_eq!(loaded.outcome.samples.ns, second.outcome.samples.ns);
    }

    #[test]
    fn corrupt_or_future_version_results_yield_none() {
        let tree = TempTree::new();
        let history = open_history(&tree);
        let fp = Fingerprint(0xbbbb);
        let key = bench_key("x");
        let stored = sample_result("x");
        history
            .save_result(&fp, &key, &stored)
            .expect("save result");
        let path = history
            .run_dir(&fp)
            .join("results")
            .join(format!("{}.json", key.to_hex()));

        // Corrupt bytes: skipped, never fatal (criterion's abort is the
        // anti-pattern).
        std::fs::write(&path, b"{not json").expect("write corrupt");
        assert!(history.load_result(&fp, &key).is_none());

        // A degenerate record (`iters == 0`, empty samples) reads as
        // corrupt: it cannot describe a real measurement.
        let mut degenerate = schema::result_to_json(&sample_result("x"));
        degenerate["iters"] = serde_json::json!(0);
        std::fs::write(&path, serde_json::to_vec(&degenerate).expect("serialize"))
            .expect("write degenerate");
        assert!(history.load_result(&fp, &key).is_none());

        // Future schema version: treated as absent (safe direction).
        let future = {
            let mut value = schema::result_to_json(&stored);
            value["schema_version"] = serde_json::json!(99);
            serde_json::to_string_pretty(&value).expect("serialize")
        };
        std::fs::write(&path, future).expect("write future");
        assert!(history.load_result(&fp, &key).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn history_directories_are_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let tree = TempTree::new();
        let history = open_history(&tree);
        for dir in [
            tree.cache().join("tourbillon"),
            tree.cache().join("tourbillon").join("workspaces"),
            history.root.clone(),
        ] {
            let mode = std::fs::metadata(&dir)
                .expect("metadata")
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o700, "{} is wider than 0700", dir.display());
        }
    }

    #[test]
    fn resolve_compare_latest_uses_newest_session_end() {
        let tree = TempTree::new();
        let history = open_history(&tree);
        let old = Fingerprint(0x1111);
        let new = Fingerprint(0x2222);
        let no_meta = Fingerprint(0x3333);
        history
            .save_meta(&old, &meta_for(old, 100))
            .expect("save meta");
        history
            .save_meta(&new, &meta_for(new, 200))
            .expect("save meta");
        history
            .save_result(&no_meta, &bench_key("x"), &sample_result("x"))
            .expect("save result");
        assert_eq!(history.resolve_compare("latest").expect("resolve"), new);
        // Runs without a meta.json never win `latest`.
        history
            .save_meta(&no_meta, &meta_for(no_meta, 50))
            .expect("save meta");
        assert_eq!(history.resolve_compare("latest").expect("resolve"), new);
        // A newer session end wins even for an older run.
        history
            .save_meta(&old, &meta_for(old, 300))
            .expect("save meta");
        assert_eq!(history.resolve_compare("latest").expect("resolve"), old);
        // Empty history fails cleanly.
        let tree2 = TempTree::new();
        let history2 = open_history(&tree2);
        assert!(history2.resolve_compare("latest").is_err());
    }

    #[test]
    fn resolve_compare_prefix_unique_ambiguous_none() {
        let tree = TempTree::new();
        let history = open_history(&tree);
        let a = Fingerprint(0x0000_0000_0000_0000_0000_0000_0000_0aaa);
        let b = Fingerprint(0x0000_0000_0000_0000_0000_0000_0000_0bbb);
        history.save_meta(&a, &meta_for(a, 1)).expect("save meta");
        history.save_meta(&b, &meta_for(b, 2)).expect("save meta");
        let a_hex = a.to_hex();
        let b_hex = b.to_hex();

        assert_eq!(history.resolve_compare(&a_hex).expect("resolve"), a);
        assert_eq!(
            history
                .resolve_compare(&b_hex[..b_hex.len() - 2])
                .expect("resolve"),
            b
        );

        let common = a_hex
            .chars()
            .zip(b_hex.chars())
            .take_while(|(x, y)| x == y)
            .count();
        let ambiguous = history
            .resolve_compare(&a_hex[..common])
            .expect_err("ambiguous prefix");
        assert!(
            ambiguous.to_string().contains("ambiguous"),
            "got: {ambiguous}"
        );
        assert!(ambiguous.to_string().contains(a_hex.as_str()));
        assert!(ambiguous.to_string().contains(b_hex.as_str()));

        let none = history
            .resolve_compare("ffffffffffffffff")
            .expect_err("no match");
        assert!(none.to_string().contains("no fingerprint matches"));
    }

    #[test]
    fn gc_keeps_newest_bins() {
        let tree = TempTree::new();
        let history = open_history(&tree);
        let fps: Vec<Fingerprint> = (0..3u128).map(Fingerprint).collect();
        for fp in &fps {
            let bin = history.run_dir(fp).join("bin");
            std::fs::create_dir_all(&bin).expect("create bin dir");
            std::fs::write(bin.join("bench-exec"), b"exe").expect("write copy");
            // Distinct mtimes so newest-keeps ordering is observable.
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(history.gc(DEFAULT_KEEP_BINS).expect("gc"), 0);
        assert_eq!(history.gc(2).expect("gc"), 1);
        assert!(!history.run_dir(&fps[0]).join("bin").exists());
        assert!(history.run_dir(&fps[1]).join("bin").exists());
        assert!(history.run_dir(&fps[2]).join("bin").exists());
        // Corrupt entries are skipped silently: a result-only run dir has
        // no bin and does not count.
        history
            .save_result(&Fingerprint(0xeeee), &bench_key("x"), &sample_result("x"))
            .expect("save result");
        assert_eq!(history.gc(0).expect("gc"), 2);
    }

    #[test]
    fn cache_executable_reuses_present_copies_and_verifies_fresh_ones() {
        let tree = TempTree::new();
        let history = open_history(&tree);
        let exe = tree.ws().join("bench-executable");
        std::fs::write(&exe, b"payload").expect("write exe");
        let fp = hash_executable(&exe).expect("fingerprint");
        history.cache_executable(&fp, &exe).expect("cache");
        let dest = history.run_dir(&fp).join("bin").join("bench-exec");
        assert_eq!(std::fs::read(&dest).expect("read copy"), b"payload");
        // An existing copy is the content identity: the source relinked
        // to new bytes under the same fingerprint never replaces it.
        std::fs::write(&exe, b"payload2").expect("relink exe");
        history.cache_executable(&fp, &exe).expect("cache");
        assert_eq!(std::fs::read(&dest).expect("read copy"), b"payload");
        // With the copy gone, the cache installs fresh bytes — verified
        // against the fingerprint, so relinked bytes are refused.
        std::fs::remove_file(&dest).expect("remove copy");
        let err = history
            .cache_executable(&fp, &exe)
            .expect_err("relinked bytes are refused");
        assert!(err.to_string().contains("changed"), "got: {err}");
        assert!(!dest.exists(), "the refused copy never installs");
        std::fs::write(&exe, b"payload").expect("restore exe");
        history.cache_executable(&fp, &exe).expect("cache");
        assert_eq!(std::fs::read(&dest).expect("read copy"), b"payload");
        // No stray temp files remain.
        let leftovers: Vec<_> = std::fs::read_dir(history.run_dir(&fp).join("bin"))
            .expect("read bin dir")
            .flatten()
            .map(|e| e.file_name())
            .collect();
        assert_eq!(leftovers.len(), 1);
    }
}
