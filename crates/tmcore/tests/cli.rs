//! Runs the built `tmcore` binary and checks its command-line contract.

use std::process::{Command, Output};

fn tmcore(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_tmcore"))
        .args(args)
        .output()
        .expect("tmcore runs")
}

#[test]
fn schema_prints_the_snapshot_json_schema() {
    let output = tmcore(&["schema"]);

    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.trim_start().starts_with('{'));
    assert!(stdout.contains("\"title\": \"Snapshot\""));
}

#[test]
fn version_reports_binary_and_schema_version() {
    let output = tmcore(&["--version"]);

    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.starts_with("tmcore "));
    assert!(stdout.contains("schema v"));
}

#[test]
fn unknown_command_fails_with_usage_on_stderr() {
    let output = tmcore(&["frobnicate"]);

    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("unknown command 'frobnicate'"));
    assert!(stderr.contains("Usage: tmcore"));
}

#[test]
fn no_command_fails_with_usage_on_stderr() {
    let output = tmcore(&[]);

    assert_eq!(output.status.code(), Some(2));
    assert!(
        String::from_utf8(output.stderr)
            .unwrap()
            .contains("Usage: tmcore")
    );
}
