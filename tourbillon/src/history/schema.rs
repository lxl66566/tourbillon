//! Versioned JSON (de)serialization of runs and results, serde_json
//! `Value`-based, no derive.
//!
//! Field names are a machine-readability contract:
//! renames require a schema version bump. Reads tolerate unknown fields;
//! `schema_version != 1` and corrupt or missing fields are treated as
//! absent, so a broken history re-measures instead of failing the run.

use super::{ConfigHash, EnvHash, RunMeta, StoredComparison, StoredResult};
use crate::types::{
    BenchOutcome, CompareMode, ComparisonOutcome, Confirmation, Estimate, InconclusiveReason, Note,
    SampleSet, Timer, Verdict,
};

/// Persisted file version; readers reject anything else (safe direction:
/// an unreadable entry re-measures).
pub const SCHEMA_VERSION: u64 = 1;

/// Serialize a benchmark result into its persisted JSON form
/// (`schema_version: 1`).
///
/// Takes the full `StoredResult` rather than `(config_hash, outcome)`,
/// because the persisted file also carries the id, wall start, duration,
/// and the optional comparison record.
pub fn result_to_json(result: &StoredResult) -> serde_json::Value {
    let outcome = &result.outcome;
    let estimate = &outcome.estimate;
    let mut value = serde_json::json!({
        "schema_version": SCHEMA_VERSION,
        "id": &result.id,
        "config_hash": result.config_hash.to_hex(),
        "iters": outcome.samples.iters,
        "samples": &outcome.samples.ns,
        "estimate": {
            "mean": estimate.mean,
            "median": estimate.median,
            "mad": estimate.mad,
            "min": estimate.min,
            "max": estimate.max,
            "fenced_lo": estimate.fenced_lo,
            "fenced_hi": estimate.fenced_hi,
            "ci": [estimate.ci.0, estimate.ci.1],
            "confidence": estimate.confidence,
            "trimmed": estimate.trimmed,
        },
        "note": note_str(outcome.note),
        "started_at": result.started_at,
        "duration_ns": result.duration_ns,
    });
    // Additive: absent on records written before the resolution was
    // persisted; the estimate-field backfill reads it to reproduce the
    // fresh run's one-tick IQR floor.
    if let Some(resolution) = result.timer_resolution_ns {
        value["timer_resolution_ns"] = serde_json::json!(resolution);
    }
    // Additive: the tracked-environment identity of the measuring run;
    // records of untracked runs write nothing.
    if let Some(env_hash) = result.env_hash {
        value["env_hash"] = serde_json::json!(env_hash.to_hex());
    }
    // Additive: the clock the samples measure on; absent on records
    // written before the field existed reads as the wall clock.
    if result.timer != Timer::Wall {
        value["timer"] = serde_json::json!(result.timer.name());
    }
    // Additive: the in-run drift ratio; records written before the
    // field existed backfill it from the raw samples at read time.
    if let Some(ratio) = outcome.halves_ratio {
        value["halves_ratio"] = serde_json::json!(ratio);
    }
    if let Some(share) = outcome.clone_share {
        value["clone_share"] = serde_json::json!(share);
    }
    // Optional since schema version 1: absent when no kernel share was
    // measured (non-Unix platforms, degenerate sampling).
    if let Some(share) = outcome.kernel_share {
        value["kernel_share"] = serde_json::json!(share);
    }
    if let Some(comparison) = &result.comparison {
        value["comparison"] = comparison_to_json(comparison);
    }
    value
}

/// Parse a persisted result. Unknown schema versions or corrupt fields
/// yield `None` (treated as absent; the run re-measures).
pub fn result_from_json(value: &serde_json::Value) -> Option<StoredResult> {
    parse_result(value).ok()
}

/// Serialize run metadata (`meta.json`); informational only.
pub fn meta_to_json(meta: &RunMeta) -> serde_json::Value {
    let mut value = serde_json::json!({
        "schema_version": SCHEMA_VERSION,
        "fingerprint": meta.fingerprint.to_hex(),
        "harness_version": &meta.harness_version,
        // Best-effort annotation; null when the toolchain is not observable.
        "toolchain": &meta.toolchain,
        "argv": &meta.argv,
        "session_start": meta.session_start,
        "session_end": &meta.session_end,
        // Additive: nanosecond twins of the second-granularity fields,
        // the `latest` ordering keys; records written before them order
        // by the scaled seconds.
        "session_start_ns": meta.session_start_ns,
        "session_end_ns": &meta.session_end_ns,
        "host": {
            "os": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
            // Stable machine identity and (on Linux) the boot the run
            // measured in: informational host facts, never key inputs.
            "host_id": super::host_id(),
            "boot_id": super::boot_id(),
            "timer": meta.timer.name(),
            "timer_resolution_ns": meta.timer_resolution_ns,
            "effective_slice_ns": meta.effective_slice_ns,
        },
        "bench_ids": &meta.bench_ids,
    });
    // Additive since schema version 1: a quiet machine (and every
    // non-Linux platform) writes no census field, so the document shape
    // is unchanged when there is nothing to say.
    if !meta.environment_warnings.is_empty() {
        value["environment_warnings"] = serde_json::json!(&meta.environment_warnings);
    }
    // Additive: written at run end (`None` while the run is in
    // progress), so an interrupted run keeps its open-session shape.
    if let Some(cached) = meta.cached_rows {
        value["cached_rows"] = serde_json::json!(cached);
    }
    // Additive: the `--track-env` values the run measured under; a
    // non-tracking run writes nothing. Unset keys record null.
    if !meta.tracked_env.is_empty() {
        let tracked: serde_json::Map<String, _> = meta
            .tracked_env
            .iter()
            .map(|(key, value)| {
                (
                    key.clone(),
                    value
                        .clone()
                        .map_or(serde_json::Value::Null, serde_json::Value::String),
                )
            })
            .collect();
        value["tracked_env"] = serde_json::Value::Object(tracked);
    }
    // Additive: the workspace's git checkout at run time, when one was
    // observable and it was not part of any key.
    if let Some(git) = &meta.git {
        value["git"] = serde_json::json!({
            "branch": &git.branch,
            "commit": &git.commit,
        });
    }
    value
}

/// Ordering key for `--compare latest` resolution, nanoseconds: the
/// session end when recorded (the nanosecond twin first, the scaled
/// seconds for records written before it), the session start while a run
/// is still in progress. Unknown versions and unreadable fields yield
/// `None` (run skipped).
pub fn meta_latest_rank(value: &serde_json::Value) -> Option<u128> {
    if get_u64(value, "schema_version").ok()? != SCHEMA_VERSION {
        return None;
    }
    if let Ok(end_ns) = get_u64(value, "session_end_ns") {
        return Some(u128::from(end_ns));
    }
    if let Ok(end) = get_u64(value, "session_end") {
        return Some(u128::from(end) * 1_000_000_000);
    }
    if let Ok(start_ns) = get_u64(value, "session_start_ns") {
        return Some(u128::from(start_ns));
    }
    get_u64(value, "session_start")
        .ok()
        .map(|start| u128::from(start) * 1_000_000_000)
}

/// Typed extraction helpers; the `Err` strings name the offending field so
/// callers can warn precisely.
type FieldResult<T> = Result<T, String>;

fn get_u64(value: &serde_json::Value, key: &str) -> FieldResult<u64> {
    value
        .get(key)
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| format!("missing or non-integer field `{key}`"))
}

fn get_f64(value: &serde_json::Value, key: &str) -> FieldResult<f64> {
    value
        .get(key)
        .and_then(serde_json::Value::as_f64)
        .ok_or_else(|| format!("missing or non-number field `{key}`"))
}

fn get_str<'a>(value: &'a serde_json::Value, key: &str) -> FieldResult<&'a str> {
    value
        .get(key)
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| format!("missing or non-string field `{key}`"))
}

fn get_obj<'a>(value: &'a serde_json::Value, key: &str) -> FieldResult<&'a serde_json::Value> {
    value
        .get(key)
        .filter(|v| v.is_object())
        .ok_or_else(|| format!("missing or non-object field `{key}`"))
}

fn get_usize(value: &serde_json::Value, key: &str) -> FieldResult<usize> {
    get_u64(value, key)?
        .try_into()
        .map_err(|_| format!("field `{key}` out of range for usize"))
}

fn get_u64_vec(value: &serde_json::Value, key: &str) -> FieldResult<Vec<u64>> {
    let items = value
        .get(key)
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| format!("missing or non-array field `{key}`"))?;
    items
        .iter()
        .map(|item| {
            item.as_u64()
                .ok_or_else(|| format!("non-integer element in `{key}`"))
        })
        .collect()
}

fn get_ci(value: &serde_json::Value, key: &str) -> FieldResult<(f64, f64)> {
    let items = value
        .get(key)
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| format!("missing or non-array field `{key}`"))?;
    if items.len() != 2 {
        return Err(format!("field `{key}` must hold exactly [lo, hi]"));
    }
    let lo = items[0]
        .as_f64()
        .ok_or_else(|| format!("non-number `{key}[0]`"))?;
    let hi = items[1]
        .as_f64()
        .ok_or_else(|| format!("non-number `{key}[1]`"))?;
    Ok((lo, hi))
}

fn parse_hex128(s: &str) -> FieldResult<u128> {
    u128::from_str_radix(s, 16).map_err(|_| format!("invalid 128-bit hex value `{s}`"))
}

fn parse_result(value: &serde_json::Value) -> FieldResult<StoredResult> {
    let version = get_u64(value, "schema_version")?;
    if version != SCHEMA_VERSION {
        return Err(format!("unsupported schema_version {version}"));
    }
    let id = get_str(value, "id")?.to_string();
    let config_hash = ConfigHash(parse_hex128(get_str(value, "config_hash")?)?);
    let iters = get_u64(value, "iters")?;
    let ns = get_u64_vec(value, "samples")?;
    // A real measurement always probes at least one iteration and lands
    // at least one sample batch; anything else is corruption, and reading
    // it would divide by zero into NaN estimates.
    if iters == 0 {
        return Err("field `iters` must be positive".to_owned());
    }
    if ns.is_empty() {
        return Err("field `samples` must hold at least one sample".to_owned());
    }
    let samples = SampleSet { iters, ns };
    // Additive: absent on records written before the resolution was
    // persisted; the estimate-field backfill reads it below.
    let timer_resolution_ns = value
        .get("timer_resolution_ns")
        .and_then(serde_json::Value::as_u64);
    // Additive: the tracked-environment identity; records of untracked
    // runs and records written before the field carry none. A malformed
    // value reads as absent, matching the untracked case.
    let env_hash = value
        .get("env_hash")
        .and_then(serde_json::Value::as_str)
        .and_then(|hex| parse_hex128(hex).ok())
        .map(EnvHash);
    // Additive: records written before the timer field exist measure
    // wall time; an unreadable value reads the same way instead of
    // failing the record.
    let timer = value
        .get("timer")
        .and_then(serde_json::Value::as_str)
        .and_then(Timer::from_name)
        .unwrap_or(Timer::Wall);
    let estimate = parse_estimate(get_obj(value, "estimate")?, &samples, timer_resolution_ns)?;
    let note = parse_note(get_str(value, "note")?)?;
    // Optional since schema version 1: absent on entries that clone
    // nothing (by-ref shared input included); a non-number value reads
    // as absent.
    let clone_share = value.get("clone_share").and_then(serde_json::Value::as_f64);
    let kernel_share = value
        .get("kernel_share")
        .and_then(serde_json::Value::as_f64);
    // Additive: records written before the field backfill it from the
    // raw samples; an unreadable value reads the same way as an absent
    // one.
    let halves_ratio = value
        .get("halves_ratio")
        .and_then(serde_json::Value::as_f64)
        .or_else(|| crate::engine::halves_ratio(&samples.ns));
    let started_at = get_u64(value, "started_at")?;
    let duration_ns = get_u64(value, "duration_ns")?;
    let comparison = match value.get("comparison") {
        Some(v) => Some(parse_comparison(v)?),
        None => None,
    };
    Ok(StoredResult {
        outcome: BenchOutcome {
            estimate,
            samples,
            note,
            halves_ratio,
            clone_share,
            kernel_share,
            // Provenance is a per-run fact; every stored record was
            // measured once.
            cached: false,
        },
        id,
        config_hash,
        env_hash,
        started_at,
        duration_ns,
        timer_resolution_ns,
        timer,
        comparison,
    })
}

fn parse_estimate(
    value: &serde_json::Value,
    samples: &SampleSet,
    timer_resolution_ns: Option<u64>,
) -> FieldResult<Estimate> {
    let mut estimate = Estimate {
        mean: get_f64(value, "mean")?,
        median: get_f64(value, "median")?,
        mad: get_f64(value, "mad")?,
        min: 0.0,
        max: 0.0,
        fenced_lo: 0.0,
        fenced_hi: 0.0,
        ci: get_ci(value, "ci")?,
        confidence: get_f64(value, "confidence")?,
        trimmed: get_usize(value, "trimmed")?,
    };
    // The extreme fields (raw min/max, Tukey-fenced ld15iqr/hd15iqr) are
    // additive: records written before they existed carry none of the
    // four, and the persisted raw samples reproduce them — samples are
    // untrimmed, so the raw extremes are exact and the fenced ones
    // recompute with the fresh run's one-tick IQR floor
    // (`resolution / iters`, read from the record's persisted
    // `timer_resolution_ns`). Records written before the resolution was
    // persisted keep the zero floor: the tick is unrecoverable there.
    #[allow(clippy::cast_precision_loss)]
    let iqr_floor_ns = match (timer_resolution_ns, samples.iters) {
        (Some(resolution), iters) if iters > 0 => resolution as f64 / iters as f64,
        _ => 0.0,
    };
    let extremes = [
        get_f64(value, "min").ok(),
        get_f64(value, "max").ok(),
        get_f64(value, "fenced_lo").ok(),
        get_f64(value, "fenced_hi").ok(),
    ];
    match extremes {
        [Some(min), Some(max), Some(fenced_lo), Some(fenced_hi)] => {
            estimate.min = min;
            estimate.max = max;
            estimate.fenced_lo = fenced_lo;
            estimate.fenced_hi = fenced_hi;
        },
        _ => {
            (
                estimate.min,
                estimate.max,
                estimate.fenced_lo,
                estimate.fenced_hi,
            ) = crate::engine::sample_extremes(samples, iqr_floor_ns);
        },
    }
    Ok(estimate)
}

fn parse_comparison(value: &serde_json::Value) -> FieldResult<StoredComparison> {
    let a_samples = parse_sample_set(get_obj(value, "a_samples")?)?;
    let b_samples = parse_sample_set(get_obj(value, "b_samples")?)?;
    let outcome = ComparisonOutcome {
        a: get_str(value, "a")?.to_string(),
        b: get_str(value, "b")?.to_string(),
        // Additive: records written before the baseline annotation
        // carry neither field; unreadable values read as absent.
        baseline_note: value
            .get("baseline_note")
            .and_then(serde_json::Value::as_str)
            .and_then(|s| parse_note(s).ok()),
        baseline_config_hash: value
            .get("baseline_config_hash")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned),
        diff_mean: get_f64(value, "diff_mean")?,
        pct: get_f64(value, "pct")?,
        ci: get_ci(value, "ci")?,
        confidence: get_f64(value, "confidence")?,
        verdict: parse_verdict(get_str(value, "verdict")?)?,
        mode: parse_mode(get_str(value, "mode")?)?,
        // Optional since schema version 1: records written before the
        // layout confirmation carry neither field; corrupt values read
        // as absent.
        inconclusive_reason: value
            .get("inconclusive_reason")
            .and_then(parse_inconclusive_reason),
        confirmation: value.get("confirmation").and_then(parse_confirmation),
        // Optional since schema version 1: records written before the
        // config-mismatch annotation carry no marker and read as
        // matching; a non-boolean value reads the same way.
        baseline_config_differs: value
            .get("baseline_config_differs")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false),
        pairs: get_usize(value, "pairs")?,
        iters: get_u64(value, "iters")?,
        // The raw per-side arrays persist through the sample sets; parse
        // fills the outcome from them so the two never diverge.
        a_samples: a_samples.ns.clone(),
        b_samples: b_samples.ns.clone(),
    };
    Ok(StoredComparison {
        outcome,
        a_samples,
        b_samples,
    })
}

fn parse_sample_set(value: &serde_json::Value) -> FieldResult<SampleSet> {
    Ok(SampleSet {
        iters: get_u64(value, "iters")?,
        ns: get_u64_vec(value, "samples")?,
    })
}

fn comparison_to_json(stored: &StoredComparison) -> serde_json::Value {
    let outcome = &stored.outcome;
    let mut value = serde_json::json!({
        "a": &outcome.a,
        "b": &outcome.b,
        "diff_mean": outcome.diff_mean,
        "pct": outcome.pct,
        "ci": [outcome.ci.0, outcome.ci.1],
        "confidence": outcome.confidence,
        "verdict": verdict_str(outcome.verdict),
        "mode": mode_str(outcome.mode),
        "pairs": outcome.pairs,
        "iters": outcome.iters,
        "a_samples": sample_set_to_json(&stored.a_samples),
        "b_samples": sample_set_to_json(&stored.b_samples),
    });
    // Additive: the baseline's own quality note and config hash, so an
    // archived record shows what was compared against without the
    // baseline's results file.
    if let Some(note) = outcome.baseline_note {
        value["baseline_note"] = serde_json::json!(note_str(note));
    }
    if let Some(hash) = &outcome.baseline_config_hash {
        value["baseline_config_hash"] = serde_json::json!(hash);
    }
    if let Some(reason) = outcome.inconclusive_reason {
        value["inconclusive_reason"] = serde_json::json!(inconclusive_reason_str(reason));
    }
    if let Some(confirmation) = &outcome.confirmation {
        value["confirmation"] = confirmation_to_json(confirmation);
    }
    // Optional since schema version 1: written only when the baseline
    // run's config differed, so matching records keep their old shape.
    if outcome.baseline_config_differs {
        value["baseline_config_differs"] = serde_json::json!(true);
    }
    value
}

fn sample_set_to_json(samples: &SampleSet) -> serde_json::Value {
    serde_json::json!({
        "iters": samples.iters,
        "samples": &samples.ns,
    })
}

fn note_str(note: Note) -> &'static str {
    match note {
        Note::None => "none",
        Note::Imprecise => "imprecise",
        Note::TooFast => "too_fast",
        Note::Cached => "cached",
    }
}

fn parse_note(s: &str) -> FieldResult<Note> {
    match s {
        "none" => Ok(Note::None),
        "imprecise" => Ok(Note::Imprecise),
        "too_fast" => Ok(Note::TooFast),
        "cached" => Ok(Note::Cached),
        other => Err(format!("unknown note `{other}`")),
    }
}

fn verdict_str(verdict: Verdict) -> &'static str {
    match verdict {
        Verdict::Improved => "improved",
        Verdict::Regressed => "regressed",
        Verdict::Unchanged => "unchanged",
        Verdict::Inconclusive => "inconclusive",
    }
}

fn parse_verdict(s: &str) -> FieldResult<Verdict> {
    match s {
        "improved" => Ok(Verdict::Improved),
        "regressed" => Ok(Verdict::Regressed),
        "unchanged" => Ok(Verdict::Unchanged),
        "inconclusive" => Ok(Verdict::Inconclusive),
        other => Err(format!("unknown verdict `{other}`")),
    }
}

fn mode_str(mode: CompareMode) -> &'static str {
    match mode {
        CompareMode::ReplayInterleave => "replay_interleave",
        CompareMode::LoadedCrossSession => "loaded_cross_session",
    }
}

fn inconclusive_reason_str(reason: InconclusiveReason) -> &'static str {
    match reason {
        InconclusiveReason::Cap => "cap",
        InconclusiveReason::Unconfirmed => "unconfirmed",
        // Pair-only reason; pair outcomes never persist, so
        // it only serializes defensively on comparison records.
        InconclusiveReason::Placement => "placement",
    }
}

fn parse_inconclusive_reason(value: &serde_json::Value) -> Option<InconclusiveReason> {
    match value.as_str()? {
        "cap" => Some(InconclusiveReason::Cap),
        "unconfirmed" => Some(InconclusiveReason::Unconfirmed),
        "placement" => Some(InconclusiveReason::Placement),
        _ => None,
    }
}

fn confirmation_to_json(confirmation: &Confirmation) -> serde_json::Value {
    let draws_json = |draws: &[crate::types::ConfirmDraw]| {
        if draws.is_empty() {
            serde_json::Value::Null
        } else {
            serde_json::Value::Array(
                draws
                    .iter()
                    .map(|d| {
                        serde_json::json!({
                            "verdict": verdict_str(d.verdict),
                            "pct": d.pct,
                            "ci": [d.ci.0, d.ci.1],
                        })
                    })
                    .collect(),
            )
        }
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
            serde_json::json!({
                "status": status,
                "second_pct": second_pct,
                "second_ci": [second_ci.0, second_ci.1],
                "draws": draws_json(draws),
            })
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
            serde_json::json!({
                "status": status,
                "second_verdict": verdict_str(*second_verdict),
                "second_pct": second_pct,
                "second_ci": [second_ci.0, second_ci.1],
                "draws": draws_json(draws),
            })
        },
        Confirmation::Failed { reason, draws } => serde_json::json!({
            "status": "failed",
            "reason": reason,
            "draws": draws_json(draws),
        }),
        Confirmation::Skipped => serde_json::json!({ "status": "skipped" }),
        Confirmation::SkippedForCost => serde_json::json!({ "status": "skipped-for-cost" }),
    }
}

fn parse_confirmation(value: &serde_json::Value) -> Option<Confirmation> {
    let status = value.get("status")?.as_str()?;
    let second = |value: &serde_json::Value| {
        Some((
            get_f64(value, "second_pct").ok()?,
            get_ci(value, "second_ci").ok()?,
        ))
    };
    // Absent on records persisted before multi-draw confirmations; a
    // null `draws` serializes an empty list the same way.
    let draws: Vec<crate::types::ConfirmDraw> = value
        .get("draws")
        .and_then(|d| d.as_array())
        .map(|list| {
            list.iter()
                .filter_map(|d| {
                    Some(crate::types::ConfirmDraw {
                        verdict: parse_verdict(get_str(d, "verdict").ok()?).ok()?,
                        pct: get_f64(d, "pct").ok()?,
                        ci: get_ci(d, "ci").ok()?,
                    })
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    match status {
        "confirmed" => {
            let (second_pct, second_ci) = second(value)?;
            Some(Confirmation::Confirmed {
                second_pct,
                second_ci,
                draws,
            })
        },
        "confirmed-in-process" => {
            let (second_pct, second_ci) = second(value)?;
            Some(Confirmation::ConfirmedInProcess {
                second_pct,
                second_ci,
                draws,
            })
        },
        "unconfirmed" => {
            let (second_pct, second_ci) = second(value)?;
            Some(Confirmation::Unconfirmed {
                second_verdict: parse_verdict(get_str(value, "second_verdict").ok()?).ok()?,
                second_pct,
                second_ci,
                draws,
            })
        },
        "unconfirmed-in-process" => {
            let (second_pct, second_ci) = second(value)?;
            Some(Confirmation::UnconfirmedInProcess {
                second_verdict: parse_verdict(get_str(value, "second_verdict").ok()?).ok()?,
                second_pct,
                second_ci,
                draws,
            })
        },
        "failed" => Some(Confirmation::Failed {
            reason: get_str(value, "reason").ok()?.to_owned(),
            draws,
        }),
        "skipped" => Some(Confirmation::Skipped),
        "skipped-for-cost" => Some(Confirmation::SkippedForCost),
        _ => None,
    }
}

fn parse_mode(s: &str) -> FieldResult<CompareMode> {
    match s {
        "replay_interleave" => Ok(CompareMode::ReplayInterleave),
        "loaded_cross_session" => Ok(CompareMode::LoadedCrossSession),
        other => Err(format!("unknown compare mode `{other}`")),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{super::Fingerprint, *};

    fn fixture_result(with_comparison: bool) -> StoredResult {
        let mut base = StoredResult::new(
            "sort/quick/n=1000",
            ConfigHash(0x0123),
            BenchOutcome {
                estimate: Estimate {
                    mean: 12.5,
                    median: 12.4,
                    mad: 0.3,
                    min: 12.125,
                    max: 12.875,
                    fenced_lo: 12.125,
                    fenced_hi: 12.875,
                    ci: (12.1, 12.9),
                    confidence: 0.95,
                    trimmed: 3,
                },
                samples: SampleSet {
                    iters: 8,
                    ns: vec![100, 101, 99, 102, 98, 100, 103, 97],
                },
                note: Note::Imprecise,
                // The ratio its own samples produce: the reader
                // backfills the field from the raw samples, so a
                // write-then-load cycle must round trip it.
                halves_ratio: crate::engine::halves_ratio(&[100, 101, 99, 102, 98, 100, 103, 97]),
                clone_share: None,
                kernel_share: None,
                cached: false,
            },
            1_700_000_000,
            5_000_000,
            Some(25),
            Timer::Wall,
        );
        if with_comparison {
            base.comparison = Some(StoredComparison {
                outcome: ComparisonOutcome {
                    a: "candidate".into(),
                    b: "baseline".into(),
                    baseline_note: None,
                    baseline_config_hash: None,
                    diff_mean: -0.5,
                    pct: -4.0,
                    ci: (-0.9, -0.1),
                    confidence: 0.95,
                    verdict: Verdict::Improved,
                    mode: CompareMode::ReplayInterleave,
                    inconclusive_reason: None,
                    confirmation: None,
                    baseline_config_differs: false,
                    pairs: 30,
                    iters: 8,
                    a_samples: vec![100, 101],
                    b_samples: vec![110, 111],
                },
                a_samples: SampleSet {
                    iters: 8,
                    ns: vec![100, 101],
                },
                b_samples: SampleSet {
                    iters: 8,
                    ns: vec![110, 111],
                },
            });
            base
        } else {
            base
        }
    }

    #[test]
    fn extreme_fields_round_trip_and_backfill_from_raw_samples() {
        let stored = fixture_result(false);
        let value = result_to_json(&stored);
        assert_eq!(value["estimate"]["min"], 12.125);
        assert_eq!(value["estimate"]["max"], 12.875);
        assert_eq!(value["estimate"]["fenced_lo"], 12.125);
        assert_eq!(value["estimate"]["fenced_hi"], 12.875);
        assert_eq!(result_from_json(&value).expect("parse"), stored);

        // A record written before the extreme fields existed loads without
        // breaking: the raw samples backfill the extremes. The sample set
        // is the fixture's — per-iteration 12.125..12.875 ns, no outliers,
        // so the fences span everything and fenced equals raw.
        let mut value = result_to_json(&stored);
        value["estimate"]
            .as_object_mut()
            .expect("object")
            .retain(|key, _| !matches!(key.as_str(), "min" | "max" | "fenced_lo" | "fenced_hi"));
        let parsed = result_from_json(&value).expect("parse");
        let estimate = &parsed.outcome.estimate;
        assert_eq!(estimate.min, 12.125);
        assert_eq!(estimate.max, 12.875);
        assert_eq!(estimate.fenced_lo, 12.125);
        assert_eq!(estimate.fenced_hi, 12.875);

        // A record with an outlier: the backfilled raw extremes keep it,
        // the fenced ones (ld15iqr/hd15iqr) stay on the inlier ends.
        let mut outlier = fixture_result(false);
        outlier.outcome.samples.ns = vec![100, 101, 99, 102, 98, 100, 103, 400];
        let mut value = result_to_json(&outlier);
        value["estimate"]
            .as_object_mut()
            .expect("object")
            .retain(|key, _| !matches!(key.as_str(), "min" | "max" | "fenced_lo" | "fenced_hi"));
        let estimate = &result_from_json(&value).expect("parse").outcome.estimate;
        assert_eq!(estimate.min, 12.25);
        assert_eq!(estimate.max, 50.0);
        assert_eq!(estimate.fenced_lo, 12.25);
        assert_eq!(estimate.fenced_hi, 12.875);
    }

    #[test]
    fn backfill_reproduces_the_fresh_runs_one_tick_iqr_floor() {
        // A constant sample with one sub-tick noise sample: the zero
        // floor collapses the fences onto the constant and trims the
        // noise sample away, the fresh run's one-tick floor keeps it.
        // The record's persisted `timer_resolution_ns` reproduces the
        // fresh floor (`resolution / iters`); records written before
        // the field keep the zero floor.
        let mut legacy = fixture_result(false);
        legacy.outcome.samples = SampleSet {
            iters: 1,
            ns: vec![5, 5, 5, 5, 6],
        };
        legacy.timer_resolution_ns = Some(1);
        let mut value = result_to_json(&legacy);
        value["estimate"]
            .as_object_mut()
            .expect("object")
            .retain(|key, _| !matches!(key.as_str(), "min" | "max" | "fenced_lo" | "fenced_hi"));
        let estimate = &result_from_json(&value).expect("parse").outcome.estimate;
        assert_eq!(estimate.max, 6.0);
        assert_eq!(
            estimate.fenced_hi, 6.0,
            "the one-tick floor keeps the noise sample"
        );

        value
            .as_object_mut()
            .expect("object")
            .remove("timer_resolution_ns");
        let estimate = &result_from_json(&value).expect("parse").outcome.estimate;
        assert_eq!(
            estimate.max, 6.0,
            "raw extremes always keep the noise sample"
        );
        assert_eq!(estimate.fenced_hi, 5.0, "the legacy zero floor trims it");
    }

    #[test]
    fn float_fields_round_trip_bit_exactly() {
        // serde_json's default float parser is correctly rounded only up
        // to an ULP for some values; the `float_roundtrip` feature pins the
        // history reader to exact bits, so a persisted share or estimate
        // survives a write-then-load cycle unchanged. The dyadic values
        // of the other fixtures would pass without the feature.
        let mut stored = fixture_result(false);
        stored.outcome.clone_share = Some(0.998_866_637_236_851_9);
        stored.outcome.kernel_share = Some(0.033_333_333_333_333_33);
        stored.outcome.estimate.mean = 12.345_678_901_234_567;
        stored.outcome.estimate.ci = (12.045_678_901_234_5, 12.645_678_901_234_5);
        let parsed = result_from_json(&result_to_json(&stored)).expect("parse");
        assert_eq!(parsed, stored);
        assert_eq!(
            parsed.outcome.clone_share.map(f64::to_bits),
            stored.outcome.clone_share.map(f64::to_bits)
        );
        assert_eq!(
            parsed.outcome.estimate.mean.to_bits(),
            stored.outcome.estimate.mean.to_bits()
        );
    }

    #[test]
    fn result_round_trip() {
        for with_comparison in [false, true] {
            let stored = fixture_result(with_comparison);
            let value = result_to_json(&stored);
            for key in [
                "schema_version",
                "id",
                "config_hash",
                "iters",
                "samples",
                "estimate",
                "note",
                "started_at",
                "duration_ns",
            ] {
                assert!(value.get(key).is_some(), "missing `{key}`");
            }
            assert_eq!(result_from_json(&value).expect("parse"), stored);
        }
    }

    #[test]
    fn clone_share_round_trips_and_stays_optional() {
        let mut stored = fixture_result(false);
        stored.outcome.clone_share = Some(0.624);
        let value = result_to_json(&stored);
        assert_eq!(value["clone_share"], 0.624);
        assert_eq!(result_from_json(&value).expect("parse"), stored);
        // An absent field reads back as `None`; a non-number value is
        // tolerated the same way.
        let mut value = result_to_json(&stored);
        value.as_object_mut().expect("object").remove("clone_share");
        assert_eq!(
            result_from_json(&value).expect("parse").outcome.clone_share,
            None
        );
        let mut value = result_to_json(&stored);
        value["clone_share"] = json!("garbage");
        assert_eq!(
            result_from_json(&value).expect("parse").outcome.clone_share,
            None
        );
    }

    #[test]
    fn kernel_share_round_trips_and_stays_optional() {
        // Same persistence discipline as the clone share: exact fraction
        // persisted, absent reads back as `None` (records written before
        // the field, non-Unix platforms), garbage tolerated.
        let mut stored = fixture_result(false);
        stored.outcome.kernel_share = Some(0.0624);
        let value = result_to_json(&stored);
        assert_eq!(value["kernel_share"], 0.0624);
        assert_eq!(result_from_json(&value).expect("parse"), stored);
        let mut value = result_to_json(&stored);
        value
            .as_object_mut()
            .expect("object")
            .remove("kernel_share");
        assert_eq!(
            result_from_json(&value)
                .expect("parse")
                .outcome
                .kernel_share,
            None
        );
        let mut value = result_to_json(&stored);
        value["kernel_share"] = json!("garbage");
        assert_eq!(
            result_from_json(&value)
                .expect("parse")
                .outcome
                .kernel_share,
            None
        );
    }

    #[test]
    fn confirmation_and_reason_round_trip_and_stay_optional() {
        let mut stored = fixture_result(true);
        let comparison = stored
            .comparison
            .as_mut()
            .expect("fixture carries a comparison");
        comparison.outcome.verdict = Verdict::Inconclusive;
        comparison.outcome.inconclusive_reason = Some(InconclusiveReason::Unconfirmed);
        comparison.outcome.confirmation = Some(Confirmation::Unconfirmed {
            second_verdict: Verdict::Unchanged,
            second_pct: 0.2,
            second_ci: (0.1, 0.3),
            draws: vec![crate::types::ConfirmDraw {
                verdict: Verdict::Unchanged,
                pct: 0.2,
                ci: (0.1, 0.3),
            }],
        });
        let value = result_to_json(&stored);
        assert_eq!(
            value["comparison"]["inconclusive_reason"],
            json!("unconfirmed")
        );
        assert_eq!(
            value["comparison"]["confirmation"]["status"],
            json!("unconfirmed")
        );
        assert_eq!(result_from_json(&value).expect("parse"), stored);

        // Records written before the confirmation carry neither field;
        // a corrupt value reads as absent.
        let mut value = result_to_json(&stored);
        value["comparison"]
            .as_object_mut()
            .expect("object")
            .remove("confirmation");
        value["comparison"]
            .as_object_mut()
            .expect("object")
            .remove("inconclusive_reason");
        let parsed = result_from_json(&value).expect("parse");
        let outcome = &parsed.comparison.expect("comparison").outcome;
        assert_eq!(outcome.confirmation, None);
        assert_eq!(outcome.inconclusive_reason, None);
        let mut value = result_to_json(&stored);
        value["comparison"]["confirmation"] = json!("garbage");
        let parsed = result_from_json(&value).expect("parse");
        assert_eq!(
            parsed.comparison.expect("comparison").outcome.confirmation,
            None
        );

        // The failed and skipped variants round trip with their payloads.
        let mut stored = fixture_result(true);
        let outcome = &mut stored.comparison.as_mut().expect("comparison").outcome;
        outcome.inconclusive_reason = None;
        outcome.confirmation = Some(Confirmation::Failed {
            reason: "spawn failed".to_owned(),
            draws: Vec::new(),
        });
        let value = result_to_json(&stored);
        assert_eq!(
            value["comparison"]["confirmation"]["reason"],
            json!("spawn failed")
        );
        assert_eq!(result_from_json(&value).expect("parse"), stored);
        let outcome = &mut stored.comparison.as_mut().expect("comparison").outcome;
        outcome.confirmation = Some(Confirmation::Confirmed {
            second_pct: 1.5,
            second_ci: (1.4, 1.6),
            draws: Vec::new(),
        });
        let value = result_to_json(&stored);
        assert_eq!(
            value["comparison"]["confirmation"]["status"],
            json!("confirmed")
        );
        assert_eq!(result_from_json(&value).expect("parse"), stored);
        let outcome = &mut stored.comparison.as_mut().expect("comparison").outcome;
        outcome.confirmation = Some(Confirmation::Skipped);
        let value = result_to_json(&stored);
        assert_eq!(
            value["comparison"]["confirmation"],
            json!({"status": "skipped"})
        );
        assert_eq!(result_from_json(&value).expect("parse"), stored);

        // The in-process grades round trip under their own statuses;
        // the statuses are additive values of the same `status` field,
        // so the schema version stays 1 and an older reader treats an
        // unknown status as absent.
        let outcome = &mut stored.comparison.as_mut().expect("comparison").outcome;
        outcome.confirmation = Some(Confirmation::ConfirmedInProcess {
            second_pct: 1.5,
            second_ci: (1.4, 1.6),
            draws: Vec::new(),
        });
        let value = result_to_json(&stored);
        assert_eq!(
            value["comparison"]["confirmation"]["status"],
            json!("confirmed-in-process")
        );
        assert_eq!(result_from_json(&value).expect("parse"), stored);
        let outcome = &mut stored.comparison.as_mut().expect("comparison").outcome;
        outcome.confirmation = Some(Confirmation::UnconfirmedInProcess {
            second_verdict: Verdict::Unchanged,
            second_pct: 0.2,
            second_ci: (0.1, 0.3),
            draws: Vec::new(),
        });
        let value = result_to_json(&stored);
        assert_eq!(
            value["comparison"]["confirmation"]["status"],
            json!("unconfirmed-in-process")
        );
        assert_eq!(result_from_json(&value).expect("parse"), stored);
    }

    #[test]
    fn baseline_annotation_round_trips_and_stays_optional() {
        // The comparison record persists the baseline's quality note
        // and config hash additively; records written before the fields
        // and unreadable values read back as absent.
        let mut stored = fixture_result(true);
        let comparison = stored
            .comparison
            .as_mut()
            .expect("fixture carries a comparison");
        comparison.outcome.baseline_note = Some(Note::Imprecise);
        comparison.outcome.baseline_config_hash = Some("0123abcd".to_owned());
        let value = result_to_json(&stored);
        assert_eq!(value["comparison"]["baseline_note"], json!("imprecise"));
        assert_eq!(
            value["comparison"]["baseline_config_hash"],
            json!("0123abcd")
        );
        assert_eq!(result_from_json(&value).expect("parse"), stored);

        let mut value = result_to_json(&stored);
        value["comparison"]
            .as_object_mut()
            .expect("object")
            .remove("baseline_note");
        value["comparison"]
            .as_object_mut()
            .expect("object")
            .remove("baseline_config_hash");
        let outcome = &result_from_json(&value)
            .expect("parse")
            .comparison
            .expect("comparison")
            .outcome;
        assert_eq!(outcome.baseline_note, None);
        assert_eq!(outcome.baseline_config_hash, None);
        let mut value = result_to_json(&stored);
        value["comparison"]["baseline_note"] = json!("mystery");
        value["comparison"]["baseline_config_hash"] = json!(42);
        let outcome = &result_from_json(&value)
            .expect("parse")
            .comparison
            .expect("comparison")
            .outcome;
        assert_eq!(outcome.baseline_note, None);
        assert_eq!(outcome.baseline_config_hash, None);
    }

    #[test]
    fn halves_ratio_round_trips_and_backfills_from_raw_samples() {
        // The drift ratio persists exactly; a record written before the
        // field existed backfills it from the raw samples, and an
        // unreadable value reads the same way as an absent one.
        let mut stored = fixture_result(false);
        stored.outcome.halves_ratio = Some(0.998_866_637_236_851_9);
        let value = result_to_json(&stored);
        assert_eq!(value["halves_ratio"], 0.998_866_637_236_851_9);
        assert_eq!(result_from_json(&value).expect("parse"), stored);

        let mut value = result_to_json(&stored);
        value
            .as_object_mut()
            .expect("object")
            .remove("halves_ratio");
        let parsed = result_from_json(&value).expect("parse");
        // Fixture samples: [100, 101, 99, 102, 98, 100, 103, 97], halves
        // [100, 101, 99, 102] vs [98, 100, 103, 97] -> 99.5 / 100.5.
        let backfilled = 99.5 / 100.5;
        assert_eq!(parsed.outcome.halves_ratio, Some(backfilled));
        assert_eq!(
            parsed.outcome.halves_ratio.map(f64::to_bits),
            crate::engine::halves_ratio(&stored.outcome.samples.ns).map(f64::to_bits)
        );

        let mut value = result_to_json(&stored);
        value["halves_ratio"] = json!("garbage");
        assert_eq!(
            result_from_json(&value)
                .expect("parse")
                .outcome
                .halves_ratio,
            Some(backfilled)
        );
    }

    #[test]
    fn baseline_config_differs_round_trips_and_stays_optional() {
        // The marker persists only on mismatched comparisons; absent or
        // non-boolean values read as a matching baseline.
        let mut stored = fixture_result(true);
        stored
            .comparison
            .as_mut()
            .expect("comparison")
            .outcome
            .baseline_config_differs = true;
        let value = result_to_json(&stored);
        assert_eq!(value["comparison"]["baseline_config_differs"], true);
        assert_eq!(result_from_json(&value).expect("parse"), stored);
        let mut value = result_to_json(&stored);
        value["comparison"]
            .as_object_mut()
            .expect("object")
            .remove("baseline_config_differs");
        let parsed = result_from_json(&value).expect("parse");
        assert!(
            !parsed
                .comparison
                .expect("comparison")
                .outcome
                .baseline_config_differs
        );
        let mut value = result_to_json(&stored);
        value["comparison"]["baseline_config_differs"] = json!("garbage");
        let parsed = result_from_json(&value).expect("parse");
        assert!(
            !parsed
                .comparison
                .expect("comparison")
                .outcome
                .baseline_config_differs
        );
        // A matching pair writes no marker at all.
        let clean = fixture_result(true);
        assert!(
            result_to_json(&clean)["comparison"]
                .get("baseline_config_differs")
                .is_none()
        );
    }

    #[test]
    fn env_hash_round_trips_and_stays_optional() {
        // The tracked-environment identity persists in hex; records
        // without one (untracked runs, pre-field records) read back
        // as `None`, and a malformed value reads the same way.
        let mut stored = fixture_result(false);
        stored.env_hash = Some(EnvHash(0xfeed));
        let value = result_to_json(&stored);
        assert_eq!(value["env_hash"], "0000000000000000000000000000feed");
        assert_eq!(result_from_json(&value).expect("parse"), stored);
        let mut value = result_to_json(&stored);
        value.as_object_mut().expect("object").remove("env_hash");
        assert_eq!(result_from_json(&value).expect("parse").env_hash, None);
        let mut value = result_to_json(&stored);
        value["env_hash"] = json!("garbage");
        assert_eq!(result_from_json(&value).expect("parse").env_hash, None);
        assert!(
            result_to_json(&fixture_result(false))
                .get("env_hash")
                .is_none()
        );
    }

    #[test]
    fn unknown_fields_are_tolerated() {
        let stored = fixture_result(false);
        let mut value = result_to_json(&stored);
        value["extra_field"] = json!("anything");
        assert_eq!(result_from_json(&value).expect("parse"), stored);
    }

    #[test]
    fn zero_iters_and_empty_samples_read_as_corrupt() {
        // A real measurement always lands at least one sample at at least
        // one iteration; anything else would divide into NaN estimates.
        let stored = fixture_result(false);
        let mut value = result_to_json(&stored);
        value["iters"] = json!(0);
        assert!(result_from_json(&value).is_none());
        let mut value = result_to_json(&stored);
        value["samples"] = json!([]);
        assert!(result_from_json(&value).is_none());
    }

    #[test]
    fn future_version_missing_fields_and_bad_types_yield_none() {
        let stored = fixture_result(false);

        let mut value = result_to_json(&stored);
        value["schema_version"] = json!(2);
        assert!(result_from_json(&value).is_none());

        let mut value = result_to_json(&stored);
        value.as_object_mut().expect("object").remove("samples");
        assert!(result_from_json(&value).is_none());

        let mut value = result_to_json(&stored);
        value["samples"] = json!(["a", "b"]);
        assert!(result_from_json(&value).is_none());

        let mut value = result_to_json(&stored);
        value["note"] = json!("mystery");
        assert!(result_from_json(&value).is_none());

        assert!(result_from_json(&json!(null)).is_none());
    }

    #[test]
    fn parse_error_names_the_field() {
        let mut value = result_to_json(&fixture_result(false));
        value.as_object_mut().expect("object").remove("samples");
        let err = parse_result(&value).expect_err("missing samples");
        assert!(err.contains("samples"), "error was: {err}");
    }

    #[test]
    fn meta_json_fields_and_session_end() {
        let meta = RunMeta {
            fingerprint: Fingerprint(0x1234),
            harness_version: "0.1.0".into(),
            toolchain: Some("rustc 1.85".into()),
            argv: vec!["bench".into()],
            session_start: 100,
            session_end: Some(200),
            session_start_ns: 100_000_000_456,
            session_end_ns: Some(200_000_000_123),
            bench_ids: vec!["a/b".into(), "c".into()],
            timer: Timer::Wall,
            timer_resolution_ns: 25,
            effective_slice_ns: 5_000_000,
            environment_warnings: vec![
                "cpufreq governor `powersave` (not `performance`) on CPUs 0-31".into(),
            ],
            cached_rows: Some(2),
            tracked_env: [
                ("ZSTD_SHAPE_NS".to_owned(), Some("4096".to_owned())),
                ("ZSTD_SEEDS".to_owned(), None),
            ]
            .into_iter()
            .collect(),
            git: Some(crate::history::GitFacts {
                branch: Some("feature".into()),
                commit: "0123456789abcdef".into(),
            }),
        };
        let value = meta_to_json(&meta);
        for key in [
            "schema_version",
            "fingerprint",
            "harness_version",
            "toolchain",
            "argv",
            "session_start",
            "session_end",
            "session_start_ns",
            "session_end_ns",
            "host",
            "bench_ids",
            "environment_warnings",
        ] {
            assert!(value.get(key).is_some(), "missing `{key}`");
        }
        // The nanosecond twin orders `latest`.
        assert_eq!(meta_latest_rank(&value), Some(200_000_000_123));
        assert_eq!(value["git"]["branch"], json!("feature"));
        assert_eq!(value["git"]["commit"], json!("0123456789abcdef"));
        // A workspace without a git checkout writes no git field.
        let unversioned = RunMeta {
            git: None,
            ..meta.clone()
        };
        assert!(meta_to_json(&unversioned).get("git").is_none());
        // The cached count is additive: written once the run ended.
        assert_eq!(meta_to_json(&unversioned)["cached_rows"], 2);
        let unfinished = RunMeta {
            cached_rows: None,
            ..unversioned
        };
        assert!(meta_to_json(&unfinished).get("cached_rows").is_none());
        // Tracked env records keys with their values, null for unset
        // keys, and writes nothing when the run tracked none.
        let tracked = meta_to_json(&unfinished)["tracked_env"].clone();
        assert_eq!(tracked["ZSTD_SHAPE_NS"], "4096");
        assert_eq!(tracked["ZSTD_SEEDS"], serde_json::Value::Null);
        let untracked = RunMeta {
            tracked_env: std::collections::BTreeMap::new(),
            ..unfinished.clone()
        };
        assert!(meta_to_json(&untracked).get("tracked_env").is_none());
        // The census field is additive: absent when there was nothing to
        // say, tolerated when reads never knew it.
        let quiet = RunMeta {
            environment_warnings: Vec::new(),
            ..unfinished
        };
        assert!(meta_to_json(&quiet).get("environment_warnings").is_none());

        // In-progress run: fall back to the session start.
        let mut value = value;
        value["session_end"] = serde_json::Value::Null;
        value["session_end_ns"] = serde_json::Value::Null;
        assert_eq!(meta_latest_rank(&value), Some(100_000_000_456));

        // A record written before the nanosecond fields orders by the
        // scaled seconds.
        let mut legacy = value.clone();
        legacy
            .as_object_mut()
            .expect("object")
            .remove("session_end_ns");
        legacy["session_end"] = json!(201);
        assert_eq!(meta_latest_rank(&legacy), Some(201_000_000_000));

        // Unknown versions are ignored.
        value["schema_version"] = json!(7);
        assert_eq!(meta_latest_rank(&value), None);
    }

    #[test]
    fn same_second_runs_order_by_the_nanosecond_twin() {
        // Two runs whose second-granularity session ends collide: the
        // later nanosecond twin wins `latest` resolution.
        let base = RunMeta {
            fingerprint: Fingerprint(0x1234),
            harness_version: "0.1.0".into(),
            toolchain: None,
            argv: vec![],
            session_start: 100,
            session_end: Some(200),
            session_start_ns: 100_000_000_000,
            session_end_ns: Some(200_000_000_000),
            bench_ids: vec![],
            timer: Timer::Wall,
            timer_resolution_ns: 25,
            effective_slice_ns: 5_000_000,
            environment_warnings: Vec::new(),
            cached_rows: None,
            tracked_env: std::collections::BTreeMap::new(),
            git: None,
        };
        let later = RunMeta {
            session_end_ns: Some(200_000_000_001),
            ..base.clone()
        };
        assert!(meta_latest_rank(&meta_to_json(&later)) > meta_latest_rank(&meta_to_json(&base)));
    }
}
