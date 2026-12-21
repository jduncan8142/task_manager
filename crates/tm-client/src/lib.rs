// SPDX-License-Identifier: GPL-3.0-or-later
//! Speaks the tmcore protocol (docs/protocol.md) for a front end: to the
//! recorder on this machine through its socket, or to another host over
//! ssh, with `ssh host tmcore stdio` (which reaches that host's recorder
//! if one runs, and otherwise samples for the session).
//!
//! What comes back from another host is not trusted: a line is read up
//! to [`MAX_LINE_BYTES`] and no further, the lists in it are bounded as
//! `tm-schema` reads them, and each snapshot is checked against the
//! limits a writer applies ([`check`]) before it is handed on. Control
//! characters in names and command lines are passed on as they are, as
//! they are in snapshots of this machine: a front end escapes them when
//! it shows them.

pub mod check;
pub mod ssh_config;

use std::collections::VecDeque;
use std::ffi::OsString;
use std::fmt;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::value::RawValue;
use serde_json::{Value, json};
use tm_schema::protocol::{
    AtParams, EventsParams, Hello, HostNotice, HostSamples, LiveParams, NumberedSnapshot,
    PROTOCOL_VERSION, SnapshotNotice, SubscribeParams, method,
};
use tm_schema::{Event, HistoryPoint, SCHEMA_VERSION};

/// Longest line read from a server, newline included. A snapshot of a
/// crowded machine is tens of megabytes as JSON (the writer keeps one of
/// up to 64 MiB in history); what is read is held about three times over
/// while it becomes a [`tm_schema::Snapshot`], so a line at this length
/// costs a client a few hundred megabytes at most.
pub const MAX_LINE_BYTES: usize = 128 << 20;

/// Where a server is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// A recorder's socket on this machine.
    Local(PathBuf),
    /// A host reached with the system's `ssh`, as named to it: an alias
    /// from `~/.ssh/config`, `host`, or `user@host`.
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

    /// A host for `ssh`. Refuses a name that `ssh` would read as an
    /// option, or that has spaces or control characters in it.
    pub fn ssh(host: &str) -> Result<Self, Error> {
        let fine = !host.is_empty()
            && host.len() <= 1024
            && !host.starts_with('-')
            && !host.chars().any(|c| c.is_whitespace() || c.is_control());
        if fine {
            Ok(Self::Ssh(host.to_owned()))
        } else {
            Err(Error::Invalid(format!(
                "{host:?} is not a host to give ssh"
            )))
        }
    }
}

#[derive(Debug)]
pub enum Error {
    Io(io::Error),
    /// The server answered with an error.
    Remote {
        code: i64,
        message: String,
    },
    /// The server broke the protocol: a line that is not JSON-RPC, too
    /// long, or an answer to something not asked.
    Protocol(String),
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
            Self::Invalid(why) => write!(f, "{why}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// Something a subscription sent.
#[derive(Debug, Clone, PartialEq)]
pub enum Notice {
    Host(Box<HostNotice>),
    Snapshot(Box<SnapshotNotice>),
}

/// One line from the server, before what it carries is read.
#[derive(Deserialize)]
struct Message {
    /// `Some(Value::Null)` for an `"id": null`, which is not a notice.
    #[serde(default, deserialize_with = "present")]
    id: Option<Value>,
    #[serde(default)]
    method: Option<String>,
    #[serde(default)]
    params: Option<Box<RawValue>>,
    #[serde(default)]
    result: Option<Box<RawValue>>,
    #[serde(default)]
    error: Option<RemoteError>,
}

/// A field that is there, even as `null`.
fn present<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<Value>, D::Error> {
    Value::deserialize(deserializer).map(Some)
}

#[derive(Deserialize)]
struct RemoteError {
    code: i64,
    #[serde(default)]
    message: String,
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
    child: Option<Child>,
    next_id: u64,
    notices: VecDeque<Notice>,
}

impl Client {
    /// Connects and says `hello`; a host through the system's `ssh`.
    pub fn connect(target: &Target) -> Result<Self, Error> {
        Self::connect_via(target, Path::new("ssh"))
    }

    /// As [`Client::connect`], with `ssh` the program that reaches a host:
    /// it is run as `ssh -T -o BatchMode=yes -e none -- HOST tmcore stdio`.
    pub fn connect_via(target: &Target, ssh: &Path) -> Result<Self, Error> {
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
                Self::over(Box::new(stream), Box::new(output), None)
            }
            Target::Ssh(host) => {
                let mut child = Command::new(ssh)
                    // No terminal, no questions, no escape character: the
                    // session is bytes of the protocol only.
                    .args(["-T", "-o", "BatchMode=yes", "-e", "none", "--"])
                    .arg(host)
                    .args(["tmcore", "stdio"])
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::inherit())
                    .spawn()?;
                let (Some(input), Some(output)) = (child.stdout.take(), child.stdin.take()) else {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(Error::Io(io::Error::other("ssh started without pipes")));
                };
                Self::over(Box::new(input), Box::new(output), Some(child))
            }
        }
    }

    /// A session over any pair of streams; `child`, if given, is ended
    /// with the session.
    pub fn over(
        input: Box<dyn Read + Send>,
        output: Box<dyn Write + Send>,
        child: Option<Child>,
    ) -> Result<Self, Error> {
        let mut conn = Conn {
            input: BufReader::with_capacity(64 << 10, input),
            output: Some(output),
            child,
            next_id: 1,
            notices: VecDeque::new(),
        };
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
            check::snapshot(&numbered.snapshot)?;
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
            check::host_sample(&numbered.sample)?;
        }
        Ok(samples)
    }

    /// What the history holds about `at_ms`.
    pub fn history_at(&mut self, at_ms: u64) -> Result<HistoryPoint, Error> {
        let point: HistoryPoint = self
            .conn
            .call(method::HISTORY_AT, json!(AtParams { at_ms }))?;
        check::history_point(&point)?;
        Ok(point)
    }

    /// The events recorded between the two times, each end optional.
    pub fn history_events(
        &mut self,
        since_ms: Option<u64>,
        until_ms: Option<u64>,
    ) -> Result<Vec<Event>, Error> {
        let events: Vec<Event> = self.conn.call(
            method::HISTORY_EVENTS,
            json!(EventsParams { since_ms, until_ms }),
        )?;
        for event in &events {
            check::event(event)?;
        }
        Ok(events)
    }

    /// What the history holds, as `tmcore history` prints it.
    pub fn history_info(&mut self) -> Result<Value, Error> {
        self.conn.call(method::HISTORY_INFO, json!({}))
    }

    /// Asks to be sent new host samples, snapshots, both or (both false)
    /// neither; [`Client::next_notice`] returns them.
    pub fn subscribe(&mut self, host: bool, snapshots: bool) -> Result<(), Error> {
        let _: Value = self.conn.call(
            method::SUBSCRIBE,
            json!(SubscribeParams { host, snapshots }),
        )?;
        Ok(())
    }

    /// The next notice of a subscription, waiting for it; `None` once the
    /// server has ended the session.
    pub fn next_notice(&mut self) -> Result<Option<Notice>, Error> {
        self.conn.next_notice()
    }
}

impl Conn {
    fn next_notice(&mut self) -> Result<Option<Notice>, Error> {
        loop {
            if let Some(notice) = self.notices.pop_front() {
                return Ok(Some(notice));
            }
            let Some(message) = self.read_message()? else {
                return Ok(None);
            };
            if message.id.is_some() {
                return Err(Error::Protocol("an answer to nothing asked".into()));
            }
            self.keep_notice(message)?;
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
        output.write_all(&line)?;
        output.flush()?;
        loop {
            let Some(message) = self.read_message()? else {
                return Err(Error::Io(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "the server ended the session",
                )));
            };
            match &message.id {
                None => self.keep_notice(message)?,
                Some(answered) if *answered == json!(id) => {
                    if let Some(error) = message.error {
                        return Err(Error::Remote {
                            code: error.code,
                            message: error.message,
                        });
                    }
                    let result = message.result.as_deref().map_or("null", RawValue::get);
                    return serde_json::from_str(result)
                        .map_err(|error| Error::Invalid(format!("{name}: {error}")));
                }
                // A refusal on connecting (too many clients) has a null
                // id: an error for whatever was asked.
                Some(Value::Null) if message.error.is_some() => {
                    let error = message.error.unwrap_or(RemoteError {
                        code: 0,
                        message: String::new(),
                    });
                    return Err(Error::Remote {
                        code: error.code,
                        message: error.message,
                    });
                }
                Some(other) => {
                    return Err(Error::Protocol(format!(
                        "an answer to {other}, not to {id}"
                    )));
                }
            }
        }
    }

    fn keep_notice(&mut self, message: Message) -> Result<(), Error> {
        let params = message.params.as_deref().map_or("null", RawValue::get);
        let read = |error: serde_json::Error| Error::Invalid(format!("a notice: {error}"));
        let notice = match message.method.as_deref() {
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
        self.notices.push_back(notice);
        Ok(())
    }

    /// The next line, read up to [`MAX_LINE_BYTES`]; `None` at the end.
    fn read_message(&mut self) -> Result<Option<Message>, Error> {
        let mut line = Vec::new();
        loop {
            line.clear();
            let read = (&mut self.input)
                .take(MAX_LINE_BYTES as u64)
                .read_until(b'\n', &mut line)?;
            if read == 0 {
                return Ok(None);
            }
            if line.last() != Some(&b'\n') {
                if read == MAX_LINE_BYTES {
                    return Err(Error::Protocol(format!(
                        "a line longer than {MAX_LINE_BYTES} bytes"
                    )));
                }
                return Err(Error::Protocol("the session ended inside a line".into()));
            }
            if line.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            return serde_json::from_slice(&line)
                .map(Some)
                .map_err(|error| Error::Protocol(format!("not a JSON-RPC message: {error}")));
        }
    }
}

impl Drop for Conn {
    fn drop(&mut self) {
        // Closing what the server reads ends the session.
        drop(self.output.take());
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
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
            None,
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

    #[test]
    fn hosts_for_ssh_are_not_options() {
        assert!(Target::ssh("web").is_ok());
        assert!(Target::ssh("me@web.example").is_ok());
        for bad in ["", "-oProxyCommand=x", "a b", "a\nb"] {
            assert!(Target::ssh(bad).is_err(), "{bad:?}");
        }
        assert_eq!(
            Target::local_in(|_| Some("/run/user/1".into())),
            Some(Target::Local("/run/user/1/tm/tmcore.sock".into()))
        );
        assert_eq!(Target::local_in(|_| Some("rel".into())), None);
    }
}
