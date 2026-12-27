// SPDX-License-Identifier: GPL-3.0-or-later
//! What the tools answer with. Times are written out, sizes are bytes, and
//! CPU use is a share of the whole machine with the CPUs' worth beside it.
//! Text of a host's is [`HostText`] everywhere; every list has an end.

use schemars::JsonSchema;
use serde::Serialize;
use tm_analyze::diagnose::{Kind, Measure, Suspect, SuspectProcess, Unit};
use tm_analyze::figures::share;
use tm_analyze::moment::{Group, Machine, Moment, Proc, Waiting};
use tm_analyze::order::By;
use tm_analyze::status::{self, Status};
use tm_analyze::{Diagnosis, Finding};
use tm_client::clock::Clock;
use tm_client::hosts::Host;
use tm_client::session::HistoryInfo;
use tm_schema::{ByteStat, Event, EventKind, ProcState, Resource, Series, SeriesPoint, Stat};

use crate::text::HostText;

/// Most cgroups named in which the kernel killed, parents of a process,
/// and children of it.
const KILLED: usize = 10;
const PARENTS: usize = 16;
const CHILDREN: usize = 20;

#[derive(Debug, Serialize, JsonSchema)]
pub struct Hosts {
    /// The time it is, with the time zone that times without one are read
    /// in.
    pub now: String,
    /// The names to give as `host`. `local` is the machine this server
    /// runs on. Whether each answers has not been tried.
    pub hosts: Vec<String>,
}

/// What the figures are of.
#[derive(Debug, Serialize, JsonSchema)]
pub struct Taken {
    pub host: String,
    /// When the figures were taken; for a summary, the end of its minute.
    pub at: String,
    /// The time asked about, if one was. `at` is the last time before it
    /// that is recorded, which can be minutes earlier; from why_slow it
    /// can also be the nearest that shows what was wrong.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub asked: Option<String>,
    /// The time up to `at` that rates are means of.
    pub over_seconds: f64,
    /// Only a one-minute summary is left of this time: its means, and
    /// only the busiest processes and cgroups.
    pub summary: bool,
}

/// Share of the last ten seconds in which something waited for each: 0 is
/// none of the time, 1 all of it. From 0.2 on it counts.
#[derive(Debug, Serialize, JsonSchema)]
pub struct Pressure {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpu: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub io: Option<f64>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct Overview {
    pub taken: Taken,
    pub status: Status,
    /// Why the status is not `ok`.
    pub why: Vec<String>,
    /// Beside a summary, the machine as it is now.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub machine: Option<MachineSaid>,
    /// Of all CPUs together, 0 to 1.
    pub cpu_share: f64,
    /// Load averages of 1, 5 and 15 minutes; of a summary only the first.
    pub load: Vec<f64>,
    pub memory_available_bytes: u64,
    /// Of all memory, 0 to 1.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_used_share: Option<f64>,
    pub swap_used_bytes: u64,
    pub pressure: Pressure,
    /// The worst of a summary's minute.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worst: Option<Worst>,
    /// Cgroups in which the kernel killed for memory, ten at most.
    pub killed_in: Vec<HostText>,
    /// Absent for a summary, which does not have them all.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub processes: Option<usize>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct Worst {
    pub cpu_share: f64,
    pub memory_available_bytes: u64,
    pub pressure: Pressure,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct MachineSaid {
    pub hostname: HostText,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub os: Option<HostText>,
    /// Absent beside a summary, as is `booted`: it may have been another.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kernel: Option<HostText>,
    pub arch: HostText,
    pub cpus: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub booted: Option<String>,
    pub memory_bytes: u64,
    pub swap_bytes: u64,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct Processes {
    pub taken: Taken,
    /// How many there are that match, listed or not.
    pub matching: usize,
    pub processes: Vec<ProcessSaid>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct ProcessSaid {
    pub pid: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_pid: Option<u32>,
    /// The number of the user it runs as.
    pub uid: u32,
    pub name: HostText,
    /// Its command line, masked as the user has it: `***` stands for what
    /// was left out. Absent for a kernel thread.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<HostText>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cgroup: Option<HostText>,
    /// `disk_sleep` is waiting for storage or another device.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<ProcState>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub threads: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started: Option<String>,
    /// Of all CPUs of the machine together, 0 to 1.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpu_share: Option<f64>,
    /// The same as CPUs' worth: 1 is all of one CPU.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpus: Option<f64>,
    /// Resident; of a summary, the most in its minute.
    pub memory_bytes: u64,
    /// Absent where it may not be read (another user's process).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub read_bytes_per_second: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub write_bytes_per_second: Option<u64>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct ProcessDetail {
    pub taken: Taken,
    pub process: ProcessSaid,
    /// Its parent, the parent of that, and so on. Absent, as are the
    /// children, for a summary, which does not tell.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parents: Option<Vec<Relative>>,
    /// How many children it has; those that use the most CPU follow, 20
    /// at most.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub children_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub children: Option<Vec<Relative>>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct Relative {
    pub pid: u32,
    pub name: HostText,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct Cgroups {
    pub taken: Taken,
    /// How many there are that match, listed or not.
    pub matching: usize,
    /// Each with everything in the cgroups below it.
    pub cgroups: Vec<CgroupSaid>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct CgroupSaid {
    pub path: HostText,
    /// Of all CPUs of the machine together, 0 to 1.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpu_share: Option<f64>,
    /// The same as CPUs' worth: 1 is all of one CPU.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpus: Option<f64>,
    /// With the files the kernel keeps in memory for it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_limit_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tasks: Option<u32>,
    pub pressure: Pressure,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct History {
    pub host: String,
    pub since: String,
    pub until: String,
    /// What each point covers.
    pub step_seconds: u64,
    /// Oldest first. A step in which nothing was recorded has none, and
    /// neither have the last minute or two, which are not written yet.
    pub points: Vec<Point>,
    /// Records that were damaged and left out.
    pub damaged_records: u64,
    pub kept: Kept,
}

/// How far back the host's history goes; absent where nothing is kept.
#[derive(Debug, Serialize, JsonSchema)]
pub struct Kept {
    /// Every process and cgroup, every few seconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub full_detail_since: Option<String>,
    /// One-minute summaries.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summaries_since: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub events_since: Option<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct Point {
    /// Where the step begins.
    pub at: String,
    /// Of all CPUs together, 0 to 1.
    pub cpu_share: Range,
    pub load1: Range,
    pub memory_available_bytes: Bytes,
    pub swap_used_bytes: Bytes,
    /// Shares of the time in which something waited: the worst ten
    /// seconds of the step.
    pub worst_pressure: Pressure,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct Range {
    pub mean: f64,
    pub max: f64,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct Bytes {
    pub mean: u64,
    pub min: u64,
    pub max: u64,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct Events {
    pub host: String,
    pub since: String,
    pub until: String,
    /// How many there were; the newest are listed.
    pub found: usize,
    /// Oldest first.
    pub events: Vec<EventSaid>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct EventSaid {
    pub at: String,
    pub kind: EventSort,
    /// What was waited for, of `pressure_high`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resource: Option<Resource>,
    /// The share of ten seconds in which it was.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pressure: Option<f64>,
    /// Absent for the whole system.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cgroup: Option<HostText>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum EventSort {
    /// The kernel killed for lack of memory.
    OomKill,
    /// Things began to wait much for something.
    PressureHigh,
    Unknown,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct WhySlow {
    /// If it is a summary, `evidence` is the worst of its minute, and not
    /// the mean that overview gives; causes are means.
    pub taken: Taken,
    /// The worst status of the findings.
    pub status: Status,
    /// How many CPUs the host has.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpus: Option<u32>,
    /// Worst first. None: nothing was wrong. Those with status `ok` do
    /// not make the host slow.
    pub findings: Vec<FindingSaid>,
    /// What could not be looked at, and so may be behind it unseen.
    pub not_seen: Vec<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct FindingSaid {
    pub kind: Kind,
    pub status: Status,
    /// In words.
    pub what: String,
    /// The figures it rests on.
    pub evidence: Vec<EvidenceSaid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lasted: Option<LastedSaid>,
    /// Another finding that is the likely reason for this one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub follows: Option<Kind>,
    /// What used the most of what was short, most first: the likely
    /// causes, and no more than likely.
    pub causes: Vec<SuspectSaid>,
    /// What waited the most for it; of a kill, where it was.
    pub waiting: Vec<SuspectSaid>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct EvidenceSaid {
    pub measure: Measure,
    pub value: f64,
    pub unit: Unit,
    /// What the value has to pass to count.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<f64>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct LastedSaid {
    pub from: String,
    pub to: String,
    /// It may have begun before `from`: nothing older was looked at.
    pub maybe_longer_before: bool,
    /// It may have gone on after `to`, or still does.
    pub maybe_longer_after: bool,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct SuspectSaid {
    /// Absent for processes that are in none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cgroup: Option<HostText>,
    /// What it used, or how much it waited.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<f64>,
    pub unit: Unit,
    /// Those of its processes with the largest part, most first.
    pub processes: Vec<SuspectProcessSaid>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct SuspectProcessSaid {
    pub pid: u32,
    pub name: HostText,
    pub uid: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<HostText>,
    /// In the unit of its cgroup's value.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started: Option<String>,
}

/// To four places: more only take room.
fn round(value: f64) -> f64 {
    let rounded = (value * 10_000.0).round() / 10_000.0;
    // A host may say 1e308; JSON has no infinity.
    if rounded.is_finite() { rounded } else { value }
}

fn seconds(ms: u64) -> f64 {
    ms as f64 / 1000.0
}

/// A CPU use given as a fraction of one CPU, as a share of the machine.
fn of_machine(of_one: Option<f64>, cpus: Option<u32>) -> Option<f64> {
    let cpus = cpus.filter(|cpus| *cpus > 0)?;
    Some(round(of_one? / f64::from(cpus)))
}

impl Taken {
    fn new(host: &Host, asked_ms: Option<u64>, moment: &Moment, clock: &Clock) -> Self {
        Self {
            host: host.name().to_owned(),
            at: clock.stamp(moment.at_ms),
            asked: asked_ms.map(|at_ms| clock.stamp(at_ms)),
            over_seconds: seconds(moment.window_ms),
            summary: moment.summary,
        }
    }
}

impl From<&Waiting> for Pressure {
    fn from(waiting: &Waiting) -> Self {
        Self {
            cpu: waiting.cpu.map(round),
            memory: waiting.memory.map(round),
            io: waiting.io.map(round),
        }
    }
}

impl MachineSaid {
    /// With what a restart changes, if it is of the moment itself.
    fn new(machine: &Machine, summary: bool, clock: &Clock) -> Self {
        Self {
            hostname: HostText::name(&machine.hostname),
            os: machine.os.as_deref().map(HostText::name),
            kernel: (!summary).then(|| HostText::name(&machine.kernel)),
            arch: HostText::name(&machine.arch),
            cpus: machine.cpus,
            booted: (!summary).then(|| clock.stamp(machine.boot_ms)),
            memory_bytes: machine.memory_total,
            swap_bytes: machine.swap_total,
        }
    }
}

impl Overview {
    pub fn new(host: &Host, asked_ms: Option<u64>, moment: &Moment, clock: &Clock) -> Self {
        let (status, why) = status::of(moment);
        let load = [Some(moment.load1), moment.load5, moment.load15];
        let used = |machine: &Machine| {
            let used = machine.memory_total.saturating_sub(moment.memory_available);
            round(share(used, machine.memory_total))
        };
        let killed = moment.killed.iter().take(KILLED);
        Self {
            taken: Taken::new(host, asked_ms, moment, clock),
            status,
            why,
            machine: (moment.machine.as_ref())
                .map(|machine| MachineSaid::new(machine, moment.summary, clock)),
            cpu_share: round(moment.cpu),
            load: load.into_iter().flatten().map(round).collect(),
            memory_available_bytes: moment.memory_available,
            memory_used_share: moment.machine.as_ref().map(used),
            swap_used_bytes: moment.swap_used,
            pressure: (&moment.pressure).into(),
            worst: moment.peak.as_ref().map(|peak| Worst {
                cpu_share: round(peak.cpu),
                memory_available_bytes: peak.memory_available,
                pressure: (&peak.pressure).into(),
            }),
            killed_in: killed.map(|path| HostText::path(path)).collect(),
            processes: (!moment.summary).then_some(moment.processes.len()),
        }
    }
}

impl ProcessSaid {
    fn new(process: &Proc, cpus: Option<u32>, clock: &Clock) -> Self {
        Self {
            pid: process.pid,
            parent_pid: Some(process.ppid).filter(|pid| *pid != 0),
            uid: process.uid,
            name: HostText::name(&process.name),
            command: HostText::command(&process.cmdline),
            cgroup: process.cgroup.as_deref().map(HostText::path),
            state: process.state,
            threads: process.threads,
            started: process.started_ms.map(|at_ms| clock.stamp(at_ms)),
            cpu_share: of_machine(process.cpu, cpus),
            cpus: process.cpu.map(round),
            memory_bytes: process.memory,
            read_bytes_per_second: process.read,
            write_bytes_per_second: process.write,
        }
    }
}

impl Processes {
    /// `moment`'s processes in the order they are in, `most` of them.
    pub fn new(
        host: &Host,
        asked_ms: Option<u64>,
        moment: &Moment,
        most: usize,
        clock: &Clock,
    ) -> Self {
        let shown = moment.processes.iter().take(most);
        Self {
            taken: Taken::new(host, asked_ms, moment, clock),
            matching: moment.processes.len(),
            processes: shown
                .map(|process| ProcessSaid::new(process, moment.cpus(), clock))
                .collect(),
        }
    }
}

impl ProcessDetail {
    /// `None` if there is no process `pid`.
    pub fn new(
        host: &Host,
        asked_ms: Option<u64>,
        moment: &Moment,
        pid: u32,
        clock: &Clock,
    ) -> Option<Self> {
        let find = |pid: u32| moment.processes.iter().find(|process| process.pid == pid);
        let relative = |process: &Proc| Relative {
            pid: process.pid,
            name: HostText::name(&process.name),
        };
        let process = find(pid)?;
        let parents = std::iter::successors(find(process.ppid), |parent| find(parent.ppid));
        let mut children: Vec<&Proc> = (moment.processes.iter())
            .filter(|child| child.ppid == pid)
            .collect();
        children.sort_by(|a, b| tm_analyze::order::order_of_processes(a, b, By::Cpu));
        let known = !moment.summary;
        Some(Self {
            taken: Taken::new(host, asked_ms, moment, clock),
            process: ProcessSaid {
                command: HostText::whole_command(&process.cmdline),
                ..ProcessSaid::new(process, moment.cpus(), clock)
            },
            // A host may say that two are each other's parent.
            parents: known.then(|| parents.take(PARENTS).map(relative).collect()),
            children_count: known.then_some(children.len()),
            children: known.then(|| {
                (children.into_iter().take(CHILDREN))
                    .map(relative)
                    .collect()
            }),
        })
    }
}

impl Cgroups {
    /// `moment`'s cgroups in the order they are in, `most` of them.
    pub fn new(
        host: &Host,
        asked_ms: Option<u64>,
        moment: &Moment,
        most: usize,
        clock: &Clock,
    ) -> Self {
        let said = |group: &Group| CgroupSaid {
            path: HostText::path(&group.path),
            cpu_share: of_machine(group.cpu, moment.cpus()),
            cpus: group.cpu.map(round),
            memory_bytes: group.memory,
            memory_limit_bytes: group.limit,
            tasks: group.tasks,
            pressure: (&group.pressure).into(),
        };
        Self {
            taken: Taken::new(host, asked_ms, moment, clock),
            matching: moment.cgroups.len(),
            cgroups: moment.cgroups.iter().take(most).map(said).collect(),
        }
    }
}

impl From<&Stat> for Range {
    fn from(stat: &Stat) -> Self {
        Self {
            mean: round(stat.avg),
            max: round(stat.max),
        }
    }
}

impl From<&ByteStat> for Bytes {
    fn from(stat: &ByteStat) -> Self {
        Self {
            mean: stat.avg,
            min: stat.min,
            max: stat.max,
        }
    }
}

impl History {
    pub fn new(host: &Host, series: &Series, info: &HistoryInfo, clock: &Clock) -> Self {
        let max = |stat: &Option<Stat>| stat.as_ref().map(|stat| round(stat.max));
        let point = |point: &SeriesPoint| Point {
            at: clock.stamp(point.at_ms),
            cpu_share: (&point.cpu_usage).into(),
            load1: (&point.load1).into(),
            memory_available_bytes: (&point.memory_available).into(),
            swap_used_bytes: (&point.swap_used).into(),
            worst_pressure: Pressure {
                cpu: max(&point.pressure.cpu),
                memory: max(&point.pressure.memory),
                io: max(&point.pressure.io),
            },
        };
        let since = |oldest_ms: Option<u64>| oldest_ms.map(|at_ms| clock.stamp(at_ms));
        Self {
            host: host.name().to_owned(),
            since: clock.stamp(series.since_ms),
            until: clock.stamp(series.until_ms),
            step_seconds: series.step_ms / 1000,
            points: series.points.iter().map(point).collect(),
            damaged_records: series.damaged_records,
            kept: Kept {
                full_detail_since: since(info.full.oldest_ms),
                summaries_since: since(info.rollup.oldest_ms),
                events_since: since(info.events.oldest_ms),
            },
        }
    }
}

impl Events {
    /// The newest `most` of `events`, which were asked for from `since_ms`
    /// to `until_ms`.
    pub fn new(
        host: &Host,
        mut events: Vec<Event>,
        (since_ms, until_ms): (u64, u64),
        most: usize,
        clock: &Clock,
    ) -> Self {
        events.sort_by_key(|event| event.at_ms);
        let newest = events.iter().skip(events.len().saturating_sub(most));
        Self {
            host: host.name().to_owned(),
            since: clock.stamp(since_ms),
            until: clock.stamp(until_ms),
            found: events.len(),
            events: newest.map(|event| EventSaid::new(event, clock)).collect(),
        }
    }
}

impl EventSaid {
    fn new(event: &Event, clock: &Clock) -> Self {
        let (kind, resource, pressure, cgroup) = match &event.kind {
            EventKind::OomKill { cgroup } => (EventSort::OomKill, None, None, Some(cgroup)),
            EventKind::PressureHigh {
                resource,
                cgroup,
                avg10,
            } => (
                EventSort::PressureHigh,
                Some(*resource),
                Some(round(*avg10)),
                cgroup.as_ref(),
            ),
            EventKind::Unknown => (EventSort::Unknown, None, None, None),
        };
        Self {
            at: clock.stamp(event.at_ms),
            kind,
            resource,
            pressure,
            cgroup: cgroup.map(|path| HostText::path(path)),
        }
    }
}

impl WhySlow {
    pub fn new(host: &Host, asked_ms: Option<u64>, diagnosis: &Diagnosis, clock: &Clock) -> Self {
        Self {
            taken: Taken {
                host: host.name().to_owned(),
                at: clock.stamp(diagnosis.at_ms),
                asked: asked_ms.map(|at_ms| clock.stamp(at_ms)),
                over_seconds: seconds(diagnosis.window_ms),
                summary: diagnosis.summary,
            },
            status: diagnosis.status,
            cpus: diagnosis.cpus,
            findings: (diagnosis.findings.iter())
                .map(|finding| FindingSaid::new(finding, clock))
                .collect(),
            not_seen: (diagnosis.unseen.iter())
                .map(|unseen| unseen.words().to_owned())
                .collect(),
        }
    }
}

impl FindingSaid {
    fn new(finding: &Finding, clock: &Clock) -> Self {
        let suspects = |suspects: &[Suspect]| {
            let said = suspects.iter();
            said.map(|suspect| SuspectSaid::new(suspect, clock))
                .collect()
        };
        Self {
            kind: finding.kind,
            status: finding.status,
            what: finding.what.clone(),
            evidence: (finding.evidence.iter())
                .map(|evidence| EvidenceSaid {
                    measure: evidence.measure,
                    value: round(evidence.value),
                    unit: evidence.unit,
                    limit: evidence.limit.map(round),
                })
                .collect(),
            lasted: finding.lasted.as_ref().map(|lasted| LastedSaid {
                from: clock.stamp(lasted.from_ms),
                to: clock.stamp(lasted.to_ms),
                maybe_longer_before: lasted.maybe_longer_before,
                maybe_longer_after: lasted.maybe_longer_after,
            }),
            follows: finding.follows,
            causes: suspects(&finding.causes),
            waiting: suspects(&finding.waiting),
        }
    }
}

impl SuspectSaid {
    fn new(suspect: &Suspect, clock: &Clock) -> Self {
        let process = |process: &SuspectProcess| SuspectProcessSaid {
            pid: process.pid,
            name: HostText::name(&process.name),
            uid: process.uid,
            command: HostText::command(&process.cmdline),
            value: process.value.map(round),
            started: process.started_ms.map(|at_ms| clock.stamp(at_ms)),
        };
        Self {
            cgroup: suspect.cgroup.as_deref().map(HostText::path),
            value: suspect.value.map(round),
            unit: suspect.unit,
            processes: suspect.processes.iter().map(process).collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_summary_does_not_say_what_it_does_not_know() {
        let process = |pid| Proc {
            pid,
            name: "a".into(),
            ..Proc::default()
        };
        let mut moment = Moment {
            summary: true,
            machine: Some(Machine {
                kernel: "7.0".into(),
                ..Machine::default()
            }),
            processes: vec![process(1), process(2)],
            ..Moment::default()
        };
        let clock = Clock::local();
        let detail = |moment: &Moment| {
            let detail = ProcessDetail::new(&Host::Local, None, moment, 1, &clock);
            serde_json::to_value(detail.unwrap()).unwrap()
        };
        let machine = |moment: &Moment| {
            let overview = Overview::new(&Host::Local, None, moment, &clock);
            serde_json::to_value(overview).unwrap()["machine"].clone()
        };
        assert!(detail(&moment).get("children_count").is_none());
        assert!(detail(&moment).get("parents").is_none());
        assert!(machine(&moment).get("kernel").is_none());
        moment.summary = false;
        moment.processes[1].ppid = 1;
        assert_eq!(detail(&moment)["children_count"], 1);
        assert_eq!(machine(&moment)["kernel"], "7.0");
    }

    #[test]
    fn a_figure_is_a_number_whatever_a_host_says() {
        assert_eq!(round(0.123456), 0.1235);
        assert_eq!(round(1e308), 1e308);
    }
}
