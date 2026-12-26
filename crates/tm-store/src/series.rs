// SPDX-License-Identifier: GPL-3.0-or-later
//! The host's figures over a period, from the one-minute summaries, in no
//! more points than were asked for.

use std::collections::BTreeMap;
use std::io;

use serde::Deserialize;
use tm_schema::limits::MAX_SERIES_POINTS;
use tm_schema::{ByteStat, RollupPressure, SCHEMA_VERSION, Series, SeriesPoint, Stat, round_ratio};

use crate::backend::{Backend, Tier};
use crate::{MAX_ROLLUP_RECORD_BYTES, codec};

/// The shortest step: what a summary covers.
const MINUTE_MS: u64 = 60_000;

/// What a series takes of a [`tm_schema::Rollup`]. Its processes and
/// cgroups, which are most of it, are passed over and not kept.
#[derive(Deserialize)]
struct Window {
    start_ms: u64,
    end_ms: u64,
    samples: u32,
    cpu_usage: Stat,
    load1: Stat,
    memory_available: ByteStat,
    swap_used: ByteStat,
    pressure: RollupPressure,
}

/// The step that covers `period_ms` in at most `points`: whole minutes,
/// so that every step holds as many summaries as the next.
fn step_for(period_ms: u64, points: usize) -> u64 {
    // Steps begin at multiples of their length, so a period can touch one
    // more than fit in it.
    let within = points.clamp(2, MAX_SERIES_POINTS) as u64 - 1;
    period_ms
        .div_ceil(within)
        .max(1)
        .checked_next_multiple_of(MINUTE_MS)
        .unwrap_or(u64::MAX)
}

pub fn read(
    backend: &dyn Backend,
    since_ms: u64,
    until_ms: u64,
    points: usize,
) -> io::Result<Series> {
    let step_ms = step_for(until_ms.saturating_sub(since_ms), points);
    let mut series = Series {
        schema_version: SCHEMA_VERSION,
        since_ms,
        until_ms,
        step_ms,
        points: Vec::new(),
        damaged_records: 0,
    };
    let mut steps: BTreeMap<u64, Merged> = BTreeMap::new();
    if since_ms <= until_ms {
        backend.range(Tier::Rollup, since_ms, until_ms, &mut |record| {
            match codec::decode_within::<Window>(&record.payload, MAX_ROLLUP_RECORD_BYTES) {
                Ok((windows, _)) => {
                    for window in windows {
                        // By its middle: where a window begins and ends is
                        // off the minute by up to a sampling interval, and
                        // by its start two could fall in one step and none
                        // in the next.
                        let middle =
                            window.start_ms + window.end_ms.saturating_sub(window.start_ms) / 2;
                        let step = middle / step_ms;
                        // A window that only reaches into the period is of
                        // a step beside it.
                        if (since_ms / step_ms..=until_ms / step_ms).contains(&step) {
                            steps.entry(step * step_ms).or_default().add(&window);
                        }
                    }
                }
                Err(_) => series.damaged_records = series.damaged_records.saturating_add(1),
            }
            Ok(true)
        })?;
    }
    series.points = steps
        .into_iter()
        .map(|(at_ms, merged)| merged.point(at_ms))
        .collect();
    Ok(series)
}

/// The windows of one step.
#[derive(Default)]
struct Merged {
    samples: u32,
    cpu_usage: Ratio,
    load1: Ratio,
    memory_available: Bytes,
    swap_used: Bytes,
    /// Of the processor, memory, io and interrupts.
    pressure: [Ratio; 4],
}

impl Merged {
    fn add(&mut self, window: &Window) {
        let weight = window.samples.max(1);
        self.samples = self.samples.saturating_add(window.samples);
        self.cpu_usage.add(&window.cpu_usage, weight);
        self.load1.add(&window.load1, weight);
        self.memory_available.add(&window.memory_available, weight);
        self.swap_used.add(&window.swap_used, weight);
        let RollupPressure {
            cpu,
            memory,
            io,
            irq,
        } = &window.pressure;
        for (merged, stat) in self.pressure.iter_mut().zip([cpu, memory, io, irq]) {
            if let Some(stat) = stat {
                merged.add(stat, weight);
            }
        }
    }

    fn point(self, at_ms: u64) -> SeriesPoint {
        let [cpu, memory, io, irq] = self.pressure.map(Ratio::stat);
        // Every window has these two, and there is at least one.
        let none = Stat {
            min: 0.0,
            avg: 0.0,
            max: 0.0,
        };
        SeriesPoint {
            at_ms,
            samples: self.samples,
            cpu_usage: self.cpu_usage.stat().unwrap_or_else(|| none.clone()),
            load1: self.load1.stat().unwrap_or(none),
            memory_available: self.memory_available.stat(),
            swap_used: self.swap_used.stat(),
            pressure: RollupPressure {
                cpu,
                memory,
                io,
                irq,
            },
        }
    }
}

/// Smallest, largest, and the mean weighted by samples.
#[derive(Default)]
struct Ratio {
    range: Option<(f64, f64)>,
    sum: f64,
    weight: f64,
}

impl Ratio {
    fn add(&mut self, stat: &Stat, weight: u32) {
        let (min, max) = self.range.unwrap_or((stat.min, stat.max));
        self.range = Some((min.min(stat.min), max.max(stat.max)));
        self.sum += stat.avg * f64::from(weight);
        self.weight += f64::from(weight);
    }

    fn stat(self) -> Option<Stat> {
        self.range.map(|(min, max)| Stat {
            min,
            avg: round_ratio(self.sum / self.weight),
            max,
        })
    }
}

#[derive(Default)]
struct Bytes {
    range: Option<(u64, u64)>,
    sum: u128,
    weight: u128,
}

impl Bytes {
    fn add(&mut self, stat: &ByteStat, weight: u32) {
        let (min, max) = self.range.unwrap_or((stat.min, stat.max));
        self.range = Some((min.min(stat.min), max.max(stat.max)));
        self.sum = (self.sum).saturating_add(u128::from(stat.avg) * u128::from(weight));
        self.weight += u128::from(weight);
    }

    fn stat(self) -> ByteStat {
        let (min, max) = self.range.unwrap_or_default();
        ByteStat {
            min,
            avg: u64::try_from(self.sum / self.weight.max(1)).unwrap_or(u64::MAX),
            max,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steps_are_whole_minutes_and_cover_the_period_in_the_points_asked_for() {
        const HOUR: u64 = 60 * MINUTE_MS;
        assert_eq!(step_for(0, 100), MINUTE_MS);
        assert_eq!(step_for(HOUR, 100), MINUTE_MS);
        assert_eq!(step_for(24 * HOUR, 100), 15 * MINUTE_MS);
        assert_eq!(step_for(u64::MAX, 2), u64::MAX);
        // Fewer than two, or more than may be sent, is brought within that.
        assert_eq!(step_for(HOUR, 0), HOUR);
        for points in [2, 3, 7, 100, usize::MAX] {
            for period in [0, 1, MINUTE_MS, HOUR + 1, 7 * 24 * HOUR] {
                for since in [0, 1, MINUTE_MS - 1, 1_700_000_000_123] {
                    let step = step_for(period, points);
                    let steps = (since + period) / step - since / step + 1;
                    assert!(steps <= points.min(MAX_SERIES_POINTS) as u64);
                }
            }
        }
    }
}
