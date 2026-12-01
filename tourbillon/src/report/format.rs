//! Duration and percentage formatting, display width (DESIGN section 7.1).
//!
//! Width helpers take UNCOLORED strings: the table layer measures, pads, and
//! truncates on the plain text and applies ANSI color after padding.

use unicode_width::UnicodeWidthStr;

use crate::types::Throughput;

/// Visible width of an uncolored string: CJK counts 2, combining marks 0.
/// Grapheme clusters (emoji + ZWJ) are not merged; acceptable for numeric
/// stat tables and stricter than plain `chars().count()`.
pub(super) fn visible_width(s: &str) -> usize {
    s.width()
}

/// SI scales for [`format_duration`], largest first.
const SCALES: [(u64, &str); 4] = [
    (1_000_000_000, "s"),
    (1_000_000, "ms"),
    (1_000, "µs"),
    (1, "ns"),
];

/// Format a duration in nanoseconds with an SI-scaled unit and 4 significant
/// digits, from integer math only (no float artifacts). Values with more
/// than 4 integer digits keep their full integer part. Rounding re-checks
/// the magnitude so a value like 999_999 ns never prints as `1000 µs`.
pub(super) fn format_duration(ns: u64) -> String {
    let mut idx = SCALES
        .iter()
        .position(|&(scale, _)| ns >= scale)
        .unwrap_or(3);
    loop {
        let (scale, unit) = SCALES[idx];
        let (whole, rem) = (ns / scale, ns % scale);
        let int_digits = if whole == 0 { 1 } else { whole.ilog10() as usize + 1 };
        let frac = 4usize.saturating_sub(int_digits).min(3);
        let (num, pow) = if frac == 0 {
            // Round the dropped fraction half up into the integer part.
            (whole + u64::from(2 * rem >= scale), 1)
        } else {
            let pow = [1, 10, 100, 1000][frac];
            // round_half_up(rem * pow / scale); scale <= 1e9, pow <= 1e3
            let frac_num = (rem * pow * 2 + scale) / (2 * scale);
            (whole * pow + frac_num, pow)
        };
        if idx > 0 && num >= 1000 * pow {
            // Rounding crossed into the next unit: re-format at the larger
            // scale instead of printing `1000 <unit>`.
            idx -= 1;
            continue;
        }
        let (int_part, frac_part) = (num / pow, num % pow);
        let mut out = int_part.to_string();
        if frac > 0 && frac_part > 0 {
            let mut digits = format!("{frac_part:0frac$}");
            while digits.ends_with('0') {
                digits.pop();
            }
            out.push('.');
            out.push_str(&digits);
        }
        out.push(' ');
        out.push_str(unit);
        return out;
    }
}

/// (number, unit) parts of [`format_duration`] output.
fn duration_parts(ns: u64) -> (String, String) {
    let text = format_duration(ns);
    match text.split_once(' ') {
        Some((num, unit)) => (num.to_owned(), unit.to_owned()),
        // format_duration always emits "<number> <unit>"
        None => (text, String::new()),
    }
}

/// Format a signed percentage with an explicit ASCII sign, e.g. `+1.23%` /
/// `-0.45%`; `-0.0` normalizes to `+0.00%`; non-finite values print `n/a`.
/// ASCII was chosen over U+2212 minus so plain-text logs stay greppable.
pub(super) fn format_percent(x: f64) -> String {
    if !x.is_finite() {
        return "n/a".to_owned();
    }
    // Collapse -0.0 onto 0.0 so the sign never disagrees with the value.
    let x = if x == 0.0 { 0.0 } else { x };
    format!("{x:+.2}%")
}

/// Non-negative f64 duration rounded to ns: `max(0.0)` guards the sign and
/// `round()` makes the cast exact for any representable duration.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
pub(super) fn ns_round(x: f64) -> u64 {
    x.max(0.0).round() as u64
}

/// CI bracket for non-negative ns durations. When both sides share a unit
/// the bracket goes bare (`[1.230..1.239]`) because the adjacent point
/// estimate already carries the unit; differing units keep them
/// (`[890 µs .. 1.2 ms]`). Non-finite input prints `[n/a]`.
pub(super) fn format_ci(lo: f64, hi: f64) -> String {
    if !(lo.is_finite() && hi.is_finite()) {
        return "[n/a]".to_owned();
    }
    let (lo_n, lo_u) = duration_parts(ns_round(lo));
    let (hi_n, hi_u) = duration_parts(ns_round(hi));
    if lo_u == hi_u {
        let (lo_n, hi_n) = pad_decimals(lo_n, hi_n);
        format!("[{lo_n}..{hi_n}]")
    } else {
        format!("[{lo_n} {lo_u} .. {hi_n} {hi_u}]")
    }
}

/// Pad the number with fewer fractional digits so both read at the same
/// precision, e.g. `1.23` vs `1.239` -> `1.230` vs `1.239`.
fn pad_decimals(a: String, b: String) -> (String, String) {
    let frac_len = |s: &str| s.split_once('.').map_or(0, |(_, f)| f.len());
    let (da, db) = (frac_len(&a), frac_len(&b));
    let (mut a, mut b) = (a, b);
    if da < db {
        while frac_len(&a) < db {
            if a.contains('.') { a.push('0') } else { a.push_str(".0") }
        }
    } else {
        while frac_len(&b) < da {
            if b.contains('.') { b.push('0') } else { b.push_str(".0") }
        }
    }
    (a, b)
}

/// Unit ladder for one throughput kind: scale step and suffixes, smallest
/// first. Bytes follow the IEC convention of memory sizes, decimal bytes
/// and bits follow SI, elements follow SI.
struct RateUnits {
    step: f64,
    suffixes: [&'static str; 6],
}

const IEC_BYTES: RateUnits = RateUnits {
    step: 1024.0,
    suffixes: ["B/s", "KiB/s", "MiB/s", "GiB/s", "TiB/s", "PiB/s"],
};
const SI_BYTES: RateUnits = RateUnits {
    step: 1000.0,
    suffixes: ["B/s", "KB/s", "MB/s", "GB/s", "TB/s", "PB/s"],
};
const SI_BITS: RateUnits = RateUnits {
    step: 1000.0,
    suffixes: ["b/s", "Kb/s", "Mb/s", "Gb/s", "Tb/s", "Pb/s"],
};
const ELEMENTS: RateUnits = RateUnits {
    step: 1000.0,
    suffixes: [
        "elem/s", "Kelem/s", "Melem/s", "Gelem/s", "Telem/s", "Pelem/s",
    ],
};

fn units_of(throughput: Throughput) -> &'static RateUnits {
    match throughput {
        Throughput::Bytes(_) => &IEC_BYTES,
        Throughput::BytesDecimal(_) => &SI_BYTES,
        Throughput::Bits(_) => &SI_BITS,
        Throughput::Elements(_) => &ELEMENTS,
    }
}

/// Scale one rate onto its ladder: `(number, suffix)` with 4 significant
/// digits, trailing fractional zeros stripped. Rounding across a ladder
/// step promotes the suffix instead of printing `1000 KB/s`.
fn scaled(rate: f64, units: &RateUnits) -> (String, &'static str) {
    let mut idx = 0;
    let mut val = rate;
    while val >= units.step && idx + 1 < units.suffixes.len() {
        val /= units.step;
        idx += 1;
    }
    loop {
        let frac = if val < 10.0 {
            3
        } else if val < 100.0 {
            2
        } else {
            i32::from(val < units.step)
        };
        let pow = 10_f64.powi(frac);
        let rounded = (val * pow).round() / pow;
        if idx + 1 < units.suffixes.len() && rounded >= units.step {
            val = rounded / units.step;
            idx += 1;
            continue;
        }
        let mut num = format!("{rounded:.*}", usize::try_from(frac).unwrap_or(0));
        if num.contains('.') {
            while num.ends_with('0') {
                num.pop();
            }
            if num.ends_with('.') {
                num.pop();
            }
        }
        return (num, units.suffixes[idx]);
    }
}

/// Relative rate-CI half-width at or above which the table shows the
/// bracket: below it the point rate carries the information and the
/// column stays as compact as before the CI existed.
const RATE_CI_REL_HALF: f64 = 0.005;

/// Format a throughput rate derived from `throughput` and `mean_ns`. The
/// time CI `ci` on the mean maps monotonically to a rate bracket
/// (`count * 1e9 / ci.hi .. count * 1e9 / ci.lo`), shown only when its
/// relative half-width reaches [`RATE_CI_REL_HALF`]; a tighter or
/// degenerate CI prints the point rate alone. Non-positive or non-finite
/// inputs yield `"—"`.
pub(super) fn format_throughput(throughput: Throughput, mean_ns: f64, ci: (f64, f64)) -> String {
    let Some(rate) = throughput.per_sec(mean_ns) else {
        return "—".to_owned();
    };
    let units = units_of(throughput);
    let (num, unit) = scaled(rate, units);
    let bracket = throughput.per_sec_ci(ci).and_then(|(lo, hi)| {
        if hi <= 0.0 || (hi - lo) / 2.0 < RATE_CI_REL_HALF * rate {
            return None;
        }
        let (lo_n, lo_u) = scaled(lo, units);
        let (hi_n, hi_u) = scaled(hi, units);
        Some(if lo_u == hi_u {
            let (lo_n, hi_n) = pad_decimals(lo_n, hi_n);
            format!("[{lo_n}..{hi_n}]")
        } else {
            format!("[{lo_n} {lo_u} .. {hi_n} {hi_u}]")
        })
    });
    match bracket {
        Some(bracket) => format!("{num} {unit} {bracket}"),
        None => format!("{num} {unit}"),
    }
}

/// CI half-width bracket for percentages, e.g. `[±0.4%]`. The t-interval
/// is symmetric around the point estimate, so lo/hi carry no extra
/// information beyond the half-width. Three significant digits keep a
/// small half-width visible (`0.004%` never prints as `0.00%`);
/// non-finite input prints `[±n/a]`.
pub(super) fn format_pct_ci(lo: f64, hi: f64) -> String {
    let hw = (hi - lo).abs() / 2.0;
    if !hw.is_finite() {
        return "[±n/a]".to_owned();
    }
    format!("[\u{b1}{}%]", three_sig_figs(hw))
}

/// Three significant digits of a non-negative f64, trailing zeros
/// trimmed. Zero keeps the two-decimal form so a degenerate interval
/// still reads as a measured zero.
pub(super) fn three_sig_figs(x: f64) -> String {
    if !x.is_finite() {
        return "n/a".to_owned();
    }
    if x == 0.0 {
        return "0.00".to_owned();
    }
    // Scale until three significant digits fit, capped at six decimals.
    let mut decimals = 0usize;
    let mut scaled = x;
    while scaled < 100.0 && decimals < 6 {
        scaled *= 10.0;
        decimals += 1;
    }
    let mut text = format!("{x:.decimals$}");
    if text.contains('.') {
        while text.ends_with('0') {
            text.pop();
        }
        if text.ends_with('.') {
            text.pop();
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_use_adaptive_units() {
        assert_eq!(format_duration(0), "0 ns");
        assert_eq!(format_duration(1), "1 ns");
        assert_eq!(format_duration(999), "999 ns");
        assert_eq!(format_duration(1_000), "1 µs");
        assert_eq!(format_duration(1_234), "1.234 µs");
        assert_eq!(format_duration(890_100), "890.1 µs");
        assert_eq!(format_duration(12_345_678), "12.35 ms");
        assert_eq!(format_duration(1_234_000_000), "1.234 s");
        assert_eq!(format_duration(u64::MAX), "18446744074 s");
    }

    #[test]
    fn duration_rounding_uses_integer_math() {
        // Half-up boundary inside a unit.
        assert_eq!(format_duration(890_049), "890 µs");
        assert_eq!(format_duration(890_050), "890.1 µs");
        // Rounding across a unit boundary re-checks the magnitude.
        assert_eq!(format_duration(999_999), "1 ms");
        assert_eq!(format_duration(999_949_999), "999.9 ms");
        assert_eq!(format_duration(999_950_000), "1 s");
    }

    #[test]
    fn percent_signs_and_specials() {
        assert_eq!(format_percent(1.234), "+1.23%");
        assert_eq!(format_percent(-0.45), "-0.45%");
        assert_eq!(format_percent(0.0), "+0.00%");
        assert_eq!(format_percent(-0.0), "+0.00%");
        assert_eq!(format_percent(f64::NAN), "n/a");
        assert_eq!(format_percent(f64::INFINITY), "n/a");
    }

    #[test]
    fn ci_brackets_share_units() {
        assert_eq!(format_ci(1_230.0, 1_239.0), "[1.230..1.239]");
        assert_eq!(format_ci(999_500.0, 1_200_000.0), "[999.5 µs .. 1.2 ms]");
        assert_eq!(format_ci(f64::NAN, 1.0), "[n/a]");
    }

    #[test]
    fn pct_ci_brackets_use_half_width() {
        assert_eq!(format_pct_ci(0.8, 1.6), "[\u{b1}0.4%]");
        assert_eq!(format_pct_ci(f64::NAN, f64::NAN), "[\u{b1}n/a]");
        // Three significant digits: a sub-hundredth half-width stays
        // visible instead of collapsing to `0.00%`.
        assert_eq!(format_pct_ci(1.0, 1.008), "[\u{b1}0.004%]");
        assert_eq!(format_pct_ci(10.0, 13.0), "[\u{b1}1.5%]");
        assert_eq!(format_pct_ci(10.0, 30.0), "[\u{b1}10%]");
        // A degenerate (zero-width) interval reads as a measured zero.
        assert_eq!(format_pct_ci(1.0, 1.0), "[\u{b1}0.00%]");
    }

    #[test]
    fn throughput_scales_iec_bytes_decimal_bytes_bits_and_elements() {
        // No CI: a degenerate time interval prints the point rate only.
        let none = (0.0, 0.0);
        assert_eq!(
            format_throughput(Throughput::Bytes(100), 1e9, none),
            "100 B/s"
        );
        // 65536 B per 100 µs = 655.36 MB/s = 625 MiB/s under IEC 1024.
        assert_eq!(
            format_throughput(Throughput::Bytes(65_536), 100_000.0, none),
            "625 MiB/s"
        );
        assert_eq!(
            format_throughput(Throughput::BytesDecimal(1_000_000), 1_000_000.0, none),
            "1 GB/s"
        );
        assert_eq!(
            format_throughput(Throughput::Bits(1_000_000), 1_000_000.0, none),
            "1 Gb/s"
        );
        assert_eq!(
            format_throughput(Throughput::Bits(125_000_000), 1e9, none),
            "125 Mb/s"
        );
        assert_eq!(
            format_throughput(Throughput::Elements(1_000), 1_000.0, none),
            "1 Gelem/s"
        );
        assert_eq!(
            format_throughput(Throughput::Elements(500), 1_000_000.0, none),
            "500 Kelem/s"
        );
        // Rounding across a ladder step promotes the unit instead of
        // printing `1000 KB/s`.
        assert_eq!(
            format_throughput(Throughput::BytesDecimal(999_999), 1e9, none),
            "1 MB/s"
        );
        assert_eq!(
            format_throughput(Throughput::Bytes(1_048_575), 1e9, none),
            "1 MiB/s"
        );
        // Degenerate inputs yield a dash.
        assert_eq!(format_throughput(Throughput::Bytes(0), 100.0, none), "—");
        assert_eq!(format_throughput(Throughput::Bytes(100), 0.0, none), "—");
        assert_eq!(
            format_throughput(Throughput::Bytes(100), f64::NAN, none),
            "—"
        );
    }

    #[test]
    fn throughput_rate_ci_maps_monotonically_from_the_time_ci() {
        // 65536 B per 100 µs: rate 625 MiB/s, CI [618.8..631.3] MiB/s from
        // count*1e9/ci.hi .. count*1e9/ci.lo (the bounds invert).
        assert_eq!(
            format_throughput(Throughput::Bytes(65_536), 100_000.0, (99_000.0, 101_000.0)),
            "625 MiB/s [618.8..631.3]"
        );
        // A meaningful interval on differing sides keeps both units.
        assert_eq!(
            format_throughput(Throughput::Bytes(1024), 1e9, (0.99e9, 1.01e9)),
            "1 KiB/s [1013.9 B/s .. 1.01 KiB/s]"
        );
        // A tight interval (0.1% relative half-width) prints the point
        // rate alone, keeping the column compact.
        assert_eq!(
            format_throughput(Throughput::Bytes(1_000), 1e9, (0.999e9, 1.001e9)),
            "1000 B/s"
        );
        // A zero-width or non-positive interval falls back to the point.
        assert_eq!(
            format_throughput(Throughput::Bytes(1_000), 1e9, (1e9, 1e9)),
            "1000 B/s"
        );
        assert_eq!(
            format_throughput(Throughput::Bytes(1_000), 1e9, (0.0, 2e9)),
            "1000 B/s"
        );
    }

    #[test]
    fn visible_width_counts_display_cells() {
        assert_eq!(visible_width(""), 0);
        assert_eq!(visible_width("abc"), 3);
        assert_eq!(visible_width("中文"), 4);
        assert_eq!(visible_width("e\u{301}"), 1, "combining mark is zero-width");
        assert_eq!(visible_width("µs"), 2);
    }
}
