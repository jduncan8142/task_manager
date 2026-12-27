// SPDX-License-Identifier: GPL-3.0-or-later
//! Events in words. What else is shown is a [`Moment`], of now or of the
//! past.

pub use tm_analyze::moment::{Beside, Group, Machine, Moment, Proc, Waiting};
pub use tm_analyze::order::{
    By, order_of_cgroups, order_of_processes, sort_cgroups, sort_processes,
};
use tm_schema::{Event, EventKind};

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
    fn a_command_is_found_by_name_or_argument_whatever_the_case() {
        let mut process = proc(1, "Xorg", None, 0);
        assert_eq!(process.command(), "[Xorg]");
        process.cmdline = vec!["/usr/bin/X".into(), "-Seat".into()];
        assert!(process.matches("xorg") && process.matches("-seat"));
        assert!(!process.matches("wayland"));
    }
}
