// SPDX-License-Identifier: GPL-3.0-or-later
//! Runs the built `tmcore` binary and checks its command-line contract.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::process::{Command, Output};

fn tmcore<S: AsRef<OsStr>>(args: &[S]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_tmcore"))
        .args(args)
        .output()
        .expect("tmcore runs")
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
fn unknown_command_is_a_usage_error() {
    assert_usage_error(&tmcore(&["frobnicate"]), "unknown command \"frobnicate\"");
}

#[test]
fn no_command_is_a_usage_error() {
    assert_usage_error(&tmcore::<&str>(&[]), "missing command");
}

#[test]
fn extra_arguments_are_a_usage_error() {
    assert_usage_error(&tmcore(&["schema", "extra"]), "schema takes no arguments");
    assert_usage_error(&tmcore(&["schema", "--help"]), "schema takes no arguments");
}

#[test]
fn non_utf8_arguments_are_a_usage_error_not_a_panic() {
    let output = tmcore(&[OsStr::from_bytes(b"\xff\xfe")]);

    assert_usage_error(&output, "arguments must be valid UTF-8");
}

#[test]
fn control_characters_in_an_unknown_command_are_escaped() {
    let output = tmcore(&["\u{1b}[31mred"]);

    assert_usage_error(&output, "unknown command");
    assert!(!stderr(&output).contains('\u{1b}'));
}
