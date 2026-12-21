// SPDX-License-Identifier: GPL-3.0-or-later
//! Prints one snapshot as JSON, from the local recorder or from a host:
//!
//!   cargo run -p tm-client --example query -- [--host HOST [--agentless]] [--at SECONDS]
//!   cargo run -p tm-client --example query -- --hosts
//!
//! Without `--host`, asks the recorder on this machine. With `--host`,
//! asks `tmcore stdio` on the host, and if that cannot be reached (tmcore
//! is not installed there), the agentless probe; `--agentless` goes to the
//! probe at once. With `--at`, asks the history about that time (seconds
//! since the Unix epoch). `--hosts` lists the hosts in `~/.ssh/config`.

use std::io::Write;
use std::process::ExitCode;

use std::path::Path;

use tm_client::{Client, Target, probe, ssh_config};

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let (mut host, mut at, mut agentless) = (None, None, false);
    let usage = || {
        eprintln!("usage: query [--host HOST [--agentless]] [--at SECONDS] | --hosts");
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
            "--agentless" => agentless = true,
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
    if agentless || (host.is_some() && at.is_none()) {
        // Live, from a host: tmcore there first, then the probe.
        let host = match host {
            Some(host) if at.is_none() => host,
            _ => return usage(),
        };
        let snapshot = if agentless {
            probe::snapshot(&host, Path::new("ssh"))
        } else {
            live(&Target::Ssh(host.clone())).or_else(|error| {
                eprintln!("query: tmcore on {host}: {error}; trying the agentless probe");
                probe::snapshot(&host, Path::new("ssh"))
            })
        };
        return match snapshot.and_then(|snapshot| {
            let json = serde_json::to_string(&snapshot).map_err(std::io::Error::other)?;
            writeln!(std::io::stdout(), "{json}")?;
            Ok(())
        }) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => fail(&error),
        };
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

/// The newest snapshot from tmcore at `target`, waiting for the first if
/// it has only just started.
fn live(target: &Target) -> Result<tm_schema::Snapshot, tm_client::Error> {
    let mut client = Client::connect(target)?;
    let wait = client.hello().limits.max_wait_ms.min(10_000);
    match client.live_snapshot(0, wait)? {
        Some(numbered) => Ok(numbered.snapshot),
        None => Err(tm_client::Error::Invalid("no snapshot yet".into())),
    }
}
