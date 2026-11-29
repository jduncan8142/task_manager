// SPDX-License-Identifier: GPL-3.0-or-later
//! Command-line parsing.

use std::time::Duration;

use lexopt::prelude::*;

pub const USAGE: &str = "\
Usage: tmcore <command> [options]

Commands:
  schema    Print the JSON Schema of the data model
  query     Sample this machine and print one snapshot as JSON
  run       Sample this machine continuously

Options for query:
  --interval-ms <N>   Time between the two readings a snapshot is computed
                      from (50-60000, default 500)
  --pretty            Indent the JSON
  --no-redact         Do not mask secret-looking command-line arguments
  --json              Accepted for scripts; the output is always JSON

Options for run:
  --jsonl             Print one snapshot per line (required for now)
  --interval <SECS>   Time between snapshots (1-3600, default 5)
  --no-redact         Do not mask secret-looking command-line arguments

General options:
  -V, --version       Print version information
  -h, --help          Print this help
";

#[derive(Debug, PartialEq, Eq)]
pub enum Command {
    Help,
    Version,
    Schema,
    Query(QueryArgs),
    Run(RunArgs),
}

#[derive(Debug, PartialEq, Eq)]
pub struct QueryArgs {
    pub interval: Duration,
    pub redact: bool,
    pub pretty: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub struct RunArgs {
    pub interval: Duration,
    pub redact: bool,
}

pub fn parse(mut parser: lexopt::Parser) -> Result<Command, lexopt::Error> {
    let command = match parser.next()? {
        None => return Err("missing command".into()),
        Some(Short('h') | Long("help")) => Command::Help,
        Some(Short('V') | Long("version")) => Command::Version,
        Some(Value(name)) => match name.to_str() {
            Some("schema") => Command::Schema,
            Some("query") => return query(parser),
            Some("run") => return run(parser),
            _ => return Err(format!("unknown command {name:?}").into()),
        },
        Some(other) => return Err(other.unexpected()),
    };
    match parser.next()? {
        None => Ok(command),
        Some(Short('h') | Long("help")) => Ok(Command::Help),
        Some(extra) => Err(extra.unexpected()),
    }
}

fn query(mut parser: lexopt::Parser) -> Result<Command, lexopt::Error> {
    let mut args = QueryArgs {
        interval: Duration::from_millis(500),
        redact: true,
        pretty: false,
    };
    while let Some(arg) = parser.next()? {
        match arg {
            Long("interval-ms") => {
                let millis = number(&mut parser, "--interval-ms", 50, 60_000)?;
                args.interval = Duration::from_millis(millis);
            }
            Long("pretty") => args.pretty = true,
            Long("no-redact") => args.redact = false,
            Long("json") => {}
            Short('h') | Long("help") => return Ok(Command::Help),
            other => return Err(other.unexpected()),
        }
    }
    Ok(Command::Query(args))
}

fn run(mut parser: lexopt::Parser) -> Result<Command, lexopt::Error> {
    let mut args = RunArgs {
        interval: Duration::from_secs(5),
        redact: true,
    };
    let mut jsonl = false;
    while let Some(arg) = parser.next()? {
        match arg {
            Long("interval") => {
                let seconds = number(&mut parser, "--interval", 1, 3600)?;
                args.interval = Duration::from_secs(seconds);
            }
            Long("jsonl") => jsonl = true,
            Long("no-redact") => args.redact = false,
            Short('h') | Long("help") => return Ok(Command::Help),
            other => return Err(other.unexpected()),
        }
    }
    if !jsonl {
        // Until history lands there is nowhere else for snapshots to go.
        return Err("run needs --jsonl for now; recording to disk is not built yet".into());
    }
    Ok(Command::Run(args))
}

/// The value of the option just parsed, as a whole number within bounds.
fn number(
    parser: &mut lexopt::Parser,
    option: &str,
    min: u64,
    max: u64,
) -> Result<u64, lexopt::Error> {
    let value: u64 = parser.value()?.parse()?;
    if (min..=max).contains(&value) {
        Ok(value)
    } else {
        Err(format!("{option} must be between {min} and {max}").into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_args(args: &[&str]) -> Result<Command, String> {
        parse(lexopt::Parser::from_args(args.iter().copied())).map_err(|error| error.to_string())
    }

    #[test]
    fn query_defaults() {
        assert_eq!(
            parse_args(&["query"]),
            Ok(Command::Query(QueryArgs {
                interval: Duration::from_millis(500),
                redact: true,
                pretty: false,
            }))
        );
    }

    #[test]
    fn query_options() {
        assert_eq!(
            parse_args(&[
                "query",
                "--json",
                "--pretty",
                "--no-redact",
                "--interval-ms=100"
            ]),
            Ok(Command::Query(QueryArgs {
                interval: Duration::from_millis(100),
                redact: false,
                pretty: true,
            }))
        );
    }

    #[test]
    fn run_options() {
        assert_eq!(
            parse_args(&["run", "--jsonl", "--interval", "2"]),
            Ok(Command::Run(RunArgs {
                interval: Duration::from_secs(2),
                redact: true,
            }))
        );
    }

    #[test]
    fn help_is_available_after_a_command_too() {
        for args in [
            &["--help"][..],
            &["-h"],
            &["query", "--help"],
            &["run", "-h"],
            &["schema", "--help"],
            &["schema", "-h"],
        ] {
            assert_eq!(parse_args(args), Ok(Command::Help), "{args:?}");
        }
    }

    #[test]
    fn run_without_an_output_is_refused() {
        assert!(parse_args(&["run"]).unwrap_err().contains("--jsonl"));
    }

    #[test]
    fn numbers_are_bounded() {
        for args in [
            &["query", "--interval-ms", "49"][..],
            &["query", "--interval-ms", "60001"],
            &["query", "--interval-ms", "-5"],
            &["query", "--interval-ms", "soon"],
            &["query", "--interval-ms"],
            &["run", "--jsonl", "--interval", "0"],
            &["run", "--jsonl", "--interval", "3601"],
            &["run", "--jsonl", "--interval", "18446744073709551616"],
        ] {
            assert!(parse_args(args).is_err(), "{args:?} should be rejected");
        }
        assert!(parse_args(&["query", "--interval-ms", "50"]).is_ok());
        assert!(parse_args(&["run", "--jsonl", "--interval", "3600"]).is_ok());
    }

    #[test]
    fn unknown_and_misplaced_arguments_are_rejected() {
        for args in [
            &[][..],
            &["frobnicate"],
            &["schema", "extra"],
            &["schema", "--pretty"],
            &["--version", "query"],
            &["query", "extra"],
            &["query", "--interval", "5"],
            &["run", "--jsonl", "--pretty"],
            &["--jsonl", "run"],
        ] {
            assert!(parse_args(args).is_err(), "{args:?} should be rejected");
        }
    }
}
