//! Command-line surface: lexopt-based parsing and selection-pattern
//! matching.

use std::{ffi::OsString, time::Duration};

use lexopt::{Parser, prelude::*};

use crate::{error::Error, types::MeasureConfig};

/// Hand-written help text; the caller prints it and exits 0 on `--help`.
pub const HELP: &str = "\
Usage: <bench binary> [filter] [OPTIONS]

Id patterns are substrings with optional anchors: `^` ties the pattern to
the id's start, `$` to its end, so `foo/10000$` stops before
`foo/100000`. Unanchored patterns keep plain substring meaning.

Anchors:
  ^sort      ids starting with `sort`
  sort$      ids ending with `sort`
  ^sort$     only the exact id `sort`

A `tag:` prefix switches the match target from the id to the bench's tags:
anchors apply within each tag, a bench matches when any of its tags
matches, and benches without tags never match. The positional filter,
`--skip`, and `--rerun` all take both pattern forms.

Benchmark harness options:
  [filter]                  Run only benches whose id or tags match this
                            pattern
  --skip <pattern>          Exclude benches whose id or tags match this
                            pattern (repeatable; a bench matching any of
                            them is excluded)
  --list                    Print the registered bench ids and exit
  --log                     Print the recorded runs of this workspace and exit
                            (fingerprint, session end, bench count, cached
                            executable, warnings, argv)
  --json <path|->           Write a machine-readable run document (`-` = stdout,
                            the table is suppressed so stdout stays pure JSON)
  --progress                Print one progress line per bench to stderr
  --color <auto|always|never>
                            ANSI colors (default: auto)
  --width <cols>            Rendered table width; the default is the
                            terminal size, then $COLUMNS, then 80
  --wide                    Add the min/median/trimmed% columns to the
                            solo and comparison tables
  --quiet                   Suppress the report table (JSON is unaffected)

  --compare <fp-prefix|latest>
                            Compare against a stored fingerprint
  --compare-bin <path>      Compare against an arbitrary bench binary
                            by path: the path is hashed to its
                            fingerprint, the baseline's meta/results
                            are read from history, and the baseline
                            replay workers spawn from the path
                            itself; with no recorded run of that
                            fingerprint the run measures solo with
                            a warning
  --no-replay               Force the cross-session loaded comparison even
                            when the baseline executable is cached
                            (restricted CI: no spawning cached binaries)
  --no-fail-on-regressed    Exit 0 even when a verdict regresses; the
                            table and JSON verdicts stay unchanged
  --worker-env <KEY=VALUE>  Set KEY in the candidate worker of a replay
                            comparison (repeatable; KEY= with an empty value
                            clears the variable; the baseline is unaffected)
  --track-env <KEY>          Record KEY's current value with the run and
                            make it part of the resume/compare identity
                            (repeatable; warns when a baseline's values
                            differ; never sets KEY anywhere)
  --no-resume               Re-measure even when cached results match
  --rerun <pattern>         Re-measure matching benches (id or tag
                            pattern), resume the rest
  --gc <keep-n>             Prune cached baseline executables, keeping the
                            newest n fingerprints (result files are kept)

  --slice <dur>             Probe target duration (default: 5ms, min: 100us;
                            the default is raised on a coarse clock so a
                            sample spans 1000 timer ticks)
  --timer <wall|cpu>        Which clock the samples measure (default:
                            wall). `cpu` times the measuring thread's
                            CPU work, excluding scheduler waits and
                            preemption; Unix only. Part of the cache key:
                            switching it re-measures
  --precision <pct>         Target relative CI half-width (default: 2%)
  --confidence <pct>        CI confidence level (default: 95%)
  --noise-threshold <pct>   Comparison noise band (default: 1%)
  --min-samples <n>         Floor on collected samples (solo) or pairs
                            (comparisons, A/B pairs) before the stopping
                            rules may stop; keeps sampling a multimodal
                            body past a misleadingly tight CI. The solo
                            floor defaults to 16; an explicit 0 disables
                            it, a larger value raises it. The pair floor
                            follows an explicit flag only, so the solo
                            default leaves pair stops untouched
  --share-threshold <pct>   Note-annotation threshold for the clone and kernel
                            share fields (default: 5%, 0 annotates every
                            measured share); analysis-only, never hashed into
                            config_hash
  --layout-copies <n>       Layout copies each A/B pair arm is measured
                            at: samples the link-time placement, and the
                            copies' spread widens the verdict interval
                            (default: 8; 0 disables)
  --confirm-draws <n>       Confirmation draws settling a change verdict
                            (default: adaptive — 1 draw, in-process on a
                            cheap-and-micro pair, fresh workers otherwise;
                            0 disables, max 16)
  --no-ab                   Skip the A/B pair measurements; the arms
                            still measure and report as solo benches
  --max-time <dur>          Hard wall-time cap per bench (default: 10s)
  --max-suite-time <dur>    Hard wall-time budget for the whole run:
                            once exceeded, every remaining bench and
                            pair is skipped and reported as skipped
                            (never part of the cache key — it changes
                            which benches run, never what a number
                            means)

  --version                 Print the harness version and exit

  -h, --help                Print this help";

/// `--color` setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorMode {
    Auto,
    Always,
    Never,
}

/// Default `--slice`. A run whose user left the slice at this default
/// may raise it to `clock::slice_floor_ns(measured_resolution)`; an
/// explicit `--slice` is the user's call and stands as parsed.
pub const DEFAULT_SLICE: Duration = Duration::from_millis(5);

/// Default layout-copy count of an A/B pair when neither the pair spec
/// nor the CLI sets one. The pair engine's random-effects interval is
/// Student-t on `K - 1` degrees of freedom, so the count is the compiled
/// maximum: eight copies leave seven degrees of freedom, where the
/// multiplier sits near 2.4 instead of 3.2 at four and the sweep
/// settles a quiet pair on fewer pairs in total (engine/sim.rs,
/// `duplicated_placement_findings`), and the copy-mean average of the
/// placement offsets shrinks with `sqrt(K)`.
pub const DEFAULT_LAYOUT_COPIES: usize = 8;

/// Default confirmation-draw count when neither the pair spec nor the
/// CLI sets one: the cost-adaptive resolution runs it in-process on a
/// cheap-and-micro pair and in fresh workers on any other pair.
pub const DEFAULT_CONFIRM_DRAWS: usize = 1;

/// Upper bound on `--confirm-draws`: each draw costs about the first
/// measurement plus two process spawns, so the count stays bounded.
pub const MAX_CONFIRM_DRAWS: usize = 16;

/// Default solo sample floor when `--min-samples` was not passed. A
/// whole draw landing in one mode of a multimodal body meets the
/// precision target on that mode alone; the floor holds the stop until
/// 16 samples cover more than one batch. The pair loops keep their own
/// stop semantics and adopt an explicit flag only.
pub const DEFAULT_MIN_SAMPLES: usize = 16;

/// Parsed command line: filters, measurement knobs, output options.
///
/// Percent options are stored as fractions (`2%` as `0.02`); durations as
/// `std::time::Duration`.
// Flat flag struct: each bool mirrors one CLI switch.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, PartialEq)]
pub struct Cli {
    /// `--help` was passed; the caller prints `HELP` and exits 0.
    pub help: bool,
    /// `--version` was passed; the caller prints the harness version and
    /// exits 0.
    pub version: bool,
    /// Positional selection pattern: an id pattern, or a `tag:`
    /// pattern matching the bench's tags.
    pub filter: Option<String>,
    /// `--skip <pattern>`: exclude matching benches by id or tag
    /// pattern (repeatable; a bench matching any of them is excluded).
    pub skip: Vec<String>,
    /// `--list`: print bench ids and exit.
    pub list: bool,
    /// `--log`: print the recorded runs of this workspace and exit.
    pub log: bool,
    /// `--progress`: one progress line per bench on stderr.
    pub progress: bool,
    /// `--json <path|->`: machine-readable run document.
    pub json: Option<String>,
    /// `--color`.
    pub color: ColorMode,
    /// `--width <cols>`: rendered table width, overriding the terminal
    /// probe (terminal size, then `$COLUMNS`, then 80). Output-only:
    /// never hashed into `config_hash`.
    pub width: Option<usize>,
    /// `--wide`: render the min/median/trimmed% estimate columns in the
    /// solo and comparison tables. Output-only: never hashed into
    /// `config_hash`.
    pub wide: bool,
    /// `--quiet`.
    pub quiet: bool,
    /// `--compare <fp-prefix|latest>`.
    pub compare: Option<String>,
    /// `--compare-bin <path>`: compare against an arbitrary bench
    /// binary (a colleague's build, a released artifact). The path is
    /// hashed to its fingerprint, the baseline's plan and results are
    /// read from history under that fingerprint, and the baseline
    /// replay workers spawn from the path itself. Implies compare
    /// mode; mutually exclusive with `--compare`.
    pub compare_bin: Option<String>,
    /// `--no-replay`: force the loaded cross-session comparison even when
    /// the baseline executable is cached.
    pub no_replay: bool,
    /// `--no-fail-on-regressed`: exit 0 even when a verdict regresses;
    /// the verdicts in the table and JSON stay unchanged.
    pub no_fail_on_regressed: bool,
    /// `--worker-env <KEY=VALUE>` overrides for the candidate worker of
    /// a replay-interleave comparison (repeatable; `KEY=` clears).
    pub worker_env: Vec<crate::engine::WorkerEnv>,
    /// `--track-env <KEY>`: record KEY's value with the run and fold it
    /// into the resume/compare identity (repeatable). The value is read
    /// from the parent environment; the knob never sets env anywhere.
    pub track_env: Vec<String>,
    /// `--no-resume`: re-measure even when cached results match.
    pub no_resume: bool,
    /// `--rerun <pattern>`: re-measure matching benches (id or tag
    /// pattern), resume the rest.
    pub rerun: Option<String>,
    /// `--gc <keep-n>`: prune cached baseline executables, keep the
    /// newest n fingerprints. Result files are never deleted.
    pub gc: Option<usize>,
    /// `--slice`: probe target duration (default 5 ms, min 100 us).
    pub slice: Duration,
    /// `--timer wall|cpu`: the clock the timing loop reads. Default
    /// wall; `cpu` measures the measuring thread's CPU time (Unix
    /// only), separating CPU work from wall waits. Measurement-affecting:
    /// hashed into `config_hash`, because the choice changes what the
    /// numbers mean — a cached CPU-time record never renders in a
    /// wall-time run and vice versa.
    pub timer: crate::types::Timer,
    /// `--precision <pct>` as a fraction (default 2%).
    pub precision: f64,
    /// `--confidence <pct>` as a fraction (default 95%).
    pub confidence: f64,
    /// `--noise-threshold <pct>` as a fraction (default 1%).
    pub noise_threshold: f64,
    /// `--min-samples <n>`: floor on collected samples (solo) or pairs
    /// (comparisons, A/B pairs) before the stopping rules may stop.
    /// `None` when the flag was not passed: the solo floor then resolves
    /// to `DEFAULT_MIN_SAMPLES`, while the pair loops keep their own stop
    /// semantics. An explicit value applies to both paths, and an
    /// explicit 0 disables the floor. Per-bench and per-pair floors ride
    /// the binary fingerprint; the CLI floor combines with them by
    /// maximum. Measurement-affecting: the resolved floor is hashed into
    /// `config_hash` like the other knobs.
    pub min_samples: Option<usize>,
    /// `--share-threshold <pct>` as a fraction (default 5%): the minimum
    /// clone/kernel share at which the note column annotates a row; the
    /// JSON document always carries the exact shares, and its header
    /// records the threshold. Analysis-only: never hashed into
    /// `config_hash`.
    pub share_threshold: f64,
    /// `--layout-copies <n>`: layout copies each A/B pair arm is
    /// measured at; 0 disables duplication.
    /// `None` when the flag was not passed: the pair's own spec wins
    /// over an explicit flag, and an unset pair takes
    /// [`DEFAULT_LAYOUT_COPIES`]. Analysis-only: never
    /// hashed into `config_hash` — pairs are always re-measured, so the
    /// knob never invalidates cached solo results.
    pub layout_copies: Option<usize>,
    /// `--confirm-draws <n>`: how many confirmation draws settle a
    /// change verdict; a false verdict whose
    /// per-draw survival probability is `p` survives `K` draws with
    /// probability `p^K`. 0 disables the confirmation. `None` when the
    /// flag was not passed: the pair's own spec wins over an explicit
    /// flag, and an unset pair resolves cost-adaptively (a
    /// cheap-and-micro pair redraws in-process, any other pair in
    /// fresh workers). Analysis-only:
    /// never hashed into `config_hash`.
    pub confirm_draws: Option<usize>,
    /// `--no-ab`: skip the A/B pair measurements of the run. The pair
    /// arms stay ordinary benches — measured, cached, and reported as
    /// solo rows. Analysis-only: never hashed into `config_hash`.
    pub no_ab: bool,
    /// `--max-time`: hard wall-time cap per bench (default 10 s).
    pub max_time: Duration,
    /// `--max-suite-time`: hard wall-time budget for the whole run.
    /// Once exceeded, every remaining bench and pair is skipped and
    /// reported as skipped. Analysis-only: never hashed into
    /// `config_hash` — it changes which benches a run measures, never
    /// what a measured number means.
    pub max_suite_time: Option<Duration>,
}

impl Default for Cli {
    fn default() -> Self {
        Self {
            help: false,
            version: false,
            filter: None,
            skip: Vec::new(),
            list: false,
            log: false,
            progress: false,
            json: None,
            color: ColorMode::Auto,
            width: None,
            wide: false,
            quiet: false,
            compare: None,
            compare_bin: None,
            no_replay: false,
            no_fail_on_regressed: false,
            worker_env: Vec::new(),
            track_env: Vec::new(),
            no_resume: false,
            rerun: None,
            gc: None,
            slice: DEFAULT_SLICE,
            timer: crate::types::Timer::Wall,
            precision: 0.02,
            confidence: 0.95,
            noise_threshold: 0.01,
            min_samples: None,
            share_threshold: crate::report::DEFAULT_SHARE_THRESHOLD,
            layout_copies: None,
            confirm_draws: None,
            no_ab: false,
            max_time: Duration::from_secs(10),
            max_suite_time: None,
        }
    }
}

impl Cli {
    /// Measurement-affecting knobs: the inputs of the
    /// history `config_hash`. Analysis-only knobs are excluded. The clock
    /// granularity is left at 0 here; the run start measures it and fills
    /// `timer_resolution_ns` (and, on a coarse clock, the default slice)
    /// before any sampling.
    #[must_use]
    pub fn measure_config(&self) -> MeasureConfig {
        MeasureConfig {
            slice_ns: crate::run_meta::nanos_saturated(self.slice),
            precision: self.precision,
            confidence: self.confidence,
            max_time_ns: crate::run_meta::nanos_saturated(self.max_time),
            noise_threshold: self.noise_threshold,
            min_samples: self.min_samples.unwrap_or(DEFAULT_MIN_SAMPLES),
            timer: self.timer,
            timer_resolution_ns: 0,
        }
    }
}

/// Parse the process arguments.
pub fn parse() -> Result<Cli, Error> {
    parse_from(std::env::args_os().skip(1))
}

/// Parse `args` (already excluding the program path); the testable variant
/// of [`parse`].
pub fn parse_from<I>(args: I) -> Result<Cli, Error>
where
    I: IntoIterator,
    I::Item: Into<OsString>,
{
    let mut parser = Parser::from_args(args);
    let mut cli = Cli::default();
    while let Some(arg) = parser.next().map_err(|err| usage(&err))? {
        match arg {
            Short('h') | Long("help") => cli.help = true,
            Long("version") => cli.version = true,
            // `cargo bench` passes --bench to the bench binary (libtest
            // convention); a harness=false target must tolerate it.
            Long("bench") => {},
            Long("list") => cli.list = true,
            Long("log") => cli.log = true,
            Long("progress") => cli.progress = true,
            Long("skip") => cli.skip.push(value(&mut parser, "--skip")?),
            Long("json") => cli.json = Some(value(&mut parser, "--json")?),
            Long("color") => {
                let raw = value(&mut parser, "--color")?;
                cli.color = parse_color(&raw)?;
            },
            Long("width") => {
                let raw = value(&mut parser, "--width")?;
                let cols = parse_count("--width", &raw)?;
                if cols == 0 {
                    return Err(Error::Usage(format!(
                        "--width must be at least 1 column, got `{raw}`"
                    )));
                }
                cli.width = Some(cols);
            },
            Long("wide") => cli.wide = true,
            Long("quiet") => cli.quiet = true,
            Long("compare") => cli.compare = Some(value(&mut parser, "--compare")?),
            Long("compare-bin") => {
                cli.compare_bin = Some(value(&mut parser, "--compare-bin")?);
            },
            Long("no-replay") => cli.no_replay = true,
            Long("no-fail-on-regressed") => cli.no_fail_on_regressed = true,
            Long("worker-env") => {
                let raw = value(&mut parser, "--worker-env")?;
                cli.worker_env.push(parse_worker_env(&raw)?);
            },
            Long("track-env") => {
                let raw = value(&mut parser, "--track-env")?;
                cli.track_env.push(parse_track_env(&raw)?);
            },
            Long("no-resume") => cli.no_resume = true,
            Long("rerun") => cli.rerun = Some(value(&mut parser, "--rerun")?),
            Long("gc") => cli.gc = Some(parse_count("--gc", &value(&mut parser, "--gc")?)?),
            Long("slice") => {
                const MIN_SLICE: Duration = Duration::from_micros(100);
                let raw = value(&mut parser, "--slice")?;
                let duration = parse_duration("--slice", &raw)?;
                if duration < MIN_SLICE {
                    return Err(Error::Usage(format!(
                        "--slice must be at least 100us, got `{raw}`"
                    )));
                }
                cli.slice = duration;
            },
            Long("timer") => {
                let raw = value(&mut parser, "--timer")?;
                cli.timer = parse_timer(&raw)?;
            },
            Long("precision") => {
                cli.precision =
                    parse_pct("--precision", &value(&mut parser, "--precision")?, false)?;
            },
            Long("confidence") => {
                cli.confidence =
                    parse_pct("--confidence", &value(&mut parser, "--confidence")?, false)?;
            },
            Long("noise-threshold") => {
                cli.noise_threshold = parse_pct(
                    "--noise-threshold",
                    &value(&mut parser, "--noise-threshold")?,
                    true,
                )?;
            },
            Long("share-threshold") => {
                cli.share_threshold = parse_pct(
                    "--share-threshold",
                    &value(&mut parser, "--share-threshold")?,
                    true,
                )?;
            },
            Long("min-samples") => {
                cli.min_samples = Some(parse_count(
                    "--min-samples",
                    &value(&mut parser, "--min-samples")?,
                )?);
            },
            Long("layout-copies") => {
                let raw = value(&mut parser, "--layout-copies")?;
                let copies = parse_count("--layout-copies", &raw)?;
                if copies > crate::layout::MAX_LAYOUT_COPIES {
                    return Err(Error::Usage(format!(
                        "--layout-copies must be at most {}, got `{raw}`",
                        crate::layout::MAX_LAYOUT_COPIES
                    )));
                }
                cli.layout_copies = Some(copies);
            },
            Long("confirm-draws") => {
                let raw = value(&mut parser, "--confirm-draws")?;
                let draws = parse_count("--confirm-draws", &raw)?;
                if draws > MAX_CONFIRM_DRAWS {
                    return Err(Error::Usage(format!(
                        "--confirm-draws must be at most {MAX_CONFIRM_DRAWS}, got `{raw}`"
                    )));
                }
                cli.confirm_draws = Some(draws);
            },
            Long("no-ab") => cli.no_ab = true,
            Long("max-time") => {
                cli.max_time = parse_duration("--max-time", &value(&mut parser, "--max-time")?)?;
            },
            Long("max-suite-time") => {
                cli.max_suite_time = Some(parse_duration(
                    "--max-suite-time",
                    &value(&mut parser, "--max-suite-time")?,
                )?);
            },
            Value(raw) => {
                let raw = raw.to_string_lossy().into_owned();
                if cli.filter.is_some() {
                    return Err(Error::Usage(format!(
                        "only one filter pattern is supported, got `{raw}`"
                    )));
                }
                cli.filter = Some(raw);
            },
            other => return Err(Error::Usage(format!("unexpected argument: {other:?}"))),
        }
    }
    if cli.list && cli.json.is_some() {
        return Err(Error::Usage(
            "--list prints the registered ids and exits; it cannot write a JSON run document"
                .to_owned(),
        ));
    }
    if cli.compare.is_some() && cli.compare_bin.is_some() {
        return Err(Error::Usage(
            "--compare and --compare-bin name one baseline; pass only one of them".to_owned(),
        ));
    }
    Ok(cli)
}

/// Read the value of the flag `flag` from `parser`.
fn value(parser: &mut Parser, flag: &str) -> Result<String, Error> {
    parser
        .value()
        .map_err(|err| Error::Usage(format!("{flag}: {err}")))
        .map(|raw| raw.to_string_lossy().into_owned())
}

/// Pattern match on one string: a substring by default, with `^`
/// anchoring the pattern to the string's start and `$` to its end.
/// `^foo` matches strings starting with `foo`, `bar$` strings ending
/// in `bar`, `^baz$` only the exact string; unanchored patterns keep
/// their plain substring meaning, so existing filter strings select
/// what they always selected.
#[must_use]
pub fn pattern_matches(pattern: &str, target: &str) -> bool {
    let (start_anchored, body) = match pattern.strip_prefix('^') {
        Some(rest) => (true, rest),
        None => (false, pattern),
    };
    let (end_anchored, body) = match body.strip_suffix('$') {
        Some(rest) => (true, rest),
        None => (false, body),
    };
    match (start_anchored, end_anchored) {
        (true, true) => body.is_empty() || target == body,
        (true, false) => target.starts_with(body),
        (false, true) => target.ends_with(body),
        (false, false) => target.contains(body),
    }
}

/// Prefix switching a pattern's match target from the bench id to the
/// bench's tags.
const TAG_PREFIX: &str = "tag:";

/// One selection pattern's decision: without the prefix the pattern
/// matches the entry's id ([`pattern_matches`]); a `tag:` prefix
/// switches the match target to the entry's tags — the anchors apply
/// within each tag, the entry matches when any of its tags matches,
/// and an entry with no tags never matches.
#[must_use]
pub fn pattern_selects(pattern: &str, id: &str, tags: &[String]) -> bool {
    match pattern.strip_prefix(TAG_PREFIX) {
        Some(tag_pattern) => tags.iter().any(|tag| pattern_matches(tag_pattern, tag)),
        None => pattern_matches(pattern, id),
    }
}

fn usage(err: &lexopt::Error) -> Error {
    Error::Usage(err.to_string())
}

/// Parse `--timer wall|cpu`. `cpu` needs the Unix thread CPU clock
/// (`CLOCK_THREAD_CPUTIME_ID`); on other platforms the flag is rejected
/// here instead of degrading to wall time in a run that asked for CPU
/// time.
fn parse_timer(raw: &str) -> Result<crate::types::Timer, Error> {
    let Some(timer) = crate::types::Timer::from_name(raw) else {
        return Err(Error::Usage(format!(
            "--timer must be wall or cpu, got `{raw}`"
        )));
    };
    #[cfg(not(unix))]
    if timer == crate::types::Timer::Cpu {
        return Err(Error::Usage(format!(
            "--timer cpu requires the Unix thread CPU clock, which this platform does not \
             provide, got `{raw}`"
        )));
    }
    Ok(timer)
}

fn parse_color(raw: &str) -> Result<ColorMode, Error> {
    match raw {
        "auto" => Ok(ColorMode::Auto),
        "always" => Ok(ColorMode::Always),
        "never" => Ok(ColorMode::Never),
        _ => Err(Error::Usage(format!(
            "--color must be auto, always, or never, got `{raw}`"
        ))),
    }
}

fn parse_count(flag: &str, raw: &str) -> Result<usize, Error> {
    raw.parse().map_err(|_| {
        Error::Usage(format!(
            "{flag} expects a non-negative integer, got `{raw}`"
        ))
    })
}

/// Parse one `--worker-env` entry: `KEY=VALUE` sets the variable for the
/// candidate worker, `KEY=` (empty value) clears it.
fn parse_worker_env(raw: &str) -> Result<crate::engine::WorkerEnv, Error> {
    let (key, value) = raw.split_once('=').ok_or_else(|| {
        Error::Usage(format!(
            "--worker-env expects KEY=VALUE or KEY= (clear), got `{raw}`"
        ))
    })?;
    if key.is_empty() {
        return Err(Error::Usage(format!(
            "--worker-env key must not be empty, got `{raw}`"
        )));
    }
    if key.starts_with(crate::engine::INTERNAL_ENV_PREFIX) {
        return Err(Error::Usage(format!(
            "--worker-env keys may not use the reserved internal prefix `{}`; these keys steer \
             the harness (layout copy, pad, RPC token, worker timer), not the bench environment, \
             got `{key}`",
            crate::engine::INTERNAL_ENV_PREFIX
        )));
    }
    Ok(crate::engine::WorkerEnv {
        key: key.to_owned(),
        value: if value.is_empty() { None } else { Some(value.to_owned()) },
    })
}

/// Parse one `--track-env` entry: a bare KEY whose current value the run
/// records. Setting a value is `--worker-env`'s job, and the internal
/// prefix stays reserved for the harness's own worker keys.
fn parse_track_env(raw: &str) -> Result<String, Error> {
    if raw.contains('=') {
        return Err(Error::Usage(format!(
            "--track-env expects a KEY (set values with --worker-env), got `{raw}`"
        )));
    }
    if raw.is_empty() {
        return Err(Error::Usage(format!(
            "--track-env key must not be empty, got `{raw}`"
        )));
    }
    if raw.starts_with(crate::engine::INTERNAL_ENV_PREFIX) {
        return Err(Error::Usage(format!(
            "--track-env keys may not use the reserved internal prefix `{}`; these keys steer the \
             harness, not the bench environment, got `{raw}`",
            crate::engine::INTERNAL_ENV_PREFIX
        )));
    }
    Ok(raw.to_owned())
}

/// Parse a percentage like `2` or `2%` into a fraction (`0.02`). The value
/// must lie in `(0, 100)` — or `[0, 100)` when `zero` is allowed.
fn parse_pct(flag: &str, raw: &str, zero: bool) -> Result<f64, Error> {
    let stripped = raw.strip_suffix('%').unwrap_or(raw);
    let pct: f64 = stripped.parse().map_err(|_| {
        Error::Usage(format!(
            "{flag} expects a percentage like `2` or `2%`, got `{raw}`"
        ))
    })?;
    if !pct.is_finite() || pct < 0.0 || !zero && pct == 0.0 || pct >= 100.0 {
        let range = if zero { "between 0 and 100" } else { "greater than 0 and less than 100" };
        return Err(Error::Usage(format!("{flag} must be {range}, got `{raw}`")));
    }
    Ok(pct / 100.0)
}

/// Parse a duration like `10ms`, `5s`, `1.5s`, `100us`, or a plain number
/// (seconds). NaN, infinities, non-positive, and out-of-range values are
/// rejected with a friendly error; `Duration::from_secs_f64` panics are
/// forbidden, so `try_from_secs_f64` is used.
fn parse_duration(flag: &str, raw: &str) -> Result<Duration, Error> {
    let numeric = |c: char| c.is_ascii_digit() || matches!(c, '.' | '+' | '-' | 'e' | 'E');
    let split = raw.find(|c: char| !numeric(c)).unwrap_or(raw.len());
    let (number, unit) = raw.split_at(split);
    let value: f64 = number.parse().map_err(|_| {
        Error::Usage(format!(
            "{flag} expects a duration like `10ms`, `5s`, `1.5s`, got `{raw}`"
        ))
    })?;
    let secs = match unit {
        "" | "s" => value,
        "ms" => value / 1_000.0,
        "us" | "µs" => value / 1_000_000.0,
        "ns" => value / 1_000_000_000.0,
        "m" => value * 60.0,
        _ => {
            return Err(Error::Usage(format!(
                "{flag}: unknown duration unit `{unit}` (supported: s, ms, us, ns, m)"
            )));
        },
    };
    if !secs.is_finite() || secs <= 0.0 {
        return Err(Error::Usage(format!(
            "{flag} must be a positive, finite duration, got `{raw}`"
        )));
    }
    Duration::try_from_secs_f64(secs)
        .map_err(|_| Error::Usage(format!("{flag}: duration out of range, got `{raw}`")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Cli, Error> {
        parse_from(args.iter().map(ToString::to_string))
    }

    fn usage_error(args: &[&str]) -> String {
        match parse(args) {
            Ok(_) => panic!("expected a usage error for {args:?}"),
            Err(Error::Usage(msg)) => msg,
            Err(err) => panic!("expected a usage error, got {err}"),
        }
    }

    #[test]
    fn defaults_match_design() {
        let cli = parse(&[]).expect("no args parse");
        assert_eq!(cli.slice, Duration::from_millis(5));
        assert_eq!(cli.precision, 0.02);
        assert_eq!(cli.confidence, 0.95);
        assert_eq!(cli.noise_threshold, 0.01);
        // Unset `--min-samples` leaves the Option empty; the solo floor
        // default of 16 resolves inside measure_config.
        assert_eq!(cli.min_samples, None);
        assert_eq!(cli.measure_config().min_samples, 16);
        // The pair knobs resolve cost-adaptively when unset.
        assert_eq!(cli.share_threshold, crate::report::DEFAULT_SHARE_THRESHOLD);
        assert_eq!(cli.layout_copies, None);
        assert_eq!(cli.confirm_draws, None);
        assert_eq!(cli.max_time, Duration::from_secs(10));
        assert_eq!(cli.color, ColorMode::Auto);
        assert!(cli.width.is_none() && !cli.wide);
        assert!(cli.filter.is_none() && !cli.help && !cli.list && !cli.quiet && !cli.no_ab);
    }

    #[test]
    fn flags_roundtrip() {
        let cli = parse(&[
            "sort",
            "--skip",
            "slow",
            "--json",
            "-",
            "--color",
            "never",
            "--quiet",
            "--compare",
            "latest",
            "--no-replay",
            "--no-resume",
            "--rerun",
            "quick",
            "--gc",
            "4",
        ])
        .expect("flags parse");
        assert_eq!(cli.filter.as_deref(), Some("sort"));
        assert_eq!(cli.skip, vec!["slow".to_owned()]);
        assert!(cli.quiet && cli.no_resume);
        assert_eq!(cli.json.as_deref(), Some("-"));
        assert_eq!(cli.color, ColorMode::Never);
        assert_eq!(cli.compare.as_deref(), Some("latest"));
        assert_eq!(cli.rerun.as_deref(), Some("quick"));
        assert_eq!(cli.gc, Some(4));
        assert!(cli.no_replay);
    }

    #[test]
    fn worker_env_forms() {
        let cli = parse(&[
            "--worker-env",
            "A=1",
            "--worker-env",
            "B=",
            "--worker-env",
            "C=x=y",
        ])
        .expect("worker env parses");
        assert_eq!(cli.worker_env, vec![
            crate::engine::WorkerEnv {
                key: "A".into(),
                value: Some("1".into())
            },
            crate::engine::WorkerEnv {
                key: "B".into(),
                value: None
            },
            crate::engine::WorkerEnv {
                key: "C".into(),
                value: Some("x=y".into())
            },
        ]);
        let msg = usage_error(&["--worker-env", "A"]);
        assert!(msg.contains("KEY=VALUE"), "{msg}");
        let msg = usage_error(&["--worker-env", "=1"]);
        assert!(msg.contains("key must not be empty"), "{msg}");
        let msg = usage_error(&["--worker-env", "__TOURBILLON_ARM_COPY=3"]);
        assert!(msg.contains("reserved internal prefix"), "{msg}");
        let msg = usage_error(&["--worker-env", "__TOURBILLON_X=1"]);
        assert!(msg.contains("reserved internal prefix"), "{msg}");
    }

    #[test]
    fn track_env_forms() {
        let cli = parse(&["--track-env", "ZSTD_SHAPE_NS", "--track-env", "ZSTD_SEEDS"])
            .expect("repeatable track-env parses");
        assert_eq!(cli.track_env, ["ZSTD_SHAPE_NS", "ZSTD_SEEDS"]);
        let msg = usage_error(&["--track-env", "A=1"]);
        assert!(msg.contains("--worker-env"), "{msg}");
        let msg = usage_error(&["--track-env", ""]);
        assert!(msg.contains("must not be empty"), "{msg}");
        let msg = usage_error(&["--track-env", "__TOURBILLON_PAD"]);
        assert!(msg.contains("reserved internal prefix"), "{msg}");
    }

    #[test]
    fn layout_copies_forms() {
        let cli = parse(&["--layout-copies", "8"]).expect("max copies parse");
        assert_eq!(cli.layout_copies, Some(8));
        let cli = parse(&["--layout-copies", "0"]).expect("0 disables");
        assert_eq!(cli.layout_copies, Some(0));
        let msg = usage_error(&["--layout-copies", "9"]);
        assert!(msg.contains("--layout-copies must be at most 8"), "{msg}");
        let msg = usage_error(&["--layout-copies", "x"]);
        assert!(msg.contains("non-negative integer"), "{msg}");
    }

    #[test]
    fn confirm_draws_forms() {
        assert_eq!(Cli::default().confirm_draws, None);
        let cli = parse(&["--confirm-draws", "16"]).expect("max draws parse");
        assert_eq!(cli.confirm_draws, Some(16));
        let cli = parse(&["--confirm-draws", "0"]).expect("0 disables");
        assert_eq!(cli.confirm_draws, Some(0));
        let msg = usage_error(&["--confirm-draws", "17"]);
        assert!(msg.contains("--confirm-draws must be at most 16"), "{msg}");
        let msg = usage_error(&["--confirm-draws", "x"]);
        assert!(msg.contains("non-negative integer"), "{msg}");
    }

    #[test]
    fn width_and_wide_forms() {
        let cli = parse(&["--width", "120", "--wide"]).expect("flags parse");
        assert_eq!(cli.width, Some(120));
        assert!(cli.wide);
        let msg = usage_error(&["--width", "0"]);
        assert!(msg.contains("--width must be at least 1 column"), "{msg}");
        let msg = usage_error(&["--width", "x"]);
        assert!(msg.contains("non-negative integer"), "{msg}");
    }

    #[test]
    fn min_samples_forms() {
        let cli = parse(&["--min-samples", "32"]).expect("floor parses");
        assert_eq!(cli.min_samples, Some(32));
        assert_eq!(
            cli.measure_config().min_samples,
            32,
            "an explicit floor rides MeasureConfig like the other measurement knobs"
        );
        let cli = parse(&["--min-samples", "0"]).expect("0 disables");
        assert_eq!(cli.min_samples, Some(0));
        assert_eq!(cli.measure_config().min_samples, 0);
        let msg = usage_error(&["--min-samples", "x"]);
        assert!(msg.contains("non-negative integer"), "{msg}");
    }

    #[test]
    fn no_ab_flag_parses() {
        let cli = parse(&["--no-ab"]).expect("--no-ab parses");
        assert!(cli.no_ab);
        // Analysis-only: the flag never touches the measurement knobs.
        assert_eq!(
            cli.measure_config(),
            Cli::default().measure_config(),
            "--no-ab must not change the cache key"
        );
    }

    #[test]
    fn list_and_json_are_mutually_exclusive() {
        let msg = usage_error(&["--list", "--json", "-"]);
        assert!(msg.contains("--list"), "{msg}");
        assert!(msg.contains("JSON run document"), "{msg}");
        let msg = usage_error(&["--list", "--json", "run.json"]);
        assert!(msg.contains("cannot write a JSON run document"), "{msg}");
    }

    #[test]
    fn help_flag() {
        let cli = parse(&["--help"]).expect("--help parses");
        assert!(cli.help);
    }

    #[test]
    fn version_flag_parses() {
        assert!(!Cli::default().version);
        let cli = parse(&["--version"]).expect("--version parses");
        assert!(cli.version);
        assert!(!cli.help);
        // Analysis-only: the flag never reaches the measurement knobs.
        assert_eq!(
            cli.measure_config(),
            Cli::default().measure_config(),
            "--version must not change the cache key"
        );
    }

    #[test]
    fn rejects_multiple_positional_filters() {
        let msg = usage_error(&["a", "b"]);
        assert!(msg.contains("only one filter pattern"), "{msg}");
    }

    #[test]
    fn skip_accumulates_in_order() {
        let cli = parse(&["--skip", "slow", "--skip", "tiny"]).expect("repeatable skip parses");
        assert_eq!(cli.skip, vec!["slow".to_owned(), "tiny".to_owned()]);
    }

    #[test]
    fn tag_pattern_forms_parse_into_their_flags() {
        let cli = parse(&["tag:smoke", "--list"]).expect("positional tag pattern parses");
        assert_eq!(cli.filter.as_deref(), Some("tag:smoke"));
        assert!(cli.list);
        let cli = parse(&["--skip", "tag:slow", "--rerun", "tag:nightly"])
            .expect("skip and rerun tag patterns parse");
        assert_eq!(cli.skip, vec!["tag:slow".to_owned()]);
        assert_eq!(cli.rerun.as_deref(), Some("tag:nightly"));
    }

    #[test]
    fn no_fail_on_regressed_flag() {
        assert!(!Cli::default().no_fail_on_regressed);
        let cli = parse(&["--no-fail-on-regressed"]).expect("flag parses");
        assert!(cli.no_fail_on_regressed);
    }

    #[test]
    fn compare_bin_parses_and_conflicts_with_compare() {
        assert_eq!(Cli::default().compare_bin, None);
        let cli = parse(&["--compare-bin", "/builds/old/bench"]).expect("path parses");
        assert_eq!(cli.compare_bin.as_deref(), Some("/builds/old/bench"));
        let msg = usage_error(&["--compare", "latest", "--compare-bin", "/x"]);
        assert!(msg.contains("only one of them"), "{msg}");
    }

    #[test]
    fn max_suite_time_forms() {
        assert_eq!(Cli::default().max_suite_time, None);
        let cli = parse(&["--max-suite-time", "90s"]).expect("90s parses");
        assert_eq!(cli.max_suite_time, Some(Duration::from_secs(90)));
        let cli = parse(&["--max-suite-time", "2m"]).expect("2m parses");
        assert_eq!(cli.max_suite_time, Some(Duration::from_secs(120)));
        for raw in ["0", "-1s", "nan", "inf", "abc"] {
            assert!(parse(&["--max-suite-time", raw]).is_err(), "{raw}");
        }
    }

    #[test]
    fn pattern_matching_honors_anchors() {
        use crate::cli::pattern_matches as m;
        // Unanchored: plain substring, so `foo/10000` matches `foo/100000`.
        assert!(m("foo/10000", "foo/100000"));
        assert!(m("foo/10000", "pre/foo/10000/post"));
        // Anchors stop the over-match.
        assert!(!m("foo/10000$", "foo/100000"));
        assert!(m("foo/10000$", "pre/foo/10000"));
        assert!(m("^foo", "foo/100000"));
        assert!(!m("^foo", "pre/foo"));
        assert!(m("^foo/10000$", "foo/10000"));
        assert!(!m("^foo/10000$", "foo/100000"));
        assert!(!m("^foo$", "foo/10000"));
        // Anchor-only and empty patterns match every id.
        assert!(m("", "foo/10000"));
        assert!(m("^", "foo/10000"));
        assert!(m("$", "foo/10000"));
        assert!(m("^$", "foo/10000"));
        // A bare `$` in the middle stays literal: substring semantics.
        assert!(m("1000$0", "foo/1000$0"));
        assert!(!m("1000$0", "foo/100000"));
    }

    #[test]
    fn tag_patterns_switch_the_match_target() {
        use crate::cli::pattern_selects as s;
        let tags =
            |tags: &[&str]| -> Vec<String> { tags.iter().map(|&tag| tag.to_owned()).collect() };
        // A tag pattern matches any of the entry's tags, never its id.
        assert!(s("tag:slow", "sort/quick", &tags(&["slow"])));
        assert!(s("tag:slow", "sort/quick", &tags(&["fast", "slow"])));
        assert!(!s("tag:slow", "sort/quick", &tags(&["fast"])));
        assert!(!s("tag:slow", "tag:slow", &[]));
        // Anchors apply within each tag.
        assert!(s("tag:^sl", "sort/quick", &tags(&["slow"])));
        assert!(s("tag:ow$", "sort/quick", &tags(&["slow"])));
        assert!(!s("tag:^sl$", "sort/quick", &tags(&["slow"])));
        assert!(s("tag:^slow$", "sort/quick", &tags(&["slow"])));
        // Untagged entries never match a tag pattern, the empty one
        // included; a tagged entry matches the empty tag pattern.
        assert!(!s("tag:", "sort/quick", &[]));
        assert!(s("tag:", "sort/quick", &tags(&["slow"])));
        // Without the prefix the pattern matches the id as before.
        assert!(s("quick", "sort/quick", &[]));
        assert!(!s("quick", "sort/insertion", &tags(&["quick"])));
    }

    #[test]
    fn rejects_unknown_flags() {
        let msg = usage_error(&["--warm-up-time", "3s"]);
        assert!(msg.contains("unexpected argument"), "{msg}");
    }

    #[test]
    fn cargo_bench_marker_is_accepted() {
        let cli = parse(&["--bench", "--precision", "10"]).expect("--bench is a no-op");
        assert_eq!(cli.precision, 0.10);
        assert!(cli.filter.is_none());
    }

    #[test]
    fn duration_forms() {
        let cli = parse(&["--max-time", "5s"]).expect("5s");
        assert_eq!(cli.max_time, Duration::from_secs(5));
        let cli = parse(&["--max-time", "1.5s"]).expect("1.5s");
        assert_eq!(cli.max_time, Duration::from_millis(1500));
        let cli = parse(&["--max-time", "10ms"]).expect("10ms");
        assert_eq!(cli.max_time, Duration::from_millis(10));
        let cli = parse(&["--max-time", "5"]).expect("plain seconds");
        assert_eq!(cli.max_time, Duration::from_secs(5));
        let cli = parse(&["--max-time", "100us"]).expect("100us");
        assert_eq!(cli.max_time, Duration::from_micros(100));
        let cli = parse(&["--max-time", "2m"]).expect("2m");
        assert_eq!(cli.max_time, Duration::from_secs(120));
    }

    #[test]
    fn rejects_degenerate_durations() {
        for raw in ["0", "0s", "-1s", "nan", "inf", "abc", "10xs", "1e400s", ""] {
            let msg = usage_error(&["--max-time", raw]);
            assert_ne!(msg, "");
        }
    }

    #[test]
    fn slice_has_a_floor() {
        assert!(parse(&["--slice", "50us"]).is_err());
        let cli = parse(&["--slice", "100us"]).expect("100us is the floor");
        assert_eq!(cli.slice, Duration::from_micros(100));
    }

    #[test]
    fn share_threshold_forms() {
        // A bare number, a percent sign, and 0 all parse; 0 annotates
        // every measured share, so it is allowed like --noise-threshold's.
        let cli = parse(&["--share-threshold", "2"]).expect("bare percent");
        assert_eq!(cli.share_threshold, 0.02);
        let cli = parse(&["--share-threshold", "10%"]).expect("percent sign");
        assert_eq!(cli.share_threshold, 0.10);
        let cli = parse(&["--share-threshold", "0"]).expect("zero disables the band");
        assert_eq!(cli.share_threshold, 0.0);
        for raw in ["-1", "nan", "inf", "100", "1e400", "abc"] {
            let msg = usage_error(&["--share-threshold", raw]);
            assert_ne!(msg, "", "{raw} must be rejected");
        }
        // Analysis-only: the knob never reaches the measurement config
        // behind config_hash.
        let with = parse(&["--share-threshold", "50"]).expect("parse");
        assert_eq!(
            with.measure_config(),
            parse(&[]).expect("defaults").measure_config()
        );
    }

    #[test]
    fn timer_forms() {
        // The default is the wall clock, and the flag round-trips.
        assert_eq!(
            parse(&[]).expect("defaults").timer,
            crate::types::Timer::Wall
        );
        let cli = parse(&["--timer", "wall"]).expect("wall parses");
        assert_eq!(cli.timer, crate::types::Timer::Wall);
        let msg = usage_error(&["--timer", "monotonic"]);
        assert!(msg.contains("wall or cpu"), "{msg}");
        // The timer is a measurement knob: switching it changes the
        // cache key, so a CPU-time run never resumes wall records.
        #[cfg(unix)]
        {
            let cpu = parse(&["--timer", "cpu"]).expect("cpu parses on unix");
            assert_eq!(cpu.timer, crate::types::Timer::Cpu);
            assert_ne!(
                cpu.measure_config(),
                parse(&[]).expect("defaults").measure_config()
            );
        }
    }

    #[test]
    fn percent_forms() {
        let cli = parse(&["--precision", "2"]).expect("bare percent");
        assert_eq!(cli.precision, 0.02);
        let cli = parse(&["--confidence", "97%"]).expect("percent sign");
        assert_eq!(cli.confidence, 0.97);
        let cli = parse(&["--noise-threshold", "0"]).expect("noise allows zero");
        assert_eq!(cli.noise_threshold, 0.0);
    }

    #[test]
    fn rejects_degenerate_percents() {
        for flag in ["--precision", "--confidence", "--noise-threshold"] {
            for raw in ["-1", "nan", "inf", "101", "1e400"] {
                assert!(parse(&[flag, raw]).is_err(), "{flag} {raw}");
            }
        }
        // Precision and confidence must be strictly positive.
        assert!(parse(&["--precision", "0"]).is_err());
        assert!(parse(&["--confidence", "0%"]).is_err());
        assert!(parse(&["--precision", "abc"]).is_err());
    }

    #[test]
    fn measure_config_carries_the_knobs() {
        let cli = parse(&[
            "--slice",
            "1ms",
            "--precision",
            "1%",
            "--max-time",
            "3s",
            "--min-samples",
            "8",
        ])
        .expect("knobs parse");
        let cfg = cli.measure_config();
        assert_eq!(cfg.slice_ns, 1_000_000);
        assert_eq!(cfg.precision, 0.01);
        assert_eq!(cfg.max_time_ns, 3_000_000_000);
        assert_eq!(cfg.confidence, 0.95);
        assert_eq!(cfg.noise_threshold, 0.01);
        assert_eq!(cfg.min_samples, 8);
        assert_eq!(cfg.timer_resolution_ns, 0);
    }
}
