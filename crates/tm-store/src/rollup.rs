// SPDX-License-Identifier: GPL-3.0-or-later
//! Summarizes a window of snapshots into a [`Rollup`].

use std::collections::HashMap;

use tm_schema::{
    ByteStat, Pressure, PsiResource, Rollup, RollupCgroup, RollupPressure, RollupProcess,
    SCHEMA_VERSION, Snapshot, Stat, round_ratio,
};

/// How many entries each ranking (by CPU, by memory) contributes.
pub const TOP: usize = 10;

/// Summarizes `snapshots`. `None` if there are none.
pub fn summarize(snapshots: &[Snapshot]) -> Option<Rollup> {
    let mut summary = Summary::default();
    for snapshot in snapshots {
        summary.add(snapshot);
    }
    summary.finish()
}

/// A rollup in the making. Snapshots are added one at a time, so the window
/// they come from need not be held in memory; what is kept is about the
/// size of one of them.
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
    processes: HashMap<(u32, u64), (RollupProcess, Rate)>,
    cgroups: HashMap<String, (Rate, u64)>,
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

        for process in &snapshot.processes {
            let (entry, cpu) = self
                .processes
                .entry((process.pid, process.start_ticks))
                .or_insert_with(|| {
                    let entry = RollupProcess {
                        pid: process.pid,
                        start_ticks: process.start_ticks,
                        uid: process.uid,
                        name: String::new(),
                        cmdline: Vec::new(),
                        cgroup: None,
                        samples: 0,
                        cpu_avg: 0.0,
                        cpu_max: 0.0,
                        rss_max: 0,
                    };
                    (entry, Rate::default())
                });
            // Identity fields keep the last value seen in the window.
            entry.uid = process.uid;
            entry.name.clone_from(&process.name);
            entry.cmdline.clone_from(&process.cmdline);
            entry.cgroup.clone_from(&process.cgroup);
            entry.samples = entry.samples.saturating_add(1);
            entry.rss_max = entry.rss_max.max(process.rss);
            cpu.add(process.cpu);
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

    /// When the first and the last snapshot added were taken.
    pub fn taken(&self) -> Option<(u64, u64)> {
        (self.samples > 0).then_some((self.first_ms, self.last_ms))
    }

    /// The rollup of everything added. `None` if nothing was.
    pub fn finish(self) -> Option<Rollup> {
        let [cpu, memory, io, irq] = self.pressure.map(|ratios| ratios.stat());
        let processes = self.processes.into_values().map(|(mut entry, cpu)| {
            entry.cpu_avg = cpu.avg();
            entry.cpu_max = cpu.max;
            entry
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

    fn avg(&self) -> f64 {
        if self.count == 0 {
            0.0
        } else {
            round_ratio(self.sum / f64::from(self.count))
        }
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
