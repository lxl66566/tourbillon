//! Interleaved A/B comparison: worker RPC and pairing (DESIGN section 5).

use std::{
    fmt,
    io::{self, BufRead, BufReader, Write},
    path::Path,
    process::{Child, ChildStdin, Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant, SystemTime},
};

use serde_json::{Value, json};

use super::{clock, probe, rusage, stats};
use crate::{
    error::Error,
    types::{
        AbOutcome, BenchFn, CompareMode, ComparisonOutcome, Confirmation, InconclusiveReason,
        MeasureConfig, SampleSet, Verdict,
    },
};

/// argv marker for worker mode: `<bench-binary> __tourbillon-worker <index>`
/// makes the child serve the RPC for the benchmark at registry index
/// `<index>`. argv parsing stays with the dispatch side.
pub const WORKER_ARG: &str = "__tourbillon-worker";

/// Line-JSON protocol version, exchanged in both directions at startup.
/// Version 2 adds the canonical bench id to the `hello` handshake: each
/// side verifies it, so a plan index can never silently address the
/// wrong bench body (DESIGN section 5.1). A version mismatch selects
/// the loaded fallback, never an unverified pairing.
const PROTOCOL_VERSION: u64 = 2;

/// One environment override applied to a spawned worker: set `key` to
/// `value`, or remove `key` from the child's environment when `value`
/// is `None`. Driven by `--worker-env`, these let a replay comparison
/// diverge the candidate's runtime configuration from the cached
/// baseline while the binary bytes stay identical.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerEnv {
    pub key: String,
    pub value: Option<String>,
}

/// Internal environment key carrying the random layout pad on spawned
/// workers. Never routed through the public [`WorkerEnv`] API: the pad
/// is applied by the spawn sites after the user overrides, and the
/// `__TOURBILLON_` prefix cannot collide with a sane `--worker-env` key.
const LAYOUT_PAD_KEY: &str = "__TOURBILLON_LAYOUT_PAD";

/// Maximum layout pad length in bytes: one page, the placement-relevant
/// granularity of the initial stack offset.
const LAYOUT_PAD_MAX: u16 = 4096;

/// RNG for the per-draw layout pad (Mytkowicz 2009): environment size
/// shifts the initial stack and everything below it, so an equal
/// random-length pad on both workers of a draw samples the intra-page
/// placement component that ASLR's page-granular shifts never touch.
/// Both workers of one draw share the drawn length (the pair stays
/// fair); each draw draws a fresh length. Xorshift64 with a Stafford
/// mix13 on the output, hand-rolled to keep the dependency set fixed.
#[derive(Debug)]
pub struct LayoutPadRng {
    state: u64,
}

impl LayoutPadRng {
    /// One RNG per run, seeded from the wall clock. A zero state would
    /// lock xorshift at zero, so the low bit is forced on.
    #[must_use]
    pub fn from_clock() -> Self {
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos() as u64);
        Self { state: nanos | 1 }
    }

    /// Exact-state seam for tests.
    #[must_use]
    pub fn from_state(state: u64) -> Self {
        Self {
            state: state.max(1),
        }
    }

    /// Pad length of one draw, a byte count in `0..=LAYOUT_PAD_MAX`.
    pub fn next_pad_len(&mut self) -> u16 {
        self.state ^= self.state << 13;
        self.state ^= self.state >> 7;
        self.state ^= self.state << 17;
        let mixed = self.state.wrapping_mul(0x2545_f491_4f6c_dd1d);
        // u64 modulo 4097 (one page, zero included) leaves a bias far
        // below timer noise.
        (mixed % (u64::from(LAYOUT_PAD_MAX) + 1)) as u16
    }
}

/// Parent-side reply timeout. Exceeding it means the child crashed or
/// hung; aborting beats waiting (DESIGN section 3).
const READ_TIMEOUT: Duration = Duration::from_secs(30);

/// RPC message discriminants (DESIGN section 5.1). Plain strings on the
/// wire; the enum keeps command dispatch exhaustive at compile time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Msg {
    Hello,
    Probe,
    Run,
    Done,
    Ping,
    ProbeResult,
    Sample,
    Pong,
    Error,
}

impl Msg {
    fn from_wire(kind: &str) -> Option<Self> {
        Some(match kind {
            "hello" => Msg::Hello,
            "probe" => Msg::Probe,
            "run" => Msg::Run,
            "done" => Msg::Done,
            "ping" => Msg::Ping,
            "probe_result" => Msg::ProbeResult,
            "sample" => Msg::Sample,
            "pong" => Msg::Pong,
            "error" => Msg::Error,
            _ => return None,
        })
    }

    fn to_wire(self) -> &'static str {
        match self {
            Msg::Hello => "hello",
            Msg::Probe => "probe",
            Msg::Run => "run",
            Msg::Done => "done",
            Msg::Ping => "ping",
            Msg::ProbeResult => "probe_result",
            Msg::Sample => "sample",
            Msg::Pong => "pong",
            Msg::Error => "error",
        }
    }
}

/// Child-process endpoint of the comparison RPC: line-JSON over stdio
/// pipes. Dropping the endpoint kills the child.
pub struct Worker {
    child: Child,
    stdin: ChildStdin,
    replies: mpsc::Receiver<io::Result<String>>,
    label: String,
}

impl Worker {
    /// Spawn a worker subprocess for one side of a comparison. The child
    /// runs `exe` in worker mode for the benchmark at `bench_index` and
    /// must complete the version and bench-id handshake before the
    /// endpoint is usable: the child serves the body of `bench_id`, and a
    /// desynced index is rejected instead of silently pairing wrong
    /// bodies. `env` overrides the child's environment (see [`WorkerEnv`]);
    /// `pad_len` additionally applies the per-draw layout pad (see
    /// [`LayoutPadRng`]) — both workers of a draw pass the same length.
    pub fn spawn(
        exe: &Path,
        bench_index: usize,
        bench_id: &str,
        env: &[WorkerEnv],
        pad_len: Option<u16>,
    ) -> Result<Worker, Error> {
        let mut command = worker_command(exe, bench_index, env, pad_len);
        let mut child = command.spawn()?;
        let stdin = child.stdin.take().expect("stdin was piped");
        let stdout = child.stdout.take().expect("stdout was piped");
        let (tx, replies) = mpsc::channel();
        let mut worker = Worker {
            child,
            stdin,
            replies,
            label: exe.display().to_string(),
        };
        // Watchdog: a dedicated reader thread turns blocking pipe reads
        // into a channel recv_timeout, the only portable deadline for a
        // child pipe. Killing the child closes the pipe and ends the
        // thread.
        thread::Builder::new()
            .name("worker-replies".to_owned())
            .spawn(move || read_loop(stdout, &tx))
            // worker is dropped on the error path, killing the child.
            .map_err(Error::from)?;
        worker.handshake(bench_id)?;
        Ok(worker)
    }

    /// Override the diagnostic label, e.g. "candidate" / "baseline".
    pub fn set_label(&mut self, label: &str) {
        self.label = label.into();
    }

    fn fail(&self, msg: impl fmt::Display) -> Error {
        Error::Worker(format!("worker {}: {msg}", self.label))
    }

    fn handshake(&mut self, bench_id: &str) -> Result<(), Error> {
        self.send(&json!({
            "type": Msg::Hello.to_wire(),
            "version": PROTOCOL_VERSION,
            "bench_id": bench_id,
        }))?;
        let reply = self.recv()?;
        let ok = reply.get("type").and_then(Value::as_str) == Some(Msg::Hello.to_wire())
            && reply.get("version").and_then(Value::as_u64) == Some(PROTOCOL_VERSION)
            && reply.get("bench_id").and_then(Value::as_str) == Some(bench_id);
        if !ok {
            return Err(Error::Protocol(format!(
                "hello handshake mismatch for bench `{bench_id}`: {reply}"
            )));
        }
        Ok(())
    }

    fn send(&mut self, msg: &Value) -> Result<(), Error> {
        let mut line = serde_json::to_string(msg).expect("Value serializes");
        line.push('\n');
        self.stdin
            .write_all(line.as_bytes())
            .and_then(|()| self.stdin.flush())
            .map_err(|err| self.fail(format!("stdin write failed: {err}")))
    }

    fn recv(&mut self) -> Result<Value, Error> {
        let line = match self.replies.recv_timeout(READ_TIMEOUT) {
            Ok(Ok(line)) => line,
            Ok(Err(err)) => {
                return Err(self.fail(format!("stdout read failed: {err}")));
            },
            Err(mpsc::RecvTimeoutError::Timeout) => {
                return Err(self.fail(format!("no reply within {} s", READ_TIMEOUT.as_secs())));
            },
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err(
                    self.fail("stdout closed before a reply arrived (child crashed or exited)")
                );
            },
        };
        serde_json::from_str(&line).map_err(|err| self.fail(format!("malformed reply: {err}")))
    }

    fn expect(&self, reply: &Value, want: Msg) -> Result<(), Error> {
        let kind = reply.get("type").and_then(Value::as_str);
        if kind == Some(want.to_wire()) {
            return Ok(());
        }
        if kind == Some(Msg::Error.to_wire()) {
            let msg = reply
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("no message");
            return Err(self.fail(format!("reported error: {msg}")));
        }
        Err(self.fail(format!("expected {} reply, got {reply}", want.to_wire())))
    }

    fn u64_field(&self, reply: &Value, field: &str) -> Result<u64, Error> {
        reply
            .get(field)
            .and_then(Value::as_u64)
            .ok_or_else(|| self.fail(format!("reply missing u64 field {field:?}: {reply}")))
    }

    /// Ask the worker to probe for a `slice_ns` slice; returns its chosen
    /// iteration count. `resolution_ns` is the parent's measured clock
    /// granularity (engine `clock` module): the worker runs on the same
    /// machine, and its probe clamps timings by it instead of a constant.
    fn probe(&mut self, slice_ns: u64, resolution_ns: u64) -> Result<u64, Error> {
        self.send(&json!({
            "type": Msg::Probe.to_wire(),
            "slice_ns": slice_ns,
            "resolution_ns": resolution_ns,
        }))?;
        let reply = self.recv()?;
        self.expect(&reply, Msg::ProbeResult)?;
        self.u64_field(&reply, "iters")
    }

    /// Time one sample of `iters` executions on the worker.
    fn run(&mut self, iters: u64) -> Result<u64, Error> {
        self.send(&json!({
            "type": Msg::Run.to_wire(),
            "iters": iters,
        }))?;
        let reply = self.recv()?;
        self.expect(&reply, Msg::Sample)?;
        self.u64_field(&reply, "ns")
    }

    /// Ask the worker to exit its serve loop.
    fn done(&mut self) -> Result<(), Error> {
        self.send(&json!({ "type": Msg::Done.to_wire() }))
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Build the worker command: `exe` in worker mode for the benchmark at
/// `bench_index`, with the user's `--worker-env` overrides and the
/// per-draw layout pad applied after them. The pad sets [`LAYOUT_PAD_KEY`]
/// to `pad_len` filler bytes; it never routes through the public
/// [`WorkerEnv`] API.
fn worker_command(
    exe: &Path,
    bench_index: usize,
    env: &[WorkerEnv],
    pad_len: Option<u16>,
) -> Command {
    let mut command = Command::new(exe);
    command
        .arg(WORKER_ARG)
        .arg(bench_index.to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped());
    for entry in env {
        match &entry.value {
            Some(value) => {
                command.env(&entry.key, value);
            },
            None => {
                command.env_remove(&entry.key);
            },
        }
    }
    if let Some(len) = pad_len {
        command.env(LAYOUT_PAD_KEY, "X".repeat(usize::from(len)));
    }
    command
}

/// Forward the child's stdout lines to the parent. Ends at EOF, on a read
/// error, or once the receiving side is gone.
fn read_loop(stdout: std::process::ChildStdout, tx: &mpsc::Sender<io::Result<String>>) {
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break, // EOF: child exited
            Ok(_) => {
                if line.trim().is_empty() {
                    continue;
                }
                if tx.send(Ok(line.clone())).is_err() {
                    break; // parent side dropped
                }
            },
            Err(err) => {
                let _ = tx.send(Err(err));
                break;
            },
        }
    }
}

/// Child side of the comparison RPC (DESIGN sections 5.1 and 8): read
/// line-JSON commands from `reader`, execute them against the bench body
/// `f`, write one line-JSON reply per command to `writer`.
///
/// `bench_id` is the canonical id of the served bench: the `hello`
/// handshake must address exactly that id, so a parent passing a wrong
/// plan index is rejected here instead of serving the wrong body. A
/// mismatch aborts with Err and an error reply, so a desynced parent can
/// never hang the child.
///
/// Commands: `hello {version, bench_id}` (version and bench-id
/// handshake, first), `probe {slice_ns}`, `run {iters}`, `ping`; `done`
/// or EOF ends the loop with Ok. An unknown or malformed command gets an
/// error reply and aborts with Err. The probe doubles as warm-up (DESIGN
/// section 4.1): its timing rounds run `f` before the paired samples
/// start.
pub fn worker_serve(
    mut reader: impl BufRead,
    mut writer: impl Write,
    bench_id: &str,
    f: BenchFn<'_>,
) -> Result<(), Error> {
    // Timing closure around the erased body, mirroring the solo flow.
    let mut measure = |iters: u64| time_n(iters, f);
    let mut line = String::new();

    // Version and bench-id handshake, both directions, before any
    // command.
    match read_command(&mut reader, &mut line) {
        Ok(None) => return Ok(()), // EOF: parent closed the stream
        Ok(Some(cmd)) => {
            let ok = cmd.get("type").and_then(Value::as_str) == Some(Msg::Hello.to_wire())
                && cmd.get("version").and_then(Value::as_u64) == Some(PROTOCOL_VERSION);
            if !ok {
                return Err(serve_error(
                    &mut writer,
                    format!("hello handshake mismatch: {cmd}"),
                ));
            }
            match cmd.get("bench_id").and_then(Value::as_str) {
                Some(addressed) if addressed == bench_id => {},
                addressed => {
                    return Err(serve_error(
                        &mut writer,
                        format!(
                            "bench id mismatch: handshake addresses {addressed:?}, this worker \
                             serves `{bench_id}`"
                        ),
                    ));
                },
            }
        },
        Err(err) => return Err(serve_error(&mut writer, err.to_string())),
    }
    write_reply(
        &mut writer,
        &json!({
            "type": Msg::Hello.to_wire(),
            "version": PROTOCOL_VERSION,
            "bench_id": bench_id,
        }),
    )?;

    loop {
        let cmd = match read_command(&mut reader, &mut line) {
            Ok(None) => return Ok(()), // EOF
            Ok(Some(cmd)) => cmd,
            Err(err) => return Err(serve_error(&mut writer, err.to_string())),
        };
        match cmd
            .get("type")
            .and_then(Value::as_str)
            .and_then(Msg::from_wire)
        {
            Some(Msg::Probe) => {
                let Some(slice_ns) = cmd.get("slice_ns").and_then(Value::as_u64) else {
                    return Err(serve_error(
                        &mut writer,
                        format!("probe command missing u64 slice_ns: {cmd}"),
                    ));
                };
                // Optional since protocol version 2: a parent that does
                // not measure its clock leaves the probe clamp at the
                // fine-clock floor.
                let resolution_ns = cmd
                    .get("resolution_ns")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let iters = probe::probe(
                    &mut measure,
                    slice_ns,
                    clock::probe_min_timing_ns(resolution_ns),
                );
                write_reply(
                    &mut writer,
                    &json!({
                        "type": Msg::ProbeResult.to_wire(),
                        "iters": iters,
                    }),
                )?;
            },
            Some(Msg::Run) => {
                let Some(iters) = cmd.get("iters").and_then(Value::as_u64) else {
                    return Err(serve_error(
                        &mut writer,
                        format!("run command missing u64 iters: {cmd}"),
                    ));
                };
                let ns = measure(iters);
                write_reply(
                    &mut writer,
                    &json!({
                        "type": Msg::Sample.to_wire(),
                        "ns": ns,
                    }),
                )?;
            },
            Some(Msg::Done) => return Ok(()),
            Some(Msg::Ping) => {
                write_reply(&mut writer, &json!({ "type": Msg::Pong.to_wire() }))?;
            },
            _ => {
                return Err(serve_error(&mut writer, format!("unknown command: {cmd}")));
            },
        }
    }
}

/// Read one line-JSON command. `Ok(None)` is EOF; malformed JSON is an
/// error. Blank lines are tolerated.
fn read_command(reader: &mut impl BufRead, line: &mut String) -> Result<Option<Value>, Error> {
    loop {
        line.clear();
        let n = reader
            .read_line(line)
            .map_err(|err| Error::Worker(format!("command stream read failed: {err}")))?;
        if n == 0 {
            return Ok(None);
        }
        if line.trim().is_empty() {
            continue;
        }
        return serde_json::from_str(line)
            .map_err(|err| Error::Worker(format!("malformed JSON command: {err}")));
    }
}

fn write_reply(writer: &mut impl Write, msg: &Value) -> Result<(), Error> {
    let mut line = serde_json::to_string(msg).expect("Value serializes");
    line.push('\n');
    writer
        .write_all(line.as_bytes())
        .and_then(|()| writer.flush())
        .map_err(|err| Error::Worker(format!("reply write failed: {err}")))
}

/// Reply with an error message and hand the error back to the caller.
/// The reply is best effort: the stream may already be broken.
fn serve_error(writer: &mut impl Write, msg: String) -> Error {
    let err = Error::Worker(msg);
    let mut line = serde_json::to_string(&json!({
        "type": Msg::Error.to_wire(),
        "message": err.to_string(),
    }))
    .expect("Value serializes");
    line.push('\n');
    let _ = writer
        .write_all(line.as_bytes())
        .and_then(|()| writer.flush());
    err
}

/// One side of a live pair stream.
pub(super) trait SampleClient {
    /// Time one sample of `iters` executions, in ns.
    fn sample(&mut self, iters: u64) -> Result<u64, Error>;
    /// Ask the side to exit its serve loop.
    fn finish(&mut self) -> Result<(), Error>;
}

impl SampleClient for Worker {
    fn sample(&mut self, iters: u64) -> Result<u64, Error> {
        self.run(iters)
    }

    fn finish(&mut self) -> Result<(), Error> {
        self.done()
    }
}

/// An in-process arm of a cross-implementation pair (DESIGN section
/// 5.5): a plain callable timed in this process, the local counterpart
/// of a [`Worker`]. Sampling cannot fail, so the type only adapts the
/// infallible timing loop to the [`SampleClient`] seam.
struct LocalBody<'a> {
    f: BenchFn<'a>,
}

impl SampleClient for LocalBody<'_> {
    fn sample(&mut self, iters: u64) -> Result<u64, Error> {
        Ok(time_n(iters, self.f))
    }

    fn finish(&mut self) -> Result<(), Error> {
        Ok(())
    }
}

/// Time `iters` executions of `f`, in ns: the timing loop shared by the
/// solo flow, the worker serve loop, and the in-process arm pairing.
fn time_n(iters: u64, f: BenchFn<'_>) -> u64 {
    let start = Instant::now();
    for _ in 0..iters {
        f();
    }
    start.elapsed().as_nanos() as u64
}

/// One collected pair: both sides' sample times for `iters` executions.
pub(super) struct Pair {
    /// Candidate-side sample, ns.
    pub cand_ns: u64,
    /// Baseline-side sample, ns.
    pub base_ns: u64,
}

/// Pair stream consumed by the stopping loop: each item is one finished
/// `(candidate, baseline)` pair; `None` ends the stream. The seam keeps
/// the stopping logic testable against synthetic streams while the live
/// implementation only carries worker plumbing.
pub(super) trait PairSource {
    fn next_pair(&mut self) -> Result<Option<Pair>, Error>;
}

/// Live pair stream over two sample clients. The request order alternates
/// every pair (candidate, baseline then baseline, candidate, ...) so order
/// asymmetry cancels over the run (DESIGN section 5.2). The two sides may
/// run at different iteration counts: each side's `sample` call passes
/// its own count, so asymmetric arms pair without forcing a shared one.
pub(super) struct AlternatingPairs<A, B> {
    cand: A,
    base: B,
    cand_iters: u64,
    base_iters: u64,
    pair_index: usize,
}

impl<A: SampleClient, B: SampleClient> PairSource for AlternatingPairs<A, B> {
    fn next_pair(&mut self) -> Result<Option<Pair>, Error> {
        let (cand_ns, base_ns) = if self.pair_index % 2 == 0 {
            let c = self.cand.sample(self.cand_iters)?;
            let b = self.base.sample(self.base_iters)?;
            (c, b)
        } else {
            let b = self.base.sample(self.base_iters)?;
            let c = self.cand.sample(self.cand_iters)?;
            (c, b)
        };
        self.pair_index += 1;
        Ok(Some(Pair { cand_ns, base_ns }))
    }
}

/// Pairs collected between stopping checks; the smallest batch for which
/// the t-distribution is defined (DESIGN section 5.3).
const BATCH_PAIRS: usize = 4;

/// Tukey trimming on paired diffs engages only above this many pairs:
/// fences on a handful of values are unstable, so short runs use the raw
/// diffs.
const TRIM_MIN_PAIRS: usize = 16;

/// Interleaved paired comparison over two live worker children (DESIGN
/// sections 5.2-5.3, replay-interleave mode).
///
/// Each side probes its own binary and the pair loop runs at the smaller
/// iteration count. `diff = candidate - baseline` in per-iteration ns:
/// negative means the candidate is faster. The outcome's side labels are
/// empty; the caller fills the identity labels (fingerprint or binary
/// identity). The wall clock for the cap accumulates both sides' sample
/// durations (probe rounds are warm-up and do not count), mirroring the
/// solo seam, so synthetic pair values drive the cap in tests.
pub fn compare_live(
    mut a_child: Worker,
    mut b_child: Worker,
    cfg: &MeasureConfig,
) -> Result<ComparisonOutcome, Error> {
    a_child.set_label("candidate");
    b_child.set_label("baseline");
    let a_iters = a_child.probe(cfg.slice_ns, cfg.timer_resolution_ns)?;
    let b_iters = b_child.probe(cfg.slice_ns, cfg.timer_resolution_ns)?;
    // Fixed iteration count shared by both sides for every sample, so
    // paired diffs are comparable (tango's design).
    let iters = a_iters.min(b_iters).max(1);
    let mut pairs = AlternatingPairs {
        cand: a_child,
        base: b_child,
        cand_iters: iters,
        base_iters: iters,
        pair_index: 0,
    };
    let outcome = pair_loop(&mut pairs, iters, iters, cfg);
    // Graceful shutdown; the outcome stands even if a side already died,
    // and Drop still kills both children.
    let _ = pairs.cand.finish();
    let _ = pairs.base.finish();
    outcome.map(|stats| ComparisonOutcome {
        a: String::new(),
        b: String::new(),
        diff_mean: stats.diff_mean,
        pct: percent(stats.diff_mean, stats.base_mean),
        ci: stats.ci,
        confidence: cfg.confidence,
        verdict: stats.verdict,
        mode: CompareMode::ReplayInterleave,
        inconclusive_reason: stats.inconclusive_reason,
        confirmation: None,
        pairs: stats.pairs,
        iters,
        a_samples: stats.cand_ns,
        b_samples: stats.base_ns,
    })
}

/// Interleaved paired measurement of two in-process callables (DESIGN
/// section 5.5): the cross-implementation A/B primitive. Both arms probe
/// their own bodies independently, so asymmetric arms run at their own
/// iteration counts; per-pair diffs are per-iteration normalized, so
/// drift cancels exactly as in the worker-based replay interleave. The
/// pair alternates request order per pair and stops under the same
/// sequential rules as a comparison.
///
/// `a` is the candidate and `b` the baseline of the pair; the diff sign
/// convention matches `compare_live` (negative diff means the candidate
/// is faster). Label fields are left empty; the dispatch layer fills the
/// pair and arm ids.
#[must_use]
pub fn compare_arms(a: BenchFn<'_>, b: BenchFn<'_>, cfg: &MeasureConfig) -> AbOutcome {
    let min_timing = clock::probe_min_timing_ns(cfg.timer_resolution_ns);
    let cand_iters = probe::probe(&mut |iters| time_n(iters, a), cfg.slice_ns, min_timing);
    let base_iters = probe::probe(&mut |iters| time_n(iters, b), cfg.slice_ns, min_timing);
    // Kernel-time window: the interleaved sampling, after the arm probes
    // (warm-up, DESIGN section 4.5).
    let usage_before = rusage::Snapshot::take();
    let mut pairs = AlternatingPairs {
        cand: LocalBody { f: a },
        base: LocalBody { f: b },
        cand_iters,
        base_iters,
        pair_index: 0,
    };
    // In-process pair sampling has no failure mode: the source error path
    // belongs to worker children. An internal invariant may assert.
    let stats =
        pair_loop(&mut pairs, cand_iters, base_iters, cfg).expect("in-process pairs cannot fail");
    let sampled_wall_ns = stats
        .cand_ns
        .iter()
        .chain(&stats.base_ns)
        .fold(0u64, |acc, ns| acc.saturating_add(*ns));
    let mut cand_acc = stats::Welford::new();
    cand_acc.extend(
        &stats
            .cand_ns
            .iter()
            .map(|&ns| ns as f64 / cand_iters as f64)
            .collect::<Vec<f64>>(),
    );
    let cand_mean = cand_acc.mean();
    let cand_ci = match stats::t_interval(
        cand_mean,
        cand_acc.variance(),
        cand_acc.count(),
        cfg.confidence,
    ) {
        Ok(ci) => ci,
        Err(_) => (cand_mean, cand_mean),
    };
    AbOutcome {
        id: String::new(),
        candidate: String::new(),
        baseline: String::new(),
        cand_iters,
        base_iters,
        cand_mean,
        cand_ci,
        diff_mean: stats.diff_mean,
        pct: percent(stats.diff_mean, stats.base_mean),
        ci: stats.ci,
        confidence: cfg.confidence,
        verdict: stats.verdict,
        inconclusive_reason: stats.inconclusive_reason,
        confirmation: None,
        pairs: stats.pairs,
        cand_samples: stats.cand_ns,
        base_samples: stats.base_ns,
        kernel_share: rusage::kernel_share(usage_before, rusage::Snapshot::take(), sampled_wall_ns),
    }
}

/// Cross-session fallback comparison (DESIGN section 5, loaded mode):
/// Welch t-interval on the stored baseline's raw samples against the
/// fresh candidate run's raw samples, per-iteration normalized. No
/// pairing is possible, so cross-session machine drift is not cancelled;
/// every report surface must label the outcome low-confidence
/// (`mode: LoadedCrossSession`).
///
/// `a` is the candidate (fresh) sample set, `b` the baseline; the sign
/// convention matches `compare_live`. `pairs` is the smaller sample
/// count, the comparable volume. The sides may have been measured with
/// different iteration counts; `iters` in the outcome reports the
/// candidate's. Fewer than two samples on either side degenerate the
/// interval to the point difference, and an interval overlapping the
/// noise band has no verdict: there is no further sampling to sharpen
/// it, so both report `Inconclusive`.
#[must_use]
pub fn compare_loaded(a: &SampleSet, b: &SampleSet, cfg: &MeasureConfig) -> ComparisonOutcome {
    let per_iter = |set: &SampleSet| {
        let iters = set.iters.max(1) as f64;
        set.ns
            .iter()
            .map(move |&ns| ns as f64 / iters)
            .collect::<Vec<f64>>()
    };
    let mut cand = stats::Welford::new();
    cand.extend(&per_iter(a));
    let mut base = stats::Welford::new();
    base.extend(&per_iter(b));
    let diff_mean = cand.mean() - base.mean();
    let ci = match stats::welch_interval(&cand, &base, cfg.confidence) {
        Ok(w) => (w.lo, w.hi),
        Err(_) => (diff_mean, diff_mean),
    };
    let base_mean = base.mean();
    let threshold = cfg.noise_threshold * base_mean.abs();
    let verdict = verdict_from_ci(ci, threshold).unwrap_or(Verdict::Inconclusive);
    ComparisonOutcome {
        a: String::new(),
        b: String::new(),
        diff_mean,
        pct: percent(diff_mean, base_mean),
        ci,
        confidence: cfg.confidence,
        verdict,
        mode: CompareMode::LoadedCrossSession,
        // No sequential sampling happened, so no cap can be named; the
        // verdict stands without a stop reason.
        inconclusive_reason: None,
        confirmation: None,
        pairs: a.ns.len().min(b.ns.len()),
        iters: a.iters,
        // The stored sample sets are the raw data of this mode: the
        // outcome carries them per side, in sample order.
        a_samples: a.ns.clone(),
        b_samples: b.ns.clone(),
    }
}

/// Collected result of a sequential pair loop: the shared statistics of
/// both interleaved measurement paths, before the caller wraps them into
/// a `ComparisonOutcome` (worker pairs) or an `AbOutcome` (in-process
/// pairs). `cand_ns`/`base_ns` are the raw wall times per pair.
#[derive(Debug)]
pub(super) struct PairStats {
    pub verdict: Verdict,
    /// Stop reason when `verdict` is `Inconclusive`: `Some(Cap)` when the
    /// sampling cap fired, `None` otherwise (an exhausted source has no
    /// further sampling to wait for, so the loop never records the cap
    /// for it).
    pub inconclusive_reason: Option<InconclusiveReason>,
    /// Mean per-iteration diff (candidate minus baseline), ns.
    pub diff_mean: f64,
    pub ci: (f64, f64),
    /// Baseline per-iteration mean over the pairs, ns.
    pub base_mean: f64,
    pub pairs: usize,
    pub cand_ns: Vec<u64>,
    pub base_ns: Vec<u64>,
}

/// Sequential pair loop over an injected source (DESIGN sections
/// 5.2-5.3): collect one batch of pairs, then check the stopping rules
/// against the t-CI on the per-iteration diffs. Each side's sample is
/// normalized by its own iteration count (`cand_iters`/`base_iters`,
/// equal in the worker path, independent for cross-implementation
/// pairs), so asymmetric arms pair per-iteration. Stopping rules, in
/// DESIGN order:
///
/// 1. Precision reached (CI half-width under the target relative to the baseline mean) or early
///    verdict (CI entirely outside the noise band): stop with the verdict implied by the CI
///    position. An ambiguous CI (overlapping a band edge) stops nothing; the loop samples on until
///    the CI settles or the cap fires.
/// 2. Hard cap on accumulated sample time: stop with `Inconclusive`, never silently pretending
///    confidence.
///
/// A zero baseline mean degenerates the noise band to a point (threshold
/// 0: any CI entirely below or above zero is a verdict) and leaves the
/// precision ratio undefined, so only the early-verdict rule can stop
/// the loop.
fn pair_loop(
    src: &mut dyn PairSource,
    cand_iters: u64,
    base_iters: u64,
    cfg: &MeasureConfig,
) -> Result<PairStats, Error> {
    let (div_cand, div_base) = (cand_iters.max(1) as f64, base_iters.max(1) as f64);
    let mut d: Vec<f64> = Vec::new();
    let mut a_ns: Vec<u64> = Vec::new();
    let mut b_ns: Vec<u64> = Vec::new();
    let mut cand_acc = stats::Welford::new();
    let mut base_acc = stats::Welford::new();
    let mut elapsed_ns = 0u64;
    let mut cap_hit = false;
    let verdict = 'stop: loop {
        for _ in 0..BATCH_PAIRS {
            let Some(pair) = src.next_pair()? else {
                // Source exhausted: verdict from whatever CI exists.
                break 'stop assess(&d, &base_acc, cfg)
                    .0
                    .unwrap_or(Verdict::Inconclusive);
            };
            d.push(pair.cand_ns as f64 / div_cand - pair.base_ns as f64 / div_base);
            a_ns.push(pair.cand_ns);
            b_ns.push(pair.base_ns);
            cand_acc.push(pair.cand_ns as f64 / div_cand);
            base_acc.push(pair.base_ns as f64 / div_base);
            elapsed_ns = elapsed_ns
                .saturating_add(pair.cand_ns)
                .saturating_add(pair.base_ns);
        }
        let (verdict, ci, abs_base) = assess(&d, &base_acc, cfg);
        match verdict {
            Some(v @ (Verdict::Improved | Verdict::Regressed)) => break 'stop v,
            Some(Verdict::Unchanged) if (ci.1 - ci.0) / 2.0 < cfg.precision * abs_base => {
                break 'stop Verdict::Unchanged;
            },
            _ => {},
        }
        if elapsed_ns > cfg.max_time_ns {
            cap_hit = true;
            break 'stop Verdict::Inconclusive;
        }
    };
    let (diff_mean, ci) = diff_estimate(&d, cfg.confidence, cfg.timer_resolution_ns as f64);
    Ok(PairStats {
        verdict,
        inconclusive_reason: cap_hit.then_some(InconclusiveReason::Cap),
        diff_mean,
        ci,
        base_mean: base_acc.mean(),
        pairs: d.len(),
        cand_ns: a_ns,
        base_ns: b_ns,
    })
}

/// One stopping check: the (possibly trimmed) point estimate and CI on the
/// paired diffs, the absolute baseline per-iteration mean, and the
/// verdict implied by the CI position relative to the noise band.
fn assess(
    d: &[f64],
    base_acc: &stats::Welford,
    cfg: &MeasureConfig,
) -> (Option<Verdict>, (f64, f64), f64) {
    let (_, ci) = diff_estimate(d, cfg.confidence, cfg.timer_resolution_ns as f64);
    let abs_base = base_acc.mean().abs();
    let threshold = cfg.noise_threshold * abs_base;
    (verdict_from_ci(ci, threshold), ci, abs_base)
}

/// Point estimate and t-CI for the paired diffs. Up to `TRIM_MIN_PAIRS`
/// raw diffs feed the interval; above that the diffs are symmetrically
/// Tukey-trimmed, and both the reported mean and the CI use the trimmed
/// set. `iqr_floor_ns` is one measured timer tick, so sub-resolution
/// noise on near-constant diffs cannot collapse the fences.
fn diff_estimate(d: &[f64], confidence: f64, iqr_floor_ns: f64) -> (f64, (f64, f64)) {
    let mut sorted = d.to_vec();
    sorted.sort_by(f64::total_cmp);
    let (lo, hi) = if sorted.len() > TRIM_MIN_PAIRS {
        stats::tukey_trim(&sorted, iqr_floor_ns)
    } else {
        (0, sorted.len())
    };
    let mut acc = stats::Welford::new();
    acc.extend(&sorted[lo..hi]);
    let mean = acc.mean();
    let ci = match stats::t_interval(mean, acc.variance(), acc.count(), confidence) {
        Ok(ci) => ci,
        // Fewer than two kept diffs: the interval is undefined, report the
        // point estimate; the caller keeps sampling or exits at the cap.
        Err(_) => (mean, mean),
    };
    (mean, ci)
}

/// Verdict implied by the CI position relative to the noise band (DESIGN
/// section 5.3): entirely below `-threshold` (candidate faster),
/// entirely above `+threshold`, or entirely inside the band. A CI
/// overlapping a band edge settles nothing and returns `None`.
fn verdict_from_ci(ci: (f64, f64), threshold: f64) -> Option<Verdict> {
    if ci.1 < -threshold {
        Some(Verdict::Improved)
    } else if ci.0 > threshold {
        Some(Verdict::Regressed)
    } else if ci.0 >= -threshold && ci.1 <= threshold {
        Some(Verdict::Unchanged)
    } else {
        None
    }
}

/// Percent effect relative to the baseline mean. A zero baseline mean
/// leaves the percent undefined; report 0 alongside the signed diff.
fn percent(diff_mean: f64, base_mean: f64) -> f64 {
    if base_mean == 0.0 { 0.0 } else { diff_mean / base_mean * 100.0 }
}

/// Fraction of `max_time_ns` a first draw may cost to earn a
/// confirmation draw.
const CONFIRM_BUDGET_DIVISOR: u64 = 4;

/// Fixed spawn-cost floor added to the first draw's wall time in the
/// confirmation budget: the redraw pays two process spawns (exec,
/// dynamic linking, plan construction, handshake) on top of the
/// repeated measurement.
const SPAWN_FLOOR_NS: u64 = 30_000_000;

/// Magnitude tolerance of the confirmation: the two draws agree when
/// `|pct1 - pct2| <= CONFIRM_MAGNITUDE_TOL * max(|pct1|, |pct2|)`
/// (magnitudes within a factor of about two). Placement bias perturbs
/// both the sign and the magnitude of the effect, while genuine effects
/// are magnitude-stable across draws, so sign agreement alone would
/// keep a verdict whose headline number is placement-dependent. A zero
/// baseline mean degenerates both percents to zero, and zero against
/// zero agrees under this rule, leaving verdict equality to decide.
const CONFIRM_MAGNITUDE_TOL: f64 = 0.5;

/// One confirmation draw's reply: the second measurement's verdict and
/// the fields the magnitude check compares.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ConfirmDraw {
    pub verdict: Verdict,
    /// Percent effect of the second draw.
    pub pct: f64,
    /// t-interval on the second draw's diff, `(lo, hi)`.
    pub ci: (f64, f64),
}

impl From<&ComparisonOutcome> for ConfirmDraw {
    fn from(outcome: &ComparisonOutcome) -> Self {
        Self {
            verdict: outcome.verdict,
            pct: outcome.pct,
            ci: outcome.ci,
        }
    }
}

impl From<&AbOutcome> for ConfirmDraw {
    fn from(outcome: &AbOutcome) -> Self {
        Self {
            verdict: outcome.verdict,
            pct: outcome.pct,
            ci: outcome.ci,
        }
    }
}

/// Settle a change verdict against an independent code-layout draw.
///
/// The per-process placement of the two bodies is a fixed effect: identical
/// machine code at two addresses has measured from about one percent to a
/// 1.9x difference. Interleaving cancels drift, and more pairs only tighten
/// the CI around a biased mean. A change verdict (`Improved`/`Regressed`)
/// is therefore confirmed when `redraw`, the same measurement in a fresh
/// process (a new address-space placement), reproduces both its verdict
/// and its magnitude; any other reply downgrades it to `Inconclusive`.
/// `Unchanged` and `Inconclusive` stand as measured.
///
/// The returned record tells what happened ([`Confirmation`]); the caller
/// derives the settled verdict from it. `None` means no confirmation was
/// attempted. The confirmation costs one more draw plus two process
/// spawns, so it runs only while the first draw's wall time (probes
/// included; the redraw repeats the probe) plus [`SPAWN_FLOOR_NS`] stays
/// within `max_time_ns / CONFIRM_BUDGET_DIVISOR`: light bodies always
/// confirm, and an expensive draw keeps its single-draw verdict instead
/// of doubling a long measurement.
pub fn confirm_verdict(
    first: Verdict,
    first_pct: f64,
    first_cost_ns: u64,
    cfg: &MeasureConfig,
    redraw: impl FnOnce() -> Result<ConfirmDraw, Error>,
) -> Option<Confirmation> {
    if !matches!(first, Verdict::Improved | Verdict::Regressed) {
        return None;
    }
    if first_cost_ns.saturating_add(SPAWN_FLOOR_NS) > cfg.max_time_ns / CONFIRM_BUDGET_DIVISOR {
        return Some(Confirmation::Skipped);
    }
    match redraw() {
        // The failure is environmental (spawn, protocol, worker crash):
        // it decides nothing about the verdict, which stands.
        Err(err) => Some(Confirmation::Failed {
            reason: err.to_string(),
        }),
        Ok(second) => {
            let magnitudes_agree = (second.pct - first_pct).abs()
                <= CONFIRM_MAGNITUDE_TOL * first_pct.abs().max(second.pct.abs());
            Some(if second.verdict == first && magnitudes_agree {
                Confirmation::Confirmed {
                    second_pct: second.pct,
                    second_ci: second.ci,
                }
            } else {
                Confirmation::Unconfirmed {
                    second_verdict: second.verdict,
                    second_pct: second.pct,
                    second_ci: second.ci,
                }
            })
        },
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)] // test assertions on valid inputs
mod tests {
    use std::{
        collections::HashMap,
        ffi::{OsStr, OsString},
        io::Cursor,
    };

    use super::*;

    /// Run the serve loop over an in-memory command script; returns the
    /// reply lines and the loop result.
    fn serve(script: &str, bench_id: &str, f: BenchFn<'_>) -> (Vec<Value>, Result<(), Error>) {
        let mut out = Vec::new();
        let result = worker_serve(Cursor::new(script.to_owned()), &mut out, bench_id, f);
        let replies: Vec<Value> = String::from_utf8(out)
            .expect("serve wrote utf-8")
            .lines()
            .map(|line| serde_json::from_str(line).expect("serve wrote line-JSON"))
            .collect();
        (replies, result)
    }

    fn kind(reply: &Value) -> &str {
        reply.get("type").and_then(Value::as_str).expect("typed")
    }

    #[test]
    fn serve_handshake_probe_run_done() {
        let script = concat!(
            "{\"type\":\"hello\",\"version\":2,\"bench_id\":\"prog\"}\n",
            "{\"type\":\"probe\",\"slice_ns\":1000}\n",
            "{\"type\":\"run\",\"iters\":3}\n",
            "{\"type\":\"done\"}\n",
        );
        let mut body = || {};
        let (replies, result) = serve(script, "prog", &mut body);
        result.expect("serve ended cleanly on done");
        assert_eq!(replies.len(), 3);
        assert_eq!(kind(&replies[0]), "hello");
        assert_eq!(replies[0]["version"], 2);
        // The hello reply identifies the served bench, so the parent can
        // verify the pairing (DESIGN section 5.1).
        assert_eq!(replies[0]["bench_id"], "prog");
        assert_eq!(kind(&replies[1]), "probe_result");
        // A no-op body reports sub-microsecond timings, so the probe
        // clamps to the minimum and picks one iteration.
        assert_eq!(replies[1]["iters"], 1);
        assert_eq!(kind(&replies[2]), "sample");
        assert!(replies[2]["ns"].as_u64().is_some(), "{:?}", replies[2]);
    }

    #[test]
    fn serve_probe_primes_first_call_lazy_init() {
        // The first body call busy-waits 3 ms against a 1 ms slice, then
        // the body is nanosecond-scale. The probe's priming round absorbs
        // the one-time init and reports an iteration count sized for the
        // steady state; judging the slice from the first call alone
        // would collapse the worker's probe to one iteration.
        let mut first = true;
        let mut body = move || {
            if first {
                first = false;
                let deadline = Instant::now() + Duration::from_millis(3);
                while Instant::now() < deadline {}
            }
        };
        let script = concat!(
            "{\"type\":\"hello\",\"version\":2,\"bench_id\":\"lazy\"}\n",
            "{\"type\":\"probe\",\"slice_ns\":1000000}\n",
            "{\"type\":\"done\"}\n",
        );
        let (replies, result) = serve(script, "lazy", &mut body);
        result.expect("serve ended cleanly on done");
        assert_eq!(replies.len(), 2);
        assert_eq!(kind(&replies[1]), "probe_result");
        let iters = replies[1]["iters"].as_u64().expect("iters");
        assert!(iters > 1, "probe collapsed to iters={iters}");
    }

    #[test]
    fn serve_ping_then_eof() {
        let script = concat!(
            "{\"type\":\"hello\",\"version\":2,\"bench_id\":\"prog\"}\n",
            "{\"type\":\"ping\"}\n",
            "{\"type\":\"ping\"}\n",
        );
        let mut body = || {};
        let (replies, result) = serve(script, "prog", &mut body);
        result.expect("serve ended cleanly on EOF");
        assert_eq!(replies.len(), 3);
        assert_eq!(kind(&replies[1]), "pong");
        assert_eq!(kind(&replies[2]), "pong");
    }

    #[test]
    fn serve_rejects_unknown_command() {
        let script = concat!(
            "{\"type\":\"hello\",\"version\":2,\"bench_id\":\"prog\"}\n",
            "{\"type\":\"bogus\"}\n",
        );
        let mut body = || {};
        let (replies, result) = serve(script, "prog", &mut body);
        let Err(Error::Worker(msg)) = &result else {
            panic!("expected a worker error, got {result:?}");
        };
        assert!(msg.contains("unknown command"), "{msg}");
        assert_eq!(kind(replies.last().expect("error reply written")), "error");
    }

    #[test]
    fn serve_rejects_version_mismatch() {
        let script = "{\"type\":\"hello\",\"version\":3,\"bench_id\":\"prog\"}\n";
        let mut body = || {};
        let (replies, result) = serve(script, "prog", &mut body);
        let Err(Error::Worker(msg)) = &result else {
            panic!("expected a worker error, got {result:?}");
        };
        assert!(msg.contains("handshake"), "{msg}");
        assert_eq!(kind(replies.last().expect("error reply written")), "error");
    }

    #[test]
    fn serve_rejects_wrong_bench_id() {
        // A parent addressing a different bench id must never get this
        // worker's body: the guard is what makes a desynced plan index a
        // loud failure instead of a silently mispaired comparison.
        let script = "{\"type\":\"hello\",\"version\":2,\"bench_id\":\"other/bench\"}\n";
        let mut body = || {};
        let (replies, result) = serve(script, "prog", &mut body);
        let Err(Error::Worker(msg)) = &result else {
            panic!("expected a worker error, got {result:?}");
        };
        assert!(msg.contains("bench id mismatch"), "{msg}");
        assert!(msg.contains("other/bench"), "{msg}");
        assert!(msg.contains("prog"), "{msg}");
        assert_eq!(kind(replies.last().expect("error reply written")), "error");
        assert!(replies.len() == 1, "no hello reply before the guard fires");
    }

    #[test]
    fn serve_rejects_malformed_json() {
        let script = "this is not json\n";
        let mut body = || {};
        let (replies, result) = serve(script, "prog", &mut body);
        let Err(Error::Worker(msg)) = &result else {
            panic!("expected a worker error, got {result:?}");
        };
        assert!(msg.contains("malformed"), "{msg}");
        assert_eq!(kind(replies.last().expect("error reply written")), "error");
    }

    // Pair-loop fixtures.

    fn cfg(max_time_ns: u64) -> MeasureConfig {
        MeasureConfig {
            slice_ns: 1_000,
            precision: 0.02,
            confidence: 0.95,
            max_time_ns,
            noise_threshold: 0.01,
            timer_resolution_ns: 0,
        }
    }

    fn assert_close(actual: f64, expected: f64, rel: f64) {
        assert!(
            (actual - expected).abs() <= rel * expected.abs(),
            "actual {actual}, expected {expected}"
        );
    }

    /// Precomputed (candidate, baseline) pair stream.
    struct MockSource {
        pairs: Vec<(u64, u64)>,
        pos: usize,
    }

    impl PairSource for MockSource {
        fn next_pair(&mut self) -> Result<Option<Pair>, Error> {
            if self.pos >= self.pairs.len() {
                return Ok(None);
            }
            let (cand_ns, base_ns) = self.pairs[self.pos];
            self.pos += 1;
            Ok(Some(Pair { cand_ns, base_ns }))
        }
    }

    /// SampleClient recording the global request order across both sides.
    struct RecordingClient {
        name: &'static str,
        ns: u64,
        log: std::rc::Rc<std::cell::RefCell<Vec<&'static str>>>,
    }

    impl SampleClient for RecordingClient {
        fn sample(&mut self, _iters: u64) -> Result<u64, Error> {
            self.log.borrow_mut().push(self.name);
            Ok(self.ns)
        }

        fn finish(&mut self) -> Result<(), Error> {
            Ok(())
        }
    }

    #[test]
    fn early_accept_on_obvious_difference() {
        // Constant -200 ns per-iter diff, noise band 10 ns: the CI is a
        // point below the band, so the early-verdict rule stops after one
        // batch.
        let mut src = MockSource {
            pairs: vec![(800, 1000); 1000],
            pos: 0,
        };
        let out = pair_loop(&mut src, 1, 1, &cfg(u64::MAX)).unwrap();
        assert_eq!(out.pairs, 4);
        assert_eq!(out.verdict, Verdict::Improved);
        // Raw paired samples, in pair order.
        assert_eq!(out.cand_ns, vec![800; 4]);
        assert_eq!(out.base_ns, vec![1000; 4]);
        // Sign convention: candidate - baseline, negative = faster.
        assert_close(out.diff_mean, -200.0, 1e-12);
        assert_close(percent(out.diff_mean, out.base_mean), -20.0, 1e-12);
        assert!(out.ci.1 < -10.0, "CI {out:?}");
    }

    #[test]
    fn precision_stop_needs_a_tight_ci() {
        // Tiny jitter around a zero diff: the CI lands inside the noise
        // band immediately and meets the precision target, so one batch
        // is enough.
        let mut src = MockSource {
            pairs: vec![(1001, 1000), (999, 1000), (1002, 1000), (998, 1000)],
            pos: 0,
        };
        let out = pair_loop(&mut src, 1, 1, &cfg(u64::MAX)).unwrap();
        assert_eq!(out.verdict, Verdict::Unchanged);
        assert_eq!(out.pairs, 4);
        assert_close(out.diff_mean, 0.0, 1e-12);
        assert_close(percent(out.diff_mean, out.base_mean), 0.0, 1e-12);
    }

    #[test]
    fn precision_stop_after_multiple_batches() {
        // Noisy first batch leaves the CI straddling the band edge, so
        // the loop samples on until the CI shrinks inside the band and
        // under the precision target.
        let mut pairs = vec![(970, 1000), (1030, 1000), (970, 1000), (1030, 1000)];
        pairs.extend(std::iter::repeat_n((1000, 1000), 96));
        let mut src = MockSource { pairs, pos: 0 };
        let out = pair_loop(&mut src, 1, 1, &cfg(u64::MAX)).unwrap();
        assert_eq!(out.verdict, Verdict::Unchanged);
        assert_eq!(out.pairs, 16);
        assert_close(out.diff_mean, 0.0, 1e-12);
    }

    #[test]
    fn wall_time_cap_reports_inconclusive() {
        // Alternating +-1000 ns diffs keep the CI ambiguous; 8000 ns of
        // accumulated sample time exceeds the 7999 ns cap after the
        // first batch.
        let mut src = MockSource {
            pairs: vec![(0, 1000), (2000, 1000), (0, 1000), (2000, 1000)],
            pos: 0,
        };
        let out = pair_loop(&mut src, 1, 1, &cfg(7_999)).unwrap();
        assert_eq!(out.verdict, Verdict::Inconclusive);
        assert_eq!(out.pairs, 4);
        assert_close(out.diff_mean, 0.0, 1e-12);
    }

    #[test]
    fn asymmetric_iteration_counts_normalize_per_side() {
        // The candidate runs 10 iterations per sample, the baseline 20:
        // equal per-iteration work (1000 ns) must pair to a zero diff
        // despite the different raw sample scales.
        let mut src = MockSource {
            pairs: vec![(10_000, 20_000); 1000],
            pos: 0,
        };
        let out = pair_loop(&mut src, 10, 20, &cfg(u64::MAX)).unwrap();
        assert_eq!(out.verdict, Verdict::Unchanged);
        assert_close(out.diff_mean, 0.0, 1e-12);
        assert_close(percent(out.diff_mean, out.base_mean), 0.0, 1e-12);
        assert_eq!(out.cand_ns, vec![10_000; 4]);
        assert_eq!(out.base_ns, vec![20_000; 4]);

        // A genuinely slower candidate (1200 vs 1000 ns/iter) regresses
        // even across the asymmetric iteration counts.
        let mut src = MockSource {
            pairs: vec![(12_000, 20_000); 1000],
            pos: 0,
        };
        let out = pair_loop(&mut src, 10, 20, &cfg(u64::MAX)).unwrap();
        assert_eq!(out.verdict, Verdict::Regressed);
        assert_close(out.diff_mean, 200.0, 1e-12);
        assert_close(percent(out.diff_mean, out.base_mean), 20.0, 1e-12);
    }

    #[test]
    fn compare_arms_probes_and_verdicts_real_bodies() {
        // Two genuinely different implementations timed for real in this
        // process: the candidate spins ~60 µs per call, the baseline
        // ~150 µs. Each arm probes independently, so the iteration
        // counts differ, and the verdict sign follows the
        // candidate/baseline convention; swapping the arms flips it.
        let spin = |micros: u64| {
            move || {
                let deadline = Instant::now() + Duration::from_micros(micros);
                while Instant::now() < deadline {}
                std::hint::black_box(0u64);
            }
        };
        let arms_cfg = MeasureConfig {
            slice_ns: 1_000_000,
            precision: 0.02,
            confidence: 0.95,
            max_time_ns: 5_000_000,
            noise_threshold: 0.25,
            timer_resolution_ns: 0,
        };
        let mut cand = spin(60);
        let mut base = spin(150);
        let out = compare_arms(&mut cand, &mut base, &arms_cfg);
        assert_eq!(out.verdict, Verdict::Improved);
        assert_eq!(out.pairs, 4, "a 2.5x difference settles in one batch");
        assert!(out.cand_iters > 1, "probe collapsed: {}", out.cand_iters);
        assert!(out.base_iters > 1, "probe collapsed: {}", out.base_iters);
        assert!(
            out.cand_iters > out.base_iters,
            "the slower arm must probe to fewer iterations: {}",
            out.base_iters
        );
        // diff = candidate - baseline, so the implied baseline mean is
        // cand_mean - diff; the candidate must be the faster arm.
        assert!(
            out.cand_mean < out.cand_mean - out.diff_mean,
            "candidate {} vs implied baseline {}",
            out.cand_mean,
            out.cand_mean - out.diff_mean
        );
        assert_eq!(out.cand_samples.len(), out.pairs);
        assert_eq!(out.base_samples.len(), out.pairs);
        assert!(out.pct < -50.0, "pct {}", out.pct);
        assert_eq!(out.id, "", "labels are filled by the dispatch layer");
        // Swapping the arms flips the sign and the verdict.
        let mut cand = spin(150);
        let mut base = spin(60);
        let swapped = compare_arms(&mut cand, &mut base, &arms_cfg);
        assert_eq!(swapped.verdict, Verdict::Regressed);
        assert!(swapped.pct > 50.0, "pct {}", swapped.pct);
    }

    #[test]
    fn exhausted_stream_verdicts_from_last_ci() {
        // The stream ends mid-batch with the CI still straddling the band
        // edge; the verdict falls back to Inconclusive on the last CI.
        let mut src = MockSource {
            pairs: vec![
                (970, 1000),
                (1030, 1000),
                (970, 1000),
                (1030, 1000),
                (1000, 1000),
                (1000, 1000),
            ],
            pos: 0,
        };
        let out = pair_loop(&mut src, 1, 1, &cfg(u64::MAX)).unwrap();
        assert_eq!(out.pairs, 6);
        assert_eq!(out.verdict, Verdict::Inconclusive);
    }

    #[test]
    fn request_order_alternates_per_pair() {
        use std::{cell::RefCell, rc::Rc};

        let log = Rc::new(RefCell::new(Vec::new()));
        let pairs = AlternatingPairs {
            cand: RecordingClient {
                name: "A",
                ns: 1000,
                log: Rc::clone(&log),
            },
            base: RecordingClient {
                name: "B",
                ns: 1000,
                log: Rc::clone(&log),
            },
            cand_iters: 1,
            base_iters: 1,
            pair_index: 0,
        };
        let mut pairs = pairs;
        for _ in 0..4 {
            pairs.next_pair().unwrap().unwrap();
        }
        assert_eq!(*log.borrow(), ["A", "B", "B", "A", "A", "B", "B", "A"]);
    }

    #[test]
    fn confirm_verdict_keeps_non_change_verdicts_without_redraw() {
        for verdict in [Verdict::Unchanged, Verdict::Inconclusive] {
            let record = confirm_verdict(verdict, 1.0, 0, &cfg(10_000), || {
                panic!("no confirmation draw for {verdict:?}")
            });
            assert_eq!(record, None);
        }
    }

    #[test]
    fn confirm_verdict_skips_expensive_draws() {
        // The budget gate compares the first draw's wall time plus the
        // spawn floor against a quarter of the cap: the redraw pays one
        // more draw plus two process spawns on top of the first.
        let skipped = confirm_verdict(
            Verdict::Regressed,
            1.0,
            30_000_001,
            &cfg(240_000_000),
            || panic!("no confirmation draw"),
        );
        assert_eq!(skipped, Some(Confirmation::Skipped));
        let attempted = confirm_verdict(
            Verdict::Regressed,
            1.0,
            29_999_999,
            &cfg(240_000_000),
            || {
                Ok(ConfirmDraw {
                    verdict: Verdict::Unchanged,
                    pct: 0.0,
                    ci: (0.0, 0.0),
                })
            },
        );
        assert!(
            matches!(attempted, Some(Confirmation::Unconfirmed { .. })),
            "{attempted:?}"
        );
    }

    #[test]
    fn confirm_verdict_requires_the_same_verdict_on_redraw() {
        let draw = |verdict, pct| ConfirmDraw {
            verdict,
            pct,
            ci: (pct - 0.2, pct + 0.2),
        };
        for (second, expected) in [
            (
                draw(Verdict::Regressed, 1.6),
                Some(Confirmation::Confirmed {
                    second_pct: 1.6,
                    second_ci: (1.6 - 0.2, 1.6 + 0.2),
                }),
            ),
            (
                draw(Verdict::Improved, -1.6),
                Some(Confirmation::Unconfirmed {
                    second_verdict: Verdict::Improved,
                    second_pct: -1.6,
                    second_ci: (-1.6 - 0.2, -1.6 + 0.2),
                }),
            ),
            (
                draw(Verdict::Unchanged, 0.0),
                Some(Confirmation::Unconfirmed {
                    second_verdict: Verdict::Unchanged,
                    second_pct: 0.0,
                    second_ci: (-0.2, 0.2),
                }),
            ),
        ] {
            let record =
                confirm_verdict(Verdict::Regressed, 1.6, 0, &cfg(240_000_000), || Ok(second));
            assert_eq!(record, expected, "second draw {second:?}");
        }
    }

    #[test]
    fn confirm_verdict_requires_magnitude_agreement() {
        let confirm = |first_pct, second_pct| {
            confirm_verdict(Verdict::Regressed, first_pct, 0, &cfg(240_000_000), || {
                Ok(ConfirmDraw {
                    verdict: Verdict::Regressed,
                    pct: second_pct,
                    ci: (second_pct - 0.2, second_pct + 0.2),
                })
            })
        };
        // Same verdict, magnitudes within the tolerance: confirmed.
        for (first_pct, second_pct) in [(1.6, 1.1), (2.0, 3.9), (-3.0, -4.4)] {
            assert!(
                matches!(
                    confirm(first_pct, second_pct),
                    Some(Confirmation::Confirmed { .. })
                ),
                "{first_pct} vs {second_pct} must agree"
            );
        }
        // Same verdict, magnitudes beyond the tolerance: downgraded.
        for (first_pct, second_pct) in [(1.6, 0.4), (2.0, 6.1), (-3.0, -10.0), (1.0, 0.0)] {
            assert!(
                matches!(
                    confirm(first_pct, second_pct),
                    Some(Confirmation::Unconfirmed { .. })
                ),
                "{first_pct} vs {second_pct} must disagree"
            );
        }
        // Both percents degenerate to zero (a zero baseline mean):
        // verdict equality alone decides.
        let record = confirm_verdict(Verdict::Improved, 0.0, 0, &cfg(240_000_000), || {
            Ok(ConfirmDraw {
                verdict: Verdict::Improved,
                pct: 0.0,
                ci: (0.0, 0.0),
            })
        });
        assert_eq!(
            record,
            Some(Confirmation::Confirmed {
                second_pct: 0.0,
                second_ci: (0.0, 0.0)
            })
        );
    }

    #[test]
    fn confirm_verdict_records_a_failed_draw() {
        let record = confirm_verdict(Verdict::Improved, 1.0, 0, &cfg(240_000_000), || {
            Err(Error::Worker("crashed".to_owned()))
        });
        let Some(Confirmation::Failed { reason }) = &record else {
            panic!("expected a failed record, got {record:?}");
        };
        assert!(reason.contains("crashed"), "{reason}");
    }

    #[test]
    fn layout_pad_lengths_cover_one_page_and_vary_per_draw() {
        // Exact state, exact sequence: consecutive draws draw different
        // lengths, each a byte count within 0..=4096 (one page, zero
        // included).
        let mut rng = LayoutPadRng::from_state(0x1234_5678_9abc_def0);
        let lens: Vec<u16> = (0..4).map(|_| rng.next_pad_len()).collect();
        assert!(lens.iter().all(|&len| len <= LAYOUT_PAD_MAX), "{lens:?}");
        assert_eq!(lens, [3270, 2633, 412, 2206]);
        // A second RNG at the same state replays the same sequence: the
        // seam is the draw identity.
        let mut replay = LayoutPadRng::from_state(0x1234_5678_9abc_def0);
        assert_eq!(replay.next_pad_len(), 3270);
        // One RNG at a different state draws a different first length.
        let mut other = LayoutPadRng::from_state(0x0fed_cba9_8765_4321);
        assert_ne!(other.next_pad_len(), 3270);
    }

    #[test]
    fn worker_command_pads_both_sides_of_a_draw_after_user_overrides() {
        let env = [WorkerEnv {
            key: "USER_KEY".to_owned(),
            value: Some("v".to_owned()),
        }];
        // The spawn sites pass one length per draw to both workers, so
        // the same call here stands for either side of the pair.
        let command = worker_command(Path::new("exe"), 7, &env, Some(2048));
        let envs: HashMap<&OsStr, &OsStr> = command
            .get_envs()
            .map(|(key, value)| (key, value.expect("pad and overrides set values")))
            .collect();
        assert_eq!(envs.get(OsStr::new("USER_KEY")), Some(&OsStr::new("v")));
        let pad = envs
            .get(OsStr::new("__TOURBILLON_LAYOUT_PAD"))
            .expect("pad set");
        assert_eq!(pad, &OsString::from("X".repeat(2048)).as_os_str());
        // Without a pad the key stays unset.
        let command = worker_command(Path::new("exe"), 7, &[], None);
        assert!(
            command
                .get_envs()
                .all(|(key, _)| key != "__TOURBILLON_LAYOUT_PAD")
        );
    }

    #[test]
    fn loaded_matches_hand_computed_welch() {
        // Same datasets as the stats-module Welch test: diff 2.42,
        // se 1.133559, Welch-Satterthwaite df 11.94626. The CI overlaps
        // the 1% noise band, so no verdict is derivable.
        let cand: [f64; 10] = [27.5, 21.0, 19.0, 23.6, 17.0, 17.9, 16.9, 20.1, 21.9, 22.6];
        let base: [f64; 10] = [17.2, 20.8, 19.5, 18.5, 16.4, 17.7, 16.9, 19.3, 19.1, 17.9];
        let a = SampleSet {
            iters: 100,
            ns: cand.iter().map(|&x| (x * 100.0).round() as u64).collect(),
        };
        let b = SampleSet {
            iters: 100,
            ns: base.iter().map(|&x| (x * 100.0).round() as u64).collect(),
        };
        let out = compare_loaded(&a, &b, &cfg(u64::MAX));
        assert_eq!(out.mode, CompareMode::LoadedCrossSession);
        assert_eq!(out.pairs, 10);
        // Loaded mode carries the two input sets' raw samples per side.
        assert_eq!(out.a_samples, a.ns);
        assert_eq!(out.b_samples, b.ns);
        assert_close(out.diff_mean, 2.42, 1e-9);
        let base_mean = base.iter().sum::<f64>() / base.len() as f64;
        assert_close(out.pct, 2.42 / base_mean * 100.0, 1e-9);
        let mut wa = stats::Welford::new();
        wa.extend(&cand);
        let mut wb = stats::Welford::new();
        wb.extend(&base);
        let w = stats::welch_interval(&wa, &wb, 0.95).unwrap();
        assert_close(out.ci.0, w.lo, 1e-9);
        assert_close(out.ci.1, w.hi, 1e-9);
        assert_eq!(out.verdict, Verdict::Inconclusive);
        assert_eq!(out.confidence, 0.95);
    }

    #[test]
    fn loaded_constant_sets_verdicts_by_sign() {
        let b = SampleSet {
            iters: 1,
            ns: vec![1000; 10],
        };
        let slow = SampleSet {
            iters: 1,
            ns: vec![2000; 10],
        };
        let out = compare_loaded(&slow, &b, &cfg(u64::MAX));
        assert_eq!(out.verdict, Verdict::Regressed);
        // Zero variance degenerates the Welch interval to the difference.
        assert_eq!(out.ci, (1000.0, 1000.0));
        assert_close(out.diff_mean, 1000.0, 1e-12);
        assert_close(out.pct, 100.0, 1e-12);

        let fast = SampleSet {
            iters: 1,
            ns: vec![800; 10],
        };
        let out = compare_loaded(&fast, &b, &cfg(u64::MAX));
        assert_eq!(out.verdict, Verdict::Improved);
        assert_close(out.pct, -20.0, 1e-12);

        // pairs is the smaller sample count.
        let few = SampleSet {
            iters: 1,
            ns: vec![800; 4],
        };
        let out = compare_loaded(&few, &b, &cfg(u64::MAX));
        assert_eq!(out.pairs, 4);
    }

    #[test]
    fn loaded_normalizes_per_iteration() {
        // Sides measured with different iteration counts compare on
        // per-iteration times: 8000/10 vs 20000/20 is 800 vs 1000.
        let a = SampleSet {
            iters: 10,
            ns: vec![8000; 10],
        };
        let b = SampleSet {
            iters: 20,
            ns: vec![20000; 10],
        };
        let out = compare_loaded(&a, &b, &cfg(u64::MAX));
        assert_eq!(out.verdict, Verdict::Improved);
        assert_close(out.diff_mean, -200.0, 1e-12);
        assert_eq!(out.iters, 10);
    }

    #[test]
    fn loaded_zero_baseline_degenerates_band() {
        // A zero baseline mean leaves the percent undefined (reported 0)
        // and the noise band a point: any nonzero diff is significant.
        let b = SampleSet {
            iters: 1,
            ns: vec![0; 10],
        };
        let a = SampleSet {
            iters: 1,
            ns: vec![500; 10],
        };
        let out = compare_loaded(&a, &b, &cfg(u64::MAX));
        assert_eq!(out.verdict, Verdict::Regressed);
        assert_eq!(out.pct, 0.0);
        assert_close(out.diff_mean, 500.0, 1e-12);
    }
}
