// SPDX-License-Identifier: GPL-3.0-or-later
//! A diagnosis in lines of text, for `tm why` and for the panel of the
//! live view.

use tm_analyze::Diagnosis;
use tm_analyze::diagnose::{Kind, Lasted, Suspect, SuspectProcess, Unit};

use crate::clock::Clock;
use crate::format::{bytes, clean, clip, cpu, number, percent};

/// A process that began no longer than this before the moment is said to
/// have: it may be what changed.
const NEW_MS: u64 = 10 * 60_000;
/// Columns a value takes, so that what it is of stands in line.
const VALUE: usize = 13;
/// Columns of a command line shown.
const COMMAND: usize = 100;

/// A line, and whether it begins a finding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Said {
    pub text: String,
    pub heading: bool,
}

/// The findings, with at most `processes` for each cgroup, and what could
/// not be seen. Text of the host is cleaned.
pub fn lines(diagnosis: &Diagnosis, clock: &Clock, live: bool, processes: usize) -> Vec<Said> {
    let mut lines = Vec::new();
    let mut say = |heading, text: String| lines.push(Said { text, heading });
    let of = Of {
        diagnosis,
        clock,
        processes,
    };
    for finding in &diagnosis.findings {
        say(true, finding.what.clone());
        if let Some(lasted) = &finding.lasted {
            say(false, format!("  {}", of.lasted(lasted, live)));
        }
        if finding.follows == Some(Kind::Memory) {
            say(false, "  Likely because memory was short".into());
        }
        let by = match finding.kind {
            Kind::OomKill | Kind::CgroupMemoryLimit => "In",
            Kind::Memory => "Held by",
            Kind::OneCpu => "By",
            Kind::Io | Kind::Cpu | Kind::CpuHeldBack => "Used by",
        };
        for (title, suspects) in [(by, &finding.causes), ("Waiting", &finding.waiting)] {
            if suspects.is_empty() {
                continue;
            }
            say(false, format!("  {title}"));
            for suspect in suspects {
                of.suspect(suspect).for_each(|line| say(false, line));
            }
        }
    }
    if !diagnosis.unseen.is_empty() {
        let unseen: Vec<_> = diagnosis.unseen.iter().map(|un| un.words()).collect();
        say(false, format!("Not seen: {}", unseen.join("; ")));
    }
    lines
}

struct Of<'a> {
    diagnosis: &'a Diagnosis,
    clock: &'a Clock,
    processes: usize,
}

impl Of<'_> {
    fn lasted(&self, lasted: &Lasted, live: bool) -> String {
        let from = self.clock.show(lasted.from_ms);
        let least = |maybe_longer| if maybe_longer { " at least" } else { "" };
        if live && lasted.maybe_longer_after {
            return format!("Since {from}{}", least(lasted.maybe_longer_before));
        }
        let to = self.clock.show(lasted.to_ms);
        let longer = lasted.maybe_longer_before || lasted.maybe_longer_after;
        format!("From {from} to {to}{}", least(longer))
    }

    fn suspect(&self, suspect: &Suspect) -> impl Iterator<Item = String> {
        let mut lines = Vec::new();
        let value = self.value(suspect.value, suspect.unit);
        if let Some(cgroup) = &suspect.cgroup {
            lines.push(format!("    {value:<VALUE$} {}", clean(cgroup)));
        }
        // One in no cgroup stands for itself, whatever there is room for.
        let most = match suspect.cgroup {
            Some(_) => self.processes,
            None => 1,
        };
        for process in suspect.processes.iter().take(most) {
            let value = self.value(process.value, suspect.unit);
            lines.push(format!("    {value:<VALUE$} {}", self.process(process)));
        }
        lines.into_iter()
    }

    fn process(&self, process: &SuspectProcess) -> String {
        let command = match process.cmdline.is_empty() {
            true => format!("[{}]", process.name),
            false => process.cmdline.join(" "),
        };
        let at_ms = self.diagnosis.at_ms;
        let started = process
            .started_ms
            .filter(|started| (at_ms.saturating_sub(NEW_MS)..=at_ms).contains(started))
            .map(|started| format!(", started {}", self.clock.show(started)));
        format!(
            "  {} {}{}",
            process.pid,
            clip(&clean(&command), COMMAND),
            started.unwrap_or_default()
        )
    }

    fn value(&self, value: Option<f64>, unit: Unit) -> String {
        let Some(value) = value else {
            return String::new();
        };
        match unit {
            Unit::Share => percent(value),
            Unit::Bytes => bytes(value as u64),
            Unit::BytesPerSecond => format!("{}/s", bytes(value as u64)),
            Unit::Count => number(value, 0),
            Unit::Cpus => match cpu(Some(value), self.diagnosis.cpus) {
                (share, beside) if share == "-" => format!("{beside} CPUs"),
                (share, beside) if beside.is_empty() || beside == "!" => share,
                (share, beside) => format!("{share} ({beside})"),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use jiff::tz::TimeZone;
    use tm_analyze::diagnose::Figures;
    use tm_analyze::{Around, diagnose};

    use super::*;
    use crate::view::Waiting;
    use crate::view::tests::{group, moment, proc};

    const NOW: u64 = 1_700_000_000_000;

    #[test]
    fn a_finding_names_what_used_it_since_when_and_who_waited() {
        let mut moment = moment();
        moment.pressure.io = Some(0.64);
        moment.cgroups = vec![group("/back\u{1b}up"), group("/app")];
        moment.cgroups[1].pressure.io = Some(0.5);
        let mut rsync = proc(812, "rsync", None, 0);
        rsync.cgroup = Some("/back\u{1b}up".into());
        rsync.cmdline = vec!["rsync".into(), "\u{202e}x".into()];
        rsync.read = Some(42 << 20);
        rsync.started_ms = Some(NOW - 60_000);
        moment.processes = vec![rsync];
        let reading = |ago: u64, io| {
            let pressure = Waiting {
                io: Some(io),
                ..Waiting::default()
            };
            let figures = Figures {
                cpu: 0.1,
                memory_available: 6 << 30,
                pressure,
            };
            (NOW - ago * 1000, figures)
        };
        let around = Around::of_samples([reading(4, 0.0), reading(3, 0.6), reading(1, 0.6)]);
        let clock = Clock::standing(NOW, TimeZone::UTC);
        let said = lines(&diagnose(&moment, &around), &clock, true, 3);
        let text: Vec<_> = said.iter().map(|line| line.text.as_str()).collect();
        assert_eq!(
            text,
            [
                "Tasks waited for storage 64.0% of the last ten seconds",
                "  Since 22:13:17",
                "  Used by",
                "    42.0 MiB/s    /back\\u{1b}up",
                "    42.0 MiB/s      812 rsync \\u{202e}x, started 22:12:20",
                "  Waiting",
                "    50.0%         /app",
            ]
        );
        assert!(said[0].heading && !said[1].heading);
    }
}
