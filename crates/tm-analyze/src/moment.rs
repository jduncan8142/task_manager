// SPDX-License-Identifier: GPL-3.0-or-later
//! One shape for a host at a moment, whether that is a snapshot of now, a
//! snapshot from history or a one-minute summary, so that all three are
//! judged and shown the same way.

use tm_schema::{
    Cgroup, CpuCore, Event, EventKind, HistoryPoint, Pressure, ProcState, Process, PsiResource,
    Rollup, RollupCgroup, RollupProcess, Snapshot, Stat,
};

use crate::figures::share;

/// What does not change from one moment to the next. A summary does not
/// hold it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Machine {
    pub hostname: String,
    pub os: Option<String>,
    pub kernel: String,
    pub arch: String,
    pub cpus: u32,
    pub boot_ms: u64,
    pub memory_total: u64,
    pub swap_total: u64,
}

/// Share of the last ten seconds in which something waited for each.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Waiting {
    pub cpu: Option<f64>,
    pub memory: Option<f64>,
    pub io: Option<f64>,
}

impl Waiting {
    pub fn of(pressure: &Option<Pressure>) -> Self {
        let some = |resource: &Option<PsiResource>| Some(resource.as_ref()?.some.as_ref()?.avg10);
        pressure
            .as_ref()
            .map_or_else(Self::default, |pressure| Self {
                cpu: some(&pressure.cpu),
                memory: some(&pressure.memory),
                io: some(&pressure.io),
            })
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Moment {
    /// When it was taken; for a summary, the end of its window.
    pub at_ms: u64,
    pub window_ms: u64,
    /// A summary: averages, the most memory each process held, and only
    /// the busiest processes and cgroups.
    pub summary: bool,
    pub machine: Option<Machine>,
    /// Share of the whole machine.
    pub cpu: f64,
    pub per_cpu: Vec<CpuCore>,
    pub load1: f64,
    pub load5: Option<f64>,
    pub load15: Option<f64>,
    pub memory_available: u64,
    pub swap_used: u64,
    pub pressure: Waiting,
    /// A summary's extremes; `None` for a snapshot.
    pub peak: Option<Peak>,
    /// Cgroups in which the kernel killed for memory in the window, once
    /// each. A summary does not hold them: see [`Beside`].
    pub killed: Vec<String>,
    pub processes: Vec<Proc>,
    pub cgroups: Vec<Group>,
}

/// The worst of the window of a summary, whose other figures are means.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Peak {
    pub cpu: f64,
    pub memory_available: u64,
    pub pressure: Waiting,
}

/// A process.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Proc {
    pub pid: u32,
    /// With `pid`, tells processes apart.
    pub start_ticks: u64,
    /// Not known from a summary.
    pub started_ms: Option<u64>,
    /// 0 where it is not known.
    pub ppid: u32,
    pub uid: u32,
    pub name: String,
    pub cmdline: Vec<String>,
    pub cgroup: Option<String>,
    pub state: Option<ProcState>,
    pub threads: Option<u32>,
    /// Fraction of one CPU.
    pub cpu: Option<f64>,
    pub memory: u64,
    pub read: Option<u64>,
    pub write: Option<u64>,
}

/// A cgroup other than the root.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Group {
    pub path: String,
    /// Fraction of one CPU.
    pub cpu: Option<f64>,
    pub memory: Option<u64>,
    pub limit: Option<u64>,
    pub tasks: Option<u32>,
    pub pressure: Waiting,
}

impl Moment {
    pub fn of_snapshot(snapshot: Snapshot) -> Self {
        let (host, memory) = (snapshot.host, &snapshot.memory);
        let killed = killed(&snapshot.events);
        Self {
            at_ms: snapshot.taken_at_ms,
            window_ms: snapshot.interval_ms,
            summary: false,
            machine: Some(Machine {
                hostname: host.hostname,
                os: host.os,
                kernel: host.kernel,
                arch: host.arch,
                cpus: host.cpus,
                boot_ms: host.boot_time_ms,
                memory_total: memory.total,
                swap_total: memory.swap_total,
            }),
            cpu: snapshot.cpu.usage,
            per_cpu: snapshot.cpu.per_cpu,
            load1: snapshot.cpu.load1,
            load5: Some(snapshot.cpu.load5),
            load15: Some(snapshot.cpu.load15),
            memory_available: memory.available,
            swap_used: memory.swap_total.saturating_sub(memory.swap_free),
            pressure: Waiting::of(&snapshot.pressure),
            peak: None,
            killed,
            processes: snapshot.processes.into_iter().map(Proc::from).collect(),
            cgroups: snapshot
                .cgroups
                .into_iter()
                .filter(|cgroup| cgroup.path != "/")
                .map(|cgroup| Group {
                    pressure: Waiting::of(&cgroup.pressure),
                    ..Group::from(cgroup)
                })
                .collect(),
        }
    }

    /// A summary, with what it does not say itself.
    pub fn of_rollup(rollup: Rollup, beside: Beside) -> Self {
        let waiting = |of: fn(&Stat) -> f64| Waiting {
            cpu: rollup.pressure.cpu.as_ref().map(of),
            memory: rollup.pressure.memory.as_ref().map(of),
            io: rollup.pressure.io.as_ref().map(of),
        };
        Self {
            at_ms: rollup.end_ms,
            window_ms: rollup.end_ms.saturating_sub(rollup.start_ms),
            summary: true,
            machine: beside.machine,
            cpu: rollup.cpu_usage.avg,
            per_cpu: Vec::new(),
            load1: rollup.load1.avg,
            load5: None,
            load15: None,
            memory_available: rollup.memory_available.avg,
            swap_used: rollup.swap_used.avg,
            pressure: waiting(|stat| stat.avg),
            peak: Some(Peak {
                cpu: rollup.cpu_usage.max,
                memory_available: rollup.memory_available.min,
                pressure: waiting(|stat| stat.max),
            }),
            killed: beside.killed,
            processes: rollup.processes.into_iter().map(Proc::from).collect(),
            cgroups: rollup.cgroups.into_iter().map(Group::from).collect(),
        }
    }

    /// An answer from history, with what goes beside it if it is a summary;
    /// `None` if it is empty.
    pub fn from_history(point: HistoryPoint, beside: Beside) -> Option<Self> {
        match (point.snapshot, point.rollup) {
            (Some(snapshot), _) => Some(Self::of_snapshot(snapshot)),
            (None, Some(rollup)) => Some(Self::of_rollup(rollup, beside)),
            (None, None) => None,
        }
    }

    /// Of all memory; `None` if how much there is is not known.
    pub fn memory_available_share(&self) -> Option<f64> {
        let total = self.machine.as_ref()?.memory_total;
        (total > 0).then(|| share(self.memory_available, total))
    }

    pub fn cpus(&self) -> Option<u32> {
        self.machine.as_ref().map(|machine| machine.cpus)
    }
}

/// What a summary leaves out.
#[derive(Debug, Clone, Default)]
pub struct Beside {
    /// The machine as it is now.
    pub machine: Option<Machine>,
    pub killed: Vec<String>,
}

impl Beside {
    /// Of `events`, asked for to the second, those of the summary's window
    /// count.
    pub fn new(machine: Option<Machine>, events: Vec<Event>, rollup: &Rollup) -> Self {
        Self {
            machine,
            killed: killed(&in_window(events, rollup.start_ms, rollup.end_ms)),
        }
    }
}

/// Those of `events`, asked for to the second, that are of a window. The
/// snapshot taken at its very start is the last of the one before, and so
/// are that snapshot's events.
fn in_window(mut events: Vec<Event>, start_ms: u64, end_ms: u64) -> Vec<Event> {
    events.retain(|event| event.at_ms > start_ms && event.at_ms <= end_ms);
    events
}

/// The cgroups in which the kernel killed for memory.
fn killed(events: &[Event]) -> Vec<String> {
    let mut cgroups: Vec<String> = events
        .iter()
        .filter_map(|event| match &event.kind {
            EventKind::OomKill { cgroup } => Some(cgroup.clone()),
            _ => None,
        })
        .collect();
    cgroups.sort_unstable();
    cgroups.dedup();
    cgroups
}

impl From<Process> for Proc {
    fn from(process: Process) -> Self {
        let io = process.io.as_ref();
        Self {
            pid: process.pid,
            start_ticks: process.start_ticks,
            started_ms: Some(process.start_time_ms),
            ppid: process.ppid,
            uid: process.uid,
            read: io.and_then(|io| io.read_bytes_per_s),
            write: io.and_then(|io| io.write_bytes_per_s),
            name: process.name,
            cmdline: process.cmdline,
            cgroup: process.cgroup,
            state: Some(process.state),
            threads: Some(process.threads),
            cpu: process.cpu,
            memory: process.rss,
        }
    }
}

impl From<RollupProcess> for Proc {
    fn from(process: RollupProcess) -> Self {
        Self {
            pid: process.pid,
            start_ticks: process.start_ticks,
            started_ms: None,
            ppid: 0,
            uid: process.uid,
            name: process.name,
            cmdline: process.cmdline,
            cgroup: process.cgroup,
            state: None,
            threads: None,
            cpu: Some(process.cpu_avg),
            memory: process.rss_max,
            read: None,
            write: None,
        }
    }
}

impl From<Cgroup> for Group {
    fn from(cgroup: Cgroup) -> Self {
        Self {
            path: cgroup.path,
            cpu: cgroup.cpu,
            memory: cgroup.memory_current,
            limit: cgroup.memory_max,
            tasks: cgroup.pids,
            pressure: Waiting::default(),
        }
    }
}

impl From<RollupCgroup> for Group {
    fn from(cgroup: RollupCgroup) -> Self {
        Self {
            path: cgroup.path,
            cpu: Some(cgroup.cpu_avg),
            memory: Some(cgroup.memory_max).filter(|memory| *memory > 0),
            limit: None,
            tasks: None,
            pressure: Waiting::default(),
        }
    }
}

impl Proc {
    /// The command line, or the name in brackets where there is none, as
    /// `ps` shows it.
    pub fn command(&self) -> String {
        if self.cmdline.is_empty() {
            format!("[{}]", self.name)
        } else {
            self.cmdline.join(" ")
        }
    }

    /// Whether `pattern` (in lower case) is in its name or command line.
    pub fn matches(&self, pattern: &str) -> bool {
        self.name.to_lowercase().contains(pattern)
            || self.command().to_lowercase().contains(pattern)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_event_is_of_one_window_only() {
        let kill = |at_ms| Event {
            at_ms,
            kind: EventKind::OomKill {
                cgroup: "/a".into(),
            },
        };
        let all = || vec![kill(10), kill(20), kill(30)];
        assert_eq!(in_window(all(), 0, 20), [kill(10), kill(20)]);
        assert_eq!(in_window(all(), 20, 40), [kill(30)]);
    }
}
