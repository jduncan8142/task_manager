//! `tmcore`: collector, history store and JSON API.
//!
//! Phase 0: only prints the data model's JSON Schema. Collection, history and
//! the socket API arrive in later phases (see PLAN.md).

use std::io::{self, Write};
use std::process::ExitCode;

const USAGE: &str = "\
Usage: tmcore <command>

Commands:
  schema       Print the JSON Schema of the data model
  --version    Print version information
  --help       Print this help
";

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let result = match args.next().as_deref() {
        Some("schema") => print(&tm_schema::json_schema_string()),
        Some("--version" | "-V") => print(&format!(
            "tmcore {} (schema v{})",
            env!("CARGO_PKG_VERSION"),
            tm_schema::SCHEMA_VERSION
        )),
        Some("--help" | "-h") => print(USAGE.trim_end()),
        Some(other) => {
            eprintln!("tmcore: unknown command '{other}'\n\n{USAGE}");
            return ExitCode::from(2);
        }
        None => {
            eprint!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        // A closed pipe (`tmcore schema | head`) is not an error worth reporting.
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("tmcore: {e}");
            ExitCode::FAILURE
        }
    }
}

fn print(text: &str) -> io::Result<()> {
    let mut out = io::stdout().lock();
    writeln!(out, "{text}")
}
