// SPDX-License-Identifier: GPL-3.0-or-later
//! What the history store keeps beside full snapshots, and what a query
//! about the past returns.

use schemars::JsonSchema;
use serde::{Deserialize, Deserializer, Serialize};

use crate::{Snapshot, bounded, finite, from_name, limits, open_string_enum};

/// Smallest, mean and largest value of a ratio over a window.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Stat {
    #[serde(serialize_with = "finite::required", deserialize_with = "finite::read")]
    pub min: f64,
    #[serde(serialize_with = "finite::required", deserialize_with = "finite::read")]
    pub avg: f64,
    #[serde(serialize_with = "finite::required", deserialize_with = "finite::read")]
    pub max: f64,
}

/// Smallest, mean and largest value of a size over a window.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ByteStat {
    pub min: u64,
    pub avg: u64,
    pub max: u64,
}

/// A window of snapshots (normally one minute) summarized. Kept for much
/// longer than the snapshots themselves.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Rollup {
    pub schema_version: u32,
    /// Start of the window: the time of its first snapshot minus that
    /// snapshot's interval.
    pub start_ms: u64,
    /// Time of the last snapshot in the window.
    pub end_ms: u64,
    /// Number of snapshots summarized.
    pub samples: u32,
    pub cpu_usage: Stat,
    pub load1: Stat,
    pub memory_available: ByteStat,
    pub swap_used: ByteStat,
    pub pressure: RollupPressure,
    /// The processes that used the most CPU or held the most memory during
    /// the window, busiest first. Not every process.
    #[serde(default, deserialize_with = "bounded::rollup_entries")]
    #[schemars(length(max = limits::MAX_ROLLUP_ENTRIES))]
    pub processes: Vec<RollupProcess>,
    /// The cgroups that used the most CPU or memory, busiest first. The root
    /// cgroup is left out; the host figures cover it.
    #[serde(default, deserialize_with = "bounded::rollup_entries")]
    #[schemars(length(max = limits::MAX_ROLLUP_ENTRIES))]
    pub cgroups: Vec<RollupCgroup>,
}

/// The headline stall share per resource over the window: the 10 second
/// average of `some`, or of `full` for interrupts.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct RollupPressure {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpu: Option<Stat>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory: Option<Stat>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub io: Option<Stat>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub irq: Option<Stat>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct RollupProcess {
    pub pid: u32,
    /// With `pid`, identifies the process (see `Process::start_ticks`).
    pub start_ticks: u64,
    /// Effective user id.
    pub uid: u32,
    pub name: String,
    /// As last seen in the window; redacted if the snapshots were.
    #[serde(default, deserialize_with = "bounded::args")]
    #[schemars(length(max = limits::MAX_ARGS + 1))]
    pub cmdline: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cgroup: Option<String>,
    /// Number of snapshots in the window the process appeared in.
    pub samples: u32,
    /// Mean CPU use over the snapshots that had a rate for it, as a fraction
    /// of one CPU. `0.0` if none had.
    #[serde(serialize_with = "finite::required", deserialize_with = "finite::read")]
    pub cpu_avg: f64,
    #[serde(serialize_with = "finite::required", deserialize_with = "finite::read")]
    pub cpu_max: f64,
    /// Largest resident set size seen.
    pub rss_max: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct RollupCgroup {
    pub path: String,
    /// Mean CPU use over the snapshots that had a rate for it, as a fraction
    /// of one CPU. `0.0` if none had.
    #[serde(serialize_with = "finite::required", deserialize_with = "finite::read")]
    pub cpu_avg: f64,
    #[serde(serialize_with = "finite::required", deserialize_with = "finite::read")]
    pub cpu_max: f64,
    /// Largest `memory_current` seen; `0` if it was never readable.
    pub memory_max: u64,
}

/// The answer to "what did the host look like at this time?".
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct HistoryPoint {
    /// The time that was asked about.
    pub requested_ms: u64,
    pub resolution: Resolution,
    /// The last snapshot taken at or before the requested time. Present
    /// when `resolution` is `full`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<Snapshot>,
    /// The summary of the window containing the requested time. Present
    /// when `resolution` is `rollup`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rollup: Option<Rollup>,
}

/// The host's figures over a period, for a timeline: the one-minute
/// summaries kept, several merged into each point where the period has
/// more of them than points were asked for.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Series {
    pub schema_version: u32,
    /// The period answered for.
    pub since_ms: u64,
    pub until_ms: u64,
    /// What each point covers: whole minutes.
    pub step_ms: u64,
    /// Oldest first, at most one for each step. A step in which nothing
    /// was recorded has none. The last minute or two are not in it until
    /// they are written.
    ///
    /// At most 2,048; a longer list is refused when read.
    #[serde(deserialize_with = "bounded::series_points")]
    #[schemars(length(max = limits::MAX_SERIES_POINTS))]
    pub points: Vec<SeriesPoint>,
    /// Records of the period that were damaged and left out.
    pub damaged_records: u64,
}

/// One step of a [`Series`]. Means are over all samples in it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SeriesPoint {
    /// Where the step begins: a multiple of [`Series::step_ms`], so the
    /// first may begin before the period does.
    pub at_ms: u64,
    /// Number of snapshots summarized.
    pub samples: u32,
    pub cpu_usage: Stat,
    pub load1: Stat,
    pub memory_available: ByteStat,
    pub swap_used: ByteStat,
    pub pressure: RollupPressure,
}

/// How detailed the stored data for a point in time is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(transform = open_string_enum)]
pub enum Resolution {
    /// A complete snapshot.
    Full,
    /// Only a summary; the snapshots have aged out.
    Rollup,
    #[serde(other)]
    Unknown,
}

from_name!(Resolution {
    "full" => Resolution::Full,
    "rollup" => Resolution::Rollup,
});
