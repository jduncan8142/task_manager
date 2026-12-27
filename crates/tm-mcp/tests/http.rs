// SPDX-License-Identifier: GPL-3.0-or-later
//! The program itself over HTTP, asked as a client or an intruder would.

use std::fs::Permissions;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Child, ChildStderr, Command, Stdio};
use std::time::{Duration, Instant};

use tempfile::TempDir;

const TOKEN: &str = "0123456789abcdef0123456789abcdef";

/// A server with an `ssh` that never answers, killed when dropped.
struct Server {
    child: Child,
    log: BufReader<ChildStderr>,
    at: String,
    _dir: TempDir,
}

fn command(dir: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_tm-mcp"));
    command.env("XDG_CONFIG_HOME", dir).env("PATH", dir);
    command.args(["--http", "0", "--public-name", "tm.example.com"]);
    command.stderr(Stdio::piped());
    command
}

fn write(path: &Path, text: &str, mode: u32) {
    std::fs::write(path, text).unwrap();
    std::fs::set_permissions(path, Permissions::from_mode(mode)).unwrap();
}

/// Makes a program of `text`. It is written by another process: a file that
/// this one has open for writing may be open in a child of another test's
/// too, for a moment, and cannot be run then.
fn program(path: &Path, text: &str) {
    let write = r#"printf %s "$2" > "$1" && chmod 700 "$1""#;
    let mut sh = Command::new("sh");
    sh.args(["-c", write, "sh"]).arg(path).arg(text);
    assert!(sh.status().unwrap().success());
}

impl Server {
    fn start() -> Self {
        let dir = TempDir::new().unwrap();
        std::fs::create_dir(dir.path().join("tm")).unwrap();
        write(&dir.path().join("tm/mcp-token"), TOKEN, 0o600);
        std::fs::write(dir.path().join("tm/hosts"), "hang\n").unwrap();
        program(&dir.path().join("ssh"), "#!/bin/sh\nexec /bin/sleep 600\n");
        let mut child = command(dir.path()).spawn().unwrap();
        let mut log = BufReader::new(child.stderr.take().unwrap());
        let mut line = String::new();
        log.read_line(&mut line).unwrap();
        assert!(line.contains("built-in rules"), "{line}");
        line.clear();
        log.read_line(&mut line).unwrap();
        let at = line.trim().strip_prefix("tm-mcp: serving http://");
        let at = at.and_then(|at| at.strip_suffix("/mcp")).expect(&line);
        Self {
            at: at.to_owned(),
            child,
            log,
            _dir: dir,
        }
    }

    fn send(&self, head: &[&str], body: &str) -> TcpStream {
        let mut stream = TcpStream::connect(&self.at).unwrap();
        let wait = Some(Duration::from_secs(30));
        stream.set_read_timeout(wait).unwrap();
        let length = body.len();
        let head = head.join("\r\n");
        let usual = "Content-Type: application/json\r\n\
                     Accept: application/json, text/event-stream";
        write!(
            stream,
            "{head}\r\n{usual}\r\nContent-Length: {length}\r\n\r\n{body}"
        )
        .unwrap();
        stream
    }

    /// The status and the rest of the answer.
    fn ask(&self, head: &[&str], body: &str) -> (u16, String) {
        let mut answer = String::new();
        self.send(head, body).read_to_string(&mut answer).unwrap();
        (answer[9..12].parse().unwrap(), answer)
    }

    fn said(&mut self) -> String {
        let mut line = String::new();
        self.log.read_line(&mut line).unwrap();
        line
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn call(tool: &str, arguments: &str) -> String {
    format!(
        r#"{{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{{"name":"{tool}","arguments":{arguments}}}}}"#
    )
}

const POST: &str = "POST /mcp HTTP/1.1";
const HOST: &str = "Host: 127.0.0.1";
const KEY: &str = "Authorization: Bearer 0123456789abcdef0123456789abcdef";

#[test]
fn only_a_request_with_the_token_and_from_no_web_page_is_answered() {
    let server = Server::start();
    let hosts = call("list_hosts", "{}");
    for host in [HOST, "Host: localhost:9", "Host: tm.example.com"] {
        let (status, answer) = server.ask(&[POST, host, KEY], &hosts);
        assert_eq!(status, 200, "{answer}");
        assert!(answer.contains(r#""hosts":["local","hang"]"#), "{answer}");
    }
    let page = "Origin: https://tm.example.com";
    for (expected, head) in [
        (401, &[POST, HOST][..]),
        (401, &[POST, HOST, "Authorization: Bearer x"]),
        (401, &[POST, HOST, KEY, KEY]),
        // The token is asked for before anything is told.
        (401, &["GET / HTTP/1.1", HOST]),
        (403, &[POST, HOST, KEY, page]),
        (403, &[POST, HOST, KEY, "Origin: null"]),
        (403, &[POST, "Host: evil.example", KEY]),
        (400, &[POST, HOST, "Host: evil.example", KEY]),
        (400, &["POST http://evil.example/mcp HTTP/1.1", HOST, KEY]),
        (404, &["POST / HTTP/1.1", HOST, KEY]),
        (405, &["GET /mcp HTTP/1.1", HOST, KEY]),
    ] {
        let (status, answer) = server.ask(head, &hosts);
        assert_eq!(status, expected, "{head:?}: {answer}");
        assert!(!answer.contains("hang"), "{head:?}: {answer}");
    }
    let (status, _) = server.ask(&[POST, HOST, KEY], &" ".repeat(20_000));
    assert_eq!(status, 413);
    // An old client begins with this, and is given no session to keep.
    let hello = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"a","version":"1"}}}"#;
    let (status, answer) = server.ask(&[POST, HOST, KEY], hello);
    assert_eq!(status, 200, "{answer}");
    assert!(
        !answer.to_lowercase().contains("mcp-session-id"),
        "{answer}"
    );
}

#[test]
fn calls_are_logged_and_end_when_the_client_leaves() {
    let mut server = Server::start();
    let hosts = call("list_hosts", "{}");
    server.ask(&[POST, HOST, KEY], &hosts);
    let line = server.said();
    assert!(
        line.starts_with("tm-mcp: list_hosts {} answered after 0."),
        "{line}"
    );
    let odd = r#"{"host":"a\u001b[2J\u202e"}"#;
    server.ask(&[POST, HOST, KEY], &call("overview", odd));
    let line = server.said();
    assert!(line.contains("ended in an error"), "{line}");
    assert!(!line.contains(['\u{1b}', '\u{202e}']), "{line:?}");

    // As many as may be asked at once of one host, and then they leave.
    let asked = Instant::now();
    let hang = call("overview", r#"{"host":"hang"}"#);
    let mut calls: Vec<TcpStream> = Vec::new();
    calls.extend((0..2).map(|_| server.send(&[POST, HOST, KEY], &hang)));
    std::thread::sleep(Duration::from_millis(500));
    drop(calls);
    for _ in 0..2 {
        let line = server.said();
        assert!(
            line.contains(r#"{"host":"hang"} cancelled after"#),
            "{line}"
        );
    }
    assert!(asked.elapsed() < Duration::from_secs(20));

    server.ask(&[POST, HOST], &hosts);
    let line = server.said();
    assert!(
        line.contains("refused a request without the token"),
        "{line}"
    );
}

#[test]
fn nothing_is_served_without_a_token_of_ones_own() {
    let dir = TempDir::new().unwrap();
    std::fs::create_dir(dir.path().join("tm")).unwrap();
    let path = dir.path().join("tm/mcp-token");
    let refused = || {
        let output = command(dir.path()).output().unwrap();
        assert_eq!(output.status.code(), Some(3));
        String::from_utf8(output.stderr).unwrap()
    };
    assert!(refused().contains("nothing is served over HTTP without a token"));
    write(&path, TOKEN, 0o644);
    assert!(refused().contains("chmod 600"));
    std::fs::remove_file(&path).unwrap();
    std::os::unix::fs::symlink("/dev/null", &path).unwrap();
    assert!(refused().contains("not a file"));
    std::fs::remove_file(&path).unwrap();
    write(&path, "short", 0o600);
    assert!(refused().contains("32 to 4096 characters"));
}
