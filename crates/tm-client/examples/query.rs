// SPDX-License-Identifier: GPL-3.0-or-later
//! Prints one snapshot as JSON, from the local recorder or from a host:
//!
//!   cargo run -p tm-client --example query -- [--host HOST] [--at SECONDS]
//!   cargo run -p tm-client --example query -- --hosts
//!
//! Without `--host`, asks the recorder on this machine. With `--at`, asks
//! its history about that time (seconds since the Unix epoch). `--hosts`
//! lists the hosts in `~/.ssh/config`.

use std::io::Write;
use std::process::ExitCode;

use tm_client::{Client, Target, ssh_config};

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let (mut host, mut at) = (None, None);
    let usage = || {
        eprintln!("usage: query [--host HOST] [--at SECONDS] | --hosts");
        ExitCode::from(2)
    };
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--host" => match args.next() {
                Some(name) => host = Some(name),
                None => return usage(),
            },
            "--at" => match args.next().and_then(|at| at.parse::<u64>().ok()) {
                Some(seconds) => at = Some(seconds),
                None => return usage(),
            },
            "--hosts" => {
                return match ssh_config::user_hosts() {
                    Ok(hosts) => {
                        hosts.iter().for_each(|host| println!("{host}"));
                        ExitCode::SUCCESS
                    }
                    Err(error) => fail(&error),
                };
            }
            _ => return usage(),
        }
    }
    let target = match host {
        Some(host) => Target::ssh(&host),
        None => Target::local().ok_or_else(|| {
            tm_client::Error::Invalid("XDG_RUNTIME_DIR is not set; no local recorder to ask".into())
        }),
    };
    let printed = target.and_then(|target| {
        let mut client = Client::connect(&target)?;
        let json = match at {
            Some(seconds) => {
                serde_json::to_string(&client.history_at(seconds.saturating_mul(1000))?)
            }
            None => {
                // The newest snapshot, waiting for the first if the server
                // has only just started.
                let wait = client.hello().limits.max_wait_ms.min(10_000);
                match client.live_snapshot(0, wait)? {
                    Some(numbered) => serde_json::to_string(&numbered.snapshot),
                    None => return Err(tm_client::Error::Invalid("no snapshot yet".into())),
                }
            }
        };
        let json = json.map_err(std::io::Error::other)?;
        writeln!(std::io::stdout(), "{json}")?;
        Ok(())
    });
    match printed {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => fail(&error),
    }
}

fn fail(error: &dyn std::fmt::Display) -> ExitCode {
    eprintln!("query: {error}");
    ExitCode::FAILURE
}
