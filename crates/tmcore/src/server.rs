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
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::Duration;

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tm_schema::protocol::{
    AtParams, EventsParams, Features, Hello, HelloParams, Intervals, Limits, LiveParams,
    PROTOCOL_VERSION, ServerInfo, SubscribeParams, code, method,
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
/// The environment variable through which a reader process is given its
/// memory limit (see `main`).
pub const READER_MEMORY_ENV: &str = "TMCORE_READER_MEMORY_MB";
/// How long a reader process may take before it is killed.
const READER_TIME: Duration = Duration::from_secs(60);
/// How long a subscriber waits on the rings before looking again whether
/// its connection is still wanted.
const SUBSCRIBER_TICK: Duration = Duration::from_millis(500);

/// What every connection is served from.
#[derive(Debug)]
pub struct Context {
    pub live: Arc<Live>,
    /// `--state-dir` as given, for the reader processes; `None` for the
    /// default they work out themselves.
    pub state_dir: Option<PathBuf>,
    /// Whether a history directory exists to ask.
    pub history: bool,
    pub mode: Mode,
    pub host_interval: Duration,
    pub interval: Duration,
}

/// A connection's subscription: which kinds, and the newest of each that
/// it has been sent. `None` while not subscribed.
#[derive(Debug, Default, Clone, Copy)]
struct Subscription {
    host: Option<u64>,
    snapshots: Option<u64>,
}

/// Serves one connection until the client goes, its input ends, or
/// writing to it fails. Notifications are written by a thread of the
/// connection's own; each message is written whole under one lock.
pub fn serve(context: &Context, input: impl Read, output: impl Write + Send) -> io::Result<()> {
    let output = Mutex::new(output);
    let subscription = Mutex::new(Subscription::default());
    let done = AtomicBool::new(false);
    thread::scope(|scope| {
        scope.spawn(|| notify(context, &subscription, &output, &done));
        let served = requests(context, input, &output, &subscription);
        done.store(true, Ordering::Relaxed);
        served
    })
}

fn requests(
    context: &Context,
    input: impl Read,
    output: &Mutex<impl Write>,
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
            // A notification from the client: nothing is answered.
            continue;
        };
        if !hello && name != method::HELLO {
            write_error(output, &id, code::HELLO_FIRST, "say hello first")?;
            continue;
        }
        match answer(context, name, params, subscription) {
            Answer::Value(result) => {
                hello |= name == method::HELLO;
                write_result(output, &id, &result)?;
            }
            Answer::Snapshot(found) => write_result(output, &id, &found)?,
            Answer::Host(samples) => write_result(output, &id, &samples)?,
            Answer::Reader(args) => read_history(context, output, &id, &args)?,
            Answer::Error(code, message) => write_error(output, &id, code, &message)?,
        }
    }
}

/// What a request is answered with.
enum Answer {
    Value(Value),
    Snapshot(Option<SnapshotResult>),
    Host(HostSamplesResult),
    /// The arguments of a reader process, whose output is the answer.
    Reader(Vec<String>),
    Error(i64, String),
}

#[derive(Serialize)]
struct SnapshotResult {
    number: u64,
    #[serde(serialize_with = "shared")]
    snapshot: Arc<Snapshot>,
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

fn answer(
    context: &Context,
    name: &str,
    params: Value,
    subscription: &Mutex<Subscription>,
) -> Answer {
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
                Answer::Snapshot(
                    snapshots
                        .items
                        .into_iter()
                        .last()
                        .map(|(number, snapshot)| SnapshotResult { number, snapshot }),
                )
            }
            Err(answer) => answer,
        },
        method::SUBSCRIBE => match parse::<SubscribeParams>(params) {
            Ok(wanted) => {
                // From what is newest now: a subscriber that wants what is
                // kept already asks `live.*` for it.
                let (host, snapshots) = context
                    .live
                    .read(|rings| (rings.host.newest(), rings.snapshots.newest()));
                *lock(subscription) = Subscription {
                    host: wanted.host.then_some(host),
                    snapshots: wanted.snapshots.then_some(snapshots),
                };
                Answer::Value(json!({ "host": wanted.host, "snapshots": wanted.snapshots }))
            }
            Err(answer) => answer,
        },
        method::UNSUBSCRIBE => {
            *lock(subscription) = Subscription::default();
            Answer::Value(json!(true))
        }
        method::HISTORY_AT | method::HISTORY_EVENTS | method::HISTORY_INFO if !context.history => {
            Answer::Error(code::NO_HISTORY, "this server has no history to ask".into())
        }
        method::HISTORY_AT => match parse::<AtParams>(params) {
            Ok(AtParams { at_ms }) => Answer::Reader(vec![
                "query".into(),
                "--at".into(),
                format!("@{}", at_ms / 1000),
            ]),
            Err(answer) => answer,
        },
        method::HISTORY_EVENTS => match parse::<EventsParams>(params) {
            Ok(EventsParams { since_ms, until_ms }) => {
                let mut args = vec!["events".to_owned()];
                if let Some(since_ms) = since_ms {
                    args.extend(["--since".into(), format!("@{}", since_ms / 1000)]);
                }
                if let Some(until_ms) = until_ms {
                    args.extend(["--until".into(), format!("@{}", until_ms.div_ceil(1000))]);
                }
                Answer::Reader(args)
            }
            Err(answer) => answer,
        },
        method::HISTORY_INFO => Answer::Reader(vec!["history".into()]),
        _ => Answer::Error(code::METHOD_NOT_FOUND, "no such method".into()),
    }
}

fn hello_result(context: &Context) -> Hello {
    let capabilities = context.live.read(|rings| {
        rings
            .snapshots
            .latest()
            .map(|(_, snapshot)| snapshot.capabilities.clone())
    });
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

fn write_result(output: &Mutex<impl Write>, id: &Value, result: &impl Serialize) -> io::Result<()> {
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

fn write_error(output: &Mutex<impl Write>, id: &Value, code: i64, message: &str) -> io::Result<()> {
    write_message(
        output,
        &json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}),
    )
}

fn write_notice(output: &Mutex<impl Write>, name: &str, params: &impl Serialize) -> io::Result<()> {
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
fn write_message(output: &Mutex<impl Write>, message: &impl Serialize) -> io::Result<()> {
    let mut output = lock(output);
    let mut buffered = io::BufWriter::with_capacity(64 << 10, &mut *output);
    serde_json::to_writer(&mut buffered, message).map_err(|error| match error.io_error_kind() {
        Some(kind) => io::Error::new(kind, error),
        None => io::Error::other(error),
    })?;
    buffered.write_all(b"\n")?;
    buffered.flush()?;
    drop(buffered);
    output.flush()
}

/// Sends a subscriber what is new, until the connection is done. A
/// failed write ends the connection's notices; the requests loop finds
/// the same failure on its next write.
fn notify(
    context: &Context,
    subscription: &Mutex<Subscription>,
    output: &Mutex<impl Write>,
    done: &AtomicBool,
) {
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
        snapshot: Arc<Snapshot>,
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
                let notice = SnapshotNotice {
                    number,
                    missed: std::mem::take(&mut missed),
                    snapshot,
                };
                sent = sent.and_then(|()| write_notice(output, method::LIVE_SNAPSHOT, &notice));
                current.snapshots = Some(number);
            }
        }
        if sent.is_err() {
            return;
        }
    }
}

/// Answers from a reader process: runs `tmcore` with `args` and passes
/// its output on as the result. If it fails before writing anything, the
/// answer is an error with what it said. If it fails after, or what it
/// wrote does not end as a whole JSON value, the result cannot be
/// mended, and the connection is ended.
fn read_history(
    context: &Context,
    output: &Mutex<impl Write>,
    id: &Value,
    args: &[String],
) -> io::Result<()> {
    let mut command = Command::new(std::env::current_exe()?);
    command.args(args);
    if let Some(dir) = &context.state_dir {
        command.arg("--state-dir").arg(dir);
    }
    let mut child = command
        .env(READER_MEMORY_ENV, READER_MEMORY_MB.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let pid = child.id();
    // Killed if it takes too long, so that a read that hangs (a FIFO put
    // in place of a segment file) does not hold the connection.
    let (finished, waiting) = mpsc::channel::<()>();
    let watchdog = thread::spawn(move || {
        if let Err(mpsc::RecvTimeoutError::Timeout) = waiting.recv_timeout(READER_TIME)
            && let Some(pid) = rustix::process::Pid::from_raw(pid as i32)
        {
            let _ = rustix::process::kill_process(pid, rustix::process::Signal::KILL);
        }
    });
    let mut stdout = child.stdout.take().expect("piped");
    let mut stderr = child.stderr.take().expect("piped");
    let said = thread::spawn(move || {
        let mut text = Vec::new();
        let _ = (&mut stderr).take(4096).read_to_end(&mut text);
        // Drained, so that a reader with much to say is not held up.
        let _ = io::copy(&mut stderr, &mut io::sink());
        text
    });
    let mut buffer = vec![0; 64 << 10];
    let first = read_some(&mut stdout, &mut buffer)?;
    let streamed = if first == 0 {
        Ok(false)
    } else {
        stream(output, id, &mut stdout, &mut buffer, first).map(|()| true)
    };
    let status = child.wait();
    let _ = finished.send(());
    let _ = watchdog.join();
    let said = said.join().unwrap_or_default();
    match streamed? {
        true => Ok(()),
        false => {
            let said = String::from_utf8_lossy(&said);
            let said = said.trim().trim_start_matches("tmcore: ");
            let message = match status {
                Ok(status) if status.success() => "the reader answered nothing".to_owned(),
                _ if said.is_empty() => "the reader failed".to_owned(),
                _ => said.to_owned(),
            };
            let code = match message.contains("nothing was recorded")
                || message.contains("No such file")
            {
                true => code::NO_HISTORY,
                false => code::FAILED,
            };
            write_error(output, id, code, &message)
        }
    }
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
/// that no notice comes between its pieces.
fn stream(
    output: &Mutex<impl Write>,
    id: &Value,
    input: &mut impl Read,
    buffer: &mut [u8],
    first: usize,
) -> io::Result<()> {
    let mut output = lock(output);
    let mut out = io::BufWriter::with_capacity(64 << 10, &mut *output);
    out.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":")?;
    serde_json::to_writer(&mut out, id).map_err(io::Error::other)?;
    out.write_all(b",\"result\":")?;
    let mut shape = JsonEnd::default();
    let mut length = first;
    loop {
        let piece = &buffer[..length];
        if !shape.feed(piece) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "the reader wrote more than one JSON value",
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
    out.flush()?;
    drop(out);
    output.flush()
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
