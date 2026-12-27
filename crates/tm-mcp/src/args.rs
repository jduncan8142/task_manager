// SPDX-License-Identifier: GPL-3.0-or-later
//! The command line.

use std::path::PathBuf;

use lexopt::prelude::*;
use tm_client::hosts::Host;

pub const USAGE: &str = "\
Usage: tm-mcp [options]

Serves the Model Context Protocol on standard input and output, for an AI
client to start. It only reads. Secrets in command lines are masked, or as
$XDG_CONFIG_HOME/tm/redact says for \"mcp\", or for \"mcp-http\".

The client can ask about this machine and the hosts in tm's own list
($XDG_CONFIG_HOME/tm/hosts), or only about those named here:
  --host <HOST>      A host as ssh is given it, or \"local\"; may be given
                     more than once

Over HTTP instead, for clients that cannot start it (see the README first):
  --http <PORT>      Serve http://127.0.0.1:PORT/mcp to whoever has the
                     token, which is required, and log each call on stderr
  --token-file <FILE>
                     Where the token is, readable by you alone (default
                     $XDG_CONFIG_HOME/tm/mcp-token)
  --public-name <NAME>
                     The host name that a proxy in front passes on; may be
                     given more than once

  -h, --help         Show this
  -V, --version      Show the version
";

#[derive(Debug, PartialEq, Eq)]
pub enum Command {
    Help,
    Version,
    /// With the hosts named, if any was.
    Serve(Vec<Host>, Option<Http>),
}

/// How to serve HTTP.
#[derive(Debug, PartialEq, Eq)]
pub struct Http {
    pub port: u16,
    pub token_file: Option<PathBuf>,
    pub names: Vec<String>,
}

pub fn parse(mut parser: lexopt::Parser) -> Result<Command, lexopt::Error> {
    let mut hosts: Vec<Host> = Vec::new();
    let (mut port, mut token_file, mut names) = (None, None, Vec::new());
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
            Long("http") => port = Some(parser.value()?.parse()?),
            Long("token-file") => token_file = Some(PathBuf::from(parser.value()?)),
            Long("public-name") => names.push(public_name(parser.value()?.string()?)?),
            _ => return Err(arg.unexpected()),
        }
    }
    let http = match port {
        Some(port) => Some(Http {
            port,
            token_file,
            names,
        }),
        None if token_file.is_some() || !names.is_empty() => {
            return Err("--token-file and --public-name go with --http".into());
        }
        None => None,
    };
    Ok(Command::Serve(hosts, http))
}

/// A host's name, and not a URL: what would match nothing is a mistake.
/// Without a port, since a request leaves the usual one out. It is taken
/// with any.
fn public_name(name: String) -> Result<String, lexopt::Error> {
    let of_name = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '.');
    if name.is_empty() || !name.chars().all(of_name) {
        return Err("--public-name is a host's name alone, such as tm.example.com".into());
    }
    Ok(name)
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
        assert_eq!(read(&[]), Ok(Command::Serve(vec![], None)));
        assert_eq!(
            read(&["--host", "web", "--host=local", "--host", "web"]),
            Ok(Command::Serve(vec![web, Host::Local], None))
        );
        assert!(read(&["--host", "-oProxyCommand=x"]).is_err());
        assert!(read(&["web"]).is_err());
        assert_eq!(read(&["--host", "web", "-h"]), Ok(Command::Help));
    }

    #[test]
    fn http_is_served_only_if_asked_for() {
        let http = Http {
            port: 7433,
            token_file: Some("t".into()),
            names: vec!["tm.example.com".into()],
        };
        let name = "--public-name=tm.example.com";
        assert_eq!(
            read(&["--http", "7433", "--token-file", "t", name]),
            Ok(Command::Serve(vec![], Some(http)))
        );
        for wrong in [
            &["--token-file", "t"][..],
            &[name],
            &["--http"],
            &["--http", "0.0.0.0:7433"],
            &["--http", "1", "--public-name", "https://tm.example.com"],
            &["--http", "1", "--public-name", "*"],
            &["--http", "1", "--public-name", "tm.example.com:443"],
        ] {
            assert!(read(wrong).is_err(), "{wrong:?}");
        }
    }
}
