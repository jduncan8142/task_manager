// SPDX-License-Identifier: GPL-3.0-or-later
//! The `tm` program, as a library so that tests run it in their own
//! process.
//!
//! Everything it shows comes from a monitored host and is untrusted: text
//! is escaped where it is put into a table or on the screen of the live
//! view ([`format::clean`]) or into a JSON answer
//! ([`tm_schema::text::TerminalSafe`]), and nowhere is it printed without
//! either.

pub mod args;
mod commands;
mod diagnosis;
pub mod format;
mod table;
pub mod tui;
pub mod users;
pub mod view;

use std::ffi::OsString;
use std::io::{self, Write};
use std::path::PathBuf;

pub use tm_client::clock;
use tm_client::rules::Settings;
use tm_client::session::Ways;
use tm_schema::text::printable;

use clock::Clock;

/// What the program finds on the machine it runs on.
#[derive(Debug, Clone)]
pub struct Setup {
    pub ways: Ways,
    /// tm's own list of hosts, whether or not the file is there.
    pub hosts: Option<PathBuf>,
    /// `~/.ssh/config`, the same.
    pub ssh_config: Option<PathBuf>,
    /// The user's rules for masking, the same.
    pub redact: Option<PathBuf>,
    pub clock: Clock,
}

impl Setup {
    pub fn of_this_user() -> Self {
        let env = |name: &str| std::env::var_os(name);
        Self {
            ways: Ways::find(env),
            hosts: tm_client::hosts::list_path(env),
            ssh_config: env("HOME").map(|home| PathBuf::from(home).join(".ssh").join("config")),
            redact: Settings::path(env),
            clock: Clock::local(),
        }
    }
}

/// What the output goes to.
#[derive(Debug, Clone, Default)]
pub struct Terminal {
    /// Its width, if it is one: lines are cut to it.
    pub width: Option<usize>,
    pub color: bool,
    /// Whether the live view can be shown: both ends of the process are
    /// this terminal.
    pub interactive: bool,
}

/// Runs `tm` with `args` (without the program's name) and returns its
/// exit status: 0, 1 if a host could not be asked or something failed, 2
/// for a mistake on the command line.
pub fn run(
    args: impl IntoIterator<Item = OsString>,
    setup: &Setup,
    terminal: &Terminal,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> u8 {
    let command = match args::parse(lexopt::Parser::from_args(args), &setup.clock) {
        Ok(command) => command,
        Err(error) => {
            // stderr may be closed; there is nowhere left to report that.
            let _ = writeln!(err, "tm: {}\n", printable(&error.to_string()));
            let _ = write!(err, "{}", args::USAGE);
            return 2;
        }
    };
    let done = commands::run(command, setup, terminal, out, err).and_then(|asked_all| {
        out.flush()?;
        Ok(asked_all)
    });
    match done {
        Ok(true) => 0,
        Ok(false) => 1,
        // A closed pipe (`tm ps | head`) is how a reader says it has seen
        // enough.
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => 0,
        Err(error) => {
            let _ = writeln!(err, "tm: {}", printable(&error.to_string()));
            1
        }
    }
}
