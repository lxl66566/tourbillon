//! Interleaved A/B comparison: worker RPC and pairing (DESIGN section 5).

use std::{
    fmt,
    io::{self, BufRead, BufReader, Write},
    path::Path,
    process::{Child, ChildStdin, Command, Stdio},
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant, SystemTime},
};

use serde_json::{Value, json};

use super::{clock, probe, rusage, stats};
use crate::{
    error::Error,
    layout::ARM_COPY_KEY,
    types::{
        AbOutcome, BenchFn, CompareMode, ComparisonOutcome, ConfirmDraw, Confirmation,
        InconclusiveReason, MeasureConfig, SampleSet, Verdict,
    },
};

/// argv marker for worker mode: `<bench-binary> __tourbillon-worker <index>`
/// makes the child serve the RPC for the benchmark at registry index
/// `<index>`. argv parsing stays with the dispatch side.
pub const WORKER_ARG: &str = "__tourbillon-worker";

/// Line-JSON protocol version, exchanged in both directions at startup.
/// Version 2 added the canonical bench id to the `hello` handshake: each
/// side verifies it, so a plan index can never silently address the
/// wrong bench body (DESIGN section 5.1). Version 3 token-frames every
/// protocol line (see [`Frame`]): only framed lines carry commands and
/// replies, so stray worker output can never corrupt the channel. A
/// version mismatch selects the loaded fallback, never an unverified
/// pairing.
const PROTOCOL_VERSION: u64 = 3;

/// Prefix of the harness's internal worker environment keys: the layout
/// copy selector (`layout::ARM_COPY_KEY`), the layout pad
/// ([`LAYOUT_PAD_KEY`]), and the RPC framing token ([`RPC_TOKEN_KEY`]).
/// `--worker-env` rejects it — these keys steer the harness's own
/// machinery (a user override of the copy key would silently shift a
/// solo arm to a different code copy, of the pad a drawn stack
/// placement), so they are reserved, and only the spawn sites set them.
pub const INTERNAL_ENV_PREFIX: &str = "__TOURBILLON_";

/// Internal environment key carrying the per-spawn RPC framing token
/// (see [`Frame`]). Like the layout-pad key, it is reserved by
/// [`INTERNAL_ENV_PREFIX`] and never routed through the public
/// [`WorkerEnv`] API.
const RPC_TOKEN_KEY: &str = "__TOURBILLON_RPC_TOKEN";

/// Hex digits of a framing token.
const TOKEN_LEN: usize = 16;

/// Per-spawn framing token isolating RPC lines from worker output (the
/// P0-5 fix): the parent draws one per spawned worker, passes it through
/// the [`RPC_TOKEN_KEY`] environment variable, and every protocol line
/// in both directions is `<token> <json>\n`. Only matching lines are
/// protocol; anything else the worker writes is routed to the parent's
/// stderr, never parsed. A `println!`/`dbg!` in a bench body — or in a
/// dependency, or in code that runs before the worker entry point —
/// therefore cannot turn a comparison into `malformed reply` and exit
/// 2, and `--json -` keeps its single-document promise.
///
/// The worker side reads the token with [`Frame::from_env`]: `None`
/// means no framing (an unmodified in-process call, or a parent built
/// before the token existed), and the serve loop falls back to bare
/// line-JSON.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    token: String,
}

impl Frame {
    /// Draw a fresh token. The token needs to be unique per worker
    /// process and uncollideable with stray output, not unguessable: the
    /// wall clock seeded with a per-process spawn counter, mixed with
    /// the same Stafford mix13 the layout-pad RNG uses, is plenty of
    /// both.
    #[must_use]
    fn new() -> Self {
        static SPAWNS: AtomicU64 = AtomicU64::new(0);
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos() as u64);
        let mut state = nanos
            ^ SPAWNS
                .fetch_add(1, Ordering::Relaxed)
                .wrapping_mul(0x9e37_79b9_7f4a_7c15)
            | 1;
        state ^= state >> 30;
        state = state.wrapping_mul(0xbf58_476d_1ce4_e5b9);
        state ^= state >> 27;
        state = state.wrapping_mul(0x94d0_49bb_1331_11eb);
        state ^= state >> 31;
        Self {
            token: format!("{state:016x}"),
        }
    }

    /// The token the child reads from [`RPC_TOKEN_KEY`]: `None` when the
    /// key is unset (no framing) and a warning when it holds anything a
    /// parent would not have written.
    #[must_use]
    pub fn from_env() -> Option<Self> {
        let token = std::env::var(RPC_TOKEN_KEY).ok()?;
        if token.len() != TOKEN_LEN || !token.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            eprintln!("worker warning: ignoring malformed {RPC_TOKEN_KEY}");
            return None;
        }
        Some(Self { token })
    }

    /// The wire prefix, `<token> `.
    fn token(&self) -> &str {
        &self.token
    }

    /// The JSON payload of a framed `line`, or `None` when the line is
    /// stray worker output.
    fn strip<'line>(&self, line: &'line str) -> Option<&'line str> {
        line.strip_prefix(self.token.as_str())?.strip_prefix(' ')
    }
}

/// One stdout line from a worker, classified against the framing token.
enum Line {
    /// Carries the token: a protocol reply, JSON payload included.
    Framed(String),
    /// Stray worker output; routed to stderr, never parsed.
    Unframed(String),
    /// The stdout pipe broke; `recv` reports it as a worker error.
    Failed(io::Error),
}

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
/// is applied by the spawn sites after the user overrides, and the key
/// is reserved by [`INTERNAL_ENV_PREFIX`].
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

/// Minimum per-reply timeout for a spawned worker: a floor that keeps
/// a misconfigured run from timing out in seconds on a normal machine
/// while [`worker_read_timeout`] scales above it with the knobs.
const READ_TIMEOUT_FLOOR: Duration = Duration::from_secs(30);

/// Per-reply timeout for a spawned worker, derived from the
/// measurement config: a single sample can legitimately exceed a fixed
/// 30 s when `--slice` or `--max-time` is raised, and a run that
/// parses those knobs must not kill its own workers mid-sample.
/// `max(30 s, 8 x slice, max_time / 4)` — one probe sequence (up to six
/// slice-scale rounds) or one quarter of a sample's worst-case budget
/// all fit inside it.
#[must_use]
pub fn worker_read_timeout(cfg: &MeasureConfig) -> Duration {
    let scaled_ns = cfg
        .slice_ns
        .saturating_mul(8)
        .max(cfg.max_time_ns / 4);
    READ_TIMEOUT_FLOOR.max(Duration::from_nanos(scaled_ns))
}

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

/// Child-process endpoint of the comparison RPC: token-framed line-JSON
/// over stdio pipes. Dropping the endpoint kills the child.
pub struct Worker {
    child: Child,
    stdin: ChildStdin,
    replies: mpsc::Receiver<Line>,
    label: String,
    token: String,
    /// Per-reply timeout, set at spawn from the measurement config
    /// (see [`worker_read_timeout`]).
    read_timeout: Duration,
    /// Whether the handshake completed: after it, unframed lines are
    /// stray worker output only (see [`recv`]).
    handshaked: bool,
}

impl Worker {
    /// Spawn a worker subprocess for one side of a comparison. The child
    /// runs `exe` in worker mode for the benchmark at `bench_index` and
    /// must complete the version and bench-id handshake before the
    /// endpoint is usable: the child serves the body of `bench_id`, and a
    /// desynced index is rejected instead of silently pairing wrong
    /// bodies. `env` overrides the child's environment (see [`WorkerEnv`]);
    /// `pad_len` additionally applies the per-draw layout pad (see
    /// [`LayoutPadRng`]) — both workers of a draw pass the same length;
    /// `arm_copy` selects the layout copy of a duplicated A/B pair arm the
    /// child serves (DESIGN section 5.3) — `None` serves the plain body,
    /// and the two workers of an unduplicated draw pass the same `None`.
    /// `read_timeout` bounds each reply wait (see [`worker_read_timeout`]).
    pub fn spawn(
        exe: &Path,
        bench_index: usize,
        bench_id: &str,
        env: &[WorkerEnv],
        pad_len: Option<u16>,
        arm_copy: Option<usize>,
        read_timeout: Duration,
    ) -> Result<Worker, Error> {
        let mut command = worker_command(exe, bench_index, env, pad_len, arm_copy);
        let frame = Frame::new();
        command.env(RPC_TOKEN_KEY, frame.token());
        let mut child = command.spawn()?;
        let stdin = child.stdin.take().expect("stdin was piped");
        let stdout = child.stdout.take().expect("stdout was piped");
        let (tx, replies) = mpsc::channel();
        let frame_token = frame.token().to_owned();
        let mut worker = Worker {
            child,
            stdin,
            replies,
            label: exe.display().to_string(),
            token: frame.token().to_owned(),
            read_timeout,
            handshaked: false,
        };
        // Watchdog: a dedicated reader thread turns blocking pipe reads
        // into a channel recv_timeout, the only portable deadline for a
        // child pipe. Killing the child closes the pipe and ends the
        // thread.
        thread::Builder::new()
            .name("worker-replies".to_owned())
            .spawn(move || read_loop(stdout, &tx, &frame_token))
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
        // The exchange itself proves the child frames its replies, so
        // later unframed lines are stray output by definition.
        self.handshaked = true;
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
        line = format!("{} {line}", self.token);
        line.push('\n');
        self.stdin
            .write_all(line.as_bytes())
            .and_then(|()| self.stdin.flush())
            .map_err(|err| self.fail(format!("stdin write failed: {err}")))
    }

    fn recv(&mut self) -> Result<Value, Error> {
        loop {
            let line = match self.replies.recv_timeout(self.read_timeout) {
                Ok(line) => line,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    return Err(self.fail(format!(
                        "no reply within {:?}",
                        self.read_timeout
                    )));
                },
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(
                        self.fail("stdout closed before a reply arrived (child crashed or exited)")
                    );
                },
            };
            match line {
                Line::Framed(payload) => {
                    return serde_json::from_str(&payload)
                        .map_err(|err| self.fail(format!("malformed reply: {err}")));
                },
                Line::Failed(err) => {
                    return Err(self.fail(format!("stdout read failed: {err}")));
                },
                Line::Unframed(line) => {
                    // Before the handshake completes, an unframed
                    // protocol-shaped line still surfaces as a reply: a
                    // baseline executable built before the framing
                    // cannot parse the framed hello and answers with an
                    // unframed error, which must degrade to the loaded
                    // fallback instead of hanging to the timeout.
                    if !self.handshaked
                        && let Ok(value) = serde_json::from_str::<Value>(&line)
                        && value
                            .get("type")
                            .and_then(Value::as_str)
                            .and_then(Msg::from_wire)
                            .is_some()
                    {
                        return Ok(value);
                    }
                    eprintln!("worker {}: stray stdout: {}", self.label, line.trim_end());
                },
            }
        }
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

/// Grace window a dropped worker gets to exit on its own after `done`
/// before it is killed: an orderly serve-loop exit closes its streams
/// and releases its process state, so SIGKILL is reserved for
/// stragglers, never the normal path.
const DROP_GRACE: Duration = Duration::from_millis(100);

impl Drop for Worker {
    fn drop(&mut self) {
        // Normal path: the worker finished its serve loop (or crashed)
        // and exits on its own within the grace window; kill only what
        // the window cannot confirm. The detached reader thread parks
        // until the stdout pipe closes — a grandchild that inherited
        // the worker's stdout keeps it open — and outlives this Drop
        // until the parent process exits. That is harmless: the
        // replies channel is gone, so nothing reads the thread's
        // output, and the leak is bounded by the process lifetime.
        let deadline = Instant::now() + DROP_GRACE;
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) | Err(_) => return,
                Ok(None) if Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(2));
                },
                Ok(None) => break,
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Build the worker command: `exe` in worker mode for the benchmark at
/// `bench_index`, with the user's `--worker-env` overrides, the per-draw
/// layout pad, and the layout-copy selection applied after them. The
/// pad sets [`LAYOUT_PAD_KEY`] to `pad_len` filler bytes; the copy
/// selection sets [`ARM_COPY_KEY`] to the copy index; neither routes
/// through the public [`WorkerEnv`] API.
fn worker_command(
    exe: &Path,
    bench_index: usize,
    env: &[WorkerEnv],
    pad_len: Option<u16>,
    arm_copy: Option<usize>,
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
    if let Some(copy) = arm_copy {
        command.env(ARM_COPY_KEY, copy.to_string());
    }
    command
}

/// Forward the child's stdout lines to the parent, classified against
/// the framing token: framed lines are replies, anything else is stray
/// worker output (see [`Frame`]). Ends at EOF, on a read error, or once
/// the receiving side is gone.
fn read_loop(stdout: std::process::ChildStdout, tx: &mpsc::Sender<Line>, token: &str) {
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
                let framed = line
                    .strip_prefix(token)
                    .and_then(|rest| rest.strip_prefix(' '))
                    .map(str::to_owned);
                let classified = match framed {
                    Some(payload) => Line::Framed(payload),
                    None => Line::Unframed(line.clone()),
                };
                if tx.send(classified).is_err() {
                    break; // parent side dropped
                }
            },
            Err(err) => {
                let _ = tx.send(Line::Failed(err));
                break;
            },
        }
    }
}

/// Child side of the comparison RPC (DESIGN sections 5.1 and 8): read
/// line-JSON commands from `reader`, execute them against the bench body
/// `f`, write one line-JSON reply per command to `writer`.
///
/// `frame` token-prefixes every protocol line and skips unframed input
/// (see [`Frame`]); `None` serves bare line-JSON. `bench_id` is the
/// canonical id of the served bench: the `hello` handshake must address
/// exactly that id, so a parent passing a wrong plan index is rejected
/// here instead of serving the wrong body. A mismatch aborts with Err
/// and an error reply, so a desynced parent can never hang the child.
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
    frame: Option<&Frame>,
    f: BenchFn<'_>,
) -> Result<(), Error> {
    // Timing closure around the erased body, mirroring the solo flow.
    let mut measure = |iters: u64| time_n(iters, f);
    let mut line = String::new();

    // Version and bench-id handshake, both directions, before any
    // command.
    match read_command(&mut reader, &mut line, frame) {
        Ok(None) => return Ok(()), // EOF: parent closed the stream
        Ok(Some(cmd)) => {
            let ok = cmd.get("type").and_then(Value::as_str) == Some(Msg::Hello.to_wire())
                && cmd.get("version").and_then(Value::as_u64) == Some(PROTOCOL_VERSION);
            if !ok {
                return Err(serve_error(
                    &mut writer,
                    frame,
                    format!("hello handshake mismatch: {cmd}"),
                ));
            }
            match cmd.get("bench_id").and_then(Value::as_str) {
                Some(addressed) if addressed == bench_id => {},
                addressed => {
                    return Err(serve_error(
                        &mut writer,
                        frame,
                        format!(
                            "bench id mismatch: handshake addresses {addressed:?}, this worker \
                             serves `{bench_id}`"
                        ),
                    ));
                },
            }
        },
        Err(err) => return Err(serve_error(&mut writer, frame, err.to_string())),
    }
    write_reply(
        &mut writer,
        frame,
        &json!({
            "type": Msg::Hello.to_wire(),
            "version": PROTOCOL_VERSION,
            "bench_id": bench_id,
        }),
    )?;

    loop {
        let cmd = match read_command(&mut reader, &mut line, frame) {
            Ok(None) => return Ok(()), // EOF
            Ok(Some(cmd)) => cmd,
            Err(err) => return Err(serve_error(&mut writer, frame, err.to_string())),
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
                        frame,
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
                    frame,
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
                        frame,
                        format!("run command missing u64 iters: {cmd}"),
                    ));
                };
                let ns = measure(iters);
                write_reply(
                    &mut writer,
                    frame,
                    &json!({
                        "type": Msg::Sample.to_wire(),
                        "ns": ns,
                    }),
                )?;
            },
            Some(Msg::Done) => return Ok(()),
            Some(Msg::Ping) => {
                write_reply(&mut writer, frame, &json!({ "type": Msg::Pong.to_wire() }))?;
            },
            _ => {
                return Err(serve_error(
                    &mut writer,
                    frame,
                    format!("unknown command: {cmd}"),
                ));
            },
        }
    }
}

/// Read one line-JSON command. `Ok(None)` is EOF. With a [`Frame`],
/// only framed lines are commands and anything else is reported and
/// skipped; unframed, blank lines are tolerated and a non-JSON line is
/// an error.
fn read_command(
    reader: &mut impl BufRead,
    line: &mut String,
    frame: Option<&Frame>,
) -> Result<Option<Value>, Error> {
    loop {
        line.clear();
        let n = reader
            .read_line(line)
            .map_err(|err| Error::Worker(format!("command stream read failed: {err}")))?;
        if n == 0 {
            return Ok(None);
        }
        if let Some(frame) = frame {
            let Some(payload) = frame.strip(line) else {
                // The parent writes only framed commands, so an
                // unframed line is foreign output reaching this
                // channel; keep it visible, never parse it.
                eprintln!("worker: ignoring unframed input: {}", line.trim_end());
                continue;
            };
            *line = payload.to_owned();
        } else if line.trim().is_empty() {
            continue;
        }
        return serde_json::from_str(line)
            .map_err(|err| Error::Worker(format!("malformed JSON command: {err}")));
    }
}

fn write_reply(writer: &mut impl Write, frame: Option<&Frame>, msg: &Value) -> Result<(), Error> {
    let mut line = serde_json::to_string(msg).expect("Value serializes");
    if let Some(frame) = frame {
        line = format!("{} {line}", frame.token());
    }
    line.push('\n');
    writer
        .write_all(line.as_bytes())
        .and_then(|()| writer.flush())
        .map_err(|err| Error::Worker(format!("reply write failed: {err}")))
}

/// Reply with an error message and hand the error back to the caller.
/// The reply is best effort: the stream may already be broken.
fn serve_error(writer: &mut impl Write, frame: Option<&Frame>, msg: String) -> Error {
    let err = Error::Worker(msg);
    let mut line = serde_json::to_string(&json!({
        "type": Msg::Error.to_wire(),
        "message": err.to_string(),
    }))
    .expect("Value serializes");
    if let Some(frame) = frame {
        line = format!("{} {line}", frame.token());
    }
    line.push('\n');
    let _ = writer
        .write_all(line.as_bytes())
        .and_then(|()| writer.flush());
    err
}

/// One side of a live pair stream.
pub(super) trait SampleClient {
    /// Time one sample of `iters` executions, in ns. `copy` names the
    /// layout copy a copy-cycling draw requests (DESIGN section 5.3);
    /// single-copy clients ignore it.
    fn sample(&mut self, iters: u64, copy: usize) -> Result<u64, Error>;
    /// Ask the side to exit its serve loop.
    fn finish(&mut self) -> Result<(), Error>;
}

impl SampleClient for Worker {
    fn sample(&mut self, iters: u64, _copy: usize) -> Result<u64, Error> {
        self.run(iters)
    }

    fn finish(&mut self) -> Result<(), Error> {
        self.done()
    }
}

/// All in-process bodies of one arm: one per layout copy for a
/// duplicated pair (DESIGN section 5.3), a single body otherwise.
struct LocalBodies<'a> {
    bodies: Vec<BenchFn<'a>>,
}

impl SampleClient for LocalBodies<'_> {
    fn sample(&mut self, iters: u64, copy: usize) -> Result<u64, Error> {
        Ok(time_n(iters, self.bodies[copy]))
    }

    fn finish(&mut self) -> Result<(), Error> {
        Ok(())
    }
}

/// All workers of one arm of a duplicated confirmation redraw: one
/// worker process per layout copy, each serving its fixed copy (the
/// spawn site selected it); a sample request routes to the worker of
/// the requested copy.
struct WorkerCopies {
    workers: Vec<Worker>,
}

impl SampleClient for WorkerCopies {
    fn sample(&mut self, iters: u64, copy: usize) -> Result<u64, Error> {
        self.workers[copy].run(iters)
    }

    fn finish(&mut self) -> Result<(), Error> {
        for worker in &mut self.workers {
            let _ = worker.done();
        }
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

/// One collected pair: both sides' sample times for `iters` executions,
/// at the pair's layout copy (DESIGN section 5.3; copy 0 for an
/// unduplicated pair).
pub(super) struct Pair {
    /// Candidate-side sample, ns.
    pub cand_ns: u64,
    /// Baseline-side sample, ns.
    pub base_ns: u64,
    /// Layout copy the pair measured.
    pub copy: usize,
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
/// A duplicated draw (`copies >= 2`) sweeps the layout placement: pair
/// `i` measures copy `i % copies` of both arms, so the pair loop stays
/// interleaved and drift-cancelled while the address relationship of
/// the two arms sweeps the placement draw (DESIGN section 5.3).
pub(super) struct AlternatingPairs<A, B> {
    cand: A,
    base: B,
    cand_iters: u64,
    base_iters: u64,
    pair_index: usize,
    copies: usize,
}

impl<A: SampleClient, B: SampleClient> PairSource for AlternatingPairs<A, B> {
    fn next_pair(&mut self) -> Result<Option<Pair>, Error> {
        let copy = self.pair_index % self.copies.max(1);
        let (cand_ns, base_ns) = if self.pair_index % 2 == 0 {
            let c = self.cand.sample(self.cand_iters, copy)?;
            let b = self.base.sample(self.base_iters, copy)?;
            (c, b)
        } else {
            let b = self.base.sample(self.base_iters, copy)?;
            let c = self.cand.sample(self.cand_iters, copy)?;
            (c, b)
        };
        self.pair_index += 1;
        Ok(Some(Pair {
            cand_ns,
            base_ns,
            copy,
        }))
    }
}

/// Pairs collected between stopping checks; the smallest batch for which
/// the t-distribution is defined (DESIGN section 5.3).
const BATCH_PAIRS: usize = 4;

/// Hard cap on pair count, symmetric with solo's sample cap: bounds the
/// loop even when every sample reports zero wall time.
const MAX_PAIRS: usize = 100_000;

/// Tukey trimming on paired diffs engages only above this many pairs:
/// fences on a handful of values are unstable, so short runs use the raw
/// diffs.
const TRIM_MIN_PAIRS: usize = 16;

/// Minimum pairs per layout copy before an early change verdict may
/// stop a duplicated pair loop (`copies >= 2`). A per-copy percent
/// effect built from a single pair is pure jitter, so the loop samples
/// on (one more batch at the default copy count) until every copy holds
/// at least this many pairs. The precision stop, `Unchanged`, the cap,
/// and unduplicated draws are not gated by this.
const MIN_CHANGE_PAIRS_PER_COPY: usize = 2;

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
    super::validate_cfg(cfg)?;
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
        copies: 1,
    };
    let outcome = pair_loop(&mut pairs, iters, iters, 1, cfg);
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

/// Confirmation-redraw counterpart of [`compare_arms_copies`] over
/// spawned workers (DESIGN sections 5.3 and 5.5): each side holds one
/// worker process per layout copy — a fresh address-space draw per
/// spawn, each serving its fixed copy — and pair `i` measures copy
/// `i % copies` of both arms, so the redraw cycles the same sweep as
/// the duplicated first draw. Every worker probes its own body; a side
/// runs its copies at the smallest count any of its workers probed to,
/// so asymmetric arms keep independent iteration counts. Returns the
/// pair-shaped outcome so the redraw feeds the same [`ConfirmDraw`]
/// machinery; label fields are left empty.
pub fn compare_live_copies(
    mut cand_children: Vec<Worker>,
    mut base_children: Vec<Worker>,
    cfg: &MeasureConfig,
) -> Result<AbOutcome, Error> {
    super::validate_cfg(cfg)?;
    let copies = cand_children.len();
    debug_assert_eq!(
        copies,
        base_children.len(),
        "both arms carry one worker per copy"
    );
    let probe_side = |children: &mut Vec<Worker>, label: &str| -> Result<u64, Error> {
        let mut iters = u64::MAX;
        for (copy, child) in children.iter_mut().enumerate() {
            child.set_label(&format!("{label}/copy{copy}"));
            // The raw clock granularity: the worker's probe applies the
            // timing clamp itself, so passing an already-clamped floor
            // here would clamp twice on a fine clock.
            iters = iters.min(child.probe(cfg.slice_ns, cfg.timer_resolution_ns)?);
        }
        Ok(iters.max(1))
    };
    let cand_iters = probe_side(&mut cand_children, "candidate")?;
    let base_iters = probe_side(&mut base_children, "baseline")?;
    let mut pairs = AlternatingPairs {
        cand: WorkerCopies {
            workers: cand_children,
        },
        base: WorkerCopies {
            workers: base_children,
        },
        cand_iters,
        base_iters,
        pair_index: 0,
        copies,
    };
    let stats = pair_loop(&mut pairs, cand_iters, base_iters, copies, cfg)?;
    // Graceful shutdown; the outcome stands even if a side already died,
    // and Drop still kills every child.
    let _ = pairs.cand.finish();
    let _ = pairs.base.finish();
    // Worker rusage is unobservable from the parent, so the worker path
    // reports no kernel share (DESIGN section 4.5).
    Ok(pair_outcome(
        stats, copies, cand_iters, base_iters, cfg, None,
    ))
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
    compare_arms_copies(vec![a], vec![b], cfg)
}

/// Interleaved paired measurement of two in-process arms, each
/// optionally duplicated at `copies` layout addresses (DESIGN sections
/// 5.3 and 5.5): `cand` and `base` carry one body per copy (equal
/// lengths), and pair `i` measures copy `i % copies` of both arms, so
/// the draw sweeps the placement fixed at link time while the loop
/// stays interleaved and drift-cancelled. The arms probe their first
/// copy independently and then prime every copy once — the worker path
/// probes every copy for the same reason — so copies 1..K-1 start
/// steady instead of warming up inside the first sampling batch; an
/// early change verdict waits until every copy holds at least two
/// pairs, and stands unless a copy's CI excludes the pooled diff
/// behind a tolerance-level percent disagreement. Label fields are
/// left empty; the dispatch layer fills them.
#[must_use]
pub fn compare_arms_copies(
    mut cand: Vec<BenchFn<'_>>,
    mut base: Vec<BenchFn<'_>>,
    cfg: &MeasureConfig,
) -> AbOutcome {
    // The result type cannot carry the error and the caller is
    // programmatic, so an invalid knob is programmer error: fail loud
    // with the validated message instead of silently degrading.
    if let Err(err) = super::validate_cfg(cfg) {
        panic!("{err}");
    }
    let copies = cand.len().min(base.len());
    debug_assert_eq!(
        cand.len(),
        base.len(),
        "both arms carry the same copy count"
    );
    let min_timing = clock::probe_min_timing_ns(cfg.timer_resolution_ns);
    let cand_iters = probe::probe(
        &mut |iters| time_n(iters, &mut *cand[0]),
        cfg.slice_ns,
        min_timing,
    );
    let base_iters = probe::probe(
        &mut |iters| time_n(iters, &mut *base[0]),
        cfg.slice_ns,
        min_timing,
    );
    // Prime every copy once, like the worker path probes every copy:
    // copies 1..K-1 otherwise start cold inside the first sampling
    // batch, and their first pairs carry code-page and branch-state
    // warm-up instead of steady-state time. One execution per copy
    // settles that outside the measured pairs.
    for body in &mut cand {
        time_n(1, &mut **body);
    }
    for body in &mut base {
        time_n(1, &mut **body);
    }
    // Kernel-time window: the interleaved sampling, after the arm probes
    // (warm-up, DESIGN section 4.5).
    let usage_before = rusage::Snapshot::take();
    let mut pairs = AlternatingPairs {
        cand: LocalBodies { bodies: cand },
        base: LocalBodies { bodies: base },
        cand_iters,
        base_iters,
        pair_index: 0,
        copies,
    };
    // In-process pair sampling has no failure mode: the source error path
    // belongs to worker children. An internal invariant may assert.
    let stats = pair_loop(&mut pairs, cand_iters, base_iters, copies, cfg)
        .expect("in-process pairs cannot fail");
    pair_outcome(
        stats,
        copies,
        cand_iters,
        base_iters,
        cfg,
        Some(usage_before),
    )
}

/// Wrap one pair loop's statistics into an [`AbOutcome`], settling a
/// change verdict against its per-copy evidence (DESIGN section 5.3):
/// a change verdict stands unless a measured copy's percents disagree
/// beyond the confirmation tolerance and its CI excludes the pooled
/// diff, which downgrades it to `Inconclusive` with the stop reason
/// `Placement`.
fn pair_outcome(
    stats: PairStats,
    copies: usize,
    cand_iters: u64,
    base_iters: u64,
    cfg: &MeasureConfig,
    usage_before: Option<rusage::Snapshot>,
) -> AbOutcome {
    let sampled_wall_ns = stats
        .cand_ns
        .iter()
        .chain(&stats.base_ns)
        .fold(0u64, |acc, ns| acc.saturating_add(*ns));
    let (verdict, placement) = settle_copies(stats.verdict, &stats.copy_evidence, stats.diff_mean);
    let duplicated = copies >= 2;
    AbOutcome {
        id: String::new(),
        candidate: String::new(),
        baseline: String::new(),
        cand_iters,
        base_iters,
        cand_mean: stats.cand_mean,
        cand_ci: stats.cand_ci,
        diff_mean: stats.diff_mean,
        pct: percent(stats.diff_mean, stats.base_mean),
        ci: stats.ci,
        confidence: cfg.confidence,
        verdict,
        inconclusive_reason: stats.inconclusive_reason.or(placement),
        confirmation: None,
        layout_copies: duplicated.then_some(copies),
        copy_pcts: duplicated.then(|| stats.copy_evidence.iter().map(|c| c.pct).collect()),
        copy_pairs: duplicated.then(|| stats.copy_evidence.iter().map(|c| c.pairs).collect()),
        pairs: stats.pairs,
        cand_samples: stats.cand_ns,
        base_samples: stats.base_ns,
        kernel_share: usage_before.and_then(|before| {
            rusage::kernel_share(before, rusage::Snapshot::take(), sampled_wall_ns)
        }),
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
/// interval to the point difference, which carries no spread evidence
/// and therefore no verdict; an interval overlapping the noise band has
/// no verdict either: there is no further sampling to sharpen it, so
/// both report `Inconclusive`.
#[must_use]
pub fn compare_loaded(a: &SampleSet, b: &SampleSet, cfg: &MeasureConfig) -> ComparisonOutcome {
    // Programmer error, as in `compare_arms_copies`: the result type
    // cannot carry the error, and silence would read as a verdict.
    if let Err(err) = super::validate_cfg(cfg) {
        panic!("{err}");
    }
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
    // A degenerate point interval (a single sample on a side, or zero
    // variance) reads as a definite verdict under the CI rule, but the
    // point difference carries no spread evidence. One sample per side
    // stays inconclusive; more samples with a genuinely constant clock
    // are evidence and verdict by sign.
    let verdict = if cand.count() < 2 || base.count() < 2 {
        Verdict::Inconclusive
    } else {
        verdict_from_ci(ci, threshold).unwrap_or(Verdict::Inconclusive)
    };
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

/// Per-copy evidence of a duplicated draw (DESIGN section 5.3): the
/// copy's percent effect relative to its own baseline mean, its
/// collected pair count, and the t-CI on its per-iteration diffs. The
/// interval is `None` with fewer than two pairs or zero variance: a
/// single sample or a degenerate interval carries no spread
/// information, so it can never exclude the pooled effect.
#[derive(Debug, Clone, Copy)]
pub struct CopyEvidence {
    pub pct: f64,
    pub pairs: usize,
    pub ci: Option<(f64, f64)>,
}

/// Collected result of a sequential pair loop: the shared statistics of
/// both interleaved measurement paths, before the caller wraps them into
/// a `ComparisonOutcome` (worker pairs) or an `AbOutcome` (in-process
/// pairs). `cand_ns`/`base_ns` are the raw wall times per pair.
/// `copy_evidence` carries one entry per measured layout copy of a
/// duplicated draw (DESIGN section 5.3), in copy order; empty when the
/// draw ran unduplicated.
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
    /// Baseline per-iteration mean over the kept pairs (the same kept
    /// set that trims `diff_mean`), ns.
    pub base_mean: f64,
    /// Candidate per-iteration mean over the kept pairs, ns.
    pub cand_mean: f64,
    /// t-interval on `cand_mean`, `(lo, hi)`; the point pair when fewer
    /// than two kept pairs give an interval.
    pub cand_ci: (f64, f64),
    pub pairs: usize,
    pub cand_ns: Vec<u64>,
    pub base_ns: Vec<u64>,
    pub copy_evidence: Vec<CopyEvidence>,
}

/// Sequential pair loop over an injected source (DESIGN sections
/// 5.2-5.3): collect one batch of pairs, then check the stopping rules
/// against the t-CI on the per-iteration diffs. Each side's sample is
/// normalized by its own iteration count (`cand_iters`/`base_iters`,
/// equal in the worker path, independent for cross-implementation
/// pairs), so asymmetric arms pair per-iteration. A duplicated draw
/// (`copies >= 2`) additionally groups the diffs per pair copy for the
/// copy-agreement verdict rule. Stopping rules:
///
/// 1. Precision reached (CI half-width under the target relative to the baseline mean) or early
///    verdict (CI entirely outside the noise band): stop with the verdict implied by the CI
///    position. On a duplicated draw an early change verdict additionally waits until every copy
///    holds at least `MIN_CHANGE_PAIRS_PER_COPY` pairs. An ambiguous CI (overlapping a band edge)
///    stops nothing; the loop samples on until the CI settles or the cap fires. The trimmed
///    estimate behind the check is recomputed on a doubling pair-count schedule (4, 8, 16, ...
///    pairs), keeping the total analysis cost linear in the pair count.
/// 2. Hard cap on accumulated wall time: stop with `Inconclusive`, never silently pretending
///    confidence. The budget counts both sides' sample times plus the parent-side overhead the
///    sample values do not carry (worker RPC round-trips, the checks' own analysis), and the pair
///    count is capped at `MAX_PAIRS`.
///
/// A zero baseline mean degenerates the noise band to a point (threshold
/// 0: any CI entirely below or above zero is a verdict) and leaves the
/// precision ratio undefined, so only the early-verdict rule can stop
/// the loop.
fn pair_loop(
    src: &mut dyn PairSource,
    cand_iters: u64,
    base_iters: u64,
    copies: usize,
    cfg: &MeasureConfig,
) -> Result<PairStats, Error> {
    let (div_cand, div_base) = (cand_iters.max(1) as f64, base_iters.max(1) as f64);
    // One measured timer tick in per-iteration units: a pair diff
    // normalizes both sides' samples by their own iteration counts, so
    // the coarser side's tick is the largest per-iteration quantization
    // the fences must survive.
    let iqr_floor_ns = cfg.timer_resolution_ns as f64 / cand_iters.min(base_iters).max(1) as f64;
    let mut d: Vec<f64> = Vec::new();
    let mut a_ns: Vec<u64> = Vec::new();
    let mut b_ns: Vec<u64> = Vec::new();
    let mut base_acc = stats::Welford::new();
    // Per-copy accumulators of a duplicated draw (DESIGN section 5.3):
    // the diff and baseline means of each copy feed the per-copy evidence
    // of the copy-agreement verdict rule; copies with no collected pair
    // report no entry.
    let mut copy_diff = (0..copies)
        .map(|_| stats::Welford::new())
        .collect::<Vec<_>>();
    let mut copy_base = (0..copies)
        .map(|_| stats::Welford::new())
        .collect::<Vec<_>>();
    let mut elapsed_ns = 0u64;
    // Parent-side wall time the sample values do not carry: worker RPC
    // round-trips and the stopping checks' own analysis. Budgeted like
    // sample time so `--max-time` bounds the whole loop.
    let mut overhead_ns = 0u64;
    // Pair count at the next stopping check (doubling schedule).
    let mut next_check = BATCH_PAIRS;
    let mut cap_hit = false;
    let verdict = 'stop: loop {
        for _ in 0..BATCH_PAIRS {
            let call = Instant::now();
            let Some(pair) = src.next_pair()? else {
                // Source exhausted: verdict from whatever CI exists.
                break 'stop assess(&d, &base_acc, iqr_floor_ns, cfg)
                    .0
                    .unwrap_or(Verdict::Inconclusive);
            };
            // An in-process source costs exactly its reported samples;
            // worker sources add the RPC round-trip, which the
            // saturating subtraction leaves as the overhead share.
            overhead_ns = overhead_ns.saturating_add(
                (call.elapsed().as_nanos() as u64)
                    .saturating_sub(pair.cand_ns.saturating_add(pair.base_ns)),
            );
            let diff = pair.cand_ns as f64 / div_cand - pair.base_ns as f64 / div_base;
            d.push(diff);
            a_ns.push(pair.cand_ns);
            b_ns.push(pair.base_ns);
            base_acc.push(pair.base_ns as f64 / div_base);
            if let Some((diff_acc, base_acc)) = copy_diff
                .get_mut(pair.copy)
                .zip(copy_base.get_mut(pair.copy))
            {
                diff_acc.push(diff);
                base_acc.push(pair.base_ns as f64 / div_base);
            }
            elapsed_ns = elapsed_ns
                .saturating_add(pair.cand_ns)
                .saturating_add(pair.base_ns);
        }
        if d.len() >= next_check {
            next_check *= 2;
            let call = Instant::now();
            let (verdict, ci, abs_base) = assess(&d, &base_acc, iqr_floor_ns, cfg);
            overhead_ns = overhead_ns.saturating_add(call.elapsed().as_nanos() as u64);
            match verdict {
                Some(v @ (Verdict::Improved | Verdict::Regressed))
                    if d.len() / copies.max(1) >= MIN_CHANGE_PAIRS_PER_COPY =>
                {
                    break 'stop v;
                },
                Some(Verdict::Unchanged) if (ci.1 - ci.0) / 2.0 < cfg.precision * abs_base => {
                    break 'stop Verdict::Unchanged;
                },
                _ => {},
            }
        }
        if elapsed_ns.saturating_add(overhead_ns) > cfg.max_time_ns || d.len() > MAX_PAIRS {
            cap_hit = true;
            break 'stop Verdict::Inconclusive;
        }
    };
    let (diff_mean, ci) = diff_estimate(&d, cfg.confidence, iqr_floor_ns);
    // Trimmed per-arm means over the kept set (DESIGN 5.3): the kept
    // pairs that trim the diff also trim the candidate and baseline
    // means, so an outlying pair leaves all three together instead of
    // widening the candidate interval and skewing the percent
    // denominator while the diff was already trimmed.
    let kept = kept_by_diff_trim(&d, iqr_floor_ns);
    let mut cand_kept = stats::Welford::new();
    let mut base_kept = stats::Welford::new();
    for &i in &kept {
        cand_kept.push(a_ns[i] as f64 / div_cand);
        base_kept.push(b_ns[i] as f64 / div_base);
    }
    let cand_mean = cand_kept.mean();
    let cand_ci =
        match stats::t_interval(cand_mean, cand_kept.variance(), cand_kept.count(), cfg.confidence)
        {
            Ok(ci) => ci,
            // Fewer than two kept pairs: the interval is undefined, the
            // point pair stands.
            Err(_) => (cand_mean, cand_mean),
        };
    let copy_evidence = copy_diff
        .iter()
        .zip(&copy_base)
        .filter(|(diff, _)| diff.count() > 0)
        .map(|(diff, base)| {
            let variance = diff.variance();
            CopyEvidence {
                pct: percent(diff.mean(), base.mean()),
                pairs: diff.count() as usize,
                ci: if variance > 0.0 {
                    stats::t_interval(diff.mean(), variance, diff.count(), cfg.confidence).ok()
                } else {
                    None
                },
            }
        })
        .collect();
    Ok(PairStats {
        verdict,
        inconclusive_reason: cap_hit.then_some(InconclusiveReason::Cap),
        diff_mean,
        ci,
        base_mean: base_kept.mean(),
        cand_mean,
        cand_ci,
        pairs: d.len(),
        cand_ns: a_ns,
        base_ns: b_ns,
        copy_evidence,
    })
}

/// One stopping check: the (possibly trimmed) point estimate and CI on the
/// paired diffs, the absolute baseline per-iteration mean, and the
/// verdict implied by the CI position relative to the noise band.
/// `iqr_floor_ns` is the measured timer tick scaled to per-iteration
/// units (see [`pair_loop`]).
fn assess(
    d: &[f64],
    base_acc: &stats::Welford,
    iqr_floor_ns: f64,
    cfg: &MeasureConfig,
) -> (Option<Verdict>, (f64, f64), f64) {
    let (_, ci) = diff_estimate(d, cfg.confidence, iqr_floor_ns);
    let abs_base = base_acc.mean().abs();
    let threshold = cfg.noise_threshold * abs_base;
    (verdict_from_ci(ci, threshold), ci, abs_base)
}

/// Indices of the pairs kept by the symmetric Tukey trim on the paired
/// diffs (DESIGN section 5.3), sorted by their diff value: the kept
/// pairs select the candidate and baseline means too, so the whole
/// reported trio (cand mean, base mean, diff) rests on one kept set.
/// Up to `TRIM_MIN_PAIRS` raw diffs feed the interval; above that the
/// fences trim. `iqr_floor_ns` is the measured timer tick scaled to
/// per-iteration units, so sub-resolution noise on near-constant diffs
/// cannot collapse the fences.
fn kept_by_diff_trim(d: &[f64], iqr_floor_ns: f64) -> Vec<usize> {
    let mut order: Vec<usize> = (0..d.len()).collect();
    order.sort_by(|&a, &b| d[a].total_cmp(&d[b]));
    if d.len() > TRIM_MIN_PAIRS {
        let sorted: Vec<f64> = order.iter().map(|&i| d[i]).collect();
        let (lo, hi) = stats::tukey_trim(&sorted, iqr_floor_ns);
        order.drain(hi..);
        order.drain(..lo);
    }
    order
}

/// Point estimate and t-CI for the paired diffs over the kept set of
/// [`kept_by_diff_trim`].
fn diff_estimate(d: &[f64], confidence: f64, iqr_floor_ns: f64) -> (f64, (f64, f64)) {
    let kept = kept_by_diff_trim(d, iqr_floor_ns);
    let kept_values: Vec<f64> = kept.iter().map(|&i| d[i]).collect();
    let mut acc = stats::Welford::new();
    acc.extend(&kept_values);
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

/// Magnitude agreement of two percent effects (DESIGN section 5.3):
/// `|a - b| <= CONFIRM_MAGNITUDE_TOL * max(|a|, |b|)`, the shared
/// predicate of the confirmation draw between processes and the
/// copy-agreement rule within one duplicated draw. A zero baseline
/// mean degenerates both percents to zero, and zero against zero
/// agrees, leaving the sign check to decide.
fn magnitudes_agree(a: f64, b: f64) -> bool {
    (a - b).abs() <= CONFIRM_MAGNITUDE_TOL * a.abs().max(b.abs())
}

/// Whether the per-copy percent effects of a duplicated draw agree:
/// same sign (zero agrees with any sign) and magnitudes within the
/// confirmation tolerance of the largest. This is the table's
/// layout-sensitivity hint (the `copies range` annotation), a
/// descriptive heuristic; verdict settling is
/// [`settle_copies`], which requires a copy's CI to exclude the pooled
/// effect. An empty or single-entry list agrees.
#[must_use]
pub fn copies_agree(pcts: &[f64]) -> bool {
    let Some(&largest) = pcts.iter().max_by(|a, b| a.abs().total_cmp(&b.abs())) else {
        return true;
    };
    pcts.iter().all(|&p| {
        (p == 0.0 || largest == 0.0 || p.signum() == largest.signum())
            && magnitudes_agree(p, largest)
    })
}

/// Smallest and largest per-copy percent effect; `(0.0, 0.0)` for
/// fewer than two entries.
#[must_use]
pub fn copies_range(pcts: &[f64]) -> (f64, f64) {
    let Some(&first) = pcts.first() else {
        return (0.0, 0.0);
    };
    pcts.iter()
        .fold((first, first), |(lo, hi), &p| (lo.min(p), hi.max(p)))
}

/// Settle a duplicated draw's change verdict against its per-copy
/// evidence (DESIGN section 5.3): placement bias perturbs a copy's
/// percents the way a fresh process perturbs the whole draw, so a
/// change verdict requires the pooled effect to survive every measured
/// copy. A copy contradicts it when the per-copy percents disagree in
/// sign or magnitude (the confirmation tolerance, as rendered by
/// [`copies_agree`]) and the copy's own CI statistically confirms the
/// disagreement by fully excluding the pooled diff. Both halves are
/// load-bearing: per-copy point estimates built from a handful of
/// pairs jitter far beyond the tolerance, and downgrading on jitter
/// alone turns real regressions into silent `inconclusive (placement)`
/// rows, while a tight CI alone flags the small per-copy divergences
/// that every duplicated draw carries. `Unchanged` and `Inconclusive`
/// verdicts stand, and an unduplicated draw (no copy evidence) is
/// untouched.
#[must_use]
pub fn settle_copies(
    verdict: Verdict,
    copies: &[CopyEvidence],
    pooled_diff: f64,
) -> (Verdict, Option<InconclusiveReason>) {
    let pcts: Vec<f64> = copies.iter().map(|copy| copy.pct).collect();
    let contradicts = !copies_agree(&pcts)
        && copies.iter().any(|copy| {
            copy.ci
                .is_some_and(|(lo, hi)| hi < pooled_diff || lo > pooled_diff)
        });
    if matches!(verdict, Verdict::Improved | Verdict::Regressed) && contradicts {
        (Verdict::Inconclusive, Some(InconclusiveReason::Placement))
    } else {
        (verdict, None)
    }
}

/// Fraction of `max_time_ns` a first draw may cost to earn a
/// confirmation draw.
const CONFIRM_BUDGET_DIVISOR: u64 = 4;

/// Fixed spawn-cost floor added to the first draw's wall time in the
/// confirmation budget: the redraw pays two process spawns (exec,
/// dynamic linking, plan construction, handshake) per copy on top of
/// the repeated measurement.
const SPAWN_FLOOR_NS: u64 = 30_000_000;

/// Probe-cost floor per copy in slice multiples: a redraw re-probes
/// every worker, and one probe costs up to the priming round plus five
/// doubling rounds, each at `slice_ns` scale — two arms per copy. With
/// this floor in the budget, a raised `--slice` can no longer make the
/// projected draw cost (probes scale with it) outgrow the actual draw
/// while the budget still projects it as free.
const PROBE_FLOOR_SLICES: u64 = 6;

/// Magnitude tolerance of the confirmation: the two draws agree when
/// `|pct1 - pct2| <= CONFIRM_MAGNITUDE_TOL * max(|pct1|, |pct2|)`
/// (magnitudes within a factor of about two). Placement bias perturbs
/// both the sign and the magnitude of the effect, while genuine effects
/// are magnitude-stable across draws, so sign agreement alone would
/// keep a verdict whose headline number is placement-dependent. A zero
/// baseline mean degenerates both percents to zero, and zero against
/// zero agrees under this rule, leaving verdict equality to decide.
const CONFIRM_MAGNITUDE_TOL: f64 = 0.5;

/// Settle a change verdict against independent code-layout draws.
///
/// The per-process placement of the two bodies is a fixed effect: identical
/// machine code at two addresses has measured from about one percent to a
/// 1.9x difference. Interleaving cancels drift, and more pairs only tighten
/// the CI around a biased mean. A change verdict (`Improved`/`Regressed`)
/// is therefore confirmed when `redraw`, the same measurement in a fresh
/// process (a new address-space placement), reproduces both its verdict
/// and its magnitude; any other reply downgrades it to `Inconclusive`.
/// `Unchanged` and `Inconclusive` stand as measured. `draws` redraws run
/// under that rule (`--confirm-draws`, default 1): a false verdict whose
/// per-draw survival probability is `p` survives `K` draws with
/// probability `p^K`, so strict gates pay for extra draws. `draws == 0`
/// disables the confirmation.
///
/// The returned record tells what happened ([`Confirmation`]); the caller
/// derives the settled verdict from it. `None` means no confirmation was
/// attempted. Each redraw costs about the first draw plus two process
/// spawns per copy and one probe sequence per copy of both arms — a
/// duplicated pair redraws through one worker pair per copy, and every
/// worker re-probes before sampling — so the whole sequence runs only
/// while `draws` times that projected cost stays within
/// `max_time_ns / CONFIRM_BUDGET_DIVISOR`:
/// light bodies always confirm, and an expensive draw keeps its
/// single-draw verdict instead of multiplying a long measurement. The
/// rule is all-or-nothing: the requested draw count runs in full or the
/// confirmation is `Skipped`, so the recorded draw count never quietly
/// falls short of the survival math.
pub fn confirm_verdict(
    first: Verdict,
    first_pct: f64,
    first_cost_ns: u64,
    copies: usize,
    draws: usize,
    cfg: &MeasureConfig,
    mut redraw: impl FnMut() -> Result<ConfirmDraw, Error>,
) -> Option<Confirmation> {
    if !matches!(first, Verdict::Improved | Verdict::Regressed) || draws == 0 {
        return None;
    }
    let copies = copies.max(1) as u64;
    let spawn_floor_ns = SPAWN_FLOOR_NS.saturating_mul(copies);
    // Every redraw probes every copy of both arms before sampling.
    let probe_floor_ns = cfg
        .slice_ns
        .saturating_mul(PROBE_FLOOR_SLICES)
        .saturating_mul(2)
        .saturating_mul(copies);
    let per_draw_ns = first_cost_ns
        .saturating_add(spawn_floor_ns)
        .saturating_add(probe_floor_ns);
    if per_draw_ns.saturating_mul(draws as u64) > cfg.max_time_ns / CONFIRM_BUDGET_DIVISOR {
        return Some(Confirmation::Skipped);
    }
    let mut completed: Vec<ConfirmDraw> = Vec::with_capacity(draws);
    for _ in 0..draws {
        match redraw() {
            // The failure is environmental (spawn, protocol, worker
            // crash): it decides nothing about the verdict, which stands.
            Err(err) => {
                return Some(Confirmation::Failed {
                    reason: err.to_string(),
                    draws: completed,
                });
            },
            Ok(draw) => {
                let agrees = draw.verdict == first && magnitudes_agree(draw.pct, first_pct);
                completed.push(draw);
                if !agrees {
                    return Some(Confirmation::Unconfirmed {
                        second_verdict: draw.verdict,
                        second_pct: draw.pct,
                        second_ci: draw.ci,
                        draws: completed,
                    });
                }
            },
        }
    }
    let last = completed[completed.len() - 1];
    Some(Confirmation::Confirmed {
        second_pct: last.pct,
        second_ci: last.ci,
        draws: completed,
    })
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
    /// reply lines and the loop result. With a frame, every reply must
    /// carry the token and the script's unframed lines are stray noise.
    fn serve(script: &str, bench_id: &str, f: BenchFn<'_>) -> (Vec<Value>, Result<(), Error>) {
        serve_framed(script, bench_id, None, f)
    }

    fn serve_framed(
        script: &str,
        bench_id: &str,
        frame: Option<&Frame>,
        f: BenchFn<'_>,
    ) -> (Vec<Value>, Result<(), Error>) {
        let mut out = Vec::new();
        let result = worker_serve(Cursor::new(script.to_owned()), &mut out, bench_id, frame, f);
        let text = String::from_utf8(out).expect("serve wrote utf-8");
        let replies: Vec<Value> = text
            .lines()
            .map(|line| {
                let payload = frame.map_or(line, |frame| {
                    frame.strip(line).expect("serve framed every reply")
                });
                serde_json::from_str(payload).expect("serve wrote line-JSON")
            })
            .collect();
        (replies, result)
    }

    fn kind(reply: &Value) -> &str {
        reply.get("type").and_then(Value::as_str).expect("typed")
    }

    #[test]
    fn serve_handshake_probe_run_done() {
        let script = concat!(
            "{\"type\":\"hello\",\"version\":3,\"bench_id\":\"prog\"}\n",
            "{\"type\":\"probe\",\"slice_ns\":1000}\n",
            "{\"type\":\"run\",\"iters\":3}\n",
            "{\"type\":\"done\"}\n",
        );
        let mut body = || {};
        let (replies, result) = serve(script, "prog", &mut body);
        result.expect("serve ended cleanly on done");
        assert_eq!(replies.len(), 3);
        assert_eq!(kind(&replies[0]), "hello");
        assert_eq!(replies[0]["version"], 3);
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
            "{\"type\":\"hello\",\"version\":3,\"bench_id\":\"lazy\"}\n",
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
            "{\"type\":\"hello\",\"version\":3,\"bench_id\":\"prog\"}\n",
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
    fn serve_framed_tolerates_stray_lines_on_the_command_stream() {
        // Stray output reaching the worker's stdin — plain noise, and a
        // protocol-shaped decoy — never reaches the command dispatch:
        // only framed lines are commands, and every reply carries the
        // token.
        let frame = Frame::new();
        let token = frame.token();
        let script = format!(
            "noise before the handshake\n{token} \
             {{\"type\":\"hello\",\"version\":3,\"bench_id\":\"prog\"}}\n{{\"type\":\"ping\"}}\\
             n{token} {{\"type\":\"done\"}}\n"
        );
        let mut body = || {};
        let (replies, result) = serve_framed(&script, "prog", Some(&frame), &mut body);
        result.expect("serve ended cleanly on done");
        assert_eq!(replies.len(), 1);
        assert_eq!(kind(&replies[0]), "hello");
        assert_eq!(replies[0]["bench_id"], "prog");
    }

    #[test]
    fn internal_env_keys_share_the_reserved_prefix() {
        for key in [RPC_TOKEN_KEY, LAYOUT_PAD_KEY, ARM_COPY_KEY] {
            assert!(key.starts_with(INTERNAL_ENV_PREFIX), "{key}");
        }
    }

    #[test]
    fn frame_tokens_are_unique_and_classify_lines() {
        let a = Frame::new();
        let b = Frame::new();
        assert_ne!(a.token(), b.token(), "each spawn draws its own token");
        // The token carries no delimiter, so classification is exact.
        assert!(a.token().bytes().all(|byte| byte.is_ascii_hexdigit()));
        let line = format!("{} {{}}", a.token());
        assert_eq!(a.strip(&line), Some("{}"));
        assert_eq!(b.strip(&line), None);
    }

    #[test]
    fn serve_rejects_unknown_command() {
        let script = concat!(
            "{\"type\":\"hello\",\"version\":3,\"bench_id\":\"prog\"}\n",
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
        let script = "{\"type\":\"hello\",\"version\":2,\"bench_id\":\"prog\"}\n";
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
        let script = "{\"type\":\"hello\",\"version\":3,\"bench_id\":\"other/bench\"}\n";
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

    /// Precomputed (candidate, baseline) pair stream. `copies` cycles the
    /// reported copy like the live source does (pair `i` is copy
    /// `i % copies`).
    struct MockSource {
        pairs: Vec<(u64, u64)>,
        pos: usize,
        copies: usize,
    }

    impl MockSource {
        fn new(pairs: Vec<(u64, u64)>) -> Self {
            Self {
                pairs,
                pos: 0,
                copies: 1,
            }
        }

        fn cycling(pairs: Vec<(u64, u64)>, copies: usize) -> Self {
            Self {
                pairs,
                pos: 0,
                copies,
            }
        }
    }

    impl PairSource for MockSource {
        fn next_pair(&mut self) -> Result<Option<Pair>, Error> {
            if self.pos >= self.pairs.len() {
                return Ok(None);
            }
            let (cand_ns, base_ns) = self.pairs[self.pos];
            let copy = self.pos % self.copies.max(1);
            self.pos += 1;
            Ok(Some(Pair {
                cand_ns,
                base_ns,
                copy,
            }))
        }
    }

    /// SampleClient recording the global request order and the requested
    /// copy across both sides.
    struct RecordingClient {
        name: &'static str,
        ns: u64,
        log: std::rc::Rc<std::cell::RefCell<Vec<(&'static str, usize)>>>,
    }

    impl SampleClient for RecordingClient {
        fn sample(&mut self, _iters: u64, copy: usize) -> Result<u64, Error> {
            self.log.borrow_mut().push((self.name, copy));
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
        let mut src = MockSource::new(vec![(800, 1000); 1000]);
        let out = pair_loop(&mut src, 1, 1, 1, &cfg(u64::MAX)).unwrap();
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
        let mut src = MockSource::new(vec![(1001, 1000), (999, 1000), (1002, 1000), (998, 1000)]);
        let out = pair_loop(&mut src, 1, 1, 1, &cfg(u64::MAX)).unwrap();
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
        let mut src = MockSource::new(pairs);
        let out = pair_loop(&mut src, 1, 1, 1, &cfg(u64::MAX)).unwrap();
        assert_eq!(out.verdict, Verdict::Unchanged);
        assert_eq!(out.pairs, 16);
        assert_close(out.diff_mean, 0.0, 1e-12);
    }

    #[test]
    fn wall_time_cap_reports_inconclusive() {
        // Alternating +-1000 ns diffs keep the CI ambiguous; 8000 ns of
        // accumulated sample time exceeds the 7999 ns cap after the
        // first batch.
        let mut src = MockSource::new(vec![(0, 1000), (2000, 1000), (0, 1000), (2000, 1000)]);
        let out = pair_loop(&mut src, 1, 1, 1, &cfg(7_999)).unwrap();
        assert_eq!(out.verdict, Verdict::Inconclusive);
        assert_eq!(out.pairs, 4);
        assert_close(out.diff_mean, 0.0, 1e-12);
    }

    #[test]
    fn cap_counts_the_stopping_checks_own_time() {
        // Zero-time pairs under a 10 ns budget: the sampled time alone
        // never reaches the cap, but the checks' own wall time does, so
        // the loop stops after one batch instead of running the source
        // to exhaustion.
        let mut src = MockSource::new(vec![(0, 0); MAX_PAIRS + BATCH_PAIRS]);
        let out = pair_loop(&mut src, 1, 1, 1, &cfg(10)).unwrap();
        assert_eq!(out.verdict, Verdict::Inconclusive);
        assert_eq!(out.inconclusive_reason, Some(InconclusiveReason::Cap));
        assert_eq!(out.pairs, 4);
    }

    #[test]
    fn stopping_checks_recompute_on_a_doubling_schedule() {
        // Alternating +-104 ns diffs tighten under the 2% precision
        // target from 108 pairs, but the doubling schedule holds the
        // next power of two: per-batch re-analysis would stop at 108.
        let pairs: Vec<(u64, u64)> = (0..1000)
            .map(|i| (if i % 2 == 0 { 1104 } else { 896 }, 1000))
            .collect();
        let mut src = MockSource::new(pairs);
        let noisy = MeasureConfig {
            noise_threshold: 0.05,
            ..cfg(u64::MAX)
        };
        let out = pair_loop(&mut src, 1, 1, 1, &noisy).unwrap();
        assert_eq!(out.verdict, Verdict::Unchanged);
        assert_eq!(out.pairs, 128);
        assert!(out.diff_mean.abs() < 1e-9, "diff_mean {}", out.diff_mean);
    }

    #[test]
    fn pair_count_cap_reports_inconclusive() {
        // Antisymmetric diffs of growing magnitude keep the CI
        // straddling the noise band at every check, and every pair
        // reports time, so only the pair-count cap ends the loop.
        let pairs: Vec<(u64, u64)> = (0..MAX_PAIRS + 2 * BATCH_PAIRS)
            .map(|i| {
                let mag = i64::try_from(100 + (i / 2) % 900).expect("fits i64");
                let diff = if i % 2 == 0 { mag } else { -mag };
                ((1000 + diff) as u64, 1000)
            })
            .collect();
        let mut src = MockSource::new(pairs);
        let narrow_band = MeasureConfig {
            noise_threshold: 0.0005,
            ..cfg(u64::MAX)
        };
        let out = pair_loop(&mut src, 1, 1, 1, &narrow_band).unwrap();
        assert_eq!(out.verdict, Verdict::Inconclusive);
        assert_eq!(out.inconclusive_reason, Some(InconclusiveReason::Cap));
        assert_eq!(out.pairs, MAX_PAIRS + BATCH_PAIRS);
    }

    #[test]
    fn diff_iqr_floor_scales_down_by_the_iteration_count() {
        // 5000 iterations per side on a 20 ns-tick clock: one sample
        // tick is 0.004 ns/iter. A single 5 ns/iter outlier among 32
        // diffs: the scaled floor keeps the fences tight and the outlier
        // is trimmed.
        let mut d = vec![0.0; 32];
        d[7] = 5.0;
        let (mean, ci) = diff_estimate(&d, 0.95, 20.0 / 5_000.0);
        assert_eq!(mean, 0.0);
        assert_eq!(ci, (0.0, 0.0));
        // The unscaled per-sample tick widens the fences to +-30 ns/iter
        // and keeps the outlier.
        let (mean, ci) = diff_estimate(&d, 0.95, 20.0);
        assert_close(mean, 5.0 / 32.0, 1e-12);
        assert_ne!(ci, (0.0, 0.0));
    }

    #[test]
    fn pair_loop_scales_the_iqr_floor_by_the_iteration_count() {
        // 5000 iterations per side on a 20 ns-tick clock: per-iteration
        // diffs sit at hundredths of a nanosecond, far below one tick.
        // Two 4x outliers among 32 pairs: with the floor scaled to
        // per-iteration units they are trimmed and the diff mean stays
        // on the inliers; the unscaled tick would widen the fences to
        // +-30 ns/iter and drag the mean to the outliers. A zero noise
        // band keeps the CI straddling, so the loop runs to the source
        // end and the final estimate tells them apart.
        let jitter = [100i64, -100, 0, 0];
        let pairs: Vec<(u64, u64)> = (0..32)
            .map(|i| {
                let cand =
                    if i == 15 || i == 31 { 60_000 } else { (15_000 + jitter[i % 4]) as u64 };
                (cand, 15_000)
            })
            .collect();
        let mut src = MockSource::new(pairs);
        let tick_cfg = MeasureConfig {
            noise_threshold: 0.0,
            timer_resolution_ns: 20,
            ..cfg(u64::MAX)
        };
        let out = pair_loop(&mut src, 5_000, 5_000, 1, &tick_cfg).unwrap();
        assert_eq!(out.verdict, Verdict::Inconclusive);
        assert_eq!(out.pairs, 32);
        assert!(out.diff_mean.abs() < 1e-9, "diff_mean {}", out.diff_mean);
        assert!(out.ci.1 < 0.01 && out.ci.0 > -0.01, "ci {:?}", out.ci);
    }

    #[test]
    fn asymmetric_iteration_counts_normalize_per_side() {
        // The candidate runs 10 iterations per sample, the baseline 20:
        // equal per-iteration work (1000 ns) must pair to a zero diff
        // despite the different raw sample scales.
        let mut src = MockSource::new(vec![(10_000, 20_000); 1000]);
        let out = pair_loop(&mut src, 10, 20, 1, &cfg(u64::MAX)).unwrap();
        assert_eq!(out.verdict, Verdict::Unchanged);
        assert_close(out.diff_mean, 0.0, 1e-12);
        assert_close(percent(out.diff_mean, out.base_mean), 0.0, 1e-12);
        assert_eq!(out.cand_ns, vec![10_000; 4]);
        assert_eq!(out.base_ns, vec![20_000; 4]);

        // A genuinely slower candidate (1200 vs 1000 ns/iter) regresses
        // even across the asymmetric iteration counts.
        let mut src = MockSource::new(vec![(12_000, 20_000); 1000]);
        let out = pair_loop(&mut src, 10, 20, 1, &cfg(u64::MAX)).unwrap();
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
        let mut src = MockSource::new(vec![
            (970, 1000),
            (1030, 1000),
            (970, 1000),
            (1030, 1000),
            (1000, 1000),
            (1000, 1000),
        ]);
        let out = pair_loop(&mut src, 1, 1, 1, &cfg(u64::MAX)).unwrap();
        assert_eq!(out.pairs, 6);
        assert_eq!(out.verdict, Verdict::Inconclusive);
    }

    #[test]
    fn copy_cycling_sweeps_the_placement_draw_per_pair() {
        use std::{cell::RefCell, rc::Rc};

        // A duplicated draw routes pair i to copy i % copies of both arms,
        // keeping the request order alternating per pair (DESIGN 5.3).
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
            copies: 4,
        };
        let mut pairs = pairs;
        for _ in 0..8 {
            pairs.next_pair().unwrap().unwrap();
        }
        assert_eq!(*log.borrow(), [
            ("A", 0),
            ("B", 0),
            ("B", 1),
            ("A", 1),
            ("A", 2),
            ("B", 2),
            ("B", 3),
            ("A", 3),
            ("A", 0),
            ("B", 0),
            ("B", 1),
            ("A", 1),
            ("A", 2),
            ("B", 2),
            ("B", 3),
            ("A", 3),
        ]);
    }

    #[test]
    fn pair_loop_groups_per_copy_evidence() {
        // Eight pairs over four copies: copies 0 and 1 read +10%, copies
        // 2 and 3 read -10%, one pair per copy per sweep. Constant
        // per-copy diffs carry a zero variance, so their intervals
        // degenerate and report `None`.
        let mut src = MockSource::cycling(
            vec![
                (1100, 1000),
                (900, 1000),
                (1100, 1000),
                (900, 1000),
                (1100, 1000),
                (900, 1000),
                (1100, 1000),
                (900, 1000),
            ],
            4,
        );
        let out = pair_loop(&mut src, 1, 1, 4, &cfg(u64::MAX)).unwrap();
        assert_eq!(out.pairs, 8);
        assert_eq!(out.copy_evidence.len(), 4, "one entry per measured copy");
        assert_close(out.copy_evidence[0].pct, 10.0, 1e-12);
        assert_close(out.copy_evidence[1].pct, -10.0, 1e-12);
        assert_close(out.copy_evidence[2].pct, 10.0, 1e-12);
        assert_close(out.copy_evidence[3].pct, -10.0, 1e-12);
        assert_eq!(
            out.copy_evidence
                .iter()
                .map(|c| c.pairs)
                .collect::<Vec<_>>(),
            vec![2, 2, 2, 2],
            "two pairs per copy over two sweeps"
        );
        assert!(
            out.copy_evidence.iter().all(|c| c.ci.is_none()),
            "constant per-copy diffs carry no interval"
        );
        // Unmeasured copies report no entry: five copies, one batch of
        // four pairs covers copies 0..4 only.
        let mut src = MockSource::cycling(vec![(1000, 1000); 4], 5);
        let out = pair_loop(&mut src, 1, 1, 5, &cfg(u64::MAX)).unwrap();
        assert_eq!(out.copy_evidence.len(), 4, "copy 4 stays unmeasured");
    }

    #[test]
    fn kept_trim_selects_the_whole_reported_trio() {
        // Twenty pairs with one outlying pair (candidate 60x, baseline
        // 2x): the trim on the paired diffs selects the kept set, and
        // the candidate and baseline means rest on the same kept pairs,
        // so the outlier leaves the trio together instead of widening
        // the candidate interval and skewing the percent denominator
        // while the diff was already trimmed. A zero noise band keeps
        // the CI straddling, so the loop runs to the source end and the
        // final estimates tell the kept set apart.
        let jitter = [100i64, -100, 0, 0];
        let mut pairs: Vec<(u64, u64)> = (0..20)
            .map(|i| (1000u64.saturating_add_signed(jitter[i % 4]), 1000))
            .collect();
        pairs[7] = (60_000, 2000);
        let mut src = MockSource::new(pairs);
        let zero_band = MeasureConfig {
            noise_threshold: 0.0,
            ..cfg(u64::MAX)
        };
        let out = pair_loop(&mut src, 1, 1, 1, &zero_band).unwrap();
        assert_eq!(out.pairs, 20);
        // The kept set excludes the outlier pair on every side.
        assert_close(out.cand_mean, 1000.0, 1e-12);
        assert_close(out.base_mean, 1000.0, 1e-12);
        assert!(out.diff_mean.abs() < 1e-9, "diff_mean {}", out.diff_mean);
        assert!(out.cand_ci.1 - out.cand_ci.0 > 0.0, "kept pairs jitter");
        // At or below the trim threshold every pair is kept, so short
        // runs report raw means.
        let kept = kept_by_diff_trim(&[1.0, 2.0, 3.0], 0.0);
        assert_eq!(kept, vec![0, 1, 2]);
    }

    #[test]
    fn duplicated_change_verdict_waits_for_two_pairs_per_copy() {
        // A decisive change verdict after one batch leaves one pair per
        // copy under the default copy count; per-copy percents from a
        // single pair are pure jitter, so the loop samples a second
        // batch before stopping. Unduplicated draws keep the one-batch
        // stop.
        let mut src = MockSource::cycling(vec![(800, 1000); 8], 4);
        let out = pair_loop(&mut src, 1, 1, 4, &cfg(u64::MAX)).unwrap();
        assert_eq!(out.verdict, Verdict::Improved);
        assert_eq!(
            out.pairs, 8,
            "the change verdict waits for two pairs per copy"
        );
        let mut src = MockSource::new(vec![(800, 1000); 8]);
        let plain = pair_loop(&mut src, 1, 1, 1, &cfg(u64::MAX)).unwrap();
        assert_eq!(plain.verdict, Verdict::Improved);
        assert_eq!(
            plain.pairs, 4,
            "an unduplicated draw keeps the one-batch stop"
        );
    }

    #[test]
    fn cap_outranks_a_gated_change_verdict() {
        // The same decisive diff with a cap the first batch already
        // exceeds: the gated verdict cannot stop the loop, and the cap
        // fires with one pair per copy.
        let pairs = vec![(0, 1000), (4000, 1000), (0, 1000), (4000, 1000)];
        let mut src = MockSource::cycling(pairs, 4);
        let out = pair_loop(&mut src, 1, 1, 4, &cfg(9_999)).unwrap();
        assert_eq!(out.verdict, Verdict::Inconclusive);
        assert_eq!(out.inconclusive_reason, Some(InconclusiveReason::Cap));
        assert_eq!(out.pairs, 4);
    }

    #[test]
    fn unchanged_and_precision_stops_ignore_the_copy_gate() {
        // The gate belongs to change verdicts only: a precise
        // `Unchanged` stops after one batch even with one pair per copy.
        let pairs = vec![(1001, 1000), (999, 1000), (1002, 1000), (998, 1000)];
        let mut src = MockSource::cycling(pairs, 4);
        let out = pair_loop(&mut src, 1, 1, 4, &cfg(u64::MAX)).unwrap();
        assert_eq!(out.verdict, Verdict::Unchanged);
        assert_eq!(out.pairs, 4);
    }

    #[test]
    fn duplicated_draw_shares_the_wall_time_cap() {
        // The copy sweep shares the draw's cap: the same accumulated
        // sample time that fires the cap for an unduplicated draw fires
        // it for a duplicated one, with one batch of four pairs leaving
        // one pair per copy.
        let mut src =
            MockSource::cycling(vec![(0, 1000), (2000, 1000), (0, 1000), (2000, 1000)], 4);
        let out = pair_loop(&mut src, 1, 1, 4, &cfg(7_999)).unwrap();
        assert_eq!(out.verdict, Verdict::Inconclusive);
        assert_eq!(out.inconclusive_reason, Some(InconclusiveReason::Cap));
        assert_eq!(out.pairs, 4, "the cap fires after one batch, copies or not");
        assert_eq!(out.copy_evidence.len(), 4);
        assert_close(out.copy_evidence[0].pct, -100.0, 1e-12);
        assert_close(out.copy_evidence[1].pct, 100.0, 1e-12);
    }

    #[test]
    fn copies_agree_requires_sign_and_magnitude() {
        // Agreement: same sign, magnitudes within the tolerance of the
        // largest (0.5x here).
        assert!(copies_agree(&[]), "no copies measured");
        assert!(copies_agree(&[10.0]), "a single copy agrees with itself");
        assert!(copies_agree(&[10.0, 12.0, 8.0]));
        assert!(copies_agree(&[-10.0, -12.0, -8.0]), "negative signs agree");
        // Sign disagreement.
        assert!(!copies_agree(&[10.0, -10.0]));
        assert!(!copies_agree(&[10.0, 12.0, -0.1]));
        // Magnitude disagreement against the largest copy; zero is a
        // magnitude like any other (only zero against zero agrees, the
        // degenerate zero-baseline case).
        assert!(!copies_agree(&[10.0, 40.0]));
        assert!(!copies_agree(&[10.0, 12.0, 60.0]));
        assert!(!copies_agree(&[0.0, 10.0]));
        assert!(!copies_agree(&[0.0, -10.0]));
        // Zero agrees on sign with anything, and zero against zero agrees.
        assert!(copies_agree(&[0.0, 0.0]));
    }

    #[test]
    fn copies_range_spans_min_to_max() {
        assert_eq!(copies_range(&[]), (0.0, 0.0));
        assert_eq!(copies_range(&[7.0]), (7.0, 7.0));
        assert_eq!(copies_range(&[10.0, -40.0, 12.0]), (-40.0, 12.0));
    }

    /// One per-copy evidence entry, for `settle_copies` assertions.
    fn copy(pct: f64, pairs: usize, ci: Option<(f64, f64)>) -> CopyEvidence {
        CopyEvidence { pct, pairs, ci }
    }

    #[test]
    fn settle_copies_downgrades_change_verdicts_a_copy_ci_excludes() {
        // A copy whose CI fully excludes the pooled diff contradicts
        // the pooled effect: the change verdict downgrades and names
        // the reason.
        let copies = &[
            copy(10.0, 8, Some((9.0, 11.0))),
            copy(-2.0, 8, Some((-2.5, -1.5))),
        ];
        assert_eq!(
            settle_copies(Verdict::Regressed, copies, 1.0),
            (Verdict::Inconclusive, Some(InconclusiveReason::Placement))
        );
        // A copy whose CI still covers the pooled effect does not
        // contradict it, however far its point estimate drifted: the
        // sign and magnitude tolerance alone never downgrades.
        let copies = &[
            copy(-10.0, 8, Some((-50.0, 30.0))),
            copy(12.0, 8, Some((10.0, 14.0))),
        ];
        assert_eq!(
            settle_copies(Verdict::Regressed, copies, 11.0),
            (Verdict::Regressed, None)
        );
        // And a tight CI alone does not either: a copy whose percent
        // stays within the tolerance keeps the verdict even when its
        // interval excludes the pooled effect.
        let copies = &[
            copy(12.0, 8, Some((11.9, 12.1))),
            copy(10.0, 8, Some((9.9, 10.1))),
        ];
        assert_eq!(
            settle_copies(Verdict::Regressed, copies, 11.0),
            (Verdict::Regressed, None)
        );
        // Copies without an interval (a single pair, or a zero variance)
        // carry no spread information and never downgrade.
        let copies = &[copy(10.0, 1, None), copy(-10.0, 2, None)];
        assert_eq!(
            settle_copies(Verdict::Regressed, copies, 1.0),
            (Verdict::Regressed, None)
        );
        // Non-change verdicts stand without a reason, and an
        // unduplicated draw carries no copy evidence and is untouched.
        let copies = &[copy(-10.0, 8, Some((-11.0, -9.0)))];
        assert_eq!(
            settle_copies(Verdict::Unchanged, copies, 1.0),
            (Verdict::Unchanged, None)
        );
        assert_eq!(
            settle_copies(Verdict::Inconclusive, copies, 1.0),
            (Verdict::Inconclusive, None)
        );
        assert_eq!(
            settle_copies(Verdict::Regressed, &[], 1.0),
            (Verdict::Regressed, None)
        );
    }

    #[test]
    fn duplicated_change_verdict_settles_on_a_copy_ci_excluding_the_pooled_diff() {
        // Three copies read a -20% effect, the fourth reads +5%: when
        // the fourth copy's two-pair interval is tight enough to
        // exclude the pooled -137.5 ns, the sign flip is confirmed and
        // the change verdict downgrades to `inconclusive (placement)`;
        // when its pairs jitter wide enough for the interval to cover
        // the pooled diff, the same sign flip stays unconfirmed noise
        // and the verdict stands.
        let decisive = vec![
            (800, 1000),
            (800, 1000),
            (1045, 1000),
            (800, 1000),
            (800, 1000),
            (800, 1000),
            (1055, 1000),
            (800, 1000),
        ];
        let mut src = MockSource::cycling(decisive, 4);
        let out = pair_loop(&mut src, 1, 1, 4, &cfg(u64::MAX)).unwrap();
        assert_eq!(out.verdict, Verdict::Improved);
        assert_eq!(out.pairs, 8, "two pairs per copy before the verdict stops");
        assert_close(out.diff_mean, -137.5, 1e-12);
        let (verdict, placement) = settle_copies(out.verdict, &out.copy_evidence, out.diff_mean);
        assert_eq!(
            (verdict, placement),
            (Verdict::Inconclusive, Some(InconclusiveReason::Placement))
        );
        // The same layout with copy 2 jittering to 0% and +10%: the mean
        // still reads +5%, but the wide interval covers the pooled
        // effect, so the sign flip stays noise and the verdict stands.
        let noisy = vec![
            (800, 1000),
            (800, 1000),
            (1000, 1000),
            (800, 1000),
            (800, 1000),
            (800, 1000),
            (1100, 1000),
            (800, 1000),
        ];
        let mut src = MockSource::cycling(noisy, 4);
        let out = pair_loop(&mut src, 1, 1, 4, &cfg(u64::MAX)).unwrap();
        assert_eq!(out.verdict, Verdict::Improved);
        let (verdict, placement) = settle_copies(out.verdict, &out.copy_evidence, out.diff_mean);
        assert_eq!((verdict, placement), (Verdict::Improved, None));
    }

    #[test]
    fn worker_read_timeout_scales_with_the_knobs() {
        // Default-scale knobs sit under the 30 s floor; a raised
        // --slice stretches one probe sequence's worth of waiting, and a
        // raised --max-time its quarter, so one legal sample can never
        // be killed by the reply timeout.
        let base = MeasureConfig {
            slice_ns: 5_000_000,
            max_time_ns: 10_000_000_000,
            ..cfg(0)
        };
        assert_eq!(worker_read_timeout(&base), Duration::from_secs(30));
        let big_slice = MeasureConfig {
            slice_ns: 30_000_000_000,
            ..base
        };
        assert_eq!(worker_read_timeout(&big_slice), Duration::from_secs(240));
        let slow = MeasureConfig {
            max_time_ns: 400_000_000_000,
            ..base
        };
        assert_eq!(worker_read_timeout(&slow), Duration::from_secs(100));
    }

    #[test]
    fn confirm_verdict_spawn_floor_scales_with_copies() {
        // A duplicated redraw spawns one worker pair per copy, so the
        // budget gate adds the spawn floor per copy: the same first-draw
        // cost attempts for one copy and skips for four.
        let skipped = confirm_verdict(
            Verdict::Regressed,
            1.0,
            29_999_999,
            4,
            1,
            &cfg(240_000_000),
            || panic!("no confirmation draw"),
        );
        assert_eq!(skipped, Some(Confirmation::Skipped));
        let attempted = confirm_verdict(
            Verdict::Regressed,
            1.0,
            29_999_999,
            1,
            1,
            &cfg(260_000_000),
            || {
                Ok(ConfirmDraw {
                    verdict: Verdict::Regressed,
                    pct: 1.0,
                    ci: (0.0, 2.0),
                })
            },
        );
        assert!(
            matches!(attempted, Some(Confirmation::Confirmed { .. })),
            "{attempted:?}"
        );
    }

    #[test]
    fn confirm_verdict_budget_counts_the_redraw_probes() {
        // Every redraw probes each copy of both arms before sampling,
        // and one probe costs up to six slice-scale rounds: with a big
        // slice, the probe floor alone can exceed the budget even
        // though the first draw itself was cheap. The projected cost
        // must count it, or a raised --slice would buy redraws whose
        // probes do not fit.
        let big_slice = MeasureConfig {
            slice_ns: 100_000_000,
            ..cfg(240_000_000)
        };
        let skipped = confirm_verdict(
            Verdict::Regressed,
            1.0,
            0,
            1,
            1,
            &big_slice,
            || panic!("no confirmation draw"),
        );
        assert_eq!(skipped, Some(Confirmation::Skipped));
        let small = MeasureConfig {
            slice_ns: 1_000,
            ..cfg(240_000_000)
        };
        let attempted = confirm_verdict(
            Verdict::Regressed,
            1.0,
            0,
            1,
            1,
            &small,
            || {
                Ok(ConfirmDraw {
                    verdict: Verdict::Regressed,
                    pct: 1.0,
                    ci: (0.0, 2.0),
                })
            },
        );
        assert!(
            matches!(attempted, Some(Confirmation::Confirmed { .. })),
            "{attempted:?}"
        );
    }

    #[test]
    fn compare_arms_copies_reports_per_copy_agreement() {
        // Four copies of two genuinely different arms: every copy reads
        // the same ~60% improvement, so the change verdict stands and
        // the outcome carries the copy sweep.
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
            // Eight pairs of two ~1 ms arms fit: the per-copy evidence
            // gate doubles the pairs a change verdict needs.
            max_time_ns: 30_000_000,
            noise_threshold: 0.25,
            timer_resolution_ns: 0,
        };
        let mut cand_bodies: Vec<Box<dyn FnMut()>> = (0..4)
            .map(|_| {
                let spin = spin(60);
                Box::new(spin) as Box<dyn FnMut()>
            })
            .collect();
        let mut base_bodies: Vec<Box<dyn FnMut()>> = (0..4)
            .map(|_| {
                let spin = spin(150);
                Box::new(spin) as Box<dyn FnMut()>
            })
            .collect();
        let cand = cand_bodies
            .iter_mut()
            .map(|b| &mut **b as BenchFn)
            .collect::<Vec<_>>();
        let base = base_bodies
            .iter_mut()
            .map(|b| &mut **b as BenchFn)
            .collect::<Vec<_>>();
        let out = compare_arms_copies(cand, base, &arms_cfg);
        assert_eq!(out.verdict, Verdict::Improved);
        assert_eq!(out.layout_copies, Some(4));
        let pcts = out.copy_pcts.expect("duplicated draw carries copy pcts");
        assert_eq!(pcts.len(), 4);
        assert!(pcts.iter().all(|&pct| pct < -50.0), "{pcts:?}");
        assert_eq!(
            out.copy_pairs
                .expect("duplicated draw carries copy pair counts"),
            vec![2, 2, 2, 2],
            "the change verdict waits for two pairs per copy"
        );
        // An unduplicated draw keeps today's shape: no copy fields.
        let mut cand = spin(60);
        let mut base = spin(150);
        let plain = compare_arms(&mut cand, &mut base, &arms_cfg);
        assert_eq!(plain.layout_copies, None);
        assert_eq!(plain.copy_pcts, None);
        assert_eq!(plain.verdict, Verdict::Improved);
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
            copies: 1,
        };
        let mut pairs = pairs;
        for _ in 0..4 {
            pairs.next_pair().unwrap().unwrap();
        }
        assert_eq!(*log.borrow(), [
            ("A", 0),
            ("B", 0),
            ("B", 0),
            ("A", 0),
            ("A", 0),
            ("B", 0),
            ("B", 0),
            ("A", 0)
        ]);
    }

    #[test]
    fn confirm_verdict_keeps_non_change_verdicts_without_redraw() {
        for verdict in [Verdict::Unchanged, Verdict::Inconclusive] {
            let record = confirm_verdict(verdict, 1.0, 0, 1, 1, &cfg(10_000), || {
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
            1,
            1,
            &cfg(240_000_000),
            || panic!("no confirmation draw"),
        );
        assert_eq!(skipped, Some(Confirmation::Skipped));
        let attempted = confirm_verdict(
            Verdict::Regressed,
            1.0,
            29_999_999,
            1,
            1,
            &cfg(300_000_000),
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
                    draws: vec![draw(Verdict::Regressed, 1.6)],
                }),
            ),
            (
                draw(Verdict::Improved, -1.6),
                Some(Confirmation::Unconfirmed {
                    second_verdict: Verdict::Improved,
                    second_pct: -1.6,
                    second_ci: (-1.6 - 0.2, -1.6 + 0.2),
                    draws: vec![draw(Verdict::Improved, -1.6)],
                }),
            ),
            (
                draw(Verdict::Unchanged, 0.0),
                Some(Confirmation::Unconfirmed {
                    second_verdict: Verdict::Unchanged,
                    second_pct: 0.0,
                    second_ci: (-0.2, 0.2),
                    draws: vec![draw(Verdict::Unchanged, 0.0)],
                }),
            ),
        ] {
            let record =
                confirm_verdict(Verdict::Regressed, 1.6, 0, 1, 1, &cfg(240_000_000), || {
                    Ok(second)
                });
            assert_eq!(record, expected, "second draw {second:?}");
        }
    }

    #[test]
    fn confirm_verdict_requires_magnitude_agreement() {
        let confirm = |first_pct, second_pct| {
            confirm_verdict(
                Verdict::Regressed,
                first_pct,
                0,
                1,
                1,
                &cfg(240_000_000),
                || {
                    Ok(ConfirmDraw {
                        verdict: Verdict::Regressed,
                        pct: second_pct,
                        ci: (second_pct - 0.2, second_pct + 0.2),
                    })
                },
            )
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
        let record = confirm_verdict(Verdict::Improved, 0.0, 0, 1, 1, &cfg(240_000_000), || {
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
                second_ci: (0.0, 0.0),
                draws: vec![ConfirmDraw {
                    verdict: Verdict::Improved,
                    pct: 0.0,
                    ci: (0.0, 0.0),
                }],
            })
        );
    }

    #[test]
    fn confirm_verdict_records_a_failed_draw() {
        let record = confirm_verdict(Verdict::Improved, 1.0, 0, 1, 1, &cfg(240_000_000), || {
            Err(Error::Worker("crashed".to_owned()))
        });
        let Some(Confirmation::Failed { reason, .. }) = &record else {
            panic!("expected a failed record, got {record:?}");
        };
        assert!(reason.contains("crashed"), "{reason}");
    }

    #[test]
    fn confirm_verdict_runs_every_requested_draw() {
        // Three draws all reproduce the verdict and the magnitude: the
        // record carries all three, `second_*` describing the last.
        let drawn = std::cell::RefCell::new(0);
        let record = confirm_verdict(
            Verdict::Regressed,
            1.6,
            0,
            1,
            3,
            &cfg(1_200_000_000),
            || {
                let i = *drawn.borrow();
                *drawn.borrow_mut() += 1;
                Ok(ConfirmDraw {
                    verdict: Verdict::Regressed,
                    pct: 1.6 + f64::from(i) * 0.1,
                    ci: (1.4, 1.8),
                })
            },
        );
        let Some(Confirmation::Confirmed {
            second_pct, draws, ..
        }) = record
        else {
            panic!("expected a confirmed record");
        };
        assert_eq!(draws.len(), 3);
        assert_eq!(*drawn.borrow(), 3, "every requested draw ran");
        assert_eq!(second_pct, 1.8, "`second_*` describe the last draw");
    }

    #[test]
    fn confirm_verdict_downgrades_on_any_draw_disagreement() {
        // The second of three draws flips sign: the verdict is
        // downgraded, `second_*` describe the first dissenter, and the
        // draws list carries the sweep up to and including it.
        let drawn = std::cell::RefCell::new(0);
        let record = confirm_verdict(
            Verdict::Regressed,
            1.6,
            0,
            1,
            3,
            &cfg(1_200_000_000),
            || {
                let i = *drawn.borrow();
                *drawn.borrow_mut() += 1;
                let pct = if i == 1 { -1.6 } else { 1.6 };
                Ok(ConfirmDraw {
                    verdict: if i == 1 { Verdict::Improved } else { Verdict::Regressed },
                    pct,
                    ci: (pct - 0.2, pct + 0.2),
                })
            },
        );
        let Some(Confirmation::Unconfirmed {
            second_verdict,
            second_pct,
            draws,
            ..
        }) = record
        else {
            panic!("expected an unconfirmed record");
        };
        assert_eq!(second_verdict, Verdict::Improved);
        assert_eq!(second_pct, -1.6);
        assert_eq!(draws.len(), 2, "the sweep stops at the first dissenter");
    }

    #[test]
    fn confirm_verdict_budget_covers_the_whole_sequence() {
        // The gate multiplies the projected per-draw cost by the draw
        // count: a draw affordable once skips when three would not fit,
        // all-or-nothing so the recorded draw count never quietly falls
        // short of the requested count.
        let skipped = confirm_verdict(
            Verdict::Regressed,
            1.0,
            29_999_999,
            1,
            3,
            &cfg(260_000_000),
            || panic!("no confirmation draw"),
        );
        assert_eq!(skipped, Some(Confirmation::Skipped));
    }

    #[test]
    fn confirm_verdict_zero_draws_disable_the_confirmation() {
        let record = confirm_verdict(Verdict::Regressed, 1.0, 0, 1, 0, &cfg(240_000_000), || {
            panic!("no confirmation draw")
        });
        assert_eq!(record, None);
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
        let command = worker_command(Path::new("exe"), 7, &env, Some(2048), Some(3));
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
        let command = worker_command(Path::new("exe"), 7, &[], None, None);
        assert!(
            command
                .get_envs()
                .all(|(key, _)| key != "__TOURBILLON_LAYOUT_PAD")
        );
    }

    #[test]
    #[should_panic(expected = "confidence must be within")]
    fn infallible_compare_entries_panic_on_invalid_configs() {
        // The infallible pair and loaded entry points cannot carry the
        // error, so an invalid knob fails loud with the validated
        // message instead of silently degrading into a verdict.
        let bad = MeasureConfig {
            confidence: 1.5,
            ..cfg(u64::MAX)
        };
        let a = SampleSet {
            iters: 1,
            ns: vec![1000],
        };
        let b = SampleSet {
            iters: 1,
            ns: vec![1000],
        };
        let _ = compare_loaded(&a, &b, &bad);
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
    fn loaded_single_sample_sides_stay_inconclusive() {
        // One sample on either side degenerates the interval to the
        // point difference: a point outside the noise band would read
        // as a definite verdict with no spread evidence behind it, so a
        // small-sample loaded comparison stays inconclusive, in both
        // directions.
        let single = SampleSet {
            iters: 1,
            ns: vec![2000],
        };
        let many = SampleSet {
            iters: 1,
            ns: vec![1000; 4],
        };
        let out = compare_loaded(&single, &many, &cfg(u64::MAX));
        assert_eq!(out.verdict, Verdict::Inconclusive);
        let out = compare_loaded(&many, &single, &cfg(u64::MAX));
        assert_eq!(out.verdict, Verdict::Inconclusive);
        // Two or more samples with a constant clock carry spread
        // evidence; zero-variance intervals verdict by sign.
        let steady = SampleSet {
            iters: 1,
            ns: vec![2000; 2],
        };
        let out = compare_loaded(&steady, &many, &cfg(u64::MAX));
        assert_eq!(out.verdict, Verdict::Regressed);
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
