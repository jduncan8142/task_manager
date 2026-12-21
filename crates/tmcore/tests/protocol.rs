// SPDX-License-Identifier: GPL-3.0-or-later
//! Speaks the protocol to `tmcore stdio` (docs/protocol.md).

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tempfile::TempDir;
use tm_schema::protocol::{Hello, HostNotice, HostSamples, NumberedSnapshot, SnapshotNotice};
use tm_schema::{Event, HistoryPoint, Snapshot};
use tm_store::{Config, Store};

struct Session {
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    next_id: u64,
}

impl Session {
    fn start(state: &TempDir) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_tmcore"))
            .args(["stdio", "--interval", "1", "--state-dir"])
            .arg(state.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        let input = child.stdin.take().unwrap();
        let output = BufReader::new(child.stdout.take().unwrap());
        Self {
            child,
            input,
            output,
            next_id: 1,
        }
    }

    fn send(&mut self, line: &str) {
        self.input.write_all(line.as_bytes()).unwrap();
        self.input.write_all(b"\n").unwrap();
        self.input.flush().unwrap();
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
        drop(self.input);
        let started = Instant::now();
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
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
    let output = Command::new(env!("CARGO_BIN_EXE_tmcore"))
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
    let output = Command::new(env!("CARGO_BIN_EXE_tmcore"))
        .args(["--as-reader", "query"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    let state = TempDir::new().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_tmcore"))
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
