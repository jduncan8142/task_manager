// SPDX-License-Identifier: GPL-3.0-or-later
//! Command-line parsing.

use lexopt::prelude::*;

use crate::clock::Clock;
use crate::view::By;

pub const USAGE: &str = "\
Usage: tm [<command>] [options]

Commands:
  live               The live view, which is also what tm shows without a
                     command: a graph over time, the processes, cgroups
                     and events, now or back in time; ? there for keys
  overview           How each host is doing
  why                Why each host is slow, or was: what was short, for
                     how long, and what used the most of it
  top                The processes that use the most
  ps [PATTERN]       Every process, or those with PATTERN in their name
                     or command line
  cgroups            The cgroups (services, sessions, containers) that
                     use the most
  events             Recorded OOM kills and high pressure
  history            How far back the recorded history goes
  hosts              The hosts tm knows; with --check, whether and how
                     each answers

Which hosts (this machine if none is named):
  --host <HOST>      A host as ssh is given it, or \"local\"; may be given
                     more than once
  --all              This machine and every host in tm's own list
  --agentless        Read the hosts reached over ssh with the probe,
                     without looking for tmcore there

Options for live, overview, why, top, ps and cgroups:
  --at <WHEN>        As it was then, from recorded history: \"14:05\",
                     \"2026-11-28 14:05\", \"10m ago\" (s, m, h or d),
                     \"@<unix seconds>\", or a time with an offset

Options for top, ps and cgroups:
  --by <WHAT>        Sort by cpu (the default), memory, read, write, pid
                     or name; cgroups by cpu, memory or path
  -n <N>             Show at most N (default 15 for top and cgroups, all
                     for ps; 0 for all)

Options for events:
  --since <WHEN>     Oldest wanted (default \"1d ago\")
  --until <WHEN>     Newest wanted (default now)

Other options:
  --json             Print JSON, a line for each host (not live)
  --no-redact        Do not mask what looks like a secret in command
                     lines (what a recorder masked stays masked)
  -V, --version      Print version information
  -h, --help         Print this help

CPU% is of the whole machine. CPUS beside it is how many CPUs' worth that
is, where it is more than one; \"!\" marks a process that uses all of one.
Hosts are listed in $XDG_CONFIG_HOME/tm/hosts, else ~/.config/tm/hosts:
one a line, with \"agentless\" after those to read with the probe. What
else to mask, and how much of a command line to show, is said in the file
redact beside it.
";

/// Which hosts to ask, and how.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Whom {
    pub hosts: Vec<String>,
    pub all: bool,
    pub agentless: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Command {
    Help,
    Version,
    /// The live view.
    Live {
        whom: Whom,
        at_ms: Option<u64>,
        redact: bool,
    },
    /// A command that asks hosts.
    Ask(Ask),
}

#[derive(Debug, PartialEq, Eq)]
pub struct Ask {
    pub what: What,
    pub whom: Whom,
    pub json: bool,
    pub redact: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum What {
    Overview {
        at_ms: Option<u64>,
    },
    Why {
        at_ms: Option<u64>,
    },
    Processes {
        at_ms: Option<u64>,
        by: By,
        /// `None` for all.
        most: Option<usize>,
        pattern: Option<String>,
        /// As `ps`, with states and whole command lines.
        full: bool,
    },
    Cgroups {
        at_ms: Option<u64>,
        by: By,
        most: Option<usize>,
    },
    Events {
        since_ms: u64,
        until_ms: Option<u64>,
    },
    History,
    Hosts {
        check: bool,
    },
}

/// Shown when `-n` is not given.
const MOST: usize = 15;
const DAY_MS: u64 = 86_400_000;

pub fn parse(mut parser: lexopt::Parser, clock: &Clock) -> Result<Command, lexopt::Error> {
    // Options without a command are those of the live view.
    let options = parser.raw_args()?.peek().is_none_or(|first| {
        let first = first.as_encoded_bytes();
        first.len() > 1 && first[0] == b'-' && first != b"--"
    });
    let name = match options {
        true => "live".to_owned(),
        false => parser.value()?.string()?,
    };
    let known = [
        "live", "overview", "why", "top", "ps", "cgroups", "events", "history", "hosts",
    ];
    if !known.contains(&name.as_str()) {
        return Err(format!("unknown command {name:?}").into());
    }
    let moment = matches!(
        name.as_str(),
        "live" | "overview" | "why" | "top" | "ps" | "cgroups"
    );
    let list = matches!(name.as_str(), "top" | "ps" | "cgroups");
    let mut whom = Whom::default();
    let (mut json, mut redact, mut check) = (false, true, false);
    let (mut at_ms, mut since_ms, mut until_ms) = (None, None, None);
    let (mut by, mut most, mut pattern) = (By::Cpu, None, None);
    while let Some(arg) = parser.next()? {
        match arg {
            Long("host") => whom.hosts.push(parser.value()?.string()?),
            Long("all") => whom.all = true,
            Long("agentless") => whom.agentless = true,
            Long("json") if name != "live" => json = true,
            Long("no-redact") => redact = false,
            Long("check") if name == "hosts" => check = true,
            Long("at") if moment => at_ms = Some(time(&mut parser, clock)?),
            Long("since") if name == "events" => since_ms = Some(time(&mut parser, clock)?),
            Long("until") if name == "events" => until_ms = Some(time(&mut parser, clock)?),
            Long("by") if list => {
                let typed = parser.value()?.string()?;
                by = By::named(&typed)
                    .filter(|by| {
                        let of_both = matches!(by, By::Cpu | By::Memory);
                        of_both
                            || match name.as_str() {
                                "cgroups" => typed == "path",
                                _ => typed != "path",
                            }
                    })
                    .ok_or_else(|| format!("{name} cannot be sorted by {typed:?}"))?;
            }
            Short('n') if list => most = Some(parser.value()?.parse::<usize>()?),
            Short('h') | Long("help") => return Ok(Command::Help),
            Short('V') | Long("version") => return Ok(Command::Version),
            Value(value) if name == "ps" && pattern.is_none() => pattern = Some(value.string()?),
            other => return Err(other.unexpected()),
        }
    }
    if name == "live" {
        return Ok(Command::Live {
            whom,
            at_ms,
            redact,
        });
    }
    let most = |default: usize| Some(most.unwrap_or(default)).filter(|most| *most > 0);
    let what = match name.as_str() {
        "overview" => What::Overview { at_ms },
        "why" => What::Why { at_ms },
        "top" => What::Processes {
            at_ms,
            by,
            most: most(MOST),
            pattern: None,
            full: false,
        },
        "ps" => What::Processes {
            at_ms,
            by,
            most: most(0),
            pattern,
            full: true,
        },
        "cgroups" => What::Cgroups {
            at_ms,
            by,
            most: most(MOST),
        },
        "events" => What::Events {
            since_ms: since_ms.unwrap_or_else(|| clock.now_ms().saturating_sub(DAY_MS)),
            until_ms,
        },
        "history" => What::History,
        _ => What::Hosts { check },
    };
    Ok(Command::Ask(Ask {
        what,
        whom,
        json,
        redact,
    }))
}

fn time(parser: &mut lexopt::Parser, clock: &Clock) -> Result<u64, lexopt::Error> {
    Ok(clock.parse(&parser.value()?.string()?)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_700_000_000_000;

    fn parsed(args: &[&str]) -> Result<Command, String> {
        let clock = Clock::standing(NOW, jiff::tz::TimeZone::UTC);
        parse(lexopt::Parser::from_args(args), &clock).map_err(|error| error.to_string())
    }

    fn ask(args: &[&str]) -> Ask {
        match parsed(args) {
            Ok(Command::Ask(ask)) => ask,
            other => panic!("{args:?} gave {other:?}"),
        }
    }

    #[test]
    fn hosts_are_collected_and_commands_have_their_defaults() {
        let top = ask(&["top", "--host", "web", "--host=nas", "--agentless"]);
        assert_eq!(top.whom.hosts, ["web", "nas"]);
        assert!(top.whom.agentless && top.redact && !top.json);
        assert_eq!(
            top.what,
            What::Processes {
                at_ms: None,
                by: By::Cpu,
                most: Some(15),
                pattern: None,
                full: false
            }
        );
        assert_eq!(
            ask(&["ps", "ssh", "--by", "memory", "--at", "5m ago", "-n3"]).what,
            What::Processes {
                at_ms: Some(NOW - 300_000),
                by: By::Memory,
                most: Some(3),
                pattern: Some("ssh".into()),
                full: true
            }
        );
        assert_eq!(
            ask(&["cgroups", "-n", "0", "--by", "path"]).what,
            What::Cgroups {
                at_ms: None,
                by: By::Id,
                most: None
            }
        );
        assert_eq!(
            ask(&["why", "--at", "5m ago"]).what,
            What::Why {
                at_ms: Some(NOW - 300_000)
            }
        );
        assert_eq!(
            ask(&["events"]).what,
            What::Events {
                since_ms: NOW - DAY_MS,
                until_ms: None
            }
        );
    }

    #[test]
    fn what_does_not_belong_to_a_command_is_refused() {
        for bad in [
            &["nonsense"][..],
            &["live", "--json"],
            &["live", "web"],
            &["top", "ssh"],
            &["ps", "a", "b"],
            &["history", "--at", "now"],
            &["overview", "--by", "cpu"],
            &["top", "--by", "path"],
            &["cgroups", "--by", "pid"],
            &["top", "--by", "size"],
            &["top", "-n", "-1"],
            &["overview", "--at", "noon"],
            &["overview", "--check"],
            &["why", "-n", "3"],
            &["overview", "--host"],
        ] {
            assert!(parsed(bad).is_err(), "{bad:?}");
        }
        let live = |hosts: &[&str], at_ms| {
            Ok(Command::Live {
                whom: Whom {
                    hosts: hosts.iter().map(|host| (*host).to_owned()).collect(),
                    ..Whom::default()
                },
                at_ms,
                redact: true,
            })
        };
        assert_eq!(parsed(&[]), live(&[], None));
        let typed = ["live", "--host", "web", "--at", "5m ago"];
        assert_eq!(parsed(&typed), live(&["web"], Some(NOW - 300_000)));
        assert_eq!(parsed(&["top", "--help"]), Ok(Command::Help));
        assert_eq!(parsed(&["-V"]), Ok(Command::Version));
        // Options alone are those of the live view.
        let Ok(Command::Live { whom, at_ms, .. }) = parsed(&["--host", "web", "--at", "5m ago"])
        else {
            panic!("not the live view");
        };
        assert_eq!(
            (whom.hosts, at_ms),
            (vec!["web".into()], Some(NOW - 300_000))
        );
        assert!(parsed(&["--json"]).is_err());
    }
}
