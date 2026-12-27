// SPDX-License-Identifier: GPL-3.0-or-later
//! `tm-mcp` on standard input and output.

use std::process::ExitCode;

use rmcp::transport::io::stdio_pipes;
use tm_client::clock::Clock;
use tm_client::hosts::Host;
use tm_client::rules::Settings;
use tm_client::session::Ways;
use tm_mcp::args::{self, Command};
use tm_mcp::{Reachable, Setup};
use tm_schema::text::printable;

fn main() -> ExitCode {
    let hosts = match args::parse(lexopt::Parser::from_env()) {
        Ok(Command::Help) => {
            print!("{}", args::USAGE);
            return ExitCode::SUCCESS;
        }
        Ok(Command::Version) => {
            println!("tm-mcp {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        Ok(Command::Serve(hosts)) => hosts,
        Err(error) => {
            eprintln!("tm-mcp: {}\n", printable(&error.to_string()));
            eprint!("{}", args::USAGE);
            return ExitCode::from(2);
        }
    };
    let setup = match setup(hosts) {
        Ok(setup) => setup,
        Err(error) => {
            eprintln!("tm-mcp: {}", printable(&error));
            return ExitCode::FAILURE;
        }
    };
    let served = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .map_err(|error| error.to_string())
        .and_then(|runtime| {
            let served = runtime.block_on(async {
                let (input, output) = stdio_pipes();
                tm_mcp::serve(setup, input, output).await
            });
            // The client is gone: no host is waited for any longer.
            runtime.shutdown_background();
            served
        });
    match served {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            // stdout is the client's.
            eprintln!("tm-mcp: {}", printable(&error));
            ExitCode::FAILURE
        }
    }
}

/// What there is for this user, to serve `hosts` or, if none was named,
/// those of tm's list.
fn setup(hosts: Vec<Host>) -> Result<Setup, String> {
    let env = |name: &str| std::env::var_os(name);
    let list = tm_client::hosts::list_path(env);
    let hosts = if hosts.is_empty() {
        Reachable::Listed(list)
    } else {
        Reachable::only(hosts, list.as_deref()).map_err(|error| error.to_string())?
    };
    let settings = Settings::read(Settings::path(env).as_deref());
    Ok(Setup {
        ways: Ways::find(env),
        hosts,
        masking: settings.map_err(|error| error.to_string())?.mcp(),
        clock: Clock::local(),
    })
}
