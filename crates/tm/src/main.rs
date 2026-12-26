// SPDX-License-Identifier: GPL-3.0-or-later
//! `tm`: what a machine is doing, in a terminal.

use std::io::{self, IsTerminal};
use std::process::ExitCode;

use tm::{Setup, Terminal};

fn main() -> ExitCode {
    let out = io::stdout();
    let terminal = Terminal {
        width: out
            .is_terminal()
            .then(|| rustix::termios::tcgetwinsize(&out).ok())
            .flatten()
            .map(|size| usize::from(size.ws_col))
            .filter(|width| *width > 0),
        interactive: out.is_terminal() && io::stdin().is_terminal(),
        color: out.is_terminal() && std::env::var_os("NO_COLOR").is_none_or(|no| no.is_empty()),
    };
    let status = tm::run(
        std::env::args_os().skip(1),
        &Setup::of_this_user(),
        &terminal,
        &mut io::BufWriter::new(out.lock()),
        &mut io::stderr(),
    );
    ExitCode::from(status)
}
