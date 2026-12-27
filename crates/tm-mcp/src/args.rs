// SPDX-License-Identifier: GPL-3.0-or-later
//! The command line.

use lexopt::prelude::*;
use tm_client::hosts::Host;

pub const USAGE: &str = "\
Usage: tm-mcp [options]

Serves the Model Context Protocol on standard input and output, for an AI
client to start. It only reads. Secrets in command lines are masked, or as
$XDG_CONFIG_HOME/tm/redact says for \"mcp\".

The client can ask about this machine and the hosts in tm's own list
($XDG_CONFIG_HOME/tm/hosts), or only about those named here:
  --host <HOST>      A host as ssh is given it, or \"local\"; may be given
                     more than once

  -h, --help         Show this
  -V, --version      Show the version
";

#[derive(Debug, PartialEq, Eq)]
pub enum Command {
    Help,
    Version,
    /// With the hosts named, if any was.
    Serve(Vec<Host>),
}

pub fn parse(mut parser: lexopt::Parser) -> Result<Command, lexopt::Error> {
    let mut hosts: Vec<Host> = Vec::new();
    while let Some(arg) = parser.next()? {
        match arg {
            Short('h') | Long("help") => return Ok(Command::Help),
            Short('V') | Long("version") => return Ok(Command::Version),
            Long("host") => {
                let name = parser.value()?.string()?;
                let host = Host::named(&name, false).map_err(|error| error.to_string())?;
                if !hosts.contains(&host) {
                    hosts.push(host);
                }
            }
            _ => return Err(arg.unexpected()),
        }
    }
    Ok(Command::Serve(hosts))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(args: &[&str]) -> Result<Command, String> {
        parse(lexopt::Parser::from_args(args)).map_err(|error| error.to_string())
    }

    #[test]
    fn hosts_are_named_once_each_and_as_ssh_takes_them() {
        let web = Host::named("web", false).unwrap();
        assert_eq!(read(&[]), Ok(Command::Serve(vec![])));
        assert_eq!(
            read(&["--host", "web", "--host=local", "--host", "web"]),
            Ok(Command::Serve(vec![web, Host::Local]))
        );
        assert!(read(&["--host", "-oProxyCommand=x"]).is_err());
        assert!(read(&["web"]).is_err());
        assert_eq!(read(&["--host", "web", "-h"]), Ok(Command::Help));
    }
}
