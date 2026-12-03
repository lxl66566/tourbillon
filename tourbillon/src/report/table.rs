//! Hand-rolled open-grid ANSI table on `unicode-width`.
//!
//! All padding, alignment, and truncation is computed on uncolored text;
//! ANSI styles are applied around each span after layout math so escape
//! codes never affect column widths. Long names truncate with `…`, never
//! wrapping across lines.
//!
//! Layout: no outer box and no per-row horizontal dividers — a single
//! light rule (`─┼─`) separates the header from the body, and light
//! verticals (`│`) separate column groups while paired sub-columns use a
//! two-space gap (`  `). Group headings span the row without empty pipe
//! cells. Every box-drawing glyph comes from the single U+2500 light
//! group so monospaced fonts align consistently. Columns size to their
//! content; under width pressure the table sheds width in value order:
//! droppable columns (`Drop`) are removed whole, rightmost first (wire
//! droppable columns so value decreases rightward), then droppable spans
//! (`Span::droppable`: annotations a footnote already explains) shorten,
//! and only then does the id column truncate with `…`, clamped to the
//! remaining budget so the rendered width never exceeds the terminal —
//! the id is the only row-identifying data, so every other loss comes
//! first.

use super::format::visible_width;

/// Cell alignment within its column.
#[derive(Clone, Copy, Debug)]
pub(super) enum Align {
    Left,
    Right,
}

/// Separator placed before a column (ignored for column 0).
#[derive(Clone, Copy, Debug)]
pub(super) enum Sep {
    /// Column group divider: ` │ ` in rows, `─┼─` in the header rule.
    Rule,
    /// Paired sub-column gap: `  ` in rows, `──` in the header rule.
    Gap,
}

/// ANSI style applied to a span of text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Style {
    Bold,
    Dim,
    Green,
    Red,
    Yellow,
}

impl Style {
    fn code(self) -> &'static str {
        match self {
            Style::Bold => "\x1b[1m",
            Style::Dim => "\x1b[2m",
            Style::Green => "\x1b[32m",
            Style::Red => "\x1b[31m",
            Style::Yellow => "\x1b[33m",
        }
    }
}

const RESET: &str = "\x1b[0m";

/// Width-pressure policy. When the content-sized table exceeds the
/// terminal, `Drop` columns are removed whole, rightmost first, while
/// even the full id column cannot fit; `Keep` columns never drop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Squeeze {
    Keep,
    Drop,
}

/// Column specification: header label, default alignment, leading
/// separator, and width-pressure policy.
#[derive(Clone, Debug)]
pub(super) struct Column {
    header: String,
    align: Align,
    sep: Sep,
    squeeze: Squeeze,
}

impl Column {
    pub(super) fn new(header: impl Into<String>, align: Align, sep: Sep, squeeze: Squeeze) -> Self {
        Self {
            header: header.into(),
            align,
            sep,
            squeeze,
        }
    }
}

/// One uncolored text fragment with an optional ANSI style.
#[derive(Clone, Debug)]
pub(super) struct Span {
    text: String,
    style: Option<Style>,
    /// Dropped from the cell under width pressure, after droppable
    /// columns are gone: annotation text a footnote already explains,
    /// cheaper to lose than any column of data.
    droppable: bool,
}

impl Span {
    fn new(text: impl Into<String>, style: Option<Style>) -> Self {
        Self {
            text: text.into(),
            style,
            droppable: false,
        }
    }

    pub(super) fn plain(text: impl Into<String>) -> Self {
        Self::new(text, None)
    }

    pub(super) fn styled(text: impl Into<String>, style: Style) -> Self {
        Self::new(text, Some(style))
    }

    pub(super) fn opt(text: impl Into<String>, style: Option<Style>) -> Self {
        Self::new(text, style)
    }

    pub(super) fn droppable(text: impl Into<String>, style: Option<Style>) -> Self {
        Self {
            droppable: true,
            ..Self::new(text, style)
        }
    }
}

/// One table cell: styled spans plus alignment within its column.
#[derive(Clone, Debug)]
pub(super) struct Cell {
    spans: Vec<Span>,
    align: Align,
}

impl Cell {
    pub(super) fn new(text: impl Into<String>, align: Align) -> Self {
        Self {
            spans: vec![Span::plain(text)],
            align,
        }
    }

    pub(super) fn styled(text: impl Into<String>, align: Align, style: Style) -> Self {
        Self {
            spans: vec![Span::styled(text, style)],
            align,
        }
    }

    pub(super) fn spans(spans: Vec<Span>, align: Align) -> Self {
        Self { spans, align }
    }

    pub(super) fn empty() -> Self {
        Self {
            spans: Vec::new(),
            align: Align::Left,
        }
    }

    fn visible_width(&self) -> usize {
        // Measure the concatenated text: unicode-width's str-level width
        // merges zero-width-joined sequences (ZWJ emoji) that a per-char
        // sum would overcount, and every width decision in the table
        // (sizing, padding, truncation) must share this measure.
        let text: String = self.spans.iter().map(|s| s.text.as_str()).collect();
        visible_width(&text)
    }

    fn is_empty(&self) -> bool {
        self.spans.iter().all(|s| s.text.is_empty())
    }

    /// Remove droppable spans from the cell, reporting whether any were
    /// removed.
    fn drop_droppable(&mut self) -> bool {
        let before = self.spans.len();
        self.spans.retain(|span| !span.droppable);
        before != self.spans.len()
    }

    /// Truncate spans in order to at most `max_w` display columns,
    /// appending `…` on a cut without splitting wide CJK glyphs.
    /// Candidate prefixes are measured with [`visible_width`] so a
    /// zero-width-joined sequence stays one unit of accounting, matching
    /// how the column was sized.
    fn truncate(&self, max_w: usize) -> Self {
        if self.visible_width() <= max_w {
            return self.clone();
        }
        if max_w == 0 {
            return Self {
                spans: Vec::new(),
                align: self.align,
            };
        }
        let budget = max_w - 1;
        let mut out = Vec::new();
        let mut accepted = String::new();
        for span in &self.spans {
            if visible_width(&accepted) >= budget {
                break;
            }
            let mut text = String::new();
            for ch in span.text.chars() {
                accepted.push(ch);
                if visible_width(&accepted) > budget {
                    accepted.pop();
                    break;
                }
                text.push(ch);
            }
            if !text.is_empty() {
                out.push(Span {
                    text,
                    style: span.style,
                    droppable: span.droppable,
                });
            }
        }
        out.push(Span::plain("…"));
        Self {
            spans: out,
            align: self.align,
        }
    }

    /// Render the cell aligned to `w` display columns. When `trim_right`
    /// is set (for the final column), trailing spaces after left-aligned
    /// content are omitted so output lines carry no trailing whitespace.
    fn render(&self, w: usize, color: bool, trim_right: bool) -> String {
        let content_w = self.visible_width();
        let gap = w.saturating_sub(content_w);
        let mut out = String::new();
        if matches!(self.align, Align::Right) {
            for _ in 0..gap {
                out.push(' ');
            }
        }
        for span in &self.spans {
            if !span.text.is_empty() {
                out.push_str(&paint(&span.text, span.style, color));
            }
        }
        if matches!(self.align, Align::Left) && !trim_right {
            for _ in 0..gap {
                out.push(' ');
            }
        }
        out
    }
}

#[derive(Clone)]
enum Row {
    Data(Vec<Cell>),
    Group(String),
}

/// An open-grid table under construction.
pub(super) struct Table {
    columns: Vec<Column>,
    rows: Vec<Row>,
}

impl Table {
    pub(super) fn new(columns: Vec<Column>) -> Self {
        assert!(!columns.is_empty(), "table requires at least one column");
        Self {
            columns,
            rows: Vec::new(),
        }
    }

    /// A group heading row: bold title spanning without empty column pipes.
    pub(super) fn group(&mut self, title: impl Into<String>) {
        self.rows.push(Row::Group(title.into()));
    }

    /// One data row; cell count must match the column count.
    pub(super) fn push(&mut self, cells: Vec<Cell>) {
        assert_eq!(
            cells.len(),
            self.columns.len(),
            "row width must match columns"
        );
        self.rows.push(Row::Data(cells));
    }

    /// Render sized to content, discarding the dropped-column report;
    /// test shorthand for [`Table::render_with_drops`].
    #[cfg(test)]
    pub(super) fn render(&self, term_width: usize, color: bool) -> String {
        self.render_with_drops(term_width, color).0
    }

    /// Render sized to content, also reporting the headers of the
    /// `Squeeze::Drop` columns the width policy removed, in left-to-right
    /// table order, so the caller can announce the loss instead of
    /// dropping registered data silently. Under width pressure the
    /// table sheds width in value order: `Squeeze::Drop` columns are
    /// removed whole, rightmost first, while even the full id column
    /// cannot fit; then droppable spans shorten (a cell annotation a
    /// footnote already explains); only then does column 0 truncate
    /// with `…`, clamped to the remaining budget even below 8 columns so
    /// a rendered table never exceeds the terminal width. At extreme
    /// narrowness the id column collapses entirely before a fixed stat
    /// column ever truncates mid-number.
    pub(super) fn render_with_drops(
        &self,
        term_width: usize,
        color: bool,
    ) -> (String, Vec<String>) {
        let mut rows = self.rows.clone();
        let mut live: Vec<usize> = (0..self.columns.len()).collect();
        let mut dropped: Vec<String> = Vec::new();
        let mut widths = size(&self.columns, &rows, &live);
        while sep_overhead(&self.columns, &live) + widths.iter().sum::<usize>() > term_width
            && let Some(pos) = (0..live.len())
                .rev()
                .find(|&j| self.columns[live[j]].squeeze == Squeeze::Drop)
        {
            dropped.push(self.columns[live[pos]].header.clone());
            live.remove(pos);
            widths = size(&self.columns, &rows, &live);
        }
        // Still over budget after every droppable column is gone: drop
        // droppable spans (verdict annotations) before the id truncates.
        if sep_overhead(&self.columns, &live) + widths.iter().sum::<usize>() > term_width {
            let mut shortened = false;
            for row in &mut rows {
                if let Row::Data(cells) = row {
                    for cell in cells.iter_mut() {
                        shortened |= cell.drop_droppable();
                    }
                }
            }
            if shortened {
                widths = size(&self.columns, &rows, &live);
            }
        }
        let overhead = sep_overhead(&self.columns, &live);
        let fixed: usize = widths[1..].iter().sum();
        widths[0] = widths[0].min(term_width.saturating_sub(overhead + fixed));

        let columns: Vec<&Column> = live.iter().map(|&i| &self.columns[i]).collect();
        let header_cells: Vec<Cell> = columns
            .iter()
            .enumerate()
            .map(|(i, col)| {
                let cell = Cell::styled(&col.header, col.align, Style::Bold);
                if i == 0 { cell.truncate(widths[0]) } else { cell }
            })
            .collect();

        let mut out = String::new();
        out.push_str(&render_row(&columns, &widths, &header_cells, color));
        out.push('\n');
        out.push_str(&render_rule(&columns, &widths, color));

        for row in &rows {
            out.push('\n');
            match row {
                Row::Group(title) => {
                    // Group titles span the full terminal, independent of
                    // the table's content width: a wide terminal must not
                    // clip a long group path that fits the screen.
                    let heading =
                        Cell::styled(title, Align::Left, Style::Bold).truncate(term_width);
                    out.push_str(&heading.render(term_width, color, true));
                },
                Row::Data(cells) => {
                    let mut cells: Vec<Cell> = live.iter().map(|&i| cells[i].clone()).collect();
                    cells[0] = cells[0].truncate(widths[0]);
                    out.push_str(&render_row(&columns, &widths, &cells, color));
                },
            }
        }

        // Removal is rightmost-first; report in table order instead.
        dropped.reverse();
        (out, dropped)
    }
}

/// Content width per live column: the wider of the header and every
/// data cell.
fn size(columns: &[Column], rows: &[Row], live: &[usize]) -> Vec<usize> {
    let mut widths = live
        .iter()
        .map(|&i| visible_width(&columns[i].header))
        .collect::<Vec<_>>();
    for row in rows {
        if let Row::Data(cells) = row {
            for (width, &i) in widths.iter_mut().zip(live) {
                *width = (*width).max(cells[i].visible_width());
            }
        }
    }
    widths
}

/// Leading-separator width of every live column after the first.
fn sep_overhead(columns: &[Column], live: &[usize]) -> usize {
    (1..live.len())
        .map(|j| match columns[live[j]].sep {
            Sep::Rule => 3,
            Sep::Gap => 2,
        })
        .sum()
}

/// Render the header rule (`─┼─` at `Sep::Rule`, `──` at `Sep::Gap`),
/// dimmed when color is enabled.
fn render_rule(columns: &[&Column], widths: &[usize], color: bool) -> String {
    let mut raw = String::new();
    for (i, (col, &w)) in columns.iter().zip(widths).enumerate() {
        if i > 0 {
            match col.sep {
                Sep::Rule => raw.push_str("─┼─"),
                Sep::Gap => raw.push_str("──"),
            }
        }
        for _ in 0..w {
            raw.push('─');
        }
    }
    paint(&raw, Some(Style::Dim), color)
}

/// Render one row of cells with column dividers and no trailing spaces.
fn render_row(columns: &[&Column], widths: &[usize], cells: &[Cell], color: bool) -> String {
    let last = columns.len() - 1;
    let bar = paint("│", Some(Style::Dim), color);
    let mut out = String::new();
    for i in 0..columns.len() {
        let is_last = i == last;
        let last_empty = is_last && cells[i].is_empty();
        if i > 0 {
            match columns[i].sep {
                Sep::Rule => {
                    out.push(' ');
                    out.push_str(&bar);
                    if !last_empty {
                        out.push(' ');
                    }
                },
                Sep::Gap => {
                    if !last_empty {
                        out.push_str("  ");
                    }
                },
            }
        }
        if !last_empty {
            out.push_str(&cells[i].render(widths[i], color, is_last));
        }
    }
    out
}

/// Wrap an uncolored string in its ANSI style.
pub(super) fn paint(text: &str, style: Option<Style>, color: bool) -> String {
    match (style, color) {
        (Some(style), true) => format!("{}{text}{RESET}", style.code()),
        _ => text.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table() -> Table {
        let mut t = Table::new(vec![
            Column::new("benchmark", Align::Left, Sep::Rule, Squeeze::Keep),
            Column::new("time/iter", Align::Right, Sep::Rule, Squeeze::Keep),
            Column::new("95% CI", Align::Left, Sep::Gap, Squeeze::Keep),
            Column::new("samples", Align::Right, Sep::Rule, Squeeze::Drop),
        ]);
        t.group("sorting");
        t.push(vec![
            Cell::spans(
                vec![Span::styled("├─ ", Style::Dim), Span::plain("quick")],
                Align::Left,
            ),
            Cell::new("890.1 ns", Align::Right),
            Cell::styled("[885..896]", Align::Left, Style::Dim),
            Cell::new("60", Align::Right),
        ]);
        t.push(vec![
            Cell::spans(
                vec![Span::styled("└─ ", Style::Dim), Span::plain("insertion")],
                Align::Left,
            ),
            Cell::new("1.234 µs", Align::Right),
            Cell::styled("[1.230..1.239]", Align::Left, Style::Dim),
            Cell::new("48", Align::Right),
        ]);
        t
    }

    #[test]
    fn renders_compact_open_grid() {
        let out = table().render(120, false);
        let expected = "\
benchmark    │ time/iter  95% CI         │ samples
─────────────┼───────────────────────────┼────────
sorting
├─ quick     │  890.1 ns  [885..896]     │      60
└─ insertion │  1.234 µs  [1.230..1.239] │      48";
        assert_eq!(out, expected);
    }

    /// Every box glyph the renderer may emit: the U+2500 light group only.
    /// Other box groups width differently across fonts and misalign rules.
    const LIGHT_BOX_GLYPHS: [char; 11] = [
        '\u{2500}', '\u{2502}', '\u{250C}', '\u{2510}', '\u{2514}', '\u{2518}', '\u{251C}',
        '\u{2524}', '\u{252C}', '\u{2534}', '\u{253C}',
    ];

    #[test]
    fn box_glyphs_come_from_the_single_light_group() {
        let out = table().render(80, false);
        for ch in out
            .chars()
            .filter(|c| ('\u{2500}'..='\u{257F}').contains(c))
        {
            assert!(
                LIGHT_BOX_GLYPHS.contains(&ch),
                "box glyph U+{:04X} outside the light group: {out}",
                ch as u32
            );
        }
    }

    #[test]
    fn lines_have_no_trailing_whitespace_and_do_not_stretch() {
        let out = table().render(160, false);
        for line in out.lines() {
            assert!(!line.ends_with(' '), "trailing whitespace in: {line:?}");
            assert!(
                visible_width(line) <= 50,
                "wide terminal must not stretch table: {line:?}"
            );
        }
    }

    #[test]
    fn narrow_terminals_drop_low_value_columns_before_truncating() {
        // Widths: id 12, time/iter 9, CI 14, samples 7, overhead 8 → 50.
        // At 47 the samples column drops, keeping every full name.
        let out = table().render(47, false);
        assert!(!out.contains("samples"), "droppable column kept:\n{out}");
        assert!(out.contains("└─ insertion"), "name truncated:\n{out}");
        for line in out.lines() {
            assert!(
                visible_width(line) <= 47,
                "line exceeds terminal width ({}): {line:?}",
                visible_width(line)
            );
        }
        // At 39 even the dropped-column layout cannot fit the widest
        // name, so the id column truncates with `…` last.
        let out = table().render(39, false);
        assert!(!out.contains("samples"), "droppable column kept:\n{out}");
        assert!(out.contains("└─ inserti…"), "id column truncated:\n{out}");
        assert!(!out.contains("insertion"), "full name leaked:\n{out}");
        for line in out.lines() {
            assert!(
                visible_width(line) <= 39,
                "line exceeds terminal width ({}): {line:?}",
                visible_width(line)
            );
        }
    }

    #[test]
    fn droppable_columns_drop_rightmost_first() {
        let mut t = Table::new(vec![
            Column::new("name", Align::Left, Sep::Rule, Squeeze::Keep),
            Column::new("time", Align::Right, Sep::Rule, Squeeze::Keep),
            Column::new("samples", Align::Right, Sep::Rule, Squeeze::Drop),
            Column::new("note", Align::Left, Sep::Rule, Squeeze::Drop),
        ]);
        t.push(vec![
            Cell::new("insertion", Align::Left),
            Cell::new("890.1 ns", Align::Right),
            Cell::new("60", Align::Right),
            Cell::new("imprecise", Align::Left),
        ]);
        // Full table is 42 wide; at 40 only the rightmost droppable column
        // (note) drops, leaving samples in place.
        let out = t.render(40, false);
        assert!(
            out.contains("samples"),
            "samples dropped before note:\n{out}"
        );
        assert!(!out.contains("imprecise"), "note column kept:\n{out}");
        assert!(out.contains("insertion"), "name truncated:\n{out}");
    }

    #[test]
    fn render_with_drops_names_the_removed_columns_in_table_order() {
        // Removal is rightmost-first (note before samples); the report
        // names them in table order so the reader can scan the header.
        let mut t = Table::new(vec![
            Column::new("name", Align::Left, Sep::Rule, Squeeze::Keep),
            Column::new("time", Align::Right, Sep::Rule, Squeeze::Keep),
            Column::new("samples", Align::Right, Sep::Rule, Squeeze::Drop),
            Column::new("note", Align::Left, Sep::Rule, Squeeze::Drop),
        ]);
        t.push(vec![
            Cell::new("insertion", Align::Left),
            Cell::new("890.1 ns", Align::Right),
            Cell::new("60", Align::Right),
            Cell::new("imprecise", Align::Left),
        ]);
        // Full table is 42 wide; at 29 both droppable columns are gone,
        // named in table order (samples left of note).
        let (out, dropped) = t.render_with_drops(29, false);
        assert_eq!(dropped, vec!["samples".to_owned(), "note".to_owned()]);
        assert!(out.contains("insertion"), "name truncated:\n{out}");
        // No pressure: nothing is reported dropped.
        let (_, dropped) = t.render_with_drops(160, false);
        assert!(dropped.is_empty(), "columns dropped on a wide terminal");
    }

    #[test]
    fn middle_droppable_columns_drop_under_pressure() {
        // A droppable column that is not a suffix drops like any other.
        let mut t = Table::new(vec![
            Column::new("name", Align::Left, Sep::Rule, Squeeze::Keep),
            Column::new("time", Align::Right, Sep::Rule, Squeeze::Keep),
            Column::new("mid", Align::Left, Sep::Rule, Squeeze::Drop),
            Column::new("verdict", Align::Left, Sep::Rule, Squeeze::Keep),
        ]);
        t.push(vec![
            Cell::new("insertion", Align::Left),
            Cell::new("890.1 ns", Align::Right),
            Cell::new("spare", Align::Left),
            Cell::new("improved", Align::Left),
        ]);
        let out = t.render(32, false);
        assert!(!out.contains("spare"), "middle droppable kept:\n{out}");
        assert!(out.contains("insertion"), "name truncated:\n{out}");
        assert!(out.contains("improved"), "kept column dropped:\n{out}");
    }

    #[test]
    fn droppable_spans_shorten_before_the_id_truncates() {
        let mut t = Table::new(vec![
            Column::new("benchmark", Align::Left, Sep::Rule, Squeeze::Keep),
            Column::new("verdict", Align::Left, Sep::Rule, Squeeze::Keep),
        ]);
        t.push(vec![
            Cell::new("insertion", Align::Left),
            Cell::spans(
                vec![Span::plain("inconclusive"), Span::droppable(" (cap)", None)],
                Align::Left,
            ),
        ]);
        // The annotation drops before the id truncates: it is footnote
        // material, the id is the only row-identifying data.
        let out = t.render(24, false);
        assert!(out.contains("insertion"), "id truncated:\n{out}");
        assert!(out.contains("inconclusive"), "verdict lost:\n{out}");
        assert!(!out.contains("(cap)"), "annotation kept:\n{out}");
        // A terminal with room keeps the annotation.
        let out = t.render(40, false);
        assert!(out.contains("inconclusive (cap)"), "{out}");
    }

    #[test]
    fn unicode_names_truncate_on_glyph_boundaries() {
        let mut t = Table::new(vec![
            Column::new("benchmark", Align::Left, Sep::Rule, Squeeze::Keep),
            Column::new("time", Align::Right, Sep::Rule, Squeeze::Keep),
        ]);
        t.push(vec![
            Cell::new("中文基准测试名称很长", Align::Left),
            Cell::new("1 µs", Align::Right),
        ]);
        let out = t.render(20, false);
        assert!(
            out.contains("中文基准测试…"),
            "CJK glyphs not split:\n{out}"
        );
    }

    #[test]
    fn color_wraps_spans_without_changing_widths() {
        let mut t = Table::new(vec![
            Column::new("benchmark", Align::Left, Sep::Rule, Squeeze::Keep),
            Column::new("verdict", Align::Left, Sep::Rule, Squeeze::Keep),
        ]);
        t.group("grp");
        t.push(vec![
            Cell::spans(
                vec![Span::styled("└─ ", Style::Dim), Span::plain("bench")],
                Align::Left,
            ),
            Cell::styled("regressed", Align::Left, Style::Red),
        ]);
        let colored = t.render(60, true);
        assert!(colored.contains("\x1b[31m"), "verdict painted red");
        assert!(colored.contains("\x1b[1m"), "header/group painted bold");
        assert!(colored.contains("\x1b[2m"), "borders/branches painted dim");
        // Stripping ANSI codes must match plain rendering byte-for-byte.
        let stripped: String = colored
            .chars()
            .fold((String::new(), false), |(mut s, in_esc), ch| match ch {
                '\x1b' => (s, true),
                'm' if in_esc => (s, false),
                _ if !in_esc => {
                    s.push(ch);
                    (s, false)
                },
                _ => (s, true),
            })
            .0;
        assert_eq!(stripped, t.render(60, false));
    }

    #[test]
    fn group_titles_truncate_to_the_terminal_width() {
        // A group heading spans the terminal, not the table's content
        // width: on a narrow terminal it clips to the screen; on a wide
        // terminal a long path survives in full.
        let mut t = Table::new(vec![
            Column::new("benchmark", Align::Left, Sep::Rule, Squeeze::Keep),
            Column::new("time/iter", Align::Right, Sep::Rule, Squeeze::Keep),
        ]);
        t.group("a/very/long/group/path/that/exceeds/the/terminal");
        t.push(vec![
            Cell::new("quick", Align::Left),
            Cell::new("890 ns", Align::Right),
        ]);
        let out = t.render(30, false);
        for line in out.lines() {
            assert!(
                visible_width(line) <= 30,
                "line exceeds terminal width ({}): {line:?}",
                visible_width(line)
            );
        }
        assert!(
            out.contains("a/very/long/group/path/that/e…"),
            "heading must clip to the terminal: {out}"
        );
        let out = t.render(60, false);
        assert!(
            out.contains("a/very/long/group/path/that/exceeds/the/terminal"),
            "wide terminal must keep the full heading: {out}"
        );
    }

    #[test]
    fn zwj_sequences_measure_and_truncate_as_one_unit() {
        // unicode-width's str-level width merges a ZWJ emoji sequence
        // into 2 columns; sizing, truncation, and padding must share that
        // measure, so the sequence fits a column sized for it and cuts on
        // the same boundary it was measured with.
        let mut t = Table::new(vec![
            Column::new("benchmark", Align::Left, Sep::Rule, Squeeze::Keep),
            Column::new("time", Align::Right, Sep::Rule, Squeeze::Keep),
        ]);
        t.push(vec![
            Cell::new(
                "\u{1F469}\u{200D}\u{1F469}\u{200D}\u{1F467}\u{200D}\u{1F466} bench",
                Align::Left,
            ),
            Cell::new("1 µs", Align::Right),
        ]);
        let out = t.render(20, false);
        assert!(
            out.contains("\u{1F469}\u{200D}\u{1F469}\u{200D}\u{1F467}\u{200D}\u{1F466} bench"),
            "2-wide sequence must fit the measured column: {out}"
        );
        let out = t.render(14, false);
        assert!(out.contains('…'), "id must truncate: {out}");
        for line in out.lines() {
            assert!(
                visible_width(line) <= 14,
                "line exceeds terminal width ({}): {line:?}",
                visible_width(line)
            );
        }
    }

    #[test]
    fn empty_table_renders_header_and_rule() {
        let t = Table::new(vec![
            Column::new("benchmark", Align::Left, Sep::Rule, Squeeze::Keep),
            Column::new("time", Align::Right, Sep::Rule, Squeeze::Keep),
        ]);
        let out = t.render(40, false);
        assert_eq!(out, "benchmark │ time\n──────────┼─────");
    }
}
