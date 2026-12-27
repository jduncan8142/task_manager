// SPDX-License-Identifier: GPL-3.0-or-later
//! Command-line parsing.

use std::path::PathBuf;
use std::time::Duration;

use lexopt::prelude::*;

pub const USAGE: &str = "\
Usage: tmcore <command> [options]

Commands:
  schema     Print the JSON Schema of a snapshot; with --history, of what
             query --at prints (a snapshot or a one-minute rollup);
             with --protocol, of the protocol's parameters and results
  query      Print one snapshot as JSON: of now, or from history with --at
  run        Sample this machine continuously and record its history
  stdio      Speak the protocol on standard input and output (for ssh):
             passed on to a running recorder's socket, else sampling in
             this process for as long as it runs
  events     Print recorded events (OOM kills, high pressure) as JSON
  series     Print the host's figures over a period of the recorded
             history, a point for each minute or more, as JSON
  history    Print what the recorded history holds, as JSON

Options for query:
  --at <WHEN>           Answer from recorded history instead of sampling.
                        WHEN is \"now\", \"5m ago\" (s, m, h or d),
                        \"@<unix seconds>\", or an RFC 3339 time with an
                        offset such as 2026-11-28T21:05:00-06:00
  --interval-ms <N>     Without --at: time between the two readings a
                        snapshot is computed from (50-60000, default 500)
  --no-redact           Without --at: do not mask secret-looking
                        command-line arguments
  --pretty              Indent the JSON
  --json                Accepted for scripts; the output is always JSON
  --state-dir <DIR>     With --at: where the history is

Options for run:
  --interval <SECS>         Time between snapshots (1-300, default 5)
  --host-interval <SECS>    Time between samples of the host's own
                            figures (CPU, memory, load, pressure), kept
                            in memory for live readers and not recorded
                            (1 to --interval, default 1)
  --cpu-budget <PERCENT>    Share of one CPU the recorder may use,
                            checked about once a minute (0 to 100 in
                            steps of 0.1, default 1; 0 for none). Past
                            it, the time between snapshots is doubled,
                            up to eight times and at most a minute, and
                            shortened again once it uses under half
  --jsonl                   Also print one snapshot per line
  --no-store                Do not record history (needs --jsonl)
  --no-socket               Do not serve local clients on tmcore.sock
                            in $RUNTIME_DIRECTORY, else in
                            $XDG_RUNTIME_DIR/tm
  --no-redact               Do not mask secret-looking command-line
                            arguments, on output or in the history
                            (for which the file below may still say so)
  --state-dir <DIR>         Where the history is kept
  --keep-full-hours <N>     How long full snapshots are kept at least
                            (default 24; about an hour more at most)
  --keep-rollup-days <N>    How long one-minute summaries and events are
                            kept at least (default 7; about a day more at
                            most)
  --max-mb <N>              Disk space the history may use (64 or more,
                            default 512), events an eighth of it
  --write-every <SECS>      How often snapshots and events are written:
                            10, 12, 15, 20, 30 or 60 (the default), which
                            divide a minute. A kill or a power cut
                            loses what was not written yet. Shorter
                            takes more disk for snapshots: about three
                            times as much at 10 where it was measured

Options for stdio: --interval, --host-interval, --cpu-budget and
--no-redact as for run, and --state-dir for the history it answers from.
Passed on to a recorder, they do not apply, except that a session that
masks command lines (without --no-redact) is passed only to a recorder
that does too

What else to mask, and how much of a command line the history holds, is said
in $XDG_CONFIG_HOME/tm/redact, else ~/.config/tm/redact, read at the start

Options for events:
  --since <WHEN>        Oldest event wanted (default: all that are kept)
  --until <WHEN>        Newest event wanted (default: now)
  --state-dir <DIR>     Where the history is
  --pretty              Indent the JSON

Options for series:
  --since <WHEN>        Start of the period (default: the oldest there is)
  --until <WHEN>        End of the period (default: now)
  --points <N>          Print at most N points (2-2048, default 512)
  --state-dir <DIR>     Where the history is
  --pretty              Indent the JSON

Options for history:
  --state-dir <DIR>     Where the history is
  --pretty              Indent the JSON

General options:
  -V, --version         Print version information
  -h, --help            Print this help

History lives in <state dir>/history. The state directory is --state-dir,
or else $STATE_DIRECTORY, $XDG_STATE_HOME/tm, or ~/.local/state/tm.
";

/// Points of a series when no number is asked for.
const DEFAULT_POINTS: usize = 512;

#[derive(Debug, PartialEq, Eq)]
pub enum Command {
    Help,
    Version,
    /// The schema of a snapshot, or (`history`) of an answer from history.
    Schema {
        history: bool,
        /// Of the protocol's parameters and results.
        protocol: bool,
    },
    Query(QueryArgs),
    QueryAt(AtArgs),
    Run(RunArgs),
    /// `tmcore stdio`: run without recording, serving standard input and
    /// output. `store` holds only `--state-dir`, for history questions.
    Stdio(RunArgs),
    Events(EventsArgs),
    Series(SeriesArgs),
    History(HistoryArgs),
}

#[derive(Debug, PartialEq, Eq)]
pub struct QueryArgs {
    pub interval: Duration,
    pub redact: bool,
    pub pretty: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub struct AtArgs {
    /// The time asked about, as typed.
    pub when: String,
    pub pretty: bool,
    pub state_dir: Option<PathBuf>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct RunArgs {
    pub interval: Duration,
    /// The fast tier: how often the host's own figures are sampled.
    pub host_interval: Duration,
    /// Share of one CPU the recorder may use, in thousandths; 0 for none.
    pub cpu_budget_permille: u64,
    pub redact: bool,
    pub jsonl: bool,
    /// Serve local clients on a Unix socket (not with `stdio`).
    pub socket: bool,
    /// `None` with `--no-store`.
    pub store: Option<StoreArgs>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct StoreArgs {
    pub state_dir: Option<PathBuf>,
    pub keep_full: Duration,
    pub keep_rollup: Duration,
    pub max_bytes: u64,
    pub write_every: Duration,
}

impl Default for StoreArgs {
    fn default() -> Self {
        Self {
            state_dir: None,
            keep_full: tm_store::DEFAULT_FULL_RETENTION,
            keep_rollup: tm_store::DEFAULT_ROLLUP_RETENTION,
            max_bytes: tm_store::DEFAULT_MAX_BYTES,
            write_every: tm_store::DEFAULT_WRITE_EVERY,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct EventsArgs {
    /// The ends of the period asked about, as typed.
    pub since: Option<String>,
    pub until: Option<String>,
    pub pretty: bool,
    pub state_dir: Option<PathBuf>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct SeriesArgs {
    /// The period is asked about as that of events is.
    pub period: EventsArgs,
    pub points: usize,
}

#[derive(Debug, PartialEq, Eq)]
pub struct HistoryArgs {
    pub state_dir: Option<PathBuf>,
    pub pretty: bool,
}

pub fn parse(mut parser: lexopt::Parser) -> Result<Command, lexopt::Error> {
    let command = match parser.next()? {
        None => return Err("missing command".into()),
        Some(Short('h') | Long("help")) => Command::Help,
        Some(Short('V') | Long("version")) => Command::Version,
        Some(Value(name)) => match name.to_str() {
            Some("schema") => return schema(parser),
            Some("query") => return query(parser),
            Some("run") => return run(parser, false),
            Some("stdio") => return run(parser, true),
            Some("events") => return period(parser, false),
            Some("series") => return period(parser, true),
            Some("history") => return history(parser),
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
    let mut interval = None;
    let (mut redact, mut pretty) = (true, false);
    let (mut when, mut state_dir) = (None, None);
    while let Some(arg) = parser.next()? {
        match arg {
            Long("at") => when = Some(parser.value()?.string()?),
            Long("interval-ms") => {
                let millis = number(&mut parser, "--interval-ms", 50, 60_000)?;
                interval = Some(Duration::from_millis(millis));
            }
            Long("pretty") => pretty = true,
            Long("no-redact") => redact = false,
            Long("json") => {}
            Long("state-dir") => state_dir = Some(PathBuf::from(parser.value()?)),
            Short('h') | Long("help") => return Ok(Command::Help),
            other => return Err(other.unexpected()),
        }
    }
    match when {
        Some(_) if interval.is_some() || !redact => {
            Err("--interval-ms and --no-redact do not apply with --at".into())
        }
        Some(when) => Ok(Command::QueryAt(AtArgs {
            when,
            pretty,
            state_dir,
        })),
        None if state_dir.is_some() => Err("--state-dir only applies with --at".into()),
        None => Ok(Command::Query(QueryArgs {
            interval: interval.unwrap_or(Duration::from_millis(500)),
            redact,
            pretty,
        })),
    }
}

/// `run`, or with `stdio` the options of `stdio`: those of sampling, and
/// `--state-dir` alone of the history's.
fn run(mut parser: lexopt::Parser, stdio: bool) -> Result<Command, lexopt::Error> {
    let mut interval = Duration::from_secs(5);
    let mut host_interval = None;
    let mut cpu_budget_permille = 10;
    let (mut redact, mut jsonl, mut no_store) = (true, false, false);
    let mut socket = true;
    let mut store = StoreArgs::default();
    let mut store_option = None;
    while let Some(arg) = parser.next()? {
        // Remember one history option, to name it if --no-store rules it out.
        if let Long(
            name
            @ ("state-dir" | "keep-full-hours" | "keep-rollup-days" | "max-mb" | "write-every"),
        ) = arg
        {
            store_option = Some(format!("--{name}"));
            if stdio && name != "state-dir" {
                return Err(
                    format!("--{name} does not apply to stdio, which records nothing").into(),
                );
            }
        }
        if stdio && matches!(arg, Long("jsonl" | "no-store" | "no-socket")) {
            return Err(arg.unexpected());
        }
        match arg {
            Long("interval") => {
                interval = Duration::from_secs(number(&mut parser, "--interval", 1, 300)?);
            }
            Long("host-interval") => {
                host_interval = Some(Duration::from_secs(number(
                    &mut parser,
                    "--host-interval",
                    1,
                    300,
                )?));
            }
            Long("cpu-budget") => {
                cpu_budget_permille = tenths(&parser.value()?.to_string_lossy())
                    .filter(|permille| *permille <= 1000)
                    .ok_or(
                        "--cpu-budget must be a percentage from 0 to 100, to one decimal place",
                    )?;
            }
            Long("jsonl") => jsonl = true,
            Long("no-store") => no_store = true,
            Long("no-socket") => socket = false,
            Long("no-redact") => redact = false,
            Long("state-dir") => store.state_dir = Some(PathBuf::from(parser.value()?)),
            Long("keep-full-hours") => {
                let hours = number(&mut parser, "--keep-full-hours", 1, 8760)?;
                store.keep_full = Duration::from_secs(hours * 3600);
            }
            Long("keep-rollup-days") => {
                let days = number(&mut parser, "--keep-rollup-days", 1, 3650)?;
                store.keep_rollup = Duration::from_secs(days * 86_400);
            }
            Long("max-mb") => {
                store.max_bytes = number(&mut parser, "--max-mb", 64, 1_048_576)? << 20;
            }
            Long("write-every") => {
                // Whatever else was given, a number or not, the answer is
                // the six it could have been.
                let seconds = parser.value()?.parse::<u64>().ok();
                let Some(seconds) = seconds.filter(|seconds| seconds_accepted(*seconds)) else {
                    return Err("--write-every must be 10, 12, 15, 20, 30 or 60".into());
                };
                store.write_every = Duration::from_secs(seconds);
            }
            Short('h') | Long("help") => return Ok(Command::Help),
            other => return Err(other.unexpected()),
        }
    }
    let host_interval = host_interval.unwrap_or(Duration::from_secs(1));
    if host_interval > interval {
        return Err("--host-interval must not be longer than --interval".into());
    }
    if stdio {
        return Ok(Command::Stdio(RunArgs {
            interval,
            host_interval,
            cpu_budget_permille,
            redact,
            jsonl: false,
            socket: false,
            store: Some(store),
        }));
    }
    let store = match (no_store, store_option) {
        (true, Some(option)) => {
            return Err(format!("{option} does not apply with --no-store").into());
        }
        (true, None) if !jsonl => {
            return Err("--no-store leaves run nothing to do; add --jsonl".into());
        }
        (true, None) => None,
        (false, _) => Some(store),
    };
    Ok(Command::Run(RunArgs {
        interval,
        host_interval,
        cpu_budget_permille,
        redact,
        jsonl,
        socket,
        store,
    }))
}

fn schema(mut parser: lexopt::Parser) -> Result<Command, lexopt::Error> {
    let (mut history, mut protocol) = (false, false);
    while let Some(arg) = parser.next()? {
        match arg {
            Long("history") => history = true,
            Long("protocol") => protocol = true,
            Short('h') | Long("help") => return Ok(Command::Help),
            other => return Err(other.unexpected()),
        }
    }
    if history && protocol {
        return Err("--history and --protocol each ask for a schema of their own".into());
    }
    Ok(Command::Schema { history, protocol })
}

/// `events`, or with `series` that, which has an option more.
fn period(mut parser: lexopt::Parser, series: bool) -> Result<Command, lexopt::Error> {
    let mut points = DEFAULT_POINTS;
    let mut args = EventsArgs {
        since: None,
        until: None,
        pretty: false,
        state_dir: None,
    };
    while let Some(arg) = parser.next()? {
        match arg {
            Long("since") => args.since = Some(parser.value()?.string()?),
            Long("until") => args.until = Some(parser.value()?.string()?),
            Long("points") if series => {
                let most = tm_schema::limits::MAX_SERIES_POINTS as u64;
                points = number(&mut parser, "--points", 2, most)? as usize;
            }
            Long("state-dir") => args.state_dir = Some(PathBuf::from(parser.value()?)),
            Long("pretty") => args.pretty = true,
            Short('h') | Long("help") => return Ok(Command::Help),
            other => return Err(other.unexpected()),
        }
    }
    Ok(match series {
        true => Command::Series(SeriesArgs {
            period: args,
            points,
        }),
        false => Command::Events(args),
    })
}

fn history(mut parser: lexopt::Parser) -> Result<Command, lexopt::Error> {
    let mut args = HistoryArgs {
        state_dir: None,
        pretty: false,
    };
    while let Some(arg) = parser.next()? {
        match arg {
            Long("state-dir") => args.state_dir = Some(PathBuf::from(parser.value()?)),
            Long("pretty") => args.pretty = true,
            Short('h') | Long("help") => return Ok(Command::Help),
            other => return Err(other.unexpected()),
        }
    }
    Ok(Command::History(args))
}

/// Whether history can be written every so many seconds.
fn seconds_accepted(seconds: u64) -> bool {
    tm_store::WRITE_EVERY.contains(&Duration::from_secs(seconds))
}

/// The value of the option just parsed, as a whole number within bounds.
/// A number with at most one decimal place, in tenths: "2.5" is 25.
fn tenths(text: &str) -> Option<u64> {
    let (whole, tenth) = text.split_once('.').unwrap_or((text, "0"));
    let digits = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
    if !digits(whole) || !digits(tenth) || tenth.len() != 1 {
        return None;
    }
    whole
        .parse::<u64>()
        .ok()?
        .checked_mul(10)?
        .checked_add(tenth.parse().ok()?)
}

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

    fn run_args(args: &[&str]) -> RunArgs {
        match parse_args(args) {
            Ok(Command::Run(args)) => args,
            other => panic!("{args:?} gave {other:?}"),
        }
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
    fn query_at_asks_the_history() {
        assert_eq!(
            parse_args(&["query", "--at", "5m ago", "--state-dir", "/x", "--pretty"]),
            Ok(Command::QueryAt(AtArgs {
                when: "5m ago".into(),
                pretty: true,
                state_dir: Some("/x".into()),
            }))
        );
    }

    #[test]
    fn query_options_that_belong_to_the_other_mode_are_refused() {
        for args in [
            &["query", "--at", "now", "--interval-ms", "100"][..],
            &["query", "--at", "now", "--no-redact"],
            &["query", "--state-dir", "/x"],
            &["query", "--at"],
        ] {
            assert!(parse_args(args).is_err(), "{args:?} should be rejected");
        }
    }

    #[test]
    fn run_records_history_by_default() {
        assert_eq!(
            run_args(&["run"]),
            RunArgs {
                interval: Duration::from_secs(5),
                host_interval: Duration::from_secs(1),
                cpu_budget_permille: 10,
                redact: true,
                jsonl: false,
                socket: true,
                store: Some(StoreArgs::default()),
            }
        );
    }

    #[test]
    fn run_options() {
        let args = run_args(&[
            "run",
            "--interval",
            "2",
            "--jsonl",
            "--no-redact",
            "--state-dir",
            "/var/tmp/x",
            "--keep-full-hours",
            "6",
            "--keep-rollup-days",
            "30",
            "--max-mb",
            "64",
            "--write-every",
            "15",
            "--host-interval",
            "2",
            "--cpu-budget",
            "0.5",
            "--no-socket",
        ]);
        assert!(!args.socket);
        assert_eq!(args.cpu_budget_permille, 5);

        assert_eq!(args.interval, Duration::from_secs(2));
        assert_eq!(args.host_interval, Duration::from_secs(2));
        assert!(args.jsonl && !args.redact);
        assert_eq!(
            args.store,
            Some(StoreArgs {
                state_dir: Some("/var/tmp/x".into()),
                keep_full: Duration::from_secs(6 * 3600),
                keep_rollup: Duration::from_secs(30 * 86_400),
                max_bytes: 64 << 20,
                write_every: Duration::from_secs(15),
            })
        );
    }

    #[test]
    fn stdio_takes_the_sampling_options_and_where_history_is() {
        let Ok(Command::Stdio(args)) = parse_args(&[
            "stdio",
            "--interval",
            "2",
            "--host-interval",
            "1",
            "--cpu-budget",
            "2.5",
            "--no-redact",
            "--state-dir",
            "/x",
        ]) else {
            panic!("stdio should parse");
        };
        assert_eq!(args.interval, Duration::from_secs(2));
        assert_eq!(args.cpu_budget_permille, 25);
        assert!(!args.redact && !args.jsonl);
        assert_eq!(args.store.unwrap().state_dir, Some("/x".into()));
        for args in [
            &["stdio", "--max-mb", "64"][..],
            &["stdio", "--write-every", "10"],
            &["stdio", "--jsonl"],
            &["stdio", "--no-store"],
            &["stdio", "--no-socket"],
            &["stdio", "--interval", "1", "--host-interval", "2"],
        ] {
            assert!(parse_args(args).is_err(), "{args:?} should be rejected");
        }
        assert!(matches!(
            parse_args(&["schema", "--protocol"]),
            Ok(Command::Schema {
                protocol: true,
                history: false
            })
        ));
        assert!(parse_args(&["schema", "--protocol", "--history"]).is_err());
    }

    #[test]
    fn the_host_tier_is_no_slower_than_snapshots() {
        assert_eq!(
            run_args(&["run", "--interval", "60", "--host-interval", "10"]).host_interval,
            Duration::from_secs(10)
        );
        // Unless asked, a second, which no --interval is shorter than.
        assert_eq!(
            run_args(&["run", "--interval", "1"]).host_interval,
            Duration::from_secs(1)
        );
        for args in [
            &["run", "--host-interval", "6"][..],
            &["run", "--interval", "2", "--host-interval", "3"],
            &["run", "--host-interval", "0"],
        ] {
            assert!(parse_args(args).is_err(), "{args:?} should be rejected");
        }
    }

    #[test]
    fn run_can_stream_without_recording() {
        let args = run_args(&["run", "--jsonl", "--no-store"]);

        assert!(args.jsonl);
        assert_eq!(args.store, None);
    }

    #[test]
    fn run_with_nothing_to_do_or_conflicting_options_is_refused() {
        assert!(
            parse_args(&["run", "--no-store"])
                .unwrap_err()
                .contains("--jsonl")
        );
        let error = parse_args(&["run", "--jsonl", "--no-store", "--max-mb", "64"]).unwrap_err();
        assert!(error.contains("--max-mb does not apply"), "{error}");
        let error =
            parse_args(&["run", "--jsonl", "--no-store", "--write-every", "10"]).unwrap_err();
        assert!(error.contains("--write-every does not apply"), "{error}");
    }

    #[test]
    fn the_bounds_of_write_every_are_the_stores() {
        // The usage text states them as numbers.
        let seconds = tm_store::WRITE_EVERY.map(|every| every.as_secs());
        assert_eq!(seconds, [10, 12, 15, 20, 30, 60]);
        assert_eq!(tm_store::DEFAULT_WRITE_EVERY, Duration::from_secs(60));
        assert!(USAGE.contains("10, 12, 15, 20, 30 or 60 (the default)"));
        for seconds in seconds {
            let every = seconds.to_string();
            let args = run_args(&["run", "--write-every", &every]);
            assert_eq!(
                args.store.unwrap().write_every,
                Duration::from_secs(seconds)
            );
        }
        // The rest of 0 to 61 is refused, with the six it could be, and so
        // is what is not a whole number of seconds.
        let others = (0..=61).filter(|second| ![10, 12, 15, 20, 30, 60].contains(second));
        let others = others.map(|second: u64| second.to_string());
        let not_numbers = ["10.5", "-10", "ten", "10s", "", "18446744073709551616"];
        for value in others.chain(not_numbers.map(String::from)) {
            let error = parse_args(&["run", "--write-every", &value]).unwrap_err();
            assert!(
                error.contains("--write-every must be 10, 12, 15, 20, 30 or 60"),
                "{value:?}: {error}"
            );
        }
        assert_eq!(
            StoreArgs::default().write_every,
            tm_store::DEFAULT_WRITE_EVERY
        );
    }

    #[test]
    fn the_history_has_one_format_and_no_option_to_choose_it() {
        let error = parse_args(&["run", "--backend", "segments"]).unwrap_err();
        assert!(error.contains("invalid option '--backend'"), "{error}");
    }

    #[test]
    fn series_options() {
        let Ok(Command::Series(args)) = parse_args(&["series"]) else {
            panic!("not a series");
        };
        assert_eq!((args.points, args.period.since), (DEFAULT_POINTS, None));
        let typed = ["series", "--since", "1h ago", "--points", "2048"];
        let Ok(Command::Series(args)) = parse_args(&typed) else {
            panic!("not a series");
        };
        assert_eq!(args.points, 2048);
        assert_eq!(args.period.since.as_deref(), Some("1h ago"));
        for points in ["1", "2049", "x"] {
            assert!(parse_args(&["series", "--points", points]).is_err());
        }
        assert!(parse_args(&["events", "--points", "9"]).is_err());
    }

    #[test]
    fn events_options() {
        assert_eq!(
            parse_args(&["events"]),
            Ok(Command::Events(EventsArgs {
                since: None,
                until: None,
                pretty: false,
                state_dir: None,
            }))
        );
        assert_eq!(
            parse_args(&[
                "events",
                "--since",
                "2h ago",
                "--until=@1700000000",
                "--state-dir",
                "x",
                "--pretty"
            ]),
            Ok(Command::Events(EventsArgs {
                since: Some("2h ago".into()),
                until: Some("@1700000000".into()),
                pretty: true,
                state_dir: Some("x".into()),
            }))
        );
        assert!(parse_args(&["events", "--at", "now"]).is_err());
    }

    /// The unit file shipped in dist/ must start a recorder with options
    /// this parser accepts.
    #[test]
    fn the_systemd_unit_starts_a_recorder() {
        let unit = include_str!("../../../dist/systemd/user/tmcore.service");
        let exec = unit
            .lines()
            .find_map(|line| line.strip_prefix("ExecStart="))
            .expect("the unit has an ExecStart line");
        let mut words = exec.split_whitespace();
        assert!(words.next().unwrap().ends_with("/tmcore"));
        let args: Vec<&str> = words.collect();

        match parse_args(&args) {
            Ok(Command::Run(run)) => assert!(run.store.is_some(), "{run:?}"),
            other => panic!("{exec:?} parsed as {other:?}"),
        }
    }

    #[test]
    fn history_options() {
        assert_eq!(
            parse_args(&["history", "--state-dir", "x", "--pretty"]),
            Ok(Command::History(HistoryArgs {
                state_dir: Some("x".into()),
                pretty: true,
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
            &["history", "--help"],
            &["events", "-h"],
        ] {
            assert_eq!(parse_args(args), Ok(Command::Help), "{args:?}");
        }
    }

    #[test]
    fn numbers_are_bounded() {
        for args in [
            &["query", "--interval-ms", "49"][..],
            &["query", "--interval-ms", "60001"],
            &["query", "--interval-ms", "-5"],
            &["query", "--interval-ms", "soon"],
            &["query", "--interval-ms"],
            &["run", "--interval", "0"],
            &["run", "--interval", "301"],
            &["run", "--interval", "18446744073709551616"],
            &["run", "--keep-full-hours", "0"],
            &["run", "--keep-rollup-days", "3651"],
            &["run", "--max-mb", "63"],
            &["run", "--max-mb", "1048577"],
            &["run", "--write-every", "9"],
            &["run", "--write-every", "61"],
            &["run", "--write-every", "ten"],
            &["run", "--cpu-budget", "100.1"],
            &["run", "--cpu-budget", "-1"],
            &["run", "--cpu-budget", "0.25"],
            &["run", "--cpu-budget", ".5"],
            &["run", "--cpu-budget", "1."],
            &["run", "--cpu-budget", "+1"],
            &["run", "--cpu-budget", "99999999999999999999"],
        ] {
            assert!(parse_args(args).is_err(), "{args:?} should be rejected");
        }
        assert!(parse_args(&["query", "--interval-ms", "50"]).is_ok());
        assert!(parse_args(&["run", "--interval", "300"]).is_ok());
        assert_eq!(
            run_args(&["run", "--cpu-budget", "100"]).cpu_budget_permille,
            1000
        );
        assert_eq!(
            run_args(&["run", "--cpu-budget", "0"]).cpu_budget_permille,
            0
        );
        assert!(parse_args(&["run", "--max-mb", "1048576"]).is_ok());
        assert!(parse_args(&["run", "--write-every", "10"]).is_ok());
        assert!(parse_args(&["run", "--write-every", "60"]).is_ok());
        assert!(parse_args(&["run", "--write-every", "45"]).is_err());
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
            &["run", "--pretty"],
            &["--jsonl", "run"],
            &["history", "--at", "now"],
        ] {
            assert!(parse_args(args).is_err(), "{args:?} should be rejected");
        }
    }
}
