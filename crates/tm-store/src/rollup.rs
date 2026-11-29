// SPDX-License-Identifier: GPL-3.0-or-later
//! Summarizes a window of snapshots into a [`Rollup`].

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::hash::Hash;

use tm_schema::{
    ByteStat, Pressure, PsiResource, Rollup, RollupCgroup, RollupPressure, RollupProcess,
    SCHEMA_VERSION, Snapshot, Stat, round_ratio,
};

/// How many entries each ranking (by CPU, by memory) contributes.
pub const TOP: usize = 10;
/// How many of the processes, and of the cgroups, that are no longer there
/// are remembered for each ranking. Their numbers will not change, so one
/// that is not among the first [`TOP`] of them cannot be in the result.
/// The rest of the margin is for one that is missing from a snapshot and
/// comes back.
pub(crate) const DEPARTED_KEPT: usize = 4 * TOP;

/// Summarizes `snapshots`. `None` if there are none.
pub fn summarize(snapshots: &[Snapshot]) -> Option<Rollup> {
    let mut summary = Summary::default();
    for snapshot in snapshots {
        summary.add(snapshot);
    }
    summary.finish()
}

/// A rollup in the making. Snapshots are added one at a time, so the window
/// they come from need not be held in memory. What is kept is bounded by
/// the size of a snapshot: everything in the latest one is followed, and of
/// what has gone only the [`DEPARTED_KEPT`] leaders of each ranking.
#[derive(Default)]
pub struct Summary {
    samples: u32,
    /// When the earliest snapshot's interval began, and when the first and
    /// last snapshots were taken.
    start_ms: u64,
    first_ms: u64,
    last_ms: u64,
    cpu_usage: Ratios,
    load1: Ratios,
    memory_available: Bytes,
    swap_used: Bytes,
    pressure: [Ratios; 4],
    /// Keyed by pid and start time, so a reused pid is a different process.
    processes: HashMap<ProcessKey, Tracked>,
    cgroups: HashMap<String, (Rate, u64)>,
}

type ProcessKey = (u32, u64);

/// What is remembered of a process while a window is summarized.
#[derive(Default)]
struct Tracked {
    uid: u32,
    /// Name, command line and cgroup as last seen.
    name: String,
    cmdline: Vec<String>,
    cgroup: Option<String>,
    samples: u32,
    cpu: Rate,
    rss_max: u64,
}

/// One candidate for the rankings: its key, mean CPU use as it will be
/// reported, and largest memory.
type Ranked<K> = (K, f64, u64);

/// The order of the CPU ranking, the same as in the result.
fn by_cpu<K: Ord>(a: &Ranked<K>, b: &Ranked<K>) -> Ordering {
    (b.1.total_cmp(&a.1))
        .then_with(|| b.2.cmp(&a.2))
        .then_with(|| a.0.cmp(&b.0))
}

/// The order of the memory ranking, the same as in the result.
fn by_memory<K: Ord>(a: &Ranked<K>, b: &Ranked<K>) -> Ordering {
    b.2.cmp(&a.2).then_with(|| a.0.cmp(&b.0))
}

/// Those of `entries` that are among the first `count` of either ranking.
fn leaders<K: Ord + Clone + Hash>(mut entries: Vec<Ranked<K>>, count: usize) -> HashSet<K> {
    let mut keep = HashSet::new();
    if entries.len() <= count {
        keep.extend(entries.into_iter().map(|entry| entry.0));
        return keep;
    }
    entries.select_nth_unstable_by(count, by_cpu);
    keep.extend(entries[..count].iter().map(|entry| entry.0.clone()));
    entries.select_nth_unstable_by(count, by_memory);
    keep.extend(entries[..count].iter().map(|entry| entry.0.clone()));
    keep
}

impl Summary {
    pub fn add(&mut self, snapshot: &Snapshot) {
        let taken = snapshot.taken_at_ms;
        let began = taken.saturating_sub(snapshot.interval_ms);
        if self.samples == 0 {
            (self.start_ms, self.first_ms, self.last_ms) = (began, taken, taken);
        } else {
            // Not assumed to arrive in order: the clock can step back.
            self.start_ms = self.start_ms.min(began);
            self.first_ms = self.first_ms.min(taken);
            self.last_ms = self.last_ms.max(taken);
        }
        self.samples = self.samples.saturating_add(1);

        self.cpu_usage.add(snapshot.cpu.usage);
        self.load1.add(snapshot.cpu.load1);
        self.memory_available.add(snapshot.memory.available);
        self.swap_used.add(
            snapshot
                .memory
                .swap_total
                .saturating_sub(snapshot.memory.swap_free),
        );
        let picks: [fn(&Pressure) -> &Option<PsiResource>; 4] =
            [|p| &p.cpu, |p| &p.memory, |p| &p.io, |p| &p.irq];
        for (ratios, pick) in self.pressure.iter_mut().zip(picks) {
            // The headline of a resource: "some" tasks stalled, or "full"
            // where the kernel reports only that.
            let avg10 = snapshot
                .pressure
                .as_ref()
                .and_then(|pressure| pick(pressure).as_ref())
                .and_then(|resource| resource.some.as_ref().or(resource.full.as_ref()))
                .map(|line| line.avg10);
            if let Some(avg10) = avg10 {
                ratios.add(avg10);
            }
        }

        // Whoever is in this snapshot is followed, however many they are:
        // forgetting one that is still there would restart its count. Of
        // those that have gone, only the leaders can still matter.
        let present: HashSet<ProcessKey> = snapshot
            .processes
            .iter()
            .map(|process| (process.pid, process.start_ticks))
            .collect();
        let gone: Vec<Ranked<ProcessKey>> = self
            .processes
            .iter()
            .filter(|(key, _)| !present.contains(key))
            .map(|(key, tracked)| (*key, tracked.cpu.avg(), tracked.rss_max))
            .collect();
        if gone.len() > DEPARTED_KEPT {
            let keep = leaders(gone, DEPARTED_KEPT);
            self.processes
                .retain(|key, _| present.contains(key) || keep.contains(key));
        }
        for process in &snapshot.processes {
            let tracked = self
                .processes
                .entry((process.pid, process.start_ticks))
                .or_default();
            // Identity fields keep the last value seen in the window.
            tracked.uid = process.uid;
            tracked.name.clone_from(&process.name);
            tracked.cmdline.clone_from(&process.cmdline);
            tracked.cgroup.clone_from(&process.cgroup);
            tracked.samples = tracked.samples.saturating_add(1);
            tracked.rss_max = tracked.rss_max.max(process.rss);
            tracked.cpu.add(process.cpu);
        }

        let present: HashSet<&str> = snapshot
            .cgroups
            .iter()
            .map(|cgroup| cgroup.path.as_str())
            .collect();
        let gone: Vec<Ranked<&String>> = self
            .cgroups
            .iter()
            .filter(|(path, _)| !present.contains(path.as_str()))
            .map(|(path, (cpu, memory_max))| (path, cpu.avg(), *memory_max))
            .collect();
        if gone.len() > DEPARTED_KEPT {
            let keep: HashSet<String> = leaders(gone, DEPARTED_KEPT).into_iter().cloned().collect();
            self.cgroups
                .retain(|path, _| present.contains(path.as_str()) || keep.contains(path));
        }
        for cgroup in &snapshot.cgroups {
            if cgroup.path == "/" {
                continue;
            }
            // Looked up before inserting, to clone the path only once.
            let (cpu, memory_max) = match self.cgroups.get_mut(&cgroup.path) {
                Some(seen) => seen,
                None => self.cgroups.entry(cgroup.path.clone()).or_default(),
            };
            cpu.add(cgroup.cpu);
            *memory_max = (*memory_max).max(cgroup.memory_current.unwrap_or(0));
        }
    }

    /// How many processes and cgroups are held.
    #[cfg(test)]
    pub(crate) fn held(&self) -> (usize, usize) {
        (self.processes.len(), self.cgroups.len())
    }

    /// When the first and the last snapshot added were taken.
    pub fn taken(&self) -> Option<(u64, u64)> {
        (self.samples > 0).then_some((self.first_ms, self.last_ms))
    }

    /// The rollup of everything added. `None` if nothing was.
    pub fn finish(self) -> Option<Rollup> {
        let [cpu, memory, io, irq] = self.pressure.map(|ratios| ratios.stat());
        let processes = self
            .processes
            .into_iter()
            .map(|(key, tracked)| RollupProcess {
                pid: key.0,
                start_ticks: key.1,
                uid: tracked.uid,
                name: tracked.name,
                cmdline: tracked.cmdline,
                cgroup: tracked.cgroup,
                samples: tracked.samples,
                cpu_avg: tracked.cpu.avg(),
                cpu_max: tracked.cpu.max,
                rss_max: tracked.rss_max,
            });
        let cgroups = self
            .cgroups
            .into_iter()
            .map(|(path, (cpu, memory_max))| RollupCgroup {
                path,
                cpu_avg: cpu.avg(),
                cpu_max: cpu.max,
                memory_max,
            });
        Some(Rollup {
            schema_version: SCHEMA_VERSION,
            start_ms: self.start_ms,
            end_ms: self.last_ms,
            samples: self.samples,
            cpu_usage: self.cpu_usage.stat()?,
            load1: self.load1.stat()?,
            memory_available: self.memory_available.stat()?,
            swap_used: self.swap_used.stat()?,
            pressure: RollupPressure {
                cpu,
                memory,
                io,
                irq,
            },
            processes: busiest(
                processes.collect(),
                |entry| entry.cpu_avg,
                |entry| entry.rss_max,
                |entry| (entry.pid, entry.start_ticks),
            ),
            cgroups: busiest(
                cgroups.collect(),
                |entry| entry.cpu_avg,
                |entry| entry.memory_max,
                |entry| entry.path.clone(),
            ),
        })
    }
}

/// The smallest, mean and largest of a series of ratios.
struct Ratios {
    count: u32,
    sum: f64,
    min: f64,
    max: f64,
}

impl Default for Ratios {
    fn default() -> Self {
        Self {
            count: 0,
            sum: 0.0,
            min: f64::INFINITY,
            max: f64::NEG_INFINITY,
        }
    }
}

impl Ratios {
    fn add(&mut self, value: f64) {
        self.count += 1;
        self.sum += value;
        self.min = self.min.min(value);
        self.max = self.max.max(value);
    }

    fn stat(&self) -> Option<Stat> {
        (self.count > 0).then(|| Stat {
            min: self.min,
            avg: round_ratio(self.sum / f64::from(self.count)),
            max: self.max,
        })
    }
}

/// The smallest, mean and largest of a series of byte counts.
struct Bytes {
    count: u128,
    sum: u128,
    min: u64,
    max: u64,
}

impl Default for Bytes {
    fn default() -> Self {
        Self {
            count: 0,
            sum: 0,
            min: u64::MAX,
            max: 0,
        }
    }
}

impl Bytes {
    fn add(&mut self, value: u64) {
        self.count += 1;
        self.sum += u128::from(value);
        self.min = self.min.min(value);
        self.max = self.max.max(value);
    }

    fn stat(&self) -> Option<ByteStat> {
        (self.count > 0).then(|| ByteStat {
            min: self.min,
            avg: (self.sum / self.count) as u64,
            max: self.max,
        })
    }
}

/// A running mean and maximum of a rate that is not always present.
#[derive(Default)]
struct Rate {
    count: u32,
    sum: f64,
    max: f64,
}

impl Rate {
    fn add(&mut self, value: Option<f64>) {
        if let Some(value) = value {
            self.count += 1;
            self.sum += value;
            self.max = self.max.max(value);
        }
    }

    /// The mean so far, for ranking.
    fn mean(&self) -> f64 {
        if self.count == 0 {
            0.0
        } else {
            self.sum / f64::from(self.count)
        }
    }

    fn avg(&self) -> f64 {
        round_ratio(self.mean())
    }
}

/// The union of the [`TOP`] entries by CPU and the [`TOP`] by memory,
/// ordered by CPU, then memory, then `key` so the result is deterministic.
fn busiest<T, K: Ord>(
    mut entries: Vec<T>,
    cpu: impl Fn(&T) -> f64,
    memory: impl Fn(&T) -> u64,
    key: impl Fn(&T) -> K,
) -> Vec<T> {
    // Rank by memory first to note who makes that cut, then order by CPU.
    entries.sort_by(|a, b| memory(b).cmp(&memory(a)).then_with(|| key(a).cmp(&key(b))));
    let mut ranked: Vec<(bool, T)> = entries
        .into_iter()
        .enumerate()
        .map(|(rank, entry)| (rank < TOP, entry))
        .collect();
    ranked.sort_by(|(_, a), (_, b)| {
        cpu(b)
            .total_cmp(&cpu(a))
            .then_with(|| memory(b).cmp(&memory(a)))
            .then_with(|| key(a).cmp(&key(b)))
    });
    ranked
        .into_iter()
        .enumerate()
        .filter(|(rank, (top_by_memory, _))| *rank < TOP || *top_by_memory)
        .map(|(_, (_, entry))| entry)
        .collect()
}
