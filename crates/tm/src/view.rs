// SPDX-License-Identifier: GPL-3.0-or-later
//! One shape for a host at a moment, whether that is a snapshot of now, a
//! snapshot from history or a one-minute summary, so that all three are
//! shown the same way.

use std::cmp::Ordering;

use tm_client::Error;
use tm_client::session::Session;
use tm_schema::{
    Cgroup, CpuCore, Event, EventKind, HistoryPoint, Pressure, ProcState, Process, PsiResource,
    Rollup, RollupCgroup, RollupProcess, Snapshot,
};

use crate::format::share;

/// What does not change from one moment to the next. A summary does not
/// hold it.
#[derive(Debug, Clone, PartialEq)]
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

#[derive(Debug, Clone, PartialEq)]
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
    /// Cgroups in which the kernel killed for memory in the window. A
    /// summary does not hold them: see [`Beside`].
    pub oom_kills: usize,
    pub processes: Vec<Proc>,
    pub cgroups: Vec<Group>,
}

/// A process.
#[derive(Debug, Clone, PartialEq)]
pub struct Proc {
    pub pid: u32,
    /// With `pid`, tells processes apart.
    pub start_ticks: u64,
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
#[derive(Debug, Clone, PartialEq)]
pub struct Group {
    pub path: String,
    /// Fraction of one CPU.
    pub cpu: Option<f64>,
    pub memory: Option<u64>,
    pub limit: Option<u64>,
    pub tasks: Option<u32>,
    pub pressure: Waiting,
}

/// What a list is sorted by. The largest come first, names and numbers in
/// their own order; what is not known comes last.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum By {
    Cpu,
    Memory,
    Read,
    Write,
    /// The pid, or the cgroup's path (which puts each under its parent).
    Id,
    Name,
}

impl By {
    pub fn named(name: &str) -> Option<Self> {
        Some(match name {
            "cpu" => Self::Cpu,
            "memory" | "mem" => Self::Memory,
            "read" => Self::Read,
            "write" => Self::Write,
            "pid" | "path" => Self::Id,
            "name" => Self::Name,
            _ => return None,
        })
    }
}

impl Moment {
    pub fn of_snapshot(snapshot: Snapshot) -> Self {
        let (host, memory) = (snapshot.host, &snapshot.memory);
        let oom_kills = oom_kills(&snapshot.events);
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
            oom_kills,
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
        let avg = |stat: &Option<tm_schema::Stat>| stat.as_ref().map(|stat| stat.avg);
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
            pressure: Waiting {
                cpu: avg(&rollup.pressure.cpu),
                memory: avg(&rollup.pressure.memory),
                io: avg(&rollup.pressure.io),
            },
            oom_kills: beside.oom_kills,
            processes: rollup.processes.into_iter().map(Proc::from).collect(),
            cgroups: rollup.cgroups.into_iter().map(Group::from).collect(),
        }
    }

    /// An answer from history, with what goes beside it if it is a summary.
    pub fn from_history(point: HistoryPoint, beside: Beside) -> Result<Self, Error> {
        match (point.snapshot, point.rollup) {
            (Some(snapshot), _) => Ok(Self::of_snapshot(snapshot)),
            (None, Some(rollup)) => Ok(Self::of_rollup(rollup, beside)),
            (None, None) => Err(Error::Invalid("history answered with nothing".into())),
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
    pub oom_kills: usize,
}

impl Beside {
    /// Asks `session` for what `point` leaves out: nothing for a
    /// snapshot, and not for the machine if it is `known`. What cannot be
    /// had is left out here too, rather than the summary with it.
    pub fn of(point: &HistoryPoint, known: Option<Machine>, session: &mut Session) -> Self {
        let Some(rollup) = point.rollup.as_ref().filter(|_| point.snapshot.is_none()) else {
            return Self::default();
        };
        let machine = known.or_else(|| {
            let snapshot = session.snapshot().ok()?;
            Moment::of_snapshot(snapshot).machine
        });
        let events = session.events(Some(rollup.start_ms), Some(rollup.end_ms));
        let events = in_window(events.unwrap_or_default(), rollup.start_ms, rollup.end_ms);
        Self {
            machine,
            oom_kills: oom_kills(&events),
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

/// In how many cgroups the kernel killed for memory.
fn oom_kills(events: &[Event]) -> usize {
    let mut cgroups: Vec<&str> = events
        .iter()
        .filter_map(|event| match &event.kind {
            EventKind::OomKill { cgroup } => Some(cgroup.as_str()),
            _ => None,
        })
        .collect();
    cgroups.sort_unstable();
    cgroups.dedup();
    cgroups.len()
}

impl From<Process> for Proc {
    fn from(process: Process) -> Self {
        let io = process.io.as_ref();
        Self {
            pid: process.pid,
            start_ticks: process.start_ticks,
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

/// Largest first, unknown last.
fn largest<T: PartialOrd>(a: Option<T>, b: Option<T>) -> Ordering {
    b.partial_cmp(&a).unwrap_or(Ordering::Equal)
}

pub fn sort_processes(processes: &mut [Proc], by: By) {
    processes.sort_by(|a, b| order_of_processes(a, b, by));
}

pub fn order_of_processes(a: &Proc, b: &Proc, by: By) -> Ordering {
    match by {
        By::Cpu => largest(a.cpu, b.cpu).then(largest(Some(a.memory), Some(b.memory))),
        By::Memory => largest(Some(a.memory), Some(b.memory)),
        By::Read => largest(a.read, b.read),
        By::Write => largest(a.write, b.write),
        By::Id => Ordering::Equal,
        By::Name => a.name.cmp(&b.name),
    }
    .then(a.pid.cmp(&b.pid))
}

pub fn sort_cgroups(cgroups: &mut [Group], by: By) {
    cgroups.sort_by(|a, b| order_of_cgroups(a, b, by));
}

pub fn order_of_cgroups(a: &Group, b: &Group, by: By) -> Ordering {
    match by {
        By::Cpu => largest(a.cpu, b.cpu).then(largest(a.memory, b.memory)),
        By::Memory => largest(a.memory, b.memory),
        _ => Ordering::Equal,
    }
    .then_with(|| by_parts(&a.path, &b.path))
}

/// Paths by their parts, so that `/a/b` comes before `/a-b`: as if `/`
/// came before every other character. What they have in common is passed
/// over in blocks, as a host may send many that differ at the end.
fn by_parts(a: &str, b: &str) -> Ordering {
    const BLOCK: usize = 64;
    let (a, b) = (a.as_bytes(), b.as_bytes());
    let same = (a.chunks(BLOCK).zip(b.chunks(BLOCK)))
        .take_while(|(a, b)| a == b)
        .count()
        * BLOCK;
    fn rest(path: &[u8], from: usize) -> impl Iterator<Item = (bool, u8)> {
        let rest = path.get(from..).unwrap_or_default();
        rest.iter().map(|byte| (*byte != b'/', *byte))
    }
    rest(a, same).cmp(rest(b, same))
}

/// An event in words: its kind and what it is about.
pub fn event_words(event: &Event) -> (&'static str, String) {
    use tm_schema::Resource;
    match &event.kind {
        EventKind::OomKill { cgroup } => ("OOM kill", cgroup.clone()),
        EventKind::PressureHigh {
            resource,
            cgroup,
            avg10,
        } => {
            let kind = match resource {
                Resource::Cpu => "CPU pressure",
                Resource::Memory => "memory pressure",
                Resource::Io => "I/O pressure",
                Resource::Irq => "interrupt pressure",
                Resource::Unknown => "pressure",
            };
            let place = cgroup.as_deref().unwrap_or("whole system");
            (kind, format!("{} {place}", crate::format::percent(*avg10)))
        }
        EventKind::Unknown => ("unknown", String::new()),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn paths_are_in_order_of_their_parts() {
        let long = "/x".repeat(100);
        let mut paths = ["/a-b", "/a/b", "/a", "/", "/a/b/c", "/a/b-c", "/b"].map(String::from);
        for path in &mut paths {
            path.insert_str(0, &long);
        }
        let mut by_split = paths.clone();
        by_split.sort_by(|a, b| a.split('/').cmp(b.split('/')));
        paths.sort_by(|a, b| by_parts(a, b));
        assert_eq!(paths, by_split);
        assert_eq!(by_parts(&long, &long), Ordering::Equal);
        assert_eq!(by_parts(&"/".repeat(64), &"/".repeat(128)), Ordering::Less);
    }

    /// A quiet machine of four CPUs with 8 GiB.
    pub(crate) fn moment() -> Moment {
        Moment {
            at_ms: 1_700_000_000_000,
            window_ms: 5000,
            summary: false,
            machine: Some(Machine {
                hostname: "h".into(),
                os: None,
                kernel: "7.0".into(),
                arch: "x86_64".into(),
                cpus: 4,
                boot_ms: 1_699_000_000_000,
                memory_total: 8 << 30,
                swap_total: 0,
            }),
            cpu: 0.1,
            per_cpu: Vec::new(),
            load1: 0.5,
            load5: Some(0.4),
            load15: Some(0.3),
            memory_available: 6 << 30,
            swap_used: 0,
            pressure: Waiting::default(),
            oom_kills: 0,
            processes: Vec::new(),
            cgroups: Vec::new(),
        }
    }

    pub(crate) fn proc(pid: u32, name: &str, cpu: Option<f64>, memory: u64) -> Proc {
        Proc {
            pid,
            start_ticks: 1,
            ppid: 1,
            uid: 1000,
            name: name.into(),
            cmdline: Vec::new(),
            cgroup: None,
            state: Some(ProcState::Sleeping),
            threads: Some(1),
            cpu,
            memory,
            read: None,
            write: None,
        }
    }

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

    #[test]
    fn processes_sort_largest_first_and_unknown_last() {
        let mut processes = vec![
            proc(1, "b", None, 5),
            proc(2, "a", Some(0.2), 1),
            proc(3, "c", Some(1.5), 1),
        ];
        let mut order = |by| {
            sort_processes(&mut processes, by);
            processes.iter().map(|p| p.pid).collect::<Vec<_>>()
        };
        assert_eq!(order(By::Cpu), [3, 2, 1]);
        assert_eq!(order(By::Memory), [1, 2, 3]);
        assert_eq!(order(By::Name), [2, 1, 3]);
        assert_eq!(order(By::Read), [1, 2, 3]);
    }

    #[test]
    fn cgroups_by_path_come_under_their_parents() {
        let group = |path: &str| Group {
            path: path.into(),
            cpu: None,
            memory: None,
            limit: None,
            tasks: None,
            pressure: Waiting::default(),
        };
        let mut groups = [group("/a-b"), group("/a/c"), group("/a")];
        sort_cgroups(&mut groups, By::Id);
        let paths: Vec<_> = groups.iter().map(|group| group.path.as_str()).collect();
        assert_eq!(paths, ["/a", "/a/c", "/a-b"]);
    }

    #[test]
    fn a_command_is_found_by_name_or_argument_whatever_the_case() {
        let mut process = proc(1, "Xorg", None, 0);
        assert_eq!(process.command(), "[Xorg]");
        process.cmdline = vec!["/usr/bin/X".into(), "-Seat".into()];
        assert!(process.matches("xorg") && process.matches("-seat"));
        assert!(!process.matches("wayland"));
    }
}
