// SPDX-License-Identifier: GPL-3.0-or-later
//! Speaks the tmcore protocol (docs/protocol.md) for a front end: to the
//! recorder on this machine through its socket, or to another host over
//! ssh, with `ssh host tmcore stdio` (which reaches that host's recorder
//! if one runs, and otherwise samples for the session).
//!
//! What comes back from another host is not trusted: a line is read up
//! to [`MAX_LINE_BYTES`] and no further, the lists in it are bounded as
//! `tm-schema` reads them, and each snapshot is checked against the
//! limits a writer applies ([`check`]) before it is handed on. Text the
//! server puts in an error is cut short and its control characters
//! escaped. Control characters in names and command lines are passed on
//! as they are, as they are in snapshots of this machine: a front end
//! escapes them when it shows them.

pub mod check;
pub mod clock;
pub mod hosts;
pub mod leash;
pub mod probe;
pub mod session;
pub mod ssh_config;
pub mod why;

pub use tm_collect::rules;

use std::collections::VecDeque;
use std::ffi::OsString;
use std::fmt;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{ChildStderr, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;

use leash::{Leash, Reach, Running};
use serde::de::{DeserializeOwned, Visitor};
use serde::{Deserialize, Deserializer};
use serde_json::value::RawValue;
use serde_json::{Value, json};
use tm_schema::protocol::{
    AtParams, EventList, EventsParams, Hello, HostNotice, HostSamples, LiveParams,
    NumberedSnapshot, PROTOCOL_VERSION, SeriesParams, SnapshotNotice, SubscribeParams, method,
};
use tm_schema::{Event, HistoryPoint, SCHEMA_VERSION, Series};

/// Longest line read from a server, newline included. A snapshot of a
/// crowded machine is tens of megabytes as JSON (the writer keeps one of
/// up to 64 MiB in history). While a line is read its buffer can reach
/// twice its length, and it is held again while it becomes a
/// [`tm_schema::Snapshot`], so a line at this length costs a client some
/// hundreds of megabytes for a moment.
pub const MAX_LINE_BYTES: usize = 128 << 20;
/// Most notices kept while a call waits for its answer, or until
/// [`Client::next_notice`] takes them; past it the oldest go, counted by
/// [`Client::notices_dropped`].
pub const MAX_NOTICES: usize = 4;
/// Most of the server's text quoted in an [`Error`].
const MAX_QUOTED_CHARS: usize = 300;
/// What ssh is called in errors.
const SSH: &str = "ssh";
/// What is kept of what ssh writes on its standard error: the end.
const SSH_STDERR_BYTES: usize = 4096;
/// The options every ssh is run with: no terminal, no prompts (keys and
/// agents only), no escape character, nothing forwarded to the host and
/// no local command run, a limit on connecting and a check that the
/// other end is still there.
pub const SSH_OPTIONS: &[&str] = &[
    "-T",
    "-a",
    "-x",
    "-e",
    "none",
    "-o",
    "BatchMode=yes",
    "-o",
    "ClearAllForwardings=yes",
    "-o",
    "PermitLocalCommand=no",
    "-o",
    "ConnectTimeout=15",
    "-o",
    "ServerAliveInterval=15",
    "-o",
    "ServerAliveCountMax=3",
];

/// Where a server is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// A recorder's socket on this machine.
    Local(PathBuf),
    /// A host reached with the system's `ssh`, as named to it: an alias
    /// from `~/.ssh/config`, `host`, or `user@host`. Made with
    /// [`Target::ssh`]; checked again when connecting.
    Ssh(String),
}

impl Target {
    /// The recorder's socket on this machine, where `tmcore stdio` looks
    /// for it: `$XDG_RUNTIME_DIR/tm/tmcore.sock`.
    pub fn local() -> Option<Self> {
        Self::local_in(|name| std::env::var_os(name))
    }

    pub fn local_in(env: impl Fn(&str) -> Option<OsString>) -> Option<Self> {
        let dir = PathBuf::from(env("XDG_RUNTIME_DIR")?);
        dir.is_absolute()
            .then(|| Self::Local(dir.join("tm").join("tmcore.sock")))
    }

    /// A host for `ssh`. Only letters, digits and `. _ - @ : % [ ]` are
    /// taken, and not a `-` first: ssh puts the name into commands that a
    /// shell runs (`ProxyCommand`, `Match exec`), and reads a leading `-`
    /// as an option.
    pub fn ssh(host: &str) -> Result<Self, Error> {
        if host_for_ssh(host) {
            Ok(Self::Ssh(host.to_owned()))
        } else {
            Err(Error::Invalid(format!(
                "{} is not a host to give ssh",
                quoted(host)
            )))
        }
    }
}

fn host_for_ssh(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= 1024
        && !host.starts_with('-')
        && host
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-@:%[]".contains(&byte))
}

#[derive(Debug)]
pub enum Error {
    Io(io::Error),
    /// The server answered with an error (its message cut short and
    /// escaped).
    Remote {
        code: i64,
        message: String,
    },
    /// The server broke the protocol: a line that is not JSON-RPC, too
    /// long, or an answer to something not asked. The session is over.
    Protocol(String),
    /// The host was reached, and its shell has no `tmcore`.
    NoTmcore(String),
    /// What the server sent breaks the limits of the schema, or what was
    /// asked for cannot be sent.
    Invalid(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "{error}"),
            Self::Remote { code, message } => write!(f, "the server answered {code}: {message}"),
            Self::Protocol(why) => write!(f, "the server broke the protocol: {why}"),
            Self::NoTmcore(why) | Self::Invalid(why) => write!(f, "{why}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// Text from the server as it may be shown: cut short, with control
/// characters escaped.
pub(crate) fn quoted(text: &str) -> String {
    let mut shown: String = text
        .chars()
        .take(MAX_QUOTED_CHARS)
        .flat_map(char::escape_debug)
        .collect();
    if text.chars().nth(MAX_QUOTED_CHARS).is_some() {
        shown.push('\u{2026}');
    }
    shown
}

/// As [`quoted`], keeping the end: what a program said last is why it
/// ended, and a host's login banner can come before it.
pub(crate) fn quoted_end(text: &str) -> String {
    match text.char_indices().rev().nth(MAX_QUOTED_CHARS - 1) {
        Some((from, _)) if from > 0 => format!("\u{2026}{}", quoted(&text[from..])),
        _ => quoted(text),
    }
}

/// Something a subscription sent.
#[derive(Debug, Clone, PartialEq)]
pub enum Notice {
    Host(Box<HostNotice>),
    Snapshot(Box<SnapshotNotice>),
}

/// A message's `id`, read without building anything larger than a
/// string: JSON-RPC ids are numbers, strings or null.
#[derive(Debug, Clone, PartialEq)]
enum Id {
    Number(u64),
    Other(String),
    Null,
}

impl<'de> Deserialize<'de> for Id {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct IdVisitor;
        impl Visitor<'_> for IdVisitor {
            type Value = Id;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a number, a string or null")
            }
            fn visit_u64<E>(self, value: u64) -> Result<Id, E> {
                Ok(Id::Number(value))
            }
            fn visit_i64<E>(self, value: i64) -> Result<Id, E> {
                Ok(Id::Other(value.to_string()))
            }
            fn visit_f64<E>(self, value: f64) -> Result<Id, E> {
                Ok(Id::Other(value.to_string()))
            }
            fn visit_str<E>(self, value: &str) -> Result<Id, E> {
                Ok(Id::Other(quoted(value)))
            }
            fn visit_unit<E>(self) -> Result<Id, E> {
                Ok(Id::Null)
            }
        }
        deserializer.deserialize_any(IdVisitor)
    }
}

/// A field that is there, even as `null`.
fn present<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<Id>, D::Error> {
    Id::deserialize(deserializer).map(Some)
}

/// One line from the server, before what it carries is read.
#[derive(Deserialize)]
struct Message {
    /// `Some(Id::Null)` for an `"id": null`, which is not a notice.
    #[serde(default, deserialize_with = "present")]
    id: Option<Id>,
    #[serde(default)]
    method: Option<String>,
    #[serde(default)]
    params: Option<Box<RawValue>>,
    #[serde(default)]
    result: Option<Box<RawValue>>,
    #[serde(default)]
    error: Option<RemoteError>,
}

#[derive(Deserialize)]
struct RemoteError {
    code: i64,
    #[serde(default)]
    message: String,
}

impl From<RemoteError> for Error {
    fn from(error: RemoteError) -> Self {
        Self::Remote {
            code: error.code,
            message: quoted(&error.message),
        }
    }
}

/// A session with one server, begun with `hello`.
pub struct Client {
    conn: Conn,
    hello: Hello,
}

/// The streams of a session, and what has come on them unasked.
struct Conn {
    input: BufReader<Box<dyn Read + Send>>,
    output: Option<Box<dyn Write + Send>>,
    child: Option<Running>,
    /// What the child is called in errors.
    program: &'static str,
    /// The end of what it wrote on its standard error, and the thread
    /// that reads it.
    stderr: Option<Arc<Mutex<Vec<u8>>>>,
    stderr_reader: Option<thread::JoinHandle<()>>,
    next_id: u64,
    /// Whether notices were asked for. Those that come all the same are
    /// not even read: a few can be a gigabyte.
    subscribed: bool,
    notices: VecDeque<Notice>,
    dropped: u64,
    /// The buffer lines are read into, kept between them.
    line: Vec<u8>,
}

impl Client {
    /// Connects and says `hello`; a host through the system's `ssh`.
    pub fn connect(target: &Target) -> Result<Self, Error> {
        Self::connect_via(target, &Reach::by("ssh"))
    }

    /// As [`Client::connect`], with the program and the choices of
    /// `reach`: a host is reached with `ssh <options> -- HOST tmcore
    /// stdio`, the options being those of [`SSH_OPTIONS`].
    pub fn connect_via(target: &Target, reach: &Reach) -> Result<Self, Error> {
        match target {
            Target::Local(path) => {
                let stream = UnixStream::connect(path)?;
                // Only a recorder of this user, or root's, is told what is
                // asked.
                let peer =
                    rustix::net::sockopt::socket_peercred(&stream).map_err(io::Error::from)?;
                if peer.uid != rustix::process::geteuid() && !peer.uid.is_root() {
                    return Err(Error::Invalid(format!(
                        "{} is served by another user",
                        path.display()
                    )));
                }
                let output = stream.try_clone()?;
                Self::over(Box::new(output), Box::new(reach.leash.hold_socket(stream)))
            }
            Target::Ssh(host) => {
                // A `Target::Ssh` made without `Target::ssh`.
                Target::ssh(host)?;
                let mut command = Command::new(&reach.ssh);
                command
                    .args(SSH_OPTIONS)
                    .arg("--")
                    .arg(host)
                    .args(["tmcore", "stdio"]);
                if reach.masking.is_plain() {
                    command.arg("--no-redact");
                }
                Self::run(command, SSH, &reach.leash)
            }
        }
    }

    /// A session with a `tmcore stdio` started on this machine, which
    /// passes it on to a recorder or samples for as long as it lasts.
    pub fn start(tmcore: &Path, reach: &Reach) -> Result<Self, Error> {
        let mut command = Command::new(tmcore);
        command.arg("stdio");
        if reach.masking.is_plain() {
            command.arg("--no-redact");
        }
        Self::run(command, "tmcore", &reach.leash)
    }

    /// A session with the program `command` runs, called `name` in errors.
    fn run(mut command: Command, name: &'static str, leash: &Leash) -> Result<Self, Error> {
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let (child, pipes) = leash.start(&mut command).map_err(|error| {
            io::Error::new(error.kind(), format!("{name} did not start: {error}"))
        })?;
        let (Some(output), Some(input), Some(stderr)) = pipes else {
            return Err(Error::Io(io::Error::other(format!(
                "{name} started without pipes"
            ))));
        };
        let (said, reader) = keep_the_end(stderr);
        let mut conn = Conn::new(Box::new(input), Box::new(output), Some(child));
        conn.program = name;
        conn.stderr = Some(said);
        conn.stderr_reader = reader;
        Self::begin(conn)
    }

    /// A session over any pair of streams.
    pub fn over(input: Box<dyn Read + Send>, output: Box<dyn Write + Send>) -> Result<Self, Error> {
        Self::begin(Conn::new(input, output, None))
    }

    fn begin(mut conn: Conn) -> Result<Self, Error> {
        let hello: Hello = conn.call(
            method::HELLO,
            json!({"versions": [PROTOCOL_VERSION], "client": "tm-client"}),
        )?;
        if hello.protocol != PROTOCOL_VERSION {
            return Err(Error::Protocol(format!(
                "chose protocol version {}, which was not offered",
                hello.protocol
            )));
        }
        if hello.schema_version != SCHEMA_VERSION {
            return Err(Error::Invalid(format!(
                "the server writes schema version {}; this client reads {SCHEMA_VERSION}",
                hello.schema_version
            )));
        }
        check::hello(&hello)?;
        Ok(Self { conn, hello })
    }

    /// What the server said of itself.
    pub fn hello(&self) -> &Hello {
        &self.hello
    }

    /// The newest snapshot after `after`, waiting up to `wait_ms` for one;
    /// `None` if none came.
    pub fn live_snapshot(
        &mut self,
        after: u64,
        wait_ms: u64,
    ) -> Result<Option<NumberedSnapshot>, Error> {
        let numbered: Option<NumberedSnapshot> = self
            .conn
            .call(method::LIVE_SNAPSHOT, json!(LiveParams { after, wait_ms }))?;
        if let Some(numbered) = &numbered {
            self.conn.checked(check::snapshot(&numbered.snapshot))?;
        }
        Ok(numbered)
    }

    /// The host samples kept after `after`, waiting up to `wait_ms` for
    /// one if there is none.
    pub fn live_host(&mut self, after: u64, wait_ms: u64) -> Result<HostSamples, Error> {
        let samples: HostSamples = self
            .conn
            .call(method::LIVE_HOST, json!(LiveParams { after, wait_ms }))?;
        for numbered in &samples.samples {
            self.conn.checked(check::host_sample(&numbered.sample))?;
        }
        Ok(samples)
    }

    /// What the history holds about `at_ms`.
    pub fn history_at(&mut self, at_ms: u64) -> Result<HistoryPoint, Error> {
        let point: HistoryPoint = self
            .conn
            .call(method::HISTORY_AT, json!(AtParams { at_ms }))?;
        self.conn.checked(check::history_point(&point))?;
        Ok(point)
    }

    /// The events recorded between the two times, each end optional. How
    /// many there may be is bounded (`MAX_HISTORY_EVENTS`): a history keeps
    /// a week of them, and a flood of them answers with the oldest.
    pub fn history_events(
        &mut self,
        since_ms: Option<u64>,
        until_ms: Option<u64>,
    ) -> Result<Vec<Event>, Error> {
        let EventList(events) = self.conn.call(
            method::HISTORY_EVENTS,
            json!(EventsParams { since_ms, until_ms }),
        )?;
        for event in &events {
            self.conn.checked(check::event(event))?;
        }
        Ok(events)
    }

    /// The host's figures over a period, in at most `points`. Each end is
    /// optional, as in [`Client::history_events`].
    pub fn history_series(
        &mut self,
        since_ms: Option<u64>,
        until_ms: Option<u64>,
        points: u32,
    ) -> Result<Series, Error> {
        let series: Series = self.conn.call(
            method::HISTORY_SERIES,
            json!(SeriesParams {
                since_ms,
                until_ms,
                points: Some(points),
            }),
        )?;
        self.conn.checked(check::series(&series))?;
        Ok(series)
    }

    /// What the history holds, as `tmcore history` prints it, as the JSON
    /// text the server sent (not looked into here).
    pub fn history_info(&mut self) -> Result<Box<RawValue>, Error> {
        self.conn.call(method::HISTORY_INFO, json!({}))
    }

    /// Asks to be sent new host samples, snapshots, both or (both false)
    /// neither; [`Client::next_notice`] returns them.
    pub fn subscribe(&mut self, host: bool, snapshots: bool) -> Result<(), Error> {
        // The first may come before the answer.
        self.conn.subscribed = true;
        let _: Box<RawValue> = self.conn.call(
            method::SUBSCRIBE,
            json!(SubscribeParams { host, snapshots }),
        )?;
        Ok(())
    }

    /// Ends the subscription.
    pub fn unsubscribe(&mut self) -> Result<(), Error> {
        let _: Box<RawValue> = self.conn.call(method::UNSUBSCRIBE, json!({}))?;
        self.conn.subscribed = false;
        Ok(())
    }

    /// The next notice of a subscription, waiting for it; `None` once the
    /// server has ended the session.
    pub fn next_notice(&mut self) -> Result<Option<Notice>, Error> {
        self.conn.next_notice()
    }

    /// Notices that went unread past [`MAX_NOTICES`], since the session
    /// began.
    pub fn notices_dropped(&self) -> u64 {
        self.conn.dropped
    }
}

/// Reads what ssh writes on its standard error, from a thread, keeping
/// the last [`SSH_STDERR_BYTES`] of it.
/// The thread's handle, if it started, ends with ssh's standard error.
pub(crate) fn keep_the_end(
    mut stderr: ChildStderr,
) -> (Arc<Mutex<Vec<u8>>>, Option<thread::JoinHandle<()>>) {
    let kept = Arc::new(Mutex::new(Vec::new()));
    let filling = Arc::clone(&kept);
    let reading = thread::Builder::new().spawn(move || {
        let mut buffer = [0; 1024];
        while let Ok(read) = stderr.read(&mut buffer) {
            if read == 0 {
                break;
            }
            let mut kept = filling
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            kept.extend_from_slice(&buffer[..read]);
            let over = kept.len().saturating_sub(SSH_STDERR_BYTES);
            kept.drain(..over);
        }
    });
    (kept, reading.ok())
}

/// Up to two seconds for a standard error to close: something the program
/// started may still hold it after the program has ended.
pub(crate) fn wait_a_little(reader: thread::JoinHandle<()>) {
    let until = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while !reader.is_finished() && std::time::Instant::now() < until {
        thread::sleep(std::time::Duration::from_millis(10));
    }
    if reader.is_finished() {
        let _ = reader.join();
    }
}

impl Conn {
    fn new(
        input: Box<dyn Read + Send>,
        output: Box<dyn Write + Send>,
        child: Option<Running>,
    ) -> Self {
        Self {
            input: BufReader::with_capacity(64 << 10, input),
            output: Some(output),
            child,
            program: SSH,
            stderr: None,
            stderr_reader: None,
            next_id: 1,
            subscribed: false,
            notices: VecDeque::new(),
            dropped: 0,
            line: Vec::new(),
        }
    }

    /// Ends the session after `result`'s error: what the server sent does
    /// not hold.
    fn checked(&mut self, result: Result<(), Error>) -> Result<(), Error> {
        if result.is_err() {
            self.output = None;
        }
        result
    }

    /// The end of the session, with what ssh (or the tmcore started here)
    /// said, if it said anything.
    fn ended(&mut self) -> Error {
        // It is ending: what it said last may still be on its way.
        if let Some(reader) = self.stderr_reader.take() {
            wait_a_little(reader);
        }
        let said = self
            .stderr
            .as_ref()
            .map(|kept| {
                let kept = kept.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                String::from_utf8_lossy(&kept).trim().to_owned()
            })
            .filter(|said| !said.is_empty());
        let message = match said {
            Some(said) => {
                let message = format!(
                    "the session ended; {} said: {}",
                    self.program,
                    quoted_end(&said)
                );
                if self.program == SSH && probe::tmcore_missing(&said) {
                    return Error::NoTmcore(message);
                }
                message
            }
            None => "the server ended the session".to_owned(),
        };
        Error::Io(io::Error::new(io::ErrorKind::UnexpectedEof, message))
    }

    fn next_notice(&mut self) -> Result<Option<Notice>, Error> {
        loop {
            if let Some(notice) = self.notices.pop_front() {
                return Ok(Some(notice));
            }
            let Some(message) = self.read_message()? else {
                return Ok(None);
            };
            match (message.id, message.error) {
                (None, _) => {
                    let kept = self.keep_notice(message.method, message.params);
                    self.checked(kept)?;
                }
                (Some(Id::Null), Some(error)) => {
                    self.output = None;
                    return Err(error.into());
                }
                (Some(_), _) => {
                    self.output = None;
                    return Err(Error::Protocol("an answer to nothing asked".into()));
                }
            }
        }
    }

    fn call<T: DeserializeOwned>(&mut self, name: &str, params: Value) -> Result<T, Error> {
        let id = self.next_id;
        self.next_id += 1;
        let request = json!({"jsonrpc": "2.0", "id": id, "method": name, "params": params});
        let output = self
            .output
            .as_mut()
            .ok_or_else(|| Error::Invalid("the session has ended".into()))?;
        let mut line = serde_json::to_vec(&request).map_err(io::Error::other)?;
        line.push(b'\n');
        if let Err(error) = output.write_all(&line).and_then(|()| output.flush()) {
            self.output = None;
            // A server that refused the session may have said why before
            // it closed: that is the better error.
            return Err(match self.read_message() {
                Ok(Some(Message {
                    id: Some(Id::Null),
                    error: Some(refusal),
                    ..
                })) => refusal.into(),
                _ => match self.stderr {
                    Some(_) => self.ended(),
                    None => error.into(),
                },
            });
        }
        let answered = self.answer(id, name);
        if matches!(
            answered,
            Err(Error::Protocol(_) | Error::Invalid(_) | Error::Io(_) | Error::NoTmcore(_))
        ) {
            self.output = None;
        }
        answered
    }

    fn answer<T: DeserializeOwned>(&mut self, id: u64, name: &str) -> Result<T, Error> {
        loop {
            let Some(message) = self.read_message()? else {
                return Err(self.ended());
            };
            match message.id {
                None => self.keep_notice(message.method, message.params)?,
                Some(Id::Number(answered)) if answered == id => {
                    if let Some(error) = message.error {
                        return Err(error.into());
                    }
                    let result = message.result.as_deref().map_or("null", RawValue::get);
                    return serde_json::from_str(result).map_err(|error| {
                        Error::Invalid(format!("{name}: {}", quoted(&error.to_string())))
                    });
                }
                // A refusal on connecting (too many clients) has a null
                // id: an error for whatever was asked.
                Some(Id::Null) if message.error.is_some() => {
                    return Err(message.error.map_or_else(
                        || Error::Protocol("an error without one".into()),
                        Error::from,
                    ));
                }
                Some(other) => {
                    return Err(Error::Protocol(format!(
                        "an answer to {other:?}, not to {id}"
                    )));
                }
            }
        }
    }

    fn keep_notice(
        &mut self,
        name: Option<String>,
        params: Option<Box<RawValue>>,
    ) -> Result<(), Error> {
        if !self.subscribed {
            return Ok(());
        }
        let params = params.as_deref().map_or("null", RawValue::get);
        let read = |error: serde_json::Error| {
            Error::Invalid(format!("a notice: {}", quoted(&error.to_string())))
        };
        let notice = match name.as_deref() {
            Some(method::LIVE_HOST) => {
                let notice: HostNotice = serde_json::from_str(params).map_err(read)?;
                check::host_sample(&notice.sample)?;
                Notice::Host(Box::new(notice))
            }
            Some(method::LIVE_SNAPSHOT) => {
                let notice: SnapshotNotice = serde_json::from_str(params).map_err(read)?;
                check::snapshot(&notice.snapshot)?;
                Notice::Snapshot(Box::new(notice))
            }
            // A notice of a kind this client does not know: passed over,
            // as a later server may send it.
            _ => return Ok(()),
        };
        if self.notices.len() >= MAX_NOTICES {
            self.notices.pop_front();
            self.dropped += 1;
        }
        self.notices.push_back(notice);
        Ok(())
    }

    /// The next line, read up to [`MAX_LINE_BYTES`]; `None` at the end.
    fn read_message(&mut self) -> Result<Option<Message>, Error> {
        loop {
            self.line.clear();
            let read = (&mut self.input)
                .take(MAX_LINE_BYTES as u64)
                .read_until(b'\n', &mut self.line)?;
            if read == 0 {
                return Ok(None);
            }
            if self.line.last() != Some(&b'\n') {
                if read == MAX_LINE_BYTES {
                    return Err(Error::Protocol(format!(
                        "a line longer than {MAX_LINE_BYTES} bytes"
                    )));
                }
                return Err(Error::Protocol("the session ended inside a line".into()));
            }
            if self.line.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            let message = serde_json::from_slice(&self.line).map_err(|error| {
                Error::Protocol(format!(
                    "not a JSON-RPC message: {}",
                    quoted(&error.to_string())
                ))
            });
            // A line near the cap is not kept for the next one.
            if self.line.capacity() > 1 << 20 {
                self.line = Vec::new();
            }
            return message.map(Some);
        }
    }
}

impl Drop for Conn {
    fn drop(&mut self) {
        // Closing what the server reads ends the session.
        drop(self.output.take());
        drop(self.child.take());
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;
    use std::sync::{Arc, Mutex};

    use super::*;

    /// What a client wrote, kept to look at after.
    #[derive(Clone, Default)]
    struct Written(Arc<Mutex<Vec<u8>>>);

    impl Write for Written {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn hello_line(id: u64) -> String {
        let hello = json!({
            "protocol": 0, "server": {"name": "tmcore", "version": "0.0.0"},
            "schema_version": SCHEMA_VERSION, "mode": "user",
            "features": {"live": true, "subscribe": true, "history": false,
                         "redacted": true, "actions": false},
            "intervals": {"host_ms": 1000, "snapshot_ms": 5000},
            "limits": {"max_request_bytes": 65536, "max_wait_ms": 60000},
        });
        format!("{}\n", json!({"jsonrpc": "2.0", "id": id, "result": hello}))
    }

    fn session(server_says: &str) -> (Result<Client, Error>, Written) {
        let written = Written::default();
        let client = Client::over(
            Box::new(Cursor::new(server_says.as_bytes().to_vec())),
            Box::new(written.clone()),
        );
        (client, written)
    }

    #[test]
    fn hello_is_said_first_and_its_answer_kept() {
        let (client, written) = session(&hello_line(1));
        let client = client.unwrap();
        assert_eq!(client.hello().intervals.snapshot_ms, 5000);
        let sent = String::from_utf8(written.0.lock().unwrap().clone()).unwrap();
        let sent: Value = serde_json::from_str(sent.trim()).unwrap();
        assert_eq!(sent["method"], "hello");
        assert_eq!(sent["params"]["versions"], json!([0]));
    }

    #[test]
    fn a_refusal_on_connecting_is_an_error() {
        let refusal = r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32004,"message":"too many clients at once"}}"#;
        let (client, _) = session(&format!("{refusal}\n"));
        assert!(matches!(client, Err(Error::Remote { code: -32004, .. })));
    }

    #[test]
    fn errors_and_answers_to_nothing_asked() {
        let (client, _) = session(&format!(
            "{}{}\n",
            hello_line(1),
            json!({"jsonrpc": "2.0", "id": 2, "error": {"code": -32002, "message": "no history"}})
        ));
        let mut client = client.unwrap();
        assert!(matches!(
            client.history_at(1000),
            Err(Error::Remote { code: -32002, .. })
        ));
        let (client, _) = client_with_answer(json!({"jsonrpc": "2.0", "id": 9, "result": null}));
        let mut client = client.unwrap();
        assert!(matches!(
            client.live_snapshot(0, 0),
            Err(Error::Protocol(_))
        ));
        let (client, _) = client_with_answer(json!({"jsonrpc": "2.0", "id": 2, "result": null}));
        assert!(client.unwrap().live_snapshot(0, 0).unwrap().is_none());
    }

    fn client_with_answer(answer: Value) -> (Result<Client, Error>, Written) {
        session(&format!("{}{answer}\n", hello_line(1)))
    }

    #[test]
    fn a_server_of_another_schema_version_is_refused() {
        let line = hello_line(1).replace(
            &format!("\"schema_version\":{SCHEMA_VERSION}"),
            "\"schema_version\":99",
        );
        assert!(matches!(session(&line).0, Err(Error::Invalid(_))));
    }

    #[test]
    fn unknown_notices_are_passed_over_and_a_cut_line_is_an_error() {
        let notice = json!({"jsonrpc": "2.0", "method": "live.later", "params": {}});
        let (client, _) = session(&format!("{}{notice}\n{{\"jsonrpc\"", hello_line(1)));
        let mut client = client.unwrap();
        assert!(matches!(client.next_notice(), Err(Error::Protocol(_))));
        let (client, _) = session(&format!("{}{notice}\n", hello_line(1)));
        assert!(client.unwrap().next_notice().unwrap().is_none());
    }

    fn notice(number: u64) -> String {
        let snapshot = serde_json::to_value(crate::tests::snapshot()).unwrap();
        format!(
            "{}\n",
            json!({"jsonrpc": "2.0", "method": "live.snapshot",
                   "params": {"number": number, "missed": 0, "snapshot": snapshot}})
        )
    }

    /// A small snapshot, as a server would send it.
    pub(crate) fn snapshot() -> Value {
        json!({
            "schema_version": SCHEMA_VERSION, "taken_at_ms": 1, "interval_ms": 1000,
            "host": {"hostname": "h", "kernel": "6", "arch": "x86_64", "cpus": 1,
                     "boot_time_ms": 0},
            "capabilities": {"mode": "user", "collectors": []},
            "cpu": {"usage": 0.0, "per_cpu": [], "load1": 0.0, "load5": 0.0, "load15": 0.0},
            "memory": {"total": 1, "available": 1, "free": 1, "buffers": 0, "cached": 0,
                       "swap_total": 0, "swap_free": 0},
        })
    }

    #[test]
    fn notices_that_come_before_an_answer_are_kept_and_bounded() {
        let answer = json!({"jsonrpc": "2.0", "id": 2, "result": null});
        let notices: String = (1..=6).map(notice).collect();
        let (client, _) = session(&format!("{}{notices}{answer}\n", hello_line(1)));
        let mut client = client.unwrap();
        client.conn.subscribed = true;
        assert!(client.live_snapshot(0, 0).unwrap().is_none());
        assert_eq!(client.notices_dropped(), 2);
        let mut numbers = Vec::new();
        while let Some(Notice::Snapshot(notice)) = client.next_notice().unwrap() {
            numbers.push(notice.number);
        }
        assert_eq!(numbers, [3, 4, 5, 6]);
    }

    #[test]
    fn notices_nobody_asked_for_are_passed_over() {
        let answer = json!({"jsonrpc": "2.0", "id": 2, "result": null});
        let bad = notice(1).replace("\"hostname\":\"h\"", "\"hostname\":7");
        let (client, _) = session(&format!("{}{bad}{}{answer}\n", hello_line(1), notice(2)));
        let mut client = client.unwrap();
        assert!(client.live_snapshot(0, 0).unwrap().is_none());
        assert_eq!(client.notices_dropped(), 0);
        assert!(client.next_notice().unwrap().is_none());
    }

    #[test]
    fn a_notice_that_breaks_the_limits_ends_the_session() {
        let bad = notice(1).replace(
            "\"hostname\":\"h\"",
            &format!("\"hostname\":\"{}\"", "h".repeat(300)),
        );
        let answer = json!({"jsonrpc": "2.0", "id": 2, "result": null});
        let (client, _) = session(&format!("{}{bad}{answer}\n", hello_line(1)));
        let mut client = client.unwrap();
        client.conn.subscribed = true;
        assert!(matches!(client.live_snapshot(0, 0), Err(Error::Invalid(_))));
        assert!(matches!(client.live_snapshot(0, 0), Err(Error::Invalid(_))));
    }

    #[test]
    fn the_servers_words_are_cut_and_escaped() {
        let message = format!("\u{1b}]52;c;{}", "x".repeat(1000));
        let answer =
            json!({"jsonrpc": "2.0", "id": 2, "error": {"code": -32004, "message": message}});
        let (client, _) = session(&format!("{}{answer}\n", hello_line(1)));
        let Err(Error::Remote { message, .. }) = client.unwrap().history_at(0) else {
            panic!("an error");
        };
        assert!(
            !message.contains('\u{1b}') && message.chars().count() < 400,
            "{message}"
        );
    }

    #[test]
    fn hosts_for_ssh_are_not_options() {
        assert!(Target::ssh("web").is_ok());
        assert!(Target::ssh("me@web.example").is_ok());
        assert!(Target::ssh("[fe80::1%eth0]").is_ok());
        for bad in [
            "",
            "-oProxyCommand=x",
            "a b",
            "a\nb",
            "a;b",
            "$(x)",
            "a`b`",
            "a'b",
        ] {
            assert!(Target::ssh(bad).is_err(), "{bad:?}");
        }
        assert_eq!(
            Target::local_in(|_| Some("/run/user/1".into())),
            Some(Target::Local("/run/user/1/tm/tmcore.sock".into()))
        );
        assert_eq!(Target::local_in(|_| Some("rel".into())), None);
    }
}
