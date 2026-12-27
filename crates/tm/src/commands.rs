// SPDX-License-Identifier: GPL-3.0-or-later
//! What each command asks the hosts, and how the answers are printed.

use std::io::{self, Read, Write};
use std::path::Path;
use std::time::Duration;

use serde::Serialize;
use tm_analyze::Diagnosis;
use tm_analyze::status::{self, Status};
use tm_client::Error;
use tm_client::hosts::{self, Host, Origin};
use tm_client::rules::{Masking, Settings};
use tm_client::session::{HistoryInfo, Session, Via, each};
use tm_client::why::moment_of;
use tm_schema::text::{TerminalSafe, printable};
use tm_schema::{Cgroup, Event, HistoryPoint, Process, RollupCgroup, RollupProcess, Snapshot};

use crate::args::{self, Ask, Command, What, Whom};
use crate::diagnosis;
use crate::format::{bytes, clean, clip, cpu, duration, number, percent, share};
use crate::table::{Align, Table};
use crate::users::Users;
use crate::view::{self, Beside, By, Moment, Proc};
use crate::{Setup, Terminal, tui};

/// How long one host may take. Reaching one takes ssh up to 15 s, a host
/// without tmcore is reached twice, and the probe takes a second or two
/// (much longer on a crowded or slow host).
const HOST_TIME: Duration = Duration::from_secs(60);
/// Largest `~/.ssh/config` read.
const MAX_SSH_CONFIG_BYTES: u64 = 1 << 20;

/// Runs a command. False if a host could not be asked: that has been said
/// on `err`, and the others' answers printed.
pub fn run(
    command: Command,
    setup: &Setup,
    terminal: &Terminal,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> io::Result<bool> {
    let ask = match command {
        Command::Help => {
            write!(out, "{}", args::USAGE)?;
            return Ok(true);
        }
        Command::Version => {
            writeln!(
                out,
                "tm {} (schema v{})",
                env!("CARGO_PKG_VERSION"),
                tm_schema::SCHEMA_VERSION
            )?;
            return Ok(true);
        }
        Command::Live {
            whom,
            at_ms,
            redact,
        } => {
            if !terminal.interactive {
                return Err(io::Error::other(
                    "the live view needs a terminal; tm --help has the commands that do not",
                ));
            }
            let start = live(&whom, setup, at_ms, masking(setup, redact)?)?;
            tui::run(start, setup, terminal.color)?;
            return Ok(true);
        }
        Command::Ask(ask) => ask,
    };
    let Ask {
        what,
        whom,
        json,
        redact,
    } = ask;
    let mut page = Page {
        setup,
        masking: masking(setup, redact)?,
        terminal,
        json,
        out,
        err,
        all_answered: true,
    };
    if let What::Hosts { check } = what {
        page.hosts(&whom, check)?;
        return Ok(page.all_answered);
    }
    let asked = chosen(&whom, setup)?;
    let many = asked.len() > 1;
    match what {
        What::Overview { at_ms } => {
            let answers = page.points(&asked, at_ms);
            page.overview(answers, many)?;
        }
        What::Why { at_ms } => {
            let answers = page.ask(&asked, move |session| session.why(at_ms));
            page.why(answers, at_ms.is_none(), many)?;
        }
        What::Processes {
            at_ms,
            by,
            most,
            pattern,
            full,
        } => {
            let pattern = pattern.map(|pattern| pattern.to_lowercase());
            for (host, answer) in page.points(&asked, at_ms) {
                let Some(answer) = page.answered(&host, answer)? else {
                    continue;
                };
                page.processes(&host, answer, by, most, pattern.as_deref(), full, many)?;
            }
        }
        What::Cgroups { at_ms, by, most } => {
            for (host, answer) in page.points(&asked, at_ms) {
                let Some(answer) = page.answered(&host, answer)? else {
                    continue;
                };
                page.cgroups(&host, answer, by, most, many)?;
            }
        }
        What::Events { since_ms, until_ms } => {
            let answers = page.ask(&asked, move |session| {
                session.events(Some(since_ms), until_ms)
            });
            page.events(answers, many)?;
        }
        What::History => {
            let answers = page.ask(&asked, Session::history_info);
            page.history(answers)?;
        }
        What::Hosts { .. } => {}
    }
    Ok(page.all_answered)
}

/// How command lines are masked: as the user's file says for the terminal,
/// or not at all if that was asked for.
fn masking(setup: &Setup, redact: bool) -> io::Result<Masking> {
    if redact {
        Ok(Settings::read(setup.redact.as_deref())?.terminal())
    } else {
        Ok(Masking::plain())
    }
}

/// What the live view starts with: the hosts asked for, reached at once,
/// and after them those of tm's own list, to switch to.
fn live(
    whom: &Whom,
    setup: &Setup,
    at_ms: Option<u64>,
    masking: Masking,
) -> io::Result<tui::Start> {
    let mut hosts = chosen(whom, setup)?;
    let open = hosts.len().min(tm_client::session::AT_ONCE);
    // If it was needed for what was asked for, that has failed already.
    let (list, list_error) = match own_list(setup) {
        Ok(list) => (list, None),
        Err(error) => (Vec::new(), Some(error.to_string())),
    };
    for mut host in [Host::Local].into_iter().chain(list) {
        if let Host::Ssh { agentless, .. } = &mut host {
            *agentless |= whom.agentless;
        }
        if !hosts.iter().any(|other| other.name() == host.name()) {
            hosts.push(host);
        }
    }
    Ok(tui::Start {
        hosts,
        open,
        at_ms,
        masking,
        list_error,
    })
}

/// The hosts a command is for, once each.
pub fn chosen(whom: &Whom, setup: &Setup) -> io::Result<Vec<Host>> {
    // Not read for this machine alone: a slip in it is no reason not to
    // show that.
    let others = whom.hosts.iter().any(|name| name != Host::Local.name());
    let list = if whom.all || others {
        own_list(setup)?
    } else {
        Vec::new()
    };
    let mut chosen: Vec<Host> = Vec::new();
    if whom.all {
        chosen.push(Host::Local);
        chosen.extend(list.iter().cloned());
    }
    for name in &whom.hosts {
        // As the list has it, if it does: it may be agentless there.
        let listed = list.iter().find(|host| host.name() == name).cloned();
        chosen.push(match listed {
            Some(host) => host,
            None => Host::named(name, false).map_err(io::Error::other)?,
        });
    }
    if chosen.is_empty() {
        chosen.push(Host::Local);
    }
    let mut once: Vec<Host> = Vec::new();
    for mut host in chosen {
        if let Host::Ssh { agentless, .. } = &mut host {
            *agentless |= whom.agentless;
        }
        if !once.iter().any(|other| other.name() == host.name()) {
            once.push(host);
        }
    }
    Ok(once)
}

fn own_list(setup: &Setup) -> io::Result<Vec<Host>> {
    match &setup.hosts {
        Some(path) => hosts::read_list(path).map_err(io::Error::other),
        None => Ok(Vec::new()),
    }
}

/// Every host known, and where from.
pub fn known(setup: &Setup) -> io::Result<Vec<(Host, Origin)>> {
    let ssh_config = setup.ssh_config.as_deref().map(read_ssh_config);
    Ok(hosts::known(
        own_list(setup)?,
        &ssh_config.transpose()?.unwrap_or_default(),
    ))
}

fn read_ssh_config(path: &Path) -> io::Result<String> {
    let named =
        |error: io::Error| io::Error::new(error.kind(), format!("{}: {error}", path.display()));
    let mut bytes = Vec::new();
    match std::fs::File::open(path) {
        Ok(file) => file
            .take(MAX_SSH_CONFIG_BYTES)
            .read_to_end(&mut bytes)
            .map_err(named)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(String::new()),
        Err(error) => return Err(named(error)),
    };
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// A host's state as it came, now or then, and how it is shown.
struct Answer {
    point: Point,
    /// What a summary does not say itself.
    beside: Beside,
}

enum Point {
    Now(Box<Snapshot>),
    Then(Box<HistoryPoint>),
}

impl Answer {
    fn moment(&self) -> Result<Moment, Error> {
        match &self.point {
            Point::Now(snapshot) => Ok(Moment::of_snapshot((**snapshot).clone())),
            Point::Then(point) => moment_of((**point).clone(), self.beside.clone()),
        }
    }

    /// The snapshot, if it is one.
    fn snapshot(&self) -> Option<&Snapshot> {
        match &self.point {
            Point::Now(snapshot) => Some(snapshot),
            Point::Then(point) => point.snapshot.as_ref(),
        }
    }
}

type Answers<T> = Vec<(Host, Result<T, Error>)>;

/// Where a command's answer is written.
struct Page<'a> {
    setup: &'a Setup,
    masking: Masking,
    terminal: &'a Terminal,
    json: bool,
    out: &'a mut dyn Write,
    err: &'a mut dyn Write,
    all_answered: bool,
}

/// What `--json` prints for a host that could not be asked.
#[derive(Serialize)]
struct Failed<'a> {
    host: &'a str,
    error: String,
}

impl Page<'_> {
    /// Opens a session with each host and asks it.
    fn ask<T: Send + 'static>(
        &self,
        asked: &[Host],
        ask: impl Fn(&mut Session) -> Result<T, Error> + Send + Sync + 'static,
    ) -> Answers<T> {
        let (ways, masking) = (self.setup.ways.clone(), self.masking.clone());
        let answers = each(asked, HOST_TIME, move |host, leash| {
            ask(&mut Session::open(host, &ways, &masking, leash)?)
        });
        asked.iter().cloned().zip(answers).collect()
    }

    /// Each host as it is now, or was at `at_ms`.
    fn points(&self, asked: &[Host], at_ms: Option<u64>) -> Answers<Answer> {
        self.ask(asked, move |session| {
            Ok(match at_ms {
                None => Answer {
                    point: Point::Now(Box::new(session.snapshot()?)),
                    beside: Beside::default(),
                },
                Some(at_ms) => {
                    let point = session.at(at_ms)?;
                    let beside = session.beside(&point, None);
                    Answer {
                        point: Point::Then(Box::new(point)),
                        beside,
                    }
                }
            })
        })
    }

    /// The answer, or `None` once the error in its place has been said.
    fn answered<T>(&mut self, host: &Host, answer: Result<T, Error>) -> io::Result<Option<T>> {
        match answer {
            Ok(answer) => Ok(Some(answer)),
            Err(error) => {
                self.failed(host, &error)?;
                Ok(None)
            }
        }
    }

    fn failed(&mut self, host: &Host, error: &Error) -> io::Result<()> {
        self.all_answered = false;
        if self.json {
            self.line(&Failed {
                host: host.name(),
                error: error.to_string(),
            })?;
        }
        // In order with what is on the same terminal.
        self.out.flush()?;
        let _ = writeln!(
            self.err,
            "tm: {}: {}",
            host.name(),
            printable(&error.to_string())
        );
        Ok(())
    }

    /// One line of JSON.
    fn line(&mut self, value: &impl Serialize) -> io::Result<()> {
        let mut out = TerminalSafe::new(&mut *self.out);
        serde_json::to_writer(&mut out, value).map_err(|error| match error.io_error_kind() {
            Some(kind) => io::Error::new(kind, error),
            None => io::Error::other(error),
        })?;
        out.write_all(b"\n")
    }

    fn table(&mut self, table: &Table) -> io::Result<()> {
        table.write(&mut *self.out, self.terminal.width)
    }

    /// A line of the page, cut to the terminal.
    fn text(&mut self, line: &str) -> io::Result<()> {
        match self.terminal.width {
            Some(most) => writeln!(self.out, "{}", clip(line, most)),
            None => writeln!(self.out, "{line}"),
        }
    }

    /// The host and the time, above a list.
    fn heading(&mut self, host: &Host, moment: &Moment, many: bool) -> io::Result<()> {
        if many {
            self.text(&format!("{}  {}", host.name(), self.when(moment)))
        } else if moment.summary {
            self.text(&self.when(moment))
        } else {
            Ok(())
        }
    }

    fn when(&self, moment: &Moment) -> String {
        let clock = &self.setup.clock;
        if moment.summary {
            format!(
                "{} to {}, summary",
                clock.show(moment.at_ms.saturating_sub(moment.window_ms)),
                clock.show(moment.at_ms)
            )
        } else {
            format!(
                "{}, over {}",
                clock.show(moment.at_ms),
                duration(moment.window_ms)
            )
        }
    }

    fn colored(&self, status: Status) -> String {
        let code = match status {
            Status::Ok => 32,
            Status::Busy => 33,
            Status::Degraded => 31,
        };
        if self.terminal.color {
            format!("\x1b[{code}m{}\x1b[0m", status.word())
        } else {
            status.word().to_owned()
        }
    }

    fn overview(&mut self, answers: Answers<Answer>, many: bool) -> io::Result<()> {
        let mut table = Table::new(&[
            ("HOST", Align::Left),
            ("STATUS", Align::Left),
            ("CPU", Align::Right),
            ("MEMORY", Align::Right),
            ("SWAP", Align::Right),
            ("LOAD", Align::Right),
            ("CPUS", Align::Right),
            ("PROCESSES", Align::Right),
            ("WHY", Align::Left),
        ]);
        let mut rows = false;
        for (host, answer) in answers {
            let Some(answer) = self.answered(&host, answer)? else {
                continue;
            };
            let Some(moment) = self.answered(&host, answer.moment())? else {
                continue;
            };
            let (status, why) = status::of(&moment);
            if self.json {
                self.line(&overview_json(&host, &answer, status, &why))?;
            } else if many {
                rows = true;
                let machine = moment.machine.as_ref();
                let or_dash = |text: Option<String>| text.unwrap_or_else(|| "-".into());
                table.row(vec![
                    host.name().to_owned(),
                    status.word().to_owned(),
                    percent(moment.cpu),
                    or_dash(
                        moment
                            .memory_available_share()
                            .map(|left| percent(1.0 - left)),
                    ),
                    or_dash(
                        machine
                            .filter(|machine| machine.swap_total > 0)
                            .map(|machine| percent(share(moment.swap_used, machine.swap_total))),
                    ),
                    number(moment.load1, 2),
                    or_dash(moment.cpus().map(|cpus| cpus.to_string())),
                    if moment.summary {
                        "-".into()
                    } else {
                        moment.processes.len().to_string()
                    },
                    why.join(", "),
                ]);
            } else {
                self.one_host(&moment, status, &why)?;
            }
        }
        if rows { self.table(&table) } else { Ok(()) }
    }

    fn why(&mut self, answers: Answers<Diagnosis>, live: bool, many: bool) -> io::Result<()> {
        #[derive(Serialize)]
        struct Line<'a> {
            host: &'a str,
            #[serde(flatten)]
            diagnosis: &'a Diagnosis,
        }
        let mut first = true;
        for (host, answer) in answers {
            let Some(diagnosis) = self.answered(&host, answer)? else {
                continue;
            };
            if self.json {
                let host = host.name();
                let diagnosis = &diagnosis;
                self.line(&Line { host, diagnosis })?;
                continue;
            }
            if !std::mem::take(&mut first) {
                writeln!(self.out)?;
            }
            let clock = self.setup.clock.clone();
            let width = self.terminal.width;
            let name = match many {
                true => format!("{}  ", host.name()),
                false => String::new(),
            };
            let summary = match diagnosis.summary {
                true => ", the worst of a minute's summary",
                false => "",
            };
            // The color codes take no columns, but clip counts them: this
            // line is not cut.
            writeln!(
                self.out,
                "{name}{}  {}{summary}",
                self.colored(diagnosis.status),
                clock.show(diagnosis.at_ms),
            )?;
            if let Some(asked_ms) = diagnosis.asked_ms {
                let asked = clock.show(asked_ms);
                self.text(&format!("The nearest to {asked} that shows what was wrong"))?;
            }
            for said in diagnosis::lines(&diagnosis, &clock, live, usize::MAX, width) {
                self.text(&said.text)?;
            }
        }
        Ok(())
    }

    /// One host's overview.
    fn one_host(&mut self, moment: &Moment, status: Status, why: &[String]) -> io::Result<()> {
        let machine = moment.machine.as_ref();
        let mut lines: Vec<(&str, String)> = Vec::new();
        let mut word = self.colored(status);
        if !why.is_empty() {
            word = format!("{word}  {}", why.join(", "));
        }
        lines.push(("Status", word));
        if let Some(machine) = machine {
            let system = [machine.os.as_deref().unwrap_or("Linux"), &machine.kernel];
            lines.push((
                "Host",
                format!(
                    "{}  {}  {}",
                    clean(&machine.hostname),
                    clean(&system.join(", ")),
                    clean(&machine.arch)
                ),
            ));
            if !moment.summary {
                let up = moment.at_ms.saturating_sub(machine.boot_ms);
                lines.push(("Up", duration(up)));
            }
        }
        lines.push(("Taken", self.when(moment)));
        let load = [Some(moment.load1), moment.load5, moment.load15]
            .into_iter()
            .flatten()
            .map(|load| number(load, 2))
            .collect::<Vec<_>>()
            .join(" ");
        let cpus = machine.map_or(String::new(), |machine| {
            format!("  of {} CPUs", machine.cpus)
        });
        lines.push(("CPU", format!("{}{cpus}, load {load}", percent(moment.cpu))));
        lines.push(match machine {
            Some(machine) => {
                let used = machine.memory_total.saturating_sub(moment.memory_available);
                let share = percent(share(used, machine.memory_total));
                let total = bytes(machine.memory_total);
                ("Memory", format!("{share}  {} of {total}", bytes(used)))
            }
            None => (
                "Memory",
                format!("{} available", bytes(moment.memory_available)),
            ),
        });
        match machine {
            Some(machine) if machine.swap_total == 0 => {}
            Some(machine) => {
                let share = percent(share(moment.swap_used, machine.swap_total));
                let (used, total) = (bytes(moment.swap_used), bytes(machine.swap_total));
                lines.push(("Swap", format!("{share}  {used} of {total}")));
            }
            None => lines.push(("Swap", bytes(moment.swap_used))),
        }
        let pressure = &moment.pressure;
        let waiting: Vec<String> = [
            ("CPU", pressure.cpu),
            ("memory", pressure.memory),
            ("I/O", pressure.io),
        ]
        .into_iter()
        .filter_map(|(what, share)| Some(format!("{what} {}", percent(share?))))
        .collect();
        if !waiting.is_empty() {
            lines.push(("Pressure", waiting.join(", ")));
        }
        if !moment.summary {
            lines.push(("Processes", moment.processes.len().to_string()));
        }
        for (name, value) in lines {
            // The color codes take no columns, but clip counts none: only
            // the status line has them, and it is not cut.
            if name == "Status" {
                writeln!(self.out, "{name:<11}{value}")?;
            } else {
                self.text(&format!("{name:<11}{value}"))?;
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn processes(
        &mut self,
        host: &Host,
        answer: Answer,
        by: By,
        most: Option<usize>,
        pattern: Option<&str>,
        full: bool,
        many: bool,
    ) -> io::Result<()> {
        let Some(mut moment) = self.answered(host, answer.moment())? else {
            return Ok(());
        };
        view::sort_processes(&mut moment.processes, by);
        if let Some(pattern) = pattern {
            moment.processes.retain(|process| process.matches(pattern));
        }
        moment.processes.truncate(most.unwrap_or(usize::MAX));
        if self.json {
            return self.processes_json(host, &answer, &moment);
        }
        self.heading(host, &moment, many)?;
        let users = match host {
            Host::Local => Users::of_this_machine(),
            Host::Ssh { .. } => Users::default(),
        };
        let mut columns = vec![
            ("PID", Align::Right),
            ("USER", Align::Left),
            ("CPU%", Align::Right),
            ("CPUS", Align::Right),
            ("MEMORY", Align::Right),
            ("READ/s", Align::Right),
            ("WRITE/s", Align::Right),
        ];
        if full {
            columns.extend([("STATE", Align::Left), ("THREADS", Align::Right)]);
        }
        columns.push(("COMMAND", Align::Left));
        let mut table = Table::new(&columns);
        let or_dash = |value: Option<String>| value.unwrap_or_else(|| "-".into());
        for process in &moment.processes {
            let (share, beside) = cpu(process.cpu, moment.cpus());
            let mut row = vec![
                process.pid.to_string(),
                clean(&users.name(process.uid)),
                share,
                beside,
                bytes(process.memory),
                or_dash(process.read.map(bytes)),
                or_dash(process.write.map(bytes)),
            ];
            if full {
                row.push(state(process).to_owned());
                row.push(or_dash(process.threads.map(|threads| threads.to_string())));
            }
            row.push(clean(&if full {
                process.command()
            } else {
                process.name.clone()
            }));
            table.row(row);
        }
        self.table(&table)
    }

    fn processes_json(&mut self, host: &Host, answer: &Answer, chosen: &Moment) -> io::Result<()> {
        #[derive(Serialize)]
        struct Line<'a, P> {
            host: &'a str,
            at_ms: u64,
            window_ms: u64,
            summary: bool,
            #[serde(skip_serializing_if = "Option::is_none")]
            cpus: Option<u32>,
            processes: Vec<&'a P>,
        }
        fn line<'a, P>(
            host: &'a Host,
            chosen: &Moment,
            all: &'a [P],
            id: impl Fn(&P) -> (u32, u64),
        ) -> Line<'a, P> {
            let by_id: std::collections::HashMap<_, _> =
                all.iter().map(|process| (id(process), process)).collect();
            Line {
                host: host.name(),
                at_ms: chosen.at_ms,
                window_ms: chosen.window_ms,
                summary: chosen.summary,
                cpus: chosen.cpus(),
                processes: chosen
                    .processes
                    .iter()
                    .filter_map(|process| by_id.get(&(process.pid, process.start_ticks)).copied())
                    .collect(),
            }
        }
        match (answer.snapshot(), &answer.point) {
            (Some(snapshot), _) => {
                self.line(&line(host, chosen, &snapshot.processes, |p: &Process| {
                    (p.pid, p.start_ticks)
                }))
            }
            (None, Point::Then(point)) => {
                let all = point
                    .rollup
                    .as_ref()
                    .map_or(&[][..], |rollup| &rollup.processes);
                self.line(&line(host, chosen, all, |p: &RollupProcess| {
                    (p.pid, p.start_ticks)
                }))
            }
            (None, Point::Now(_)) => Ok(()),
        }
    }

    fn cgroups(
        &mut self,
        host: &Host,
        answer: Answer,
        by: By,
        most: Option<usize>,
        many: bool,
    ) -> io::Result<()> {
        let Some(mut moment) = self.answered(host, answer.moment())? else {
            return Ok(());
        };
        view::sort_cgroups(&mut moment.cgroups, by);
        moment.cgroups.truncate(most.unwrap_or(usize::MAX));
        if self.json {
            return self.cgroups_json(host, &answer, &moment);
        }
        self.heading(host, &moment, many)?;
        let mut table = Table::new(&[
            ("CPU%", Align::Right),
            ("CPUS", Align::Right),
            ("MEMORY", Align::Right),
            ("LIMIT", Align::Right),
            ("TASKS", Align::Right),
            ("PRESSURE", Align::Right),
            ("CGROUP", Align::Left),
        ]);
        let or_dash = |value: Option<String>| value.unwrap_or_else(|| "-".into());
        for group in &moment.cgroups {
            let (share, beside) = cpu(group.cpu, moment.cpus());
            // "!" is of one process: a cgroup at one CPU's worth is not
            // held up by that.
            let beside = if beside == "!" { "1.0".into() } else { beside };
            let pressure = [group.pressure.cpu, group.pressure.memory, group.pressure.io]
                .into_iter()
                .flatten()
                .reduce(f64::max);
            table.row(vec![
                share,
                beside,
                or_dash(group.memory.map(bytes)),
                or_dash(group.limit.map(bytes)),
                or_dash(group.tasks.map(|tasks| tasks.to_string())),
                or_dash(pressure.map(percent)),
                clean(&group.path),
            ]);
        }
        self.table(&table)
    }

    fn cgroups_json(&mut self, host: &Host, answer: &Answer, chosen: &Moment) -> io::Result<()> {
        #[derive(Serialize)]
        struct Line<'a, C> {
            host: &'a str,
            at_ms: u64,
            window_ms: u64,
            summary: bool,
            #[serde(skip_serializing_if = "Option::is_none")]
            cpus: Option<u32>,
            cgroups: Vec<&'a C>,
        }
        fn line<'a, C>(
            host: &'a Host,
            chosen: &Moment,
            all: &'a [C],
            path: impl Fn(&C) -> &str,
        ) -> Line<'a, C> {
            let by_path: std::collections::HashMap<_, _> = all
                .iter()
                .map(|cgroup| (path(cgroup).to_owned(), cgroup))
                .collect();
            Line {
                host: host.name(),
                at_ms: chosen.at_ms,
                window_ms: chosen.window_ms,
                summary: chosen.summary,
                cpus: chosen.cpus(),
                cgroups: chosen
                    .cgroups
                    .iter()
                    .filter_map(|cgroup| by_path.get(&cgroup.path).copied())
                    .collect(),
            }
        }
        match (answer.snapshot(), &answer.point) {
            (Some(snapshot), _) => {
                self.line(&line(host, chosen, &snapshot.cgroups, |c: &Cgroup| &c.path))
            }
            (None, Point::Then(point)) => {
                let all = point
                    .rollup
                    .as_ref()
                    .map_or(&[][..], |rollup| &rollup.cgroups);
                self.line(&line(host, chosen, all, |c: &RollupCgroup| &c.path))
            }
            (None, Point::Now(_)) => Ok(()),
        }
    }

    fn events(&mut self, answers: Answers<Vec<Event>>, many: bool) -> io::Result<()> {
        #[derive(Serialize)]
        struct Line<'a> {
            host: &'a str,
            events: &'a [Event],
        }
        let mut all: Vec<(Host, Event)> = Vec::new();
        for (host, answer) in answers {
            let Some(events) = self.answered(&host, answer)? else {
                continue;
            };
            if self.json {
                self.line(&Line {
                    host: host.name(),
                    events: &events,
                })?;
            } else {
                all.extend(events.into_iter().map(|event| (host.clone(), event)));
            }
        }
        if self.json || all.is_empty() {
            return Ok(());
        }
        all.sort_by_key(|(_, event)| event.at_ms);
        let mut columns = vec![("TIME", Align::Left)];
        if many {
            columns.push(("HOST", Align::Left));
        }
        columns.extend([("EVENT", Align::Left), ("WHERE", Align::Left)]);
        let mut table = Table::new(&columns);
        for (host, event) in &all {
            let (kind, place) = view::event_words(event);
            let mut row = vec![self.setup.clock.show(event.at_ms)];
            if many {
                row.push(host.name().to_owned());
            }
            row.extend([kind.to_owned(), clean(&place)]);
            table.row(row);
        }
        self.table(&table)
    }

    fn history(&mut self, answers: Answers<HistoryInfo>) -> io::Result<()> {
        #[derive(Serialize)]
        struct Line<'a> {
            host: &'a str,
            #[serde(flatten)]
            info: &'a HistoryInfo,
        }
        let mut table = Table::new(&[
            ("HOST", Align::Left),
            ("KIND", Align::Left),
            ("RECORDS", Align::Right),
            ("SIZE", Align::Right),
            ("OLDEST", Align::Left),
            ("NEWEST", Align::Left),
        ]);
        let mut rows = false;
        for (host, answer) in answers {
            let Some(info) = self.answered(&host, answer)? else {
                continue;
            };
            if self.json {
                self.line(&Line {
                    host: host.name(),
                    info: &info,
                })?;
                continue;
            }
            rows = true;
            let time = |at_ms: Option<u64>| {
                at_ms.map_or_else(|| "-".into(), |at_ms| self.setup.clock.show(at_ms))
            };
            for (kind, tier) in [
                ("full detail", &info.full),
                ("summaries", &info.rollup),
                ("events", &info.events),
            ] {
                table.row(vec![
                    host.name().to_owned(),
                    kind.to_owned(),
                    tier.records.to_string(),
                    bytes(tier.payload_bytes),
                    time(tier.oldest_ms),
                    time(tier.newest_ms),
                ]);
            }
        }
        if rows { self.table(&table) } else { Ok(()) }
    }

    fn hosts(&mut self, whom: &Whom, check: bool) -> io::Result<()> {
        #[derive(Serialize)]
        struct Line<'a> {
            host: &'a str,
            from: &'static str,
            #[serde(skip_serializing_if = "Option::is_none")]
            via: Option<Via>,
            #[serde(skip_serializing_if = "Option::is_none")]
            history: Option<bool>,
            #[serde(skip_serializing_if = "Option::is_none")]
            error: Option<String>,
        }
        let every = known(self.setup)?;
        // One named on the command line may be from nowhere else.
        let known: Vec<(Host, Option<Origin>)> = if whom.all || !whom.hosts.is_empty() {
            let origin = |host: &Host| {
                let known = every.iter().find(|(other, _)| other.name() == host.name());
                known.map(|(_, origin)| *origin)
            };
            chosen(whom, self.setup)?
                .into_iter()
                .map(|host| (host.clone(), origin(&host)))
                .collect()
        } else {
            every
                .into_iter()
                .map(|(host, origin)| (host, Some(origin)))
                .collect()
        };
        let asked: Vec<Host> = known.iter().map(|(host, _)| host.clone()).collect();
        let answers = check.then(|| {
            self.ask(&asked, |session| {
                // Reaching for the probe has not tried it.
                if session.via() == Via::Agentless {
                    session.snapshot()?;
                }
                Ok((session.via(), session.has_history()))
            })
        });
        let mut columns = vec![("HOST", Align::Left), ("FROM", Align::Left)];
        if check {
            columns.extend([("ANSWERS", Align::Left), ("HISTORY", Align::Left)]);
        }
        let mut table = Table::new(&columns);
        let mut answers = answers.map(Vec::into_iter);
        for (host, origin) in &known {
            let from = match origin {
                Some(Origin::ThisMachine) => "this machine",
                Some(Origin::List) => "list",
                Some(Origin::SshConfig) => "ssh config",
                None => "command line",
            };
            let answer = answers
                .as_mut()
                .and_then(Iterator::next)
                .map(|(_, answer)| answer);
            self.all_answered &= !matches!(answer, Some(Err(_)));
            if self.json {
                let (via, history, error) = match &answer {
                    None => (None, None, None),
                    Some(Ok((via, history))) => (Some(*via), Some(*history), None),
                    Some(Err(error)) => (None, None, Some(error.to_string())),
                };
                self.line(&Line {
                    host: host.name(),
                    from,
                    via,
                    history,
                    error,
                })?;
                continue;
            }
            let mut row = vec![host.name().to_owned(), from.to_owned()];
            match answer {
                None => {}
                Some(Ok((via, history))) => {
                    let via = match via {
                        Via::Recorder => "recorder",
                        Via::Started => "tmcore, started",
                        Via::Ssh => "tmcore",
                        Via::Agentless => "agentless",
                    };
                    row.extend([
                        via.to_owned(),
                        if history { "yes" } else { "no" }.to_owned(),
                    ]);
                }
                Some(Err(error)) => {
                    row.extend([format!("no: {}", clean(&error.to_string())), String::new()])
                }
            }
            table.row(row);
        }
        if self.json {
            Ok(())
        } else {
            self.table(&table)
        }
    }
}

/// An overview as JSON: everything of the answer but its lists.
fn overview_json(
    host: &Host,
    answer: &Answer,
    status: Status,
    why: &[String],
) -> serde_json::Value {
    let mut line = serde_json::json!({
        "host": host.name(),
        "status": status,
        "why": why,
    });
    match (answer.snapshot(), &answer.point) {
        (Some(snapshot), _) => {
            line["at_ms"] = snapshot.taken_at_ms.into();
            line["window_ms"] = snapshot.interval_ms.into();
            line["summary"] = false.into();
            line["machine"] = serde_json::json!(snapshot.host);
            line["cpu"] = serde_json::json!(snapshot.cpu);
            line["memory"] = serde_json::json!(snapshot.memory);
            line["pressure"] = serde_json::json!(snapshot.pressure);
            line["processes"] = snapshot.processes.len().into();
        }
        (None, Point::Then(point)) => {
            if let Some(rollup) = &point.rollup {
                line["at_ms"] = rollup.end_ms.into();
                line["window_ms"] = rollup.end_ms.saturating_sub(rollup.start_ms).into();
                line["summary"] = true.into();
                line["cpu"] = serde_json::json!(rollup.cpu_usage);
                line["load1"] = serde_json::json!(rollup.load1);
                line["memory_available"] = serde_json::json!(rollup.memory_available);
                line["swap_used"] = serde_json::json!(rollup.swap_used);
                line["pressure"] = serde_json::json!(rollup.pressure);
            }
        }
        (None, Point::Now(_)) => {}
    }
    line
}

/// A process's state in a word.
pub fn state(process: &Proc) -> &'static str {
    use tm_schema::ProcState;
    match process.state {
        Some(ProcState::Running) => "running",
        Some(ProcState::Sleeping) => "sleeping",
        Some(ProcState::DiskSleep) => "disk wait",
        Some(ProcState::Idle) => "idle",
        Some(ProcState::Stopped) => "stopped",
        Some(ProcState::TracingStop) => "traced",
        Some(ProcState::Zombie) => "zombie",
        Some(ProcState::Dead) => "dead",
        Some(ProcState::Unknown) => "unknown",
        None => "-",
    }
}

#[cfg(test)]
mod tests {
    use tm_client::session::Ways;

    use super::*;
    use crate::clock::Clock;

    #[test]
    fn the_live_view_can_switch_to_the_hosts_of_the_list() {
        let dir = tempfile::TempDir::new().unwrap();
        let list = dir.path().join("hosts");
        let setup = Setup {
            ways: Ways::find(|_| None),
            hosts: Some(list.clone()),
            ssh_config: None,
            redact: None,
            clock: Clock::standing(0, jiff::tz::TimeZone::UTC),
        };
        std::fs::write(&list, "web\nnas agentless\n").unwrap();
        let mut whom = Whom::default();
        let start = live(&whom, &setup, None, Masking::default()).unwrap();
        let named: Vec<_> = start.hosts.iter().map(Host::name).collect();
        assert_eq!((named, start.open), (vec!["local", "web", "nas"], 1));
        // Asked for without tmcore, that is for all of them.
        whom.agentless = true;
        let start = live(&whom, &setup, None, Masking::default()).unwrap();
        let probed = |host: &Host| matches!(host, Host::Ssh { agentless, .. } if *agentless);
        assert!(start.hosts[1..].iter().all(probed));
        // A slip in the list is said, and this machine shown all the same.
        std::fs::write(&list, "web agentles\n").unwrap();
        let start = live(&whom, &setup, None, Masking::default()).unwrap();
        assert_eq!(start.hosts, [Host::Local]);
        assert!(
            start
                .list_error
                .is_some_and(|error| error.contains("line 1"))
        );
        whom.hosts = vec!["web".into()];
        assert!(live(&whom, &setup, None, Masking::default()).is_err());
    }
}
