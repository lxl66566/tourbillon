//! serde_json `Value`-based writer and reader helpers (no derive).
//!
//! Run document field names are a contract (DESIGN section 7.2): renames
//! require a `schema_version` bump. Layout of the run document:
//!
//! - top level: `schema_version` (1), `session_start` (unix seconds, `null` when unknown),
//!   `fingerprint` (hex string or `null`), `compare_baseline` (label or `null`), `config`,
//!   `results`.
//! - `config`: `slice_ns`, `precision`, `confidence`, `max_time_ns`, `noise_threshold` (mirrors
//!   `MeasureConfig`).
//! - `results[i]`: `id`, `provenance` (`"measured"` | `"cached"`), `estimate` (`mean_ns`,
//!   `median_ns`, `mad_ns`, `ci` as `[lo, hi]`, `confidence`, `trimmed`), `samples` (`iters`,
//!   `count`), `note` (`"none"` | `"imprecise"` | `"too_fast"` | `"cached"`), and for compare runs
//!   `comparison`.
//! - `comparison`: `candidate`, `baseline`, `diff_mean_ns`, `pct`, `ci` as `[lo, hi]`,
//!   `confidence_level`, `verdict` (`"improved"` | `"regressed"` | `"unchanged"` |
//!   `"inconclusive"`), `mode` (`"replay_interleave"` | `"loaded_cross_session"`), `confidence`
//!   (`"high"` | `"low"`; low when loaded cross-session, DESIGN 6.6), `pairs`, `iters`.

use std::{
    io::{self, Write},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use serde_json::{Value, json};

use crate::types::{BenchOutcome, CompareMode, ComparisonOutcome, MeasureConfig, Note, Verdict};

/// Current run-document schema version.
pub const SCHEMA_VERSION: u64 = 1;

/// Run-level metadata for the run document. All fields are informational;
/// none participate in any key (DESIGN section 6.3).
pub struct RunInfo {
    /// Wall-clock time the run started.
    pub session_start: Option<SystemTime>,
    /// Fingerprint hex of the measured executable, when the caller has one.
    pub fingerprint: Option<String>,
    /// Measurement configuration summary.
    pub config: MeasureConfig,
    /// Baseline label for compare runs; `None` for solo runs.
    pub compare_baseline: Option<String>,
}

/// One result entry: a bench identity with its outcome and, for compare
/// runs, its comparison record.
pub struct ReportEntry<'a> {
    /// Canonical bench id.
    pub id: &'a str,
    pub outcome: &'a BenchOutcome,
    pub comparison: Option<&'a ComparisonOutcome>,
}

/// Build the run document (DESIGN section 7.2).
pub fn run_document(info: &RunInfo, entries: &[ReportEntry<'_>]) -> Value {
    let session_start = info.session_start.map(|t| {
        t.duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or_default()
    });
    json!({
        "schema_version": SCHEMA_VERSION,
        "session_start": session_start,
        "fingerprint": info.fingerprint,
        "compare_baseline": info.compare_baseline,
        "config": {
            "slice_ns": info.config.slice_ns,
            "precision": info.config.precision,
            "confidence": info.config.confidence,
            "max_time_ns": info.config.max_time_ns,
            "noise_threshold": info.config.noise_threshold,
        },
        "results": entries.iter().map(result_value).collect::<Vec<_>>(),
    })
}

/// One per-benchmark result object.
fn result_value(entry: &ReportEntry<'_>) -> Value {
    let outcome = entry.outcome;
    let estimate = &outcome.estimate;
    let mut value = json!({
        "id": entry.id,
        "provenance": provenance(outcome.note),
        "estimate": {
            "mean_ns": estimate.mean,
            "median_ns": estimate.median,
            "mad_ns": estimate.mad,
            "ci": [estimate.ci.0, estimate.ci.1],
            "confidence": estimate.confidence,
            "trimmed": estimate.trimmed,
        },
        "samples": {
            "iters": outcome.samples.iters,
            "count": outcome.samples.ns.len(),
        },
        "note": note_value(outcome.note),
    });
    if let Some(comparison) = entry.comparison {
        value["comparison"] = comparison_value(comparison);
    }
    value
}

/// Provenance label: cached results are reported without re-measurement.
fn provenance(note: Note) -> &'static str {
    match note {
        Note::Cached => "cached",
        _ => "measured",
    }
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

/// Comparison record in the run document. Raw per-side sample arrays are
/// omitted here: they persist per bench in the history results files, and
/// the run document stays a summary (DESIGN section 7.2).
fn comparison_value(comparison: &ComparisonOutcome) -> Value {
    let (mode, confidence) = match comparison.mode {
        CompareMode::ReplayInterleave => ("replay_interleave", "high"),
        CompareMode::LoadedCrossSession => ("loaded_cross_session", "low"),
    };
    json!({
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
    })
}

/// Write the run document to `path`: `"-"` writes compact JSON to stdout,
/// any other path writes pretty JSON atomically (temp file, then
/// remove-then-rename on Windows; DESIGN section 6.3).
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

/// Write a JSON document atomically: temp file in the target directory,
/// then rename (remove-then-rename on Windows; DESIGN section 6.3).
pub fn write(path: &Path, value: &Value) -> io::Result<()> {
    let text = serde_json::to_string_pretty(value)?;
    let tmp = sibling_temp(path);
    if let Err(err) = std::fs::write(&tmp, text.as_bytes()) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    // Windows rename cannot replace; remove first, rename second.
    if path.exists() {
        std::fs::remove_file(path)?;
    }
    match std::fs::rename(&tmp, path) {
        Ok(()) => Ok(()),
        Err(err) => {
            let _ = std::fs::remove_file(&tmp);
            Err(err)
        },
    }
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

/// Read a JSON document. Corrupt input yields `None` so callers can skip
/// it; a broken history never fails a run.
#[must_use]
pub fn read(path: &Path) -> Option<Value> {
    let bytes = std::fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{
        BenchOutcome, CompareMode, ComparisonOutcome, Estimate, MeasureConfig, Note, SampleSet,
        Verdict,
    };

    fn estimate() -> Estimate {
        Estimate {
            mean: 890.1,
            median: 890.0,
            mad: 1.2,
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
        }
    }

    fn comparison(mode: CompareMode) -> ComparisonOutcome {
        ComparisonOutcome {
            a: "cand".to_owned(),
            b: "base".to_owned(),
            diff_mean: 12.3,
            pct: 1.23,
            ci: (0.8, 1.6),
            confidence: 0.95,
            verdict: Verdict::Regressed,
            mode,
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
        }
    }

    #[test]
    fn run_document_round_trips_through_serde() {
        let comparison = comparison(CompareMode::LoadedCrossSession);
        let entries = [
            ReportEntry {
                id: "sort/quick",
                outcome: &outcome(Note::Imprecise),
                comparison: None,
            },
            ReportEntry {
                id: "sort/insertion",
                outcome: &outcome(Note::Cached),
                comparison: Some(&comparison),
            },
        ];
        let info = RunInfo {
            session_start: Some(UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000)),
            fingerprint: Some("deadbeef".to_owned()),
            config: config(),
            compare_baseline: Some("deadbe".to_owned()),
        };
        let text =
            serde_json::to_string(&run_document(&info, &entries)).expect("test precondition");
        let doc: Value = serde_json::from_str(&text).expect("test precondition");

        assert_eq!(doc["schema_version"], SCHEMA_VERSION);
        assert_eq!(doc["session_start"], 1_700_000_000);
        assert_eq!(doc["fingerprint"], "deadbeef");
        assert_eq!(doc["compare_baseline"], "deadbe");
        assert_eq!(doc["config"]["slice_ns"], 5_000_000);
        assert_eq!(doc["config"]["noise_threshold"], 0.01);

        let results = doc["results"].as_array().expect("test precondition");
        assert_eq!(results.len(), 2);
        assert_eq!(results[0]["id"], "sort/quick");
        assert_eq!(results[0]["provenance"], "measured");
        assert_eq!(results[0]["note"], "imprecise");
        assert_eq!(results[0]["samples"]["count"], 60);
        assert_eq!(results[0]["samples"]["iters"], 10);
        assert_eq!(results[0]["estimate"]["mean_ns"], 890.1);
        assert_eq!(results[0]["estimate"]["ci"][0], 885.0);
        assert_eq!(results[0]["estimate"]["trimmed"], 2);
        assert!(
            results[0].get("comparison").is_none(),
            "solo rows carry no comparison"
        );

        assert_eq!(results[1]["provenance"], "cached");
        assert_eq!(results[1]["note"], "cached");
        let cmp = &results[1]["comparison"];
        assert_eq!(cmp["verdict"], "regressed");
        assert_eq!(cmp["mode"], "loaded_cross_session");
        assert_eq!(cmp["confidence"], "low");
        assert_eq!(cmp["confidence_level"], 0.95);
        assert_eq!(cmp["pairs"], 40);
    }

    #[test]
    fn write_and_read_round_trip_via_temp_file() {
        let dir = std::env::temp_dir().join(format!("tourbillon-json-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("test precondition");
        let path = dir.join("doc.json");
        let entries = [ReportEntry {
            id: "bench",
            outcome: &outcome(Note::None),
            comparison: None,
        }];
        let info = RunInfo {
            session_start: None,
            fingerprint: None,
            config: config(),
            compare_baseline: None,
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
        let _ = std::fs::remove_dir_all(&dir);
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
