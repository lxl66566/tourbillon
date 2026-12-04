//! Report façade: solo, comparison, and history listings.
//!
//! Colors resolve from `--color` semantics: `Always`/`Never` are decided by
//! the caller, `Auto` follows `CLICOLOR_FORCE` > `NO_COLOR` > terminal
//! detection. Every entry point takes the resolved [`ColorMode`] from the
//! caller; `Auto` is resolved against the stream the entry point writes to.

mod format;
mod table;

use std::io::{self, IsTerminal, Write};

use table::{Align, Cell, Column, Sep, Span, Squeeze, Style, Table, paint};

use crate::{
    cli::ColorMode,
    error::Error,
    types::{
        AbOutcome, BenchMeta, BenchOutcome, BenchRow, CompareMode, ComparisonOutcome, Confirmation,
        InconclusiveReason, Note, Throughput, Verdict,
    },
};

/// Resolve whether ANSI color should be emitted for `mode`, given that the
/// target stream reports `is_terminal`. `Auto` honors `CLICOLOR_FORCE`
/// (non-empty, not `0`) and `NO_COLOR` (non-empty).
#[must_use]
pub fn resolve_color(mode: ColorMode, is_terminal: bool) -> bool {
    let no_color = std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty());
    let force = std::env::var_os("CLICOLOR_FORCE").is_some_and(|v| !v.is_empty() && v != "0");
    resolve_color_with(mode, is_terminal, no_color, force)
}

/// Environment-free core of [`resolve_color`].
// The three bools mirror the terminal and NO_COLOR/CLICOLOR_FORCE signals.
#[allow(clippy::fn_params_excessive_bools)]
fn resolve_color_with(mode: ColorMode, is_terminal: bool, no_color: bool, force: bool) -> bool {
    match mode {
        ColorMode::Always => true,
        ColorMode::Never => false,
        ColorMode::Auto => force || (!no_color && is_terminal),
    }
}

/// Terminal width: `terminal_size`, then `COLUMNS`, then 80.
fn terminal_width() -> usize {
    if let Some((w, _)) = terminal_size::terminal_size() {
        return w.0 as usize;
    }
    if let Some(cols) = std::env::var_os("COLUMNS")
        && let Ok(n) = cols.to_string_lossy().parse::<usize>()
        && n > 0
    {
        return n;
    }
    80
}

/// Default `--share-threshold`: the clone-share and kernel-share note
/// annotations fire at or above this fraction of the per-iteration
/// estimate (or of the sampled wall time). The JSON document always
/// carries the exact shares; the threshold only shapes the note column.
pub const DEFAULT_SHARE_THRESHOLD: f64 = 0.05;

/// Table-shaping options carried from the CLI: the rendered width, the
/// `--wide` estimate columns, and the share-annotation threshold.
/// `width` is `--width <cols>`; `None` probes the terminal. `wide`
/// applies to the solo and comparison tables only — A/B pair records
/// carry no estimate spread. `share_threshold` is `--share-threshold
/// <pct>`: analysis-only, never hashed into `config_hash`.
#[derive(Clone, Copy, Debug)]
pub struct TableOpts {
    /// `--width <cols>`: explicit render width overriding the probe.
    pub width: Option<usize>,
    /// `--wide`: render the min/median/trimmed% estimate columns.
    pub wide: bool,
    /// `--share-threshold <pct>`: minimum clone/kernel share at which
    /// the note column annotates a row.
    pub share_threshold: f64,
}

impl Default for TableOpts {
    fn default() -> Self {
        Self {
            width: None,
            wide: false,
            share_threshold: DEFAULT_SHARE_THRESHOLD,
        }
    }
}

impl TableOpts {
    /// Effective render width: the explicit override, else the probe
    /// (terminal size, then `$COLUMNS`, then 80).
    fn render_width(self) -> usize {
        self.width.unwrap_or_else(terminal_width)
    }
}

/// The stderr notice naming the columns the width policy removed: a
/// silent drop of registered data (throughput included) sends the
/// reader hunting for the wrong cause, so the shed announces itself
/// with the effective width — the probe (or the `--width` override)
/// behind the drop.
fn drop_notice(width: usize, dropped: &[String]) -> String {
    format!(
        "note: table narrowed to {width} columns; dropped: {}",
        dropped.join(", ")
    )
}

/// Emit [`drop_notice`] on stderr when the width policy removed any
/// column.
fn announce_dropped(width: usize, dropped: &[String]) {
    if !dropped.is_empty() {
        eprintln!("{}", drop_notice(width, dropped));
    }
}

/// Rows sorted by group path, then id (stable).
fn sort_by_group<T>(
    rows: Vec<&T>,
    group: impl Fn(&T) -> &[String],
    id: impl Fn(&T) -> &str,
) -> Vec<&T> {
    let mut rows = rows;
    rows.sort_by(|a, b| group(a).cmp(group(b)).then_with(|| id(a).cmp(id(b))));
    rows
}

/// Format a benchmark name cell: plain id at top level, dimmed tree
/// connector plus stripped leaf inside a group.
fn name_cell(id: &str, group_prefix: Option<&str>, is_last_in_group: bool) -> Cell {
    let Some(prefix) = group_prefix else {
        return Cell::new(id, Align::Left);
    };
    let leaf = id.strip_prefix(prefix).unwrap_or(id);
    let branch = if is_last_in_group { "└─ " } else { "├─ " };
    Cell::spans(
        vec![Span::styled(branch, Style::Dim), Span::plain(leaf)],
        Align::Left,
    )
}

/// Note text and style for the note column, with the clone-share,
/// kernel-share, and drift annotations appended when they are
/// significant. A cached row prefixes `cached` to its note: a
/// provenance marker composed with the original quality note
/// (`cached, imprecise`), never a replacement for it. A significant
/// share or a drifting run styles yellow: they are the actionable
/// signals, stronger than a provenance note.
fn note_label(outcome: &BenchOutcome, share_threshold: f64) -> (String, Option<Style>) {
    let quality = match outcome.note {
        Note::None => String::new(),
        Note::Imprecise => "imprecise".to_owned(),
        Note::TooFast => "too fast".to_owned(),
        Note::Cached => "cached".to_owned(),
    };
    let (text, style) = match (outcome.cached, quality.is_empty()) {
        (true, true) => ("cached".to_owned(), Some(Style::Yellow)),
        (true, false) => (format!("cached, {quality}"), Some(Style::Yellow)),
        (false, _) => (quality, match outcome.note {
            Note::None => None,
            Note::Imprecise | Note::TooFast => Some(Style::Dim),
            Note::Cached => Some(Style::Yellow),
        }),
    };
    let (text, style) = annotate(text, style, outcome.clone_share, "clone", share_threshold);
    let (text, style) = annotate(text, style, outcome.kernel_share, "kernel", share_threshold);
    annotate_drift(text, style, outcome.halves_ratio, DRIFT_NOTE_THRESHOLD)
}

/// Append a `{label} N%` annotation for a share at or above its
/// threshold. Whole percent: the annotation informs, the JSON field
/// carries the exact value.
fn annotate(
    text: String,
    style: Option<Style>,
    share: Option<f64>,
    label: &str,
    threshold: f64,
) -> (String, Option<Style>) {
    let Some(share) = share else {
        return (text, style);
    };
    if share < threshold {
        return (text, style);
    }
    let annotation = format!("{label} {:.0}%", share * 100.0);
    let text = if text.is_empty() { annotation } else { format!("{text} {annotation}") };
    (text, Some(Style::Yellow))
}

/// Append a `drift +N%` annotation when the halves ratio departs from
/// 1.0 by at least the threshold: the hint names in-run drift (the
/// bench slowed across the run) and warm-up gaps (it sped up), which a
/// wide CI hides. Whole percent, matching the share annotations; the
/// JSON field carries the exact ratio.
fn annotate_drift(
    text: String,
    style: Option<Style>,
    halves_ratio: Option<f64>,
    threshold: f64,
) -> (String, Option<Style>) {
    let Some(departure) = halves_ratio.map(|ratio| ratio - 1.0) else {
        return (text, style);
    };
    if departure.abs() < threshold {
        return (text, style);
    }
    let annotation = format!("drift {:+.0}%", departure * 100.0);
    let text = if text.is_empty() { annotation } else { format!("{text} {annotation}") };
    (text, Some(Style::Yellow))
}

/// Drift-note threshold: a halves ratio departing from 1.0 by at least
/// this much annotates the row. Below it the ratio stays in the JSON
/// document only. Wider than the share thresholds because the halves
/// of a short run (a handful of samples each) are noisy.
const DRIFT_NOTE_THRESHOLD: f64 = 0.10;

/// Whether a row needs the note column: an explicit note, or a
/// significant clone-share, kernel-share, or drift annotation.
fn note_present(outcome: &BenchOutcome, share_threshold: f64) -> bool {
    outcome.note != Note::None
        || outcome
            .clone_share
            .is_some_and(|share| share >= share_threshold)
        || outcome
            .kernel_share
            .is_some_and(|share| share >= share_threshold)
        || outcome
            .halves_ratio
            .is_some_and(|ratio| (ratio - 1.0).abs() >= DRIFT_NOTE_THRESHOLD)
}

/// Verdict cell for the compare and pair tables:
/// the verdict word plus separate annotation spans — the `inconclusive`
/// stop reason (the cap and a failed layout confirmation call for
/// different actions), a failed-confirmation marker, and the
/// in-process grade of a confirmation settled without a fresh-process
/// draw. The parentheticals are droppable spans, shortened away under
/// terminal width pressure, because the footnote under the table
/// explains each annotation; a confirmed change verdict stays clean.
/// Returns the style too — the delta cell colors its percent with it.
fn verdict_cell(
    verdict: Verdict,
    inconclusive_reason: Option<InconclusiveReason>,
    confirmation: Option<&Confirmation>,
) -> (Cell, Option<Style>) {
    let (base, style) = match verdict {
        Verdict::Improved => ("improved", Some(Style::Green)),
        Verdict::Regressed => ("regressed", Some(Style::Red)),
        Verdict::Unchanged => ("unchanged", Some(Style::Dim)),
        Verdict::Inconclusive => ("inconclusive", Some(Style::Yellow)),
    };
    let mut spans = vec![Span::opt(base, style)];
    if verdict == Verdict::Inconclusive
        && let Some(reason) = inconclusive_reason
    {
        spans.push(Span::droppable(
            format!(" ({})", match reason {
                InconclusiveReason::Cap => "cap",
                InconclusiveReason::Unconfirmed => "unconfirmed",
                InconclusiveReason::Placement => "placement",
            }),
            style,
        ));
    }
    if matches!(confirmation, Some(Confirmation::Failed { .. })) {
        spans.push(Span::droppable(" (confirm failed)".to_owned(), style));
    }
    if matches!(confirmation, Some(Confirmation::SkippedForCost)) {
        spans.push(Span::droppable(" (confirm skipped)".to_owned(), style));
    }
    if matches!(
        confirmation,
        Some(Confirmation::ConfirmedInProcess { .. } | Confirmation::UnconfirmedInProcess { .. })
    ) {
        spans.push(Span::droppable(" (confirm in-process)".to_owned(), style));
    }
    (Cell::spans(spans, Align::Left), style)
}

/// Percent-form CI bracket of a paired diff relative to the baseline
/// mean (`[±0.4%]`). The baseline mean is derived as `100 × diff / pct`;
/// a zero percent effect leaves the baseline underivable and the
/// bracket prints `[±n/a]` — a genuine self-comparison with a tight
/// interval prints `[±0.00%]` instead, a measured zero.
fn delta_percent_ci(comparison: &ComparisonOutcome) -> String {
    delta_pct_ci(comparison.diff_mean, comparison.pct, comparison.ci)
}

/// [`delta_percent_ci`] over the raw fields, shared by comparison records
/// and A/B pair records (same diff/pct/ci conventions).
fn delta_pct_ci(diff_mean: f64, pct: f64, ci: (f64, f64)) -> String {
    let base = (diff_mean * 100.0 / pct).abs();
    if !base.is_finite() || base == 0.0 {
        return "[\u{b1}n/a]".to_owned();
    }
    let half = (ci.1 - ci.0) / 2.0;
    let relative = half / base * 100.0;
    format::format_pct_ci(-relative, relative)
}

/// Paired `(time/iter, CI)` cells: point estimate right-aligned, CI
/// bracket left-aligned and dimmed.
fn time_cells(outcome: &BenchOutcome) -> (Cell, Cell) {
    let est = &outcome.estimate;
    (
        Cell::new(
            format::format_duration(format::ns_round(est.mean)),
            Align::Right,
        ),
        Cell::styled(
            format::format_ci(est.ci.0, est.ci.1),
            Align::Left,
            Style::Dim,
        ),
    )
}

/// Throughput cell: formatted rate with its CI bracket (shown only when
/// the bracket is wide enough to matter, `format::format_throughput`)
/// right-aligned, or dimmed `—` when absent or when the measurement is
/// degenerate (`Note::TooFast` / non-positive).
fn throughput_cell(
    throughput: Option<Throughput>,
    mean_ns: f64,
    ci: (f64, f64),
    degenerate: bool,
) -> Cell {
    if degenerate {
        return Cell::styled("—", Align::Right, Style::Dim);
    }
    match throughput {
        Some(tp) => {
            let text = format::format_throughput(tp, mean_ns, ci);
            if text == "—" {
                Cell::styled(text, Align::Right, Style::Dim)
            } else {
                Cell::new(text, Align::Right)
            }
        },
        None => Cell::styled("—", Align::Right, Style::Dim),
    }
}

/// A left-aligned cell that is styled only when it carries a style.
fn label_cell(label: &str, style: Option<Style>) -> Cell {
    match style {
        Some(style) => Cell::styled(label, Align::Left, style),
        None => Cell::new(label, Align::Left),
    }
}

/// CI sub-column header for the runs' confidence level. Two or three
/// significant digits match the JSON document exactly: a fractional
/// level like 92.5% never rounds up to a different integer than what
/// the archived `config.confidence` records.
fn ci_header(confidence: f64) -> String {
    format!("{}% CI", format::three_sig_figs(confidence * 100.0))
}

/// The `--wide` estimate columns (min, median, trimmed%): spread
/// fields the JSON document always carries, rendered in the solo and
/// comparison tables on request. `Drop` squeeze: they shed before the
/// CI column under width pressure.
fn wide_columns() -> [Column; 3] {
    [
        Column::new("min", Align::Right, Sep::Rule, Squeeze::Drop),
        Column::new("median", Align::Right, Sep::Rule, Squeeze::Drop),
        Column::new("trimmed%", Align::Right, Sep::Rule, Squeeze::Drop),
    ]
}

/// `--wide` cells of one outcome: raw min, median, and the share of the
/// raw samples the Tukey trim removed.
#[allow(clippy::cast_precision_loss)] // sample counts sit far below f64's exact-integer range
fn wide_cells(outcome: &BenchOutcome) -> [Cell; 3] {
    let est = &outcome.estimate;
    let trimmed_pct = est.trimmed as f64 / outcome.samples.ns.len().max(1) as f64 * 100.0;
    [
        Cell::new(
            format::format_duration(format::ns_round(est.min)),
            Align::Right,
        ),
        Cell::new(
            format::format_duration(format::ns_round(est.median)),
            Align::Right,
        ),
        Cell::new(
            format!("{}%", format::three_sig_figs(trimmed_pct)),
            Align::Right,
        ),
    ]
}

/// `--wide` cells of a baseline-only row: no candidate measurement
/// exists.
fn wide_empty_cells() -> [Cell; 3] {
    std::array::from_fn(|_| Cell::styled("—", Align::Right, Style::Dim))
}

/// Render the solo-run table: benchmark, time/iter, CI, samples, and
/// (when non-empty) note; `--wide` adds min/median/trimmed% after the
/// CI. `Auto` colors resolve against stdout. Dropped columns are
/// announced on stderr.
pub fn report_solo(
    out: &mut dyn Write,
    rows: &[BenchRow],
    opts: TableOpts,
    color: ColorMode,
) -> io::Result<()> {
    let width = opts.render_width();
    let color = resolve_color(color, io::stdout().is_terminal());
    let (text, dropped) = solo_table(rows, opts).render_with_drops(width, color);
    writeln!(out, "{text}")?;
    announce_dropped(width, &dropped);
    Ok(())
}

/// Solo table builder (private width/color seam for tests).
fn solo_table(rows: &[BenchRow], opts: TableOpts) -> Table {
    let conf = rows
        .first()
        .map_or(0.95, |row| row.outcome.estimate.confidence);
    let has_throughput = rows.iter().any(|row| row.meta.throughput.is_some());
    let has_notes = rows
        .iter()
        .any(|row| note_present(&row.outcome, opts.share_threshold));
    let mut cols = vec![
        Column::new("benchmark", Align::Left, Sep::Rule, Squeeze::Keep),
        Column::new("time/iter", Align::Right, Sep::Rule, Squeeze::Keep),
        Column::new(ci_header(conf), Align::Left, Sep::Gap, Squeeze::Drop),
    ];
    if opts.wide {
        cols.extend(wide_columns());
    }
    if has_throughput {
        cols.push(Column::new(
            "throughput",
            Align::Right,
            Sep::Rule,
            Squeeze::Drop,
        ));
    }
    cols.push(Column::new(
        "samples",
        Align::Right,
        Sep::Rule,
        Squeeze::Drop,
    ));
    if has_notes {
        cols.push(Column::new("note", Align::Left, Sep::Rule, Squeeze::Drop));
    }
    let mut table = Table::new(cols);
    let rows = sort_by_group(
        rows.iter().collect(),
        |r| r.meta.group.as_slice(),
        |r| r.meta.id.as_str(),
    );
    let mut idx = 0;
    while idx < rows.len() {
        let group = &rows[idx].meta.group;
        let mut end = idx;
        while end < rows.len() && rows[end].meta.group == *group {
            end += 1;
        }
        let prefix = if group.is_empty() {
            None
        } else {
            let path = group.join("/");
            table.group(&path);
            Some(format!("{path}/"))
        };
        let count = end - idx;
        for (i, row) in rows[idx..end].iter().enumerate() {
            let BenchRow { meta, outcome, .. } = row;
            let (time, ci) = time_cells(outcome);
            let mut cells = vec![
                name_cell(&meta.id, prefix.as_deref(), i + 1 == count),
                time,
                ci,
            ];
            if opts.wide {
                cells.extend(wide_cells(outcome));
            }
            if has_throughput {
                cells.push(throughput_cell(
                    meta.throughput,
                    outcome.estimate.mean,
                    outcome.estimate.ci,
                    outcome.note == Note::TooFast,
                ));
            }
            cells.push(Cell::new(
                outcome.samples.ns.len().to_string(),
                Align::Right,
            ));
            if has_notes {
                let (label, style) = note_label(outcome, opts.share_threshold);
                cells.push(label_cell(&label, style));
            }
            table.push(cells);
        }
        idx = end;
    }
    table
}

/// One row of a comparison table: a bench compared on both sides, or one
/// present on only one side. Rows are built once per bench and only moved
/// into the render vec, so the variant-size spread is not on a hot path and
/// boxing the large variant would only add derefs.
#[derive(Debug, Clone)]
#[allow(clippy::large_enum_variant)]
pub enum CompareRow {
    /// Compared against the baseline.
    Compared {
        meta: BenchMeta,
        outcome: BenchOutcome,
        comparison: ComparisonOutcome,
    },
    /// Present in the current run only, with its fresh measurement.
    Added {
        meta: BenchMeta,
        outcome: BenchOutcome,
    },
    /// Present in the baseline only, as a stored bench id.
    Removed(String),
}

impl CompareRow {
    /// Sort keys: the id and its group path.
    fn keys(&self) -> (&str, &[String]) {
        match self {
            CompareRow::Compared { meta, .. } | CompareRow::Added { meta, .. } => {
                (meta.id.as_str(), &meta.group)
            },
            CompareRow::Removed(id) => (id.as_str(), &[]),
        }
    }
}

/// Append `marker` to a note cell's text; the first marker fills an
/// empty cell.
fn append_note_marker(text: &str, marker: &str) -> String {
    if text.is_empty() { marker.to_owned() } else { format!("{text} {marker}") }
}

/// Render the comparison table against `baseline_label` (a fingerprint
/// prefix or `latest`): benchmark, time/iter, CI, delta with CI, verdict,
/// samples (pairs), and (when non-empty) note. Added and removed rows mark
/// one-sided benches. Loaded cross-session comparisons carry a
/// `†cross-session` note and a footer explaining the low-confidence caveat.
/// `Auto` colors resolve against stdout.
/// Verdict-cell annotations that need a plain-language footnote under the
/// table (same shape as the cross-session footer): the parenthetical stop
/// reasons, the unreproduced marker, and the copy-spread range are
/// insider shorthand without one explanation line each. Returns
/// `(annotation, explanation)` pairs, at most one per kind, in a stable
/// order; `has_copy_spread` covers the A/B copy range, which lives in
/// the delta cell instead of the verdict cell.
fn verdict_footnotes<'a>(
    rows: impl Iterator<
        Item = (
            Verdict,
            Option<InconclusiveReason>,
            Option<&'a Confirmation>,
        ),
    >,
    has_copy_spread: bool,
) -> Vec<(&'static str, &'static str)> {
    let (mut cap, mut unconfirmed, mut placement, mut failed, mut skipped, mut in_process) =
        (false, false, false, false, false, false);
    for (verdict, reason, confirmation) in rows {
        if verdict == Verdict::Inconclusive
            && let Some(reason) = reason
        {
            match reason {
                InconclusiveReason::Cap => cap = true,
                InconclusiveReason::Unconfirmed => unconfirmed = true,
                InconclusiveReason::Placement => placement = true,
            }
        }
        if matches!(confirmation, Some(Confirmation::Failed { .. })) {
            failed = true;
        }
        if matches!(confirmation, Some(Confirmation::SkippedForCost)) {
            skipped = true;
        }
        if matches!(
            confirmation,
            Some(
                Confirmation::ConfirmedInProcess { .. } | Confirmation::UnconfirmedInProcess { .. }
            )
        ) {
            in_process = true;
        }
    }
    let mut notes = Vec::new();
    if cap {
        notes.push((
            "inconclusive (cap)",
            "sampling hit the --max-time cap before the CI settled; a larger --max-time or a \
             looser --precision may settle it",
        ));
    }
    if unconfirmed {
        notes.push((
            "inconclusive (unconfirmed)",
            "the confirmation re-measurement disagreed, so the change was not reproduced; a \
             larger budget will not help",
        ));
    }
    if placement {
        notes.push((
            "inconclusive (placement)",
            "the pair's duplicated code copies disagreed, so the difference was code-layout luck, \
             not a real effect",
        ));
    }
    if failed {
        notes.push((
            "(confirm failed)",
            "the confirmation re-measurement could not run (worker crash); the verdict was never \
             reproduced",
        ));
    }
    if skipped {
        notes.push((
            "(confirm skipped)",
            "the pair's probes classified it cheap-and-micro, so the cost-adaptive default \
             skipped the confirmation redraw; the change verdict stands without a fresh-process \
             check — pass --confirm-draws 1 to force one",
        ));
    }
    if in_process {
        notes.push((
            "(confirm in-process)",
            "the confirmation redraw reran the pair loop in-process over the same compiled layout \
             copies: it re-checks the verdict against fresh sampling noise and drift, without the \
             fresh-process placement draw; a fresh-process confirmation is the higher grade",
        ));
    }
    if has_copy_spread {
        notes.push((
            "copies range",
            "per-copy deltas across the duplicated arm copies; a wide range means the pair is \
             layout-sensitive",
        ));
    }
    notes
}

/// Footer block under a table: one blank line, then one dim explanation
/// line per footnote.
fn write_footnotes(out: &mut dyn Write, notes: &[(&str, &str)], color: bool) -> io::Result<()> {
    if notes.is_empty() {
        return Ok(());
    }
    writeln!(out)?;
    for (annotation, explanation) in notes {
        writeln!(
            out,
            "{}",
            paint(
                &format!("{annotation}: {explanation}"),
                Some(Style::Dim),
                color
            )
        )?;
    }
    Ok(())
}

pub fn report_compare(
    out: &mut dyn Write,
    rows: &[CompareRow],
    baseline_label: &str,
    opts: TableOpts,
    color: ColorMode,
) -> io::Result<()> {
    let width = opts.render_width();
    let color = resolve_color(color, io::stdout().is_terminal());
    let (table, cross_session) = compare_table(rows, baseline_label, opts);
    let (text, dropped) = table.render_with_drops(width, color);
    writeln!(out, "{text}")?;
    announce_dropped(width, &dropped);
    let mut footnotes = verdict_footnotes(
        rows.iter().filter_map(|row| match row {
            CompareRow::Compared { comparison, .. } => Some((
                comparison.verdict,
                comparison.inconclusive_reason,
                comparison.confirmation.as_ref(),
            )),
            CompareRow::Added { .. } | CompareRow::Removed(_) => None,
        }),
        false,
    );
    if rows.iter().any(|row| {
        matches!(row, CompareRow::Compared { comparison, .. } if comparison.baseline_config_differs)
    }) {
        footnotes.push((
            "baseline config differs",
            "the baseline run measured under different knobs (--slice, --precision, \
             --max-time, --noise-threshold); a cross-session delta mixes two configs",
        ));
    }
    if cross_session {
        footnotes.insert(
            0,
            (
                "†cross-session",
                "the baseline binary is not cached, stored samples are compared against a fresh \
                 run, so machine drift is not cancelled (low confidence)",
            ),
        );
    }
    write_footnotes(out, &footnotes, color)
}

/// Comparison table builder; also reports whether any row is a loaded
/// cross-session comparison (private seam for tests).
fn compare_table(rows: &[CompareRow], baseline_label: &str, opts: TableOpts) -> (Table, bool) {
    let conf = rows
        .iter()
        .find_map(|row| match row {
            CompareRow::Compared { comparison, .. } => Some(comparison.confidence),
            _ => None,
        })
        .unwrap_or(0.95);
    let has_throughput = rows.iter().any(|row| match row {
        CompareRow::Compared { meta, .. } | CompareRow::Added { meta, .. } => {
            meta.throughput.is_some()
        },
        CompareRow::Removed(_) => false,
    });
    let mut has_notes = false;
    let mut pct_w = 0usize;
    let mut ci_w = 0usize;
    for row in rows {
        match row {
            CompareRow::Compared {
                outcome,
                comparison,
                ..
            } => {
                if note_present(outcome, opts.share_threshold)
                    || comparison.mode == CompareMode::LoadedCrossSession
                    || comparison.baseline_config_differs
                {
                    has_notes = true;
                }
                pct_w = pct_w.max(format::visible_width(&format::format_percent(
                    comparison.pct,
                )));
                ci_w = ci_w.max(format::visible_width(&delta_percent_ci(comparison)));
            },
            // One-sided rows carry the same notes as solo rows: a cached
            // or clone-heavy added bench annotates its row like any other.
            CompareRow::Added { outcome, .. } => {
                if note_present(outcome, opts.share_threshold) {
                    has_notes = true;
                }
            },
            CompareRow::Removed(_) => {},
        }
    }

    // Drop order under width pressure is rightmost-first: note →
    // samples → throughput → the --wide columns → CI, so the id column
    // truncates last.
    let mut cols = vec![
        Column::new("benchmark", Align::Left, Sep::Rule, Squeeze::Keep),
        Column::new("time/iter", Align::Right, Sep::Rule, Squeeze::Keep),
        Column::new(ci_header(conf), Align::Left, Sep::Gap, Squeeze::Drop),
    ];
    if opts.wide {
        cols.extend(wide_columns());
    }
    if has_throughput {
        cols.push(Column::new(
            "throughput",
            Align::Right,
            Sep::Rule,
            Squeeze::Drop,
        ));
    }
    cols.extend([
        Column::new(
            format!("Δ vs {baseline_label}"),
            Align::Left,
            Sep::Rule,
            Squeeze::Keep,
        ),
        Column::new("verdict", Align::Left, Sep::Rule, Squeeze::Keep),
        Column::new("samples", Align::Right, Sep::Rule, Squeeze::Drop),
    ]);
    if has_notes {
        cols.push(Column::new("note", Align::Left, Sep::Rule, Squeeze::Drop));
    }
    let mut table = Table::new(cols);
    let sorted = sort_by_group(rows.iter().collect(), |r| r.keys().1, |r| r.keys().0);

    let dash_delta = || {
        let text = if pct_w > 0 { format!("{:>pct_w$}", "—") } else { "—".to_owned() };
        Cell::styled(text, Align::Left, Style::Dim)
    };

    let mut cross_session = false;
    let mut idx = 0;
    while idx < sorted.len() {
        let group = sorted[idx].keys().1;
        let mut end = idx;
        while end < sorted.len() && sorted[end].keys().1 == group {
            end += 1;
        }
        let prefix = if group.is_empty() {
            None
        } else {
            let path = group.join("/");
            table.group(&path);
            Some(format!("{path}/"))
        };
        let count = end - idx;
        for (i, row) in sorted[idx..end].iter().enumerate() {
            let is_last = i + 1 == count;
            let mut cells = match row {
                CompareRow::Compared {
                    meta,
                    outcome,
                    comparison,
                } => {
                    let (verdict, verdict_style) = verdict_cell(
                        comparison.verdict,
                        comparison.inconclusive_reason,
                        comparison.confirmation.as_ref(),
                    );
                    let pct = format::format_percent(comparison.pct);
                    let dci = delta_percent_ci(comparison);
                    let delta_cell = Cell::spans(
                        vec![
                            Span::opt(format!("{pct:>pct_w$}"), verdict_style),
                            Span::styled(format!(" {dci:<ci_w$}"), Style::Dim),
                        ],
                        Align::Left,
                    );
                    let is_cross = comparison.mode == CompareMode::LoadedCrossSession;
                    cross_session |= is_cross;
                    let (time, ci) = time_cells(outcome);
                    let mut row_cells =
                        vec![name_cell(&meta.id, prefix.as_deref(), is_last), time, ci];
                    if opts.wide {
                        row_cells.extend(wide_cells(outcome));
                    }
                    if has_throughput {
                        row_cells.push(throughput_cell(
                            meta.throughput,
                            outcome.estimate.mean,
                            outcome.estimate.ci,
                            outcome.note == Note::TooFast,
                        ));
                    }
                    row_cells.extend([
                        delta_cell,
                        verdict,
                        Cell::new(comparison.pairs.to_string(), Align::Right),
                    ]);
                    if has_notes {
                        let (note, note_style) = note_label(outcome, opts.share_threshold);
                        let differs = comparison.baseline_config_differs;
                        let mut note_text = note;
                        if is_cross {
                            note_text = append_note_marker(&note_text, "†cross-session");
                        }
                        if differs {
                            note_text = append_note_marker(&note_text, "baseline config differs");
                        }
                        let note_style =
                            if is_cross || differs { Some(Style::Yellow) } else { note_style };
                        row_cells.push(label_cell(&note_text, note_style));
                    }
                    row_cells
                },
                CompareRow::Added { meta, outcome } => {
                    let (time, ci) = time_cells(outcome);
                    let mut row_cells =
                        vec![name_cell(&meta.id, prefix.as_deref(), is_last), time, ci];
                    if opts.wide {
                        row_cells.extend(wide_cells(outcome));
                    }
                    if has_throughput {
                        row_cells.push(throughput_cell(
                            meta.throughput,
                            outcome.estimate.mean,
                            outcome.estimate.ci,
                            outcome.note == Note::TooFast,
                        ));
                    }
                    row_cells.extend([
                        dash_delta(),
                        label_cell("added", Some(Style::Dim)),
                        Cell::new(outcome.samples.ns.len().to_string(), Align::Right),
                    ]);
                    if has_notes {
                        let (note, note_style) = note_label(outcome, opts.share_threshold);
                        row_cells.push(label_cell(&note, note_style));
                    }
                    row_cells
                },
                CompareRow::Removed(id) => {
                    let mut row_cells = vec![
                        name_cell(id, prefix.as_deref(), is_last),
                        Cell::styled("—", Align::Right, Style::Dim),
                        Cell::empty(),
                    ];
                    if opts.wide {
                        row_cells.extend(wide_empty_cells());
                    }
                    if has_throughput {
                        row_cells.push(Cell::styled("—", Align::Right, Style::Dim));
                    }
                    row_cells.extend([
                        dash_delta(),
                        label_cell("removed", Some(Style::Dim)),
                        Cell::styled("—", Align::Right, Style::Dim),
                    ]);
                    if has_notes {
                        row_cells.push(Cell::empty());
                    }
                    row_cells
                },
            };
            // Ensure note-less rows always match the column count.
            debug_assert_eq!(
                cells.len(),
                6 + 3 * usize::from(opts.wide)
                    + usize::from(has_throughput)
                    + usize::from(has_notes)
            );
            table.push(std::mem::take(&mut cells));
        }
        idx = end;
    }
    (table, cross_session)
}

/// Render the A/B pair section: one row per pair —
/// the candidate arm's interleaved time/iter with its CI, the ratio
/// against the baseline arm with a CI bracket, the verdict, and the pair
/// count. Pairs are their own table below the solo or comparison table
/// because they answer a different question (arm vs arm within one
/// build) and never mix into the per-bench columns. `opts.wide` is a
/// no-op here: pair records carry no estimate spread. `Auto` colors
/// resolve against stdout; dropped columns are announced on stderr.
pub fn report_ab(
    out: &mut dyn Write,
    rows: &[(BenchMeta, AbOutcome)],
    opts: TableOpts,
    color: ColorMode,
) -> io::Result<()> {
    let width = opts.render_width();
    let color = resolve_color(color, io::stdout().is_terminal());
    writeln!(out)?;
    writeln!(
        out,
        "{}",
        paint(
            "A/B pairs — interleaved candidate vs baseline",
            Some(Style::Bold),
            color,
        )
    )?;
    let (text, dropped) = ab_table(rows).render_with_drops(width, color);
    writeln!(out, "{text}")?;
    announce_dropped(width, &dropped);
    let has_copy_spread = rows.iter().any(|(_, outcome)| {
        outcome
            .copy_pcts
            .as_deref()
            .is_some_and(|pcts| !crate::engine::copies_agree(pcts))
    });
    let footnotes = verdict_footnotes(
        rows.iter().map(|(_, outcome)| {
            (
                outcome.verdict,
                outcome.inconclusive_reason,
                outcome.confirmation.as_ref(),
            )
        }),
        has_copy_spread,
    );
    write_footnotes(out, &footnotes, color)
}

/// A/B pair table builder (private width/color seam for tests).
fn ab_table(rows: &[(BenchMeta, AbOutcome)]) -> Table {
    let conf = rows.first().map_or(0.95, |(_, outcome)| outcome.confidence);
    let has_throughput = rows.iter().any(|(meta, _)| meta.throughput.is_some());
    let mut pct_w = 0usize;
    let mut ci_w = 0usize;
    for (_, outcome) in rows {
        pct_w = pct_w.max(format::visible_width(&format::format_percent(outcome.pct)));
        ci_w = ci_w.max(format::visible_width(&delta_pct_ci(
            outcome.diff_mean,
            outcome.pct,
            outcome.ci,
        )));
    }
    let mut cols = vec![
        Column::new("benchmark", Align::Left, Sep::Rule, Squeeze::Keep),
        Column::new("time/iter", Align::Right, Sep::Rule, Squeeze::Keep),
        Column::new(ci_header(conf), Align::Left, Sep::Gap, Squeeze::Drop),
    ];
    if has_throughput {
        cols.push(Column::new(
            "throughput",
            Align::Right,
            Sep::Rule,
            Squeeze::Drop,
        ));
    }
    cols.extend([
        Column::new("Δ vs baseline", Align::Left, Sep::Rule, Squeeze::Keep),
        Column::new("verdict", Align::Left, Sep::Rule, Squeeze::Keep),
        Column::new("pairs", Align::Right, Sep::Rule, Squeeze::Drop),
    ]);
    let mut table = Table::new(cols);
    let sorted = sort_by_group(
        rows.iter().collect(),
        |r| r.0.group.as_slice(),
        |r| r.0.id.as_str(),
    );
    let mut idx = 0;
    while idx < sorted.len() {
        let group = &sorted[idx].0.group;
        let mut end = idx;
        while end < sorted.len() && sorted[end].0.group == *group {
            end += 1;
        }
        let prefix = if group.is_empty() {
            None
        } else {
            let path = group.join("/");
            table.group(&path);
            Some(format!("{path}/"))
        };
        let count = end - idx;
        for (i, (meta, outcome)) in sorted[idx..end].iter().enumerate() {
            let (verdict, verdict_style) = verdict_cell(
                outcome.verdict,
                outcome.inconclusive_reason,
                outcome.confirmation.as_ref(),
            );
            // A duplicated pair whose per-copy effects exceed the
            // magnitude tolerance appends the copy range to the delta
            // cell: the spread is the visible face of the
            // placement disagreement behind a placement verdict.
            let copy_note = outcome
                .copy_pcts
                .as_deref()
                .filter(|pcts| !crate::engine::copies_agree(pcts))
                .map(|pcts| {
                    let (lo, hi) = crate::engine::copies_range(pcts);
                    format!(
                        " copies {}..{}",
                        format::format_percent(lo),
                        format::format_percent(hi)
                    )
                });
            let delta_cell = Cell::spans(
                {
                    let mut spans = vec![
                        Span::opt(
                            format!("{:>pct_w$}", format::format_percent(outcome.pct)),
                            verdict_style,
                        ),
                        Span::styled(
                            format!(
                                " {:<ci_w$}",
                                delta_pct_ci(outcome.diff_mean, outcome.pct, outcome.ci)
                            ),
                            Style::Dim,
                        ),
                    ];
                    if let Some(note) = copy_note {
                        spans.push(Span::droppable(note, Some(Style::Dim)));
                    }
                    spans
                },
                Align::Left,
            );
            let mut row_cells = vec![
                name_cell(&meta.id, prefix.as_deref(), i + 1 == count),
                Cell::new(
                    format::format_duration(format::ns_round(outcome.cand_mean)),
                    Align::Right,
                ),
                Cell::styled(
                    format::format_ci(outcome.cand_ci.0, outcome.cand_ci.1),
                    Align::Left,
                    Style::Dim,
                ),
            ];
            if has_throughput {
                row_cells.push(throughput_cell(
                    meta.throughput,
                    outcome.cand_mean,
                    outcome.cand_ci,
                    false,
                ));
            }
            row_cells.extend([
                delta_cell,
                verdict,
                Cell::new(outcome.pairs.to_string(), Align::Right),
            ]);
            table.push(row_cells);
        }
        idx = end;
    }
    table
}

/// Tag suffix for a `--list` line: ` [a, b]` after the id when the bench
/// declares tags, empty otherwise; dimmed so the id stays the primary
/// text.
fn tags_suffix(meta: &BenchMeta, color: bool) -> String {
    if meta.tags.is_empty() {
        return String::new();
    }
    paint(
        &format!(" [{}]", meta.tags.join(", ")),
        Some(Style::Dim),
        color,
    )
}

/// Render the `--list` listing: a grouped tree, one line per benchmark,
/// declared tags appended in brackets. `Auto` colors resolve against
/// stdout.
pub fn report_list(out: &mut dyn Write, entries: &[BenchMeta], color: ColorMode) -> io::Result<()> {
    let color = resolve_color(color, io::stdout().is_terminal());
    let entries = sort_by_group(
        entries.iter().collect(),
        |m: &BenchMeta| m.group.as_slice(),
        |m: &BenchMeta| m.id.as_str(),
    );
    let mut idx = 0;
    while idx < entries.len() {
        let group = &entries[idx].group;
        let mut end = idx;
        while end < entries.len() && entries[end].group == *group {
            end += 1;
        }
        if group.is_empty() {
            for meta in &entries[idx..end] {
                writeln!(out, "{}{}", meta.id, tags_suffix(meta, color))?;
            }
        } else {
            let path = group.join("/");
            writeln!(out, "{}", paint(&path, Some(Style::Bold), color))?;
            let prefix = format!("{path}/");
            let count = end - idx;
            for (i, meta) in entries[idx..end].iter().enumerate() {
                let leaf = meta.id.strip_prefix(&prefix).unwrap_or(meta.id.as_str());
                let branch = if i + 1 == count { "└─" } else { "├─" };
                writeln!(
                    out,
                    "{} {leaf}{}",
                    paint(branch, Some(Style::Dim), color),
                    tags_suffix(meta, color)
                )?;
            }
        }
        idx = end;
    }
    Ok(())
}

/// Render a fatal error diagnostic (exit code 2 path). `Auto` colors
/// resolve against stderr.
pub fn report_error(out: &mut dyn Write, err: &Error, color: ColorMode) -> io::Result<()> {
    let color = resolve_color(color, io::stderr().is_terminal());
    let label = paint("error:", Some(Style::Red), color);
    writeln!(out, "{label} {err}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::report::format::visible_width;

    fn meta(id: &str, group: &[&str]) -> BenchMeta {
        BenchMeta {
            id: id.to_owned(),
            group: group.iter().map(|g| (*g).to_owned()).collect(),
            tags: Vec::new(),
            index: 0,
            throughput: None,
        }
    }

    fn meta_tp(id: &str, group: &[&str], throughput: Throughput) -> BenchMeta {
        BenchMeta {
            throughput: Some(throughput),
            ..meta(id, group)
        }
    }

    fn outcome(mean: f64, lo: f64, hi: f64, samples: usize, note: Note) -> BenchOutcome {
        BenchOutcome {
            estimate: crate::types::Estimate {
                mean,
                median: mean,
                mad: 1.0,
                min: lo,
                max: hi,
                fenced_lo: lo,
                fenced_hi: hi,
                ci: (lo, hi),
                confidence: 0.95,
                trimmed: 0,
            },
            samples: crate::types::SampleSet {
                iters: 10,
                ns: vec![100; samples],
            },
            note,
            halves_ratio: None,
            clone_share: None,
            kernel_share: None,
            cached: false,
        }
    }

    /// A cached row: provenance flag set, original note kept.
    fn cached_outcome(mean: f64, lo: f64, hi: f64, samples: usize, note: Note) -> BenchOutcome {
        let mut outcome = outcome(mean, lo, hi, samples, note);
        outcome.cached = true;
        outcome
    }

    /// One solo table row: meta and outcome, never compared.
    fn solo_row(meta: BenchMeta, outcome: BenchOutcome) -> BenchRow {
        BenchRow {
            meta,
            outcome,
            comparison: None,
        }
    }

    fn comparison(pct: f64, verdict: Verdict, mode: CompareMode) -> ComparisonOutcome {
        ComparisonOutcome {
            a: "cand".to_owned(),
            b: "base".to_owned(),
            baseline_note: None,
            baseline_config_hash: None,
            diff_mean: pct,
            pct,
            ci: (pct - 0.4, pct + 0.4),
            confidence: 0.95,
            verdict,
            mode,
            inconclusive_reason: None,
            confirmation: None,
            baseline_config_differs: false,
            pairs: 40,
            iters: 10,
            a_samples: Vec::new(),
            b_samples: Vec::new(),
        }
    }

    #[test]
    fn solo_golden_snapshot() {
        let rows = [
            solo_row(
                meta("sort/quick/n=1000", &["sort"]),
                outcome(890.0, 885.0, 896.0, 60, Note::None),
            ),
            solo_row(
                meta("sort/insertion/n=1000", &["sort"]),
                outcome(1_234.0, 1_230.0, 1_239.0, 48, Note::Imprecise),
            ),
            solo_row(
                meta("plain_bench", &[]),
                cached_outcome(1_500_000.0, 1_400_000.0, 1_600_000.0, 30, Note::None),
            ),
        ];
        let out = solo_table(&rows, TableOpts::default()).render(100, false);
        let expected = "\
benchmark           │ time/iter  95% CI         │ samples │ note
────────────────────┼───────────────────────────┼─────────┼──────────
plain_bench         │    1.5 ms  [1.4..1.6]     │      30 │ cached
sort
├─ insertion/n=1000 │  1.234 µs  [1.230..1.239] │      48 │ imprecise
└─ quick/n=1000     │    890 ns  [885..896]     │      60 │";
        assert_eq!(out, expected);
    }

    #[test]
    fn solo_omits_empty_note_column() {
        let rows = [
            solo_row(
                meta("plain_bench", &[]),
                outcome(1_500_000.0, 1_400_000.0, 1_600_000.0, 30, Note::None),
            ),
            solo_row(
                meta("sort/quick", &["sort"]),
                outcome(890.0, 885.0, 896.0, 60, Note::None),
            ),
        ];
        let out = solo_table(&rows, TableOpts::default()).render(100, false);
        let expected = "\
benchmark   │ time/iter  95% CI     │ samples
────────────┼───────────────────────┼────────
plain_bench │    1.5 ms  [1.4..1.6] │      30
sort
└─ quick    │    890 ns  [885..896] │      60";
        assert_eq!(out, expected);
    }

    #[test]
    fn cached_rows_compose_the_provenance_prefix_with_the_quality_note() {
        // A cached render keeps the original measurement quality: the
        // provenance prefix composes with `imprecise` and `too fast`
        // instead of masking them.
        let rows = [
            solo_row(
                meta("capped", &[]),
                cached_outcome(1_500_000.0, 1_400_000.0, 1_600_000.0, 30, Note::Imprecise),
            ),
            solo_row(
                meta("tiny", &[]),
                cached_outcome(0.0, 0.0, 0.0, 4, Note::TooFast),
            ),
        ];
        let out = solo_table(&rows, TableOpts::default()).render(120, false);
        assert!(out.contains("cached, imprecise"), "{out}");
        assert!(out.contains("cached, too fast"), "{out}");
    }

    #[test]
    fn narrow_width_drops_note_samples_then_ci_before_truncating_ids() {
        let rows = [
            solo_row(
                meta("sort/quick/n=1000", &["sort"]),
                outcome(890.0, 885.0, 896.0, 60, Note::None),
            ),
            solo_row(
                meta("sort/insertion/n=1000", &["sort"]),
                outcome(1_234.0, 1_230.0, 1_239.0, 48, Note::Imprecise),
            ),
            solo_row(
                meta("plain_bench", &[]),
                cached_outcome(1_500_000.0, 1_400_000.0, 1_600_000.0, 30, Note::None),
            ),
        ];
        // 60 columns: the note column drops, everything else stays.
        let out = solo_table(&rows, TableOpts::default()).render(60, false);
        assert!(
            out.contains("samples"),
            "samples dropped before note:\n{out}"
        );
        assert!(
            !out.contains("imprecise") && !out.contains("cached"),
            "note column kept:\n{out}"
        );
        assert!(out.contains("├─ insertion/n=1000"), "id truncated:\n{out}");
        // 50 columns: samples drop too, ids still intact.
        let out = solo_table(&rows, TableOpts::default()).render(50, false);
        assert!(!out.contains("samples"), "samples kept:\n{out}");
        assert!(out.contains("├─ insertion/n=1000"), "id truncated:\n{out}");
        // 40 columns: the CI column drops next, ids still intact.
        let out = solo_table(&rows, TableOpts::default()).render(40, false);
        assert!(!out.contains("95% CI"), "CI column kept:\n{out}");
        assert!(out.contains("├─ insertion/n=1000"), "id truncated:\n{out}");
        assert!(out.contains("benchmark"), "id header truncated:\n{out}");
        for line in out.lines() {
            assert!(
                visible_width(line) <= 40,
                "line exceeds terminal width ({}): {line:?}",
                visible_width(line)
            );
        }
        // 30 columns: no droppable column is left, ids truncate last,
        // clamped to the budget — the rendered table never exceeds the
        // terminal even below the old 8-column id floor.
        let out = solo_table(&rows, TableOpts::default()).render(30, false);
        assert!(out.contains('…'), "id column not truncated:\n{out}");
        assert!(
            !out.contains("insertion/n=1000"),
            "id column not clamped to the budget:\n{out}"
        );
        for line in out.lines() {
            assert!(
                visible_width(line) <= 30,
                "line exceeds terminal width ({}): {line:?}",
                visible_width(line)
            );
        }
    }

    #[test]
    fn zero_pct_differs_from_a_measured_zero_ci() {
        // A zero percent effect leaves the baseline mean underivable
        // (n/a bracket); a degenerate but real interval over a nonzero
        // effect prints a measured zero. The two never share a shape.
        assert_eq!(delta_pct_ci(0.0, 0.0, (0.0, 0.0)), "[\u{b1}n/a]");
        assert_eq!(delta_pct_ci(5.0, 1.0, (5.0, 5.0)), "[\u{b1}0.00%]");
        // Non-finite half-widths stay n/a.
        assert_eq!(delta_pct_ci(1.0, 1.0, (f64::NAN, 1.0)), "[\u{b1}n/a]");
    }

    #[test]
    fn ci_header_matches_the_confidence_exactly() {
        // Fractional levels keep their digits: the header must agree
        // with the JSON document's `config.confidence`.
        assert_eq!(ci_header(0.95), "95% CI");
        assert_eq!(ci_header(0.925), "92.5% CI");
        assert_eq!(ci_header(0.80), "80% CI");
        assert_eq!(ci_header(0.995), "99.5% CI");
    }

    #[test]
    fn added_rows_carry_notes() {
        // One-sided added rows annotate like solo rows: the note column
        // appears when an added bench carries a note or a significant
        // share, and the row renders it.
        let mut shared = outcome(1_234.0, 1_230.0, 1_239.0, 48, Note::Imprecise);
        shared.clone_share = Some(0.624);
        let rows = [
            CompareRow::Added {
                meta: meta("sort/new", &["sort"]),
                outcome: shared,
            },
            CompareRow::Compared {
                meta: meta("sort/quick", &["sort"]),
                outcome: outcome(890.0, 885.0, 896.0, 60, Note::None),
                comparison: comparison(1.23, Verdict::Regressed, CompareMode::ReplayInterleave),
            },
        ];
        let out = compare_table(&rows, "abc123", TableOpts::default())
            .0
            .render(100, false);
        let added = out
            .lines()
            .find(|line| line.contains("new"))
            .expect("added row rendered");
        assert!(
            added.contains("imprecise clone 62%"),
            "added row must carry its notes: {added}"
        );
    }

    #[test]
    fn compare_marks_cross_session_and_verdicts() {
        let rows = [
            CompareRow::Compared {
                meta: meta("sort/quick", &["sort"]),
                outcome: outcome(890.0, 885.0, 896.0, 60, Note::None),
                comparison: comparison(1.23, Verdict::Regressed, CompareMode::ReplayInterleave),
            },
            CompareRow::Compared {
                meta: meta("sort/insertion", &["sort"]),
                outcome: outcome(1_234.0, 1_230.0, 1_239.0, 48, Note::None),
                comparison: comparison(-0.45, Verdict::Improved, CompareMode::LoadedCrossSession),
            },
        ];
        let (table, cross) = compare_table(&rows, "abc123", TableOpts::default());
        let out = table.render(100, false);
        let expected = "\
benchmark    │ time/iter  95% CI         │ Δ vs abc123    │ verdict   │ samples │ note
─────────────┼───────────────────────────┼────────────────┼───────────┼─────────┼───────────────
sort
├─ insertion │  1.234 µs  [1.230..1.239] │ -0.45% [±0.4%] │ improved  │      40 │ †cross-session
└─ quick     │    890 ns  [885..896]     │ +1.23% [±0.4%] │ regressed │      40 │";
        assert_eq!(out, expected);
        assert!(cross, "footer requested");
    }

    #[test]
    fn compare_on_80_columns_drops_note_and_keeps_ids() {
        let rows = [
            CompareRow::Compared {
                meta: meta("sort/quick", &["sort"]),
                outcome: outcome(890.0, 885.0, 896.0, 60, Note::None),
                comparison: comparison(1.23, Verdict::Regressed, CompareMode::ReplayInterleave),
            },
            CompareRow::Compared {
                meta: meta("sort/insertion", &["sort"]),
                outcome: outcome(1_234.0, 1_230.0, 1_239.0, 48, Note::None),
                comparison: comparison(-0.45, Verdict::Improved, CompareMode::LoadedCrossSession),
            },
        ];
        let (table, cross) = compare_table(&rows, "abc123", TableOpts::default());
        // Content width is 97 with the note column: at 80 the note column
        // drops instead of the id header collapsing to `benchma…`.
        let out = table.render(80, false);
        assert!(out.contains("benchmark"), "id header truncated:\n{out}");
        assert!(out.contains("└─ quick"), "id truncated:\n{out}");
        assert!(
            out.contains("samples"),
            "samples dropped before note:\n{out}"
        );
        assert!(!out.contains("†cross-session"), "note column kept:\n{out}");
        for line in out.lines() {
            assert!(
                visible_width(line) <= 80,
                "line exceeds terminal width ({}): {line:?}",
                visible_width(line)
            );
        }
        assert!(cross, "footer still fires without the note column");
    }

    #[test]
    fn added_and_removed_rows_render() {
        let rows = [
            CompareRow::Added {
                meta: meta("fresh_bench", &[]),
                outcome: outcome(2_000.0, 1_900.0, 2_100.0, 12, Note::None),
            },
            CompareRow::Removed("sort/gone".to_owned()),
            CompareRow::Compared {
                meta: meta("sort/quick", &["sort"]),
                outcome: outcome(890.0, 885.0, 896.0, 60, Note::None),
                comparison: comparison(0.0, Verdict::Unchanged, CompareMode::ReplayInterleave),
            },
        ];
        let (table, cross) = compare_table(&rows, "ab12", TableOpts::default());
        let out = table.render(100, false);
        let expected = "\
benchmark   │ time/iter  95% CI     │ Δ vs ab12     │ verdict   │ samples
────────────┼───────────────────────┼───────────────┼───────────┼────────
fresh_bench │      2 µs  [1.9..2.1] │      —        │ added     │      12
sort/gone   │         —             │      —        │ removed   │       —
sort
└─ quick    │    890 ns  [885..896] │ +0.00% [±n/a] │ unchanged │      40";
        assert_eq!(out, expected);
        assert!(!cross, "no cross-session rows");
        let gone = out
            .lines()
            .find(|line| line.contains("sort/gone"))
            .expect("removed row rendered");
        assert_eq!(gone.matches('—').count(), 3, "{gone}");
    }

    #[test]
    fn ab_table_renders_ratio_and_verdict() {
        let ab = |pct: f64, verdict: Verdict| AbOutcome {
            id: String::new(),
            candidate: String::new(),
            baseline: String::new(),
            cand_iters: 10,
            base_iters: 8,
            cand_mean: 410_000.0,
            cand_ci: (405_000.0, 416_000.0),
            diff_mean: pct,
            pct,
            ci: (pct - 0.4, pct + 0.4),
            confidence: 0.95,
            verdict,
            inconclusive_reason: None,
            confirmation: None,
            layout_copies: None,
            copy_pcts: None,
            copy_pairs: None,
            pairs: 24,
            cand_samples: Vec::new(),
            base_samples: Vec::new(),
            kernel_share: None,
        };
        let rows = [
            (
                meta("sort/pdq_vs_insertion", &["sort"]),
                ab(-89.5, Verdict::Improved),
            ),
            (
                meta("hash/fnv_vs_fx", &["hash"]),
                ab(1.23, Verdict::Regressed),
            ),
        ];
        let out = ab_table(&rows).render(100, false);
        let expected = "\
benchmark           │ time/iter  95% CI     │ Δ vs baseline   │ verdict   │ pairs
────────────────────┼───────────────────────┼─────────────────┼───────────┼──────
hash
└─ fnv_vs_fx        │    410 µs  [405..416] │  +1.23% [±0.4%] │ regressed │    24
sort
└─ pdq_vs_insertion │    410 µs  [405..416] │ -89.50% [±0.4%] │ improved  │    24";
        assert_eq!(out, expected);
    }

    #[test]
    fn report_footnotes_explain_verdict_annotations() {
        // report_ab appends one dim explanation line per annotation
        // present; clean tables carry no footer block.
        let mut downgraded = ab_table_rows(2.0, Verdict::Inconclusive);
        downgraded.1.inconclusive_reason = Some(InconclusiveReason::Unconfirmed);
        downgraded.1.layout_copies = Some(4);
        downgraded.1.copy_pcts = Some(vec![10.0, 12.0, -89.5, 8.0]);
        let mut failed = ab_table_rows(1.2, Verdict::Regressed);
        failed.1.confirmation = Some(Confirmation::Failed {
            reason: "worker crashed".to_owned(),
            draws: Vec::new(),
        });
        let mut out = Vec::new();
        report_ab(
            &mut out,
            &[downgraded, failed],
            TableOpts::default(),
            ColorMode::Never,
        )
        .expect("render");
        let text = String::from_utf8(out).expect("utf-8");
        assert!(
            text.contains("inconclusive (unconfirmed): the confirmation re-measurement disagreed"),
            "{text}"
        );
        assert!(
            text.contains("(confirm failed): the confirmation re-measurement could not run"),
            "{text}"
        );
        assert!(
            text.contains("copies range: per-copy deltas across the duplicated arm copies"),
            "{text}"
        );

        let clean = ab_table_rows(1.2, Verdict::Regressed);
        let mut out = Vec::new();
        report_ab(&mut out, &[clean], TableOpts::default(), ColorMode::Never).expect("render");
        let text = String::from_utf8(out).expect("utf-8");
        assert!(
            !text.contains(':') || !text.lines().any(|l| l.starts_with("inconclusive (")),
            "no footer block: {text}"
        );
    }

    #[test]
    fn compare_report_footnotes_cover_cap_and_cross_session() {
        // report_compare prints the cap explanation and keeps the
        // cross-session footer in the same dim block.
        let mut cap = comparison(0.0, Verdict::Inconclusive, CompareMode::ReplayInterleave);
        cap.inconclusive_reason = Some(InconclusiveReason::Cap);
        let rows = vec![CompareRow::Compared {
            meta: meta("sort/cap", &["sort"]),
            outcome: outcome(890.0, 885.0, 896.0, 60, Note::None),
            comparison: cap,
        }];
        let mut out = Vec::new();
        report_compare(
            &mut out,
            &rows,
            "abc123",
            TableOpts::default(),
            ColorMode::Never,
        )
        .expect("render");
        let text = String::from_utf8(out).expect("utf-8");
        assert!(
            text.contains("inconclusive (cap): sampling hit the --max-time cap"),
            "{text}"
        );

        let mut cross = comparison(-40.0, Verdict::Improved, CompareMode::LoadedCrossSession);
        let rows = vec![CompareRow::Compared {
            meta: meta("sort/cross", &["sort"]),
            outcome: outcome(890.0, 885.0, 896.0, 60, Note::None),
            comparison: {
                cross.inconclusive_reason = None;
                cross
            },
        }];
        let mut out = Vec::new();
        report_compare(
            &mut out,
            &rows,
            "abc123",
            TableOpts::default(),
            ColorMode::Never,
        )
        .expect("render");
        let text = String::from_utf8(out).expect("utf-8");
        assert!(
            text.contains("†cross-session: the baseline binary is not cached"),
            "{text}"
        );

        // A baseline measured under a different config gets its own row
        // marker and footnote in the same dim block.
        let mut mixed = comparison(1.0, Verdict::Regressed, CompareMode::ReplayInterleave);
        mixed.baseline_config_differs = true;
        let rows = vec![CompareRow::Compared {
            meta: meta("sort/mixed", &["sort"]),
            outcome: outcome(890.0, 885.0, 896.0, 60, Note::None),
            comparison: mixed,
        }];
        let mut out = Vec::new();
        report_compare(
            &mut out,
            &rows,
            "abc123",
            TableOpts::default(),
            ColorMode::Never,
        )
        .expect("render");
        let text = String::from_utf8(out).expect("utf-8");
        assert!(
            text.contains(
                "baseline config differs: the baseline run measured under different knobs"
            ),
            "{text}"
        );
    }

    #[test]
    fn compare_annotates_baseline_config_mismatch_in_the_note_column() {
        // The note column appears for a config-mismatched pair and names
        // the mismatch, composed with the cross-session marker when
        // both apply.
        let mut mixed = comparison(1.23, Verdict::Regressed, CompareMode::ReplayInterleave);
        mixed.baseline_config_differs = true;
        let mut mixed_cross = comparison(-0.45, Verdict::Improved, CompareMode::LoadedCrossSession);
        mixed_cross.baseline_config_differs = true;
        let rows = [
            CompareRow::Compared {
                meta: meta("sort/quick", &["sort"]),
                outcome: outcome(890.0, 885.0, 896.0, 60, Note::None),
                comparison: mixed,
            },
            CompareRow::Compared {
                meta: meta("sort/insertion", &["sort"]),
                outcome: outcome(1_234.0, 1_230.0, 1_239.0, 48, Note::None),
                comparison: mixed_cross,
            },
        ];
        let out = compare_table(&rows, "abc123", TableOpts::default())
            .0
            .render(130, false);
        assert!(out.contains("baseline config differs"), "{out}");
        assert!(
            out.contains("†cross-session baseline config differs"),
            "{out}"
        );
        // A clean table keeps the note column out entirely.
        let rows = [CompareRow::Compared {
            meta: meta("sort/quick", &["sort"]),
            outcome: outcome(890.0, 885.0, 896.0, 60, Note::None),
            comparison: comparison(1.23, Verdict::Regressed, CompareMode::ReplayInterleave),
        }];
        let out = compare_table(&rows, "abc123", TableOpts::default())
            .0
            .render(130, false);
        assert!(!out.contains("baseline config differs"), "{out}");
        assert!(!out.contains("note"), "{out}");
    }

    #[test]
    fn verdicts_distinguish_inconclusive_reasons_and_failed_confirmations() {
        let mut cap = comparison(0.0, Verdict::Inconclusive, CompareMode::ReplayInterleave);
        cap.inconclusive_reason = Some(InconclusiveReason::Cap);
        let mut downgraded = comparison(2.0, Verdict::Inconclusive, CompareMode::ReplayInterleave);
        downgraded.inconclusive_reason = Some(InconclusiveReason::Unconfirmed);
        downgraded.confirmation = Some(Confirmation::Unconfirmed {
            second_verdict: Verdict::Unchanged,
            second_pct: 0.1,
            second_ci: (0.0, 0.2),
            draws: Vec::new(),
        });
        let mut failed = comparison(1.0, Verdict::Regressed, CompareMode::ReplayInterleave);
        failed.confirmation = Some(Confirmation::Failed {
            reason: "spawn failed".to_owned(),
            draws: Vec::new(),
        });
        let rows = [
            CompareRow::Compared {
                meta: meta("sort/cap", &["sort"]),
                outcome: outcome(890.0, 885.0, 896.0, 60, Note::None),
                comparison: cap,
            },
            CompareRow::Compared {
                meta: meta("sort/downgraded", &["sort"]),
                outcome: outcome(890.0, 885.0, 896.0, 60, Note::None),
                comparison: downgraded,
            },
            CompareRow::Compared {
                meta: meta("sort/failed", &["sort"]),
                outcome: outcome(890.0, 885.0, 896.0, 60, Note::None),
                comparison: failed,
            },
            CompareRow::Compared {
                meta: meta("sort/clean", &["sort"]),
                outcome: outcome(890.0, 885.0, 896.0, 60, Note::None),
                comparison: comparison(1.0, Verdict::Regressed, CompareMode::ReplayInterleave),
            },
        ];
        let (table, cross) = compare_table(&rows, "abc123", TableOpts::default());
        assert!(!cross, "no cross-session rows");
        let out = table.render(140, false);
        assert!(out.contains("inconclusive (cap)"), "{out}");
        assert!(out.contains("inconclusive (unconfirmed)"), "{out}");
        assert!(out.contains("regressed (confirm failed)"), "{out}");
        // A confirmed change verdict and an unattributed inconclusive
        // stay clean.
        let clean = out
            .lines()
            .find(|line| line.contains("clean"))
            .expect("row rendered");
        assert!(
            clean.contains("regressed") && !clean.contains('(',),
            "confirmed row stays clean: {clean}"
        );
        assert!(
            !out.contains("│ inconclusive │"),
            "plain inconclusive only without a recorded reason:\n{out}"
        );

        // The A/B table carries the same annotations.
        let mut pair = ab_table_rows(-89.5, Verdict::Inconclusive);
        pair.1.inconclusive_reason = Some(InconclusiveReason::Unconfirmed);
        pair.1.confirmation = Some(Confirmation::Unconfirmed {
            second_verdict: Verdict::Unchanged,
            second_pct: 0.0,
            second_ci: (0.0, 0.0),
            draws: Vec::new(),
        });
        let mut confirmed = ab_table_rows(1.2, Verdict::Regressed);
        confirmed.1.confirmation = Some(Confirmation::Confirmed {
            second_pct: 1.1,
            second_ci: (1.0, 1.2),
            draws: Vec::new(),
        });
        let out = ab_table(&[pair, confirmed]).render(140, false);
        assert!(out.contains("inconclusive (unconfirmed)"), "{out}");
        let clean = out
            .lines()
            .find(|line| line.contains("regressed"))
            .expect("row rendered");
        assert!(!clean.contains('('), "confirmed pair stays clean: {clean}");

        // The cost-adaptive skip is its own annotation on the pair table:
        // the change verdict stands, marked, with a footnote naming the
        // knob that forces the confirmation back on.
        let mut skipped = ab_table_rows(-89.5, Verdict::Improved);
        skipped.1.confirmation = Some(Confirmation::SkippedForCost);
        let out = ab_table(&[skipped.clone()]).render(140, false);
        assert!(out.contains("improved (confirm skipped)"), "{out}");
        let notes = verdict_footnotes(
            std::iter::once((
                skipped.1.verdict,
                skipped.1.inconclusive_reason,
                skipped.1.confirmation.as_ref(),
            )),
            false,
        );
        assert!(
            notes.iter().any(|(annotation, explanation)| {
                *annotation == "(confirm skipped)"
                    && explanation.contains("--confirm-draws 1 to force one")
            }),
            "the footnote names the forcing knob: {notes:?}"
        );

        // The in-process grade is its own annotation, distinct from a
        // plain confirmation: a change verdict settled without a
        // fresh-process draw stays marked, and a downgraded record
        // carries the stop reason beside the grade.
        let mut confirmed_local = ab_table_rows(-89.5, Verdict::Improved);
        confirmed_local.1.confirmation = Some(Confirmation::ConfirmedInProcess {
            second_pct: -88.0,
            second_ci: (-89.0, -87.0),
            draws: Vec::new(),
        });
        let out = ab_table(&[confirmed_local.clone()]).render(140, false);
        assert!(out.contains("improved (confirm in-process)"), "{out}");
        let notes = verdict_footnotes(
            std::iter::once((
                confirmed_local.1.verdict,
                confirmed_local.1.inconclusive_reason,
                confirmed_local.1.confirmation.as_ref(),
            )),
            false,
        );
        assert!(
            notes.iter().any(
                |(annotation, explanation)| *annotation == "(confirm in-process)"
                    && explanation.contains("without the fresh-process placement draw")
            ),
            "the footnote names the grade: {notes:?}"
        );
        let mut downgraded_local = ab_table_rows(2.0, Verdict::Inconclusive);
        downgraded_local.1.inconclusive_reason = Some(InconclusiveReason::Unconfirmed);
        downgraded_local.1.confirmation = Some(Confirmation::UnconfirmedInProcess {
            second_verdict: Verdict::Unchanged,
            second_pct: 0.0,
            second_ci: (0.0, 0.0),
            draws: Vec::new(),
        });
        let out = ab_table(&[downgraded_local]).render(140, false);
        assert!(
            out.contains("inconclusive (unconfirmed) (confirm in-process)"),
            "{out}"
        );
    }

    /// One A/B table row from raw outcome fields.
    fn ab_table_rows(pct: f64, verdict: Verdict) -> (BenchMeta, AbOutcome) {
        (meta("sort/pdq_vs_insertion", &["sort"]), AbOutcome {
            id: String::new(),
            candidate: String::new(),
            baseline: String::new(),
            cand_iters: 10,
            base_iters: 8,
            cand_mean: 410_000.0,
            cand_ci: (405_000.0, 416_000.0),
            diff_mean: pct,
            pct,
            ci: (pct - 0.4, pct + 0.4),
            confidence: 0.95,
            verdict,
            inconclusive_reason: None,
            confirmation: None,
            layout_copies: None,
            copy_pcts: None,
            copy_pairs: None,
            pairs: 24,
            cand_samples: Vec::new(),
            base_samples: Vec::new(),
            kernel_share: None,
        })
    }

    #[test]
    fn ab_table_notes_copy_disagreement() {
        // A duplicated pair whose per-copy effects exceed the magnitude
        // tolerance appends the copy range to the delta cell as a
        // layout-sensitivity hint; agreeing copies and unduplicated
        // pairs stay clean. The note is display-only: the verdict rests
        // on the random-effects interval over the copy means.
        let mut downgraded = ab_table_rows(-40.0, Verdict::Inconclusive);
        downgraded.1.inconclusive_reason = Some(InconclusiveReason::Placement);
        downgraded.1.layout_copies = Some(4);
        downgraded.1.copy_pcts = Some(vec![10.0, 12.0, -89.5, 8.0]);
        let mut agreeing = ab_table_rows(-89.5, Verdict::Improved);
        agreeing.1.layout_copies = Some(4);
        agreeing.1.copy_pcts = Some(vec![-89.0, -92.0, -88.0, -90.0]);
        let plain = ab_table_rows(1.2, Verdict::Regressed);
        let out = ab_table(&[downgraded, agreeing, plain]).render(160, false);
        assert!(out.contains("inconclusive (placement)"), "{out}");
        assert!(out.contains("copies -89.50%..+12.00%"), "{out}");
        let clean = out
            .lines()
            .find(|line| line.contains("improved"))
            .expect("row rendered");
        assert!(
            !clean.contains("copies"),
            "agreeing copies stay clean: {clean}"
        );
        let untouched = out
            .lines()
            .find(|line| line.contains("regressed"))
            .expect("row rendered");
        assert!(
            !untouched.contains("copies"),
            "plain pairs stay clean: {untouched}"
        );
    }

    #[test]
    fn halves_ratio_annotates_only_when_significant() {
        // A run that slowed past the threshold annotates `drift +N%`, a
        // warm-up gap annotates `drift -N%`, a steady or slightly
        // moving run stays clean, and the annotation composes with the
        // share notes.
        let mut slowed = outcome(890.0, 885.0, 896.0, 60, Note::None);
        slowed.halves_ratio = Some(1.12);
        let mut warmed = outcome(1_500.000_000, 1_400_000.0, 1_600_000.0, 48, Note::None);
        warmed.halves_ratio = Some(0.88);
        let mut boundary = outcome(1_234.0, 1_230.0, 1_239.0, 48, Note::Imprecise);
        boundary.halves_ratio = Some(1.10);
        let mut steady = outcome(890.0, 885.0, 896.0, 60, Note::None);
        steady.halves_ratio = Some(1.02);
        let rows = [
            solo_row(meta("drift/slowed", &["drift"]), slowed),
            solo_row(meta("drift/warmed", &["drift"]), warmed),
            solo_row(meta("drift/boundary", &["drift"]), boundary),
            solo_row(meta("drift/steady", &["drift"]), steady),
        ];
        let out = solo_table(&rows, TableOpts::default()).render(120, false);
        assert!(out.contains("drift +12%"), "{out}");
        assert!(out.contains("drift -12%"), "{out}");
        assert!(out.contains("imprecise drift +10%"), "{out}");
        let steady_line = out
            .lines()
            .find(|line| line.contains("steady"))
            .expect("row rendered");
        assert!(!steady_line.contains("drift"), "{steady_line}");
    }

    #[test]
    fn share_threshold_knob_shapes_the_annotation_band() {
        // A share below the default band stays JSON-only; a run asking
        // for a finer band sees it in the note column.
        let mut cheap = outcome(1_500_000.0, 1_400_000.0, 1_600_000.0, 48, Note::None);
        cheap.clone_share = Some(0.03);
        cheap.kernel_share = Some(0.02);
        let rows = [solo_row(meta("setup/cheap", &["setup"]), cheap)];
        let out = solo_table(&rows, TableOpts::default()).render(120, false);
        assert!(!out.contains("clone") && !out.contains("kernel"), "{out}");
        let opts = TableOpts {
            share_threshold: 0.0,
            ..TableOpts::default()
        };
        let out = solo_table(&rows, opts).render(120, false);
        assert!(out.contains("clone 3%"), "{out}");
        assert!(out.contains("kernel 2%"), "{out}");
    }

    #[test]
    fn clone_share_annotates_only_when_significant() {
        // A clone-dominated row annotates; a cheap clone below the
        // threshold and a plain bench stay clean, and the annotation
        // composes with a provenance note.
        let mut heavy = cached_outcome(300_000.0, 290_000.0, 310_000.0, 60, Note::None);
        heavy.clone_share = Some(0.97);
        let mut cheap = outcome(1_500_000.0, 1_400_000.0, 1_600_000.0, 48, Note::None);
        cheap.clone_share = Some(0.03);
        let mut boundary = outcome(890.0, 885.0, 896.0, 60, Note::None);
        boundary.clone_share = Some(0.05);
        let rows = [
            solo_row(meta("setup/heavy", &["setup"]), heavy),
            solo_row(meta("setup/cheap", &["setup"]), cheap),
            solo_row(
                meta("plain", &[]),
                outcome(890.0, 885.0, 896.0, 60, Note::None),
            ),
            solo_row(meta("edge/boundary", &["edge"]), boundary),
        ];
        let out = solo_table(&rows, TableOpts::default()).render(120, false);
        let expected = "\
benchmark   │ time/iter  95% CI     │ samples │ note
────────────┼───────────────────────┼─────────┼─────────────────
plain       │    890 ns  [885..896] │      60 │
edge
└─ boundary │    890 ns  [885..896] │      60 │ clone 5%
setup
├─ cheap    │    1.5 ms  [1.4..1.6] │      48 │
└─ heavy    │    300 µs  [290..310] │      60 │ cached clone 97%";
        assert_eq!(out, expected);
    }

    #[test]
    fn kernel_share_annotates_only_when_significant() {
        // A syscall-heavy row annotates `kernel N%`; a small kernel
        // fraction and a plain bench stay clean; the annotation composes
        // with the clone share and a provenance note.
        let mut heavy = cached_outcome(300_000.0, 290_000.0, 310_000.0, 60, Note::None);
        heavy.kernel_share = Some(0.31);
        heavy.clone_share = Some(0.97);
        let mut light = outcome(1_500_000.0, 1_400_000.0, 1_600_000.0, 48, Note::None);
        light.kernel_share = Some(0.02);
        let mut boundary = outcome(890.0, 885.0, 896.0, 60, Note::None);
        boundary.kernel_share = Some(0.05);
        let rows = [
            solo_row(meta("heavy", &["setup"]), heavy),
            solo_row(meta("light", &["setup"]), light),
            solo_row(meta("boundary", &["edge"]), boundary),
        ];
        let out = solo_table(&rows, TableOpts::default()).render(120, false);
        let expected = "\
benchmark   │ time/iter  95% CI     │ samples │ note
────────────┼───────────────────────┼─────────┼────────────────────────────
edge
└─ boundary │    890 ns  [885..896] │      60 │ kernel 5%
setup
├─ heavy    │    300 µs  [290..310] │      60 │ cached clone 97% kernel 31%
└─ light    │    1.5 ms  [1.4..1.6] │      48 │";
        assert_eq!(out, expected);
    }

    #[test]
    fn insignificant_clone_share_keeps_note_column_hidden() {
        // The share is recorded but below the annotation threshold, so
        // the note column stays hidden exactly as before.
        let mut shared = outcome(1_500_000.0, 1_400_000.0, 1_600_000.0, 48, Note::None);
        shared.clone_share = Some(0.04);
        let rows = [solo_row(meta("setup/cheap", &["setup"]), shared)];
        let out = solo_table(&rows, TableOpts::default()).render(100, false);
        assert!(!out.contains("note"), "note column visible:\n{out}");
        assert!(!out.contains("clone"), "annotation below threshold:\n{out}");
    }

    #[test]
    fn compare_note_composes_cross_session_and_clone_share() {
        let mut shared = outcome(1_234.0, 1_230.0, 1_239.0, 48, Note::Imprecise);
        shared.clone_share = Some(0.624);
        let rows = [
            CompareRow::Compared {
                meta: meta("sort/insertion", &["sort"]),
                outcome: shared,
                comparison: comparison(-0.45, Verdict::Improved, CompareMode::LoadedCrossSession),
            },
            CompareRow::Compared {
                meta: meta("sort/quick", &["sort"]),
                outcome: outcome(890.0, 885.0, 896.0, 60, Note::None),
                comparison: comparison(1.23, Verdict::Regressed, CompareMode::ReplayInterleave),
            },
        ];
        let (table, cross) = compare_table(&rows, "abc123", TableOpts::default());
        let out = table.render(140, false);
        let insertion = out
            .lines()
            .find(|line| line.contains("insertion"))
            .expect("row rendered");
        assert!(
            insertion.contains("imprecise clone 62% †cross-session"),
            "{out}"
        );
        assert!(cross, "footer requested");
    }

    #[test]
    fn wide_columns_render_min_median_and_trimmed_share() {
        // --wide adds min/median/trimmed% after the CI; the trimmed share
        // is percent of the raw sample count the Tukey trim removed.
        let mut spread = outcome(890.0, 885.0, 896.0, 60, Note::None);
        spread.estimate.min = 880.0;
        spread.estimate.median = 891.5;
        spread.estimate.trimmed = 6;
        let rows = [
            solo_row(meta("sort/quick", &["sort"]), spread),
            solo_row(
                meta("plain", &[]),
                outcome(1_500_000.0, 1_400_000.0, 1_600_000.0, 30, Note::None),
            ),
        ];
        let out = solo_table(&rows, TableOpts {
            wide: true,
            ..TableOpts::default()
        })
        .render(120, false);
        assert!(out.contains("min") && out.contains("median"), "{out}");
        assert!(out.contains("trimmed%"), "{out}");
        assert!(out.contains("880 ns") && out.contains("892 ns"), "{out}");
        assert!(out.contains("10%"), "6 of 60 samples trimmed: {out}");
        // Without the flag the columns stay absent.
        let out = solo_table(&rows, TableOpts::default()).render(120, false);
        assert!(!out.contains("trimmed%"), "{out}");
    }

    #[test]
    fn compare_wide_columns_cover_all_row_kinds() {
        // Compared and added rows carry their estimates; removed rows
        // have no candidate measurement and dash the wide columns.
        let rows = vec![
            CompareRow::Compared {
                meta: meta("sort/quick", &["sort"]),
                outcome: outcome(890.0, 885.0, 896.0, 60, Note::None),
                comparison: comparison(1.23, Verdict::Regressed, CompareMode::ReplayInterleave),
            },
            CompareRow::Added {
                meta: meta("fresh_bench", &[]),
                outcome: outcome(2_000.0, 1_900.0, 2_100.0, 12, Note::None),
            },
            CompareRow::Removed("sort/gone".to_owned()),
        ];
        let out = compare_table(&rows, "ab12", TableOpts {
            wide: true,
            ..TableOpts::default()
        })
        .0
        .render(160, false);
        assert!(out.contains("trimmed%"), "{out}");
        let gone = out
            .lines()
            .find(|line| line.contains("sort/gone"))
            .expect("removed row rendered");
        // time, the three wide columns, delta, samples dash; the CI cell
        // stays empty.
        assert_eq!(gone.matches('—').count(), 6, "{gone}");
        // A compared row renders its spread instead of dashes.
        let quick = out
            .lines()
            .find(|line| line.contains("quick"))
            .expect("compared row rendered");
        assert!(quick.contains("890 ns"), "{quick}");
    }

    #[test]
    fn dropped_columns_are_reported_for_the_notice() {
        // At 40 columns the width policy sheds note, samples, and
        // throughput; render_with_drops names them in table order for
        // the stderr notice.
        let rows = [
            solo_row(
                meta_tp("hash/sha256", &["hash"], Throughput::Bytes(65_536)),
                outcome(100_000.0, 99_000.0, 101_000.0, 20, Note::Imprecise),
            ),
            solo_row(
                meta("plain", &[]),
                outcome(1_500_000.0, 1_400_000.0, 1_600_000.0, 30, Note::None),
            ),
        ];
        let (_, dropped) = solo_table(&rows, TableOpts::default()).render_with_drops(40, false);
        assert_eq!(dropped, vec![
            "throughput".to_owned(),
            "samples".to_owned(),
            "note".to_owned()
        ]);
        assert_eq!(
            drop_notice(80, &["throughput".to_owned(), "samples".to_owned()]),
            "note: table narrowed to 80 columns; dropped: throughput, samples"
        );
    }

    #[test]
    fn list_renders_a_grouped_tree() {
        let entries = [
            meta("sort/quick/n=1000", &["sort"]),
            meta("sort/insertion/n=10", &["sort"]),
            meta("bench_top", &[]),
        ];
        let mut buf = Vec::new();
        report_list(&mut buf, &entries, ColorMode::Auto).expect("test precondition");
        let text = String::from_utf8(buf).expect("test precondition");
        let expected = "\
bench_top
sort
├─ insertion/n=10
└─ quick/n=1000
";
        assert_eq!(text, expected);
    }

    #[test]
    fn list_appends_declared_tags() {
        // Benches with tags list ` [a, b]` after the id; tag-less lines
        // keep the exact old shape.
        let mut tagged = meta("sort/quick", &["sort"]);
        tagged.tags = vec!["core".to_owned(), "slow".to_owned()];
        let entries = [meta("plain", &[]), tagged];
        let mut buf = Vec::new();
        report_list(&mut buf, &entries, ColorMode::Auto).expect("test precondition");
        let text = String::from_utf8(buf).expect("test precondition");
        let expected = "\
plain
sort
└─ quick [core, slow]
";
        assert_eq!(text, expected);
    }

    #[test]
    fn color_mode_resolution() {
        use ColorMode::{Always, Auto, Never};
        assert!(resolve_color_with(Always, false, true, false));
        assert!(!resolve_color_with(Never, true, false, true));
        assert!(resolve_color_with(Auto, false, false, true), "force wins");
        assert!(
            !resolve_color_with(Auto, true, true, false),
            "NO_COLOR wins"
        );
        assert!(resolve_color_with(Auto, true, false, false));
        assert!(!resolve_color_with(Auto, false, false, false));
    }

    #[test]
    fn solo_renders_throughput_column_when_present() {
        // Column coverage (finding 6): a row with a wide-enough rate CI
        // shows the bracket, a tight CI prints the point rate, an entry
        // without throughput and a `too_fast` entry show the dimmed dash.
        let rows = [
            solo_row(
                meta_tp("hash/sha256", &["hash"], Throughput::Bytes(65_536)),
                outcome(100_000.0, 99_000.0, 101_000.0, 20, Note::None),
            ),
            solo_row(
                meta_tp("hash/elems", &["hash"], Throughput::Elements(1_000)),
                outcome(10_000.0, 9_990.0, 10_010.0, 20, Note::None),
            ),
            solo_row(
                meta_tp("hash/tiny", &["hash"], Throughput::Bytes(100)),
                outcome(0.0, 0.0, 0.0, 4, Note::TooFast),
            ),
            solo_row(
                meta("plain", &[]),
                outcome(890.0, 885.0, 896.0, 60, Note::None),
            ),
        ];
        let out = solo_table(&rows, TableOpts::default()).render(120, false);
        let expected = "\
benchmark │ time/iter  95% CI        │               throughput │ samples │ note\n──────────┼──────────────────────────┼──────────────────────────┼─────────┼─────────\nplain     │    890 ns  [885..896]    │                        — │      60 │\nhash\n├─ elems  │     10 µs  [9.99..10.01] │              100 Melem/s │      20 │\n├─ sha256 │    100 µs  [99..101]     │ 625 MiB/s [618.8..631.3] │      20 │\n└─ tiny   │      0 ns  [0..0]        │                        — │       4 │ too fast";
        assert_eq!(out, expected);
    }

    #[test]
    fn compare_table_renders_throughput_column_when_present() {
        let rows = [
            CompareRow::Compared {
                meta: meta_tp("sort/quick", &["sort"], Throughput::Bytes(65_536)),
                outcome: outcome(100_000.0, 99_000.0, 101_000.0, 60, Note::None),
                comparison: comparison(1.23, Verdict::Regressed, CompareMode::ReplayInterleave),
            },
            CompareRow::Added {
                meta: meta("sort/insertion", &["sort"]),
                outcome: outcome(1_234.0, 1_230.0, 1_239.0, 48, Note::None),
            },
            CompareRow::Removed("sort/gone".to_owned()),
        ];
        let (table, cross) = compare_table(&rows, "ab12", TableOpts::default());
        assert!(!cross, "no cross-session rows");
        let out = table.render(140, false);
        assert!(
            out.contains("625 MiB/s [618.8..631.3]"),
            "rate with bracket rendered: {out}"
        );
        // Entries without throughput and one-sided rows show the dash.
        let insertion = out
            .lines()
            .find(|line| line.contains("insertion"))
            .expect("added row");
        assert!(insertion.contains('—'), "{insertion}");
        let gone = out
            .lines()
            .find(|line| line.contains("sort/gone"))
            .expect("removed row");
        assert!(gone.contains('—'), "{gone}");
    }

    #[test]
    fn ab_table_renders_throughput_column_when_present() {
        let (meta, mut outcome) = ab_table_rows(1.23, Verdict::Regressed);
        let meta = meta_tp(&meta.id, &["sort"], Throughput::Bytes(65_536));
        outcome.cand_mean = 100_000.0;
        outcome.cand_ci = (99_000.0, 101_000.0);
        let rows = [(meta, outcome)];
        let out = ab_table(&rows).render(140, false);
        assert!(
            out.contains("625 MiB/s [618.8..631.3]"),
            "candidate-arm rate with bracket rendered: {out}"
        );
    }

    #[test]
    fn error_report_is_one_line() {
        let mut buf = Vec::new();
        report_error(
            &mut buf,
            &Error::Usage("bad flag".to_owned()),
            ColorMode::Auto,
        )
        .expect("test precondition");
        assert_eq!(
            String::from_utf8(buf).expect("test precondition"),
            "error: usage error: bad flag (see --help)\n"
        );
    }
}
