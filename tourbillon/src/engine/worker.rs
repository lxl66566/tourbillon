//! Line-JSON worker RPC of the comparison engine (DESIGN section 5.1).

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

use super::{clock, probe, time_n};
use crate::{
    error::Error,
    layout::ARM_COPY_KEY,
    types::{BenchFn, MeasureConfig, Timer},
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
/// ([`LAYOUT_PAD_KEY`]), the RPC framing token ([`RPC_TOKEN_KEY`]), and
/// the worker's timer ([`WORKER_TIMER_KEY`]).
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

/// Internal environment key carrying the timer a spawned worker
/// measures with (`wall` or `cpu`): the `--timer` choice is part of the
/// run's measurement config, and the worker's samples must carry the
/// same meaning as the parent's, so the spawn sites set it alongside
/// the RPC token. Workers built before the key existed ignore it and
/// measure wall time, which the `hello` handshake catches (see
/// [`Worker::spawn`]).
pub const WORKER_TIMER_KEY: &str = "__TOURBILLON_TIMER";

/// Hex digits of a framing token.
const TOKEN_LEN: usize = 16;

/// Wall-clock nanos since the Unix epoch, 0 when the clock reads
/// before the epoch: the shared seed source of the framing token and
/// the layout-pad RNG.
fn clock_seed() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64)
}

/// Stafford mix13 finalizer: the single output scrambler shared by the
/// framing token and the layout-pad RNG.
fn mix13(mut state: u64) -> u64 {
    state ^= state >> 30;
    state = state.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    state ^= state >> 27;
    state = state.wrapping_mul(0x94d0_49bb_1331_11eb);
    state ^= state >> 31;
    state
}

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
        let state = (clock_seed()
            ^ SPAWNS
                .fetch_add(1, Ordering::Relaxed)
                .wrapping_mul(0x9e37_79b9_7f4a_7c15))
            | 1;
        Self {
            token: format!("{:016x}", mix13(state)),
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
        Self {
            state: clock_seed() | 1,
        }
    }

    /// Pad length of one draw, a byte count in `0..=LAYOUT_PAD_MAX`.
    pub fn next_pad_len(&mut self) -> u16 {
        self.state ^= self.state << 13;
        self.state ^= self.state >> 7;
        self.state ^= self.state << 17;
        let mixed = mix13(self.state);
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
    let scaled_ns = cfg.slice_ns.saturating_mul(8).max(cfg.max_time_ns / 4);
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
    /// bodies. `timer` selects the clock the worker samples with and is
    /// applied through [`WORKER_TIMER_KEY`]; the handshake verifies the
    /// worker echoes it back, so a cached baseline binary built before
    /// the timer field existed (it always measures wall time) cannot
    /// silently pair wall samples against CPU-time ones — the spawn
    /// fails and the bench's comparison renders without a verdict.
    /// `env` overrides the child's environment (see [`WorkerEnv`]);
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
        timer: Timer,
        env: &[WorkerEnv],
        pad_len: Option<u16>,
        arm_copy: Option<usize>,
        read_timeout: Duration,
    ) -> Result<Worker, Error> {
        let mut command = worker_command(exe, bench_index, timer, env, pad_len, arm_copy);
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
        worker.handshake(bench_id, timer)?;
        Ok(worker)
    }

    /// Override the diagnostic label, e.g. "candidate" / "baseline".
    pub fn set_label(&mut self, label: &str) {
        self.label = label.into();
    }

    fn fail(&self, msg: impl fmt::Display) -> Error {
        Error::Worker(format!("worker {}: {msg}", self.label))
    }

    fn handshake(&mut self, bench_id: &str, timer: Timer) -> Result<(), Error> {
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
        // Additive since the timer field: the worker echoes the clock it
        // measures with. A missing echo is an older worker, which always
        // measures wall time — fine for a wall run, a mixing error the
        // caller must hear about for a CPU-time run.
        let echoed = reply
            .get("timer")
            .and_then(Value::as_str)
            .and_then(Timer::from_name);
        let mismatch = match echoed {
            Some(echoed) => echoed != timer,
            None => timer != Timer::Wall,
        };
        if mismatch {
            let got = echoed.map_or_else(
                || "wall (no timer field: a worker built before --timer existed)".to_owned(),
                |t| t.name().to_owned(),
            );
            return Err(Error::Protocol(format!(
                "worker measures with the {} clock, the run selected {} — CPU-time and wall-time \
                 samples cannot be compared",
                got,
                timer.name()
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
                    return Err(self.fail(format!("no reply within {:?}", self.read_timeout)));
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
    /// `wall_budget_ns` is the wall budget the worker's probe search runs
    /// under (derived from the run's timer and `max_time`, shared with
    /// the in-process probe), sent when the run's samples carry CPU
    /// time. The field is additive like `resolution_ns`: a worker built
    /// before it ignores the budget and keeps the plain search.
    pub(super) fn probe(
        &mut self,
        slice_ns: u64,
        resolution_ns: u64,
        wall_budget_ns: Option<u64>,
    ) -> Result<u64, Error> {
        self.send(&json!({
            "type": Msg::Probe.to_wire(),
            "slice_ns": slice_ns,
            "resolution_ns": resolution_ns,
            // `null` under the wall clock: Value::as_u64 reads null as
            // absent on the worker side.
            "wall_budget_ns": wall_budget_ns,
        }))?;
        let reply = self.recv()?;
        self.expect(&reply, Msg::ProbeResult)?;
        self.u64_field(&reply, "iters")
    }

    /// Time one sample of `iters` executions on the worker.
    pub(super) fn run(&mut self, iters: u64) -> Result<u64, Error> {
        self.send(&json!({
            "type": Msg::Run.to_wire(),
            "iters": iters,
        }))?;
        let reply = self.recv()?;
        self.expect(&reply, Msg::Sample)?;
        self.u64_field(&reply, "ns")
    }

    /// Ask the worker to exit its serve loop.
    pub(super) fn done(&mut self) -> Result<(), Error> {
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
    timer: Timer,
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
    command.env(WORKER_TIMER_KEY, timer.name());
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

/// Child side of the comparison RPC: read
/// line-JSON commands from `reader`, execute them against the bench body
/// `f`, write one line-JSON reply per command to `writer`.
///
/// `timer` is the clock the samples measure with — the dispatch side
/// resolves it from the spawn environment ([`WORKER_TIMER_KEY`]) so the
/// worker's samples carry the same meaning as the parent's run, and the
/// `hello` reply echoes it back for the handshake check. `frame`
/// token-prefixes every protocol line and skips unframed input
/// (see [`Frame`]); `None` serves bare line-JSON. `bench_id` is the
/// canonical id of the served bench: the `hello` handshake must address
/// exactly that id, so a parent passing a wrong plan index is rejected
/// here instead of serving the wrong body. A mismatch aborts with Err
/// and an error reply, so a desynced parent can never hang the child.
///
/// Commands: `hello {version, bench_id}` (version and bench-id
/// handshake, first), `probe {slice_ns, optional resolution_ns and
/// wall_budget_ns}`, `run {iters}`, `ping`; `done` or EOF ends the loop
/// with Ok. An unknown or malformed command gets an error reply and
/// aborts with Err. The body runs only through the timing closure, so
/// the warm-up is whichever timed call runs first, a probe's rounds or
/// a `run`: a `run {iters: 1}` before any probe primes a one-time lazy
/// initialization exactly as the probe's priming round does.
pub fn worker_serve(
    mut reader: impl BufRead,
    mut writer: impl Write,
    bench_id: &str,
    timer: Timer,
    frame: Option<&Frame>,
    f: BenchFn<'_>,
) -> Result<(), Error> {
    // Timing closure around the erased body, mirroring the solo flow.
    let mut measure = |iters: u64| time_n(timer, iters, f);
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
            // Additive: the parent's handshake verifies the worker
            // measures with the clock the run selected.
            "timer": timer.name(),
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
                // Optional, additive like `resolution_ns`: present when
                // the run's samples carry CPU time, whose values hide
                // the wall waits a wait-dominated body spends. Absent
                // under the wall clock (whose measurements bound each
                // round themselves) and from parents built before the
                // field; a worker built before the field ignores it in
                // turn and keeps the plain search, whose stretchy round
                // is then bounded only by the parent's per-reply read
                // timeout (`worker_read_timeout`).
                let min_timing_ns = clock::probe_min_timing_ns(resolution_ns);
                let iters = match cmd.get("wall_budget_ns").and_then(Value::as_u64) {
                    Some(wall_budget_ns) => probe::probe_with_wall_budget(
                        &mut measure,
                        slice_ns,
                        min_timing_ns,
                        Duration::from_nanos(wall_budget_ns),
                    ),
                    None => probe::probe(&mut measure, slice_ns, min_timing_ns),
                };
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

#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        ffi::{OsStr, OsString},
        io::Cursor,
    };

    use super::*;

    fn cfg(max_time_ns: u64) -> MeasureConfig {
        MeasureConfig {
            slice_ns: 1_000,
            precision: 0.02,
            confidence: 0.95,
            max_time_ns,
            noise_threshold: 0.01,
            min_samples: 0,
            timer: Timer::Wall,
            timer_resolution_ns: 0,
        }
    }

    /// Run the serve loop over an in-memory command script; returns the
    /// reply lines and the loop result. With a frame, every reply must
    /// carry the token and the script's unframed lines are stray noise.
    fn serve(script: &str, bench_id: &str, f: BenchFn<'_>) -> (Vec<Value>, Result<(), Error>) {
        serve_framed(script, bench_id, Timer::Wall, None, f)
    }

    #[allow(clippy::too_many_arguments)]
    fn serve_framed(
        script: &str,
        bench_id: &str,
        timer: Timer,
        frame: Option<&Frame>,
        f: BenchFn<'_>,
    ) -> (Vec<Value>, Result<(), Error>) {
        let mut out = Vec::new();
        let result = worker_serve(
            Cursor::new(script.to_owned()),
            &mut out,
            bench_id,
            timer,
            frame,
            f,
        );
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
    fn serve_run_before_any_probe_primes_lazy_init() {
        // The first body call busy-waits 3 ms, then the body is
        // nanosecond-scale. A `run` of one execution absorbs the init:
        // its sample carries the 3 ms and the next run reports the
        // steady state, so a parent that skips the probe and samples at
        // an iteration count it already holds still measures primed
        // samples.
        let mut first = true;
        let mut body = move || {
            if first {
                first = false;
                let deadline = Instant::now() + Duration::from_millis(3);
                while Instant::now() < deadline {}
            }
        };
        let script = concat!(
            "{\"type\":\"hello\",\"version\":3,\"bench_id\":\"lazy-run\"}\n",
            "{\"type\":\"run\",\"iters\":1}\n",
            "{\"type\":\"run\",\"iters\":1}\n",
            "{\"type\":\"done\"}\n",
        );
        let (replies, result) = serve(script, "lazy-run", &mut body);
        result.expect("serve ended cleanly on done");
        assert_eq!(replies.len(), 3);
        assert_eq!(kind(&replies[1]), "sample");
        let priming_ns = replies[1]["ns"].as_u64().expect("priming ns");
        assert!(
            priming_ns >= 3_000_000,
            "the first run carries the init: {priming_ns}"
        );
        let steady_ns = replies[2]["ns"].as_u64().expect("steady ns");
        assert!(
            steady_ns < 1_000_000,
            "the second run reads the steady state: {steady_ns}"
        );
    }

    #[test]
    fn serve_probe_honors_the_wall_budget() {
        // A wait-dominated body under the CPU clock: each execution
        // sleeps 1 ms of wall time while the CPU view reports near
        // zero, so the plain search would double its requests until the
        // parent's read timeout killed this worker. The budgeted search
        // clamps every request to what the observed wall cost affords
        // and ends inside the 20 ms budget, roughly 18 ms of it left
        // against a 1 ms per-execution cost; scheduler jitter keeps
        // the exact count in a band.
        let mut body = || thread::sleep(Duration::from_millis(1));
        let script = concat!(
            "{\"type\":\"hello\",\"version\":3,\"bench_id\":\"sleepy\"}\n",
            "{\"type\":\"probe\",\"slice_ns\":5000000,\"wall_budget_ns\":20000000}\n",
            "{\"type\":\"done\"}\n",
        );
        let start = Instant::now();
        let (replies, result) = serve_framed(script, "sleepy", Timer::Cpu, None, &mut body);
        result.expect("serve ended cleanly on done");
        assert_eq!(kind(&replies[1]), "probe_result");
        let iters = replies[1]["iters"].as_u64().expect("iters");
        assert!((1..=20).contains(&iters), "iters {iters}");
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "search ran past its budget: {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn serve_probe_wall_budget_keeps_a_slow_body_at_one_iteration() {
        // A genuinely slow body (10 ms of wall per execution) against a
        // 25 ms budget: the priming call and round 1 spend 20 ms of it,
        // the remaining budget affords no further execution, and the
        // floor of one keeps the reply usable.
        let mut calls = 0u64;
        let mut body = || {
            calls += 1;
            thread::sleep(Duration::from_millis(10));
        };
        let script = concat!(
            "{\"type\":\"hello\",\"version\":3,\"bench_id\":\"slow\"}\n",
            "{\"type\":\"probe\",\"slice_ns\":5000000,\"wall_budget_ns\":25000000}\n",
            "{\"type\":\"done\"}\n",
        );
        let (replies, result) = serve_framed(script, "slow", Timer::Cpu, None, &mut body);
        result.expect("serve ended cleanly on done");
        assert_eq!(replies[1]["iters"].as_u64().expect("iters"), 1);
        assert_eq!(calls, 2, "priming plus one round only");
    }

    #[test]
    fn serve_probe_without_the_budget_keeps_the_plain_search() {
        // A probe command from a parent built before the field carries
        // no `wall_budget_ns`: the worker runs the plain search, which a
        // converged body sizes the same way the budgeted one would.
        let mut body = || {};
        let script = concat!(
            "{\"type\":\"hello\",\"version\":3,\"bench_id\":\"prog\"}\n",
            "{\"type\":\"probe\",\"slice_ns\":1000000,\"resolution_ns\":0}\n",
            "{\"type\":\"done\"}\n",
        );
        let (replies, result) = serve_framed(script, "prog", Timer::Cpu, None, &mut body);
        result.expect("serve ended cleanly on done");
        assert_eq!(kind(&replies[1]), "probe_result");
        assert!(replies[1]["iters"].as_u64().expect("iters") >= 1);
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
        let (replies, result) = serve_framed(&script, "prog", Timer::Wall, Some(&frame), &mut body);
        result.expect("serve ended cleanly on done");
        assert_eq!(replies.len(), 1);
        assert_eq!(kind(&replies[0]), "hello");
        assert_eq!(replies[0]["bench_id"], "prog");
        assert_eq!(replies[0]["timer"], "wall");
    }

    #[test]
    fn serve_hello_echoes_the_selected_timer() {
        // The handshake reply names the clock the worker samples with,
        // so a parent running `--timer cpu` can refuse a worker that
        // would measure wall time before any samples cross the channel.
        let mut body = || {};
        let script = r#"{"type":"hello","version":3,"bench_id":"prog"}
{"type":"done"}
"#;
        let (replies, result) = serve_framed(script, "prog", Timer::Cpu, None, &mut body);
        result.expect("serve ended cleanly on done");
        assert_eq!(replies[0]["timer"], "cpu");
        // A `run` command under the CPU clock reports the thread's CPU
        // nanoseconds: a busy body accumulates a positive reading even
        // when the scheduler starves the process between samples.
        // Non-Unix has no thread CPU clock: the stub reads zero and the
        // run reports `too_fast` instead of inventing CPU numbers.
        let script = r#"{"type":"hello","version":3,"bench_id":"prog"}
{"type":"run","iters":200000}
{"type":"done"}
"#;
        let (replies, result) = serve_framed(script, "prog", Timer::Cpu, None, &mut body);
        result.expect("serve ended cleanly on done");
        let ns = replies[1]["ns"].as_u64().expect("sample ns");
        #[cfg(unix)]
        assert!(ns > 0, "thread CPU clock must advance: {ns}");
        #[cfg(not(unix))]
        assert_eq!(ns, 0, "the non-Unix clock stub reports zero");
    }

    #[test]
    fn internal_env_keys_share_the_reserved_prefix() {
        for key in [
            RPC_TOKEN_KEY,
            WORKER_TIMER_KEY,
            LAYOUT_PAD_KEY,
            ARM_COPY_KEY,
        ] {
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
    fn worker_command_pads_both_sides_of_a_draw_after_user_overrides() {
        let env = [WorkerEnv {
            key: "USER_KEY".to_owned(),
            value: Some("v".to_owned()),
        }];
        // The spawn sites pass one length per draw to both workers, so
        // the same call here stands for either side of the pair.
        let command = worker_command(Path::new("exe"), 7, Timer::Cpu, &env, Some(2048), Some(3));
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
        let command = worker_command(Path::new("exe"), 7, Timer::Wall, &[], None, None);
        assert!(
            command
                .get_envs()
                .all(|(key, _)| key != "__TOURBILLON_LAYOUT_PAD")
        );
    }
}
