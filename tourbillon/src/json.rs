//! serde_json `Value`-based writer and reader helpers (no derive).
//!
//! Run document field names are a contract: renames
//! require a `schema_version` bump. Layout of the run document:
//!
//! - top level: `schema_version` (1), `session_start` (unix seconds, `null` when unknown),
//!   `session_end` (unix seconds, `null` while the run is in progress), `fingerprint` (hex string
//!   or `null`), `harness_version`, `toolchain` (string or `null`), `host` (`os`/`arch` from
//!   `std::env::consts`), `argv` (the run's full command line), `bench_ids` (the binary's full plan
//!   in dispatch order, independent of any run filter), `config_hash` (hex of the measurement
//!   knobs), `share_threshold` (the analysis-only `--share-threshold` fraction behind the note
//!   column's clone/kernel share annotations; never hashed into `config_hash`), `compare_baseline`
//!   (label or `null`), `config`, `results`, and `environment_warnings` (array, present only when
//!   the run-start census found something). Compare runs carry `compare_baseline_label` (the
//!   user-facing `--compare` spec or `--compare-bin` path) and, when the baseline held benches
//!   absent from the current plan, a `removed` array of baseline-only bench ids. A run cut short by
//!   the `--max-suite-time` budget carries a `skipped` array of the bench and pair ids that never
//!   ran. Run metadata mirrors `meta.json`; unlike the per-run file the document is the CI archive,
//!   so results and comparisons carry their raw sample arrays.
//! - `config`: `slice_ns`, `precision`, `confidence`, `max_time_ns`, `noise_threshold`,
//!   `min_samples`, `timer` (`"wall"` | `"cpu"`, the clock the samples measure on),
//!   `timer_resolution_ns` (mirrors `MeasureConfig`; the last is the measured clock granularity).
//! - `results[i]`: `id`, `provenance` (`"measured"` | `"cached"`), `tags` (optional; the tags
//!   declared on the bench and its enclosing groups, present only when the bench declares any),
//!   `estimate` (`mean_ns`, `median_ns`, `mad_ns`, `min_ns`, `max_ns`, `fenced_lo_ns`,
//!   `fenced_hi_ns`, `ci` as `[lo, hi]`, `confidence`, `trimmed`), `samples` (`iters`, `count`, and
//!   the raw untrimmed sample array `ns`, wall times in ns — the document is the re-analysis
//!   archive, so the raw data travels with it), `note` (`"none"` | `"imprecise"` | `"too_fast"` |
//!   `"cached"`), `halves_ratio` (optional; the mean of the second time half over the mean of the
//!   first, taken over the raw samples in collection order — above 1 the bench slowed across the
//!   run, below 1 it sped up — present whenever the halves carry a positive mean, so an archived
//!   document exposes in-run drift without the history store), `throughput` (optional; `unit`
//!   (`"bytes"` IEC 1024 | `"bytes_decimal"` SI | `"bits"` SI | `"elements"` SI), `count`,
//!   `per_sec`, plus the rate CI `per_sec_lo`/`per_sec_hi` mapped monotonically from the time CI
//!   when it is positive-finite), `clone_share_pct` (optional; percent of the per-iteration
//!   estimate spent cloning, present only on entries whose timed body clones a harness-built value
//!   — `bench_with_setup_mut`, the `ab_pair_mut` arms, and the attribute `args` entries), and for
//!   compare runs `comparison`.
//! - `comparison`: `candidate`, `baseline`, `diff_mean_ns`, `pct`, `ci` as `[lo, hi]`,
//!   `confidence_level`, `verdict` (`"improved"` | `"regressed"` | `"unchanged"` |
//!   `"inconclusive"`), `mode` (`"replay_interleave"` | `"loaded_cross_session"`), `confidence`
//!   (`"high"` | `"low"`; low when loaded cross-session), `pairs`, `iters`, `a_samples`/`b_samples`
//!   (the raw per-pair wall times of both sides, so the pairing can be re-analyzed without the
//!   history store), two optional baseline-annotation fields — `baseline_note` (the stored baseline
//!   record's quality note, same labels as `note`) and `baseline_config_hash` (hex of the
//!   measurement config the baseline was measured under), present only on comparisons that paired
//!   against a stored record — plus two optional layout-confirmation fields: `inconclusive_reason`
//!   (`"cap"` | `"unconfirmed"` | `"placement"`, present when an `inconclusive` verdict records its
//!   stop reason) and `confirmation` (present when a change verdict was confirmed or its
//!   confirmation was skipped: `{status: "confirmed", second_pct, second_ci}` | `{status:
//!   "confirmed-in-process", second_pct, second_ci}` | `{status: "unconfirmed", second_verdict,
//!   second_pct, second_ci}` | `{status: "unconfirmed-in-process", second_verdict, second_pct,
//!   second_ci}` | `{status: "failed", reason}` | `{status: "skipped"}` | `{status:
//!   "skipped-for-cost"}`; the `-in-process` statuses mark a cheap-and-micro pair whose
//!   confirmation redraws reran the pair loop in-process over the same compiled layout copies, and
//!   `skipped-for-cost` marks a cost-adaptive skip), plus the optional `baseline_config_differs`
//!   (`true` when the baseline run's `config_hash` differs from the current run's).
//! - `ab` (present only when the run measured A/B pairs): one record per pair — `id`, `candidate`,
//!   `baseline` (arm bench ids), `cand_iters`, `base_iters`, `cand_mean_ns`, `cand_ci` as `[lo,
//!   hi]`, `diff_mean_ns`, `pct`, `ci` as `[lo, hi]`, `confidence_level`, `verdict`, plus the same
//!   optional `inconclusive_reason` and `confirmation` fields as `comparison`, plus the copy sweep
//!   of a duplicated pair: `layout_copies` (the copy count), `copy_pcts` (one percent effect per
//!   measured copy), `copy_pairs` (the pair count per measured copy, aligned with `copy_pcts`),
//!   `copy_pct_spread` (largest minus smallest), all four absent on unduplicated pairs. Also
//!   carries `pairs`, `throughput` (optional; same object as the results' `throughput`, rate
//!   derived from the candidate arm), `kernel_share_pct` (optional; percent of the pair's sampled
//!   wall time spent in kernel mode), `cand_samples`, `base_samples` (raw per-pair wall times;
//!   pairs persist nowhere else, so the run document carries the raw data).

use std::{
    io::{self, Write},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use serde_json::{Value, json};

use crate::types::{
    AbOutcome, BenchMeta, BenchOutcome, CompareMode, ComparisonOutcome, ConfirmDraw, Confirmation,
    InconclusiveReason, MeasureConfig, Note, Throughput, Verdict,
};

/// Current run-document schema version.
pub const SCHEMA_VERSION: u64 = 1;

/// Run-level metadata for the run document. All fields are informational;
/// none participate in any key.
pub struct RunInfo {
    /// Wall-clock time the run started.
    pub session_start: Option<SystemTime>,
    /// Wall-clock time the run finished; `None` while still running.
    pub session_end: Option<SystemTime>,
    /// Fingerprint hex of the measured executable, when the caller has one.
    pub fingerprint: Option<String>,
    /// Harness version string (`env!("CARGO_PKG_VERSION")`).
    pub harness_version: String,
    /// Toolchain description; `None` when not observable (best-effort,
    /// mirrors `meta.json`).
    pub toolchain: Option<String>,
    /// Full argv of the run.
    pub argv: Vec<String>,
    /// Benchmark ids of the binary's full plan, independent of any run
    /// filter.
    pub bench_ids: Vec<String>,
    /// Hex of the measurement configuration hash.
    pub config_hash: String,
    /// Baseline label for compare runs; `None` for solo runs.
    pub compare_baseline: Option<String>,
    /// User-facing `--compare` spec (`latest` or a fingerprint prefix);
    /// `None` for solo runs. `compare_baseline` carries the resolved
    /// fingerprint, this field carries what the user asked for.
    pub compare_baseline_label: Option<String>,
    /// Baseline-only bench ids (removed rows); empty on solo runs.
    pub removed: Vec<String>,
    /// `--share-threshold` as a fraction: the annotation band behind the
    /// note column's clone/kernel share annotations. Analysis-only: it
    /// never enters `config_hash`, and the header records it so the
    /// annotation bands of archived runs are comparable.
    pub share_threshold: f64,
    /// Measurement configuration summary.
    pub config: MeasureConfig,
    /// Environment warnings from the run-start census.
    /// The field appears only when the census found something, so
    /// quiet-machine documents keep their exact shape.
    pub environment_warnings: Vec<String>,
    /// Ids of the benches and A/B pairs the `--max-suite-time` budget
    /// skipped; empty (and the field absent) when nothing was skipped.
    /// The budget is analysis-only: it changes which benches ran,
    /// never what a measured number means.
    pub skipped: Vec<String>,
}

/// One result entry: a bench identity with its outcome and, for compare
/// runs, its comparison record.
pub struct ReportEntry<'a> {
    /// Canonical bench id.
    pub id: &'a str,
    /// Tags declared on the bench and its enclosing groups.
    pub tags: &'a [String],
    pub outcome: &'a BenchOutcome,
    pub comparison: Option<&'a ComparisonOutcome>,
    /// Optional per-iteration work volume for throughput reporting.
    pub throughput: Option<Throughput>,
}

/// Build the run document.
#[must_use]
pub fn run_document_with_ab(
    info: &RunInfo,
    entries: &[ReportEntry<'_>],
    ab: &[(BenchMeta, AbOutcome)],
) -> Value {
    let session_start = info.session_start.map(|t| {
        t.duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or_default()
    });
    let session_end = info.session_end.map(|t| {
        t.duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or_default()
    });
    let mut doc = json!({
        "schema_version": SCHEMA_VERSION,
        "session_start": session_start,
        "session_end": session_end,
        "fingerprint": info.fingerprint,
        "harness_version": info.harness_version,
        "toolchain": info.toolchain,
        "host": {
            "os": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
        },
        "argv": info.argv,
        "bench_ids": info.bench_ids,
        "config": {
            "slice_ns": info.config.slice_ns,
            "precision": info.config.precision,
            "confidence": info.config.confidence,
            "max_time_ns": info.config.max_time_ns,
            "noise_threshold": info.config.noise_threshold,
            "min_samples": info.config.min_samples,
            "timer": info.config.timer.name(),
            "timer_resolution_ns": info.config.timer_resolution_ns,
        },
        "config_hash": info.config_hash,
        "share_threshold": info.share_threshold,
        "compare_baseline": info.compare_baseline,
        "results": entries.iter().map(result_value).collect::<Vec<_>>(),
    });
    if let Some(label) = &info.compare_baseline_label {
        doc["compare_baseline_label"] = json!(label);
    }
    if !info.removed.is_empty() {
        doc["removed"] = json!(&info.removed);
    }
    if !info.environment_warnings.is_empty() {
        doc["environment_warnings"] = json!(&info.environment_warnings);
    }
    if !info.skipped.is_empty() {
        doc["skipped"] = json!(&info.skipped);
    }
    if !ab.is_empty() {
        doc["ab"] = Value::Array(
            ab.iter()
                .map(|(meta, outcome)| ab_value(meta, outcome))
                .collect(),
        );
    }
    doc
}

/// One per-benchmark result object.
fn result_value(entry: &ReportEntry<'_>) -> Value {
    let outcome = entry.outcome;
    let estimate = &outcome.estimate;
    let mut value = json!({
        "id": entry.id,
        "provenance": provenance(outcome.cached),
        "estimate": {
            "mean_ns": estimate.mean,
            "median_ns": estimate.median,
            "mad_ns": estimate.mad,
            "min_ns": estimate.min,
            "max_ns": estimate.max,
            "fenced_lo_ns": estimate.fenced_lo,
            "fenced_hi_ns": estimate.fenced_hi,
            "ci": [estimate.ci.0, estimate.ci.1],
            "confidence": estimate.confidence,
            "trimmed": estimate.trimmed,
        },
        "samples": {
            "iters": outcome.samples.iters,
            "count": outcome.samples.ns.len(),
            // Raw untrimmed wall times: the document is the archive a
            // later analysis (different trim, different CI, distribution
            // plot) re-runs from, without the history store.
            "ns": outcome.samples.ns,
        },
        "note": note_value(outcome.note),
    });
    if !entry.tags.is_empty() {
        // Additive field: tag-less benches keep the exact old record
        // shape.
        value["tags"] = json!(entry.tags);
    }
    if let Some(tp) = entry.throughput {
        // A degenerate (`too_fast`) estimate reports no rate, point or CI;
        // the time CI maps to a rate CI whenever it is positive-finite.
        let degenerate = outcome.note == Note::TooFast;
        let per_sec = if degenerate { None } else { tp.per_sec(estimate.mean) };
        let per_sec_ci = if degenerate { None } else { tp.per_sec_ci(estimate.ci) };
        value["throughput"] = throughput_value(tp, per_sec, per_sec_ci);
    }
    if let Some(ratio) = outcome.halves_ratio {
        // Additive: the in-run drift signal over the raw samples'
        // collection order — informational, never a verdict input.
        value["halves_ratio"] = json!(ratio);
    }
    if let Some(share) = outcome.clone_share {
        // Percent units, matching the document's `pct` fields; the
        // persisted record stores the fraction.
        value["clone_share_pct"] = json!(share * 100.0);
    }
    if let Some(share) = outcome.kernel_share {
        // Percent of the sampled wall time spent in kernel mode;
        // percent units for consistency with the other shares.
        value["kernel_share_pct"] = json!(share * 100.0);
    }
    if let Some(comparison) = entry.comparison {
        value["comparison"] = comparison_value(comparison);
    }
    value
}

/// Provenance label: cached results are reported without re-measurement;
/// the note keeps the original measurement quality.
fn provenance(cached: bool) -> &'static str {
    if cached { "cached" } else { "measured" }
}

fn note_value(note: Note) -> &'static str {
    match note {
        Note::None => "none",
        Note::Imprecise => "imprecise",
        Note::TooFast => "too_fast",
        Note::Cached => "cached",
    }
}

fn verdict_value(verdict: Verdict) -> &'static str {
    match verdict {
        Verdict::Improved => "improved",
        Verdict::Regressed => "regressed",
        Verdict::Unchanged => "unchanged",
        Verdict::Inconclusive => "inconclusive",
    }
}

fn inconclusive_reason_value(reason: InconclusiveReason) -> &'static str {
    match reason {
        InconclusiveReason::Cap => "cap",
        InconclusiveReason::Unconfirmed => "unconfirmed",
        InconclusiveReason::Placement => "placement",
    }
}

/// One draw entry of the confirmation record: `{verdict, pct, ci}`.
/// Every completed redraw is listed in order; a record with none (a
/// skipped confirmation, or a failure before the first draw)
/// serializes no `draws` field.
fn draw_value(draw: &ConfirmDraw) -> Value {
    json!({
        "verdict": verdict_value(draw.verdict),
        "pct": draw.pct,
        "ci": [draw.ci.0, draw.ci.1],
    })
}

fn confirmation_value(confirmation: &Confirmation) -> Value {
    let draws_json = |draws: &[ConfirmDraw]| {
        (!draws.is_empty()).then(|| {
            let list: Vec<Value> = draws.iter().map(draw_value).collect();
            ("draws", json!(list))
        })
    };
    match confirmation {
        Confirmation::Confirmed {
            second_pct,
            second_ci,
            draws,
        }
        | Confirmation::ConfirmedInProcess {
            second_pct,
            second_ci,
            draws,
        } => {
            let status = match confirmation {
                Confirmation::Confirmed { .. } => "confirmed",
                _ => "confirmed-in-process",
            };
            let mut v = json!({
                "status": status,
                "second_pct": second_pct,
                "second_ci": [second_ci.0, second_ci.1],
            });
            if let Some((key, list)) = draws_json(draws) {
                v[key] = list;
            }
            v
        },
        Confirmation::Unconfirmed {
            second_verdict,
            second_pct,
            second_ci,
            draws,
        }
        | Confirmation::UnconfirmedInProcess {
            second_verdict,
            second_pct,
            second_ci,
            draws,
        } => {
            let status = match confirmation {
                Confirmation::Unconfirmed { .. } => "unconfirmed",
                _ => "unconfirmed-in-process",
            };
            let mut v = json!({
                "status": status,
                "second_verdict": verdict_value(*second_verdict),
                "second_pct": second_pct,
                "second_ci": [second_ci.0, second_ci.1],
            });
            if let Some((key, list)) = draws_json(draws) {
                v[key] = list;
            }
            v
        },
        Confirmation::Failed { reason, draws } => {
            let mut v = json!({
                "status": "failed",
                "reason": reason,
            });
            if let Some((key, list)) = draws_json(draws) {
                v[key] = list;
            }
            v
        },
        Confirmation::Skipped => json!({ "status": "skipped" }),
        Confirmation::SkippedForCost => json!({ "status": "skipped-for-cost" }),
    }
}

/// The optional layout-confirmation fields shared by comparison records
/// and A/B pair records.
fn confirm_fields(
    value: &mut Value,
    inconclusive_reason: Option<InconclusiveReason>,
    confirmation: Option<&Confirmation>,
) {
    if let Some(reason) = inconclusive_reason {
        value["inconclusive_reason"] = json!(inconclusive_reason_value(reason));
    }
    if let Some(confirmation) = confirmation {
        value["confirmation"] = confirmation_value(confirmation);
    }
}

/// Comparison record in the run document, including both sides' raw
/// per-pair wall times: the run document is the CI archive, so the
/// pairing can be re-analyzed from the document alone.
fn comparison_value(comparison: &ComparisonOutcome) -> Value {
    let (mode, confidence) = match comparison.mode {
        CompareMode::ReplayInterleave => ("replay_interleave", "high"),
        CompareMode::LoadedCrossSession => ("loaded_cross_session", "low"),
    };
    let mut value = json!({
        "candidate": comparison.a,
        "baseline": comparison.b,
        "diff_mean_ns": comparison.diff_mean,
        "pct": comparison.pct,
        "ci": [comparison.ci.0, comparison.ci.1],
        "confidence_level": comparison.confidence,
        "verdict": verdict_value(comparison.verdict),
        "mode": mode,
        "confidence": confidence,
        "pairs": comparison.pairs,
        "iters": comparison.iters,
        "a_samples": comparison.a_samples,
        "b_samples": comparison.b_samples,
    });
    // Additive: the baseline's own quality note and config hash, so an
    // archived comparison shows what it was compared against without
    // the local history store. Solo rows and comparisons produced
    // before the fields existed carry neither.
    if let Some(note) = comparison.baseline_note {
        value["baseline_note"] = json!(note_value(note));
    }
    if let Some(hash) = &comparison.baseline_config_hash {
        value["baseline_config_hash"] = json!(hash);
    }
    confirm_fields(
        &mut value,
        comparison.inconclusive_reason,
        comparison.confirmation.as_ref(),
    );
    // Written only when the baseline run measured under a different
    // config, so matching pairs keep the exact old record shape.
    if comparison.baseline_config_differs {
        value["baseline_config_differs"] = json!(true);
    }
    value
}

/// The `throughput` object: unit, per-iteration count, point rate, and
/// the rate CI `per_sec_lo`/`per_sec_hi` when the time CI maps (additive:
/// degenerate estimates carry neither).
fn throughput_value(tp: Throughput, per_sec: Option<f64>, per_sec_ci: Option<(f64, f64)>) -> Value {
    let (unit, count) = match tp {
        Throughput::Bytes(n) => ("bytes", n),
        Throughput::BytesDecimal(n) => ("bytes_decimal", n),
        Throughput::Bits(n) => ("bits", n),
        Throughput::Elements(n) => ("elements", n),
    };
    let mut value = json!({
        "unit": unit,
        "count": count,
        "per_sec": per_sec,
    });
    if let Some((lo, hi)) = per_sec_ci {
        value["per_sec_lo"] = json!(lo);
        value["per_sec_hi"] = json!(hi);
    }
    value
}

/// A/B pair record in the run document. The raw
/// per-pair sample arrays are included — unlike comparison records, the
/// pair's raw data persists nowhere else (the arms store their own solo
/// samples; the ratio is always re-measured).
fn ab_value(meta: &BenchMeta, outcome: &AbOutcome) -> Value {
    let mut value = json!({
        "id": outcome.id,
        "candidate": outcome.candidate,
        "baseline": outcome.baseline,
        "cand_iters": outcome.cand_iters,
        "base_iters": outcome.base_iters,
        "cand_mean_ns": outcome.cand_mean,
        "cand_ci": [outcome.cand_ci.0, outcome.cand_ci.1],
        "diff_mean_ns": outcome.diff_mean,
        "pct": outcome.pct,
        "ci": [outcome.ci.0, outcome.ci.1],
        "confidence_level": outcome.confidence,
        "verdict": verdict_value(outcome.verdict),
        "pairs": outcome.pairs,
        "cand_samples": outcome.cand_samples,
        "base_samples": outcome.base_samples,
    });
    if !meta.tags.is_empty() {
        // Additive field: tag-less pairs keep the exact old record shape.
        value["tags"] = json!(meta.tags);
    }
    confirm_fields(
        &mut value,
        outcome.inconclusive_reason,
        outcome.confirmation.as_ref(),
    );
    if let Some(share) = outcome.kernel_share {
        // Percent of the pair's sampled wall time spent in kernel mode.
        value["kernel_share_pct"] = json!(share * 100.0);
    }
    // Copy sweep of a duplicated pair: the count, one
    // percent effect per measured copy, its pair count, and the
    // percent spread. Absent on unduplicated pairs, so their records
    // keep the exact old shape.
    if let Some(copies) = outcome.layout_copies {
        value["layout_copies"] = json!(copies);
        let pcts = outcome.copy_pcts.as_deref().unwrap_or(&[]);
        value["copy_pcts"] = json!(pcts);
        let counts = outcome.copy_pairs.as_deref().unwrap_or(&[]);
        value["copy_pairs"] = json!(counts);
        let (lo, hi) = crate::engine::copies_range(pcts);
        value["copy_pct_spread"] = json!(hi - lo);
    }
    if let Some(tp) = meta.throughput {
        value["throughput"] = throughput_value(
            tp,
            tp.per_sec(outcome.cand_mean),
            tp.per_sec_ci(outcome.cand_ci),
        );
    }
    value
}

/// Write the run document to `path`: `"-"` writes compact JSON to stdout,
/// any other path writes pretty JSON atomically (temp file, then
/// remove-then-rename on Windows).
pub fn write_run_document(path: &str, doc: &Value) -> io::Result<()> {
    if path == "-" {
        let stdout = io::stdout();
        let mut out = stdout.lock();
        serde_json::to_writer(&mut out, doc)?;
        out.write_all(b"\n")?;
        out.flush()
    } else {
        write(Path::new(path), doc)
    }
}

/// Write a JSON document atomically: create the parent directory when
/// missing, write to a temp file beside the target, then rename it over
/// the target (an existing target is removed first only where the
/// platform rename refuses to replace). Errors name the offending path.
pub fn write(path: &Path, value: &Value) -> io::Result<()> {
    let text = serde_json::to_string_pretty(value)
        .map_err(|err| io::Error::other(format!("{}: {err}", path.display())))?;
    let tmp = sibling_temp(path);
    let result = (|| -> io::Result<()> {
        let dir = path
            .parent()
            .filter(|dir| !dir.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(dir)?;
        std::fs::write(&tmp, text.as_bytes())?;
        crate::history::install_tmp(&tmp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result.map_err(|err| io::Error::new(err.kind(), format!("{}: {err}", path.display())))
}

/// Temp-file path next to `path` (same directory, so the rename stays on
/// one filesystem). The pid suffix avoids collisions between processes.
fn sibling_temp(path: &Path) -> PathBuf {
    use std::fmt::Write as _;
    let mut name = path
        .file_name()
        .map_or_else(|| "json".to_owned(), |n| n.to_string_lossy().into_owned());
    let _ = write!(name, ".tmp{}", std::process::id());
    path.with_file_name(name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{
        AbOutcome, BenchOutcome, CompareMode, ComparisonOutcome, Confirmation, Estimate,
        InconclusiveReason, MeasureConfig, Note, SampleSet, Timer, Verdict,
    };

    /// Run document of a pair-less run: the shipped entry point with an
    /// empty `ab` list, so pair-less documents keep the exact shape of
    /// previous versions.
    fn run_document(info: &RunInfo, entries: &[ReportEntry<'_>]) -> Value {
        run_document_with_ab(info, entries, &[])
    }

    /// Read a JSON document. Corrupt input yields `None` so callers can
    /// skip it; a broken history never fails a run.
    fn read(path: &Path) -> Option<Value> {
        let bytes = std::fs::read(path).ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    fn estimate() -> Estimate {
        Estimate {
            mean: 890.1,
            median: 890.0,
            mad: 1.2,
            min: 880.0,
            max: 905.0,
            fenced_lo: 883.0,
            fenced_hi: 899.0,
            ci: (885.0, 896.0),
            confidence: 0.95,
            trimmed: 2,
        }
    }

    fn outcome(note: Note) -> BenchOutcome {
        BenchOutcome {
            estimate: estimate(),
            samples: SampleSet {
                iters: 10,
                ns: vec![8900; 60],
            },
            note,
            halves_ratio: None,
            clone_share: None,
            kernel_share: None,
            cached: false,
        }
    }

    /// A cached row: provenance flag set, original quality note kept.
    fn cached_outcome(note: Note) -> BenchOutcome {
        let mut outcome = outcome(note);
        outcome.cached = true;
        outcome
    }

    fn comparison(mode: CompareMode) -> ComparisonOutcome {
        ComparisonOutcome {
            a: "cand".to_owned(),
            b: "base".to_owned(),
            baseline_note: None,
            baseline_config_hash: None,
            diff_mean: 12.3,
            pct: 1.23,
            ci: (0.8, 1.6),
            confidence: 0.95,
            verdict: Verdict::Regressed,
            mode,
            inconclusive_reason: None,
            confirmation: None,
            baseline_config_differs: false,
            pairs: 40,
            iters: 10,
            a_samples: vec![1000; 40],
            b_samples: vec![900; 40],
        }
    }

    fn config() -> MeasureConfig {
        MeasureConfig {
            slice_ns: 5_000_000,
            precision: 0.02,
            confidence: 0.95,
            max_time_ns: 10_000_000_000,
            noise_threshold: 0.01,
            min_samples: 0,
            timer: Timer::Wall,
            timer_resolution_ns: 25,
        }
    }

    #[test]
    fn run_document_round_trips_through_serde() {
        let comparison = comparison(CompareMode::LoadedCrossSession);
        let entries = [
            ReportEntry {
                tags: &[],
                id: "sort/quick",
                outcome: &outcome(Note::Imprecise),
                comparison: None,
                throughput: None,
            },
            ReportEntry {
                tags: &[],
                id: "sort/insertion",
                outcome: &cached_outcome(Note::Imprecise),
                comparison: Some(&comparison),
                throughput: None,
            },
        ];
        let info = RunInfo {
            session_start: Some(UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000)),
            session_end: Some(UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000)),
            fingerprint: Some("deadbeef".to_owned()),
            harness_version: env!("CARGO_PKG_VERSION").to_owned(),
            toolchain: None,
            argv: vec!["tourbillon".to_owned()],
            bench_ids: vec!["bench".to_owned()],
            config_hash: "0123abcd".to_owned(),
            compare_baseline_label: None,
            removed: Vec::new(),
            share_threshold: 0.05,
            config: config(),
            compare_baseline: Some("deadbe".to_owned()),
            environment_warnings: Vec::new(),
            skipped: Vec::new(),
        };
        let text =
            serde_json::to_string(&run_document(&info, &entries)).expect("test precondition");
        let doc: Value = serde_json::from_str(&text).expect("test precondition");

        assert_eq!(doc["schema_version"], SCHEMA_VERSION);
        assert_eq!(doc["session_start"], 1_700_000_000);
        assert_eq!(doc["session_end"], 1_700_000_000);
        assert_eq!(doc["fingerprint"], "deadbeef");
        assert_eq!(doc["harness_version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(doc["toolchain"], Value::Null);
        assert_eq!(doc["host"]["os"], std::env::consts::OS);
        assert_eq!(doc["host"]["arch"], std::env::consts::ARCH);
        assert_eq!(doc["argv"], json!(["tourbillon"]));
        assert_eq!(doc["bench_ids"], json!(["bench"]));
        assert_eq!(doc["config_hash"], "0123abcd");
        assert_eq!(doc["share_threshold"], 0.05);
        assert_eq!(doc["compare_baseline"], "deadbe");
        assert!(doc.get("compare_baseline_label").is_none(), "{doc}");
        assert!(
            doc.get("removed").is_none(),
            "solo documents carry no removed array"
        );
        assert_eq!(doc["config"]["slice_ns"], 5_000_000);
        assert_eq!(doc["config"]["noise_threshold"], 0.01);
        assert_eq!(doc["config"]["timer_resolution_ns"], 25);

        let results = doc["results"].as_array().expect("test precondition");
        assert_eq!(results.len(), 2);
        assert_eq!(results[0]["id"], "sort/quick");
        assert_eq!(results[0]["provenance"], "measured");
        assert_eq!(results[0]["note"], "imprecise");
        assert_eq!(results[0]["samples"]["count"], 60);
        assert_eq!(results[0]["samples"]["iters"], 10);
        assert_eq!(
            results[0]["samples"]["ns"]
                .as_array()
                .expect("raw samples")
                .len(),
            60
        );
        assert_eq!(results[0]["samples"]["ns"][0], 8900);
        assert_eq!(results[0]["estimate"]["mean_ns"], 890.1);
        assert_eq!(results[0]["estimate"]["ci"][0], 885.0);
        assert_eq!(results[0]["estimate"]["trimmed"], 2);
        assert_eq!(results[0]["estimate"]["min_ns"], 880.0);
        assert_eq!(results[0]["estimate"]["max_ns"], 905.0);
        assert_eq!(results[0]["estimate"]["fenced_lo_ns"], 883.0);
        assert_eq!(results[0]["estimate"]["fenced_hi_ns"], 899.0);
        assert!(
            results[0].get("comparison").is_none(),
            "solo rows carry no comparison"
        );

        assert_eq!(results[1]["provenance"], "cached");
        assert_eq!(results[1]["note"], "imprecise");
        let cmp = &results[1]["comparison"];
        assert_eq!(cmp["verdict"], "regressed");
        assert_eq!(cmp["mode"], "loaded_cross_session");
        assert_eq!(cmp["confidence"], "low");
        assert_eq!(cmp["confidence_level"], 0.95);
        assert_eq!(cmp["pairs"], 40);
        assert_eq!(
            cmp["a_samples"]
                .as_array()
                .expect("raw candidate samples")
                .len(),
            40
        );
        assert_eq!(
            cmp["b_samples"]
                .as_array()
                .expect("raw baseline samples")
                .len(),
            40
        );
    }

    #[test]
    fn comparison_baseline_annotation_is_optional() {
        // A comparison that paired against a stored record carries the
        // baseline's own quality note and config hash; solo rows and
        // comparisons produced before the fields carry neither.
        let mut annotated = comparison(CompareMode::ReplayInterleave);
        annotated.baseline_note = Some(Note::Imprecise);
        annotated.baseline_config_hash = Some("0123abcd".to_owned());
        // Bound before the array: rustc 1.88 (the MSRV) rejects a
        // reference to this temporary inside the array literal.
        let bare = comparison(CompareMode::ReplayInterleave);
        let entries = [
            ReportEntry {
                tags: &[],
                id: "sort/annotated",
                outcome: &outcome(Note::None),
                comparison: Some(&annotated),
                throughput: None,
            },
            ReportEntry {
                tags: &[],
                id: "sort/plain",
                outcome: &outcome(Note::None),
                comparison: Some(&bare),
                throughput: None,
            },
        ];
        let info = RunInfo {
            session_start: None,
            session_end: None,
            fingerprint: None,
            harness_version: env!("CARGO_PKG_VERSION").to_owned(),
            toolchain: None,
            argv: vec!["tourbillon".to_owned()],
            bench_ids: vec!["bench".to_owned()],
            config_hash: "0123abcd".to_owned(),
            compare_baseline_label: None,
            removed: Vec::new(),
            share_threshold: 0.05,
            config: config(),
            compare_baseline: None,
            environment_warnings: Vec::new(),
            skipped: Vec::new(),
        };
        let doc = run_document(&info, &entries);
        let results = doc["results"].as_array().expect("results");
        let annotated = &results[0]["comparison"];
        assert_eq!(annotated["baseline_note"], "imprecise");
        assert_eq!(annotated["baseline_config_hash"], "0123abcd");
        let plain = &results[1]["comparison"];
        assert!(plain.get("baseline_note").is_none(), "{plain}");
        assert!(plain.get("baseline_config_hash").is_none(), "{plain}");
    }

    #[test]
    fn run_document_lists_baseline_label_and_removed() {
        // The resolved fingerprint and the user-facing spec travel as two
        // fields, and baseline-only ids list in `removed`, so an archived
        // compare document maps every table row to the actual baseline.
        let entries = [ReportEntry {
            tags: &[],
            id: "bench",
            outcome: &outcome(Note::None),
            comparison: None,
            throughput: None,
        }];
        let info = RunInfo {
            session_start: None,
            session_end: None,
            fingerprint: Some("deadbeef".to_owned()),
            harness_version: env!("CARGO_PKG_VERSION").to_owned(),
            toolchain: None,
            argv: vec!["tourbillon".to_owned()],
            bench_ids: vec!["bench".to_owned()],
            config_hash: "0123abcd".to_owned(),
            compare_baseline: Some("deadbeef".to_owned()),
            compare_baseline_label: Some("latest".to_owned()),
            removed: vec!["ghost/bench".to_owned()],
            share_threshold: 0.05,
            config: config(),
            environment_warnings: Vec::new(),
            skipped: Vec::new(),
        };
        let doc = run_document(&info, &entries);
        assert_eq!(doc["compare_baseline"], "deadbeef");
        assert_eq!(doc["compare_baseline_label"], "latest");
        assert_eq!(doc["removed"], json!(["ghost/bench"]));
    }

    #[test]
    fn ab_records_carry_the_pairing_and_raw_samples() {
        let ab = AbOutcome {
            id: "sort/pdq_vs_insertion".to_owned(),
            candidate: "sort/pdq_vs_insertion/candidate".to_owned(),
            baseline: "sort/pdq_vs_insertion/baseline".to_owned(),
            cand_iters: 120,
            base_iters: 8,
            cand_mean: 410.5,
            cand_ci: (405.0, 416.0),
            diff_mean: -3500.0,
            pct: -89.5,
            ci: (-3600.0, -3400.0),
            confidence: 0.95,
            verdict: Verdict::Improved,
            inconclusive_reason: None,
            confirmation: None,
            layout_copies: None,
            copy_pcts: None,
            copy_pairs: None,
            pairs: 24,
            cand_samples: vec![49_000; 24],
            base_samples: vec![460_000; 24],
            kernel_share: None,
        };
        let rows = [(
            BenchMeta {
                id: ab.id.clone(),
                group: vec!["sort".to_owned()],
                tags: Vec::new(),
                index: 7,
                throughput: None,
            },
            ab,
        )];
        let entries = [ReportEntry {
            tags: &[],
            id: "bench",
            outcome: &outcome(Note::None),
            comparison: None,
            throughput: None,
        }];
        let info = RunInfo {
            session_start: None,
            session_end: None,
            fingerprint: None,
            harness_version: env!("CARGO_PKG_VERSION").to_owned(),
            toolchain: None,
            argv: vec!["tourbillon".to_owned()],
            bench_ids: vec!["bench".to_owned()],
            config_hash: "0123abcd".to_owned(),
            compare_baseline_label: None,
            removed: Vec::new(),
            share_threshold: 0.05,
            config: config(),
            compare_baseline: None,
            environment_warnings: Vec::new(),
            skipped: Vec::new(),
        };
        let doc = run_document_with_ab(&info, &entries, &rows);
        let ab = &doc["ab"];
        assert_eq!(ab.as_array().expect("ab array").len(), 1);
        let record = &ab[0];
        assert_eq!(record["id"], "sort/pdq_vs_insertion");
        assert_eq!(record["candidate"], "sort/pdq_vs_insertion/candidate");
        assert_eq!(record["baseline"], "sort/pdq_vs_insertion/baseline");
        assert_eq!(record["cand_iters"], 120);
        assert_eq!(record["base_iters"], 8);
        assert_eq!(record["cand_mean_ns"], 410.5);
        assert_eq!(record["cand_ci"][0], 405.0);
        assert_eq!(record["diff_mean_ns"], -3500.0);
        assert_eq!(record["pct"], -89.5);
        assert_eq!(record["verdict"], "improved");
        assert_eq!(record["pairs"], 24);
        assert_eq!(
            record["cand_samples"]
                .as_array()
                .expect("raw samples")
                .len(),
            24
        );
        assert_eq!(
            record["base_samples"]
                .as_array()
                .expect("raw samples")
                .len(),
            24
        );

        // The plain entry point keeps the pair-less document shape.
        let plain = run_document(&info, &entries);
        assert!(plain.get("ab").is_none(), "no ab field without pairs");
        assert_eq!(plain["results"].as_array().expect("results").len(), 1);
    }

    #[test]
    fn ab_records_carry_the_copy_sweep_when_duplicated() {
        // A duplicated pair reports the copy count, one percent per
        // measured copy, the pair count per copy, and their spread; an
        // unduplicated pair keeps the exact old record shape.
        let ab = |layout_copies, copy_pcts, copy_pairs, verdict| AbOutcome {
            id: "pair".to_owned(),
            candidate: "pair/candidate".to_owned(),
            baseline: "pair/baseline".to_owned(),
            cand_iters: 8,
            base_iters: 8,
            cand_mean: 100.0,
            cand_ci: (90.0, 110.0),
            diff_mean: 50.0,
            pct: 100.0,
            ci: (40.0, 60.0),
            confidence: 0.95,
            verdict,
            inconclusive_reason: if verdict == Verdict::Inconclusive {
                Some(InconclusiveReason::Placement)
            } else {
                None
            },
            confirmation: None,
            layout_copies,
            copy_pcts,
            copy_pairs,
            pairs: 4,
            cand_samples: vec![800; 4],
            base_samples: vec![400; 4],
            kernel_share: None,
        };
        let meta = BenchMeta {
            id: "pair".to_owned(),
            group: vec![],
            tags: Vec::new(),
            index: 0,
            throughput: None,
        };
        let info = RunInfo {
            session_start: Some(UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000)),
            session_end: Some(UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000)),
            fingerprint: Some("deadbeef".to_owned()),
            harness_version: env!("CARGO_PKG_VERSION").to_owned(),
            toolchain: None,
            argv: vec!["tourbillon".to_owned()],
            bench_ids: vec!["bench".to_owned()],
            config_hash: "0123abcd".to_owned(),
            compare_baseline_label: None,
            removed: Vec::new(),
            share_threshold: 0.05,
            config: config(),
            compare_baseline: None,
            environment_warnings: vec![],
            skipped: Vec::new(),
        };
        let rows = [(
            meta.clone(),
            ab(
                Some(4),
                Some(vec![10.0, 12.0, -89.5, 8.0]),
                Some(vec![2, 2, 2, 2]),
                Verdict::Inconclusive,
            ),
        )];
        let doc = run_document_with_ab(&info, &[], &rows);
        let record = &doc["ab"][0];
        assert_eq!(record["layout_copies"], 4);
        assert_eq!(
            record["copy_pcts"],
            serde_json::json!([10.0, 12.0, -89.5, 8.0])
        );
        assert_eq!(record["copy_pairs"], serde_json::json!([2, 2, 2, 2]));
        assert_eq!(record["copy_pct_spread"], 101.5);
        assert_eq!(record["inconclusive_reason"], "placement");

        // Unduplicated: none of the copy fields.
        let rows = [(meta, ab(None, None, None, Verdict::Regressed))];
        let doc = run_document_with_ab(&info, &[], &rows);
        let record = &doc["ab"][0];
        assert!(record.get("layout_copies").is_none(), "{record}");
        assert!(record.get("copy_pcts").is_none(), "{record}");
        assert!(record.get("copy_pairs").is_none(), "{record}");
        assert!(record.get("copy_pct_spread").is_none(), "{record}");
        assert!(record.get("inconclusive_reason").is_none(), "{record}");
    }

    #[test]
    fn ab_records_carry_declared_tags_additively() {
        let meta = |tags: Vec<String>| BenchMeta {
            id: "pair".to_owned(),
            group: vec![],
            tags,
            index: 0,
            throughput: None,
        };
        let ab = || AbOutcome {
            id: "pair".to_owned(),
            candidate: "pair/candidate".to_owned(),
            baseline: "pair/baseline".to_owned(),
            cand_iters: 8,
            base_iters: 8,
            cand_mean: 100.0,
            cand_ci: (90.0, 110.0),
            diff_mean: 50.0,
            pct: 100.0,
            ci: (40.0, 60.0),
            confidence: 0.95,
            verdict: Verdict::Improved,
            inconclusive_reason: None,
            confirmation: None,
            layout_copies: None,
            copy_pcts: None,
            copy_pairs: None,
            pairs: 4,
            cand_samples: vec![800; 4],
            base_samples: vec![400; 4],
            kernel_share: None,
        };
        let info = RunInfo {
            session_start: None,
            session_end: None,
            fingerprint: None,
            harness_version: env!("CARGO_PKG_VERSION").to_owned(),
            toolchain: None,
            argv: vec!["tourbillon".to_owned()],
            bench_ids: vec!["bench".to_owned()],
            config_hash: "0123abcd".to_owned(),
            compare_baseline_label: None,
            removed: Vec::new(),
            share_threshold: 0.05,
            config: config(),
            compare_baseline: None,
            environment_warnings: vec![],
            skipped: Vec::new(),
        };
        let doc = run_document_with_ab(&info, &[], &[(
            meta(vec!["core".to_owned(), "slow".to_owned()]),
            ab(),
        )]);
        assert_eq!(doc["ab"][0]["tags"], serde_json::json!(["core", "slow"]));
        // Tag-less pairs keep the exact old record shape.
        let doc = run_document_with_ab(&info, &[], &[(meta(Vec::new()), ab())]);
        assert!(doc["ab"][0].get("tags").is_none(), "{}", doc["ab"][0]);
    }

    #[test]
    fn confirmation_and_reason_fields_are_optional() {
        // Confirmed: both fields present with the second draw's numbers.
        let mut confirmed = comparison(CompareMode::ReplayInterleave);
        confirmed.confirmation = Some(Confirmation::Confirmed {
            second_pct: 1.20,
            second_ci: (1.0, 1.4),
            draws: Vec::new(),
        });
        let entries = [ReportEntry {
            tags: &[],
            id: "sort/quick",
            outcome: &outcome(Note::None),
            comparison: Some(&confirmed),
            throughput: None,
        }];
        let info = RunInfo {
            session_start: None,
            session_end: None,
            fingerprint: None,
            harness_version: env!("CARGO_PKG_VERSION").to_owned(),
            toolchain: None,
            argv: vec!["tourbillon".to_owned()],
            bench_ids: vec!["bench".to_owned()],
            config_hash: "0123abcd".to_owned(),
            compare_baseline_label: None,
            removed: Vec::new(),
            share_threshold: 0.05,
            config: config(),
            compare_baseline: None,
            environment_warnings: Vec::new(),
            skipped: Vec::new(),
        };
        let doc = run_document(&info, &entries);
        let confirmation = &doc["results"][0]["comparison"]["confirmation"];
        assert_eq!(confirmation["status"], "confirmed");
        assert_eq!(confirmation["second_pct"], 1.20);
        assert_eq!(confirmation["second_ci"], json!([1.0, 1.4]));
        assert!(
            doc["results"][0]["comparison"]
                .get("inconclusive_reason")
                .is_none(),
            "a change verdict carries no stop reason"
        );

        // Unconfirmed downgrade: the verdict turns inconclusive with its
        // stop reason.
        let mut downgraded = comparison(CompareMode::ReplayInterleave);
        downgraded.verdict = Verdict::Inconclusive;
        downgraded.pct = 0.0;
        downgraded.inconclusive_reason = Some(InconclusiveReason::Unconfirmed);
        downgraded.confirmation = Some(Confirmation::Unconfirmed {
            second_verdict: Verdict::Unchanged,
            second_pct: 0.1,
            second_ci: (0.0, 0.2),
            draws: Vec::new(),
        });
        let doc = run_document(&info, &[ReportEntry {
            tags: &[],
            id: "sort/quick",
            outcome: &outcome(Note::None),
            comparison: Some(&downgraded),
            throughput: None,
        }]);
        let record = &doc["results"][0]["comparison"];
        assert_eq!(record["verdict"], "inconclusive");
        assert_eq!(record["inconclusive_reason"], "unconfirmed");
        let confirmation = &record["confirmation"];
        assert_eq!(confirmation["status"], "unconfirmed");
        assert_eq!(confirmation["second_verdict"], "unchanged");
        assert_eq!(confirmation["second_pct"], 0.1);

        // A multi-draw confirmation lists every draw; a single-draw
        // record keeps the exact old shape with no `draws` array.
        let mut multi = comparison(CompareMode::ReplayInterleave);
        multi.confirmation = Some(Confirmation::Confirmed {
            second_pct: 1.2,
            second_ci: (1.0, 1.4),
            draws: vec![
                ConfirmDraw {
                    verdict: Verdict::Regressed,
                    pct: 1.1,
                    ci: (0.9, 1.3),
                },
                ConfirmDraw {
                    verdict: Verdict::Regressed,
                    pct: 1.2,
                    ci: (1.0, 1.4),
                },
            ],
        });
        let doc = run_document(&info, &[ReportEntry {
            tags: &[],
            id: "sort/quick",
            outcome: &outcome(Note::None),
            comparison: Some(&multi),
            throughput: None,
        }]);
        let confirmation = &doc["results"][0]["comparison"]["confirmation"];
        assert_eq!(confirmation["draws"].as_array().map(Vec::len), Some(2));
        assert_eq!(confirmation["draws"][0]["verdict"], "regressed");
        assert_eq!(confirmation["draws"][1]["pct"], 1.2);
        let doc = run_document(&info, &[ReportEntry {
            tags: &[],
            id: "sort/quick",
            outcome: &outcome(Note::None),
            comparison: Some(&confirmed),
            throughput: None,
        }]);
        assert!(
            doc["results"][0]["comparison"]["confirmation"]
                .get("draws")
                .is_none(),
            "a single-draw record keeps the exact old shape"
        );

        // A/B records carry the same fields; absent without a
        // confirmation.
        let mut ab = AbOutcome {
            id: "pair".to_owned(),
            candidate: "pair/candidate".to_owned(),
            baseline: "pair/baseline".to_owned(),
            cand_iters: 8,
            base_iters: 8,
            cand_mean: 100.0,
            cand_ci: (90.0, 110.0),
            diff_mean: 50.0,
            pct: 100.0,
            ci: (40.0, 60.0),
            confidence: 0.95,
            verdict: Verdict::Regressed,
            inconclusive_reason: None,
            confirmation: Some(Confirmation::Skipped),
            layout_copies: None,
            copy_pcts: None,
            copy_pairs: None,
            pairs: 4,
            cand_samples: vec![800; 4],
            base_samples: vec![400; 4],
            kernel_share: None,
        };
        let meta = BenchMeta {
            id: "pair".to_owned(),
            group: Vec::new(),
            tags: Vec::new(),
            index: 0,
            throughput: None,
        };
        let doc = run_document_with_ab(&info, &[], &[(meta.clone(), ab.clone())]);
        assert_eq!(doc["ab"][0]["confirmation"]["status"], "skipped");
        ab.confirmation = None;
        ab.verdict = Verdict::Inconclusive;
        ab.inconclusive_reason = Some(InconclusiveReason::Cap);
        let doc = run_document_with_ab(&info, &[], &[(meta, ab)]);
        assert_eq!(doc["ab"][0]["inconclusive_reason"], "cap");
        assert!(doc["ab"][0].get("confirmation").is_none());
    }

    #[test]
    fn comparison_records_annotate_baseline_config_mismatch() {
        // The annotation appears only on the mismatched record; a
        // matching pair keeps the exact old comparison shape.
        let info = RunInfo {
            session_start: None,
            session_end: None,
            fingerprint: None,
            harness_version: env!("CARGO_PKG_VERSION").to_owned(),
            toolchain: None,
            argv: vec!["tourbillon".to_owned()],
            bench_ids: vec!["bench".to_owned()],
            config_hash: "0123abcd".to_owned(),
            compare_baseline_label: None,
            removed: Vec::new(),
            share_threshold: 0.05,
            config: config(),
            compare_baseline: None,
            environment_warnings: Vec::new(),
            skipped: Vec::new(),
        };
        let mut mixed = comparison(CompareMode::LoadedCrossSession);
        mixed.baseline_config_differs = true;
        let doc = run_document(&info, &[ReportEntry {
            tags: &[],
            id: "sort/quick",
            outcome: &outcome(Note::None),
            comparison: Some(&mixed),
            throughput: None,
        }]);
        assert_eq!(
            doc["results"][0]["comparison"]["baseline_config_differs"],
            true
        );
        let doc = run_document(&info, &[ReportEntry {
            tags: &[],
            id: "sort/quick",
            outcome: &outcome(Note::None),
            comparison: Some(&comparison(CompareMode::LoadedCrossSession)),
            throughput: None,
        }]);
        assert!(
            doc["results"][0]["comparison"]
                .get("baseline_config_differs")
                .is_none(),
            "matching pairs keep the old shape: {doc}"
        );
    }

    #[test]
    fn tags_are_optional_per_result() {
        // Declared tags list as an array; tag-less benches keep the exact
        // old record shape with no field.
        let entries = [
            ReportEntry {
                tags: &["core".to_owned(), "slow".to_owned()],
                id: "sort/quick",
                outcome: &outcome(Note::None),
                comparison: None,
                throughput: None,
            },
            ReportEntry {
                tags: &[],
                id: "plain",
                outcome: &outcome(Note::None),
                comparison: None,
                throughput: None,
            },
        ];
        let info = RunInfo {
            session_start: None,
            session_end: None,
            fingerprint: None,
            harness_version: env!("CARGO_PKG_VERSION").to_owned(),
            toolchain: None,
            argv: vec!["tourbillon".to_owned()],
            bench_ids: vec!["bench".to_owned()],
            config_hash: "0123abcd".to_owned(),
            compare_baseline_label: None,
            removed: Vec::new(),
            share_threshold: 0.05,
            config: config(),
            compare_baseline: None,
            environment_warnings: Vec::new(),
            skipped: Vec::new(),
        };
        let doc = run_document(&info, &entries);
        let results = doc["results"].as_array().expect("results");
        assert_eq!(results[0]["tags"], json!(["core", "slow"]));
        assert!(
            results[1].get("tags").is_none(),
            "tag-less benches carry no tags field"
        );
    }

    #[test]
    fn halves_ratio_is_optional() {
        // The drift ratio lists whenever the halves carry a positive
        // mean; degenerate entries keep the exact old record shape.
        let mut drifting = outcome(Note::None);
        drifting.halves_ratio = Some(1.12);
        let entries = [
            ReportEntry {
                tags: &[],
                id: "drifting",
                outcome: &drifting,
                comparison: None,
                throughput: None,
            },
            ReportEntry {
                tags: &[],
                id: "steady",
                outcome: &outcome(Note::None),
                comparison: None,
                throughput: None,
            },
        ];
        let info = RunInfo {
            session_start: None,
            session_end: None,
            fingerprint: None,
            harness_version: env!("CARGO_PKG_VERSION").to_owned(),
            toolchain: None,
            argv: vec!["tourbillon".to_owned()],
            bench_ids: vec!["bench".to_owned()],
            config_hash: "0123abcd".to_owned(),
            compare_baseline_label: None,
            removed: Vec::new(),
            share_threshold: 0.05,
            config: config(),
            compare_baseline: None,
            environment_warnings: Vec::new(),
            skipped: Vec::new(),
        };
        let doc = run_document(&info, &entries);
        let results = doc["results"].as_array().expect("results");
        assert_eq!(results[0]["halves_ratio"], 1.12);
        assert!(
            results[1].get("halves_ratio").is_none(),
            "a ratio-less row keeps the exact old shape"
        );
    }

    #[test]
    fn clone_share_pct_is_optional_and_in_percent() {
        let mut shared = outcome(Note::None);
        shared.clone_share = Some(0.624);
        let entries = [
            ReportEntry {
                tags: &[],
                id: "setup/heavy",
                outcome: &shared,
                comparison: None,
                throughput: None,
            },
            ReportEntry {
                tags: &[],
                id: "plain",
                outcome: &outcome(Note::None),
                comparison: None,
                throughput: None,
            },
        ];
        let info = RunInfo {
            session_start: None,
            session_end: None,
            fingerprint: None,
            harness_version: env!("CARGO_PKG_VERSION").to_owned(),
            toolchain: None,
            argv: vec!["tourbillon".to_owned()],
            bench_ids: vec!["bench".to_owned()],
            config_hash: "0123abcd".to_owned(),
            compare_baseline_label: None,
            removed: Vec::new(),
            share_threshold: 0.05,
            config: config(),
            compare_baseline: None,
            environment_warnings: Vec::new(),
            skipped: Vec::new(),
        };
        let doc = run_document(&info, &entries);
        let results = doc["results"].as_array().expect("results");
        assert_eq!(results[0]["clone_share_pct"], 62.4);
        assert!(
            results[1].get("clone_share_pct").is_none(),
            "entries without a shared input carry no share"
        );
    }

    #[test]
    fn kernel_share_pct_is_optional_and_in_percent() {
        // Same shape as the clone share: percent units in the run
        // document, present only on rows where a share was measured.
        let mut heavy = outcome(Note::None);
        heavy.kernel_share = Some(0.0625);
        let entries = [
            ReportEntry {
                tags: &[],
                id: "setup/heavy",
                outcome: &heavy,
                comparison: None,
                throughput: None,
            },
            ReportEntry {
                tags: &[],
                id: "plain",
                outcome: &outcome(Note::None),
                comparison: None,
                throughput: None,
            },
        ];
        let info = RunInfo {
            session_start: None,
            session_end: None,
            fingerprint: None,
            harness_version: env!("CARGO_PKG_VERSION").to_owned(),
            toolchain: None,
            argv: vec!["tourbillon".to_owned()],
            bench_ids: vec!["bench".to_owned()],
            config_hash: "0123abcd".to_owned(),
            compare_baseline_label: None,
            removed: Vec::new(),
            share_threshold: 0.05,
            config: config(),
            compare_baseline: None,
            environment_warnings: Vec::new(),
            skipped: Vec::new(),
        };
        let doc = run_document(&info, &entries);
        let results = doc["results"].as_array().expect("results");
        assert_eq!(results[0]["kernel_share_pct"], 6.25);
        assert!(
            results[1].get("kernel_share_pct").is_none(),
            "rows without a measurement carry no share"
        );

        // A/B pair records carry the pair-level share the same way.
        let ab = AbOutcome {
            id: "pair".to_owned(),
            candidate: "pair/candidate".to_owned(),
            baseline: "pair/baseline".to_owned(),
            cand_iters: 8,
            base_iters: 8,
            cand_mean: 100.0,
            cand_ci: (90.0, 110.0),
            diff_mean: -50.0,
            pct: -50.0,
            ci: (-60.0, -40.0),
            confidence: 0.95,
            verdict: Verdict::Improved,
            inconclusive_reason: None,
            confirmation: None,
            layout_copies: None,
            copy_pcts: None,
            copy_pairs: None,
            pairs: 4,
            cand_samples: vec![800; 4],
            base_samples: vec![400; 4],
            kernel_share: Some(0.09),
        };
        let meta = BenchMeta {
            id: "pair".to_owned(),
            group: Vec::new(),
            tags: Vec::new(),
            index: 0,
            throughput: None,
        };
        let doc = run_document_with_ab(&info, &[], &[(meta, ab)]);
        assert_eq!(doc["ab"][0]["kernel_share_pct"], 9.0);
    }

    #[test]
    fn write_and_read_round_trip_via_temp_file() {
        let dir = std::env::temp_dir().join(format!("tourbillon-json-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("test precondition");
        let path = dir.join("doc.json");
        let entries = [ReportEntry {
            tags: &[],
            id: "bench",
            outcome: &outcome(Note::None),
            comparison: None,
            throughput: None,
        }];
        let info = RunInfo {
            session_start: None,
            session_end: None,
            fingerprint: None,
            harness_version: env!("CARGO_PKG_VERSION").to_owned(),
            toolchain: None,
            argv: vec!["tourbillon".to_owned()],
            bench_ids: vec!["bench".to_owned()],
            config_hash: "0123abcd".to_owned(),
            compare_baseline_label: None,
            removed: Vec::new(),
            share_threshold: 0.05,
            config: config(),
            compare_baseline: None,
            environment_warnings: Vec::new(),
            skipped: Vec::new(),
        };
        let doc = run_document(&info, &entries);
        write(&path, &doc).expect("test precondition");
        let read_back = read(&path).expect("document parses back");
        assert_eq!(read_back, doc);
        // A rewrite replaces the file atomically without leftover temps.
        write(&path, &doc).expect("test precondition");
        assert_eq!(
            std::fs::read_dir(&dir).expect("test precondition").count(),
            1
        );
        // A nested path creates its parent directories.
        let nested = dir.join("nested/deeper/doc.json");
        write(&nested, &doc).expect("parent directory created");
        assert_eq!(read(&nested).expect("document parses back"), doc);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_errors_name_the_offending_path() {
        // A parent path blocked by a file fails the create step, and the
        // error names the target path.
        let dir = std::env::temp_dir().join(format!("tourbillon-json-err-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("test precondition");
        std::fs::write(dir.join("blocker"), b"x").expect("test precondition");
        let path = dir.join("blocker/doc.json");
        let err = write(&path, &json!({})).expect_err("create cannot traverse a file");
        assert!(
            err.to_string().contains("doc.json"),
            "error must name the path: {err}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn throughput_is_optional_and_carries_unit_count_rate_and_ci() {
        let mut out = outcome(Note::None);
        out.estimate.mean = 1000.0; // 1 µs/iter
        let mut degenerate = outcome(Note::TooFast);
        degenerate.estimate.mean = 1000.0;
        let entries = [
            ReportEntry {
                tags: &[],
                id: "hash/bytes",
                outcome: &out,
                comparison: None,
                throughput: Some(Throughput::Bytes(4096)),
            },
            ReportEntry {
                tags: &[],
                id: "net/decimal",
                outcome: &out,
                comparison: None,
                throughput: Some(Throughput::BytesDecimal(1500)),
            },
            ReportEntry {
                tags: &[],
                id: "net/bits",
                outcome: &out,
                comparison: None,
                throughput: Some(Throughput::Bits(1500)),
            },
            ReportEntry {
                tags: &[],
                id: "hash/elems",
                outcome: &out,
                comparison: None,
                throughput: Some(Throughput::Elements(100)),
            },
            ReportEntry {
                tags: &[],
                id: "plain",
                outcome: &out,
                comparison: None,
                throughput: None,
            },
            ReportEntry {
                tags: &[],
                id: "degenerate",
                outcome: &degenerate,
                comparison: None,
                throughput: Some(Throughput::Bytes(4096)),
            },
        ];
        let info = RunInfo {
            session_start: None,
            session_end: None,
            fingerprint: None,
            harness_version: env!("CARGO_PKG_VERSION").to_owned(),
            toolchain: None,
            argv: vec!["tourbillon".to_owned()],
            bench_ids: vec!["bench".to_owned()],
            config_hash: "0123abcd".to_owned(),
            compare_baseline_label: None,
            removed: Vec::new(),
            share_threshold: 0.05,
            config: config(),
            compare_baseline: None,
            environment_warnings: Vec::new(),
            skipped: Vec::new(),
        };
        let doc = run_document(&info, &entries);
        let results = doc["results"].as_array().expect("results");
        // The rate CI maps monotonically from the time CI (885..896 ns):
        // bounds invert and order by magnitude.
        assert_eq!(results[0]["throughput"]["unit"], "bytes");
        assert_eq!(results[0]["throughput"]["count"], 4096);
        assert_eq!(results[0]["throughput"]["per_sec"], 4_096_000_000.0);
        assert_eq!(results[0]["throughput"]["per_sec_lo"], 4096e9 / 896.0);
        assert_eq!(results[0]["throughput"]["per_sec_hi"], 4096e9 / 885.0);
        assert_eq!(results[1]["throughput"]["unit"], "bytes_decimal");
        assert_eq!(results[2]["throughput"]["unit"], "bits");
        assert_eq!(results[3]["throughput"]["unit"], "elements");
        assert_eq!(results[3]["throughput"]["per_sec"], 100_000_000.0);
        assert!(results[4].get("throughput").is_none());
        // A degenerate estimate reports a null rate and no CI bounds.
        assert_eq!(results[5]["throughput"]["per_sec"], Value::Null);
        assert!(results[5]["throughput"].get("per_sec_lo").is_none());
        assert!(results[5]["throughput"].get("per_sec_hi").is_none());
    }

    #[test]
    fn environment_warnings_appear_only_when_found() {
        // The census field is additive: present with the run-start
        // warnings, absent on a quiet machine.
        let entries = [ReportEntry {
            tags: &[],
            id: "bench",
            outcome: &outcome(Note::None),
            comparison: None,
            throughput: None,
        }];
        let info = RunInfo {
            session_start: None,
            session_end: None,
            fingerprint: None,
            harness_version: env!("CARGO_PKG_VERSION").to_owned(),
            toolchain: None,
            argv: vec!["tourbillon".to_owned()],
            bench_ids: vec!["bench".to_owned()],
            config_hash: "0123abcd".to_owned(),
            compare_baseline_label: None,
            removed: Vec::new(),
            share_threshold: 0.05,
            config: config(),
            compare_baseline: None,
            environment_warnings: vec![
                "cpufreq governor `powersave` (not `performance`) on CPUs 0-31".to_owned(),
                "intel_pstate turbo enabled: CPU frequency will fluctuate".to_owned(),
            ],
            skipped: Vec::new(),
        };
        let doc = run_document(&info, &entries);
        assert_eq!(
            doc["environment_warnings"],
            json!([
                "cpufreq governor `powersave` (not `performance`) on CPUs 0-31",
                "intel_pstate turbo enabled: CPU frequency will fluctuate",
            ])
        );
        let quiet = RunInfo {
            environment_warnings: Vec::new(),
            skipped: Vec::new(),
            ..info
        };
        let doc = run_document(&quiet, &entries);
        assert!(doc.get("environment_warnings").is_none());
    }

    #[test]
    fn read_returns_none_on_corrupt_input() {
        let dir =
            std::env::temp_dir().join(format!("tourbillon-json-corrupt-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("test precondition");
        let path = dir.join("corrupt.json");
        std::fs::write(&path, b"{ not json").expect("test precondition");
        assert!(read(&path).is_none());
        assert!(read(&dir.join("absent.json")).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
