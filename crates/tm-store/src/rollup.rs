// SPDX-License-Identifier: GPL-3.0-or-later
//! Summarizes a window of snapshots into a [`Rollup`].

use std::collections::HashMap;

use tm_schema::{
    ByteStat, Pressure, PsiResource, Rollup, RollupCgroup, RollupPressure, RollupProcess,
    SCHEMA_VERSION, Snapshot, Stat, round_ratio,
};

/// How many entries each ranking (by CPU, by memory) contributes.
pub const TOP: usize = 10;

/// Summarizes `snapshots`, which must be in time order. `None` if there are
/// none.
pub fn summarize(snapshots: &[Snapshot]) -> Option<Rollup> {
    let first = snapshots.first()?;
    let last = snapshots.last()?;
    let pressure = |pick: fn(&Pressure) -> &Option<PsiResource>| {
        ratio_stat(snapshots.iter().filter_map(|snapshot| {
            let resource = pick(snapshot.pressure.as_ref()?).as_ref()?;
            Some(resource.some.as_ref().or(resource.full.as_ref())?.avg10)
        }))
    };
    Some(Rollup {
        schema_version: SCHEMA_VERSION,
        start_ms: first.taken_at_ms.saturating_sub(first.interval_ms),
        end_ms: last.taken_at_ms,
        samples: u32::try_from(snapshots.len()).unwrap_or(u32::MAX),
        cpu_usage: ratio_stat(snapshots.iter().map(|s| s.cpu.usage))?,
        load1: ratio_stat(snapshots.iter().map(|s| s.cpu.load1))?,
        memory_available: byte_stat(snapshots.iter().map(|s| s.memory.available))?,
        swap_used: byte_stat(
            snapshots
                .iter()
                .map(|s| s.memory.swap_total.saturating_sub(s.memory.swap_free)),
        )?,
        pressure: RollupPressure {
            cpu: pressure(|p| &p.cpu),
            memory: pressure(|p| &p.memory),
            io: pressure(|p| &p.io),
            irq: pressure(|p| &p.irq),
        },
        processes: top_processes(snapshots),
        cgroups: top_cgroups(snapshots),
    })
}

fn ratio_stat(values: impl Iterator<Item = f64>) -> Option<Stat> {
    let (mut count, mut sum) = (0u32, 0.0);
    let (mut min, mut max) = (f64::INFINITY, f64::NEG_INFINITY);
    for value in values {
        count += 1;
        sum += value;
        min = min.min(value);
        max = max.max(value);
    }
    (count > 0).then(|| Stat {
        min,
        avg: round_ratio(sum / f64::from(count)),
        max,
    })
}

fn byte_stat(values: impl Iterator<Item = u64>) -> Option<ByteStat> {
    let (mut count, mut sum) = (0u128, 0u128);
    let (mut min, mut max) = (u64::MAX, 0);
    for value in values {
        count += 1;
        sum += u128::from(value);
        min = min.min(value);
        max = max.max(value);
    }
    (count > 0).then(|| ByteStat {
        min,
        avg: (sum / count) as u64,
        max,
    })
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

fn top_processes(snapshots: &[Snapshot]) -> Vec<RollupProcess> {
    // Keyed by pid and start time, so a reused pid is a different process.
    let mut seen: HashMap<(u32, u64), (RollupProcess, Rate)> = HashMap::new();
    for process in snapshots.iter().flat_map(|snapshot| &snapshot.processes) {
        let (entry, cpu) = seen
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
        entry.samples += 1;
        entry.rss_max = entry.rss_max.max(process.rss);
        cpu.add(process.cpu);
    }
    let entries = seen.into_values().map(|(mut entry, cpu)| {
        entry.cpu_avg = cpu.avg();
        entry.cpu_max = cpu.max;
        entry
    });
    busiest(
        entries.collect(),
        |entry| entry.cpu_avg,
        |entry| entry.rss_max,
        |entry| (entry.pid, entry.start_ticks),
    )
}

fn top_cgroups(snapshots: &[Snapshot]) -> Vec<RollupCgroup> {
    let mut seen: HashMap<&str, (Rate, u64)> = HashMap::new();
    for cgroup in snapshots.iter().flat_map(|snapshot| &snapshot.cgroups) {
        if cgroup.path == "/" {
            continue;
        }
        let (cpu, memory_max) = seen.entry(&cgroup.path).or_default();
        cpu.add(cgroup.cpu);
        *memory_max = (*memory_max).max(cgroup.memory_current.unwrap_or(0));
    }
    let entries = seen
        .into_iter()
        .map(|(path, (cpu, memory_max))| RollupCgroup {
            path: path.to_owned(),
            cpu_avg: cpu.avg(),
            cpu_max: cpu.max,
            memory_max,
        });
    busiest(
        entries.collect(),
        |entry| entry.cpu_avg,
        |entry| entry.memory_max,
        |entry| entry.path.clone(),
    )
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
