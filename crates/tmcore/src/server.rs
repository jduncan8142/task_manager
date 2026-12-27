// SPDX-License-Identifier: GPL-3.0-or-later
//! The protocol's server side (docs/protocol.md): JSON-RPC 2.0, one
//! message a line, over any pair of byte streams. The same code serves
//! the Unix socket and `tmcore stdio`.
//!
//! Live questions are answered from the rings in memory ([`Live`]).
//! Questions about the past are answered by a reader process of their
//! own, `tmcore` itself run with a memory limit, whose output is passed
//! on as it comes (ADR 0005, item 4): a large or damaged history can cost
//! that process its life, never the recorder.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::Duration;

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::value::RawValue;
use serde_json::{Value, json};
use tm_schema::limits::MAX_SERIES_POINTS;
use tm_schema::protocol::{
    AtParams, EventsParams, Features, Hello, HelloParams, Intervals, Limits, LiveParams,
    PROTOCOL_VERSION, SeriesParams, ServerInfo, SubscribeParams, code, method,
};
use tm_schema::{HostSample, Mode, SCHEMA_VERSION, Snapshot};

use crate::live::{Live, MAX_WAIT};

/// Longest request line read, newline included. Requests are small; a
/// longer line is answered with an error and the connection closed.
pub const MAX_REQUEST_BYTES: usize = 64 << 10;
/// What a history reader process may take in memory, in mebibytes: above
/// the most a reader was seen to take for a history made to be expensive
/// (about 900 MiB, ADR 0003).
pub const READER_MEMORY_MB: u64 = 1024;
/// How long a reader process may take before it ends itself.
pub const READER_TIME: Duration = Duration::from_secs(60);
/// How long a subscriber waits on the rings before looking again whether
/// its connection is still wanted.
const SUBSCRIBER_TICK: Duration = Duration::from_millis(500);

/// What every connection is served from.
#[derive(Debug)]
pub struct Context {
    pub live: Arc<Live>,
    /// The state directory, worked out by the server, for the reader
    /// processes. They are given no environment.
    pub state_dir: Option<PathBuf>,
    /// Whether a history directory exists to ask.
    pub history: bool,
    pub mode: Mode,
    /// Whether live answers have secret-looking arguments masked.
    pub redacted: bool,
    pub host_interval: Duration,
    pub interval: Duration,
    /// Reader processes running now, for all connections.
    pub readers: AtomicUsize,
    /// The newest snapshot asked for, as JSON, and its number: made once
    /// for every client that asks for it or is sent it.
    pub snapshot_json: Mutex<Option<(u64, Shared)>>,
}

/// A snapshot as JSON, shared between the answers that carry it.
pub type Shared = Arc<Box<RawValue>>;

impl Context {
    pub fn new(
        live: Arc<Live>,
        state_dir: Option<PathBuf>,
        history: bool,
        mode: Mode,
        redacted: bool,
        host_interval: Duration,
        interval: Duration,
    ) -> Self {
        Self {
            live,
            state_dir,
            history,
            mode,
            redacted,
            host_interval,
            interval,
            readers: AtomicUsize::new(0),
            snapshot_json: Mutex::new(None),
        }
    }

    /// Snapshot `number` as JSON, made now unless it is the one made last.
    fn snapshot_json(&self, number: u64, snapshot: &Snapshot) -> io::Result<Shared> {
        let mut made = lock(&self.snapshot_json);
        if let Some((made_number, json)) = made.as_ref()
            && *made_number == number
        {
            return Ok(Arc::clone(json));
        }
        let text = serde_json::to_string(snapshot).map_err(io::Error::other)?;
        let json = Arc::new(RawValue::from_string(text).map_err(io::Error::other)?);
        *made = Some((number, Arc::clone(&json)));
        Ok(json)
    }
}

/// Most reader processes at once, for all connections together: each may
/// take a gibibyte.
pub const MAX_READERS: usize = 2;

/// A connection's subscription: which kinds, and the newest of each that
/// it has been sent. `None` while not subscribed.
#[derive(Debug, Default, Clone, Copy)]
struct Subscription {
    host: Option<u64>,
    snapshots: Option<u64>,
}

/// The writing end of a connection. Once a message could not be
/// finished (a reader that stopped partway), nothing more is written: a
/// notice after half a line would make the rest unreadable.
struct Out<W> {
    writer: W,
    broken: bool,
}

type Output<W> = Mutex<Out<W>>;

/// Serves one connection until the client goes, its input ends, or
/// writing to it fails. Notifications are written by a thread of the
/// connection's own; each message is written whole under one lock.
///
/// `hang_up` is called as soon as no more requests will be read, before
/// waiting for the thread of notifications, which may be held up by a
/// client that does not read; and when a notice cannot be written, so
/// that the requests are not waited for either. It is to end the
/// connection: once, or more than once.
pub fn serve(
    context: &Context,
    input: impl Read,
    output: impl Write + Send,
    hang_up: impl Fn() + Sync,
) -> io::Result<()> {
    let output = Mutex::new(Out {
        writer: output,
        broken: false,
    });
    let subscription = Mutex::new(Subscription::default());
    let done = AtomicBool::new(false);
    thread::scope(|scope| {
        scope.spawn(|| {
            if notify(context, &subscription, &output, &done).is_err() {
                hang_up();
            }
        });
        let served = requests(context, input, &output, &subscription);
        done.store(true, Ordering::Relaxed);
        hang_up();
        served
    })
}

fn requests(
    context: &Context,
    input: impl Read,
    output: &Output<impl Write>,
    subscription: &Mutex<Subscription>,
) -> io::Result<()> {
    let mut input = BufReader::new(input);
    let mut hello = false;
    let mut line = Vec::new();
    loop {
        line.clear();
        let read = (&mut input)
            .take(MAX_REQUEST_BYTES as u64)
            .read_until(b'\n', &mut line)?;
        if read == 0 {
            return Ok(());
        }
        if line.last() != Some(&b'\n') && read == MAX_REQUEST_BYTES {
            let message = format!("a request is at most {MAX_REQUEST_BYTES} bytes");
            write_error(output, &Value::Null, code::TOO_LARGE, &message)?;
            return Ok(());
        }
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let request = match serde_json::from_slice::<Value>(&line) {
            Ok(request) => request,
            Err(error) => {
                write_error(output, &Value::Null, code::PARSE_ERROR, &error.to_string())?;
                continue;
            }
        };
        let Some((id, name, params)) = envelope(&request) else {
            let id = request.get("id").cloned().unwrap_or(Value::Null);
            let id = if valid_id(&id) { id } else { Value::Null };
            write_error(
                output,
                &id,
                code::INVALID_REQUEST,
                "not a JSON-RPC 2.0 request",
            )?;
            continue;
        };
        let Some(id) = id else {
            // A notification from the client: nothing is answered, and
            // only what changes the connection is done.
            if hello && let Answer::Subscribe(wanted) = answer(context, name, params) {
                drop(subscribe(context, subscription, &wanted));
            }
            continue;
        };
        if !hello && name != method::HELLO {
            write_error(output, &id, code::HELLO_FIRST, "say hello first")?;
            continue;
        }
        match answer(context, name, params) {
            Answer::Subscribe(wanted) => {
                // Answered while the subscription is held, so that no
                // notice of the new one comes before the answer, and none
                // of the old one after it.
                let _held = subscribe(context, subscription, &wanted);
                let result = match name {
                    method::UNSUBSCRIBE => json!(true),
                    _ => json!({ "host": wanted.host, "snapshots": wanted.snapshots }),
                };
                write_result(output, &id, &result)?;
            }
            Answer::Value(result) => {
                hello |= name == method::HELLO;
                write_result(output, &id, &result)?;
            }
            Answer::Snapshot(found) => {
                let found = match found {
                    Some((number, snapshot)) => Some(SnapshotResult {
                        number,
                        snapshot: context.snapshot_json(number, &snapshot)?,
                    }),
                    None => None,
                };
                write_result(output, &id, &found)?
            }
            Answer::Host(samples) => write_result(output, &id, &samples)?,
            Answer::Reader(args) => read_history(context, output, &id, &args)?,
            Answer::Error(code, message) => write_error(output, &id, code, &message)?,
        }
    }
}

/// What a request is answered with.
enum Answer {
    Value(Value),
    /// What to subscribe to; nothing for `unsubscribe`.
    Subscribe(SubscribeParams),
    Snapshot(Option<(u64, Arc<Snapshot>)>),
    Host(HostSamplesResult),
    /// The arguments of a reader process, whose output is the answer.
    Reader(Vec<String>),
    Error(i64, String),
}

#[derive(Serialize)]
struct SnapshotResult {
    number: u64,
    #[serde(serialize_with = "shared")]
    snapshot: Shared,
}

#[derive(Serialize)]
struct NumberedHost {
    number: u64,
    #[serde(serialize_with = "shared")]
    sample: Arc<HostSample>,
}

#[derive(Serialize)]
struct HostSamplesResult {
    samples: Vec<NumberedHost>,
    missed: u64,
}

/// Subscribes to what is wanted from what is newest now (a subscriber
/// that wants what is kept already asks `live.*` for it), and returns the
/// subscription still held.
fn subscribe<'a>(
    context: &Context,
    subscription: &'a Mutex<Subscription>,
    wanted: &SubscribeParams,
) -> std::sync::MutexGuard<'a, Subscription> {
    let (host, snapshots) = context
        .live
        .read(|rings| (rings.host.newest(), rings.snapshots.newest()));
    let mut held = lock(subscription);
    *held = Subscription {
        host: wanted.host.then_some(host),
        snapshots: wanted.snapshots.then_some(snapshots),
    };
    held
}

fn answer(context: &Context, name: &str, params: Value) -> Answer {
    match name {
        method::HELLO => match parse::<HelloParams>(params) {
            Ok(hello) if hello.versions.contains(&PROTOCOL_VERSION) => {
                Answer::Value(json!(hello_result(context)))
            }
            Ok(_) => Answer::Error(
                code::NO_COMMON_VERSION,
                format!("this server speaks protocol version {PROTOCOL_VERSION} only"),
            ),
            Err(answer) => answer,
        },
        method::LIVE_HOST => match parse::<LiveParams>(params) {
            Ok(LiveParams { after, wait_ms }) => {
                let (host, _) = context.live.wait_after(after, u64::MAX, millis(wait_ms));
                Answer::Host(HostSamplesResult {
                    missed: host.missed,
                    samples: host
                        .items
                        .into_iter()
                        .map(|(number, sample)| NumberedHost { number, sample })
                        .collect(),
                })
            }
            Err(answer) => answer,
        },
        method::LIVE_SNAPSHOT => match parse::<LiveParams>(params) {
            Ok(LiveParams { after, wait_ms }) => {
                let (_, snapshots) = context.live.wait_after(u64::MAX, after, millis(wait_ms));
                Answer::Snapshot(snapshots.items.into_iter().last())
            }
            Err(answer) => answer,
        },
        method::SUBSCRIBE => match parse::<SubscribeParams>(params) {
            Ok(wanted) => Answer::Subscribe(wanted),
            Err(answer) => answer,
        },
        method::UNSUBSCRIBE => Answer::Subscribe(SubscribeParams::default()),
        method::HISTORY_AT
        | method::HISTORY_EVENTS
        | method::HISTORY_INFO
        | method::HISTORY_SERIES
            if !context.history =>
        {
            Answer::Error(code::NO_HISTORY, "this server has no history to ask".into())
        }
        method::HISTORY_AT => match parse::<AtParams>(params) {
            Ok(AtParams { at_ms }) => Answer::Reader(vec![
                "query".into(),
                "--at".into(),
                format!("@{}.{:03}", at_ms / 1000, at_ms % 1000),
            ]),
            Err(answer) => answer,
        },
        method::HISTORY_EVENTS => match parse::<EventsParams>(params) {
            Ok(EventsParams { since_ms, until_ms }) => {
                Answer::Reader(about_period("events", since_ms, until_ms))
            }
            Err(answer) => answer,
        },
        method::HISTORY_SERIES => match parse::<SeriesParams>(params) {
            Ok(SeriesParams {
                since_ms,
                until_ms,
                points,
            }) => {
                // Both ends to the second before: made longer by a second,
                // a period can need steps twice as long.
                let until_ms = until_ms.map(|until_ms| until_ms / 1000 * 1000);
                let mut args = about_period("series", since_ms, until_ms);
                if let Some(points) = points {
                    let points = points.clamp(2, MAX_SERIES_POINTS as u32);
                    args.extend(["--points".into(), points.to_string()]);
                }
                Answer::Reader(args)
            }
            Err(answer) => answer,
        },
        method::HISTORY_INFO => Answer::Reader(vec!["history".into()]),
        _ => Answer::Error(code::METHOD_NOT_FOUND, "no such method".into()),
    }
}

/// The arguments of a reader asked about a period, to the second.
fn about_period(command: &str, since_ms: Option<u64>, until_ms: Option<u64>) -> Vec<String> {
    let mut args = vec![command.to_owned()];
    if let Some(since_ms) = since_ms {
        args.extend(["--since".into(), format!("@{}", since_ms / 1000)]);
    }
    if let Some(until_ms) = until_ms {
        args.extend(["--until".into(), format!("@{}", until_ms.div_ceil(1000))]);
    }
    args
}

/// How long `hello` waits for the first snapshot, whose capabilities it
/// reports: a server that has just started takes its first a second
/// after its baseline.
const HELLO_WAITS: Duration = Duration::from_secs(3);

fn hello_result(context: &Context) -> Hello {
    let (_, snapshots) = context.live.wait_after(u64::MAX, 0, HELLO_WAITS);
    let capabilities = snapshots
        .items
        .last()
        .map(|(_, snapshot)| snapshot.capabilities.clone());
    Hello {
        protocol: PROTOCOL_VERSION,
        server: ServerInfo {
            name: "tmcore".into(),
            version: env!("CARGO_PKG_VERSION").into(),
        },
        schema_version: SCHEMA_VERSION,
        mode: context.mode,
        features: Features {
            live: true,
            subscribe: true,
            history: context.history,
            redacted: context.redacted,
            actions: false,
        },
        intervals: Intervals {
            host_ms: millis_of(context.host_interval),
            snapshot_ms: millis_of(context.interval),
        },
        limits: Limits {
            max_request_bytes: MAX_REQUEST_BYTES as u64,
            max_wait_ms: millis_of(MAX_WAIT),
        },
        capabilities,
    }
}

/// Serializes what an `Arc` shares (serde's `rc` feature would do it for
/// every `Arc` in the program).
fn shared<S: serde::Serializer, T: Serialize>(
    value: &Arc<T>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    T::serialize(value, serializer)
}

fn millis(ms: u64) -> Duration {
    Duration::from_millis(ms).min(MAX_WAIT)
}

fn millis_of(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// The params of a request as `T`: absent params are an empty object.
fn parse<T: DeserializeOwned>(params: Value) -> Result<T, Answer> {
    let params = match params {
        Value::Null => json!({}),
        params => params,
    };
    serde_json::from_value(params)
        .map_err(|error| Answer::Error(code::INVALID_PARAMS, error.to_string()))
}

/// The id (absent for a notification), method and params of a valid
/// request.
fn envelope(request: &Value) -> Option<(Option<Value>, &str, Value)> {
    let object = request.as_object()?;
    if object.get("jsonrpc")?.as_str()? != "2.0" {
        return None;
    }
    let name = object.get("method")?.as_str()?;
    let id = match object.get("id") {
        None => None,
        Some(id) if valid_id(id) => Some(id.clone()),
        Some(_) => return None,
    };
    let params = match object.get("params") {
        None => Value::Null,
        Some(params @ (Value::Object(_) | Value::Array(_))) => params.clone(),
        Some(_) => return None,
    };
    Some((id, name, params))
}

fn valid_id(id: &Value) -> bool {
    matches!(id, Value::Null | Value::String(_)) || id.as_i64().is_some() || id.as_u64().is_some()
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn write_result(
    output: &Output<impl Write>,
    id: &Value,
    result: &impl Serialize,
) -> io::Result<()> {
    #[derive(Serialize)]
    struct Response<'a, R> {
        jsonrpc: &'static str,
        id: &'a Value,
        result: &'a R,
    }
    write_message(
        output,
        &Response {
            jsonrpc: "2.0",
            id,
            result,
        },
    )
}

fn write_error(
    output: &Output<impl Write>,
    id: &Value,
    code: i64,
    message: &str,
) -> io::Result<()> {
    write_message(
        output,
        &json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}),
    )
}

fn write_notice(
    output: &Output<impl Write>,
    name: &str,
    params: &impl Serialize,
) -> io::Result<()> {
    #[derive(Serialize)]
    struct Notice<'a, P> {
        jsonrpc: &'static str,
        method: &'a str,
        params: &'a P,
    }
    write_message(
        output,
        &Notice {
            jsonrpc: "2.0",
            method: name,
            params,
        },
    )
}

/// Writes one message and its newline, serialized as it is written.
fn write_message(output: &Output<impl Write>, message: &impl Serialize) -> io::Result<()> {
    let mut output = lock(output);
    if output.broken {
        return Err(io::Error::new(
            io::ErrorKind::BrokenPipe,
            "an answer was cut short; nothing more is written",
        ));
    }
    let mut buffered = io::BufWriter::with_capacity(64 << 10, &mut output.writer);
    let written = (|| {
        serde_json::to_writer(&mut buffered, message).map_err(|error| {
            match error.io_error_kind() {
                Some(kind) => io::Error::new(kind, error),
                None => io::Error::other(error),
            }
        })?;
        buffered.write_all(b"\n")?;
        buffered.flush()
    })();
    // Not dropped, for the reason that `stream_into` has.
    let _ = buffered.into_parts();
    let written = written.and_then(|()| output.writer.flush());
    // Part of the message may have gone: whatever came after it would
    // not be read as it was meant.
    if written.is_err() {
        output.broken = true;
    }
    written
}

/// Sends a subscriber what is new, until the connection is done or a
/// write fails.
fn notify(
    context: &Context,
    subscription: &Mutex<Subscription>,
    output: &Output<impl Write>,
    done: &AtomicBool,
) -> io::Result<()> {
    #[derive(Serialize)]
    struct HostNotice {
        number: u64,
        missed: u64,
        #[serde(serialize_with = "shared")]
        sample: Arc<HostSample>,
    }
    #[derive(Serialize)]
    struct SnapshotNotice {
        number: u64,
        missed: u64,
        #[serde(serialize_with = "shared")]
        snapshot: Shared,
    }
    while !done.load(Ordering::Relaxed) {
        let now = *lock(subscription);
        let (host, snapshots) = context.live.wait_after(
            now.host.unwrap_or(u64::MAX),
            now.snapshots.unwrap_or(u64::MAX),
            SUBSCRIBER_TICK,
        );
        // What was asked may have changed while waiting.
        let mut current = lock(subscription);
        if current.host != now.host || current.snapshots != now.snapshots {
            continue;
        }
        let mut sent = Ok(());
        if current.host.is_some() {
            let mut missed = host.missed;
            for (number, sample) in host.items {
                let notice = HostNotice {
                    number,
                    missed: std::mem::take(&mut missed),
                    sample,
                };
                sent = sent.and_then(|()| write_notice(output, method::LIVE_HOST, &notice));
                current.host = Some(number);
            }
        }
        if current.snapshots.is_some() {
            let mut missed = snapshots.missed;
            for (number, snapshot) in snapshots.items {
                sent = sent.and_then(|()| {
                    let notice = SnapshotNotice {
                        number,
                        missed: std::mem::take(&mut missed),
                        snapshot: context.snapshot_json(number, &snapshot)?,
                    };
                    write_notice(output, method::LIVE_SNAPSHOT, &notice)
                });
                current.snapshots = Some(number);
            }
        }
        sent?;
    }
    Ok(())
}

/// The first argument of a reader process: what `main` knows it by.
pub const AS_READER: &str = "--as-reader";
/// The exit status of a reader that found nothing to answer with: no
/// history, or nothing recorded at the time asked.
pub const READER_FOUND_NOTHING: u8 = 4;

/// Answers from a reader process: runs this binary with `args` and passes
/// its output on as the result. If it fails before writing anything, the
/// answer is an error with what it said. If it fails after, or what it
/// wrote does not end as a whole JSON value, the result cannot be
/// mended, and the connection is ended.
///
/// The reader limits its own memory and time (`main`); the server also
/// kills it if it has not finished its answer in [`READER_TIME`] and a
/// little more, so that a read that hangs (a FIFO put in place of a
/// segment file) does not hold the connection.
fn read_history(
    context: &Context,
    output: &Output<impl Write>,
    id: &Value,
    args: &[String],
) -> io::Result<()> {
    // This process's own binary, even if the file was replaced since it
    // started (an upgrade): a reader of the same version.
    let mut command = Command::new("/proc/self/exe");
    command.arg0("tmcore").arg(AS_READER).args(args);
    if let Some(dir) = &context.state_dir {
        command.arg("--state-dir").arg(dir);
    }
    if context.readers.fetch_add(1, Ordering::AcqRel) >= MAX_READERS {
        context.readers.fetch_sub(1, Ordering::AcqRel);
        let message =
            "as many questions about history are being answered as can be at once; ask again";
        return write_error(output, id, code::FAILED, message);
    }
    let answered = run_reader(command, output, id);
    context.readers.fetch_sub(1, Ordering::AcqRel);
    answered
}

fn run_reader(mut command: Command, output: &Output<impl Write>, id: &Value) -> io::Result<()> {
    let spawned = command
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn();
    let mut child = match spawned {
        Ok(child) => child,
        Err(error) => {
            let message = format!("could not start a reader: {error}");
            return write_error(output, id, code::FAILED, &message);
        }
    };
    let mut stdout = child.stdout.take().expect("piped");
    let mut stderr = child.stderr.take().expect("piped");
    let said = thread::spawn(move || {
        let mut text = Vec::new();
        let _ = (&mut stderr).take(4096).read_to_end(&mut text);
        // Drained, so that a reader with much to say is not held up.
        let _ = io::copy(&mut stderr, &mut io::sink());
        text
    });
    // Until its output ends the child is not waited for, so its pid
    // cannot have gone to another process: killing by pid is safe here,
    // and the watchdog is stopped before the child is waited for.
    let pid = child.id();
    let (finished, waiting) = mpsc::channel::<()>();
    let watchdog = thread::spawn(move || {
        if let Err(mpsc::RecvTimeoutError::Timeout) =
            waiting.recv_timeout(READER_TIME + Duration::from_secs(5))
            && let Some(pid) = rustix::process::Pid::from_raw(pid as i32)
        {
            let _ = rustix::process::kill_process(pid, rustix::process::Signal::KILL);
        }
    });
    let mut buffer = vec![0; 64 << 10];
    let streamed = match read_some(&mut stdout, &mut buffer) {
        Ok(0) => Ok(false),
        Ok(first) => stream(output, id, &mut stdout, &mut buffer, first).map(|()| true),
        Err(error) => Err(error),
    };
    let _ = finished.send(());
    let _ = watchdog.join();
    // A reader still writing to a pipe nobody reads would never end.
    drop(stdout);
    if streamed.is_err() {
        let _ = child.kill();
    }
    let status = child.wait();
    let said = said.join().unwrap_or_default();
    if streamed? {
        return Ok(());
    }
    let said = String::from_utf8_lossy(&said);
    let said = said.trim().trim_start_matches("tmcore: ");
    let found_nothing =
        matches!(&status, Ok(status) if status.code() == Some(i32::from(READER_FOUND_NOTHING)));
    let message = match status {
        Ok(status) if status.success() => "the reader answered nothing".to_owned(),
        _ if said.is_empty() => "the reader failed".to_owned(),
        _ => said.to_owned(),
    };
    let code = match found_nothing {
        true => code::NO_HISTORY,
        false => code::FAILED,
    };
    write_error(output, id, code, &message)
}

fn read_some(input: &mut impl Read, buffer: &mut [u8]) -> io::Result<usize> {
    loop {
        match input.read(buffer) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            other => return other,
        }
    }
}

/// Writes a result whose JSON comes from `input`, the first `first` bytes
/// of it already in `buffer`, holding the output's lock throughout so
/// that no notice comes between its pieces. A result left unfinished
/// marks the output broken.
fn stream(
    output: &Output<impl Write>,
    id: &Value,
    input: &mut impl Read,
    buffer: &mut [u8],
    first: usize,
) -> io::Result<()> {
    let mut output = lock(output);
    if output.broken {
        return Err(io::Error::new(io::ErrorKind::BrokenPipe, "output broken"));
    }
    let streamed = stream_into(&mut output.writer, id, input, buffer, first);
    if streamed.is_err() {
        output.broken = true;
    }
    streamed
}

fn stream_into(
    writer: &mut impl Write,
    id: &Value,
    input: &mut impl Read,
    buffer: &mut [u8],
    first: usize,
) -> io::Result<()> {
    let mut out = io::BufWriter::with_capacity(64 << 10, &mut *writer);
    let streamed = pass_on(&mut out, id, input, buffer, first);
    // Taken apart, not dropped, which would write what is left: a client
    // that does not read would be waited for once more.
    let _ = out.into_parts();
    streamed?;
    writer.flush()
}

fn pass_on(
    out: &mut impl Write,
    id: &Value,
    input: &mut impl Read,
    buffer: &mut [u8],
    first: usize,
) -> io::Result<()> {
    out.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":")?;
    serde_json::to_writer(&mut *out, id).map_err(io::Error::other)?;
    out.write_all(b",\"result\":")?;
    let mut shape = JsonEnd::default();
    let mut length = first;
    loop {
        let piece = &buffer[..length];
        if !shape.feed(piece) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "the reader wrote more than one JSON value, or a line break within one",
            ));
        }
        // The reader's own newline is left out; the message gets one.
        let piece = match shape.whole() {
            true => trim_end_newline(piece),
            false => piece,
        };
        out.write_all(piece)?;
        length = read_some(input, buffer)?;
        if length == 0 {
            break;
        }
    }
    if !shape.whole() {
        // The client sees a line cut short; nothing else can be said.
        let _ = out.flush();
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "the reader stopped partway through its answer",
        ));
    }
    out.write_all(b"}\n")?;
    out.flush()
}

fn trim_end_newline(piece: &[u8]) -> &[u8] {
    let mut end = piece.len();
    while end > 0 && piece[end - 1].is_ascii_whitespace() {
        end -= 1;
    }
    &piece[..end]
}

/// Follows JSON text closely enough to tell when one whole value has
/// been written: the depth of brackets outside strings, and whether a
/// top-level value has begun and ended.
#[derive(Debug, Default)]
struct JsonEnd {
    depth: u64,
    in_string: bool,
    escaped: bool,
    /// A top-level value has begun.
    begun: bool,
    /// It has ended (only whitespace may follow).
    ended: bool,
    /// A top-level scalar (a number, `true`) is being written.
    in_scalar: bool,
}

impl JsonEnd {
    /// Takes the next piece; false if it holds something after a whole
    /// value.
    fn feed(&mut self, piece: &[u8]) -> bool {
        for &byte in piece {
            if self.ended {
                if !byte.is_ascii_whitespace() {
                    return false;
                }
                continue;
            }
            if self.in_string {
                match (self.escaped, byte) {
                    (true, _) => self.escaped = false,
                    (false, b'\\') => self.escaped = true,
                    (false, b'"') => {
                        self.in_string = false;
                        if self.depth == 0 {
                            self.ended = true;
                        }
                    }
                    _ => {}
                }
                continue;
            }
            match byte {
                b'"' => {
                    self.in_string = true;
                    self.begun = true;
                }
                b'{' | b'[' => {
                    self.depth += 1;
                    self.begun = true;
                }
                b'}' | b']' => {
                    self.depth = self.depth.saturating_sub(1);
                    if self.depth == 0 {
                        self.ended = true;
                    }
                }
                // A line break inside a value would split the message's line.
                b'\n' | b'\r' if self.depth > 0 => return false,
                _ if byte.is_ascii_whitespace() => {
                    if self.in_scalar && self.depth == 0 {
                        self.in_scalar = false;
                        self.ended = true;
                    }
                }
                _ => {
                    if self.depth == 0 {
                        self.in_scalar = true;
                        self.begun = true;
                    }
                }
            }
        }
        true
    }

    /// Whether a whole value has been written. A top-level scalar counts
    /// once anything follows it, or at the end of the text.
    fn whole(&self) -> bool {
        self.ended || (self.in_scalar && self.depth == 0 && self.begun)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_end_of_a_json_value_is_found_across_pieces() {
        let whole = |pieces: &[&str]| {
            let mut shape = JsonEnd::default();
            let fits = pieces.iter().all(|piece| shape.feed(piece.as_bytes()));
            (fits, shape.whole())
        };
        assert_eq!(whole(&["{\"a\":[1,", "2]}\n"]), (true, true));
        assert_eq!(whole(&["{\"a\":\"}", "\"}"]), (true, true));
        assert_eq!(whole(&["{\"a\":\"\\\"}\"", "}"]), (true, true));
        assert_eq!(whole(&["{\"a\":[1,2]"]), (true, false));
        assert_eq!(whole(&["[]", "\n\n"]), (true, true));
        assert_eq!(whole(&["[]", " {}"]), (false, true));
        assert_eq!(whole(&["\"text\"\n"]), (true, true));
        assert_eq!(whole(&["\"unfinished"]), (true, false));
        assert_eq!(whole(&["42"]), (true, true));
        assert_eq!(whole(&["42\n"]), (true, true));
        // A line break inside a value would split the line it is sent in.
        assert_eq!(whole(&["{\"a\":\n1}"]), (false, false));
        assert_eq!(whole(&["{\"a\":", " 1}"]), (true, true));
        assert_eq!(whole(&[""]), (true, false));
    }

    #[test]
    fn requests_that_are_not_json_rpc_are_told_so() {
        let ok = |text: &str| envelope(&serde_json::from_str(text).unwrap()).is_some();
        assert!(ok(r#"{"jsonrpc":"2.0","id":1,"method":"hello"}"#));
        assert!(ok(
            r#"{"jsonrpc":"2.0","id":"a","method":"hello","params":{}}"#
        ));
        assert!(ok(r#"{"jsonrpc":"2.0","method":"hello"}"#));
        assert!(!ok(r#"{"jsonrpc":"1.0","id":1,"method":"hello"}"#));
        assert!(!ok(r#"{"jsonrpc":"2.0","id":1.5,"method":"hello"}"#));
        assert!(!ok(r#"{"jsonrpc":"2.0","id":{},"method":"hello"}"#));
        assert!(!ok(r#"{"jsonrpc":"2.0","id":1,"method":7}"#));
        assert!(!ok(
            r#"{"jsonrpc":"2.0","id":1,"method":"hello","params":3}"#
        ));
        assert!(!ok(r#"[1]"#));
    }
}
