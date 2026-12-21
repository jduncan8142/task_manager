// SPDX-License-Identifier: GPL-3.0-or-later
//! `tmcore`: collector, history store and JSON API.
//!
//! It samples the local machine, records history and answers questions
//! about the past. The socket API arrives in a later phase (see PLAN.md).

mod budget;
mod cli;
mod live;
mod paths;
mod server;
mod socket;
mod when;

use std::io::{self, Write};
use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use serde::Serialize;
use tm_collect::{HostFacts, LocalFs, Options, Sampler};
use tm_schema::{Mode, Snapshot};
use tm_store::{Cut, Reader, Rebuilt, Removed, Store, StoreStats};

use cli::{AtArgs, Command, EventsArgs, HistoryArgs, QueryArgs, RunArgs, StoreArgs};

fn main() -> ExitCode {
    let mut args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    // A server's reader process (see `server`): not in the usage, since
    // it is not for people.
    let reader = args.first().is_some_and(|first| first == server::AS_READER);
    if reader {
        args.remove(0);
    }
    let command = match cli::parse(lexopt::Parser::from_args(args)) {
        Ok(command) => command,
        Err(error) => return usage_error(&error.to_string()),
    };
    if reader {
        if !matches!(
            command,
            Command::QueryAt(_) | Command::Events(_) | Command::History(_)
        ) {
            return usage_error("a reader answers questions about history only");
        }
        if let Err(error) = limit_reader() {
            let _ = writeln!(io::stderr(), "tmcore: could not limit the reader: {error}");
            return ExitCode::FAILURE;
        }
    }
    let result = match command {
        Command::Help => print_line(cli::USAGE.trim_end()),
        Command::Version => print_line(&format!(
            "tmcore {} (schema v{})",
            env!("CARGO_PKG_VERSION"),
            tm_schema::SCHEMA_VERSION
        )),
        Command::Schema { protocol: true, .. } => {
            print_line(&tm_schema::protocol::protocol_schema_string())
        }
        Command::Schema { history: true, .. } => print_line(&tm_schema::history_schema_string()),
        Command::Schema { .. } => print_line(&tm_schema::json_schema_string()),
        Command::Query(args) => query(&args),
        Command::QueryAt(args) => match when::parse(&args.when, wall_ms()) {
            Ok(at_ms) => query_at(&args, at_ms),
            Err(message) => return usage_error(&message),
        },
        Command::Run(args) => match run(&args, false) {
            Ok(()) => Ok(()),
            Err(Ended::Refused(error)) => return refused(&error),
            Err(Ended::Failed(error)) => Err(error),
        },
        // A recorder that is running answers the session, with its
        // history; otherwise this process samples for it.
        Command::Stdio(args) => match paths::client_socket_path(|name| std::env::var_os(name))
            .and_then(|path| socket::relay(&path, args.redact))
        {
            Some(relayed) => relayed,
            None => match run(&args, true) {
                Ok(()) => Ok(()),
                Err(Ended::Refused(error)) => return refused(&error),
                Err(Ended::Failed(error)) => Err(error),
            },
        },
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
        // A server tells "nothing there" from a failure by the status.
        Err(error) if reader && error.kind() == io::ErrorKind::NotFound => {
            let _ = writeln!(io::stderr(), "tmcore: {}", printable(&error.to_string()));
            ExitCode::from(server::READER_FOUND_NOTHING)
        }
        Err(error) => {
            let _ = writeln!(io::stderr(), "tmcore: {}", printable(&error.to_string()));
            ExitCode::FAILURE
        }
    }
}

/// Takes the two readings a snapshot needs and prints it.
fn query(args: &QueryArgs) -> io::Result<()> {
    let mut probe = Probe::new(args.redact, args.interval);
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

/// Why `tmcore run` ended other than by being asked to.
enum Ended {
    /// The history could not be opened: the directory was refused, or
    /// another recorder has it. Starting again changes nothing until
    /// someone does something about it, so it has a status of its own.
    Refused(io::Error),
    /// Something went wrong while running.
    Failed(io::Error),
}

/// How many samples in a row may fail before `tmcore run` gives up. One
/// that fails now and then is passed over; one that never works again
/// is better left to whoever reads why it stopped.
const SAMPLE_FAILURES_AT_MOST: u32 = 10;

/// Takes a snapshot once per interval, recording and printing as asked,
/// and between snapshots samples the host's own figures every
/// `--host-interval` into the live ring (whose failures are said but do
/// not count toward giving up), until a
/// signal says to stop, the reader of the output goes away, or something
/// fails that will not mend. Snapshots still buffered are written out at
/// the end, unless the lock was lost: the history may be another
/// recorder's by then.
///
/// A sample that fails is passed over, and so is a write: a full disk,
/// or a run out of file descriptors, loses what could not be written
/// and recording goes on, to write again once it can. Both are said on
/// standard error (see [`Failing`]), and so is their mending. What ends
/// it: as many failed samples in a row as [`SAMPLE_FAILURES_AT_MOST`], a
/// history directory that has gone, and a lock file removed or replaced.
fn run(args: &RunArgs, stdio: bool) -> Result<(), Ended> {
    // With `stdio`, what `store` holds is where to read history from.
    let mut store = args
        .store
        .as_ref()
        .filter(|_| !stdio)
        .map(open_store)
        .transpose()
        .map_err(|error| {
            if tm_store::is_refusal(&error) {
                Ended::Refused(error)
            } else {
                Ended::Failed(error)
            }
        })?;
    let reports = Reports::start();
    for line in store
        .iter()
        .flat_map(|store| rebuilt_lines(store.rebuilt()))
    {
        reports.say(line);
    }
    let (stopper, stop) = match stop_signal() {
        Ok(stop) => stop,
        Err(error) => {
            reports.finish();
            return Err(Ended::Failed(error));
        }
    };
    let mut probe = Probe::new(args.redact, args.interval);
    let mut budget = budget::Budget::new(args.cpu_budget_permille as f64 / 1000.0, args.interval);
    // The snapshot interval, stretched while over budget.
    let mut every = args.interval;
    // What live readers are served from.
    let live = Arc::new(live::Live::default());
    // Worked out once, here: a reader process is given it and no
    // environment to work it out from.
    let history = history_dir(
        args.store
            .as_ref()
            .and_then(|store| store.state_dir.as_deref()),
    );
    let state_dir = history
        .as_ref()
        .ok()
        .and_then(|dir| dir.parent())
        .map(Path::to_path_buf);
    let context = server::Context::new(
        Arc::clone(&live),
        state_dir.clone(),
        // A recorder told not to record has no history of its own to
        // answer from.
        (stdio || store.is_some()) && state_dir.is_some() && history.is_ok_and(|dir| dir.is_dir()),
        probe.mode(),
        args.redact,
        args.host_interval,
        args.interval,
    );
    // Removes the socket when the recorder ends.
    let mut _listening = None;
    if !stdio && args.socket {
        match paths::socket_path(|name| std::env::var_os(name)) {
            Some(path) => match socket::listen(&path, Arc::new(context)) {
                Ok(listening) => _listening = Some(listening),
                Err(error) => reports.say(format!(
                    "tmcore: not serving local clients ({}); recording goes on",
                    printable(&error.to_string())
                )),
            },
            None => reports.say(
                "tmcore: not serving local clients: neither $RUNTIME_DIRECTORY nor \
                 $XDG_RUNTIME_DIR is set; recording goes on"
                    .to_owned(),
            ),
        }
    } else if stdio {
        // The session ends when the client's end of standard input does,
        // or when writing to it fails.
        let stopper = stopper.clone();
        thread::spawn(move || {
            let ended = stopper.clone();
            let served = server::serve(&context, io::stdin(), io::stdout(), move || {
                let _ = ended.send(());
            });
            if let Err(error) = served
                && error.kind() != io::ErrorKind::BrokenPipe
            {
                let _ = writeln!(io::stderr(), "tmcore: {}", printable(&error.to_string()));
            }
            let _ = stopper.send(());
        });
    }
    let mut due = Instant::now();
    // The fast tier: the host's own figures, more often than snapshots.
    let mut host_due = due;
    let mut first_reading = true;
    // Snapshots too large to keep whole, as last reported, and when.
    let mut said = (Cut::default(), None::<Instant>);
    // History removed for its size, as last reported, and when.
    let mut said_removed = (Removed::default(), None::<Instant>);
    let mut sampling = Failing::new("taking a sample");
    let mut sampling_host = Failing::new("taking a host sample");
    let mut writing = Failing::new("writing history");
    let mut lock_lost = false;
    let outcome = loop {
        let now = Instant::now();
        if now >= host_due {
            match probe.sample_host() {
                Ok(sample) => {
                    sampling_host.worked(&reports);
                    if let Some(sample) = sample {
                        live.publish_host(sample);
                    }
                }
                // Not counted toward giving up: a machine whose host
                // files cannot be read fails its snapshots too.
                Err(error) => sampling_host.failed(&error, &reports),
            }
            host_due = next_due(host_due, args.host_interval);
        }
        if Instant::now() < due {
            match stop.recv_timeout(wait_for(due.min(host_due))) {
                Err(RecvTimeoutError::Timeout) => continue,
                Ok(()) | Err(RecvTimeoutError::Disconnected) => break Ok(()),
            }
        }
        let snapshot = match probe.sample() {
            Ok(snapshot) => {
                sampling.worked(&reports);
                snapshot
            }
            Err(error) => {
                sampling.failed(&error, &reports);
                if sampling.in_a_row >= SAMPLE_FAILURES_AT_MOST {
                    break Err(io::Error::new(
                        error.kind(),
                        format!(
                            "{SAMPLE_FAILURES_AT_MOST} samples in a row failed, the last with: {error}"
                        ),
                    ));
                }
                None
            }
        };
        if let Some(mut snapshot) = snapshot {
            if args.jsonl
                && let Err(error) = print_jsonl(&snapshot)
            {
                break Err(error);
            }
            let written_out = 'store: {
                let Some(store) = store.as_mut() else {
                    break 'store Ok(());
                };
                let written = store.written();
                match store.record(&mut snapshot) {
                    // Most snapshots are only held until their stretch
                    // ends: writing works when something was written.
                    Ok(()) if store.written() == written => {}
                    Ok(()) => {
                        writing.worked(&reports);
                        // Checked when it has written: a lock that was
                        // removed or replaced lets a second recorder in.
                        match store.holds_lock() {
                            Ok(true) => {}
                            Ok(false) => {
                                lock_lost = true;
                                break 'store Err(io::Error::other(
                                    "the history's lock file was removed or replaced, so \
                                     another recorder could be writing beside this one",
                                ));
                            }
                            Err(error) => break 'store Err(error),
                        }
                    }
                    // The directory has gone: nothing will be written
                    // until someone makes it again, and a recorder that
                    // makes it again would be one that kept no lock.
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {
                        break 'store Err(error);
                    }
                    Err(error) => writing.failed(&error, &reports),
                }
                Ok(())
            };
            // Shared, not copied: the store left it as it was.
            live.publish_snapshot(Arc::new(snapshot));
            if let Err(error) = written_out {
                break Err(error);
            }
        }
        report_cut(store.as_ref(), &mut said, false, &reports);
        report_removed(store.as_ref(), &mut said_removed, false, &reports);
        // A clock that cannot be read leaves the budget unchecked.
        if let Some(cpu) = process_cpu_time()
            && let Some(check) = budget.observe(probe.started.elapsed(), cpu)
            && check.now != check.was
        {
            every = budget::stretched(args.interval, budget.factor());
            reports.say(budget_line(check, every));
        }
        due = match first_reading {
            // The first snapshot comes a second after the baseline, not a
            // whole interval: a live reader wants one soon.
            true => next_due(due, every.min(Duration::from_secs(1))),
            false => next_due(due, every),
        };
        first_reading = false;
        match stop.recv_timeout(wait_for(due.min(host_due))) {
            Err(RecvTimeoutError::Timeout) => {}
            Ok(()) | Err(RecvTimeoutError::Disconnected) => break Ok(()),
        }
    };
    let flushed = match store.as_mut() {
        Some(store) if !lock_lost => store.flush(),
        _ => Ok(()),
    };
    // What was cut since the last report is said before leaving.
    report_cut(store.as_ref(), &mut said, true, &reports);
    report_removed(store.as_ref(), &mut said_removed, true, &reports);
    reports.finish();
    outcome.and(flushed).map_err(Ended::Failed)
}

/// What to say when the budget changes the intervals.
fn budget_line(check: budget::Check, every: Duration) -> String {
    let what = if check.now > check.was {
        "over its --cpu-budget, so samples less often"
    } else {
        "well within its --cpu-budget again, so samples more often"
    };
    format!(
        "tmcore: used {:.2}% of a CPU over the last minute or so; {what}: snapshots every {} s",
        check.used * 100.0,
        every.as_secs(),
    )
}

/// The processor time this process has used, all its threads together,
/// if the kernel will say.
fn process_cpu_time() -> Option<Duration> {
    use rustix::time::{ClockId, DynamicClockId, clock_gettime_dynamic};
    let time = clock_gettime_dynamic(DynamicClockId::Known(ClockId::ProcessCPUTime)).ok()?;
    Some(Duration::new(
        u64::try_from(time.tv_sec).ok()?,
        u32::try_from(time.tv_nsec).ok()?,
    ))
}

/// When a tier that was due at `due` is next due: one `interval` later,
/// or now if sampling overran that, rather than firing a burst to catch
/// up.
fn next_due(due: Instant, interval: Duration) -> Instant {
    let next = due + interval;
    next.max(Instant::now())
}

/// How long from now until `until`, or nothing if that has passed.
fn wait_for(until: Instant) -> Duration {
    until.saturating_duration_since(Instant::now())
}

/// How often at most `tmcore run` says that something keeps failing: a
/// little less than a minute, so that a write that fails at the end of
/// each minute (the default `--write-every`) is said each time, however
/// long its sample took.
const FAILED_REPORT_EVERY: Duration = Duration::from_secs(50);

/// One kind of thing that can fail while recording, and what has been
/// said of it.
struct Failing {
    what: &'static str,
    /// Failures since it last worked.
    in_a_row: u32,
    /// Failures since the recorder started.
    total: u64,
    /// When a failure of each kind was last said. Kept past its mending,
    /// so that one that fails and works by turns, or fails in two ways by
    /// turns, is said no more often than one that keeps failing. There
    /// are a few dozen kinds of error at most.
    said: Vec<(io::ErrorKind, Instant)>,
    /// Whether a failure since it last worked was said.
    said_since_worked: bool,
}

impl Failing {
    fn new(what: &'static str) -> Self {
        Self {
            what,
            in_a_row: 0,
            total: 0,
            said: Vec::new(),
            said_since_worked: false,
        }
    }

    fn failed(&mut self, error: &io::Error, reports: &Reports) {
        self.in_a_row = self.in_a_row.saturating_add(1);
        self.total += 1;
        // A failure of another kind than the one last said is news at
        // once: a full disk must not hide a run out of file descriptors.
        let kind = error.kind();
        let since_said = self
            .said
            .iter()
            .find(|(said, _)| *said == kind)
            .map(|(_, at)| at.elapsed());
        if let Some(line) = failed_line(self.what, error, self.total, since_said) {
            reports.say(line);
            self.said.retain(|(said, _)| *said != kind);
            self.said.push((kind, Instant::now()));
            self.said_since_worked = true;
        }
    }

    /// Called when it is known to have worked: for writing, when
    /// something was written, not when a snapshot was only held.
    fn worked(&mut self, reports: &Reports) {
        // Its mending is said if its failing was, so that a reader of the
        // log knows where the gap ends.
        if std::mem::take(&mut self.said_since_worked) {
            reports.say(format!(
                "tmcore: {} works again, after {} failure(s) in a row",
                self.what, self.in_a_row
            ));
        }
        self.in_a_row = 0;
    }
}

/// What to say about a failure, if anything: nothing when one of the same
/// kind was said less than [`FAILED_REPORT_EVERY`] ago.
fn failed_line(
    what: &str,
    error: &io::Error,
    total: u64,
    since_said: Option<Duration>,
) -> Option<String> {
    let quiet = since_said.is_some_and(|since| since < FAILED_REPORT_EVERY);
    (!quiet).then(|| {
        format!(
            "tmcore: {what} failed ({}); {total} such failure(s) since the start; \
             recording goes on",
            printable(&error.to_string())
        )
    })
}

/// How many reports may wait for standard error before more are dropped.
const REPORTS_QUEUED_AT_MOST: usize = 64;

/// Writes reports to standard error from a thread of its own, so that a
/// standard error nobody reads (a pipe left open, say) cannot stop the
/// recorder: once enough are waiting, more are dropped and counted, and
/// the count is said with the next one that fits.
struct Reports {
    queue: mpsc::SyncSender<String>,
    done: mpsc::Receiver<()>,
    dropped: std::cell::Cell<u64>,
}

impl Reports {
    fn start() -> Self {
        let (queue, waiting) = mpsc::sync_channel::<String>(REPORTS_QUEUED_AT_MOST);
        let (finished, done) = mpsc::channel();
        thread::spawn(move || {
            for line in waiting {
                // Recording goes on whether or not anyone reads standard
                // error.
                let _ = writeln!(io::stderr(), "{line}");
            }
            let _ = finished.send(());
        });
        Self {
            queue,
            done,
            dropped: std::cell::Cell::new(0),
        }
    }

    fn say(&self, line: String) {
        let line = match self.dropped.get() {
            0 => line,
            dropped => format!(
                "tmcore: {dropped} report(s) were dropped, as standard error was not being read\n{line}"
            ),
        };
        match self.queue.try_send(line) {
            Ok(()) => self.dropped.set(0),
            Err(_) => self.dropped.set(self.dropped.get() + 1),
        }
    }

    /// Lets what is waiting be written, for a second at most: a standard
    /// error that is not being read must not hold up the exit either.
    fn finish(self) {
        let Self {
            queue,
            done,
            dropped,
        } = self;
        if dropped.get() > 0 {
            let _ = queue.try_send(format!(
                "tmcore: {} report(s) were dropped, as standard error was not being read",
                dropped.get()
            ));
        }
        drop(queue);
        let _ = done.recv_timeout(Duration::from_secs(1));
    }
}

/// How often at most `tmcore run` says that snapshots were cut.
const CUT_REPORT_EVERY: Duration = Duration::from_secs(60);

/// Says on standard error that snapshots were too large to keep whole: at
/// most once a minute while recording, and once more at the end (`last`)
/// if the counts have risen since. A stored snapshot that lacks its text
/// says so itself; one that was not kept at all would otherwise look like
/// data that has aged out.
fn report_cut(
    store: Option<&Store>,
    said: &mut (Cut, Option<Instant>),
    last: bool,
    reports: &Reports,
) {
    let Some(cut) = store.map(Store::snapshots_cut) else {
        return;
    };
    let since_said = said.1.filter(|_| !last).map(|at| at.elapsed());
    if let Some(line) = cut_line(cut, said.0, since_said) {
        reports.say(line);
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
fn report_removed(
    store: Option<&Store>,
    said: &mut (Removed, Option<Instant>),
    last: bool,
    reports: &Reports,
) {
    let Some(removed) = store.map(Store::removed_for_size) else {
        return;
    };
    let since_said = said.1.filter(|_| !last).map(|at| at.elapsed());
    if let Some(line) = removed_line(removed, said.0, since_said) {
        reports.say(line);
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

/// Prints a snapshot as one line of JSON.
fn print_jsonl(snapshot: &Snapshot) -> io::Result<()> {
    print_json(snapshot, false)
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
fn stop_signal() -> io::Result<(mpsc::Sender<()>, mpsc::Receiver<()>)> {
    use signal_hook::consts::{SIGHUP, SIGINT, SIGQUIT, SIGTERM};
    let mut signals = signal_hook::iterator::Signals::new([SIGINT, SIGTERM, SIGHUP, SIGQUIT])?;
    let (sender, receiver) = mpsc::channel();
    let stopper = sender.clone();
    thread::spawn(move || {
        if signals.forever().next().is_some() {
            let _ = sender.send(());
        }
    });
    Ok((stopper, receiver))
}

/// A sampler bound to this machine and its clocks.
struct Probe {
    sampler: Sampler,
    source: LocalFs,
    started: Instant,
    mode: Mode,
}

/// How often the slow tier comes round: the facts about a process that
/// rarely change (its owner, command line and cgroup) and the host's
/// names are read again about this often, or at every snapshot when the
/// interval is longer.
const SLOW_TIER: Duration = Duration::from_secs(60);

impl Probe {
    /// A probe that takes a snapshot every `interval`.
    fn new(redact: bool, interval: Duration) -> Self {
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
            identity_refresh: slow_tier_readings(interval),
            ..Options::default()
        };
        Self {
            mode: facts.mode,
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

    fn mode(&self) -> Mode {
        self.mode
    }

    fn sample_host(&mut self) -> io::Result<Option<tm_schema::HostSample>> {
        self.sampler
            .sample_host(&self.source, wall_ms(), self.started.elapsed())
            .map_err(io::Error::other)
    }
}

/// In how many snapshots taken every `interval` the slow tier comes round
/// once: [`SLOW_TIER`] divided by the interval, rounded up, and at least
/// one. Twelve at the default of five seconds.
fn slow_tier_readings(interval: Duration) -> u32 {
    let millis = interval.as_millis().max(1);
    u32::try_from(SLOW_TIER.as_millis().div_ceil(millis))
        .unwrap_or(u32::MAX)
        .max(1)
}

/// Limits a reader process: its address space to
/// [`server::READER_MEMORY_MB`] (the soft limit, within the hard one), and
/// its life to [`server::READER_TIME`], after which it ends itself, so
/// that a reader whose server has gone does not linger.
fn limit_reader() -> io::Result<()> {
    use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};
    let wanted = server::READER_MEMORY_MB << 20;
    let hard = getrlimit(Resource::As).maximum;
    let soft = hard.map_or(wanted, |hard| hard.min(wanted));
    setrlimit(
        Resource::As,
        Rlimit {
            current: Some(soft),
            maximum: hard,
        },
    )?;
    thread::spawn(|| {
        thread::sleep(server::READER_TIME);
        let _ = writeln!(io::stderr(), "tmcore: the reader took too long");
        std::process::exit(1);
    });
    Ok(())
}

/// Milliseconds since the Unix epoch.
fn wall_ms() -> u64 {
    SystemTime::UNIX_EPOCH.elapsed().map_or(0, |since| {
        u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
    })
}

/// Prints a value as JSON and a newline, written out as it is made: the
/// whole of it is never held as text, which for a snapshot from history
/// can be tens of megabytes beside the snapshot itself.
fn print_json(value: &impl Serialize, pretty: bool) -> io::Result<()> {
    let mut out = TerminalSafe::new(io::BufWriter::new(io::stdout().lock()));
    let written = if pretty {
        serde_json::to_writer_pretty(&mut out, value)
    } else {
        serde_json::to_writer(&mut out, value)
    };
    // A closed pipe is still a closed pipe once serde_json has wrapped it.
    written.map_err(|error| match error.io_error_kind() {
        Some(kind) => io::Error::new(kind, error),
        None => io::Error::other(error),
    })?;
    out.write_all(b"\n")?;
    out.flush()
}

/// Passes JSON on with what [`terminal_safe`] escapes escaped, as it is
/// written. A character that a write leaves unfinished waits for the
/// rest of it.
struct TerminalSafe<W: Write> {
    inner: W,
    pending: Vec<u8>,
}

impl<W: Write> TerminalSafe<W> {
    fn new(inner: W) -> Self {
        Self {
            inner,
            pending: Vec::new(),
        }
    }

    fn pass(&mut self, text: &str) -> io::Result<()> {
        if text.contains(steers_terminal) {
            self.inner
                .write_all(terminal_safe(text.to_owned()).as_bytes())
        } else {
            self.inner.write_all(text.as_bytes())
        }
    }
}

impl<W: Write> Write for TerminalSafe<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.pending.extend_from_slice(buf);
        let mut pending = std::mem::take(&mut self.pending);
        let mut from = 0;
        loop {
            match std::str::from_utf8(&pending[from..]) {
                Ok(text) => {
                    self.pass(text)?;
                    from = pending.len();
                    break;
                }
                Err(error) => {
                    let valid = from + error.valid_up_to();
                    // Checked as valid just now.
                    self.pass(std::str::from_utf8(&pending[from..valid]).unwrap_or_default())?;
                    match error.error_len() {
                        // Not text: serde_json writes none, so this is not
                        // a character to steer anything; passed as it is.
                        Some(bad) => {
                            self.inner.write_all(&pending[valid..valid + bad])?;
                            from = valid + bad;
                        }
                        // Unfinished: kept for the next write.
                        None => {
                            from = valid;
                            break;
                        }
                    }
                }
            }
        }
        pending.drain(..from);
        self.pending = pending;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        let pending = std::mem::take(&mut self.pending);
        self.inner.write_all(&pending)?;
        self.inner.flush()
    }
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

/// The exit status of a recorder that could not open its history: the
/// directory was refused or another recorder has it. The shipped unit
/// names it, and 2, in `RestartPreventExitStatus=`: starting again would
/// meet the same.
const REFUSED: u8 = 3;

/// Reports a history that could not be opened for recording.
fn refused(error: &io::Error) -> ExitCode {
    let _ = writeln!(io::stderr(), "tmcore: {}", printable(&error.to_string()));
    ExitCode::from(REFUSED)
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
    fn the_slow_tier_comes_round_about_once_a_minute_or_at_every_longer_interval() {
        let secs = Duration::from_secs;
        assert_eq!(slow_tier_readings(secs(5)), 12);
        assert_eq!(slow_tier_readings(secs(1)), 60);
        assert_eq!(slow_tier_readings(secs(7)), 9);
        assert_eq!(slow_tier_readings(secs(60)), 1);
        assert_eq!(slow_tier_readings(secs(300)), 1);
        assert_eq!(slow_tier_readings(Duration::ZERO), 60_000);
    }

    #[test]
    fn a_change_of_budget_is_said_with_the_new_intervals() {
        let secs = Duration::from_secs;
        let check = |was, now| budget::Check {
            used: 0.0123,
            was,
            now,
        };
        let line = budget_line(check(0, 1), secs(10));
        assert!(line.contains("used 1.23% of a CPU"), "{line}");
        assert!(line.contains("samples less often"), "{line}");
        assert!(line.contains("snapshots every 10 s"), "{line}");
        assert!(budget_line(check(2, 1), secs(10)).contains("more often"));
    }

    #[test]
    fn the_processor_time_used_goes_up_with_work() {
        let before = process_cpu_time().unwrap();
        let mut x = 0u64;
        let deadline = Instant::now() + Duration::from_secs(10);
        while process_cpu_time().unwrap() == before && Instant::now() < deadline {
            x = std::hint::black_box(x.wrapping_add(1));
        }
        assert!(process_cpu_time().unwrap() > before);
    }

    #[test]
    fn a_tier_that_overran_carries_on_from_now() {
        let interval = Duration::from_secs(1);
        let now = Instant::now();
        // On time: one interval after it was due.
        assert_eq!(next_due(now, interval), now + interval);
        // Overran by several intervals: due now, not a burst to catch up.
        let long_ago = now.checked_sub(Duration::from_secs(10)).unwrap();
        let next = next_due(long_ago, interval);
        assert!(next >= now && next < now + interval);
        assert_eq!(wait_for(long_ago), Duration::ZERO);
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

    /// Reports that queue up to `room` lines with nothing writing them,
    /// and the end the test reads them from.
    fn unread_reports(room: usize) -> (Reports, mpsc::Receiver<String>) {
        let (queue, waiting) = mpsc::sync_channel(room);
        let (_finished, done) = mpsc::channel();
        let reports = Reports {
            queue,
            done,
            dropped: std::cell::Cell::new(0),
        };
        (reports, waiting)
    }

    #[test]
    fn failures_are_said_about_once_a_minute_per_kind_and_their_mending_once() {
        let (reports, waiting) = unread_reports(16);
        let mut writing = Failing::new("writing history");
        let full = io::Error::other("No space left on device");

        writing.failed(&full, &reports);
        writing.failed(&full, &reports);
        writing.worked(&reports);
        writing.worked(&reports);

        let said: Vec<String> = waiting.try_iter().collect();
        assert_eq!(said.len(), 2, "{said:?}");
        assert!(
            said[0].contains("writing history failed (No space left on device)"),
            "{said:?}"
        );
        assert!(
            said[0].contains("1 such failure(s) since the start"),
            "{said:?}"
        );
        assert!(said[0].contains("recording goes on"), "{said:?}");
        assert!(
            said[1].contains("works again, after 2 failure(s) in a row"),
            "{said:?}"
        );
        assert_eq!((writing.in_a_row, writing.total), (0, 2));

        // One that fails and works by turns is said once, mended once,
        // and then quiet until the time is up.
        writing.failed(&full, &reports);
        writing.worked(&reports);
        assert_eq!(waiting.try_iter().count(), 0);
        // A failure of another kind is said at once, and so its mending.
        let files = io::Error::new(io::ErrorKind::QuotaExceeded, "Too many open files");
        writing.failed(&files, &reports);
        writing.worked(&reports);
        let said: Vec<String> = waiting.try_iter().collect();
        assert_eq!(said.len(), 2, "{said:?}");
        assert!(said[0].contains("(Too many open files)"), "{said:?}");
        assert!(said[1].contains("works again"), "{said:?}");
        // Two kinds by turns: each is quiet until its own time is up.
        writing.failed(&full, &reports);
        writing.failed(&files, &reports);
        writing.failed(&full, &reports);
        assert_eq!(waiting.try_iter().count(), 0);

        // A failure that was not said has no mending to say.
        let mut sampling = Failing::new("taking a sample");
        sampling.worked(&reports);
        assert_eq!(waiting.try_iter().count(), 0);

        // Quiet for a little less than a minute, so that a failure at the
        // end of each minute is said each time; then the running total.
        assert_eq!(FAILED_REPORT_EVERY, Duration::from_secs(50));
        let every = FAILED_REPORT_EVERY;
        assert_eq!(
            failed_line("x", &full, 3, Some(every - Duration::from_millis(1))),
            None
        );
        let line = failed_line("x", &full, 3, Some(every)).unwrap();
        assert!(line.contains("3 such failure(s)"), "{line}");
        // The reason cannot steer the terminal.
        let line = failed_line("x", &io::Error::other("\u{1b}[2J"), 1, None).unwrap();
        assert!(line.contains("\\u{1b}[2J"), "{line}");
    }

    #[test]
    fn reports_nobody_reads_are_dropped_and_counted_and_never_wait() {
        let (reports, waiting) = unread_reports(2);

        for n in 0..5 {
            reports.say(format!("report {n}"));
        }
        // Two fit; three were dropped, without waiting for room.
        assert_eq!(reports.dropped.get(), 3);
        assert_eq!(waiting.recv().unwrap(), "report 0");
        assert_eq!(waiting.recv().unwrap(), "report 1");

        // The next that fits says how many went before it.
        reports.say("report 5".into());
        let line = waiting.recv().unwrap();
        assert!(
            line.starts_with("tmcore: 3 report(s) were dropped"),
            "{line}"
        );
        assert!(line.ends_with("\nreport 5"), "{line}");
        assert_eq!(reports.dropped.get(), 0);

        // What was dropped last is said at the end, if there is room.
        for n in 6..9 {
            reports.say(format!("report {n}"));
        }
        assert_eq!(waiting.recv().unwrap(), "report 6");
        reports.finish();
        let said: Vec<String> = waiting.try_iter().collect();
        assert_eq!(said.len(), 2, "{said:?}");
        assert_eq!(said[0], "report 7");
        assert!(said[1].contains("1 report(s) were dropped"), "{said:?}");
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
    fn json_written_in_pieces_is_escaped_as_a_whole_would_be() {
        let name = "a\u{9b}b\u{202e}c é 名 😀\u{e0041}";
        let json = serde_json::to_string(&name).unwrap();
        let whole = terminal_safe(json.clone());
        // Every way of cutting it in two, through characters too.
        for cut in 0..=json.len() {
            let mut out = TerminalSafe::new(Vec::new());
            out.write_all(&json.as_bytes()[..cut]).unwrap();
            out.write_all(&json.as_bytes()[cut..]).unwrap();
            out.flush().unwrap();
            assert_eq!(String::from_utf8(out.inner).unwrap(), whole, "cut at {cut}");
        }
        // A byte at a time.
        let mut out = TerminalSafe::new(Vec::new());
        for byte in json.as_bytes() {
            out.write_all(std::slice::from_ref(byte)).unwrap();
        }
        out.flush().unwrap();
        assert_eq!(String::from_utf8(out.inner).unwrap(), whole);
    }

    #[test]
    fn ordinary_json_is_left_alone() {
        let json = r#"{"name":"bash","cmdline":["bash","-c","echo \u001b[31m é"]}"#;

        assert_eq!(terminal_safe(json.to_owned()), json);
    }
}
