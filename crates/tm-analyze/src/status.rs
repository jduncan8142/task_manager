// SPDX-License-Identifier: GPL-3.0-or-later
//! A host in one word: OK, Busy or Degraded, and why.
//!
//! Rules of thumb over one sample. What is behind them is for
//! [`crate::diagnose`], which goes by the same limits.

use schemars::JsonSchema;
use serde::Serialize;

use crate::figures::percent;
use crate::moment::Moment;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Ok,
    /// Working hard: things take longer than they would on an idle host.
    Busy,
    /// Short of memory, or killing for it: things are failing or about to.
    Degraded,
}

impl Status {
    pub fn word(self) -> &'static str {
        match self {
            Self::Ok => "OK",
            Self::Busy => "Busy",
            Self::Degraded => "Degraded",
        }
    }
}

/// CPU use of the whole machine from which it is busy.
pub const CPU_BUSY: f64 = 0.85;
/// Share of the last ten seconds in which something waited, from which
/// that counts: what the recorder makes an event of by default.
pub const WAITING: f64 = 0.2;
/// Memory still available, as a share of all, below which a host is busy,
/// and below which it is degraded.
pub const MEMORY_LOW: f64 = 0.10;
pub const MEMORY_OUT: f64 = 0.05;

/// The worst that holds of the moment, and each thing that is out of the
/// ordinary, worst first.
pub fn of(moment: &Moment) -> (Status, Vec<String>) {
    let mut found: Vec<(Status, String)> = Vec::new();
    if !moment.killed.is_empty() {
        found.push((
            Status::Degraded,
            format!("OOM kills in cgroups: {}", moment.killed.len()),
        ));
    }
    if let Some(available) = moment.memory_available_share() {
        let status = of_memory(available);
        found.extend(status.map(|status| (status, format!("memory {}", percent(1.0 - available)))));
    }
    let waiting = [
        (moment.pressure.memory, Status::Degraded, "memory"),
        (moment.pressure.cpu, Status::Busy, "CPU"),
        (moment.pressure.io, Status::Busy, "I/O"),
    ];
    for (share, status, what) in waiting {
        if let Some(share) = share.filter(|share| *share >= WAITING) {
            found.push((status, format!("{what} pressure {}", percent(share))));
        }
    }
    if moment.cpu >= CPU_BUSY {
        found.push((Status::Busy, format!("CPU {}", percent(moment.cpu))));
    }
    // Stable: in the order above within one status.
    found.sort_by_key(|(status, _)| std::cmp::Reverse(*status));
    let worst = found.first().map_or(Status::Ok, |(status, _)| *status);
    (worst, found.into_iter().map(|(_, why)| why).collect())
}

/// What it says of a host that this share of its memory is available;
/// `None` for enough.
pub fn of_memory(available: f64) -> Option<Status> {
    if available < MEMORY_OUT {
        Some(Status::Degraded)
    } else if available < MEMORY_LOW {
        Some(Status::Busy)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::moment;

    #[test]
    fn the_worst_that_holds_is_the_word_and_everything_is_a_reason() {
        let mut moment = moment();
        assert_eq!(of(&moment), (Status::Ok, vec![]));

        moment.cpu = 0.93;
        moment.pressure.cpu = Some(0.31);
        let (status, why) = of(&moment);
        assert_eq!(status, Status::Busy);
        assert_eq!(why, ["CPU pressure 31.0%", "CPU 93.0%"]);

        // 3% of the memory left.
        moment.memory_available = moment.machine.as_ref().unwrap().memory_total / 100 * 3;
        moment.killed = vec!["/a".into(), "/b".into()];
        let (status, why) = of(&moment);
        assert_eq!(status, Status::Degraded);
        assert_eq!(why[0], "OOM kills in cgroups: 2");
        assert_eq!(why[1], "memory 97.0%");
        assert_eq!(why.len(), 4);
    }

    #[test]
    fn a_summary_without_the_machines_size_is_judged_by_the_rest() {
        let mut moment = moment();
        moment.machine = None;
        moment.memory_available = 0;
        assert_eq!(of(&moment).0, Status::Ok);
        moment.pressure.memory = Some(0.2);
        assert_eq!(of(&moment).0, Status::Degraded);
    }
}
