// SPDX-License-Identifier: GPL-3.0-or-later
//! Speaks the protocol to `tmcore stdio` (docs/protocol.md).

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tempfile::TempDir;
use tm_schema::protocol::{Hello, HostNotice, HostSamples, NumberedSnapshot, SnapshotNotice};
use tm_schema::{Event, HistoryPoint, Series, Snapshot};
use tm_store::{Config, Store};

/// tmcore, with no runtime directory unless one is given: a recorder
/// running on the machine is not to answer a test's session, and a test
/// is not to make a socket outside its own directories.
fn command(runtime: Option<&Path>) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_tmcore"));
    command
        .env_remove("RUNTIME_DIRECTORY")
        .env_remove("XDG_RUNTIME_DIR");
    if let Some(runtime) = runtime {
        command.env("XDG_RUNTIME_DIR", runtime);
    }
    command
}

struct Session {
    child: Option<Child>,
    input: Option<Box<dyn Write>>,
    output: BufReader<Box<dyn Read>>,
    /// On a socket: dropping a copy of it closes nothing.
    socket: Option<UnixStream>,
    next_id: u64,
}

impl Session {
    fn start(state: &TempDir) -> Self {
        Self::stdio(
            command(None)
                .args(["stdio", "--interval", "1", "--state-dir"])
                .arg(state.path()),
        )
    }

    fn stdio(command: &mut Command) -> Self {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        let input = child.stdin.take().unwrap();
        let output = BufReader::new(Box::new(child.stdout.take().unwrap()) as Box<dyn Read>);
        Self {
            child: Some(child),
            input: Some(Box::new(input)),
            output,
            socket: None,
            next_id: 1,
        }
    }

    /// A session straight on a recorder's socket.
    fn socket(path: &Path) -> Self {
        let stream = UnixStream::connect(path).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(20)))
            .unwrap();
        Self {
            child: None,
            input: Some(Box::new(stream.try_clone().unwrap())),
            output: BufReader::new(Box::new(stream.try_clone().unwrap())),
            socket: Some(stream),
            next_id: 1,
        }
    }

    fn send(&mut self, line: &str) {
        let input = self.input.as_mut().unwrap();
        input.write_all(line.as_bytes()).unwrap();
        input.write_all(b"\n").unwrap();
        input.flush().unwrap();
    }

    fn line(&mut self) -> Value {
        let mut line = String::new();
        assert!(self.output.read_line(&mut line).unwrap() > 0, "no answer");
        serde_json::from_str(&line).unwrap_or_else(|error| panic!("{error}: {line}"))
    }

    /// Sends a request and returns its response, keeping notifications
    /// that come before it.
    fn call(&mut self, method: &str, params: Value) -> (Value, Vec<Value>) {
        let id = self.next_id;
        self.next_id += 1;
        let request = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        self.send(&request.to_string());
        let mut notices = Vec::new();
        loop {
            let message = self.line();
            if message.get("id") == Some(&json!(id)) {
                return (message, notices);
            }
            notices.push(message);
        }
    }

    fn result<T: serde::de::DeserializeOwned>(&mut self, method: &str, params: Value) -> T {
        let (response, _) = self.call(method, params);
        assert!(response.get("error").is_none(), "{response}");
        serde_json::from_value(response["result"].clone()).unwrap()
    }

    fn error_code(&mut self, method: &str, params: Value) -> i64 {
        let (response, _) = self.call(method, params);
        response["error"]["code"]
            .as_i64()
            .unwrap_or_else(|| panic!("{response}"))
    }

    fn hello(&mut self) -> Hello {
        self.result("hello", json!({"versions": [0], "client": "test"}))
    }

    /// Ends the session as a client does, by closing its input.
    fn end(mut self) {
        drop(self.input.take());
        if let Some(socket) = &self.socket {
            socket.shutdown(std::net::Shutdown::Write).unwrap();
        }
        let Some(mut child) = self.child.take() else {
            // On a socket the recorder ends the session in turn.
            let mut rest = Vec::new();
            self.output.read_to_end(&mut rest).unwrap();
            return;
        };
        let started = Instant::now();
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                assert!(status.success(), "{status}");
                return;
            }
            assert!(
                started.elapsed() < Duration::from_secs(20),
                "stdio did not end"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

/// A snapshot of this machine, from `tmcore query`.
fn snapshot() -> Snapshot {
    let output = command(None)
        .args(["query", "--interval-ms", "100"])
        .output()
        .unwrap();
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn hello_comes_first_and_says_what_the_server_offers() {
    let state = TempDir::new().unwrap();
    let mut session = Session::start(&state);
    assert_eq!(session.error_code("live.host", json!({})), -32000);
    assert_eq!(
        session.error_code("hello", json!({"versions": [7]})),
        -32001
    );
    assert_eq!(
        session.error_code("hello", json!({"versions": "0"})),
        -32602
    );
    let hello = session.hello();
    assert_eq!(hello.protocol, 0);
    assert_eq!(hello.server.name, "tmcore");
    assert!(hello.features.live && hello.features.subscribe);
    assert!(!hello.features.actions);
    // No history in an empty state directory.
    assert!(!hello.features.history);
    assert_eq!(hello.intervals.snapshot_ms, 1000);
    assert_eq!(hello.intervals.host_ms, 1000);
    assert_eq!(session.error_code("history.info", json!({})), -32002);
    assert_eq!(session.error_code("history.series", json!({})), -32002);
    assert_eq!(session.error_code("no.such", json!({})), -32601);
    assert_eq!(
        session.error_code("live.host", json!({"after": "x"})),
        -32602
    );
    // Not JSON, not JSON-RPC: told so, and the session goes on.
    session.send("{not json");
    assert_eq!(session.line()["error"]["code"], -32700);
    session.send(r#"{"jsonrpc":"2.0","id":9,"method":5}"#);
    let answer = session.line();
    assert_eq!(
        (answer["id"].clone(), answer["error"]["code"].clone()),
        (json!(9), json!(-32600))
    );
    // A notification from the client is not answered: the next answer is
    // the next request's.
    session.send(r#"{"jsonrpc":"2.0","method":"hello","params":{"versions":[0]}}"#);
    let (answer, _) = session.call("unsubscribe", json!({}));
    assert_eq!(answer["result"], true);
    session.end();
}

#[test]
fn live_questions_are_answered_from_memory_and_subscribers_are_sent_what_comes() {
    let state = TempDir::new().unwrap();
    let mut session = Session::start(&state);
    session.hello();
    // The first snapshot takes two readings, a second apart.
    let first: Option<NumberedSnapshot> =
        session.result("live.snapshot", json!({"wait_ms": 10_000}));
    let first = first.expect("a snapshot within ten seconds");
    assert!(!first.snapshot.processes.is_empty());
    // Nothing newer yet, without waiting: null.
    let none: Option<NumberedSnapshot> =
        session.result("live.snapshot", json!({"after": first.number + 5}));
    assert!(none.is_none());
    let host: HostSamples = session.result("live.host", json!({"wait_ms": 5_000}));
    assert!(!host.samples.is_empty());
    assert!(
        host.samples
            .windows(2)
            .all(|pair| pair[0].number < pair[1].number)
    );

    let (answer, _) = session.call("subscribe", json!({"host": true, "snapshots": true}));
    assert_eq!(answer["result"], json!({"host": true, "snapshots": true}));
    let (mut hosts, mut snapshots) = (Vec::new(), Vec::new());
    let started = Instant::now();
    while (hosts.len() < 2 || snapshots.is_empty()) && started.elapsed() < Duration::from_secs(15) {
        let notice = session.line();
        match notice["method"].as_str() {
            Some("live.host") => {
                hosts.push(serde_json::from_value::<HostNotice>(notice["params"].clone()).unwrap())
            }
            Some("live.snapshot") => snapshots
                .push(serde_json::from_value::<SnapshotNotice>(notice["params"].clone()).unwrap()),
            _ => panic!("{notice}"),
        }
    }
    assert!(hosts.len() >= 2 && !snapshots.is_empty());
    assert!(hosts[1].number > hosts[0].number);
    assert!(snapshots[0].number > first.number);
    // A second subscribe replaces the first: host samples only.
    session.call("subscribe", json!({"host": true}));
    let started = Instant::now();
    let mut host_only = 0;
    while host_only < 3 && started.elapsed() < Duration::from_secs(15) {
        let notice = session.line();
        assert_eq!(notice["method"], "live.host", "{notice}");
        host_only += 1;
    }
    assert_eq!(host_only, 3);
    // Unsubscribed, nothing comes after the answer.
    session.call("unsubscribe", json!({}));
    std::thread::sleep(Duration::from_millis(2500));
    let (_, notices) = session.call("unsubscribe", json!({}));
    assert!(notices.is_empty(), "{notices:?}");
    session.end();
}

#[test]
fn history_questions_are_answered_by_a_reader_process() {
    let state = TempDir::new().unwrap();
    let mut recorded = snapshot();
    let at_ms = recorded.taken_at_ms - 3_600_000;
    recorded.taken_at_ms = at_ms;
    {
        let mut store = Store::open(Config::new(state.path().join("history"))).unwrap();
        store.record(&mut recorded).unwrap();
        store.flush().unwrap();
    }
    let mut session = Session::start(&state);
    assert!(session.hello().features.history);
    let point: HistoryPoint = session.result("history.at", json!({"at_ms": at_ms + 1000}));
    assert_eq!(point.snapshot.unwrap().taken_at_ms, at_ms);
    let info: Value = session.result("history.info", json!({}));
    assert!(info["dir"].as_str().unwrap().ends_with("history"), "{info}");
    let events: Vec<Event> = session.result("history.events", json!({"since_ms": 0}));
    assert!(events.is_empty());
    let period = json!({"since_ms": at_ms - 3_600_000, "until_ms": at_ms + 60_000});
    let series: Series = session.result("history.series", period);
    assert_eq!((series.points.len(), series.step_ms), (1, 60_000));
    assert_eq!(series.points[0].samples, 1);
    // An hour in 61 points is a point a minute, also off the second.
    let since_ms = at_ms - 1_800_123;
    let hour = json!({"since_ms": since_ms, "until_ms": since_ms + 3_600_000, "points": 61});
    let series: Series = session.result("history.series", hour);
    assert_eq!(series.step_ms, 60_000);
    // A number of points out of bounds is brought within them.
    for points in [0, u32::MAX] {
        let series: Series = session.result("history.series", json!({"points": points}));
        assert_eq!(series.points.len(), 1);
    }
    // A time with nothing recorded is an error, and the session goes on.
    assert_eq!(
        session.error_code("history.at", json!({"at_ms": 1000})),
        -32002
    );
    assert_eq!(session.error_code("history.at", json!({})), -32602);
    session.hello();
    session.end();
}

#[test]
fn a_reader_that_fails_is_an_error_and_the_session_goes_on() {
    let state = TempDir::new().unwrap();
    // A history directory that holds the old SQLite format: the reader
    // refuses it.
    std::fs::create_dir(state.path().join("history")).unwrap();
    std::fs::write(state.path().join("history/history.sqlite"), b"").unwrap();
    let mut session = Session::start(&state);
    assert!(session.hello().features.history);
    let (answer, _) = session.call("history.info", json!({}));
    assert_eq!(answer["error"]["code"], -32004, "{answer}");
    assert!(
        answer["error"]["message"]
            .as_str()
            .unwrap()
            .contains("SQLite"),
        "{answer}"
    );
    session.hello();
    session.end();
}

#[test]
fn a_request_of_the_longest_length_is_read() {
    let state = TempDir::new().unwrap();
    let mut session = Session::start(&state);
    let request = |length: usize| {
        let head = r#"{"jsonrpc":"2.0","id":1,"method":"unsubscribe","params":{"x":""#;
        let tail = r#""}}"#;
        // The newline is counted.
        format!(
            "{head}{}{tail}",
            "x".repeat(length - head.len() - tail.len() - 1)
        )
    };
    session.send(&request(64 << 10));
    assert_eq!(session.line()["error"]["code"], -32000);
    session.send(&request((64 << 10) + 1));
    assert_eq!(session.line()["error"]["code"], -32003);
    session.end();
}

#[test]
fn a_reader_is_only_for_history() {
    let output = command(None)
        .args(["--as-reader", "query"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    let state = TempDir::new().unwrap();
    let output = command(None)
        .args(["--as-reader", "query", "--at", "@1000", "--state-dir"])
        .arg(state.path())
        .output()
        .unwrap();
    // Nothing there: the status a server tells apart.
    assert_eq!(output.status.code(), Some(4), "{output:?}");
}

#[test]
fn a_request_too_long_ends_the_session() {
    let state = TempDir::new().unwrap();
    let mut session = Session::start(&state);
    let long = format!(
        r#"{{"jsonrpc":"2.0","id":1,"method":"hello","params":{{"client":"{}"}}}}"#,
        "x".repeat(70_000)
    );
    session.send(&long);
    assert_eq!(session.line()["error"]["code"], -32003);
    // The server stops; the client sees the end of its output.
    let mut rest = String::new();
    assert_eq!(session.output.read_line(&mut rest).unwrap(), 0);
    session.end();
}

/// A recorder started with its runtime directory in `runtime`, stopped
/// and waited for when dropped.
struct Recorder {
    child: Child,
    socket: PathBuf,
}

impl Recorder {
    /// With no `state`, records nothing.
    fn start(runtime: &TempDir, state: Option<&TempDir>, extra: &[&str]) -> Self {
        let mut command = command(Some(runtime.path()));
        command.args(["run", "--interval", "2"]).args(extra);
        match state {
            Some(state) => command.arg("--state-dir").arg(state.path()),
            None => command.args(["--no-store", "--jsonl"]),
        };
        let child = command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let socket = runtime.path().join("tm").join("tmcore.sock");
        let started = Instant::now();
        while !socket.exists() {
            assert!(
                started.elapsed() < Duration::from_secs(20),
                "no socket at {}",
                socket.display()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        Self { child, socket }
    }

    /// Stops the recorder and returns what it said on standard error.
    fn stop(mut self) -> String {
        let status = Command::new("kill")
            .args(["-TERM", &self.child.id().to_string()])
            .status()
            .unwrap();
        assert!(status.success());
        let mut said = String::new();
        self.child
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut said)
            .unwrap();
        assert!(self.child.wait().unwrap().success(), "{said}");
        said
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn a_recorder_serves_its_socket_and_stdio_passes_sessions_to_it() {
    let (runtime, state) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let recorder = Recorder::start(&runtime, Some(&state), &[]);
    let dir = runtime.path().join("tm");
    assert_eq!(dir.metadata().unwrap().permissions().mode() & 0o777, 0o700);
    let found = std::fs::symlink_metadata(&recorder.socket).unwrap();
    assert!(found.file_type().is_socket());
    assert_eq!(found.permissions().mode() & 0o777, 0o600);

    let mut session = Session::socket(&recorder.socket);
    let hello = session.hello();
    assert_eq!(hello.intervals.snapshot_ms, 2000);
    assert!(hello.features.history);
    let latest: NumberedSnapshot =
        session.result("live.snapshot", json!({"after": 0, "wait_ms": 10000}));
    assert!(latest.number >= 1);
    session.end();

    // stdio, with the recorder's runtime directory, is answered by the
    // recorder: its interval, not the 5 s stdio would sample at.
    let mut relayed = Session::stdio(command(Some(runtime.path())).arg("stdio"));
    assert_eq!(relayed.hello().intervals.snapshot_ms, 2000);
    let _: NumberedSnapshot = relayed.result("live.snapshot", json!({}));
    relayed.end();

    let socket = recorder.socket.clone();
    recorder.stop();
    assert!(
        !socket.exists(),
        "the socket is removed when the recorder ends"
    );
}

#[test]
fn a_recorder_serves_so_many_clients_at_once() {
    let runtime = TempDir::new().unwrap();
    let recorder = Recorder::start(&runtime, None, &[]);
    let mut sessions: Vec<Session> = (0..16)
        .map(|_| {
            let mut session = Session::socket(&recorder.socket);
            session.hello();
            session
        })
        .collect();
    let mut refused = Session::socket(&recorder.socket);
    let answer = refused.line();
    assert_eq!(answer["error"]["code"], -32004, "{answer}");
    // stdio, finding the recorder full, samples for itself (every 5 s).
    let mut standalone = Session::stdio(command(Some(runtime.path())).arg("stdio"));
    assert_eq!(standalone.hello().intervals.snapshot_ms, 5000);
    standalone.end();
    // One leaving makes room for another.
    sessions.pop().unwrap().end();
    let started = Instant::now();
    loop {
        // A refusal may come as a reset: the request it was sent went
        // unread.
        let mut next = UnixStream::connect(&recorder.socket).unwrap();
        let mut answer = String::new();
        let _ = next
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"hello\",\"params\":{\"versions\":[0]}}\n")
            .and_then(|()| BufReader::new(&next).read_line(&mut answer));
        if answer.contains("\"result\"") {
            break;
        }
        assert!(started.elapsed() < Duration::from_secs(10), "{answer}");
        std::thread::sleep(Duration::from_millis(50));
    }
    drop(sessions);
    recorder.stop();
}

#[test]
fn a_second_recorder_leaves_the_first_ones_socket_alone() {
    let runtime = TempDir::new().unwrap();
    let (first_state, second_state) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let first = Recorder::start(&runtime, Some(&first_state), &[]);
    let mut second = command(Some(runtime.path()))
        .args(["run", "--interval", "1", "--state-dir"])
        .arg(second_state.path())
        .stderr(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let mut said = BufReader::new(second.stderr.take().unwrap());
    let mut line = String::new();
    said.read_line(&mut line).unwrap();
    assert!(line.contains("another recorder listens"), "{line}");
    // It records on regardless.
    std::thread::sleep(Duration::from_millis(500));
    assert!(second.try_wait().unwrap().is_none());
    let _ = second.kill();
    let _ = second.wait();
    let mut session = Session::socket(&first.socket);
    assert_eq!(session.hello().intervals.snapshot_ms, 2000);
    session.end();
    first.stop();
}

#[test]
fn a_runtime_directory_others_may_enter_is_not_used() {
    let runtime = TempDir::new().unwrap();
    let dir = runtime.path().join("tm");
    std::fs::create_dir(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut recorder = command(Some(runtime.path()))
        .args(["run", "--interval", "1", "--no-store", "--jsonl"])
        .stderr(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let mut said = BufReader::new(recorder.stderr.take().unwrap());
    let mut line = String::new();
    said.read_line(&mut line).unwrap();
    assert!(line.contains("nobody else may enter"), "{line}");
    assert!(!dir.join("tmcore.sock").exists());
    let _ = recorder.kill();
    let _ = recorder.wait();
}

#[test]
fn stdio_masking_command_lines_is_not_passed_to_a_recorder_that_does_not() {
    let runtime = TempDir::new().unwrap();
    let recorder = Recorder::start(&runtime, None, &["--no-redact"]);
    let mut session = Session::socket(&recorder.socket);
    assert!(!session.hello().features.redacted);
    session.end();
    let mut masked = Session::stdio(command(Some(runtime.path())).arg("stdio"));
    let hello = masked.hello();
    assert!(hello.features.redacted);
    assert_eq!(
        hello.intervals.snapshot_ms, 5000,
        "stdio samples for itself"
    );
    masked.end();
    let mut unmasked = Session::stdio(command(Some(runtime.path())).args(["stdio", "--no-redact"]));
    assert_eq!(unmasked.hello().intervals.snapshot_ms, 2000);
    unmasked.end();
    recorder.stop();
}

/// Two readers at once for all clients, and a client that asks and does
/// not read its answer keeps one only until writing to it times out.
#[test]
fn clients_that_do_not_read_hold_up_the_readers_for_so_long_only() {
    let (runtime, state) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    // An answer of more than what a socket and two pipes hold.
    let mut recorded = snapshot();
    let at_ms = recorded.taken_at_ms - 3_600_000;
    recorded.taken_at_ms = at_ms;
    recorded.processes.truncate(1);
    recorded.processes[0].cmdline = vec!["x".repeat(500); 8];
    recorded.processes = vec![recorded.processes[0].clone(); 2000];
    {
        let mut store = Store::open(Config::new(state.path().join("history"))).unwrap();
        store.record(&mut recorded).unwrap();
        store.flush().unwrap();
    }
    let recorder = Recorder::start(&runtime, Some(&state), &[]);
    let mut third = Session::socket(&recorder.socket);
    third.hello();
    let mut idle = [0, 1].map(|_| {
        let mut session = Session::socket(&recorder.socket);
        session.hello();
        let ask = json!({"jsonrpc": "2.0", "id": 9, "method": "history.at",
                         "params": {"at_ms": at_ms + 1000}});
        session.send(&ask.to_string());
        // Its reader has begun, so it is not the one to be refused.
        assert!(!session.output.fill_buf().unwrap().is_empty());
        session
    });
    let events = json!({"since_ms": 0});
    assert_eq!(third.error_code("history.events", events.clone()), -32004);
    let started = Instant::now();
    loop {
        let (answer, _) = third.call("history.events", events.clone());
        if answer["error"].is_null() {
            break;
        }
        assert_eq!(answer["error"]["code"], -32004, "{answer}");
        // One wait of ten seconds, or two if part of a piece was taken.
        assert!(started.elapsed() < Duration::from_secs(25), "{answer}");
        std::thread::sleep(Duration::from_millis(100));
    }
    // What is left of the first one's answer is in its socket, and has no
    // end. The other may still be going on, and end well if it is read.
    let cut = idle.iter_mut().any(|session| {
        let mut left = Vec::new();
        let _ = session.output.read_to_end(&mut left);
        !left.is_empty() && !left.ends_with(b"\n")
    });
    assert!(cut);
    recorder.stop();
}
