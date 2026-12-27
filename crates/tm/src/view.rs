// SPDX-License-Identifier: GPL-3.0-or-later
//! The order lists are shown in, and events in words. What is shown is a
//! [`Moment`], of now or of the past.

use std::cmp::Ordering;

pub use tm_analyze::moment::{Beside, Group, Machine, Moment, Proc, Waiting};
use tm_schema::{Event, EventKind};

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
    use tm_schema::ProcState;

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
            peak: None,
            killed: Vec::new(),
            processes: Vec::new(),
            cgroups: Vec::new(),
        }
    }

    pub(crate) fn proc(pid: u32, name: &str, cpu: Option<f64>, memory: u64) -> Proc {
        Proc {
            pid,
            start_ticks: 1,
            started_ms: None,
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

    pub(crate) fn group(path: &str) -> Group {
        Group {
            path: path.into(),
            ..Group::default()
        }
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
