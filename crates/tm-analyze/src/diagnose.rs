// SPDX-License-Identifier: GPL-3.0-or-later
//! Why a host is slow at a moment.
//!
//! It begins with what things waited for (the kernel's pressure stall
//! figures), not with what is used most: a machine whose CPUs are all busy
//! with nothing waiting is not slow. For each resource that was short it
//! then names the cgroups, and the processes in them, that used the most
//! of it, and the cgroups that waited. That something used the most of
//! what was short makes it the likely cause, and no more than that.

use std::cell::OnceCell;
use std::cmp::Reverse;
use std::collections::HashMap;

use schemars::JsonSchema;
use serde::Serialize;
use tm_schema::{HostSample, ProcState, Series};

use crate::figures::{MAXED, MORE_THAN_ONE, number, percent, share};
use crate::moment::{Group, Moment, Proc, Waiting};
use crate::status::{CPU_BUSY, Status, WAITING, of_memory};

/// Most cgroups named for one finding, and processes for one cgroup.
const MOST: usize = 3;
/// What a cgroup has to have of all that was used to be named.
const NAMED: f64 = 0.10;
/// The least that is named, however little was used in all: when a load has
/// just stopped, what is left is a tenth of nothing. In CPUs' worth, and
/// bytes a second.
const LEAST_CPUS: f64 = 0.1;
const LEAST_RATE: f64 = 100.0 * 1024.0;
/// Cgroups looked at in earnest: those with the largest figures. Few can
/// have a tenth of the whole, whatever a host says.
const CONSIDERED: usize = 64;
/// CPU use of the whole machine below which something that waits for a
/// CPU is held back by something other than the others' use.
const CPUS_FREE: f64 = 0.70;
/// A cgroup that uses this many CPUs' worth and still waits is held back,
/// and did not just stop: pressure is a mean of ten seconds, and outlasts
/// what made it.
const STILL_USES: f64 = 0.1;
/// How near its memory limit a cgroup is at it.
const AT_LIMIT: f64 = 0.95;
/// A cgroup is not named as waiting beside one below it that waits for
/// this much of what it does.
const SAME_WAIT: f64 = 0.8;
/// Longest gap between two host samples that belong together.
const SAMPLE_GAP_MS: u64 = 12_000;

/// Why a host was as it was at one moment.
#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
pub struct Diagnosis {
    /// The worst status of the findings.
    pub status: Status,
    /// The time asked about, where the moment looked at is another one:
    /// the nearest that shows what was wrong.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub asked_ms: Option<u64>,
    /// The moment looked at; for a one-minute summary, its end.
    pub at_ms: u64,
    /// What rates and events cover, up to `at_ms`.
    pub window_ms: u64,
    /// Whether only a one-minute summary was left of the moment. Host
    /// figures are then the worst of the minute, and those of cgroups and
    /// processes its means.
    pub summary: bool,
    /// How many CPUs the host has, if that is known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpus: Option<u32>,
    /// Worst first. Those with status `ok` do not make the host slow.
    pub findings: Vec<Finding>,
    /// What could not be looked at.
    pub unseen: Vec<Unseen>,
}

/// One thing that was wrong, or is worth knowing.
#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
pub struct Finding {
    pub kind: Kind,
    pub status: Status,
    /// In words. No text of the host's is in it.
    pub what: String,
    pub evidence: Vec<Evidence>,
    /// How long it lasted, as far as the readings around the moment tell.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lasted: Option<Lasted>,
    /// Another finding that is the likely reason for this one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub follows: Option<Kind>,
    /// What used the most of what was short, most first: the likely causes.
    pub causes: Vec<Suspect>,
    /// What waited the most for it; of a kill, where it was.
    pub waiting: Vec<Suspect>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// The kernel killed for lack of memory.
    OomKill,
    /// Little memory is left, or things wait for it.
    Memory,
    /// Things wait for storage.
    Io,
    /// The CPUs are busy, or things wait for one.
    Cpu,
    /// Things wait for a CPU while there are CPUs free: a CPU quota, or
    /// tasks bound to few CPUs.
    CpuHeldBack,
    /// A cgroup is at its own memory limit and waits for memory.
    CgroupMemoryLimit,
    /// A process uses all of one CPU, and has no use for the others.
    OneCpu,
}

/// A figure that a finding rests on.
#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
pub struct Evidence {
    pub measure: Measure,
    pub value: f64,
    pub unit: Unit,
    /// What the value has to pass to count.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Measure {
    /// Share of the last ten seconds in which some task waited.
    CpuPressure,
    MemoryPressure,
    IoPressure,
    /// Of all CPUs.
    CpuUse,
    /// Of all memory.
    MemoryUse,
    SwapUsed,
    /// Cgroups in which the kernel killed.
    OomKills,
    /// Processes in a sleep that only storage (or another device) ends.
    DiskWaiters,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Unit {
    /// A fraction: 1 is all of the time, or of the resource.
    Share,
    /// How many CPUs' worth.
    Cpus,
    Bytes,
    BytesPerSecond,
    Count,
}

/// From when to when something held in every reading there is. A reading
/// of the past is the worst of a minute, so it need not have held all the
/// time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct Lasted {
    pub from_ms: u64,
    pub to_ms: u64,
    /// It may have begun before `from_ms`: nothing older was looked at.
    pub maybe_longer_before: bool,
    /// It may have gone on after `to_ms`, or still does.
    pub maybe_longer_after: bool,
}

/// A cgroup, or a process that is in none, with its part in a finding.
#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
pub struct Suspect {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cgroup: Option<String>,
    /// What it used, without the cgroups below it that are named too; or
    /// how much it waited.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<f64>,
    pub unit: Unit,
    /// Those of its processes with the largest part, most first.
    pub processes: Vec<SuspectProcess>,
}

#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
pub struct SuspectProcess {
    pub pid: u32,
    pub name: String,
    pub uid: u32,
    /// The command line, masked as the session was asked to.
    pub cmdline: Vec<String>,
    /// In the unit of its cgroup's value; absent for one that waited.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_ms: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Unseen {
    /// The host does not say what waits (no pressure stall information).
    Pressure,
    /// Only a summary is left: no I/O of processes, and only the busiest
    /// processes and cgroups.
    Detail,
    /// Processes whose I/O may not be read: those of other users.
    OthersIo,
    /// The host has no cgroups to group by.
    Cgroups,
}

impl Unseen {
    pub fn words(self) -> &'static str {
        match self {
            Self::Pressure => "what waited for CPU, memory and I/O",
            Self::Detail => "I/O of processes, and all but the busiest processes and cgroups",
            Self::OthersIo => "I/O of other users' processes",
            Self::Cgroups => "cgroups",
        }
    }
}

/// The host's own figures around the moment, to tell how long a thing
/// lasted and when else something was wrong.
#[derive(Debug, Clone, Default)]
pub struct Around {
    /// Oldest first.
    readings: Vec<Reading>,
    /// Longest gap between two that are next to each other.
    gap_ms: u64,
}

#[derive(Debug, Clone)]
struct Reading {
    from_ms: u64,
    to_ms: u64,
    figures: Figures,
}

/// The figures that a host is judged by.
#[derive(Debug, Clone)]
pub struct Figures {
    /// Of all CPUs.
    pub cpu: f64,
    pub memory_available: u64,
    pub pressure: Waiting,
}

impl From<&HostSample> for Figures {
    fn from(sample: &HostSample) -> Self {
        Self {
            cpu: sample.cpu.usage,
            memory_available: sample.memory.available,
            pressure: Waiting::of(&sample.pressure),
        }
    }
}

impl Figures {
    /// Of a summary, the worst: a mean hides a few bad seconds.
    fn of(moment: &Moment) -> Self {
        match &moment.peak {
            Some(peak) => Self {
                cpu: peak.cpu,
                memory_available: peak.memory_available,
                pressure: peak.pressure.clone(),
            },
            None => Self {
                cpu: moment.cpu,
                memory_available: moment.memory_available,
                pressure: moment.pressure.clone(),
            },
        }
    }

    fn memory(&self, total: Option<u64>) -> Option<Status> {
        let total = total.filter(|total| *total > 0)?;
        of_memory(share(self.memory_available, total))
    }

    /// Whether what `kind` stands for holds, as far as the host's own
    /// figures say.
    fn hold(&self, kind: Kind, total: Option<u64>) -> bool {
        match kind {
            Kind::Memory => waited(self.pressure.memory) || self.memory(total).is_some(),
            Kind::Io => waited(self.pressure.io),
            Kind::Cpu => waited(self.pressure.cpu) || self.cpu >= CPU_BUSY,
            Kind::CpuHeldBack => waited(self.pressure.cpu),
            Kind::OomKill | Kind::CgroupMemoryLimit | Kind::OneCpu => false,
        }
    }
}

fn waited(share: Option<f64>) -> bool {
    share.is_some_and(|share| share >= WAITING)
}

impl Around {
    /// From one-minute summaries, or steps of several: the worst of each.
    pub fn of_series(series: &Series) -> Self {
        let max = |stat: &Option<tm_schema::Stat>| stat.as_ref().map(|stat| stat.max);
        let readings = series.points.iter().map(|point| Reading {
            from_ms: point.at_ms,
            to_ms: point.at_ms.saturating_add(series.step_ms),
            figures: Figures {
                cpu: point.cpu_usage.max,
                memory_available: point.memory_available.min,
                pressure: Waiting {
                    cpu: max(&point.pressure.cpu),
                    memory: max(&point.pressure.memory),
                    io: max(&point.pressure.io),
                },
            },
        });
        Self {
            readings: readings.collect(),
            gap_ms: series.step_ms / 2,
        }
    }

    /// From figures of single moments, with their times: the seconds just
    /// gone by.
    pub fn of_samples(samples: impl IntoIterator<Item = (u64, Figures)>) -> Self {
        let readings = samples.into_iter().map(|(at_ms, figures)| Reading {
            from_ms: at_ms,
            to_ms: at_ms,
            figures,
        });
        let mut readings: Vec<_> = readings.collect();
        // A clock that was set back must not make a run of them endless.
        readings.sort_by_key(|reading| reading.from_ms);
        Self {
            readings,
            gap_ms: SAMPLE_GAP_MS,
        }
    }

    /// The readings in which something was wrong, the nearest to `at_ms`
    /// first: when each begins and ends. Of two as near, the earlier.
    pub fn troubles(&self, at_ms: u64, memory_total: Option<u64>) -> Vec<(u64, u64)> {
        let mut found: Vec<&Reading> = (self.readings.iter())
            .filter(|reading| {
                [Kind::Memory, Kind::Io, Kind::Cpu]
                    .iter()
                    .any(|kind| reading.figures.hold(*kind, memory_total))
            })
            .collect();
        found.sort_by_key(|reading| reading.distance(at_ms));
        (found.iter())
            .map(|reading| (reading.from_ms, reading.to_ms))
            .collect()
    }

    fn lasted(&self, kind: Kind, at_ms: u64, total: Option<u64>) -> Option<Lasted> {
        let holds = |reading: &Reading| reading.figures.hold(kind, total);
        let (at, nearest) = self
            .readings
            .iter()
            .enumerate()
            .filter(|(_, reading)| holds(reading))
            .min_by_key(|(_, reading)| reading.distance(at_ms))?;
        if nearest.distance(at_ms) > self.gap_ms {
            return None;
        }
        let next = |a: &Reading, b: &Reading| b.from_ms.saturating_sub(a.to_ms) <= self.gap_ms;
        let (mut first, mut last) = (at, at);
        while first > 0
            && holds(&self.readings[first - 1])
            && next(&self.readings[first - 1], &self.readings[first])
        {
            first -= 1;
        }
        while last + 1 < self.readings.len()
            && holds(&self.readings[last + 1])
            && next(&self.readings[last], &self.readings[last + 1])
        {
            last += 1;
        }
        // Known to have an end only where the reading beside it is known.
        let open_before = first == 0 || !next(&self.readings[first - 1], &self.readings[first]);
        let open_after = last + 1 == self.readings.len()
            || !next(&self.readings[last], &self.readings[last + 1]);
        Some(Lasted {
            from_ms: self.readings[first].from_ms,
            to_ms: self.readings[last].to_ms,
            maybe_longer_before: open_before,
            maybe_longer_after: open_after,
        })
    }
}

impl Reading {
    fn distance(&self, at_ms: u64) -> u64 {
        (self.from_ms.saturating_sub(at_ms)).max(at_ms.saturating_sub(self.to_ms))
    }
}

/// Why the host was as it was at `moment`.
pub fn diagnose(moment: &Moment, around: &Around) -> Diagnosis {
    let figures = Figures::of(moment);
    let total = moment.machine.as_ref().map(|machine| machine.memory_total);
    let mut findings = Vec::new();
    let places = OnceCell::new();
    findings.extend(oom_kills(moment, &places, &figures, total));
    findings.extend(memory(moment, &places, &figures, total));
    let short_of_memory = findings
        .iter()
        .any(|finding: &Finding| finding.kind == Kind::Memory)
        && waited(figures.pressure.memory);
    findings.extend(io(moment, &places, &figures, short_of_memory));
    findings.extend(cpu(moment, &figures));
    findings.extend(at_limit(moment));
    findings.extend(one_cpu(moment));
    for finding in &mut findings {
        finding.lasted = around.lasted(finding.kind, moment.at_ms, total);
    }
    // Stable: in the order above within one status.
    findings.sort_by_key(|finding| Reverse(finding.status));

    let mut unseen = Vec::new();
    let Waiting { cpu, memory, io } = &moment.pressure;
    if cpu.is_none() && memory.is_none() && io.is_none() {
        unseen.push(Unseen::Pressure);
    }
    if moment.cgroups.is_empty() {
        unseen.push(Unseen::Cgroups);
    }
    if moment.summary {
        unseen.push(Unseen::Detail);
    } else if findings.iter().any(|finding| finding.kind == Kind::Io)
        && (moment.processes.iter())
            .any(|process| process.read.is_none() && process.write.is_none())
    {
        unseen.push(Unseen::OthersIo);
    }
    Diagnosis {
        status: findings
            .first()
            .map_or(Status::Ok, |finding| finding.status),
        asked_ms: None,
        at_ms: moment.at_ms,
        window_ms: moment.window_ms,
        summary: moment.summary,
        cpus: moment.cpus(),
        findings,
        unseen,
    }
}

impl Diagnosis {
    /// Whether something was wrong, and who used what was short, or waited
    /// for it, is known.
    pub fn explains(&self) -> bool {
        (self.findings.iter()).any(|finding| finding.status != Status::Ok && finding.explained())
    }
}

impl Finding {
    /// Whether it names anyone.
    pub fn explained(&self) -> bool {
        !(self.causes.is_empty() && self.waiting.is_empty())
    }

    fn new(kind: Kind, status: Status, what: String) -> Self {
        Self {
            kind,
            status,
            what,
            evidence: Vec::new(),
            lasted: None,
            follows: None,
            causes: Vec::new(),
            waiting: Vec::new(),
        }
    }
}

fn evidence(measure: Measure, value: f64, unit: Unit, limit: Option<f64>) -> Evidence {
    Evidence {
        measure,
        value: finite(value),
        unit,
        limit,
    }
}

/// The evidence of a pressure, if it is known, whether or not it counts.
fn pressure(measure: Measure, share: Option<f64>) -> Option<Evidence> {
    Some(evidence(measure, share?, Unit::Share, Some(WAITING)))
}

/// Sums of what a host says can pass what JSON carries.
fn finite(value: f64) -> f64 {
    value.clamp(f64::MIN, f64::MAX)
}

fn oom_kills<'a>(
    moment: &'a Moment,
    places: &OnceCell<Places<'a>>,
    figures: &Figures,
    total: Option<u64>,
) -> Option<Finding> {
    let count = moment.killed.len();
    let what = match count {
        0 => return None,
        1 => "The kernel killed for lack of memory in a cgroup".into(),
        _ => format!("The kernel killed for lack of memory in {count} cgroups"),
    };
    let mut finding = Finding::new(Kind::OomKill, Status::Degraded, what);
    let kills = evidence(Measure::OomKills, count as f64, Unit::Count, Some(1.0));
    finding.evidence.push(kills);
    let suspect = |path: &str| Suspect {
        value: (moment.cgroups.iter())
            .find(|group| group.path == path)
            .and_then(|group| group.memory)
            .map(|memory| memory as f64),
        unit: Unit::Bytes,
        processes: processes_in(moment, path, |process| Some(process.memory as f64)),
        cgroup: Some(path.to_owned()),
    };
    // The kernel counts a kill where the process was, also when it was the
    // machine that ran out. Then whatever held the most is behind it, and
    // not who was killed. A cgroup with a limit, its own or of one above
    // it, can have run out by itself. Without one it need not have been the
    // machine: a summary does not hold limits, and a kill in a cgroup that
    // is gone is told of the one above it. So the machine has to have been
    // short too.
    let limited = |path: &str| {
        (moment.cgroups.iter()).any(|group| {
            group.limit.is_some() && (group.path == path || is_below(path, &group.path))
        })
    };
    // Few are looked at, as each is looked for among all cgroups.
    let killed = &moment.killed[..count.min(CONSIDERED)];
    let (of_cgroup, of_machine): (Vec<&String>, Vec<&String>) =
        killed.iter().partition(|path| limited(path));
    let short = waited(figures.pressure.memory) || figures.memory(total).is_some();
    if short && !of_machine.is_empty() {
        finding.causes = memory_holders(moment, places);
    }
    let room = MOST - finding.causes.len();
    let own = of_cgroup.iter().take(room).map(|path| suspect(path));
    finding.causes.extend(own);
    let places = of_machine.iter().chain(&of_cgroup).take(MOST);
    finding.waiting = places.map(|path| suspect(path)).collect();
    Some(finding)
}

fn memory<'a>(
    moment: &'a Moment,
    places: &OnceCell<Places<'a>>,
    figures: &Figures,
    total: Option<u64>,
) -> Option<Finding> {
    let left = figures.memory(total);
    let pressed = figures.pressure.memory.filter(|share| waited(Some(*share)));
    let status = match (pressed, left) {
        (Some(_), _) => Status::Degraded,
        (None, left) => left?,
    };
    let used = total
        .filter(|total| *total > 0)
        .map(|total| 1.0 - share(figures.memory_available, total));
    let what = match (pressed, used) {
        (Some(share), _) => waited_for("memory", share, moment),
        (None, used) => format!("{} of the memory was in use", percent(used.unwrap_or(1.0))),
    };
    let mut finding = Finding::new(Kind::Memory, status, what);
    let pressure = pressure(Measure::MemoryPressure, figures.pressure.memory);
    finding.evidence.extend(pressure);
    finding.evidence.extend(used.map(|used| {
        let limit = 1.0 - crate::status::MEMORY_LOW;
        evidence(Measure::MemoryUse, used, Unit::Share, Some(limit))
    }));
    if moment.swap_used > 0 {
        let used = moment.swap_used as f64;
        finding
            .evidence
            .push(evidence(Measure::SwapUsed, used, Unit::Bytes, None));
    }
    finding.causes = memory_holders(moment, places);
    finding.waiting = waiters(moment, |waiting| waiting.memory, |_| false);
    Some(finding)
}

/// What held the most memory. A cgroup is charged for the files it read
/// too, which the kernel drops when memory is wanted, so its processes'
/// own memory counts, up to what it is charged with: what they share is
/// in the figure of each.
fn memory_holders<'a>(moment: &'a Moment, places: &OnceCell<Places<'a>>) -> Vec<Suspect> {
    let used = moment.machine.as_ref().map(|machine| {
        let used = machine.memory_total.saturating_sub(moment.memory_available);
        used as f64
    });
    let of = |process: &Proc| Some(process.memory as f64);
    let places = places.get_or_init(|| Places::of(moment));
    places.leading(of, true, used, 0.0, Unit::Bytes)
}

fn io<'a>(
    moment: &'a Moment,
    places: &OnceCell<Places<'a>>,
    figures: &Figures,
    short_of_memory: bool,
) -> Option<Finding> {
    let share = figures.pressure.io.filter(|share| waited(Some(*share)))?;
    let what = waited_for("storage", share, moment);
    let mut finding = Finding::new(Kind::Io, Status::Busy, what);
    let pressure = pressure(Measure::IoPressure, Some(share));
    finding.evidence.extend(pressure);
    let sleeps = |process: &Proc| process.state == Some(ProcState::DiskSleep);
    let asleep = moment.processes.iter().filter(|p| sleeps(p)).count();
    if asleep > 0 {
        finding.evidence.push(evidence(
            Measure::DiskWaiters,
            asleep as f64,
            Unit::Count,
            None,
        ));
    }
    // Memory that is short is read back from storage again and again.
    finding.follows = short_of_memory.then_some(Kind::Memory);
    let places = places.get_or_init(|| Places::of(moment));
    finding.causes = places.leading(rate, false, None, LEAST_RATE, Unit::BytesPerSecond);
    finding.waiting = waiters(moment, |waiting| waiting.io, sleeps);
    Some(finding)
}

/// What a process reads and writes in a second, if either is known.
fn rate(process: &Proc) -> Option<f64> {
    match (process.read, process.write) {
        (None, None) => None,
        (read, write) => Some(read.unwrap_or(0) as f64 + write.unwrap_or(0) as f64),
    }
}

fn cpu(moment: &Moment, figures: &Figures) -> Option<Finding> {
    let used = figures.cpu;
    let share = figures.pressure.cpu.filter(|share| waited(Some(*share)));
    let worth = (moment.cpus())
        .map(|cpus| used * f64::from(cpus))
        .filter(|worth| *worth > 1.0)
        .map_or_else(String::new, |worth| format!(" ({} CPUs)", number(worth, 1)));
    let busy = format!("{} busy{worth}", percent(used));
    let free = used < CPUS_FREE;
    let (kind, what) = match share.map(|share| waited_for("a CPU", share, moment)) {
        // A summary does not say who waited.
        Some(waited) if free && moment.summary => (
            Kind::Cpu,
            format!("{waited}, though the CPUs were at most {busy}"),
        ),
        Some(waited) if free && held_back(moment) => (
            Kind::CpuHeldBack,
            format!(
                "{waited}, though the CPUs were {busy}: likely a CPU quota, \
                 or tasks bound to few CPUs"
            ),
        ),
        Some(waited) if free => (
            Kind::Cpu,
            format!("{waited}; at their end the CPUs were {busy}"),
        ),
        Some(waited) => (Kind::Cpu, waited),
        None if used >= CPU_BUSY => (Kind::Cpu, format!("The CPUs were {busy}")),
        None => return None,
    };
    let mut finding = Finding::new(kind, Status::Busy, what);
    let pressure = pressure(Measure::CpuPressure, figures.pressure.cpu);
    finding.evidence.extend(pressure);
    let limit = (kind == Kind::Cpu).then_some(CPU_BUSY);
    finding
        .evidence
        .push(evidence(Measure::CpuUse, used, Unit::Share, limit));
    finding.waiting = waiters(moment, |waiting| waiting.cpu, |_| false);
    if kind == Kind::Cpu && !(free && moment.summary) {
        finding.causes = cpu_users(moment);
    }
    Some(finding)
}

/// Whether a cgroup waits for a CPU that uses some.
fn held_back(moment: &Moment) -> bool {
    (moment.cgroups.iter()).any(|group| waited(group.pressure.cpu) && group.cpu >= Some(STILL_USES))
}

/// In words, how much was waited: pressure is a mean of ten seconds.
fn waited_for(what: &str, share: f64, moment: &Moment) -> String {
    let share = percent(share);
    match moment.summary {
        true => format!("Tasks waited for {what} up to {share} of the time"),
        false => format!("Tasks waited for {what} {share} of the last ten seconds"),
    }
}

/// What used the CPUs the most. Of cgroups, by the kernel's own account,
/// which has what processes used that ended before they were seen.
fn cpu_users(moment: &Moment) -> Vec<Suspect> {
    let of = |process: &Proc| process.cpu;
    let used = (moment.cpus()).map(|cpus| moment.cpu * f64::from(cpus));
    if moment.cgroups.is_empty() {
        return Places::of(moment).leading(of, false, used, LEAST_CPUS, Unit::Cpus);
    }
    // Without the size of the machine: of what its largest cgroup used.
    let used = used.unwrap_or_else(|| {
        let of_groups = moment.cgroups.iter().filter_map(|group| group.cpu);
        of_groups.fold(0.0, f64::max)
    });
    let least = (used * NAMED).max(LEAST_CPUS);
    let named = leading(&moment.cgroups, |group| group.cpu, least);
    let suspects = named.into_iter().map(|(group, value)| Suspect {
        cgroup: Some(group.path.clone()),
        value: Some(value),
        unit: Unit::Cpus,
        processes: processes_in(moment, &group.path, of),
    });
    let mut suspects: Vec<Suspect> = suspects.collect();
    // The root is not among the cgroups. What is in it itself is mostly
    // the kernel's own threads.
    let in_root = |process: &&Proc| process.cgroup.as_deref() == Some("/");
    let of_root = moment.processes.iter().filter(in_root);
    let value: f64 = of_root.clone().filter_map(of).sum();
    if value >= least {
        suspects.push(Suspect {
            cgroup: Some("/".into()),
            value: Some(finite(value)),
            unit: Unit::Cpus,
            processes: top(of_root, &of),
        });
        suspects.sort_by(|a, b| most_first(a.value, b.value));
        suspects.truncate(MOST);
    }
    suspects
}

/// Cgroups that are at their own limit, which the host's figures do not
/// show.
fn at_limit(moment: &Moment) -> Option<Finding> {
    let full = |group: &&Group| {
        let (Some(memory), Some(limit)) = (group.memory, group.limit) else {
            return false;
        };
        limit > 0 && share(memory, limit) >= AT_LIMIT && waited(group.pressure.memory)
    };
    let mut full: Vec<&Group> = moment.cgroups.iter().filter(full).collect();
    if full.is_empty() {
        return None;
    }
    let what = match full.len() {
        1 => "A cgroup was at its memory limit, and waited for memory".into(),
        count => format!("{count} cgroups were at their memory limits, and waited for memory"),
    };
    full.sort_by(|a, b| most_first(a.pressure.memory, b.pressure.memory));
    let mut finding = Finding::new(Kind::CgroupMemoryLimit, Status::Ok, what);
    let causes = full.into_iter().take(MOST).map(|group| Suspect {
        cgroup: Some(group.path.clone()),
        value: group.memory.map(|memory| memory as f64),
        unit: Unit::Bytes,
        processes: processes_in(moment, &group.path, |process| Some(process.memory as f64)),
    });
    finding.causes = causes.collect();
    Some(finding)
}

/// Processes held up by one CPU while there are others.
fn one_cpu(moment: &Moment) -> Option<Finding> {
    if moment.cpus().is_none_or(|cpus| cpus < 2) {
        return None;
    }
    let mut maxed: Vec<&Proc> = (moment.processes.iter())
        .filter(|process| {
            process
                .cpu
                .is_some_and(|cpu| (MAXED..MORE_THAN_ONE).contains(&cpu))
        })
        .collect();
    let what = match maxed.len() {
        0 => return None,
        1 => "A process used all of one CPU".into(),
        count => format!("{count} processes used all of one CPU each"),
    };
    maxed.sort_by(|a, b| most_first(a.cpu, b.cpu));
    let mut finding = Finding::new(Kind::OneCpu, Status::Ok, what);
    let causes = maxed.into_iter().take(MOST).map(|process| Suspect {
        cgroup: process.cgroup.clone(),
        value: None,
        unit: Unit::Cpus,
        processes: vec![suspect(process, process.cpu)],
    });
    finding.causes = causes.collect();
    Some(finding)
}

fn most_first(a: Option<f64>, b: Option<f64>) -> std::cmp::Ordering {
    b.unwrap_or(0.0).total_cmp(&a.unwrap_or(0.0))
}

/// Whether the cgroup `path` is below `above`.
fn is_below(path: &str, above: &str) -> bool {
    match path.strip_prefix(above) {
        Some(rest) => rest.starts_with('/') || (above == "/" && !rest.is_empty()),
        None => false,
    }
}

/// The cgroups with the largest figures, of at least `least`, deepest
/// first.
fn largest(groups: &[Group], of: impl Fn(&Group) -> Option<f64>, least: f64) -> Vec<(&Group, f64)> {
    let mut largest: Vec<(&Group, f64)> = groups
        .iter()
        .filter_map(|group| Some((group, of(group)?)))
        .filter(|(_, value)| *value > 0.0 && *value >= least)
        .collect();
    let depth = |group: &Group| group.path.bytes().filter(|byte| *byte == b'/').count();
    largest.sort_by(|a, b| b.1.total_cmp(&a.1));
    largest.truncate(CONSIDERED);
    largest.sort_by_cached_key(|(group, _)| Reverse(depth(group)));
    largest
}

/// The cgroups to name for a figure that has that of the cgroups below in
/// it: each for what it has beyond those below it that are named. So a
/// service is named and not the slice it is in, and a slice of which no
/// part stands out is named itself.
fn leading(groups: &[Group], of: impl Fn(&Group) -> Option<f64>, least: f64) -> Vec<(&Group, f64)> {
    let mut named: Vec<(&Group, f64)> = Vec::new();
    for (group, value) in largest(groups, of, least) {
        let below: f64 = (named.iter())
            .filter(|(other, _)| is_below(&other.path, &group.path))
            .map(|(_, own)| own)
            .sum();
        let own = value - below;
        if own > 0.0 && own >= least {
            named.push((group, own));
        }
    }
    named.sort_by(|a, b| b.1.total_cmp(&a.1));
    named.truncate(MOST);
    named
}

/// The cgroups that waited the most, without those that only have one
/// below them that did; and of their processes, those that `asleep` says
/// are waiting now.
fn waiters(
    moment: &Moment,
    of: impl Fn(&Waiting) -> Option<f64>,
    asleep: impl Fn(&Proc) -> bool,
) -> Vec<Suspect> {
    let mut named: Vec<(&Group, f64)> = Vec::new();
    for (group, value) in largest(&moment.cgroups, |group| of(&group.pressure), WAITING) {
        let told = named.iter().any(|(other, waited)| {
            is_below(&other.path, &group.path) && *waited >= value * SAME_WAIT
        });
        if !told {
            named.push((group, value));
        }
    }
    named.sort_by(|a, b| b.1.total_cmp(&a.1));
    named.truncate(MOST);
    let suspects = named.into_iter().map(|(group, value)| Suspect {
        cgroup: Some(group.path.clone()),
        value: Some(value),
        unit: Unit::Share,
        processes: (moment.processes.iter())
            .filter(|process| is_in(process, &group.path) && asleep(process))
            .take(MOST)
            .map(|process| suspect(process, None))
            .collect(),
    });
    suspects.collect()
}

/// The processes by the cgroup each is in itself, not counting those of
/// the cgroups below it; one in none has a place of its own. Worked out
/// once, as the paths may be long and many.
struct Places<'a> {
    processes: &'a [Proc],
    /// The place of each process.
    of: Vec<usize>,
    /// Of each place, its path and the memory it is charged with.
    places: Vec<(Option<&'a str>, Option<u64>)>,
}

impl<'a> Places<'a> {
    fn of(moment: &'a Moment) -> Self {
        let mut places = Vec::new();
        let mut known: HashMap<&str, usize> = HashMap::new();
        let mut of = Vec::with_capacity(moment.processes.len());
        for process in &moment.processes {
            let path = process.cgroup.as_deref();
            let next = places.len();
            let place = path.map_or(next, |path| *known.entry(path).or_insert(next));
            if place == next {
                places.push((path, None));
            }
            of.push(place);
        }
        for group in &moment.cgroups {
            if let Some(place) = known.get(group.path.as_str()) {
                places[*place].1 = group.memory;
            }
        }
        let processes = &moment.processes;
        Self {
            processes,
            of,
            places,
        }
    }

    /// Names the places whose processes have the most of `of` together: a
    /// tenth of `all`, or of the sum if that is not known, and `least`.
    /// With `charged`, a cgroup has no more than the memory it is charged
    /// with.
    fn leading(
        &self,
        of: impl Fn(&Proc) -> Option<f64>,
        charged: bool,
        all: Option<f64>,
        least: f64,
        unit: Unit,
    ) -> Vec<Suspect> {
        let mut sums = vec![0.0; self.places.len()];
        for (process, place) in self.processes.iter().zip(&self.of) {
            sums[*place] += of(process).unwrap_or(0.0);
        }
        if charged {
            for (sum, (_, memory)) in sums.iter_mut().zip(&self.places) {
                *sum = memory.map_or(*sum, |memory| sum.min(memory as f64));
            }
        }
        let least = (all.unwrap_or_else(|| sums.iter().sum()) * NAMED).max(least);
        let mut named: Vec<(usize, f64)> = (sums.into_iter().enumerate())
            .filter(|(_, sum)| *sum > 0.0 && *sum >= least)
            .collect();
        // Stable: of two with as much, the one met first.
        named.sort_by(|a, b| b.1.total_cmp(&a.1));
        named.truncate(MOST);
        let suspects = named.into_iter().map(|(place, sum)| {
            let inside = self.processes.iter().zip(&self.of);
            let inside = inside.filter(|(_, of)| **of == place);
            Suspect {
                cgroup: self.places[place].0.map(str::to_owned),
                value: Some(finite(sum)),
                unit,
                processes: top(inside.map(|(process, _)| process), &of),
            }
        });
        suspects.collect()
    }
}

fn is_in(process: &Proc, path: &str) -> bool {
    (process.cgroup.as_deref()).is_some_and(|cgroup| cgroup == path || is_below(cgroup, path))
}

/// The processes in a cgroup, or one below it, with the most of `of`.
fn processes_in(
    moment: &Moment,
    path: &str,
    of: impl Fn(&Proc) -> Option<f64>,
) -> Vec<SuspectProcess> {
    let inside = moment.processes.iter().filter(|p| is_in(p, path));
    top(inside, &of)
}

fn top<'a>(
    processes: impl IntoIterator<Item = &'a Proc>,
    of: &impl Fn(&Proc) -> Option<f64>,
) -> Vec<SuspectProcess> {
    let mut top: Vec<(&Proc, f64)> = processes
        .into_iter()
        .filter_map(|process| Some((process, of(process)?)))
        .filter(|(_, value)| *value > 0.0)
        .collect();
    top.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.pid.cmp(&b.0.pid)));
    top.truncate(MOST);
    top.into_iter()
        .map(|(process, value)| suspect(process, Some(value)))
        .collect()
}

fn suspect(process: &Proc, value: Option<f64>) -> SuspectProcess {
    SuspectProcess {
        pid: process.pid,
        name: process.name.clone(),
        uid: process.uid,
        cmdline: process.cmdline.clone(),
        value,
        started_ms: process.started_ms,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::moment::Peak;
    use crate::tests::{group, moment, proc};

    fn alone(moment: &Moment) -> Diagnosis {
        diagnose(moment, &Around::default())
    }

    fn kinds(diagnosis: &Diagnosis) -> Vec<Kind> {
        (diagnosis.findings.iter())
            .map(|finding| finding.kind)
            .collect()
    }

    fn named(suspects: &[Suspect]) -> Vec<(&str, f64)> {
        suspects
            .iter()
            .map(|suspect| {
                (
                    suspect.cgroup.as_deref().unwrap_or("-"),
                    suspect.value.unwrap_or(-1.0),
                )
            })
            .collect()
    }

    /// The one minute at 0 and those after it, of which `bad` have I/O
    /// pressure.
    fn minutes(count: u64, bad: &[u64]) -> Around {
        let readings = (0..count).map(|minute| Reading {
            from_ms: minute * 60_000,
            to_ms: (minute + 1) * 60_000,
            figures: Figures {
                cpu: 0.1,
                memory_available: 6 << 30,
                pressure: Waiting {
                    io: Some(if bad.contains(&minute) { 0.6 } else { 0.0 }),
                    ..Waiting::default()
                },
            },
        });
        Around {
            readings: readings.collect(),
            gap_ms: 30_000,
        }
    }

    #[test]
    fn a_quiet_host_has_nothing_wrong_and_says_what_was_not_seen() {
        let diagnosis = alone(&moment());
        assert_eq!(diagnosis.status, Status::Ok);
        assert!(diagnosis.findings.is_empty());
        assert_eq!(diagnosis.unseen, [Unseen::Pressure, Unseen::Cgroups]);
    }

    #[test]
    fn a_service_is_named_and_not_the_slice_it_is_in() {
        let mut moment = moment();
        moment.cpu = 0.95;
        moment.pressure.cpu = Some(0.4);
        moment.cgroups = vec![
            group("/system.slice", 3.1),
            group("/system.slice/build.service", 3.0),
            group("/system.slice-other", 0.1),
            // No part of it stands out.
            group("/user.slice", 0.6),
            group("/user.slice/a", 0.3),
            group("/user.slice/b", 0.3),
        ];
        let mut compiler = proc(7, "cc1", "/system.slice/build.service/x");
        compiler.cpu = Some(0.9);
        compiler.started_ms = Some(5);
        moment.processes = vec![proc(1, "init", "/init.scope"), compiler];
        let diagnosis = alone(&moment);
        assert_eq!(kinds(&diagnosis), [Kind::Cpu]);
        let causes = &diagnosis.findings[0].causes;
        assert_eq!(
            named(causes),
            [("/system.slice/build.service", 3.0), ("/user.slice", 0.6)]
        );
        assert_eq!(causes[0].processes.len(), 1);
        assert_eq!(causes[0].processes[0].pid, 7);
        assert_eq!(causes[0].processes[0].started_ms, Some(5));
        assert_eq!(diagnosis.status, Status::Busy);
    }

    #[test]
    fn waiting_for_a_cpu_with_cpus_free_is_told_apart() {
        let mut moment = moment();
        moment.cpu = 0.3;
        moment.pressure.cpu = Some(0.5);
        moment.cgroups = vec![group("/a", 0.5), group("/a/capped", 0.5), group("/b", 0.5)];
        moment.cgroups[0].pressure.cpu = Some(0.9);
        moment.cgroups[1].pressure.cpu = Some(0.9);
        let diagnosis = alone(&moment);
        assert_eq!(kinds(&diagnosis), [Kind::CpuHeldBack]);
        let finding = &diagnosis.findings[0];
        assert_eq!(named(&finding.waiting), [("/a/capped", 0.9)]);
        assert!(finding.causes.is_empty());

        // It has just stopped, and what it waited is not yet forgotten.
        for group in &mut moment.cgroups {
            group.cpu = Some(0.0);
        }
        moment.cpu = 0.0;
        assert_eq!(kinds(&alone(&moment)), [Kind::Cpu]);
    }

    #[test]
    fn storage_is_blamed_on_who_uses_it_and_on_memory_that_is_short() {
        let mut moment = moment();
        moment.pressure.io = Some(0.64);
        moment.cgroups = vec![group("/backup", 0.1), group("/app", 0.1)];
        moment.cgroups[1].pressure.io = Some(0.55);
        let mut rsync = proc(8, "rsync", "/backup");
        (rsync.read, rsync.write) = (Some(40 << 20), None);
        let mut app = proc(9, "app", "/app");
        app.state = Some(ProcState::DiskSleep);
        moment.processes = vec![rsync, app];
        let diagnosis = alone(&moment);
        assert_eq!(kinds(&diagnosis), [Kind::Io]);
        let finding = &diagnosis.findings[0];
        assert_eq!(finding.follows, None);
        assert_eq!(named(&finding.causes), [("/backup", f64::from(40 << 20))]);
        assert_eq!(finding.waiting[0].processes[0].name, "app");
        assert_eq!(finding.evidence[1].measure, Measure::DiskWaiters);
        // The I/O of the other could not be read.
        assert_eq!(diagnosis.unseen, [Unseen::OthersIo]);

        moment.pressure.memory = Some(0.3);
        let diagnosis = alone(&moment);
        assert_eq!(kinds(&diagnosis), [Kind::Memory, Kind::Io]);
        assert_eq!(diagnosis.findings[1].follows, Some(Kind::Memory));
        assert_eq!(diagnosis.status, Status::Degraded);
    }

    #[test]
    fn memory_is_blamed_on_what_processes_hold_and_not_on_files_read() {
        let mut moment = moment();
        moment.memory_available = (8 << 30) / 50;
        moment.cgroups = vec![group("/files", 0.0), group("/forks", 0.0)];
        moment.cgroups[0].memory = Some(6 << 30);
        moment.cgroups[1].memory = Some(2 << 30);
        let mut reader = proc(1, "reader", "/files");
        reader.memory = 10 << 20;
        // Three that share what they hold.
        let fork = |pid| Proc {
            memory: (3 << 30) / 2,
            ..proc(pid, "fork", "/forks")
        };
        // In no cgroup.
        let bare = Proc {
            cgroup: None,
            memory: 1 << 30,
            ..proc(5, "bare", "")
        };
        moment.processes = vec![reader, fork(2), fork(3), fork(4), bare];
        let diagnosis = alone(&moment);
        let finding = &diagnosis.findings[0];
        assert_eq!(finding.status, Status::Degraded);
        assert_eq!(
            named(&finding.causes),
            [("/forks", (2u64 << 30) as f64), ("-", (1u64 << 30) as f64)]
        );
        assert_eq!(finding.causes[1].processes[0].name, "bare");
    }

    #[test]
    fn a_kill_is_blamed_on_what_held_the_most_unless_its_cgroup_has_a_limit() {
        let mut moment = moment();
        moment.processes = vec![Proc {
            memory: 5 << 30,
            ..proc(1, "leak", "/app")
        }];
        // The machine had enough: it is not known what ran out.
        moment.killed = vec!["/victim".into()];
        let finding = &alone(&moment).findings[0];
        assert!(finding.causes.is_empty());
        assert_eq!(named(&finding.waiting), [("/victim", -1.0)]);
        // It had not.
        moment.memory_available = 1 << 28;
        let finding = &alone(&moment).findings[0];
        assert_eq!(named(&finding.causes), [("/app", (5u64 << 30) as f64)]);
        assert_eq!(named(&finding.waiting), [("/victim", -1.0)]);
        // Kills elsewhere do not hide that.
        moment.cgroups = vec![group("/u", 0.0)];
        moment.cgroups[0].limit = Some(100);
        moment.killed = ["/u/1", "/u/2", "/u/3", "/victim"].map(String::from).into();
        let causes = &alone(&moment).findings[0].causes;
        assert_eq!(causes[0].cgroup.as_deref(), Some("/app"));
        // One with a limit, here of the cgroup above it, is where it was.
        moment.killed = vec!["/u/1".into()];
        let causes = &alone(&moment).findings[0].causes;
        assert_eq!(named(causes), [("/u/1", -1.0)]);
    }

    #[test]
    fn nobody_is_blamed_for_the_little_that_is_used_once_a_load_has_stopped() {
        let mut moment = moment();
        moment.cpu = 0.005;
        moment.pressure.cpu = Some(0.5);
        moment.pressure.io = Some(0.5);
        moment.cgroups = vec![group("/sshd", 0.015)];
        let mut journal = proc(2, "journald", "/journal");
        journal.write = Some(4096);
        moment.processes = vec![journal];
        for finding in alone(&moment).findings {
            assert!(finding.causes.is_empty(), "{finding:?}");
        }
    }

    #[test]
    fn what_the_kernels_own_threads_use_is_named_too() {
        let mut moment = moment();
        moment.cpu = 0.9;
        moment.cgroups = vec![group("/a", 0.2)];
        let mut swapper = proc(50, "kswapd0", "/");
        swapper.cpu = Some(3.0);
        moment.processes = vec![swapper];
        let finding = &alone(&moment).findings[0];
        assert_eq!(finding.what, "The CPUs were 90.0% busy (3.6 CPUs)");
        assert_eq!(named(&finding.causes), [("/", 3.0)]);
        assert_eq!(finding.causes[0].processes[0].name, "kswapd0");
    }

    #[test]
    fn what_does_not_slow_the_host_is_told_without_a_status() {
        let mut moment = moment();
        moment.cgroups = vec![group("/db", 0.1)];
        moment.cgroups[0].memory = Some(99);
        moment.cgroups[0].limit = Some(100);
        moment.cgroups[0].pressure.memory = Some(0.5);
        let mut spin = proc(3, "spin", "/x");
        spin.cpu = Some(1.0);
        let mut wide = proc(4, "wide", "/x");
        wide.cpu = Some(2.0);
        moment.processes = vec![spin, wide];
        let diagnosis = alone(&moment);
        assert_eq!(kinds(&diagnosis), [Kind::CgroupMemoryLimit, Kind::OneCpu]);
        assert_eq!(diagnosis.status, Status::Ok);
        assert_eq!(diagnosis.findings[1].causes[0].processes[0].pid, 3);
        assert_eq!(diagnosis.findings[1].causes.len(), 1);
    }

    #[test]
    fn a_summary_is_judged_by_its_worst() {
        let mut moment = moment();
        moment.summary = true;
        moment.pressure.io = Some(0.05);
        moment.peak = Some(Peak {
            cpu: 0.2,
            memory_available: 6 << 30,
            pressure: Waiting {
                io: Some(0.7),
                ..Waiting::default()
            },
        });
        let diagnosis = alone(&moment);
        assert_eq!(kinds(&diagnosis), [Kind::Io]);
        assert_eq!(diagnosis.findings[0].evidence[0].value, 0.7);
        assert!(diagnosis.unseen.contains(&Unseen::Detail));
    }

    #[test]
    fn how_long_it_lasted_ends_where_it_was_over_or_nothing_is_known() {
        let lasted = |around: &Around, at_ms| around.lasted(Kind::Io, at_ms, None);
        let around = minutes(10, &[0, 1, 4, 5, 6]);
        assert_eq!(
            lasted(&around, 5 * 60_000 + 1),
            Some(Lasted {
                from_ms: 4 * 60_000,
                to_ms: 7 * 60_000,
                maybe_longer_before: false,
                maybe_longer_after: false,
            })
        );
        let first = lasted(&around, 1).unwrap();
        assert!(first.maybe_longer_before && !first.maybe_longer_after);
        assert_eq!(lasted(&around, 9 * 60_000), None);
        // Nothing was recorded in minute 5.
        let mut gap = around;
        gap.readings.remove(5);
        let before = lasted(&gap, 4 * 60_000 + 1).unwrap();
        assert_eq!(before.to_ms, 5 * 60_000);
        assert!(before.maybe_longer_after);
    }

    #[test]
    fn the_nearest_trouble_is_found_and_the_earlier_of_two() {
        let around = minutes(10, &[1, 7]);
        let near = |minute: u64| {
            around
                .troubles(minute * 60_000 + 30_000, None)
                .first()
                .copied()
        };
        assert_eq!(near(2), Some((60_000, 120_000)));
        assert_eq!(near(6), Some((420_000, 480_000)));
        assert_eq!(near(4), Some((60_000, 120_000)));
        assert_eq!(around.troubles(0, None).len(), 2);
        assert!(minutes(3, &[]).troubles(0, None).is_empty());
    }

    #[test]
    fn a_crowd_of_nested_cgroups_with_absurd_figures_is_got_through() {
        let mut moment = moment();
        moment.cpu = 1.0;
        moment.pressure.cpu = Some(1.0);
        let mut path = String::new();
        for depth in 0..2000 {
            path.push_str("/a");
            let mut group = group(&path, 1e308);
            group.pressure.cpu = Some(1.0);
            group.memory = Some(u64::MAX);
            moment.cgroups.push(group);
            moment.processes.push(Proc {
                cpu: Some(1e308),
                memory: u64::MAX,
                read: Some(u64::MAX),
                write: Some(u64::MAX),
                ..proc(depth, "x", &path)
            });
        }
        moment.pressure.io = Some(1.0);
        moment.pressure.memory = Some(1.0);
        let json = serde_json::to_string(&alone(&moment)).unwrap();
        assert!(!json.contains("null"), "{json}");
    }
}
