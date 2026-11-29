// SPDX-License-Identifier: GPL-3.0-or-later
//! `tmcore`: collector, history store and JSON API.
//!
//! Phase 0: only prints the data model's JSON Schema. Collection, history and
//! the socket API arrive in later phases (see PLAN.md).

use std::ffi::OsString;
use std::io::{self, Write};
use std::process::ExitCode;

const USAGE: &str = "\
Usage: tmcore <command>
       tmcore [option]

Commands:
  schema           Print the JSON Schema of the data model

Options:
  -V, --version    Print version information
  -h, --help       Print this help
";

fn main() -> ExitCode {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let args: Option<Vec<&str>> = args.iter().map(|arg| arg.to_str()).collect();
    let result = match args.as_deref() {
        None => return usage_error("arguments must be valid UTF-8"),
        Some([]) => return usage_error("missing command"),
        Some(["schema"]) => print(&tm_schema::json_schema_string()),
        Some(["--version" | "-V"]) => print(&format!(
            "tmcore {} (schema v{})",
            env!("CARGO_PKG_VERSION"),
            tm_schema::SCHEMA_VERSION
        )),
        Some(["--help" | "-h"]) => print(USAGE.trim_end()),
        Some(
            [
                known @ ("schema" | "--version" | "-V" | "--help" | "-h"),
                ..,
            ],
        ) => {
            return usage_error(&format!("{known} takes no arguments"));
        }
        // Debug formatting escapes control characters in the echoed text.
        Some([other, ..]) => return usage_error(&format!("unknown command {other:?}")),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        // A closed pipe (`tmcore schema | head`) is not an error worth reporting.
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => ExitCode::SUCCESS,
        Err(e) => {
            let _ = writeln!(io::stderr(), "tmcore: {e}");
            ExitCode::FAILURE
        }
    }
}

fn print(text: &str) -> io::Result<()> {
    let mut out = io::stdout().lock();
    writeln!(out, "{text}")
}

/// Reports a command-line mistake. Exit status 2, like most Unix tools.
fn usage_error(message: &str) -> ExitCode {
    // stderr may be closed; there is nowhere left to report that.
    let _ = writeln!(io::stderr(), "tmcore: {message}\n\n{USAGE}");
    ExitCode::from(2)
}
