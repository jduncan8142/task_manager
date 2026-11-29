// SPDX-License-Identifier: GPL-3.0-or-later
//! `tmcore`: collector, history store and JSON API.
//!
//! So far it samples the local machine and prints snapshots. History and the
//! socket API arrive in later phases (see PLAN.md).

mod cli;

use std::io::{self, Write};
use std::process::ExitCode;
use std::thread;
use std::time::{Instant, SystemTime};

use tm_collect::{HostFacts, LocalFs, Options, Sampler};
use tm_schema::{Mode, Snapshot};

use cli::{Command, QueryArgs, RunArgs};

fn main() -> ExitCode {
    let command = match cli::parse(lexopt::Parser::from_env()) {
        Ok(command) => command,
        Err(error) => return usage_error(&error.to_string()),
    };
    let result = match command {
        Command::Help => print_line(cli::USAGE.trim_end()),
        Command::Version => print_line(&format!(
            "tmcore {} (schema v{})",
            env!("CARGO_PKG_VERSION"),
            tm_schema::SCHEMA_VERSION
        )),
        Command::Schema => print_line(&tm_schema::json_schema_string()),
        Command::Query(args) => query(&args),
        Command::Run(args) => run(&args),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        // A closed pipe (`tmcore run --jsonl | head`) is how a reader says
        // it has seen enough.
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => ExitCode::SUCCESS,
        Err(error) => {
            let _ = writeln!(io::stderr(), "tmcore: {}", printable(&error.to_string()));
            ExitCode::FAILURE
        }
    }
}

/// Takes the two readings a snapshot needs and prints it.
fn query(args: &QueryArgs) -> io::Result<()> {
    let mut probe = Probe::new(args.redact);
    probe.sample()?;
    thread::sleep(args.interval);
    let snapshot = probe
        .sample()?
        .ok_or_else(|| io::Error::other("the second reading produced no snapshot"))?;
    let json = if args.pretty {
        serde_json::to_string_pretty(&snapshot)
    } else {
        serde_json::to_string(&snapshot)
    };
    print_line(&terminal_safe(json.map_err(io::Error::other)?))
}

/// Prints a snapshot per interval until the reader goes away or sampling
/// fails.
fn run(args: &RunArgs) -> io::Result<()> {
    let mut probe = Probe::new(args.redact);
    let mut due = Instant::now();
    loop {
        if let Some(snapshot) = probe.sample()? {
            let json = serde_json::to_string(&snapshot).map_err(io::Error::other)?;
            let mut line = terminal_safe(json);
            line.push('\n');
            let mut out = io::stdout().lock();
            out.write_all(line.as_bytes())?;
            out.flush()?;
        }
        due += args.interval;
        match due.checked_duration_since(Instant::now()) {
            Some(wait) => thread::sleep(wait),
            // Sampling overran the interval: carry on from now rather than
            // firing a burst to catch up.
            None => due = Instant::now(),
        }
    }
}

/// A sampler bound to this machine and its clocks.
struct Probe {
    sampler: Sampler,
    source: LocalFs,
    started: Instant,
}

impl Probe {
    fn new(redact: bool) -> Self {
        let facts = HostFacts {
            clock_ticks_per_s: rustix::param::clock_ticks_per_second(),
            page_size: rustix::param::page_size() as u64,
            arch: rustix::system::uname()
                .machine()
                .to_string_lossy()
                .into_owned(),
            mode: if rustix::process::geteuid().is_root() {
                Mode::System
            } else {
                Mode::User
            },
        };
        let options = Options {
            redact,
            ..Options::default()
        };
        Self {
            sampler: Sampler::new(facts, options),
            source: LocalFs::new(),
            started: Instant::now(),
        }
    }

    fn sample(&mut self) -> io::Result<Option<Snapshot>> {
        let wall_ms = SystemTime::UNIX_EPOCH.elapsed().map_or(0, |since| {
            u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
        });
        self.sampler
            .sample(&self.source, wall_ms, self.started.elapsed())
            .map_err(io::Error::other)
    }
}

fn print_line(text: &str) -> io::Result<()> {
    let mut out = io::stdout().lock();
    writeln!(out, "{text}")
}

/// Whether a character can change what a terminal shows beyond its own
/// place: the C1 controls and DEL, and the characters that reorder or hide
/// text. (serde_json already escapes the C0 controls.)
fn steers_terminal(c: char) -> bool {
    matches!(
        c,
        '\u{7f}'..='\u{9f}'
            | '\u{61c}'
            | '\u{200b}'..='\u{200f}'
            | '\u{2028}'..='\u{202e}'
            | '\u{2060}'..='\u{2069}'
            | '\u{feff}'
    )
}

/// Rewrites such characters in serialized JSON as `\uXXXX` escapes. Process
/// names and command lines are chosen by whoever runs the process, and the
/// output is often read in a terminal. The JSON means the same: outside
/// strings it is ASCII, so these only occur inside them, where the escape
/// is the same character.
fn terminal_safe(json: String) -> String {
    if !json.contains(steers_terminal) {
        return json;
    }
    let mut safe = String::with_capacity(json.len() + 16);
    for c in json.chars() {
        if steers_terminal(c) {
            // All of them are in the basic plane: one escape each.
            safe.push_str(&format!("\\u{:04x}", u32::from(c)));
        } else {
            safe.push(c);
        }
    }
    safe
}

/// Reports a command-line mistake. Exit status 2, like most Unix tools.
fn usage_error(message: &str) -> ExitCode {
    // stderr may be closed; there is nowhere left to report that.
    let _ = writeln!(
        io::stderr(),
        "tmcore: {}\n\n{}",
        printable(message),
        cli::USAGE
    );
    ExitCode::from(2)
}

/// Escapes control characters, so that text echoed from the command line or
/// the system cannot drive the terminal.
fn printable(text: &str) -> String {
    text.chars()
        .flat_map(|c| {
            let escaped = c.is_control().then(|| c.escape_default());
            escaped
                .into_iter()
                .flatten()
                .chain((!c.is_control()).then_some(c))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_steering_characters_are_escaped_in_json() {
        let name = "a\u{9b}31mb\u{202e}c\u{7f}d\u{2066}e\u{feff}f é 名";
        let json = serde_json::to_string(name).unwrap();

        let safe = terminal_safe(json);

        assert_eq!(safe, r#""a\u009b31mb\u202ec\u007fd\u2066e\ufefff é 名""#);
        // It is the same string to a JSON reader.
        assert_eq!(serde_json::from_str::<String>(&safe).unwrap(), name);
    }

    #[test]
    fn ordinary_json_is_left_alone() {
        let json = r#"{"name":"bash","cmdline":["bash","-c","echo \u001b[31m é"]}"#;

        assert_eq!(terminal_safe(json.to_owned()), json);
    }
}
