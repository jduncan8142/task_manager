// SPDX-License-Identifier: GPL-3.0-or-later
//! Turns consecutive readings of a system into [`Snapshot`]s.

use std::cell::Cell;
use std::collections::{HashMap, VecDeque};
use std::time::Duration;

use tm_schema::limits::{self, MAX_ARGS, MAX_PATH_CHARS};
use tm_schema::{
    Capabilities, Cgroup, CollectorStatus, CpuCore, CpuStat, Event, EventKind, HostInfo,
    HostSample, Mode, Pressure, ProcIo, Process, Resource, SCHEMA_VERSION, Snapshot,
};

use crate::parse::{self, CpuTimes, StatFile};
use crate::rules::Masking;
use crate::{Error, Source};

const CGROUP_ROOT: &str = "sys/fs/cgroup";
const MAX_CGROUP_DEPTH: usize = 64;
/// Most bytes of cgroup paths in one snapshot's cgroup list. Whoever may
/// make cgroups chooses their names, up to 255 bytes a level.
const MAX_CGROUP_PATH_BYTES: usize = 4 << 20;
/// Most bytes of cgroup names over all processes of a snapshot: room for
/// a name of 256 bytes for each of the 32,768 processes a snapshot holds
/// by default. Names in container hosts run to about 200 bytes.
const MAX_PROCESS_CGROUP_BYTES: usize = 8 << 20;
const _: () = assert!(MAX_PROCESS_CGROUP_BYTES == 256 * DEFAULT_MAX_PROCESSES);
/// Most bytes of processes' cgroup names read in one sample. A name can be
/// 4,096 characters and whoever makes the cgroup chooses it, so the names
/// of a crowd of processes are not all read and held before those that do
/// not fit are left out.
const PROCESS_CGROUP_READ_BYTES: usize = MAX_PROCESS_CGROUP_BYTES;
/// How much of a command line is read. Four times what is kept of one: the
/// rest could only ever be dropped, and reading it is what a process with
/// a huge command line would make everyone else pay for.
const CMDLINE_READ_BYTES: usize = 4 * tm_schema::limits::MAX_CMDLINE_BYTES;
/// What one argument is counted as costing besides its text: about what it
/// takes in memory, and more than its quotes and comma take when written.
const ARGUMENT_COST: usize = 48;
/// Once pressure has crossed the threshold it must fall below this share of
/// the threshold before another crossing is reported. Without the gap, a
/// value hovering at the threshold would raise an event on every wobble.
const PRESSURE_REARM: f64 = 0.75;
const RESOURCES: [Resource; 4] = [Resource::Cpu, Resource::Memory, Resource::Io, Resource::Irq];

/// Facts about the sampled host that are not read from files.
#[derive(Debug, Clone)]
pub struct HostFacts {
    /// `sysconf(_SC_CLK_TCK)`: the unit of CPU times in `/proc`.
    pub clock_ticks_per_s: u64,
    pub page_size: u64,
    /// Machine architecture, as in `uname -m`.
    pub arch: String,
    pub mode: Mode,
}

#[derive(Debug, Clone)]
pub struct Options {
    /// How command lines are masked.
    pub masking: Masking,
    /// System-wide stall share (10 second average) at which a
    /// `pressure_high` event is raised.
    pub pressure_threshold: f64,
    /// For how many readings a process's owner, command line and cgroup are
    /// reused before being read again. Reading them is most of the cost of
    /// a sample and they rarely change. They are re-read at once when a
    /// process changes its name, as `exec` does; any other change shows up
    /// within this many readings. `1` reads them every time.
    pub identity_refresh: u32,
    /// Most cgroups read per sample. Stops a runaway or hostile cgroup tree
    /// from exhausting memory. The tree is read level by level, so what is
    /// left out is the deepest part, and the snapshot says it is incomplete.
    pub max_cgroups: usize,
    /// Most bytes of command lines read, and redacted, per sample, and
    /// most bytes of command lines in one snapshot. A command line is
    /// written by whoever starts the process and can be a quarter of a
    /// megabyte; this bounds what a crowd of such processes can cost.
    ///
    /// A process whose command line could not be read for lack of budget
    /// keeps the one last read for it under its present name, or shows an
    /// ellipsis, and is first in line at the next sample. If the command
    /// lines known do not fit a snapshot, the longest are shortened until
    /// they do. In each case the snapshot says it is incomplete, for as
    /// long as that is so. A command line in a snapshot is counted as
    /// written in JSON plus 48 bytes for each argument, and a read is
    /// charged for its bytes or for what is kept of it counted that way,
    /// whichever is more.
    pub max_cmdline_bytes: usize,
    /// Most processes in a snapshot. Each costs a few hundred bytes however
    /// little it says, and whoever may start processes decides how many
    /// there are. Past this the list is cut, lowest pids first in, and the
    /// snapshot says it is incomplete.
    pub max_processes: usize,
}

/// Most processes in a snapshot unless [`Options`] say otherwise.
const DEFAULT_MAX_PROCESSES: usize = 32_768;

impl Default for Options {
    fn default() -> Self {
        Self {
            masking: Masking::default(),
            pressure_threshold: 0.2,
            identity_refresh: 12,
            max_cgroups: 20_000,
            max_cmdline_bytes: 8 << 20,
            max_processes: DEFAULT_MAX_PROCESSES,
        }
    }
}

/// Samples one host. Rates need two readings, so the first call to
/// [`Sampler::sample`] only records a baseline.
#[derive(Debug)]
pub struct Sampler {
    facts: HostFacts,
    options: Options,
    previous: Option<Reading>,
    identities: HashMap<u32, Identity>,
    /// Readings taken so far.
    readings: u64,
    /// Per entry of [`RESOURCES`]: whether pressure is above the threshold
    /// and has not yet fallen far enough to be reported again.
    pressure_high: [bool; 4],
    /// The previous reading of the fast tier ([`Sampler::sample_host`]),
    /// which keeps a baseline of its own: the time it was taken, and the
    /// CPU times then.
    host_previous: Option<(u64, StatFile)>,
    /// The host's names (hostname, kernel release, distribution), read
    /// with the slow tier: at the first snapshot and then as often as a
    /// process's identity is ([`Options::identity_refresh`]).
    names: Option<HostNames>,
}

/// What [`HostInfo`] holds that changes rarely, if ever, while a sampler
/// runs.
#[derive(Debug, Clone)]
struct HostNames {
    hostname: String,
    kernel: String,
    os: Option<String>,
}

/// The slow-changing facts about a process, reused between readings.
#[derive(Debug, Clone)]
struct Identity {
    start_ticks: u64,
    name: String,
    uid: u32,
    gid: u32,
    /// Already redacted, if redaction is on.
    cmdline: Vec<String>,
    /// Set while a read of the command line or of the cgroup name is
    /// wanted and the sample's budget for it was spent: the reading at
    /// which the wait began. What is shown is an earlier read, or an
    /// ellipsis and no cgroup. Those who have waited longest are read
    /// first at the next sample.
    cmdline_pending: Option<u64>,
    /// The command line shown was read from the process under this name.
    cmdline_read: bool,
    /// The command line was shortened, or the cgroup name left out, to
    /// keep what is remembered between samples within the budget.
    text_cut: bool,
    cgroup: Option<String>,
}

/// The counters of one reading, kept to compute rates on the next.
#[derive(Debug)]
struct Reading {
    mono_us: u64,
    cpu: StatFile,
    procs: HashMap<u32, ProcCounters>,
    cgroups: HashMap<String, CgroupCounters>,
    /// Whether the cgroup tree was only partly read.
    cgroups_cut: bool,
    /// OOM kills that a cgroup's children had counted when this reading
    /// was taken and the cgroup itself had not yet (it is read first).
    oom_owed: HashMap<String, u64>,
}

#[derive(Debug)]
struct ProcCounters {
    start_ticks: u64,
    cpu_ticks: u64,
    io: Option<(u64, u64)>,
}

#[derive(Debug)]
struct CgroupCounters {
    cpu_usage_us: Option<u64>,
    oom_kills: Option<u64>,
}

/// The previous reading and the time since it was taken.
#[derive(Clone, Copy)]
struct Baseline<'a> {
    reading: &'a Reading,
    window_us: u64,
}

impl Sampler {
    pub fn new(facts: HostFacts, options: Options) -> Self {
        Self {
            facts,
            options,
            previous: None,
            identities: HashMap::new(),
            readings: 0,
            pressure_high: [false; 4],
            host_previous: None,
            names: None,
        }
    }

    /// Reads the host's own figures once, for the fast tier: CPU,
    /// memory, load and pressure, and nothing about processes or
    /// cgroups. Cheap enough to run every second.
    ///
    /// Its rates come from a baseline of its own, the previous call to
    /// this method, so it can run at any pace beside [`Sampler::sample`]
    /// without disturbing the window of either. It raises no events:
    /// those are the full snapshot's, whose window history records.
    /// Returns `None` for the first call, which has nothing to compare
    /// against.
    pub fn sample_host(
        &mut self,
        source: &dyn Source,
        wall_ms: u64,
        mono: Duration,
    ) -> Result<Option<HostSample>, Error> {
        let mono_us = u64::try_from(mono.as_micros()).unwrap_or(u64::MAX);
        let cpu = read_parsed(source, "proc/stat", parse::stat)?;
        let memory = read_parsed(source, "proc/meminfo", parse::meminfo)?;
        let (load1, load5, load15) = read_parsed(source, "proc/loadavg", parse::loadavg)?;
        let pressure = read_pressure(source, |resource| format!("proc/pressure/{resource}"));
        let sample = self
            .host_previous
            .as_ref()
            .map(|(previous_us, previous)| HostSample {
                schema_version: SCHEMA_VERSION,
                taken_at_ms: wall_ms,
                interval_ms: mono_us.saturating_sub(*previous_us) / 1000,
                cpu: CpuStat {
                    usage: usage(previous.total, cpu.total),
                    per_cpu: per_cpu_usage(previous, &cpu),
                    load1,
                    load5,
                    load15,
                },
                memory,
                pressure,
            });
        self.host_previous = Some((mono_us, cpu));
        Ok(sample)
    }

    /// Reads the system once.
    ///
    /// `wall_ms` is the current time since the Unix epoch and `mono` a
    /// monotonic clock reading; rates are computed from the difference
    /// between the `mono` values of consecutive calls. Returns `None` for
    /// the first call, which has nothing to compare against.
    pub fn sample(
        &mut self,
        source: &dyn Source,
        wall_ms: u64,
        mono: Duration,
    ) -> Result<Option<Snapshot>, Error> {
        let mono_us = u64::try_from(mono.as_micros()).unwrap_or(u64::MAX);
        let cpu = read_parsed(source, "proc/stat", parse::stat)?;
        let memory = read_parsed(source, "proc/meminfo", parse::meminfo)?;
        let (load1, load5, load15) = read_parsed(source, "proc/loadavg", parse::loadavg)?;
        let pressure = read_pressure(source, |resource| format!("proc/pressure/{resource}"));
        let cgroup_v2 = source
            .read(&format!("{CGROUP_ROOT}/cgroup.controllers"))
            .is_ok();

        let baseline = self.previous.as_ref().map(|reading| Baseline {
            reading,
            window_us: mono_us.saturating_sub(reading.mono_us),
        });
        let context = ProcessContext {
            facts: &self.facts,
            options: &self.options,
            boot_time_s: cpu.boot_time_s,
            baseline,
            reading: self.readings,
            cmdline_bytes_left: Cell::new(self.options.max_cmdline_bytes),
            cgroup_bytes_left: Cell::new(PROCESS_CGROUP_READ_BYTES),
        };
        let ProcessList {
            processes,
            counters: procs,
            cmdlines_cut,
        } = read_processes(source, &context, &mut self.identities)?;
        self.readings += 1;
        let (cgroups, cgroup_counters, cgroups_cut) = if cgroup_v2 {
            // Never more than a reader of the snapshot accepts.
            let most = self.options.max_cgroups.min(limits::MAX_CGROUPS);
            walk_cgroups(source, baseline, most)
        } else {
            Default::default()
        };
        // Runs on the first reading too, so that pressure which is already
        // high then is not reported as a crossing on the second.
        let crossed = pressure_crossings(
            &mut self.pressure_high,
            self.options.pressure_threshold,
            &pressure,
        );

        let (killed, oom_owed) = match baseline {
            Some(baseline) => oom_kills(
                baseline.reading,
                &cgroup_counters,
                // With part of the tree unread, then or now, a cgroup seen
                // for the first time may be an old one.
                !(cgroups_cut || baseline.reading.cgroups_cut),
            ),
            None => Default::default(),
        };

        let (events, kills_left_out) = events(wall_ms, killed, crossed);
        // The slow tier: the host's names are read again with the
        // identities of processes. `readings` was counted up above. A
        // hostname that could not be read is tried again at once.
        let refresh = u64::from(self.options.identity_refresh.max(1));
        let unread = self
            .names
            .as_ref()
            .is_none_or(|names| names.hostname.is_empty());
        if baseline.is_some() && (unread || self.readings.is_multiple_of(refresh)) {
            self.names = Some(host_names(source));
        }
        let snapshot = baseline.map(|baseline| Snapshot {
            schema_version: SCHEMA_VERSION,
            taken_at_ms: wall_ms,
            interval_ms: baseline.window_us / 1000,
            host: self.host(&cpu),
            capabilities: self.capabilities(
                cmdlines_cut,
                cgroup_v2,
                cgroups_cut,
                pressure.is_some(),
                kills_left_out,
            ),
            cpu: CpuStat {
                usage: usage(baseline.reading.cpu.total, cpu.total),
                per_cpu: per_cpu_usage(&baseline.reading.cpu, &cpu),
                load1,
                load5,
                load15,
            },
            memory,
            events,
            pressure,
            processes,
            cgroups,
        });
        self.previous = Some(Reading {
            mono_us,
            cpu,
            procs,
            cgroups: cgroup_counters,
            cgroups_cut,
            oom_owed,
        });
        Ok(snapshot)
    }

    fn host(&self, cpu: &StatFile) -> HostInfo {
        let names = self.names.clone().unwrap_or(HostNames {
            hostname: String::new(),
            kernel: String::new(),
            os: None,
        });
        HostInfo {
            hostname: names.hostname,
            kernel: names.kernel,
            os: names.os,
            arch: parse::host_text(&self.facts.arch),
            cpus: u32::try_from(cpu.per_cpu.len()).unwrap_or(u32::MAX),
            boot_time_ms: cpu.boot_time_s.saturating_mul(1000),
        }
    }

    fn capabilities(
        &self,
        cmdlines_cut: bool,
        cgroup_v2: bool,
        cgroups_cut: bool,
        psi: bool,
        kills_left_out: usize,
    ) -> Capabilities {
        let status = |name: &str, available: bool, reason: &str| CollectorStatus {
            name: name.to_owned(),
            available,
            reason: (!available).then(|| reason.to_owned()),
        };
        let mut cgroup = status(
            "cgroup",
            cgroup_v2,
            "cgroup v2 is not mounted at /sys/fs/cgroup",
        );
        if cgroups_cut {
            cgroup.reason = Some(format!(
                "incomplete: the tree exceeds a limit ({} cgroups, {MAX_CGROUP_DEPTH} levels, \
                 {MAX_PATH_CHARS} characters in a path, or {MAX_CGROUP_PATH_BYTES} bytes of paths) \
                 or could not be listed, and the rest was not read",
                self.options.max_cgroups
            ));
        }
        if kills_left_out > 0 {
            let said = format!(
                "incomplete: {kills_left_out} OOM kill(s) in this sample were left out of \
                 its events (at most {MAX_SAMPLE_KILLS_PER_OWNER} for the cgroups of one \
                 user's slice or of one tree at the top, and {MAX_SAMPLE_KILLS} in all)"
            );
            cgroup.reason = Some(match cgroup.reason.take() {
                Some(earlier) => format!("{earlier}; {said}"),
                None => said,
            });
        }
        let mut proc = status("proc", true, "");
        if cmdlines_cut {
            proc.reason = Some(format!(
                "incomplete: there are more than {} processes, or more than {} bytes of \
                 command lines or {MAX_PROCESS_CGROUP_BYTES} bytes of cgroup names in a \
                 sample: some command lines were shortened and some cgroup names left \
                 out, or they are from an earlier sample",
                self.options.max_processes.min(limits::MAX_PROCESSES),
                self.options.max_cmdline_bytes
            ));
        }
        Capabilities {
            mode: self.facts.mode,
            collectors: vec![
                status("host", true, ""),
                proc,
                cgroup,
                status(
                    "psi",
                    psi,
                    "pressure stall information is not available (needs Linux 4.20+ with PSI enabled)",
                ),
            ],
        }
    }
}

/// Most OOM kills kept in one sample for the cgroups of one owner (see
/// [`kill_owner`]).
const MAX_SAMPLE_KILLS_PER_OWNER: usize = 8;
/// Most OOM kills kept in one sample.
const MAX_SAMPLE_KILLS: usize = 64;

/// Whose a cgroup's kills count against.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum KillOwner {
    /// What is not below a user's slice, by the cgroup at the top of the
    /// tree it is in (`system.slice`, `machine.slice`, a container's
    /// own; empty for the root itself).
    Top(String),
    /// A user, by the uid in `/user.slice/user-UID.slice`.
    User(String),
}

/// Whose a cgroup's kills count against: the user whose slice it is in,
/// matched only at `/user.slice/user-UID.slice`, or else the cgroup at
/// the top of its tree. Under systemd a user's own cgroups (their user
/// manager's, and what it delegates) are all below their slice; that is
/// an assumption about the layout systemd makes, and on a host without
/// it every cgroup is under some top. A `user-UID.slice` anywhere else,
/// which whoever has a cgroup tree delegated to them can name, is no one
/// in particular, and its kills count against its top.
fn kill_owner(cgroup: &str) -> KillOwner {
    let mut parts = cgroup.trim_start_matches('/').split('/');
    let top = parts.next().unwrap_or_default();
    let uid = parts
        .next()
        .filter(|_| top == "user.slice")
        .and_then(|slice| slice.strip_prefix("user-"))
        .and_then(|rest| rest.strip_suffix(".slice"))
        .filter(|uid| !uid.is_empty() && uid.bytes().all(|b| b.is_ascii_digit()));
    match uid {
        Some(uid) => KillOwner::User(uid.to_owned()),
        None => KillOwner::Top(top.to_owned()),
    }
}

/// The events of a sample, and how many OOM kills were left out of it.
/// Pressure crossings (at most four, for the whole system) are always
/// kept. Of the kills, at most [`MAX_SAMPLE_KILLS_PER_OWNER`] for each
/// owner (see [`kill_owner`]), the shallowest cgroups first, and at most
/// [`MAX_SAMPLE_KILLS`] in all, those not below a user's slice first. A
/// cgroup with a long name and a kill in it costs whoever records it;
/// one user making thousands of them a sample must not take every other
/// kill out of the record with them.
fn events(at_ms: u64, killed: Vec<String>, crossed: Vec<EventKind>) -> (Vec<Event>, usize) {
    let found = killed.len();
    let mut killed: Vec<(KillOwner, usize, String)> = killed
        .into_iter()
        .map(|path| (kill_owner(&path), path.matches('/').count(), path))
        .collect();
    // By owner, then shallowest first; the same depth by path, so that
    // what is kept does not depend on the order found.
    killed.sort_unstable();
    let mut kept = Vec::new();
    let mut run = 0;
    for (index, (owner, _, path)) in killed.iter().enumerate() {
        let same = index > 0 && killed[index - 1].0 == *owner;
        run = if same { run + 1 } else { 1 };
        if run <= MAX_SAMPLE_KILLS_PER_OWNER {
            kept.push(path.clone());
        }
    }
    kept.truncate(MAX_SAMPLE_KILLS);
    let left_out = found - kept.len();
    let events = crossed
        .into_iter()
        .chain(kept.into_iter().map(|cgroup| EventKind::OomKill { cgroup }))
        .map(|kind| Event { at_ms, kind })
        .collect();
    (events, left_out)
}

/// The cgroups in which a process was OOM-killed since `before`, and what
/// each cgroup still owes (see [`Reading::oom_owed`]).
///
/// The kernel counts a kill in a cgroup and in every ancestor. A cgroup's
/// own kills are what its counter newly shows beyond what is known to have
/// happened below it. Parents are read before children, so a kill that
/// lands between the two reads shows below now and in the parent only next
/// time: the difference is owed by the parent, and taken off what its
/// counter shows at the next reading, or the same kill would be reported
/// twice. What is known below a cgroup is passed on to its own parent, so
/// that this holds at every level. A debt that is not repaid at the next
/// reading lapses (the counters were not hierarchical after all).
///
/// `trust_new`: whether a cgroup absent from `before` is new, so that all
/// it has counted happened since.
fn oom_kills(
    before: &Reading,
    now: &HashMap<String, CgroupCounters>,
    trust_new: bool,
) -> (Vec<String>, HashMap<String, u64>) {
    if before.cgroups.is_empty() {
        // Nothing to compare against: every count would look new.
        return Default::default();
    }
    let increase = |path: &str, counters: &CgroupCounters| {
        let Some(count) = counters.oom_kills else {
            return 0;
        };
        match before.cgroups.get(path) {
            Some(earlier) => earlier
                .oom_kills
                .map_or(0, |earlier| count.saturating_sub(earlier)),
            None if trust_new => count,
            None => 0,
        }
    };
    // Deepest first: what is known below a cgroup is settled before the
    // cgroup itself is looked at.
    let depth = |path: &str| path.matches('/').count() + usize::from(path != "/");
    let mut paths: Vec<&String> = now.keys().collect();
    paths.sort_by_key(|path| std::cmp::Reverse(depth(path)));

    let mut below: HashMap<&str, u64> = HashMap::new();
    let mut killed = Vec::new();
    let mut owed = HashMap::new();
    for path in paths {
        let repaid = before.oom_owed.get(path).copied().unwrap_or(0);
        let shown = increase(path, &now[path]).saturating_sub(repaid);
        let known_below = below.get(path.as_str()).copied().unwrap_or(0);
        if shown > known_below {
            killed.push(path.clone());
        } else if known_below > shown {
            owed.insert(path.clone(), known_below - shown);
        }
        if let Some(parent) = parent(path) {
            let known = below.entry(parent).or_default();
            *known = known.saturating_add(shown.max(known_below));
        }
    }
    killed.sort();
    (killed, owed)
}

/// The path of the cgroup above `path`; `None` for the root.
fn parent(path: &str) -> Option<&str> {
    match path.rfind('/')? {
        _ if path == "/" => None,
        0 => Some("/"),
        slash => Some(&path[..slash]),
    }
}

/// Reports each resource whose pressure has just risen to the threshold,
/// and remembers which are high.
fn pressure_crossings(
    high: &mut [bool; 4],
    threshold: f64,
    pressure: &Option<Pressure>,
) -> Vec<EventKind> {
    let mut crossed = Vec::new();
    for (resource, high) in RESOURCES.into_iter().zip(high) {
        let Some(now) = stalled(pressure, resource) else {
            continue;
        };
        if *high {
            *high = now >= threshold * PRESSURE_REARM;
        } else if now >= threshold {
            *high = true;
            crossed.push(EventKind::PressureHigh {
                resource,
                cgroup: None,
                avg10: now,
            });
        }
    }
    crossed
}

/// What reading a process needs besides the process itself.
struct ProcessContext<'a> {
    facts: &'a HostFacts,
    options: &'a Options,
    boot_time_s: u64,
    baseline: Option<Baseline<'a>>,
    /// Number of this reading, counted from zero.
    reading: u64,
    /// Bytes of command lines that may still be read in this sample.
    cmdline_bytes_left: Cell<usize>,
    /// Bytes of processes' cgroup names that may still be read in it.
    cgroup_bytes_left: Cell<usize>,
}

/// The most each of `sizes` may be so that together they are within
/// `budget`, when the largest give way first. `None` if they fit as they
/// are.
fn allowance(mut sizes: Vec<usize>, budget: usize) -> Option<usize> {
    if sizes
        .iter()
        .fold(0usize, |sum, size| sum.saturating_add(*size))
        <= budget
    {
        return None;
    }
    sizes.sort_unstable();
    let mut left = budget;
    for (index, size) in sizes.iter().enumerate() {
        let remaining = sizes.len() - index;
        // If everything from here on were this size, would it fit?
        if size.saturating_mul(remaining) > left {
            return Some(left / remaining);
        }
        left -= size;
    }
    None
}

/// What a command line is counted as costing: each argument as JSON text,
/// plus a fixed amount per argument, so that many small arguments count
/// for what they take.
fn cmdline_bytes(args: &[String]) -> usize {
    args.iter()
        .map(|arg| parse::json_bytes(arg) + ARGUMENT_COST)
        .sum()
}

/// Cuts a command line to `allowance` bytes: whole arguments from the
/// front, as many as fit beside the mark that says more were there.
fn shorten(args: &mut Vec<String>, allowance: usize) {
    let mark = "\u{2026}";
    let mut used = cmdline_bytes(std::slice::from_ref(&mark.to_owned()));
    let keep = args
        .iter()
        .take_while(|arg| {
            used += parse::json_bytes(arg) + ARGUMENT_COST;
            used <= allowance
        })
        .count();
    args.truncate(keep);
    args.push(mark.to_owned());
}

/// Shortens the longest command lines until all are within `budget` bytes
/// together. Whether any was shortened.
fn fit_command_lines(mut lines: Vec<&mut Vec<String>>, budget: usize) -> bool {
    let sizes = lines.iter().map(|args| cmdline_bytes(args)).collect();
    let Some(allowance) = allowance(sizes, budget) else {
        return false;
    };
    for args in &mut lines {
        if cmdline_bytes(args) > allowance {
            shorten(args, allowance);
        }
    }
    true
}

/// Bytes a process's cgroup name takes in a snapshot as written.
fn cgroup_name_bytes(name: &Option<String>) -> usize {
    name.as_deref().map_or(0, parse::json_bytes)
}

/// Which processes' cgroup names to leave out so that the rest are within
/// `budget` bytes together: the longest, and of those as long as each
/// other the higher pids, and no more of them than it takes. A name cut
/// short would name another cgroup, so it goes whole. Given the size of
/// each name with its pid.
fn names_to_drop(mut names: Vec<(usize, u32)>, budget: usize) -> Vec<u32> {
    names.sort_unstable();
    let mut left = budget;
    let kept = names
        .iter()
        .take_while(|(size, _)| {
            let fits = *size <= left;
            if fits {
                left -= size;
            }
            fits
        })
        .count();
    names[kept..].iter().map(|(_, pid)| *pid).collect()
}

/// Keeps what is remembered between samples within the budgets, marking
/// what was cut so that later snapshots say they are incomplete.
fn fit_identities(identities: &mut HashMap<u32, Identity>, cmdline_budget: usize) {
    let sizes = identities
        .values()
        .map(|identity| cmdline_bytes(&identity.cmdline))
        .collect();
    if let Some(allowance) = allowance(sizes, cmdline_budget) {
        for identity in identities.values_mut() {
            if cmdline_bytes(&identity.cmdline) > allowance {
                shorten(&mut identity.cmdline, allowance);
                identity.text_cut = true;
            }
        }
    }
    let names = identities
        .iter()
        .map(|(pid, identity)| (cgroup_name_bytes(&identity.cgroup), *pid))
        .collect();
    for pid in names_to_drop(names, MAX_PROCESS_CGROUP_BYTES) {
        if let Some(identity) = identities.get_mut(&pid) {
            identity.cgroup = None;
            identity.text_cut = true;
        }
    }
}

/// What one pass over the process table gives.
struct ProcessList {
    processes: Vec<Process>,
    counters: HashMap<u32, ProcCounters>,
    /// Whether the list is cut, or some command line or cgroup name in it
    /// is shortened, left out or from an earlier sample.
    cmdlines_cut: bool,
}

fn read_processes(
    source: &dyn Source,
    context: &ProcessContext,
    identities: &mut HashMap<u32, Identity>,
) -> Result<ProcessList, Error> {
    let mut pids: Vec<u32> = source
        .dirs("proc")
        .map_err(|source| Error::Read {
            path: "proc".to_owned(),
            source,
        })?
        .iter()
        .filter_map(|name| name.parse().ok())
        .collect();
    // No more than the cap, lowest pids first.
    pids.sort_unstable();
    // Never more than a reader of the snapshot accepts.
    let most = context.options.max_processes.min(limits::MAX_PROCESSES);
    let too_many = pids.len() > most;
    pids.truncate(most);
    // In pid order, except that processes whose command line or cgroup
    // name could not be read for lack of budget come first, the longest
    // wait first. A process that is read leaves the line. One that makes
    // itself new again (by renaming itself, say) while it waits is read at
    // the place it had, once, and joins at the end after that, so nobody
    // is starved by those who use the budget up.
    pids.sort_by_key(|pid| {
        identities
            .get(pid)
            .and_then(|identity| identity.cmdline_pending)
            .unwrap_or(u64::MAX)
    });

    let mut processes = Vec::with_capacity(pids.len());
    let mut counters = HashMap::with_capacity(pids.len());
    for pid in pids {
        // A process can exit between listing and reading; skip it.
        if let Some((process, counter)) = read_process(source, pid, context, identities) {
            processes.push(process);
            counters.insert(pid, counter);
        }
    }
    processes.sort_unstable_by_key(|process| process.pid);
    identities.retain(|pid, _| counters.contains_key(pid));

    // What is kept between samples and what goes into the snapshot both
    // stay within the budget, however many processes there are.
    let budget = context.options.max_cmdline_bytes;
    fit_identities(identities, budget);
    let shown = processes.iter_mut().map(|process| &mut process.cmdline);
    let mut cmdlines_cut = too_many | fit_command_lines(shown.collect(), budget);
    // The cgroup names are copied only now, when those that do not fit
    // have gone: a crowd's are not held twice in the meantime.
    for process in &mut processes {
        process.cgroup = identities
            .get(&process.pid)
            .and_then(|identity| identity.cgroup.clone());
    }
    cmdlines_cut |= identities
        .values()
        .any(|identity| identity.cmdline_pending.is_some() || identity.text_cut);
    Ok(ProcessList {
        processes,
        counters,
        cmdlines_cut,
    })
}

fn read_process(
    source: &dyn Source,
    pid: u32,
    context: &ProcessContext,
    identities: &mut HashMap<u32, Identity>,
) -> Option<(Process, ProcCounters)> {
    let text = |file: &str| source.read_text(&format!("proc/{pid}/{file}")).ok();
    let stat = parse::pid_stat(&text("stat")?)?;

    // Refreshes are spread over the readings by pid, so no single reading
    // pays for all of them.
    let refresh = u64::from(context.options.identity_refresh.max(1));
    let due = (context.reading + u64::from(pid)).is_multiple_of(refresh);
    // The same process as before, under the same name?
    let known = identities
        .get(&pid)
        .filter(|known| known.start_ticks == stat.start_ticks && known.name == stat.name)
        .cloned();
    // What to show if this sample has no budget left to read the command
    // line: the one last read for this process under this name. After an
    // `exec` the old program's arguments would be a lie.
    let fallback = known
        .as_ref()
        .filter(|known| known.cmdline_read)
        .map(|known| (known.cmdline.clone(), known.text_cut));
    let waiting_since = known.as_ref().and_then(|known| known.cmdline_pending);
    let earlier = Earlier {
        cmdline: fallback,
        cgroup: known.as_ref().and_then(|known| known.cgroup.clone()),
        waiting_since,
    };
    let identity = match known {
        Some(identity) if !due && waiting_since.is_none() => identity,
        known => match read_identity(source, pid, &stat, context, earlier) {
            Some(fresh) => {
                identities.insert(pid, fresh.clone());
                fresh
            }
            // The facts cannot be read right now. Keep what is known about
            // this same process; with nothing known, leave it out.
            None => known?,
        },
    };
    // Kernel threads have no readable I/O counters.
    let io_now = if stat.kernel_thread {
        None
    } else {
        text("io").and_then(|text| parse::pid_io(&text))
    };

    // Counters only compare if this is the same process as last time, not a
    // new one that reused the pid.
    let before = context.baseline.and_then(|baseline| {
        let before = baseline.reading.procs.get(&pid)?;
        (before.start_ticks == stat.start_ticks).then_some((before, baseline.window_us))
    });
    let ticks_per_s = context.facts.clock_ticks_per_s.max(1);
    let cpu_fraction = before.and_then(|(before, window_us)| {
        let ticks = stat.cpu_ticks.checked_sub(before.cpu_ticks)?;
        Some(parse::ratio(
            per_second(ticks, window_us)? / ticks_per_s as f64,
        ))
    });
    let io = io_now.map(|(read_bytes, write_bytes)| {
        let rate = |now: u64, pick: fn((u64, u64)) -> u64| {
            let (before, window_us) = before?;
            let delta = now.checked_sub(pick(before.io?))?;
            Some(per_second(delta, window_us)? as u64)
        };
        ProcIo {
            read_bytes,
            write_bytes,
            read_bytes_per_s: rate(read_bytes, |io| io.0),
            write_bytes_per_s: rate(write_bytes, |io| io.1),
        }
    });

    let process = Process {
        pid,
        ppid: stat.ppid,
        uid: identity.uid,
        gid: identity.gid,
        name: identity.name,
        cmdline: identity.cmdline,
        cmdline_redacted: !context.options.masking.is_plain(),
        state: stat.state,
        start_time_ms: context
            .boot_time_s
            .saturating_mul(1000)
            .saturating_add(ticks_to(stat.start_ticks, 1000, ticks_per_s)),
        start_ticks: stat.start_ticks,
        threads: stat.threads,
        cpu: cpu_fraction,
        cpu_time_us: ticks_to(stat.cpu_ticks, 1_000_000, ticks_per_s),
        rss: stat.rss_pages.saturating_mul(context.facts.page_size),
        // Filled in once it is known which names fit.
        cgroup: None,
        io,
    };
    let counters = ProcCounters {
        start_ticks: stat.start_ticks,
        cpu_ticks: stat.cpu_ticks,
        io: io_now,
    };
    Some((process, counters))
}

/// What is known of a process from earlier samples, for when this one has
/// no budget left to read it again.
struct Earlier {
    /// The command line last read under the present name, and whether it
    /// was shortened.
    cmdline: Option<(Vec<String>, bool)>,
    cgroup: Option<String>,
    /// Since which reading the process has been waiting to be read.
    waiting_since: Option<u64>,
}

/// Reads what [`Identity`] caches. `None` if the process has gone.
fn read_identity(
    source: &dyn Source,
    pid: u32,
    stat: &parse::PidStat,
    context: &ProcessContext,
    earlier: Earlier,
) -> Option<Identity> {
    let Earlier {
        cmdline: fallback,
        cgroup: earlier_cgroup,
        waiting_since,
    } = earlier;
    let text = |file: &str| source.read_text(&format!("proc/{pid}/{file}")).ok();
    let (uid, gid) = parse::status_ids(&text("status")?)?;
    let budget = &context.cmdline_bytes_left;
    let waiting = !stat.kernel_thread && budget.get() == 0;
    // The cgroup name has a budget of its own, spent in the same way.
    let cgroup_budget = &context.cgroup_bytes_left;
    let cgroup_waiting = cgroup_budget.get() == 0;
    let cgroup = if cgroup_waiting {
        earlier_cgroup
    } else {
        let name = text("cgroup").and_then(|text| parse::pid_cgroup(&text));
        cgroup_budget.set(cgroup_budget.get().saturating_sub(cgroup_name_bytes(&name)));
        name
    };
    let cmdline_pending =
        (waiting || cgroup_waiting).then(|| waiting_since.unwrap_or(context.reading));
    let cmdline_read = !waiting || fallback.is_some();
    let mut text_cut = false;
    let mut read_bytes = 0;
    // Kernel threads have no command line.
    let mut cmdline = if stat.kernel_thread {
        Vec::new()
    } else if waiting {
        // An earlier read is already redacted and clipped.
        match fallback {
            Some((earlier, cut)) => {
                text_cut = cut;
                earlier
            }
            None => vec!["\u{2026}".to_owned()],
        }
    } else {
        source
            .read_up_to(&format!("proc/{pid}/cmdline"), CMDLINE_READ_BYTES)
            .map(|bytes| {
                read_bytes = bytes.len();
                budget.set(budget.get().saturating_sub(bytes.len()));
                let mut args = parse::cmdline(&bytes);
                // The read stopped at its size limit, so the last argument
                // may be cut short, and a secret cut short is not
                // recognised as one. (With more arguments than are kept,
                // the cut is in one that was dropped anyway.)
                if bytes.len() >= CMDLINE_READ_BYTES
                    && args.len() <= MAX_ARGS
                    && let Some(last) = args.last_mut()
                {
                    *last = "\u{2026}".to_owned();
                }
                args
            })
            .unwrap_or_default()
    };
    context.options.masking.mask(&mut cmdline);
    // Only now: a secret cut in half would not have been recognised.
    parse::clip_args(&mut cmdline);
    if !stat.kernel_thread && !waiting {
        // The read was charged for the bytes it took. What is kept of it
        // can cost more than that: many short arguments take little to
        // read and a good deal to hold.
        let kept = cmdline_bytes(&cmdline).saturating_sub(read_bytes);
        budget.set(budget.get().saturating_sub(kept));
    }
    Some(Identity {
        start_ticks: stat.start_ticks,
        name: stat.name.clone(),
        uid,
        gid,
        cmdline,
        cmdline_pending,
        cmdline_read,
        text_cut,
        cgroup,
    })
}

fn read_parsed<T>(
    source: &dyn Source,
    path: &str,
    parser: impl FnOnce(&str) -> Option<T>,
) -> Result<T, Error> {
    let text = source.read_text(path).map_err(|source| Error::Read {
        path: path.to_owned(),
        source,
    })?;
    parser(&text).ok_or_else(|| Error::Parse {
        path: path.to_owned(),
    })
}

/// Reads the host's names, for the slow tier.
fn host_names(source: &dyn Source) -> HostNames {
    let fact = |path: &str| {
        source
            .read_text(path)
            .map(|text| parse::host_text(&text))
            .unwrap_or_default()
    };
    HostNames {
        hostname: fact("proc/sys/kernel/hostname"),
        kernel: fact("proc/sys/kernel/osrelease"),
        os: source
            .read_text("etc/os-release")
            .ok()
            .and_then(|text| parse::os_pretty_name(&text)),
    }
}

/// Reads the pressure files of one scope. `path` maps a resource name to its
/// file. `None` when the scope has none.
fn read_pressure(source: &dyn Source, path: impl Fn(&str) -> String) -> Option<Pressure> {
    let read = |resource: &str| {
        source
            .read_text(&path(resource))
            .ok()
            .and_then(|text| parse::pressure(&text))
    };
    let pressure = Pressure {
        cpu: read("cpu"),
        memory: read("memory"),
        io: read("io"),
        irq: read("irq"),
    };
    (pressure != Pressure::default()).then_some(pressure)
}

/// The headline stall share of a resource: `some` where the kernel reports
/// it, `full` for interrupts, which have nothing else.
fn stalled(pressure: &Option<Pressure>, resource: Resource) -> Option<f64> {
    let pressure = pressure.as_ref()?;
    let resource = match resource {
        Resource::Cpu => &pressure.cpu,
        Resource::Memory => &pressure.memory,
        Resource::Io => &pressure.io,
        Resource::Irq => &pressure.irq,
        Resource::Unknown => &None,
    }
    .as_ref()?;
    let line = resource.some.as_ref().or(resource.full.as_ref())?;
    Some(line.avg10)
}

/// Reads the cgroup tree, nearest the root first. Returns the cgroups,
/// their counters, and whether the tree was larger than `max_cgroups`.
fn walk_cgroups(
    source: &dyn Source,
    baseline: Option<Baseline>,
    max_cgroups: usize,
) -> (Vec<Cgroup>, HashMap<String, CgroupCounters>, bool) {
    let mut cgroups = Vec::new();
    let mut counters = HashMap::new();
    let mut cut = false;
    // Paths relative to the cgroup root; the root itself is "". A queue, so
    // that if the cap is reached it is the deepest levels that are missing
    // rather than whole top-level branches.
    let mut pending = VecDeque::from([String::new()]);
    // Bytes of the paths queued so far, counted as they will be written.
    let mut path_bytes = 0;
    while let Some(relative) = pending.pop_front() {
        // The kernel does not allow paths this long; captured input might
        // claim them. Clipping would make different cgroups share a path.
        if relative.chars().nth(MAX_PATH_CHARS).is_some() {
            cut = true;
            continue;
        }
        let dir = format!("{CGROUP_ROOT}{relative}");
        // No more is listed, or queued, than can still be read: a cgroup
        // may hold any number of children with names of any length.
        let room = max_cgroups.saturating_sub(cgroups.len() + 1 + pending.len());
        match source.dirs_up_to(&dir, room.saturating_add(1)) {
            Ok(children) if relative.matches('/').count() < MAX_CGROUP_DEPTH => {
                cut |= children.len() > room;
                for child in children.iter().take(room) {
                    let path = format!("{relative}/{child}");
                    path_bytes += parse::json_bytes(&path);
                    if path_bytes > MAX_CGROUP_PATH_BYTES {
                        cut = true;
                        break;
                    }
                    pending.push_back(path);
                }
            }
            Ok(children) => cut |= !children.is_empty(),
            // Removed since its parent was listed.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            // It is there, and what is below it could not be listed.
            Err(_) => cut = true,
        }

        let path = if relative.is_empty() {
            "/".to_owned()
        } else {
            relative.clone()
        };
        let text = |file: &str| source.read_text(&format!("{dir}/{file}")).ok();
        let number = |file: &str| text(file).and_then(|text| parse::scalar_u64(&text));
        let cpu_usage_us = text("cpu.stat").and_then(|text| parse::keyed_u64(&text, "usage_usec"));
        // The root has no memory.events; the system-wide count stands in.
        let oom_kills = if relative.is_empty() {
            source.read_text("proc/vmstat").ok()
        } else {
            text("memory.events")
        }
        .and_then(|text| parse::keyed_u64(&text, "oom_kill"));
        let memory_max = text("memory.max");

        let cpu = baseline.and_then(|baseline| {
            let before = baseline.reading.cgroups.get(&path)?.cpu_usage_us?;
            let used_us = cpu_usage_us?.checked_sub(before)?;
            Some(parse::ratio(per_second(used_us, baseline.window_us)? / 1e6))
        });
        cgroups.push(Cgroup {
            path: path.clone(),
            pids: number("pids.current").map(|pids| u32::try_from(pids).unwrap_or(u32::MAX)),
            cpu,
            cpu_usage_us,
            memory_current: number("memory.current"),
            memory_max: memory_max.as_deref().and_then(parse::scalar_u64),
            memory_unlimited: memory_max.as_deref().map(str::trim) == Some("max"),
            oom_kills,
            pressure: read_pressure(source, |resource| format!("{dir}/{resource}.pressure")),
        });
        counters.insert(
            path,
            CgroupCounters {
                cpu_usage_us,
                oom_kills,
            },
        );
    }
    cgroups.sort_by(|a, b| a.path.cmp(&b.path));
    (cgroups, counters, cut)
}

/// Busy share of the CPU time that passed between two readings.
fn usage(before: CpuTimes, now: CpuTimes) -> f64 {
    let total = now.total.saturating_sub(before.total);
    if total == 0 {
        return 0.0;
    }
    let busy = now.busy.saturating_sub(before.busy);
    parse::ratio(busy as f64 / total as f64).clamp(0.0, 1.0)
}

fn per_cpu_usage(before: &StatFile, now: &StatFile) -> Vec<CpuCore> {
    now.per_cpu
        .iter()
        .map(|(id, times)| CpuCore {
            id: *id,
            usage: before
                .per_cpu
                .iter()
                .find(|(before_id, _)| before_id == id)
                .map_or(0.0, |(_, before)| usage(*before, *times)),
        })
        .collect()
}

/// `delta` per second over a window, or `None` for an empty window.
fn per_second(delta: u64, window_us: u64) -> Option<f64> {
    (window_us > 0).then(|| delta as f64 * 1e6 / window_us as f64)
}

/// Converts clock ticks to units of `per_second` per second (1000 for
/// milliseconds).
fn ticks_to(ticks: u64, per_second: u64, ticks_per_s: u64) -> u64 {
    let converted = u128::from(ticks) * u128::from(per_second) / u128::from(ticks_per_s.max(1));
    u64::try_from(converted).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{MAX_FILE_BYTES, MemSource};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tm_schema::ProcState;

    const KERNEL_THREAD: u64 = 0x0020_0000;

    fn facts() -> HostFacts {
        HostFacts {
            clock_ticks_per_s: 100,
            page_size: 4096,
            arch: "x86_64".to_owned(),
            mode: Mode::User,
        }
    }

    /// A synthetic two-CPU host with no processes. Nothing in these tests is
    /// captured from a real machine.
    fn host() -> MemSource {
        let mut source = MemSource::new();
        set_cpu(&mut source, 100);
        source
            .insert(
                "proc/meminfo",
                "MemTotal: 8000 kB\nMemFree: 1000 kB\nMemAvailable: 4000 kB\n",
            )
            .insert("proc/loadavg", "0.50 0.25 0.10 1/100 4242\n")
            .insert("proc/sys/kernel/hostname", "example\n")
            .insert("proc/sys/kernel/osrelease", "7.0.0-test\n")
            .insert("etc/os-release", "PRETTY_NAME=\"Example Linux 1\"\n")
            .insert("proc/self/placeholder", "");
        source
    }

    /// Sets cumulative busy ticks; idle stays fixed at 800 in total.
    fn set_cpu(source: &mut MemSource, busy: u64) {
        let (cpu0, cpu2) = (busy / 4, busy - busy / 4);
        source.insert(
            "proc/stat",
            format!(
                "cpu  {busy} 0 0 800 0 0 0 0\ncpu0 {cpu0} 0 0 400 0 0 0 0\ncpu2 {cpu2} 0 0 400 0 0 0 0\nbtime 1700000000\n"
            ),
        );
    }

    struct Proc<'a> {
        pid: u32,
        name: &'a str,
        flags: u64,
        cpu_ticks: u64,
        start_ticks: u64,
        cmdline: &'a [u8],
        io: Option<(u64, u64)>,
    }

    impl Default for Proc<'_> {
        fn default() -> Self {
            Self {
                pid: 4242,
                name: "example",
                flags: 0,
                cpu_ticks: 50,
                start_ticks: 6000,
                cmdline: b"example\0--token\0abc\0",
                io: Some((0, 0)),
            }
        }
    }

    fn set_process(source: &mut MemSource, process: Proc) {
        let Proc {
            pid,
            name,
            flags,
            cpu_ticks,
            start_ticks,
            cmdline,
            io,
        } = process;
        let dir = format!("proc/{pid}");
        source
            .insert(
                &format!("{dir}/stat"),
                format!(
                    "{pid} ({name}) R 1 {pid} {pid} 0 -1 {flags} 0 0 0 0 {cpu_ticks} 0 0 0 20 0 3 0 {start_ticks} 1000000 256"
                ),
            )
            .insert(&format!("{dir}/status"), "Uid:\t1000\t1001\t0\t0\nGid:\t1000\t1002\t0\t0\n")
            .insert(&format!("{dir}/cmdline"), cmdline)
            .insert(&format!("{dir}/cgroup"), "0::/user.slice/app.scope\n");
        match io {
            Some((read, write)) => source.insert(
                &format!("{dir}/io"),
                format!("rchar: 1\nread_bytes: {read}\nwrite_bytes: {write}\n"),
            ),
            None => source.remove(&format!("{dir}/io")),
        };
    }

    fn set_cgroup(source: &mut MemSource, path: &str, usage_us: u64, oom_kills: u64) {
        let dir = format!("sys/fs/cgroup{path}");
        source
            .insert("sys/fs/cgroup/cgroup.controllers", "cpu memory pids\n")
            .insert(
                &format!("{dir}/cpu.stat"),
                format!("usage_usec {usage_us}\nuser_usec 0\n"),
            )
            .insert(&format!("{dir}/pids.current"), "7\n")
            .insert(&format!("{dir}/memory.current"), "1048576\n")
            .insert(&format!("{dir}/memory.max"), "max\n")
            .insert(
                &format!("{dir}/memory.events"),
                format!("low 0\noom 0\noom_kill {oom_kills}\n"),
            );
    }

    fn set_pressure(source: &mut MemSource, resource: &str, some_avg10_percent: f64) {
        source.insert(
            &format!("proc/pressure/{resource}"),
            format!("some avg10={some_avg10_percent:.2} avg60=0.00 avg300=0.00 total=5\n"),
        );
    }

    /// Samples at `seconds` on the monotonic clock.
    fn sample(sampler: &mut Sampler, source: &MemSource, seconds: u64) -> Option<Snapshot> {
        sampler
            .sample(
                source,
                1_700_000_100_000 + seconds * 1000,
                Duration::from_secs(seconds),
            )
            .unwrap()
    }

    /// Baseline at 0s, then the snapshot at 1s after `change` is applied.
    fn after_one_second(mut source: MemSource, change: impl FnOnce(&mut MemSource)) -> Snapshot {
        let mut sampler = Sampler::new(facts(), Options::default());
        assert!(sample(&mut sampler, &source, 0).is_none());
        change(&mut source);
        sample(&mut sampler, &source, 1).unwrap()
    }

    #[test]
    fn first_sample_only_records_a_baseline() {
        let source = host();
        let mut sampler = Sampler::new(facts(), Options::default());

        assert!(sample(&mut sampler, &source, 0).is_none());
        assert!(sample(&mut sampler, &source, 5).is_some());
    }

    /// A host sample at `seconds` on the monotonic clock.
    fn sample_host(sampler: &mut Sampler, source: &MemSource, seconds: u64) -> Option<HostSample> {
        sampler
            .sample_host(
                source,
                1_700_000_100_000 + seconds * 1000,
                Duration::from_secs(seconds),
            )
            .unwrap()
    }

    #[test]
    fn host_samples_keep_a_window_of_their_own() {
        let mut source = host();
        let mut sampler = Sampler::new(facts(), Options::default());
        assert!(sample_host(&mut sampler, &source, 0).is_none());
        assert!(sample(&mut sampler, &source, 0).is_none());
        // Busy for the first second, then idle (idle stands still in this
        // host, so "idle" is no busy ticks and no idle ticks: usage 0).
        set_cpu(&mut source, 200);
        let first = sample_host(&mut sampler, &source, 1).unwrap();
        assert_eq!(first.interval_ms, 1000);
        assert_eq!(first.cpu.usage, 1.0);
        assert_eq!(first.taken_at_ms, 1_700_000_101_000);
        assert_eq!(first.memory.available, 4000 * 1024);
        assert_eq!(first.cpu.load1, 0.5);
        for second in 2..5 {
            let later = sample_host(&mut sampler, &source, second).unwrap();
            assert_eq!(later.interval_ms, 1000);
            assert_eq!(later.cpu.usage, 0.0, "second {second}");
        }
        // The snapshot's window is its own, from its own previous reading,
        // whatever host samples were taken between.
        let snapshot = sample(&mut sampler, &source, 5).unwrap();
        assert_eq!(snapshot.interval_ms, 5000);
        assert_eq!(snapshot.cpu.usage, 1.0);
        // And a snapshot does not move the host sample's baseline.
        set_cpu(&mut source, 300);
        let next = sample_host(&mut sampler, &source, 6).unwrap();
        assert_eq!(next.interval_ms, 2000);
        assert_eq!(next.cpu.usage, 1.0);
        assert_eq!(next.cpu.per_cpu.len(), 2);
    }

    #[test]
    fn host_samples_need_the_host_files_and_nothing_else() {
        let mut source = host();
        let mut sampler = Sampler::new(facts(), Options::default());
        source.remove("proc/sys/kernel/hostname");
        assert!(sample_host(&mut sampler, &source, 0).is_none());
        let sample = sample_host(&mut sampler, &source, 1).unwrap();
        assert!(sample.pressure.is_none());
        set_pressure(&mut source, "cpu", 30.0);
        let sample = sample_host(&mut sampler, &source, 2).unwrap();
        assert!(sample.pressure.unwrap().cpu.is_some());
        source.remove("proc/meminfo");
        assert!(
            sampler
                .sample_host(&source, 0, Duration::from_secs(3))
                .is_err()
        );
    }

    #[test]
    fn host_names_are_read_with_the_slow_tier() {
        let mut source = host();
        let options = Options {
            identity_refresh: 3,
            ..Options::default()
        };
        let mut sampler = Sampler::new(facts(), options);
        assert!(sample(&mut sampler, &source, 0).is_none());
        source.insert("proc/sys/kernel/hostname", "renamed\n");
        // Read at the first snapshot, after the change.
        let names = |snapshot: Snapshot| snapshot.host.hostname;
        assert_eq!(names(sample(&mut sampler, &source, 1).unwrap()), "renamed");
        source.insert("proc/sys/kernel/hostname", "again\n");
        let seen: Vec<String> = (2..6)
            .map(|second| names(sample(&mut sampler, &source, second).unwrap()))
            .collect();
        // Read again within `identity_refresh` readings, and not at every
        // reading.
        let changed_at = seen.iter().position(|name| name == "again").unwrap();
        assert!(changed_at < 3, "{seen:?}");
        assert!(seen[changed_at..].iter().all(|name| name == "again"));
        let reads = Cell::new(0);
        let counting = Counting {
            inner: &source,
            reads: &reads,
        };
        // Six readings with a refresh every third: two reads.
        for second in 6..12 {
            sampler
                .sample(&counting, 0, Duration::from_secs(second))
                .unwrap();
        }
        assert_eq!(reads.get(), 2);
    }

    /// Counts the reads of the hostname.
    struct Counting<'a> {
        inner: &'a MemSource,
        reads: &'a Cell<usize>,
    }

    impl Source for Counting<'_> {
        fn read(&self, path: &str) -> std::io::Result<Vec<u8>> {
            if path == "proc/sys/kernel/hostname" {
                self.reads.set(self.reads.get() + 1);
            }
            self.inner.read(path)
        }

        fn dirs(&self, path: &str) -> std::io::Result<Vec<String>> {
            self.inner.dirs(path)
        }
    }

    #[test]
    fn host_fields_and_cpu_usage() {
        // 100 more busy ticks while idle stands still: fully busy.
        let snapshot = after_one_second(host(), |source| set_cpu(source, 200));

        assert_eq!(snapshot.schema_version, SCHEMA_VERSION);
        assert_eq!(snapshot.taken_at_ms, 1_700_000_101_000);
        assert_eq!(snapshot.interval_ms, 1000);
        assert_eq!(
            snapshot.host,
            HostInfo {
                hostname: "example".into(),
                kernel: "7.0.0-test".into(),
                os: Some("Example Linux 1".into()),
                arch: "x86_64".into(),
                cpus: 2,
                boot_time_ms: 1_700_000_000_000,
            }
        );
        assert_eq!(snapshot.cpu.usage, 1.0);
        let ids: Vec<u32> = snapshot.cpu.per_cpu.iter().map(|core| core.id).collect();
        assert_eq!(ids, [0, 2]);
        assert_eq!((snapshot.cpu.load1, snapshot.cpu.load15), (0.5, 0.1));
        assert_eq!(snapshot.memory.available, 4000 * 1024);
    }

    #[test]
    fn cpu_usage_is_the_busy_share_of_elapsed_time() {
        let mut source = host();
        let mut sampler = Sampler::new(facts(), Options::default());
        sample(&mut sampler, &source, 0);
        // 100 busy ticks and 300 idle ticks elapse.
        source.insert(
            "proc/stat",
            "cpu  200 0 0 1100 0 0 0 0\ncpu0 100 0 0 550 0 0 0 0\nbtime 1700000000\n",
        );

        let snapshot = sample(&mut sampler, &source, 1).unwrap();

        assert_eq!(snapshot.cpu.usage, 0.25);
    }

    #[test]
    fn process_rates_come_from_counter_deltas() {
        let mut source = host();
        set_process(&mut source, Proc::default());

        let snapshot = after_one_second(source, |source| {
            set_process(
                source,
                Proc {
                    cpu_ticks: 100,
                    io: Some((1 << 20, 4096)),
                    ..Proc::default()
                },
            )
        });

        let process = &snapshot.processes[0];
        assert_eq!((process.pid, process.ppid), (4242, 1));
        assert_eq!((process.uid, process.gid), (1001, 1002));
        assert_eq!(process.name, "example");
        assert_eq!(process.state, ProcState::Running);
        assert_eq!(process.threads, 3);
        // 50 ticks at 100 ticks/s over one second: half a CPU.
        assert_eq!(process.cpu, Some(0.5));
        assert_eq!(process.cpu_time_us, 1_000_000);
        assert_eq!(process.rss, 256 * 4096);
        assert_eq!(process.start_time_ms, 1_700_000_000_000 + 60_000);
        assert_eq!(process.start_ticks, 6000);
        assert_eq!(process.cgroup.as_deref(), Some("/user.slice/app.scope"));
        assert_eq!(
            process.io,
            Some(ProcIo {
                read_bytes: 1 << 20,
                write_bytes: 4096,
                read_bytes_per_s: Some(1 << 20),
                write_bytes_per_s: Some(4096),
            })
        );
    }

    #[test]
    fn a_process_seen_for_the_first_time_has_no_rates() {
        let snapshot = after_one_second(host(), |source| set_process(source, Proc::default()));

        let process = &snapshot.processes[0];
        assert_eq!(process.cpu, None);
        let io = process.io.as_ref().unwrap();
        assert_eq!((io.read_bytes_per_s, io.write_bytes_per_s), (None, None));
    }

    #[test]
    fn a_reused_pid_is_a_new_process() {
        let mut source = host();
        set_process(&mut source, Proc::default());

        let snapshot = after_one_second(source, |source| {
            set_process(
                source,
                Proc {
                    start_ticks: 9000,
                    cpu_ticks: 500,
                    ..Proc::default()
                },
            )
        });

        assert_eq!(snapshot.processes[0].cpu, None);
    }

    #[test]
    fn counters_that_go_backwards_yield_no_rate() {
        let mut source = host();
        set_process(&mut source, Proc::default());

        let snapshot = after_one_second(source, |source| {
            set_process(
                source,
                Proc {
                    cpu_ticks: 10,
                    ..Proc::default()
                },
            )
        });

        assert_eq!(snapshot.processes[0].cpu, None);
    }

    #[test]
    fn kernel_threads_have_no_command_line_or_io() {
        let mut source = host();
        let kthread = || Proc {
            pid: 2,
            name: "kthreadd",
            flags: KERNEL_THREAD,
            ..Proc::default()
        };
        set_process(&mut source, kthread());

        let snapshot = after_one_second(source, |source| set_process(source, kthread()));

        let process = &snapshot.processes[0];
        assert!(process.cmdline.is_empty());
        assert_eq!(process.io, None);
    }

    #[test]
    fn unreadable_io_and_vanished_processes_are_tolerated() {
        let mut source = host();
        set_process(
            &mut source,
            Proc {
                io: None,
                ..Proc::default()
            },
        );
        set_process(
            &mut source,
            Proc {
                pid: 7,
                ..Proc::default()
            },
        );

        // Pid 8 is listed but its files are already gone at the baseline.
        source.insert("proc/8/stat", "8 (gone) R 1");

        let snapshot = after_one_second(source, |source| {
            // Pid 7 exits between the directory listing and the read.
            source.remove("proc/7/stat");
        });

        assert_eq!(snapshot.processes.len(), 1);
        assert_eq!(snapshot.processes[0].pid, 4242);
        assert_eq!(snapshot.processes[0].io, None);
    }

    /// Reads at 0s, 1s, 2s... applying `change` before the reading at 1s,
    /// and returns the command line of pid 4242 in each snapshot.
    fn cmdlines_over_time(
        refresh: u32,
        readings: u64,
        change: impl FnOnce(&mut MemSource),
    ) -> Vec<String> {
        let mut source = host();
        set_process(&mut source, Proc::default());
        let options = Options {
            identity_refresh: refresh,
            ..Options::default()
        };
        let mut sampler = Sampler::new(facts(), options);
        sample(&mut sampler, &source, 0);
        change(&mut source);
        (1..readings)
            .map(|second| {
                let snapshot = sample(&mut sampler, &source, second).unwrap();
                snapshot.processes[0].cmdline.join(" ")
            })
            .collect()
    }

    #[test]
    fn slow_changing_process_facts_are_reused_between_refreshes() {
        // Pid 4242 with a refresh of 4 is re-read on readings 2 and 6.
        let seen = cmdlines_over_time(4, 4, |source| {
            source.insert("proc/4242/cmdline", "example\0changed\0");
        });

        assert_eq!(
            seen,
            ["example --token ***", "example changed", "example changed"]
        );
    }

    #[test]
    fn a_refresh_of_one_reads_process_facts_every_time() {
        let seen = cmdlines_over_time(1, 2, |source| {
            source.insert("proc/4242/cmdline", "example\0changed\0");
        });

        assert_eq!(seen, ["example changed"]);
    }

    #[test]
    fn a_renamed_process_is_re_read_at_once() {
        // What exec does: same pid and start time, new name and arguments.
        let seen = cmdlines_over_time(1000, 3, |source| {
            set_process(
                source,
                Proc {
                    name: "other",
                    cmdline: b"other\0program\0",
                    ..Proc::default()
                },
            );
        });

        assert_eq!(seen, ["other program", "other program"]);
    }

    #[test]
    fn a_reused_pid_never_inherits_the_old_process_facts() {
        let seen = cmdlines_over_time(1000, 2, |source| {
            set_process(
                source,
                Proc {
                    start_ticks: 9000,
                    cmdline: b"example\0second\0life\0",
                    ..Proc::default()
                },
            );
        });

        assert_eq!(seen, ["example second life"]);
    }

    #[test]
    fn a_known_process_whose_facts_become_unreadable_keeps_them() {
        let mut source = host();
        set_process(&mut source, Proc::default());
        let options = Options {
            identity_refresh: 1,
            ..Options::default()
        };
        let mut sampler = Sampler::new(facts(), options);
        sample(&mut sampler, &source, 0);
        source.remove("proc/4242/status");

        for second in 1..4 {
            let snapshot = sample(&mut sampler, &source, second).unwrap();
            assert_eq!(snapshot.processes.len(), 1);
            assert_eq!(snapshot.processes[0].uid, 1001);
        }
    }

    #[test]
    fn processes_that_exit_are_forgotten() {
        let mut source = host();
        for pid in [10, 11, 12] {
            set_process(
                &mut source,
                Proc {
                    pid,
                    ..Proc::default()
                },
            );
        }
        let mut sampler = Sampler::new(facts(), Options::default());
        sample(&mut sampler, &source, 0);
        assert_eq!(sampler.identities.len(), 3);

        for file in ["stat", "status", "cmdline", "cgroup", "io"] {
            source.remove(&format!("proc/11/{file}"));
        }
        sample(&mut sampler, &source, 1);

        let mut cached: Vec<u32> = sampler.identities.keys().copied().collect();
        cached.sort_unstable();
        assert_eq!(cached, [10, 12]);
    }

    #[test]
    fn rates_are_per_second_whatever_the_window() {
        let mut source = host();
        set_process(&mut source, Proc::default());
        set_cgroup(&mut source, "", 0, 0);
        let mut sampler = Sampler::new(facts(), Options::default());
        sample(&mut sampler, &source, 0);
        set_process(
            &mut source,
            Proc {
                cpu_ticks: 300,
                io: Some((5 << 20, 0)),
                ..Proc::default()
            },
        );
        set_cgroup(&mut source, "", 1_250_000, 0);

        let snapshot = sample(&mut sampler, &source, 5).unwrap();

        assert_eq!(snapshot.interval_ms, 5000);
        // 250 ticks at 100 ticks/s is 2.5 CPU-seconds, over 5 seconds.
        assert_eq!(snapshot.processes[0].cpu, Some(0.5));
        let io = snapshot.processes[0].io.as_ref().unwrap();
        assert_eq!(io.read_bytes_per_s, Some(1 << 20));
        assert_eq!(io.write_bytes_per_s, Some(0));
        assert_eq!(snapshot.cgroups[0].cpu, Some(0.25));
    }

    #[test]
    fn each_cpu_gets_its_own_usage() {
        let mut source = host();
        let mut sampler = Sampler::new(facts(), Options::default());
        sample(&mut sampler, &source, 0);
        // cpu0 gains 30 busy and 70 idle ticks; cpu2 gains 100 busy.
        source.insert(
            "proc/stat",
            "cpu  230 0 0 870 0 0 0 0\ncpu0 55 0 0 470 0 0 0 0\ncpu2 175 0 0 400 0 0 0 0\nbtime 1700000000\n",
        );

        let snapshot = sample(&mut sampler, &source, 1).unwrap();

        assert_eq!(
            snapshot.cpu.per_cpu,
            [CpuCore { id: 0, usage: 0.3 }, CpuCore { id: 2, usage: 1.0 }]
        );
        assert_eq!(snapshot.cpu.usage, 0.65);
    }

    #[test]
    fn the_number_of_cgroups_read_is_capped() {
        let mut source = host();
        set_cgroup(&mut source, "", 0, 0);
        for index in 0..20 {
            set_cgroup(&mut source, &format!("/c{index}"), 0, 0);
        }
        let options = Options {
            max_cgroups: 5,
            ..Options::default()
        };
        let mut sampler = Sampler::new(facts(), options);
        sample(&mut sampler, &source, 0);

        let snapshot = sample(&mut sampler, &source, 1).unwrap();

        assert_eq!(snapshot.cgroups.len(), 5);
        let status = collector(&snapshot, "cgroup");
        assert!(status.available);
        assert!(status.reason.as_ref().unwrap().contains("5 cgroups"));
    }

    #[test]
    fn a_capped_cgroup_walk_keeps_the_levels_nearest_the_root() {
        let mut source = host();
        set_cgroup(&mut source, "", 0, 0);
        // One branch far larger than the cap, listed before the others.
        for index in 0..30 {
            set_cgroup(&mut source, &format!("/a/deep{index}"), 0, 0);
        }
        for top in ["/a", "/b", "/c"] {
            set_cgroup(&mut source, top, 0, 0);
        }
        let options = Options {
            max_cgroups: 6,
            ..Options::default()
        };
        let mut sampler = Sampler::new(facts(), options);
        sample(&mut sampler, &source, 0);

        let snapshot = sample(&mut sampler, &source, 1).unwrap();

        let paths: Vec<&str> = snapshot.cgroups.iter().map(|c| c.path.as_str()).collect();
        assert_eq!(paths[..4], ["/", "/a", "/a/deep0", "/a/deep1"]);
        assert!(paths.contains(&"/b") && paths.contains(&"/c"), "{paths:?}");
    }

    #[test]
    fn a_complete_cgroup_walk_reports_nothing_missing() {
        let mut source = host();
        set_cgroup(&mut source, "", 0, 0);

        let snapshot = after_one_second(source, |_| {});

        assert_eq!(collector(&snapshot, "cgroup").reason, None);
    }

    #[test]
    fn a_long_command_line_is_redacted_before_it_is_clipped() {
        let mut source = host();
        // The password runs past the clipping point; the '@' that marks it
        // as one comes after.
        let url = format!("psql\0postgres://bob:{}@db.example/app\0", "p".repeat(600));
        set_process(
            &mut source,
            Proc {
                cmdline: url.as_bytes(),
                ..Proc::default()
            },
        );

        let snapshot = after_one_second(source, |_| {});

        assert_eq!(
            snapshot.processes[0].cmdline,
            ["psql", "postgres://bob:***@db.example/app"]
        );
    }

    #[test]
    fn processes_are_ordered_by_pid() {
        let mut source = host();
        for pid in [30, 4, 200] {
            set_process(
                &mut source,
                Proc {
                    pid,
                    ..Proc::default()
                },
            );
        }

        let snapshot = after_one_second(source, |_| {});

        let pids: Vec<u32> = snapshot.processes.iter().map(|p| p.pid).collect();
        assert_eq!(pids, [4, 30, 200]);
    }

    #[test]
    fn command_lines_are_redacted_unless_turned_off() {
        let mut source = host();
        set_process(&mut source, Proc::default());

        let redacted = after_one_second(source.clone(), |_| {});
        assert_eq!(redacted.processes[0].cmdline, ["example", "--token", "***"]);
        assert!(redacted.processes[0].cmdline_redacted);

        let options = Options {
            masking: Masking::plain(),
            ..Options::default()
        };
        let mut sampler = Sampler::new(facts(), options);
        sample(&mut sampler, &source, 0);
        let plain = sample(&mut sampler, &source, 1).unwrap();
        assert_eq!(plain.processes[0].cmdline, ["example", "--token", "abc"]);
        assert!(!plain.processes[0].cmdline_redacted);
    }

    #[test]
    fn cgroup_tree_is_walked_and_rated() {
        let mut source = host();
        set_cgroup(&mut source, "", 0, 0);
        set_cgroup(&mut source, "/user.slice", 0, 0);
        set_cgroup(&mut source, "/user.slice/app.scope", 1_000_000, 0);
        source
            .insert("sys/fs/cgroup/user.slice/memory.max", "2097152\n")
            .insert(
                "sys/fs/cgroup/user.slice/app.scope/io.pressure",
                "some avg10=50.00 avg60=0.00 avg300=0.00 total=9\n",
            );

        let snapshot = after_one_second(source, |source| {
            set_cgroup(source, "/user.slice/app.scope", 1_250_000, 0);
        });

        let paths: Vec<&str> = snapshot.cgroups.iter().map(|c| c.path.as_str()).collect();
        assert_eq!(paths, ["/", "/user.slice", "/user.slice/app.scope"]);

        let slice = &snapshot.cgroups[1];
        assert_eq!(
            (slice.memory_max, slice.memory_unlimited),
            (Some(2_097_152), false)
        );
        assert_eq!(slice.cpu, Some(0.0));

        let scope = &snapshot.cgroups[2];
        // A quarter of a second of CPU time in one second.
        assert_eq!(scope.cpu, Some(0.25));
        assert_eq!(scope.cpu_usage_us, Some(1_250_000));
        assert_eq!(scope.pids, Some(7));
        assert_eq!(scope.memory_current, Some(1 << 20));
        assert_eq!((scope.memory_max, scope.memory_unlimited), (None, true));
        assert_eq!(scope.oom_kills, Some(0));
        let io = scope.pressure.as_ref().unwrap().io.as_ref().unwrap();
        assert_eq!(io.some.as_ref().unwrap().avg10, 0.5);
    }

    fn collector<'a>(snapshot: &'a Snapshot, name: &str) -> &'a CollectorStatus {
        snapshot
            .capabilities
            .collectors
            .iter()
            .find(|collector| collector.name == name)
            .unwrap()
    }

    #[test]
    fn missing_cgroup_v2_and_psi_are_reported_not_fatal() {
        let snapshot = after_one_second(host(), |_| {});

        assert!(snapshot.cgroups.is_empty());
        assert_eq!(snapshot.pressure, None);
        assert!(!collector(&snapshot, "cgroup").available);
        assert!(collector(&snapshot, "cgroup").reason.is_some());
        assert!(!collector(&snapshot, "psi").available);
        assert!(collector(&snapshot, "proc").available);
        assert_eq!(collector(&snapshot, "proc").reason, None);
    }

    #[test]
    fn available_collectors_are_reported() {
        let mut source = host();
        set_cgroup(&mut source, "", 0, 0);
        set_pressure(&mut source, "cpu", 1.0);

        let snapshot = after_one_second(source, |_| {});

        assert!(collector(&snapshot, "cgroup").available);
        assert!(collector(&snapshot, "psi").available);
        assert_eq!(snapshot.capabilities.mode, Mode::User);
        let cpu = snapshot.pressure.unwrap().cpu.unwrap();
        assert_eq!(cpu.some.unwrap().avg10, 0.01);
    }

    #[test]
    fn kills_left_out_are_counted_in_the_cgroup_collectors_status() {
        let sampler = Sampler::new(facts(), Options::default());
        let status = |cut, left_out| {
            let capabilities = sampler.capabilities(false, true, cut, true, left_out);
            let cgroup = capabilities
                .collectors
                .into_iter()
                .find(|c| c.name == "cgroup");
            cgroup.unwrap()
        };

        assert_eq!(status(false, 0).reason, None);
        let said = status(false, 5084);
        assert!(said.available);
        let reason = said.reason.unwrap();
        assert!(
            reason.starts_with("incomplete: 5084 OOM kill(s)"),
            "{reason}"
        );
        // After what else it says.
        let reason = status(true, 1).reason.unwrap();
        assert!(
            reason.contains("the rest was not read; incomplete: 1 OOM kill(s)"),
            "{reason}"
        );
    }

    #[test]
    fn whose_kills_a_cgroup_counts_against() {
        let user = |uid: &str| KillOwner::User(uid.into());
        let top = |name: &str| KillOwner::Top(name.into());
        assert_eq!(
            kill_owner("/user.slice/user-1000.slice/app.slice/x"),
            user("1000")
        );
        assert_eq!(kill_owner("/user.slice/user-0.slice"), user("0"));
        // A slice named for another user inside one's own is still one's own.
        assert_eq!(
            kill_owner("/user.slice/user-1001.slice/user@1001.service/user-5.slice/x"),
            user("1001")
        );
        // Only at /user.slice/user-UID.slice: a container's, or a delegated
        // service's, counts against its top.
        assert_eq!(
            kill_owner("/lxc.payload.c1/user.slice/user-1000.slice/x"),
            top("lxc.payload.c1")
        );
        assert_eq!(
            kill_owner("/lxc.payload.c1/user-0.slice"),
            top("lxc.payload.c1")
        );
        assert_eq!(kill_owner("/system.slice/a.service"), top("system.slice"));
        assert_eq!(kill_owner("/"), top(""));
        for not_a_user in [
            "/user.slice",
            "/user.slice/user-.slice",
            "/user.slice/user-1x.slice",
        ] {
            assert_eq!(kill_owner(not_a_user), top("user.slice"), "{not_a_user}");
        }
    }

    fn kills(events: &[Event]) -> Vec<&str> {
        events
            .iter()
            .filter_map(|event| match &event.kind {
                EventKind::OomKill { cgroup } => Some(cgroup.as_str()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn one_users_flood_of_kills_leaves_room_for_everyone_elses() {
        let flood = (0..5000).map(|n| format!("/user.slice/user-1001.slice/f/{n}"));
        let other = (0..3).map(|n| format!("/user.slice/user-1000.slice/app-{n}.scope"));
        let system = (0..100).map(|n| format!("/system.slice/s{n}.service"));
        let killed: Vec<String> = flood.chain(other).chain(system).collect();
        let crossed = vec![EventKind::PressureHigh {
            resource: Resource::Memory,
            cgroup: None,
            avg10: 0.5,
        }];

        let (events, left_out) = super::events(7, killed, crossed);

        // Pressure always, first; then the system's eight, the other
        // user's three and the flood's eight: nineteen kills of 5,103.
        assert!(matches!(events[0].kind, EventKind::PressureHigh { .. }));
        let kept = kills(&events);
        assert_eq!(kept.len(), 19);
        assert_eq!(left_out, 5103 - 19);
        assert!(kept[..8].iter().all(|k| k.starts_with("/system.slice/")));
        assert_eq!(kept.iter().filter(|k| k.contains("user-1000")).count(), 3);
        assert_eq!(kept.iter().filter(|k| k.contains("user-1001")).count(), 8);
        assert!(events.iter().all(|event| event.at_ms == 7));
    }

    #[test]
    fn a_tenant_with_a_tree_of_its_own_cannot_take_others_kills_out() {
        // A container's tree, with slices named for users and for root.
        let tenant = (0..8)
            .flat_map(|uid| (0..8).map(move |n| format!("/lxc.payload.c1/user-{uid}.slice/{n}")));
        let tenant = tenant.chain((0..8).map(|n| format!("/lxc.payload.c1/{n}")));
        let real = [
            "/user.slice/user-1000.slice/user@1000.service/app.slice/a/b",
            "/user.slice/user-1000.slice/user@1000.service/app.slice/c/d",
            "/user.slice/user-1001.slice/session-1.scope",
            "/system.slice/sshd.service",
        ];
        let killed: Vec<String> = tenant.chain(real.map(String::from)).collect();

        let (events, left_out) = super::events(7, killed, Vec::new());

        // The tenant gets eight, as one owner; every real kill is kept.
        let kept = kills(&events);
        for real in real {
            assert!(kept.contains(&real), "{real}: {kept:?}");
        }
        assert_eq!(kept.iter().filter(|k| k.starts_with("/lxc")).count(), 8);
        assert_eq!(left_out, 72 - 8);
    }

    #[test]
    fn of_one_owners_kills_the_shallowest_are_kept_whatever_the_order_found() {
        let deep = (0..8).map(|n| format!("/user.slice/user-1000.slice/a/b/c/{n}"));
        let shallow = [
            "/user.slice/user-1000.slice/x",
            "/user.slice/user-1000.slice/y",
        ];
        let killed: Vec<String> = deep.chain(shallow.map(String::from)).collect();
        let mut reversed = killed.clone();
        reversed.reverse();

        for killed in [killed, reversed] {
            let (events, left_out) = super::events(7, killed, Vec::new());
            let kept = kills(&events);
            assert_eq!((kept.len(), left_out), (8, 2));
            assert_eq!(&kept[..2], &shallow);
        }
    }

    #[test]
    fn at_most_sixty_four_kills_are_kept_those_outside_users_slices_first() {
        let many: Vec<String> = (0..20)
            .flat_map(|uid| (0..8).map(move |n| format!("/user.slice/user-{uid}.slice/{n}")))
            .chain(std::iter::once("/".to_owned()))
            .collect();
        let (events, left_out) = super::events(7, many, Vec::new());
        assert_eq!(
            (events.len(), left_out),
            (MAX_SAMPLE_KILLS, 161 - MAX_SAMPLE_KILLS)
        );
        assert!(matches!(&events[0].kind, EventKind::OomKill { cgroup } if cgroup == "/"));
        // Few: all kept, nothing said.
        let (events, left_out) = super::events(7, vec!["/a".into(), "/a/b".into()], Vec::new());
        assert_eq!((events.len(), left_out), (2, 0));
    }

    #[test]
    fn an_oom_kill_raises_one_event_for_the_cgroup_it_happened_in() {
        let mut source = host();
        set_cgroup(&mut source, "", 0, 0);
        set_cgroup(&mut source, "/a", 0, 3);
        set_cgroup(&mut source, "/b", 0, 0);

        let snapshot = after_one_second(source, |source| set_cgroup(source, "/b", 0, 2));

        assert_eq!(
            snapshot.events,
            [Event {
                at_ms: 1_700_000_101_000,
                kind: EventKind::OomKill {
                    cgroup: "/b".into()
                },
            }]
        );
    }

    /// The OOM events of the second reading, by cgroup.
    fn oom_events(source: MemSource, change: impl FnOnce(&mut MemSource)) -> Vec<String> {
        after_one_second(source, change)
            .events
            .into_iter()
            .map(|event| match event.kind {
                EventKind::OomKill { cgroup } => cgroup,
                other => panic!("unexpected event {other:?}"),
            })
            .collect()
    }

    /// A tree with `/a` and `/a/b`, no kills yet.
    fn tree() -> MemSource {
        let mut source = host();
        for path in ["", "/a", "/a/b"] {
            set_cgroup(&mut source, path, 0, 0);
        }
        source.insert("proc/vmstat", "nr_free_pages 1\noom_kill 5\n");
        source
    }

    #[test]
    fn an_oom_kill_is_reported_once_at_the_deepest_cgroup() {
        // The kernel counts a kill in every ancestor too.
        let killed = oom_events(tree(), |source| {
            set_cgroup(source, "/a", 0, 1);
            set_cgroup(source, "/a/b", 0, 1);
            source.insert("proc/vmstat", "oom_kill 6\n");
        });

        assert_eq!(killed, ["/a/b"]);
    }

    #[test]
    fn a_kill_in_a_cgroup_that_was_then_removed_goes_to_its_parent() {
        let killed = oom_events(tree(), |source| {
            set_cgroup(source, "/a", 0, 1);
            for file in [
                "cpu.stat",
                "pids.current",
                "memory.current",
                "memory.max",
                "memory.events",
            ] {
                source.remove(&format!("sys/fs/cgroup/a/b/{file}"));
            }
            source.insert("proc/vmstat", "oom_kill 6\n");
        });

        assert_eq!(killed, ["/a"]);
    }

    #[test]
    fn a_kill_in_a_cgroup_created_since_the_last_reading_is_reported() {
        let killed = oom_events(tree(), |source| {
            set_cgroup(source, "/a", 0, 2);
            set_cgroup(source, "/a/new", 0, 2);
            source.insert("proc/vmstat", "oom_kill 7\n");
        });

        assert_eq!(killed, ["/a/new"]);
    }

    /// The cgroups with an OOM event in a snapshot.
    fn killed_in(snapshot: &Snapshot) -> Vec<&str> {
        snapshot
            .events
            .iter()
            .filter_map(|event| match &event.kind {
                EventKind::OomKill { cgroup } => Some(cgroup.as_str()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_kill_that_lands_between_reading_a_parent_and_its_child_is_reported_once() {
        let mut source = tree();
        let mut sampler = Sampler::new(facts(), Options::default());
        sample(&mut sampler, &source, 0);

        // The parent and the system-wide count were read just before the
        // kill, the child just after it.
        set_cgroup(&mut source, "/a/b", 0, 1);
        let first = sample(&mut sampler, &source, 1).unwrap();
        // By the next reading the parent shows it too.
        set_cgroup(&mut source, "/a", 0, 1);
        source.insert("proc/vmstat", "oom_kill 6\n");
        let second = sample(&mut sampler, &source, 2).unwrap();
        // A later kill in the parent itself is still its own.
        set_cgroup(&mut source, "/a", 0, 2);
        source.insert("proc/vmstat", "oom_kill 7\n");
        let third = sample(&mut sampler, &source, 3).unwrap();

        assert_eq!(killed_in(&first), ["/a/b"]);
        assert_eq!(killed_in(&second), [""; 0]);
        assert_eq!(killed_in(&third), ["/a"]);
    }

    #[test]
    fn an_old_cgroup_first_read_after_a_partial_walk_reports_no_kill() {
        let mut source = host();
        set_cgroup(&mut source, "", 0, 0);
        set_cgroup(&mut source, "/a", 0, 0);
        // Killed long ago; not read at first, because the walk stops at two.
        set_cgroup(&mut source, "/b", 0, 4);
        source.insert("proc/vmstat", "oom_kill 4\n");
        let options = Options {
            max_cgroups: 2,
            ..Options::default()
        };
        let mut sampler = Sampler::new(facts(), options);
        sample(&mut sampler, &source, 0);

        // /a goes, which brings /b within the limit.
        for file in [
            "cpu.stat",
            "pids.current",
            "memory.current",
            "memory.max",
            "memory.events",
        ] {
            source.remove(&format!("sys/fs/cgroup/a/{file}"));
        }
        let snapshot = sample(&mut sampler, &source, 1).unwrap();

        let paths: Vec<&str> = snapshot.cgroups.iter().map(|c| c.path.as_str()).collect();
        assert_eq!(paths, ["/", "/b"]);
        assert_eq!(killed_in(&snapshot), [""; 0]);
    }

    #[test]
    fn a_kill_seen_only_in_a_grandchild_is_not_reported_again_higher_up() {
        let mut source = tree();
        set_cgroup(&mut source, "/a/b/c", 0, 0);
        let mut sampler = Sampler::new(facts(), Options::default());
        sample(&mut sampler, &source, 0);

        // Only the deepest cgroup shows the kill yet.
        set_cgroup(&mut source, "/a/b/c", 0, 1);
        let first = sample(&mut sampler, &source, 1).unwrap();
        // Then it and its parent go, and the survivors catch up.
        for cgroup in ["a/b/c", "a/b"] {
            for file in [
                "cpu.stat",
                "pids.current",
                "memory.current",
                "memory.max",
                "memory.events",
            ] {
                source.remove(&format!("sys/fs/cgroup/{cgroup}/{file}"));
            }
        }
        set_cgroup(&mut source, "/a", 0, 1);
        source.insert("proc/vmstat", "oom_kill 6\n");
        let second = sample(&mut sampler, &source, 2).unwrap();

        assert_eq!(killed_in(&first), ["/a/b/c"]);
        assert_eq!(killed_in(&second), [""; 0]);
    }

    #[test]
    fn a_debt_that_is_never_repaid_does_not_hide_a_later_kill() {
        // Counters that are not hierarchical: a kill in the child never
        // shows in the parent.
        let mut source = tree();
        let mut sampler = Sampler::new(facts(), Options::default());
        sample(&mut sampler, &source, 0);
        set_cgroup(&mut source, "/a/b", 0, 1);
        source.insert("proc/vmstat", "oom_kill 6\n");
        let first = sample(&mut sampler, &source, 1).unwrap();
        let second = sample(&mut sampler, &source, 2).unwrap();
        // A kill in the parent itself, two readings later.
        set_cgroup(&mut source, "/a", 0, 1);
        source.insert("proc/vmstat", "oom_kill 7\n");
        let third = sample(&mut sampler, &source, 3).unwrap();

        assert_eq!(killed_in(&first), ["/a/b"]);
        assert_eq!(killed_in(&second), [""; 0]);
        assert_eq!(killed_in(&third), ["/a"]);
    }

    #[test]
    fn huge_oom_counts_do_not_overflow() {
        let mut source = tree();
        set_cgroup(&mut source, "/a/c", 0, 0);
        let killed = oom_events(source, |source| {
            set_cgroup(source, "/a/b", 0, u64::MAX);
            set_cgroup(source, "/a/c", 0, u64::MAX);
        });

        assert_eq!(killed, ["/a/b", "/a/c"]);
    }

    /// A source in which one directory cannot be listed.
    struct Unlistable<'a> {
        inner: &'a MemSource,
        dir: &'a str,
    }

    impl Source for Unlistable<'_> {
        fn read(&self, path: &str) -> std::io::Result<Vec<u8>> {
            self.inner.read(path)
        }

        fn dirs(&self, path: &str) -> std::io::Result<Vec<String>> {
            if path == self.dir {
                return Err(std::io::ErrorKind::PermissionDenied.into());
            }
            self.inner.dirs(path)
        }
    }

    #[test]
    fn a_cgroup_whose_children_cannot_be_listed_makes_the_tree_incomplete() {
        let mut source = tree();
        set_cgroup(&mut source, "/a/b", 0, 3);
        let mut sampler = Sampler::new(facts(), Options::default());
        let at = |seconds| {
            (
                1_700_000_100_000 + seconds * 1000,
                Duration::from_secs(seconds),
            )
        };
        let unlistable = Unlistable {
            inner: &source,
            dir: "sys/fs/cgroup/a",
        };
        let (wall, mono) = at(0);
        sampler.sample(&unlistable, wall, mono).unwrap();
        let (wall, mono) = at(1);
        let partial = sampler.sample(&unlistable, wall, mono).unwrap().unwrap();
        // Listing works again: /a/b is read for the first time, with kills
        // that are old.
        let whole = sample(&mut sampler, &source, 2).unwrap();

        let reason = collector(&partial, "cgroup").reason.clone().unwrap();
        assert!(reason.starts_with("incomplete"), "{reason}");
        assert!(partial.cgroups.iter().all(|cgroup| cgroup.path != "/a/b"));
        assert!(whole.cgroups.iter().any(|cgroup| cgroup.path == "/a/b"));
        assert_eq!(killed_in(&whole), [""; 0]);
        assert_eq!(collector(&whole, "cgroup").reason, None);
    }

    #[test]
    fn command_lines_past_the_sample_budget_wait_for_the_next_sample() {
        let mut source = host();
        let options = Options {
            max_cmdline_bytes: CMDLINE_READ_BYTES,
            ..Options::default()
        };
        let mut sampler = Sampler::new(facts(), options);
        sample(&mut sampler, &source, 0);
        // Then three processes start. One has a command line that uses the
        // whole budget to read, though little of it is kept.
        let greedy = b"/usr/bin/greedy\0".repeat(4000);
        let greedy_named = |source: &mut MemSource, name| {
            set_process(
                source,
                Proc {
                    pid: 10,
                    name,
                    cmdline: &greedy,
                    ..Proc::default()
                },
            );
        };
        greedy_named(&mut source, "greedy");
        for pid in [11, 12] {
            set_process(
                &mut source,
                Proc {
                    pid,
                    cmdline: b"/usr/bin/sleep\0infinity\0",
                    ..Proc::default()
                },
            );
        }
        let lines = |snapshot: &Snapshot| -> Vec<Vec<String>> {
            snapshot
                .processes
                .iter()
                .filter(|process| process.pid >= 10)
                .map(|process| process.cmdline.clone())
                .collect()
        };
        let sleep = vec!["/usr/bin/sleep".to_owned(), "infinity".to_owned()];
        let unread = vec!["\u{2026}".to_owned()];

        // The first sample had budget for the greedy one only.
        let first = sample(&mut sampler, &source, 1).unwrap();
        // It renames itself before every sample, to be read again each
        // time. Those that had to wait are read before it.
        greedy_named(&mut source, "greedy2");
        let second = sample(&mut sampler, &source, 2).unwrap();
        greedy_named(&mut source, "greedy3");
        let third = sample(&mut sampler, &source, 3).unwrap();

        assert_eq!(lines(&first)[1..], [unread.clone(), unread]);
        let reason = collector(&first, "proc").reason.clone().unwrap();
        assert!(reason.starts_with("incomplete"), "{reason}");
        for later in [&second, &third] {
            assert_eq!(lines(later)[0][0], "/usr/bin/greedy");
            assert_eq!(lines(later)[1..], [sleep.clone(), sleep.clone()]);
            assert_eq!(collector(later, "proc").reason, None);
        }
    }

    #[test]
    fn a_known_command_line_is_kept_when_there_is_no_budget_to_read_it_again() {
        let mut source = host();
        let greedy = b"/usr/bin/greedy\0".repeat(4000);
        set_process(
            &mut source,
            Proc {
                pid: 20,
                cmdline: b"/usr/bin/sleep\0infinity\0",
                ..Proc::default()
            },
        );
        let options = Options {
            max_cmdline_bytes: CMDLINE_READ_BYTES,
            identity_refresh: 1,
            ..Options::default()
        };
        let mut sampler = Sampler::new(facts(), options);
        sample(&mut sampler, &source, 0);
        // A newcomer with a lower pid takes the whole budget from now on.
        set_process(
            &mut source,
            Proc {
                pid: 10,
                cmdline: &greedy,
                ..Proc::default()
            },
        );

        let snapshot = sample(&mut sampler, &source, 1).unwrap();

        let known = snapshot.processes.iter().find(|p| p.pid == 20).unwrap();
        assert_eq!(known.cmdline, ["/usr/bin/sleep", "infinity"]);
        // It is what was read earlier, and the snapshot says so.
        let reason = collector(&snapshot, "proc").reason.clone().unwrap();
        assert!(reason.starts_with("incomplete"), "{reason}");
    }

    #[test]
    fn a_process_that_became_another_program_is_not_shown_with_the_old_arguments() {
        let mut source = host();
        let greedy = b"/usr/bin/greedy\0".repeat(4000);
        let greedy_named = |source: &mut MemSource, name| {
            set_process(
                source,
                Proc {
                    pid: 10,
                    name,
                    cmdline: &greedy,
                    ..Proc::default()
                },
            );
        };
        set_process(
            &mut source,
            Proc {
                pid: 20,
                name: "bash",
                cmdline: b"bash\0-c\0launcher\0",
                ..Proc::default()
            },
        );
        let options = Options {
            // What one read of the greedy command line takes.
            max_cmdline_bytes: CMDLINE_READ_BYTES,
            ..Options::default()
        };
        let mut sampler = Sampler::new(facts(), options);
        // The launcher is read while it has the budget to itself.
        sample(&mut sampler, &source, 0);
        let shown = |snapshot: &Snapshot| {
            let process = snapshot.processes.iter().find(|p| p.pid == 20).unwrap();
            (process.name.clone(), process.cmdline.clone())
        };

        // The launcher execs the server, as a greedy process with a lower
        // pid starts. It uses the budget, and renames itself before each
        // sample to be read again.
        set_process(
            &mut source,
            Proc {
                pid: 20,
                name: "python",
                cmdline: b"python\0server.py\0",
                ..Proc::default()
            },
        );
        greedy_named(&mut source, "greedy1");
        let first = sample(&mut sampler, &source, 1).unwrap();
        greedy_named(&mut source, "greedy2");
        let second = sample(&mut sampler, &source, 2).unwrap();

        // Not read yet, and saying so, rather than the launcher's arguments.
        assert_eq!(
            shown(&first),
            ("python".into(), vec!["\u{2026}".to_owned()])
        );
        assert!(collector(&first, "proc").reason.is_some());
        // Read at the next sample, ahead of the greedy one.
        assert_eq!(
            shown(&second),
            (
                "python".into(),
                vec!["python".to_owned(), "server.py".to_owned()]
            )
        );
    }

    #[test]
    fn a_crowd_that_keeps_using_the_budget_does_not_starve_a_later_pid() {
        let mut source = host();
        let options = Options {
            // One read of a greedy command line a sample.
            max_cmdline_bytes: CMDLINE_READ_BYTES,
            ..Options::default()
        };
        let mut sampler = Sampler::new(facts(), options);
        sample(&mut sampler, &source, 0);
        let greedy = b"/usr/bin/greedy\0".repeat(4000);
        let crowd = |source: &mut MemSource, round: u64| {
            for pid in [10, 11, 12] {
                set_process(
                    source,
                    Proc {
                        pid,
                        name: &format!("greedy{round}"),
                        cmdline: &greedy,
                        ..Proc::default()
                    },
                );
            }
        };
        set_process(
            &mut source,
            Proc {
                pid: 50,
                cmdline: b"/usr/bin/sleep\0infinity\0",
                ..Proc::default()
            },
        );

        // Every member of the crowd renames itself before every sample, so
        // each of them always wants reading, and there are more of them
        // than the budget reads in a sample.
        let read_at = (1..=6).find(|round| {
            crowd(&mut source, *round);
            let snapshot = sample(&mut sampler, &source, *round).unwrap();
            let victim = snapshot.processes.iter().find(|p| p.pid == 50).unwrap();
            victim.cmdline == ["/usr/bin/sleep", "infinity"]
        });

        // It waits behind those that were waiting before it, and no more.
        assert_eq!(read_at, Some(3));
    }

    /// A source that notes the most directory names it was asked for.
    struct Asked {
        inner: MemSource,
        most: AtomicUsize,
    }

    impl Source for Asked {
        fn read(&self, path: &str) -> std::io::Result<Vec<u8>> {
            self.inner.read(path)
        }

        fn dirs(&self, path: &str) -> std::io::Result<Vec<String>> {
            self.most.store(usize::MAX, Ordering::Relaxed);
            self.inner.dirs(path)
        }

        fn dirs_up_to(&self, path: &str, limit: usize) -> std::io::Result<Vec<String>> {
            self.most.fetch_max(limit, Ordering::Relaxed);
            self.inner.dirs_up_to(path, limit)
        }
    }

    #[test]
    fn a_cgroup_with_any_number_of_children_is_listed_only_as_far_as_there_is_room() {
        let mut inner = host();
        set_cgroup(&mut inner, "", 0, 0);
        for child in 0..50 {
            set_cgroup(&mut inner, &format!("/wide/child{child:02}"), 0, 0);
        }
        set_cgroup(&mut inner, "/wide", 0, 0);
        let source = Asked {
            inner,
            most: AtomicUsize::new(0),
        };

        let (cgroups, _, cut) = walk_cgroups(&source, None, 10);

        assert!(cut);
        assert_eq!(cgroups.len(), 10);
        // One more than fits, to know that there was more.
        assert!(source.most.load(Ordering::Relaxed) <= 10, "asked for more");
    }

    #[test]
    fn processes_past_the_cap_are_left_out_and_the_snapshot_says_so() {
        let mut source = host();
        for pid in [10, 11, 12, 13, 14] {
            set_process(
                &mut source,
                Proc {
                    pid,
                    ..Proc::default()
                },
            );
        }
        let pids = |snapshot: &Snapshot| -> Vec<u32> {
            snapshot.processes.iter().map(|p| p.pid).collect()
        };
        let capped = Options {
            max_processes: 3,
            ..Options::default()
        };
        let mut sampler = Sampler::new(facts(), capped);
        sample(&mut sampler, &source, 0);
        let cut = sample(&mut sampler, &source, 1).unwrap();
        let mut sampler = Sampler::new(facts(), Options::default());
        sample(&mut sampler, &source, 0);
        let whole = sample(&mut sampler, &source, 1).unwrap();

        assert_eq!(pids(&cut), [10, 11, 12]);
        let reason = collector(&cut, "proc").reason.clone().unwrap();
        assert!(reason.starts_with("incomplete"), "{reason}");
        assert_eq!(pids(&whole), [10, 11, 12, 13, 14]);
        assert_eq!(collector(&whole, "proc").reason, None);
    }

    #[test]
    fn no_more_of_a_command_line_is_read_than_could_be_kept() {
        let mut source = host();
        // One argument longer than is read, and one that fits exactly.
        let long = [vec![b'a'; CMDLINE_READ_BYTES + 100], vec![0]].concat();
        let exact = [
            b"run\0".to_vec(),
            vec![b'b'; CMDLINE_READ_BYTES - 5],
            vec![0],
        ]
        .concat();
        assert_eq!(exact.len(), CMDLINE_READ_BYTES);
        for (pid, cmdline) in [(10, &long), (11, &exact)] {
            set_process(
                &mut source,
                Proc {
                    pid,
                    cmdline,
                    ..Proc::default()
                },
            );
        }
        let options = Options {
            // Room for both as far as they are read, and not a byte more.
            max_cmdline_bytes: 2 * CMDLINE_READ_BYTES + 1,
            ..Options::default()
        };
        let mut sampler = Sampler::new(facts(), options);
        sample(&mut sampler, &source, 0);
        set_process(
            &mut source,
            Proc {
                pid: 12,
                cmdline: b"/usr/bin/sleep\0infinity\0",
                ..Proc::default()
            },
        );

        let snapshot = sample(&mut sampler, &source, 1).unwrap();

        let line = |pid| {
            let process = snapshot.processes.iter().find(|p| p.pid == pid).unwrap();
            process.cmdline.clone()
        };
        // An argument the read stopped inside of is not shown in part: the
        // part might be the start of something that would have been masked.
        assert_eq!(line(10), ["\u{2026}"]);
        assert_eq!(line(11), ["run", "\u{2026}"]);
        // Each read was charged for what it read, so the third had budget.
        assert_eq!(line(12), ["/usr/bin/sleep", "infinity"]);
    }

    #[test]
    fn cgroup_names_of_a_crowd_are_read_within_a_budget_and_the_rest_wait_their_turn() {
        let mut source = host();
        let mut sampler = Sampler::new(facts(), Options::default());
        sample(&mut sampler, &source, 0);
        // More processes than the budget reads the cgroup names of in one
        // sample, each in a cgroup with a name as long as names get, and
        // after them one more in an ordinary cgroup.
        let long = "x".repeat(4000);
        let crowd = PROCESS_CGROUP_READ_BYTES / long.len() + 50;
        for pid in 100..100 + crowd as u32 {
            set_process(
                &mut source,
                Proc {
                    pid,
                    ..Proc::default()
                },
            );
            source.insert(&format!("proc/{pid}/cgroup"), format!("0::/{long}-{pid}\n"));
        }
        set_process(
            &mut source,
            Proc {
                pid: 50_000,
                ..Proc::default()
            },
        );
        let last = |snapshot: &Snapshot| {
            let process = snapshot.processes.iter().find(|p| p.pid == 50_000).unwrap();
            process.cgroup.clone()
        };

        let first = sample(&mut sampler, &source, 1).unwrap();
        let second = sample(&mut sampler, &source, 2).unwrap();

        // The budget was spent before its turn came, and the snapshot
        // says that something is missing.
        assert_eq!(last(&first), None);
        let reason = collector(&first, "proc").reason.clone().unwrap();
        assert!(reason.starts_with("incomplete"), "{reason}");
        // At the next sample it is read. The long names are what gives way
        // in a snapshot, not this one.
        assert_eq!(last(&second).as_deref(), Some("/user.slice/app.scope"));
    }

    #[test]
    fn a_read_is_charged_once_for_the_greater_of_what_it_took_and_what_is_kept() {
        let mut source = host();
        let options = Options {
            // "run" and an argument of 1,000 bytes take 1,005 bytes to
            // read and count 1,099 kept. Charged the greater, two leave
            // room for a third to be begun; charged both, one would leave
            // room for a second only.
            max_cmdline_bytes: 2300,
            identity_refresh: 1000,
            ..Options::default()
        };
        let mut sampler = Sampler::new(facts(), options);
        sample(&mut sampler, &source, 0);
        let cmdline = [b"run\0".to_vec(), vec![b'a'; 1000], vec![0]].concat();
        for pid in 10..15 {
            set_process(
                &mut source,
                Proc {
                    pid,
                    cmdline: &cmdline,
                    ..Proc::default()
                },
            );
        }
        // A line that was read starts with its program even after it has
        // been shortened to fit; one that waits is an ellipsis alone.
        let mut read = Vec::new();
        for second in 1..3 {
            let snapshot = sample(&mut sampler, &source, second).unwrap();
            let started =
                |process: &&Process| process.cmdline.first().is_some_and(|arg| arg == "run");
            read.push(snapshot.processes.iter().filter(started).count());
        }

        // Three in the first sample, and the two that waited in the next.
        assert_eq!(read, [3, 5]);
    }

    #[test]
    fn many_short_arguments_are_charged_for_what_they_take_to_hold() {
        let mut source = host();
        let options = Options {
            max_cmdline_bytes: 10_000,
            ..Options::default()
        };
        let mut sampler = Sampler::new(facts(), options);
        sample(&mut sampler, &source, 0);
        // Little to read (128 bytes each), a good deal to hold (64
        // arguments each).
        for pid in 10..42 {
            set_process(
                &mut source,
                Proc {
                    pid,
                    cmdline: &b"a\0".repeat(64),
                    ..Proc::default()
                },
            );
        }

        let snapshot = sample(&mut sampler, &source, 1).unwrap();

        // Read as bytes, all of them would have fit the budget, to be
        // held in full and only then cut down. Three fit, and the fourth
        // uses up what is left.
        let read = snapshot
            .processes
            .iter()
            .filter(|process| process.cmdline != ["\u{2026}"])
            .count();
        assert_eq!(read, 4);
        let reason = collector(&snapshot, "proc").reason.clone().unwrap();
        assert!(reason.starts_with("incomplete"), "{reason}");
    }

    #[test]
    fn a_snapshot_keeps_saying_so_while_remembered_command_lines_are_shortened() {
        let mut source = host();
        for pid in [10, 11, 12] {
            set_process(
                &mut source,
                Proc {
                    pid,
                    cmdline: b"/usr/bin/some-program\0--with\0--several\0--long\0--arguments\0",
                    ..Proc::default()
                },
            );
        }
        let options = Options {
            // Each line can be read, but the three do not fit together.
            // Shortened, they do, so from the second sample on nothing is
            // shortened anew: what says so is the memory of the first.
            max_cmdline_bytes: 600,
            identity_refresh: 1000,
            ..Options::default()
        };
        let mut sampler = Sampler::new(facts(), options);
        sample(&mut sampler, &source, 0);

        for second in 1..4 {
            let snapshot = sample(&mut sampler, &source, second).unwrap();
            let lines: Vec<&Vec<String>> = snapshot
                .processes
                .iter()
                .filter(|process| process.pid >= 10)
                .map(|process| &process.cmdline)
                .collect();
            assert!(
                lines.iter().any(|line| line.last().unwrap() == "\u{2026}"),
                "{lines:?}"
            );
            let reason = collector(&snapshot, "proc").reason.clone();
            assert!(reason.is_some(), "sample {second}");
        }
    }

    #[test]
    fn command_lines_that_do_not_fit_a_snapshot_are_shortened_longest_first() {
        let line = |args: &[&str]| args.iter().map(|arg| arg.to_string()).collect::<Vec<_>>();
        let mut short = line(&["ls", "-l"]);
        let mut medium = line(&["/usr/bin/python3", "-m", "http.server", "8000"]);
        let mut long = line(&["java", "-cp", &"x".repeat(200), "Main", "--verbose"]);
        let before = (short.clone(), medium.clone());

        // Everything fits: nothing changes.
        assert!(!fit_command_lines(
            vec![&mut short, &mut medium, &mut long],
            1000
        ));
        assert_eq!(long.len(), 5);

        // Not everything fits: the long one gives way, the others stay.
        assert!(fit_command_lines(
            vec![&mut short, &mut medium, &mut long],
            600
        ));
        assert_eq!((short.clone(), medium.clone()), before);
        assert_eq!(long, ["java", "-cp", "\u{2026}"]);
        let total: usize = [&short, &medium, &long]
            .iter()
            .map(|l| cmdline_bytes(l))
            .sum();
        assert!(total <= 600, "{total}");

        // Hardly anything fits: everyone keeps a mark at least.
        assert!(fit_command_lines(
            vec![&mut short, &mut medium, &mut long],
            10
        ));
        for line in [&short, &medium, &long] {
            assert_eq!(line.last().unwrap(), "\u{2026}");
        }
    }

    #[test]
    fn the_allowance_is_what_lets_the_small_stay_whole() {
        assert_eq!(allowance(vec![10, 20, 30], 60), None);
        assert_eq!(allowance(vec![10, 20, 300], 60), Some(30));
        assert_eq!(allowance(vec![100, 100, 100], 60), Some(20));
        assert_eq!(allowance(vec![5, 100, 100], 60), Some(27));
        assert_eq!(allowance(vec![usize::MAX, usize::MAX], 60), Some(30));
        assert_eq!(allowance(vec![], 0), None);
        assert_eq!(allowance(vec![1], 0), Some(0));
    }

    #[test]
    fn of_cgroup_names_that_do_not_fit_only_as_many_go_as_it_takes() {
        // All fit: none goes.
        assert_eq!(
            names_to_drop(vec![(2, 1), (101, 2), (0, 3)], 200),
            [0u32; 0]
        );
        // The long one goes and the short one stays.
        assert_eq!(names_to_drop(vec![(2, 1), (101, 2), (0, 3)], 50), [2]);
        // Of names as long as each other, as many stay as fit, and it is
        // the higher pids that go.
        let equal = vec![(40, 7), (40, 3), (40, 9), (40, 5)];
        assert_eq!(names_to_drop(equal.clone(), 100), [7, 9]);
        assert_eq!(names_to_drop(equal.clone(), 39), [3, 5, 7, 9]);
        // Names that fit exactly all stay, and with no room at all a
        // process without a cgroup still loses nothing.
        assert_eq!(names_to_drop(equal, 160), [0u32; 0]);
        assert_eq!(names_to_drop(vec![(0, 1), (5, 2)], 0), [2]);
    }

    #[test]
    fn a_large_machine_keeps_the_cgroup_names_that_fit_and_the_same_ones_each_time() {
        let mut source = host();
        let mut sampler = Sampler::new(facts(), Options::default());
        sample(&mut sampler, &source, 0);
        // More names than fit a snapshot, all as long as each other.
        let long = "x".repeat(4000);
        let size = long.len() + 6;
        let fit = MAX_PROCESS_CGROUP_BYTES / size;
        let crowd = fit + 150;
        for pid in 10_000..10_000 + crowd as u32 {
            set_process(
                &mut source,
                Proc {
                    pid,
                    ..Proc::default()
                },
            );
            source.insert(&format!("proc/{pid}/cgroup"), format!("0::/{long}{pid}\n"));
        }
        let named = |second: u64, sampler: &mut Sampler| -> Vec<u32> {
            let snapshot = sample(sampler, &source, second).unwrap();
            assert!(collector(&snapshot, "proc").reason.is_some());
            let named = snapshot.processes.iter().filter(|p| p.cgroup.is_some());
            named.map(|process| process.pid).collect()
        };

        // The first sample reads as many as its budget allows; from the
        // second, all have been read and those that fit are shown.
        named(1, &mut sampler);
        let second = named(2, &mut sampler);
        let later: Vec<Vec<u32>> = (3..16).map(|at| named(at, &mut sampler)).collect();

        // As many as fit, not none; the lowest pids; and the same ones at
        // every sample, also as names are read again in their turn.
        let lowest: Vec<u32> = (10_000..10_000 + fit as u32).collect();
        assert_eq!(second, lowest);
        assert!(later.iter().all(|pids| *pids == lowest));
    }

    #[test]
    fn as_many_processes_as_a_snapshot_holds_all_keep_cgroup_names_of_256_bytes() {
        let mut source = host();
        let mut sampler = Sampler::new(facts(), Options::default());
        let before = sample(&mut sampler, &source, 0).map_or(0, |s| s.processes.len());
        let before = before.max(sample(&mut sampler, &source, 1).unwrap().processes.len());
        // With those the machine already has, as many as the default limit.
        let crowd = (DEFAULT_MAX_PROCESSES - before) as u32;
        let long = "x".repeat(250);
        for pid in 10_000..10_000 + crowd {
            set_process(
                &mut source,
                Proc {
                    pid,
                    ..Proc::default()
                },
            );
            // 256 bytes with the slash and the five digits.
            source.insert(&format!("proc/{pid}/cgroup"), format!("0::/{long}{pid}\n"));
        }

        // Reading them takes a little more than one sample's budget.
        sample(&mut sampler, &source, 2);
        sample(&mut sampler, &source, 3);
        let snapshot = sample(&mut sampler, &source, 4).unwrap();

        assert_eq!(snapshot.processes.len(), DEFAULT_MAX_PROCESSES);
        let unnamed = snapshot.processes.iter().filter(|p| p.cgroup.is_none());
        assert_eq!(unnamed.count(), 0);
        let last = snapshot.processes.last().unwrap();
        assert_eq!(last.cgroup.as_ref().map(String::len), Some(256));
        assert_eq!(collector(&snapshot, "proc").reason, None);
    }

    #[test]
    fn a_process_waiting_for_its_cgroup_name_shows_the_one_it_had_if_it_is_the_same_process() {
        let mut source = host();
        let options = Options {
            // Everything is read again at every sample.
            identity_refresh: 1,
            ..Options::default()
        };
        let mut sampler = Sampler::new(facts(), options);
        for pid in [60_000, 60_001] {
            set_process(
                &mut source,
                Proc {
                    pid,
                    ..Proc::default()
                },
            );
            source.insert(&format!("proc/{pid}/cgroup"), "0::/before\n");
        }
        sample(&mut sampler, &source, 0);
        sample(&mut sampler, &source, 1);
        // A crowd with lower pids uses up the budget for reading names.
        // Meanwhile one process has moved to another cgroup, and the pid
        // of the other now belongs to a new process.
        let long = "x".repeat(4000);
        let crowd = PROCESS_CGROUP_READ_BYTES / long.len() + 50;
        for pid in 100..100 + crowd as u32 {
            set_process(
                &mut source,
                Proc {
                    pid,
                    ..Proc::default()
                },
            );
            source.insert(&format!("proc/{pid}/cgroup"), format!("0::/{long}{pid}\n"));
        }
        source.insert("proc/60000/cgroup", "0::/after\n");
        set_process(
            &mut source,
            Proc {
                pid: 60_001,
                start_ticks: 9_999_999,
                ..Proc::default()
            },
        );
        source.insert("proc/60001/cgroup", "0::/after\n");
        let shown = |snapshot: &Snapshot, pid: u32| {
            let process = snapshot.processes.iter().find(|p| p.pid == pid).unwrap();
            process.cgroup.clone()
        };

        let waiting = sample(&mut sampler, &source, 2).unwrap();
        let read = sample(&mut sampler, &source, 3).unwrap();

        // The name it had, said to be possibly out of date; and for the
        // new process no name, not its predecessor's.
        assert_eq!(shown(&waiting, 60_000).as_deref(), Some("/before"));
        assert_eq!(shown(&waiting, 60_001), None);
        assert!(collector(&waiting, "proc").reason.is_some());
        // Both were then at the head of the line.
        assert_eq!(shown(&read, 60_000).as_deref(), Some("/after"));
        assert_eq!(shown(&read, 60_001).as_deref(), Some("/after"));
    }

    #[test]
    fn a_cgroup_tree_with_too_much_path_text_is_cut() {
        let mut source = host();
        set_cgroup(&mut source, "", 0, 0);
        // 200 bytes a level, the kernel allows 255; 4 MiB is reached well
        // before the count limit.
        let name = "n".repeat(200);
        for index in 0..25_000 {
            set_cgroup(&mut source, &format!("/{name}{index}"), 0, 0);
        }
        let options = Options {
            max_cgroups: 100_000,
            ..Options::default()
        };
        let mut sampler = Sampler::new(facts(), options);
        sample(&mut sampler, &source, 0);

        let snapshot = sample(&mut sampler, &source, 1).unwrap();

        let bytes: usize = snapshot.cgroups.iter().map(|c| c.path.len()).sum();
        assert!(bytes <= MAX_CGROUP_PATH_BYTES, "{bytes}");
        assert!(snapshot.cgroups.len() > 10_000);
        let reason = collector(&snapshot, "cgroup").reason.clone().unwrap();
        assert!(reason.starts_with("incomplete"), "{reason}");
    }

    #[test]
    fn within_the_budget_the_process_list_is_complete() {
        let snapshot = after_one_second(host(), |_| {});

        assert_eq!(collector(&snapshot, "proc").reason, None);
    }

    #[test]
    fn a_kill_outside_every_cgroup_goes_to_the_root() {
        let killed = oom_events(tree(), |source| {
            source.insert("proc/vmstat", "oom_kill 6\n");
        });

        assert_eq!(killed, ["/"]);
    }

    #[test]
    fn kills_counted_before_the_first_comparison_are_not_events() {
        // No cgroups at the baseline, then a tree with old kills appears.
        let killed = oom_events(host(), |source| {
            set_cgroup(source, "", 0, 0);
            set_cgroup(source, "/a", 0, 4);
        });

        assert!(killed.is_empty());
    }

    /// Pressure events over consecutive readings of memory pressure, given
    /// in percent. The first value is the baseline.
    fn crossings(percent: &[f64]) -> Vec<Option<f64>> {
        let mut source = host();
        let mut sampler = Sampler::new(facts(), Options::default());
        let mut seen = Vec::new();
        for (second, value) in percent.iter().enumerate() {
            set_pressure(&mut source, "memory", *value);
            if let Some(snapshot) = sample(&mut sampler, &source, second as u64) {
                seen.push(match snapshot.events.as_slice() {
                    [] => None,
                    [
                        Event {
                            kind:
                                EventKind::PressureHigh {
                                    resource: Resource::Memory,
                                    cgroup: None,
                                    avg10,
                                },
                            ..
                        },
                    ] => Some(*avg10),
                    other => panic!("unexpected events {other:?}"),
                });
            }
        }
        seen
    }

    #[test]
    fn pressure_raises_an_event_when_it_crosses_the_threshold() {
        // The default threshold is 20%.
        assert_eq!(crossings(&[5.0, 30.0, 40.0]), [Some(0.3), None]);
        assert_eq!(crossings(&[5.0, 19.99, 20.0]), [None, Some(0.2)]);
    }

    #[test]
    fn pressure_already_high_at_the_first_reading_is_not_a_crossing() {
        assert_eq!(crossings(&[90.0, 95.0, 30.0]), [None, None]);
    }

    #[test]
    fn pressure_hovering_at_the_threshold_is_reported_once() {
        // It must fall below 15% (three quarters of 20%) to count again.
        assert_eq!(
            crossings(&[5.0, 20.0, 19.99, 20.01, 15.5, 25.0, 14.5, 20.0]),
            [Some(0.2), None, None, None, None, None, Some(0.2)]
        );
    }

    #[test]
    fn interrupt_pressure_with_only_a_full_line_is_kept() {
        let mut source = host();
        source.insert(
            "proc/pressure/irq",
            "full avg10=2.00 avg60=0.00 avg300=0.00 total=1\n",
        );

        let snapshot = after_one_second(source, |_| {});

        let irq = snapshot.pressure.unwrap().irq.unwrap();
        assert_eq!(irq.some, None);
        assert_eq!(irq.full.unwrap().avg10, 0.02);
    }

    #[test]
    fn unreadable_or_malformed_host_files_are_errors() {
        let mut missing = host();
        missing.remove("proc/stat");
        let error = Sampler::new(facts(), Options::default())
            .sample(&missing, 0, Duration::ZERO)
            .unwrap_err();
        assert!(matches!(&error, Error::Read { path, .. } if path == "proc/stat"));
        assert_eq!(
            error.to_string(),
            "cannot read /proc/stat: entity not found"
        );

        let mut garbled = host();
        garbled.insert("proc/meminfo", "not meminfo");
        let error = Sampler::new(facts(), Options::default())
            .sample(&garbled, 0, Duration::ZERO)
            .unwrap_err();
        assert!(matches!(&error, Error::Parse { path } if path == "proc/meminfo"));
    }

    #[test]
    fn an_empty_window_gives_no_rates_and_still_serializes() {
        let mut source = host();
        set_process(&mut source, Proc::default());
        set_cgroup(&mut source, "", 5, 0);
        let mut sampler = Sampler::new(facts(), Options::default());
        sample(&mut sampler, &source, 3);

        let snapshot = sample(&mut sampler, &source, 3).unwrap();

        assert_eq!(snapshot.interval_ms, 0);
        assert_eq!(snapshot.cpu.usage, 0.0);
        assert_eq!(snapshot.processes[0].cpu, None);
        assert_eq!(snapshot.cgroups[0].cpu, None);
        serde_json::to_string(&snapshot).unwrap();
    }

    #[test]
    fn a_cgroup_tree_deeper_than_the_limit_is_cut_off() {
        let mut source = host();
        let mut path = String::new();
        for _ in 0..MAX_CGROUP_DEPTH + 10 {
            set_cgroup(&mut source, &path, 0, 0);
            path.push_str("/d");
        }

        let snapshot = after_one_second(source, |_| {});

        // The root plus MAX_CGROUP_DEPTH levels below it.
        assert_eq!(snapshot.cgroups.len(), MAX_CGROUP_DEPTH + 1);
        let reason = collector(&snapshot, "cgroup").reason.clone().unwrap();
        assert!(reason.starts_with("incomplete"), "{reason}");
    }

    #[test]
    fn a_command_line_cut_by_the_read_limit_loses_its_last_argument() {
        let mut source = host();
        // The '@' that would mark the password is beyond what is read.
        let long = format!(
            "psql\0postgres://bob:{}@db.example/app\0",
            "p".repeat(MAX_FILE_BYTES)
        );
        set_process(
            &mut source,
            Proc {
                cmdline: long.as_bytes(),
                ..Proc::default()
            },
        );

        let snapshot = after_one_second(source, |_| {});

        assert_eq!(snapshot.processes[0].cmdline, ["psql", "\u{2026}"]);
    }
}
