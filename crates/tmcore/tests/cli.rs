// SPDX-License-Identifier: GPL-3.0-or-later
//! Runs the built `tmcore` binary and checks its command-line contract.

use std::ffi::OsStr;
use std::io::{BufRead, BufReader};
use std::os::unix::ffi::OsStrExt;
use std::process::{Command, Output, Stdio};

use tm_schema::Snapshot;

fn command() -> Command {
    Command::new(env!("CARGO_BIN_EXE_tmcore"))
}

fn tmcore<S: AsRef<OsStr>>(args: &[S]) -> Output {
    command().args(args).output().expect("tmcore runs")
}

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).unwrap()
}

fn stderr(output: &Output) -> String {
    String::from_utf8(output.stderr.clone()).unwrap()
}

/// A usage error: exit status 2, nothing on stdout, usage on stderr.
fn assert_usage_error(output: &Output, message: &str) {
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    let stderr = stderr(output);
    assert!(stderr.contains(message), "{stderr}");
    assert!(stderr.contains("Usage: tmcore"), "{stderr}");
}

#[test]
fn schema_prints_the_snapshot_json_schema() {
    let output = tmcore(&["schema"]);

    assert!(output.status.success());
    let schema: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(schema["title"], "Snapshot");
    assert!(schema["properties"]["processes"].is_object());
}

#[test]
fn version_reports_binary_and_schema_version() {
    let output = tmcore(&["--version"]);

    assert!(output.status.success());
    let expected = format!(
        "tmcore {} (schema v{})\n",
        env!("CARGO_PKG_VERSION"),
        tm_schema::SCHEMA_VERSION
    );
    assert_eq!(stdout(&output), expected);
}

#[test]
fn help_prints_usage_on_stdout() {
    let output = tmcore(&["--help"]);

    assert!(output.status.success());
    assert!(stdout(&output).starts_with("Usage: tmcore"));
    assert!(output.stderr.is_empty());
}

#[test]
fn command_line_mistakes_are_usage_errors() {
    assert_usage_error(&tmcore::<&str>(&[]), "missing command");
    assert_usage_error(&tmcore(&["frobnicate"]), "unknown command \"frobnicate\"");
    assert_usage_error(&tmcore(&["schema", "extra"]), "unexpected argument");
    assert_usage_error(&tmcore(&["query", "--bogus"]), "invalid option '--bogus'");
    assert_usage_error(
        &tmcore(&["query", "--interval-ms", "1"]),
        "between 50 and 60000",
    );
    assert_usage_error(&tmcore(&["run"]), "--jsonl");
}

#[test]
fn non_utf8_arguments_are_a_usage_error_not_a_panic() {
    let output = tmcore(&[OsStr::from_bytes(b"\xff\xfe")]);

    assert_usage_error(&output, "unknown command");
}

#[test]
fn control_characters_in_echoed_input_are_escaped() {
    for args in [&["\u{1b}[31mred"][..], &["query", "--\u{1b}[31mred"]] {
        let output = tmcore(args);

        assert_eq!(output.status.code(), Some(2));
        assert!(!stderr(&output).contains('\u{1b}'), "{}", stderr(&output));
    }
}

#[test]
fn query_prints_a_snapshot_that_includes_itself() {
    let child = command()
        .args(["query", "--interval-ms", "100"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let pid = child.id();
    let output = child.wait_with_output().unwrap();

    assert!(output.status.success());
    let text = stdout(&output);
    assert_eq!(text.lines().count(), 1, "compact output is one line");
    let snapshot: Snapshot = serde_json::from_str(&text).unwrap();
    assert_eq!(snapshot.schema_version, tm_schema::SCHEMA_VERSION);
    assert!(snapshot.interval_ms >= 100);
    let me = snapshot
        .processes
        .iter()
        .find(|process| process.pid == pid)
        .expect("tmcore sees itself");
    assert_eq!(me.name, "tmcore");
    assert_eq!(me.cmdline[1..], ["query", "--interval-ms", "100"]);
    assert!(me.cmdline_redacted);
}

#[test]
fn query_pretty_prints_on_request() {
    let output = tmcore(&["query", "--pretty", "--interval-ms", "50"]);

    assert!(output.status.success());
    let text = stdout(&output);
    assert!(text.lines().count() > 20);
    serde_json::from_str::<Snapshot>(&text).unwrap();
}

#[test]
fn run_streams_one_snapshot_per_line_until_the_reader_leaves() {
    let mut child = command()
        .args(["run", "--jsonl", "--interval", "1"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();

    let first: Snapshot = serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap();
    let second: Snapshot = serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap();
    // Dropping the pipe is how a reader stops the stream.
    drop(lines);
    let status = child.wait().unwrap();

    assert!(second.taken_at_ms > first.taken_at_ms);
    assert!(
        (900..=1500).contains(&second.interval_ms),
        "{}",
        second.interval_ms
    );
    assert!(status.success(), "a closed pipe is a clean exit: {status}");
}
