// SPDX-License-Identifier: GPL-3.0-or-later
//! `tmcore`: collector, history store and JSON API.
//!
//! It samples the local machine, records history and answers questions
//! about the past. The socket API arrives in a later phase (see PLAN.md).

mod cli;
mod paths;
mod when;

use std::io::{self, Write};
use std::path::Path;
use std::process::ExitCode;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use serde::Serialize;
use tm_collect::{HostFacts, LocalFs, Options, Sampler};
use tm_schema::{Mode, Snapshot};
use tm_store::{Cut, Reader, Rebuilt, Removed, Store, StoreStats};

use cli::{AtArgs, Command, EventsArgs, HistoryArgs, QueryArgs, RunArgs, StoreArgs};

fn main() -> ExitCode {
    let command = match cli::parse(lexopt::Parser::from_env()) {
        Ok(command) => command,
        Err(error) => return usage_error(&error.to_string()),
    };
    let result = match command {
        Command::Help => print_line(cli::USAGE.trim_end()),
        Command::Version => print_line(&format!(
            "tmcore {} (schema v{})",
            env!("CARGO_PKG_VERSION"),
            tm_schema::SCHEMA_VERSION
        )),
        Command::Schema { history: false } => print_line(&tm_schema::json_schema_string()),
        Command::Schema { history: true } => print_line(&tm_schema::history_schema_string()),
        Command::Query(args) => query(&args),
        Command::QueryAt(args) => match when::parse(&args.when, wall_ms()) {
            Ok(at_ms) => query_at(&args, at_ms),
            Err(message) => return usage_error(&message),
        },
        Command::Run(args) => run(&args),
        Command::Events(args) => {
            let now_ms = wall_ms();
            let end = |typed: &Option<String>, default: u64| match typed {
                Some(text) => when::parse(text, now_ms),
                None => Ok(default),
            };
            match (end(&args.since, 0), end(&args.until, now_ms)) {
                (Ok(since_ms), Ok(until_ms)) => events(&args, since_ms, until_ms),
                (Err(message), _) | (_, Err(message)) => return usage_error(&message),
            }
        }
        Command::History(args) => history(&args),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        // A closed pipe (`tmcore run --jsonl | head`) is how a reader says
        // it has seen enough.
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => ExitCode::SUCCESS,
        Err(error) => {
            let _ = writeln!(io::stderr(), "tmcore: {}", printable(&error.to_string()));
            ExitCode::FAILURE
        }
    }
}

/// Takes the two readings a snapshot needs and prints it.
fn query(args: &QueryArgs) -> io::Result<()> {
    let mut probe = Probe::new(args.redact);
    probe.sample()?;
    thread::sleep(args.interval);
    let snapshot = probe
        .sample()?
        .ok_or_else(|| io::Error::other("the second reading produced no snapshot"))?;
    print_json(&snapshot, args.pretty)
}

/// Prints what the history holds for a moment in the past.
fn query_at(args: &AtArgs, at_ms: u64) -> io::Result<()> {
    let reader = Reader::open(&history_dir(args.state_dir.as_deref())?)?;
    let point = reader.at(at_ms)?.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "nothing was recorded around that time",
        )
    })?;
    print_json(&point, args.pretty)
}

/// Prints the events recorded in a period, oldest first.
fn events(args: &EventsArgs, since_ms: u64, until_ms: u64) -> io::Result<()> {
    let reader = Reader::open(&history_dir(args.state_dir.as_deref())?)?;
    let log = reader.events(since_ms, until_ms)?;
    print_json(&log.events, args.pretty)?;
    // What could be read has been printed; say if that is not all.
    let mut missing = Vec::new();
    if log.damaged_records > 0 {
        missing.push(format!(
            "{} damaged event record(s) in that period could not be read and were left out",
            log.damaged_records
        ));
    }
    if log.truncated {
        missing.push(
            "that period holds more events than are read at once; these are from the \
             records that start earliest, and --since and --until choose a shorter period"
                .to_owned(),
        );
    }
    if missing.is_empty() {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            missing.join("; "),
        ))
    }
}

/// Prints how much history there is.
fn history(args: &HistoryArgs) -> io::Result<()> {
    #[derive(Serialize)]
    struct Report {
        dir: String,
        #[serde(flatten)]
        stats: StoreStats,
    }
    let dir = history_dir(args.state_dir.as_deref())?;
    let stats = Reader::open(&dir)?.stats()?;
    let report = Report {
        dir: dir.display().to_string(),
        stats,
    };
    print_json(&report, args.pretty)
}

/// Samples once per interval, recording and printing as asked, until a
/// signal says to stop, the reader of the output goes away, or something
/// fails. Whatever ends it, snapshots still buffered are written out.
fn run(args: &RunArgs) -> io::Result<()> {
    let mut store = args.store.as_ref().map(open_store).transpose()?;
    for line in store
        .iter()
        .flat_map(|store| rebuilt_lines(store.rebuilt()))
    {
        // Recording goes on whether or not anyone reads standard error.
        let _ = writeln!(io::stderr(), "{line}");
    }
    let stop = stop_signal()?;
    let mut probe = Probe::new(args.redact);
    let mut due = Instant::now();
    // Snapshots too large to keep whole, as last reported, and when.
    let mut said = (Cut::default(), None::<Instant>);
    // History removed for its size, as last reported, and when.
    let mut said_removed = (Removed::default(), None::<Instant>);
    let outcome = loop {
        if let Err(error) = sample_once(&mut probe, store.as_mut(), args.jsonl) {
            break Err(error);
        }
        report_cut(store.as_ref(), &mut said, false);
        report_removed(store.as_ref(), &mut said_removed, false);
        due += args.interval;
        let wait = due
            .checked_duration_since(Instant::now())
            .unwrap_or_else(|| {
                // Sampling overran the interval: carry on from now rather
                // than firing a burst to catch up.
                due = Instant::now();
                Duration::ZERO
            });
        match stop.recv_timeout(wait) {
            Err(RecvTimeoutError::Timeout) => {}
            Ok(()) | Err(RecvTimeoutError::Disconnected) => break Ok(()),
        }
    };
    let flushed = store.as_mut().map_or(Ok(()), Store::flush);
    // What was cut since the last report is said before leaving.
    report_cut(store.as_ref(), &mut said, true);
    report_removed(store.as_ref(), &mut said_removed, true);
    outcome.and(flushed)
}

/// How often at most `tmcore run` says that snapshots were cut.
const CUT_REPORT_EVERY: Duration = Duration::from_secs(60);

/// Says on standard error that snapshots were too large to keep whole: at
/// most once a minute while recording, and once more at the end (`last`)
/// if the counts have risen since. A stored snapshot that lacks its text
/// says so itself; one that was not kept at all would otherwise look like
/// data that has aged out.
fn report_cut(store: Option<&Store>, said: &mut (Cut, Option<Instant>), last: bool) {
    let Some(cut) = store.map(Store::snapshots_cut) else {
        return;
    };
    let since_said = said.1.filter(|_| !last).map(|at| at.elapsed());
    if let Some(line) = cut_line(cut, said.0, since_said) {
        // Recording goes on whether or not anyone reads standard error.
        let _ = writeln!(io::stderr(), "{line}");
        *said = (cut, Some(Instant::now()));
    }
}

/// What to say about the snapshots cut so far, if anything: nothing when
/// the counts are as last said, or when that was less than a minute ago.
fn cut_line(cut: Cut, said: Cut, since_said: Option<Duration>) -> Option<String> {
    let quiet = since_said.is_some_and(|since| since < CUT_REPORT_EVERY);
    (cut != said && !quiet).then(|| {
        format!(
            "tmcore: snapshots too large to keep whole so far: {} kept without command \
             lines and processes' cgroup names, {} kept as summary and events only",
            cut.without_text, cut.not_kept
        )
    })
}

/// What to say about what the store made again when it was opened: what
/// it found without a summary or its events and what it made of that,
/// and separately whatever kept it from making all of it. Nothing after
/// a stop that wrote everything.
fn rebuilt_lines(rebuilt: &Rebuilt) -> Vec<String> {
    let mut lines = Vec::new();
    if rebuilt.rollups > 0 || rebuilt.events > 0 {
        // What was found, and what leaves it so most often: a run
        // stopped without writing out is not something the history says.
        lines.push(format!(
            "tmcore: the newest snapshots in the history were without one-minute summaries \
             or a record of their events, as a run that stopped without writing out leaves \
             them; made from those snapshots, one-minute summaries: {}, records of events: {}",
            rebuilt.rollups, rebuilt.events
        ));
    }
    if let Some(why) = &rebuilt.failed {
        // The reason can carry text out of a record that could not be
        // read, which is not this program's.
        lines.push(format!(
            "tmcore: not all of the missing summaries and events were made again ({}); \
             recording goes on",
            printable(why)
        ));
    }
    lines
}

/// How often at most `tmcore run` says that history was removed for its
/// size. Not every minute: with a limit smaller than what the retention
/// asked for would take, the oldest snapshots go all day, as they should.
const REMOVED_REPORT_EVERY: Duration = Duration::from_secs(3600);

/// Says on standard error that history was removed because of its size
/// and not its age: at most once an hour while recording, and once more
/// at the end (`last`) if the amounts have risen since. Nothing in the
/// history itself says so; its oldest record just moves.
fn report_removed(store: Option<&Store>, said: &mut (Removed, Option<Instant>), last: bool) {
    let Some(removed) = store.map(Store::removed_for_size) else {
        return;
    };
    let since_said = said.1.filter(|_| !last).map(|at| at.elapsed());
    if let Some(line) = removed_line(removed, said.0, since_said) {
        // Recording goes on whether or not anyone reads standard error.
        let _ = writeln!(io::stderr(), "{line}");
        *said = (removed, Some(Instant::now()));
    }
}

/// What to say about history removed for its size so far, if anything:
/// nothing when the amounts are as last said, or when that was less than
/// an hour ago.
fn removed_line(removed: Removed, said: Removed, since_said: Option<Duration>) -> Option<String> {
    let quiet = since_said.is_some_and(|since| since < REMOVED_REPORT_EVERY);
    (removed != said && !quiet).then(|| {
        format!(
            "tmcore: history removed for its size (--max-mb, of which events may use an \
             eighth) before it was old enough to go, so far: {} of full snapshots, {} of \
             summaries, {} of events",
            amount(removed.full_bytes),
            amount(removed.rollup_bytes),
            amount(removed.events_bytes)
        )
    })
}

/// A size for a person to read: none, whole kibibytes rounded up (so
/// that anything removed shows as something), or mebibytes to one place.
fn amount(bytes: u64) -> String {
    let kib = bytes.div_ceil(1 << 10);
    match bytes {
        0 => "none".into(),
        _ if kib < 1 << 10 => format!("{kib} KiB"),
        _ => format!("{:.1} MiB", bytes as f64 / f64::from(1 << 20)),
    }
}

fn sample_once(probe: &mut Probe, store: Option<&mut Store>, jsonl: bool) -> io::Result<()> {
    let Some(snapshot) = probe.sample()? else {
        return Ok(());
    };
    if jsonl {
        let json = serde_json::to_string(&snapshot).map_err(io::Error::other)?;
        let mut line = terminal_safe(json);
        line.push('\n');
        let mut out = io::stdout().lock();
        out.write_all(line.as_bytes())?;
        out.flush()?;
    }
    match store {
        Some(store) => store.record(snapshot),
        None => Ok(()),
    }
}

fn open_store(args: &StoreArgs) -> io::Result<Store> {
    Store::open(tm_store::Config {
        dir: history_dir(args.state_dir.as_deref())?,
        full_retention: args.keep_full,
        rollup_retention: args.keep_rollup,
        max_bytes: args.max_bytes,
        write_every: args.write_every,
    })
}

fn history_dir(state_dir: Option<&Path>) -> io::Result<std::path::PathBuf> {
    paths::history_dir(state_dir, |name| std::env::var_os(name)).map_err(io::Error::other)
}

/// A channel that receives once when the process is asked to stop (by
/// Ctrl-C, `kill`, a closed terminal or Ctrl-\), so the run loop can wait on
/// it instead of polling, and write out the unfinished minute before going.
fn stop_signal() -> io::Result<mpsc::Receiver<()>> {
    use signal_hook::consts::{SIGHUP, SIGINT, SIGQUIT, SIGTERM};
    let mut signals = signal_hook::iterator::Signals::new([SIGINT, SIGTERM, SIGHUP, SIGQUIT])?;
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        if signals.forever().next().is_some() {
            let _ = sender.send(());
        }
    });
    Ok(receiver)
}

/// A sampler bound to this machine and its clocks.
struct Probe {
    sampler: Sampler,
    source: LocalFs,
    started: Instant,
}

impl Probe {
    fn new(redact: bool) -> Self {
        let facts = HostFacts {
            clock_ticks_per_s: rustix::param::clock_ticks_per_second(),
            page_size: rustix::param::page_size() as u64,
            arch: rustix::system::uname()
                .machine()
                .to_string_lossy()
                .into_owned(),
            mode: if rustix::process::geteuid().is_root() {
                Mode::System
            } else {
                Mode::User
            },
        };
        let options = Options {
            redact,
            ..Options::default()
        };
        Self {
            sampler: Sampler::new(facts, options),
            source: LocalFs::new(),
            started: Instant::now(),
        }
    }

    fn sample(&mut self) -> io::Result<Option<Snapshot>> {
        self.sampler
            .sample(&self.source, wall_ms(), self.started.elapsed())
            .map_err(io::Error::other)
    }
}

/// Milliseconds since the Unix epoch.
fn wall_ms() -> u64 {
    SystemTime::UNIX_EPOCH.elapsed().map_or(0, |since| {
        u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
    })
}

fn print_json(value: &impl Serialize, pretty: bool) -> io::Result<()> {
    let json = if pretty {
        serde_json::to_string_pretty(value)
    } else {
        serde_json::to_string(value)
    };
    print_line(&terminal_safe(json.map_err(io::Error::other)?))
}

fn print_line(text: &str) -> io::Result<()> {
    let mut out = io::stdout().lock();
    writeln!(out, "{text}")
}

/// Whether a character can change what a reader sees beyond its own place,
/// or is not seen at all: DEL and the C1 controls, the characters that
/// reorder, join or hide text, blank fillers, variation selectors, the
/// invisible tag characters, private-use characters and noncharacters. (serde_json already escapes the C0
/// controls.)
///
/// This is a list of ranges, not Unicode's full "format" category, which
/// would need a table of the whole character set.
fn steers_terminal(c: char) -> bool {
    matches!(
        c,
        '\u{7f}'..='\u{9f}'
            | '\u{ad}'
            | '\u{61c}'
            | '\u{115f}'..='\u{1160}'
            | '\u{180b}'..='\u{180f}'
            | '\u{200b}'..='\u{200f}'
            | '\u{2028}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}'
            | '\u{3164}'
            | '\u{e000}'..='\u{f8ff}'
            | '\u{fdd0}'..='\u{fdef}'
            | '\u{fe00}'..='\u{fe0f}'
            | '\u{feff}'
            | '\u{ffa0}'
            | '\u{fff9}'..='\u{fffb}'
            | '\u{13430}'..='\u{1345f}'
            | '\u{1bca0}'..='\u{1bca3}'
            | '\u{1d173}'..='\u{1d17a}'
            | '\u{e0000}'..='\u{e0fff}'
            | '\u{f0000}'..='\u{10ffff}'
    ) || u32::from(c) & 0xfffe == 0xfffe
}

/// Rewrites such characters in serialized JSON as `\uXXXX` escapes. Process
/// names and command lines are chosen by whoever runs the process, and the
/// output is often read in a terminal. The JSON means the same: outside
/// strings it is ASCII, so these only occur inside them, where the escape
/// is the same character.
fn terminal_safe(json: String) -> String {
    if !json.contains(steers_terminal) {
        return json;
    }
    let mut safe = String::with_capacity(json.len() + 16);
    for c in json.chars() {
        if steers_terminal(c) {
            // JSON escapes are UTF-16: two of them beyond the basic plane.
            for unit in c.encode_utf16(&mut [0; 2]) {
                safe.push_str(&format!("\\u{unit:04x}"));
            }
        } else {
            safe.push(c);
        }
    }
    safe
}

/// Reports a command-line mistake. Exit status 2, like most Unix tools.
fn usage_error(message: &str) -> ExitCode {
    // stderr may be closed; there is nowhere left to report that.
    let _ = writeln!(
        io::stderr(),
        "tmcore: {}\n\n{}",
        printable(message),
        cli::USAGE
    );
    ExitCode::from(2)
}

/// Escapes control and invisible characters, so that text echoed from the
/// command line or the system cannot drive the terminal or hide in it.
fn printable(text: &str) -> String {
    text.chars()
        .flat_map(|c| {
            let unsafe_here = c.is_control() || steers_terminal(c);
            let escaped = unsafe_here.then(|| c.escape_default());
            escaped
                .into_iter()
                .flatten()
                .chain((!unsafe_here).then_some(c))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_was_made_again_at_the_start_is_said_and_nothing_after_a_clean_stop() {
        assert!(rebuilt_lines(&Rebuilt::default()).is_empty());

        let lines = rebuilt_lines(&Rebuilt {
            rollups: 2,
            events: 1,
            failed: None,
        });
        assert_eq!(lines.len(), 1);
        assert!(
            lines[0].contains("stopped without writing out"),
            "{lines:?}"
        );
        assert!(
            lines[0].contains("one-minute summaries: 2, records of events: 1"),
            "{lines:?}"
        );

        // What could not be read is said as well, with what was made.
        let lines = rebuilt_lines(&Rebuilt {
            rollups: 1,
            events: 0,
            failed: Some("a record is damaged".into()),
        });
        assert_eq!(lines.len(), 2);
        assert!(lines[1].contains("(a record is damaged)"), "{lines:?}");
        assert!(lines[1].contains("recording goes on"), "{lines:?}");
        // A reason is printed as text and cannot steer the terminal.
        let lines = rebuilt_lines(&Rebuilt {
            rollups: 0,
            events: 0,
            failed: Some("unknown field `\u{1b}[2J`\n".into()),
        });
        assert!(lines[0].contains("`\\u{1b}[2J`\\n)"), "{lines:?}");
        let lines = rebuilt_lines(&Rebuilt {
            rollups: 0,
            events: 0,
            failed: Some("a record is damaged".into()),
        });
        assert_eq!(lines.len(), 1);
    }

    #[test]
    fn snapshots_cut_are_reported_when_the_counts_change_and_at_most_once_a_minute() {
        let cut = |without_text, not_kept| Cut {
            without_text,
            not_kept,
        };
        let second = Duration::from_secs(1);
        // Nothing cut, nothing said, however long ago anything was.
        assert_eq!(cut_line(cut(0, 0), cut(0, 0), None), None);
        // The first is said at once, with both counts.
        let line = cut_line(cut(1, 2), cut(0, 0), None).unwrap();
        assert!(line.contains("1 kept without command lines"), "{line}");
        assert!(line.contains("2 kept as summary and events only"), "{line}");
        // More within the minute waits for the minute to pass.
        assert_eq!(cut_line(cut(5, 2), cut(1, 2), Some(59 * second)), None);
        let line = cut_line(cut(5, 2), cut(1, 2), Some(60 * second)).unwrap();
        assert!(line.contains("5 kept without"), "{line}");
        // Either count rising is news; the same counts never are.
        assert!(cut_line(cut(5, 3), cut(5, 2), Some(61 * second)).is_some());
        assert_eq!(cut_line(cut(5, 3), cut(5, 3), Some(3600 * second)), None);
        // At the end the minute is not waited for.
        assert!(cut_line(cut(6, 3), cut(5, 3), None).is_some());
    }

    #[test]
    fn history_removed_for_its_size_is_reported_when_the_amounts_rise_and_at_most_once_an_hour() {
        let removed = |full_bytes, rollup_bytes, events_bytes| Removed {
            full_bytes,
            rollup_bytes,
            events_bytes,
        };
        let minute = Duration::from_secs(60);
        // Nothing removed, nothing said, however long ago anything was.
        assert_eq!(removed_line(removed(0, 0, 0), removed(0, 0, 0), None), None);
        // The first is said at once, with all three amounts.
        let line = removed_line(removed(3 << 19, 0, 1025), removed(0, 0, 0), None).unwrap();
        assert!(line.contains("1.5 MiB of full snapshots"), "{line}");
        assert!(line.contains("none of summaries"), "{line}");
        assert!(line.contains("2 KiB of events"), "{line}");
        // More within the hour waits for the hour to pass.
        let (now, before) = (removed(4 << 20, 0, 1025), removed(3 << 19, 0, 1025));
        assert_eq!(removed_line(now, before, Some(59 * minute)), None);
        let line = removed_line(now, before, Some(60 * minute)).unwrap();
        assert!(line.contains("4.0 MiB of full snapshots"), "{line}");
        // Any amount rising is news; the same amounts never are.
        assert!(removed_line(removed(4 << 20, 1, 1025), now, Some(61 * minute)).is_some());
        assert_eq!(removed_line(now, now, Some(1000 * minute)), None);
        // At the end the hour is not waited for.
        assert!(removed_line(removed(5 << 20, 0, 1025), now, None).is_some());
        // A kibibyte short of a mebibyte is still kibibytes; a byte short
        // is a mebibyte.
        assert_eq!(amount((1 << 20) - 1024), "1023 KiB");
        assert_eq!(amount((1 << 20) - 1), "1.0 MiB");
        assert_eq!(amount(1), "1 KiB");
    }

    #[test]
    fn terminal_steering_characters_are_escaped_in_json() {
        let name = "a\u{9b}31mb\u{202e}c\u{7f}d\u{2066}e\u{feff}f\u{e0041}g\u{206a}h\u{ffff}\u{3164}\u{fe0f} é 名 😀";
        let json = serde_json::to_string(name).unwrap();

        let safe = terminal_safe(json);

        assert_eq!(
            safe,
            r#""a\u009b31mb\u202ec\u007fd\u2066e\ufefff\udb40\udc41g\u206ah\uffff\u3164\ufe0f é 名 😀""#
        );
        // It is the same string to a JSON reader.
        assert_eq!(serde_json::from_str::<String>(&safe).unwrap(), name);
    }

    #[test]
    fn invisible_characters_in_messages_are_escaped() {
        assert_eq!(
            printable("a\u{1b}[31m\u{202e}b\u{e0041}é"),
            "a\\u{1b}[31m\\u{202e}b\\u{e0041}é"
        );
    }

    #[test]
    fn ordinary_json_is_left_alone() {
        let json = r#"{"name":"bash","cmdline":["bash","-c","echo \u001b[31m é"]}"#;

        assert_eq!(terminal_safe(json.to_owned()), json);
    }
}
