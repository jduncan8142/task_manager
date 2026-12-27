// SPDX-License-Identifier: GPL-3.0-or-later
//! The order lists of processes and cgroups are shown in.

use std::cmp::Ordering;

use crate::moment::{Group, Proc};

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

#[cfg(test)]
mod tests {
    use super::*;

    fn proc(pid: u32, name: &str, cpu: Option<f64>, memory: u64) -> Proc {
        Proc {
            pid,
            name: name.into(),
            cpu,
            memory,
            ..Proc::default()
        }
    }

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
        let mut groups = ["/a-b", "/a/c", "/a"].map(|path| Group {
            path: path.into(),
            ..Group::default()
        });
        sort_cgroups(&mut groups, By::Id);
        let paths: Vec<_> = groups.iter().map(|group| group.path.as_str()).collect();
        assert_eq!(paths, ["/a", "/a/c", "/a-b"]);
    }
}
