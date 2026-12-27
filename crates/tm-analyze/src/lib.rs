// SPDX-License-Identifier: GPL-3.0-or-later
//! What a host's figures mean: its status in a word ([`status`]), and
//! what is behind it, with the evidence ([`diagnose`]). Rules, not
//! guesses of a model: the same figures always give the same answer.
//!
//! It asks no host for anything. What it is given comes from one, so the
//! names, paths and command lines in its answers are untrusted; its own
//! words ([`Finding::what`]) hold none of them.

pub mod diagnose;
pub mod figures;
pub mod moment;
pub mod order;
pub mod status;

pub use diagnose::{Around, Diagnosis, Finding, diagnose};

#[cfg(test)]
pub(crate) mod tests {
    use crate::moment::{Group, Machine, Moment, Proc};

    /// A quiet machine of four CPUs with 8 GiB.
    pub(crate) fn moment() -> Moment {
        Moment {
            at_ms: 1_700_000_000_000,
            window_ms: 5000,
            machine: Some(Machine {
                cpus: 4,
                memory_total: 8 << 30,
                ..Machine::default()
            }),
            cpu: 0.1,
            memory_available: 6 << 30,
            ..Moment::default()
        }
    }

    pub(crate) fn proc(pid: u32, name: &str, cgroup: &str) -> Proc {
        Proc {
            pid,
            name: name.into(),
            cgroup: Some(cgroup.into()),
            ..Proc::default()
        }
    }

    pub(crate) fn group(path: &str, cpu: f64) -> Group {
        Group {
            path: path.into(),
            cpu: Some(cpu),
            ..Group::default()
        }
    }
}
