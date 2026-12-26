// SPDX-License-Identifier: GPL-3.0-or-later
//! Versioned data model shared by every `tm` component.
//!
//! Everything a front end, the JSON output, the MCP tools and the history
//! store exchange is one of these types.
//!
//! # Conventions
//!
//! - Sizes are bytes. Cumulative time counters are microseconds (`_us`).
//!   Timestamps and the sampling interval are milliseconds (`_ms`);
//!   timestamps count from the Unix epoch, UTC.
//! - Ratios are fractions, not percentages. Host CPU usage is a fraction of
//!   all CPUs (`0.0..=1.0`). Per-process and per-cgroup CPU usage is a
//!   fraction of one CPU and can exceed `1.0`. Pressure averages are the
//!   share of time stalled (`0.0..=1.0`).
//! - Numbers are always finite. A NaN or an infinity is an error both when
//!   writing and when reading, because JSON cannot carry them. Collectors
//!   round ratios to four decimal places, which keeps them short and makes
//!   them survive a round trip through JSON text exactly.
//! - An `Option` field is `None`, and omitted from JSON, when its source does
//!   not exist on the host (see [`Capabilities`]), cannot be read with the
//!   collector's privileges, or is a rate with no earlier sample to compare
//!   against.
//! - Rates describe the window of [`Snapshot::interval_ms`]. A writer takes
//!   two samples before it emits its first snapshot.
//!
//! # Strings come from untrusted bytes
//!
//! Process names, command lines, cgroup paths and the hostname are chosen by
//! whatever runs on the host. The collector converts them to UTF-8 lossily
//! and clips them to [`limits`], but they may still hold control characters,
//! terminal escape sequences, bidirectional overrides or text aimed at a
//! language model. Consumers escape them before display and never treat them
//! as instructions.
//!
//! The same goes for every other string a sender controls: `arch`, collector
//! names and reasons, enum values this version does not know, and fields it
//! does not know.
//!
//! These types check shape, not content. They do not bound the length of
//! text or the range of numbers, and neither does the published JSON
//! Schema: a document that validates is well-formed, not safe. What they do
//! bound, and the schema with them, is how many items a list may hold (see
//! [`limits`]), so that a small document cannot make a reader build a huge
//! one. A reader of snapshots from another host must bound the rest itself,
//! and must not treat `hostname` as an identity: it is whatever the sender
//! says.
//!
//! # Compatibility
//!
//! Version 0 is unstable and may change in any way. From version 1 on,
//! changes within one [`SCHEMA_VERSION`] are additive only: readers ignore
//! fields they do not know, and every enum has an `Unknown` variant so that
//! a newer writer does not break an older reader. The published JSON Schema
//! accepts the same additions.
//!
//! Two limits follow from that design:
//!
//! - Reading into these types and writing back out drops what the reader did
//!   not know. A component that only relays data inside one trust boundary
//!   forwards the original JSON. One that passes data across a boundary (to
//!   a terminal, a model, another organisation) re-emits from the typed
//!   model instead, so that nothing it has not inspected gets through.
//! - The types need a self-describing format with named fields (JSON, CBOR,
//!   MessagePack). Positional formats such as postcard or bincode cannot
//!   represent omitted and flattened fields.

mod history;
pub mod protocol;
pub mod text;
pub mod when;

pub use history::{
    ByteStat, HistoryPoint, Resolution, Rollup, RollupCgroup, RollupPressure, RollupProcess,
    Series, SeriesPoint, Stat,
};

use schemars::{JsonSchema, Schema, json_schema};
use serde::{Deserialize, Deserializer, Serialize};

/// Size limits a writer applies to text that comes from the host. A reader of
/// data from another machine cannot assume the writer applied them.
///
/// The limits on how many items a list holds are of another kind: the types
/// here refuse to read a list that is longer, so that data from elsewhere
/// cannot make a reader build more than it was meant to hold.
pub mod limits {
    /// Processes in a snapshot.
    pub const MAX_PROCESSES: usize = 65_536;
    /// Cgroups in a snapshot.
    pub const MAX_CGROUPS: usize = 65_536;
    /// Events in a snapshot: one for each cgroup, and a few for the host.
    pub const MAX_SNAPSHOT_EVENTS: usize = MAX_CGROUPS + 64;
    /// Logical CPUs.
    pub const MAX_CPUS: usize = 8192;
    /// Collectors reported on.
    pub const MAX_COLLECTORS: usize = 64;
    /// Processes, and cgroups, in a rollup.
    pub const MAX_ROLLUP_ENTRIES: usize = 64;
    /// Process name. The kernel's own limit is 15 bytes.
    pub const MAX_NAME_CHARS: usize = 64;
    /// Cgroup path.
    pub const MAX_PATH_CHARS: usize = 4096;
    /// Command-line arguments kept per process. If there were more, one
    /// further argument, an ellipsis, marks the cut.
    pub const MAX_ARGS: usize = 64;
    /// One command-line argument.
    pub const MAX_ARG_CHARS: usize = 512;
    /// All arguments of one process together, in bytes as written in JSON
    /// (an escaped character counts for what its escape takes). Arguments
    /// past it are dropped, and an ellipsis marks the cut.
    pub const MAX_CMDLINE_BYTES: usize = 4096;
    /// Hostname, kernel release and distribution name.
    pub const MAX_HOST_TEXT_CHARS: usize = 256;
    /// Most protocol versions a client may name in `hello`.
    pub const MAX_VERSIONS: usize = 16;
    /// Most host samples in one answer to `live.host`.
    pub const MAX_HOST_SAMPLES: usize = 1024;
    /// Most events in one answer to `history.events`.
    pub const MAX_HISTORY_EVENTS: usize = 262_144;
    /// Most points in one answer to `history.series`.
    pub const MAX_SERIES_POINTS: usize = 2048;
}

/// Major version of the data model. Bumped only for breaking changes.
/// Version 0 is unstable and may change without notice.
pub const SCHEMA_VERSION: u32 = 0;

/// The state of one host at one moment.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Snapshot {
    pub schema_version: u32,
    pub taken_at_ms: u64,
    /// Length of the window that rates and `events` cover: the time since
    /// the writer's previous sample.
    pub interval_ms: u64,
    pub host: HostInfo,
    pub capabilities: Capabilities,
    pub cpu: CpuStat,
    pub memory: MemStat,
    /// System-wide pressure stall information.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pressure: Option<Pressure>,
    /// At most 65,536; a longer list is refused when read.
    #[serde(default, deserialize_with = "bounded::processes")]
    #[schemars(length(max = limits::MAX_PROCESSES))]
    pub processes: Vec<Process>,
    /// At most 65,536; a longer list is refused when read.
    #[serde(default, deserialize_with = "bounded::cgroups")]
    #[schemars(length(max = limits::MAX_CGROUPS))]
    pub cgroups: Vec<Cgroup>,
    /// Discrete events observed during the window.
    #[serde(default, deserialize_with = "bounded::events")]
    #[schemars(length(max = limits::MAX_SNAPSHOT_EVENTS))]
    pub events: Vec<Event>,
}

/// The host's own figures at one moment, without its processes and
/// cgroups: what the fast tier of a live collector samples, every second
/// by default, between full [`Snapshot`]s. Not kept in history.
///
/// It has a window of its own: rates in it describe the
/// [`HostSample::interval_ms`] since the writer's previous host sample,
/// not since its previous snapshot.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct HostSample {
    pub schema_version: u32,
    pub taken_at_ms: u64,
    /// Length of the window that the CPU figures cover: the time since
    /// the writer's previous host sample.
    pub interval_ms: u64,
    pub cpu: CpuStat,
    pub memory: MemStat,
    /// System-wide pressure stall information.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pressure: Option<Pressure>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HostInfo {
    pub hostname: String,
    /// Kernel release, as in `uname -r`.
    pub kernel: String,
    /// Distribution name and version, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub os: Option<String>,
    /// Machine architecture, as in `uname -m`.
    pub arch: String,
    /// Number of online logical CPUs.
    pub cpus: u32,
    pub boot_time_ms: u64,
}

/// What this collector can see. Front ends hide what is unavailable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Capabilities {
    pub mode: Mode,
    #[serde(deserialize_with = "bounded::collectors")]
    #[schemars(length(max = limits::MAX_COLLECTORS))]
    pub collectors: Vec<CollectorStatus>,
}

/// Privilege mode the collector runs in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(transform = open_string_enum)]
pub enum Mode {
    /// Runs as the calling user; full detail only for that user's processes.
    User,
    /// Runs as a system service with whole-machine visibility.
    System,
    #[serde(other)]
    Unknown,
}

from_name!(Mode {
    "user" => Mode::User,
    "system" => Mode::System,
});

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CollectorStatus {
    /// Collector name, e.g. `proc`, `cgroup`, `systemd`, `gpu`.
    pub name: String,
    pub available: bool,
    /// Why the collector is unavailable, or what is missing from what it
    /// collected, for display.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct CpuStat {
    /// Fraction of all CPUs doing work. Idle time and time waiting for I/O
    /// do not count; interrupt handling and time stolen by a hypervisor do.
    #[serde(serialize_with = "finite::required", deserialize_with = "finite::read")]
    pub usage: f64,
    /// The same fraction for each online logical CPU.
    #[serde(default, deserialize_with = "bounded::cpus")]
    #[schemars(length(max = limits::MAX_CPUS))]
    pub per_cpu: Vec<CpuCore>,
    #[serde(serialize_with = "finite::required", deserialize_with = "finite::read")]
    pub load1: f64,
    #[serde(serialize_with = "finite::required", deserialize_with = "finite::read")]
    pub load5: f64,
    #[serde(serialize_with = "finite::required", deserialize_with = "finite::read")]
    pub load15: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct CpuCore {
    /// The kernel's CPU number. Offline CPUs are absent, so ids can have
    /// gaps.
    pub id: u32,
    /// `0.0` for a CPU that came online during the window.
    #[serde(serialize_with = "finite::required", deserialize_with = "finite::read")]
    pub usage: f64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct MemStat {
    pub total: u64,
    /// Memory available for new work without swapping (`MemAvailable`).
    pub available: u64,
    pub free: u64,
    pub buffers: u64,
    pub cached: u64,
    pub swap_total: u64,
    pub swap_free: u64,
}

/// Pressure stall information for one scope (the system or one cgroup).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Pressure {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpu: Option<PsiResource>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory: Option<PsiResource>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub io: Option<PsiResource>,
    /// Interrupt handling. The kernel reports only `full` for it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub irq: Option<PsiResource>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PsiResource {
    /// At least one task was stalled.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub some: Option<PsiLine>,
    /// All non-idle tasks were stalled at once.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub full: Option<PsiLine>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PsiLine {
    /// Share of the last 10 seconds spent stalled.
    #[serde(serialize_with = "finite::required", deserialize_with = "finite::read")]
    pub avg10: f64,
    #[serde(serialize_with = "finite::required", deserialize_with = "finite::read")]
    pub avg60: f64,
    #[serde(serialize_with = "finite::required", deserialize_with = "finite::read")]
    pub avg300: f64,
    /// Total stall time: since boot for the system, since the cgroup was
    /// created for a cgroup.
    pub total_us: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Process {
    pub pid: u32,
    pub ppid: u32,
    /// Effective user id.
    pub uid: u32,
    /// Effective group id.
    pub gid: u32,
    /// Short name (`comm`), at most 15 bytes on Linux.
    pub name: String,
    /// Command line. Secret-looking arguments are masked when
    /// `cmdline_redacted` is set. Empty for kernel threads and when the
    /// command line cannot be read.
    #[serde(default, deserialize_with = "bounded::args")]
    #[schemars(length(max = limits::MAX_ARGS + 1))]
    pub cmdline: Vec<String>,
    /// True when the writer applied redaction to `cmdline` (whether or not
    /// anything matched). This is the writer's claim, and its rules may be
    /// weaker than the reader's: anything that stores or forwards data it did
    /// not collect itself applies its own redaction regardless.
    #[serde(default)]
    pub cmdline_redacted: bool,
    pub state: ProcState,
    /// Derived from the boot time, so it shifts if the wall clock is
    /// stepped. Use `start_ticks` to tell processes apart.
    pub start_time_ms: u64,
    /// Start time in clock ticks since boot, exactly as the kernel reports
    /// it. Together with `pid` it identifies a process for as long as the
    /// host stays up.
    pub start_ticks: u64,
    pub threads: u32,
    /// CPU in use, as a fraction of one CPU. Absent the first time a
    /// process is seen.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        serialize_with = "finite::optional",
        deserialize_with = "finite::read_optional"
    )]
    pub cpu: Option<f64>,
    /// Total user and system CPU time consumed since the process started.
    pub cpu_time_us: u64,
    /// Resident set size, from `/proc/<pid>/stat`. The kernel keeps that
    /// counter approximately, so it can differ from the exact `VmRSS` by a
    /// megabyte or so.
    pub rss: u64,
    /// Path of the process's cgroup (v2), relative to the cgroup root.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cgroup: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub io: Option<ProcIo>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(transform = open_string_enum)]
pub enum ProcState {
    Running,
    Sleeping,
    /// Uninterruptible sleep, usually waiting on I/O.
    DiskSleep,
    Idle,
    Stopped,
    TracingStop,
    Zombie,
    Dead,
    #[serde(other)]
    Unknown,
}

from_name!(ProcState {
    "running" => ProcState::Running,
    "sleeping" => ProcState::Sleeping,
    "disk_sleep" => ProcState::DiskSleep,
    "idle" => ProcState::Idle,
    "stopped" => ProcState::Stopped,
    "tracing_stop" => ProcState::TracingStop,
    "zombie" => ProcState::Zombie,
    "dead" => ProcState::Dead,
});

/// Storage I/O of one process (what actually reached the block layer).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProcIo {
    /// Bytes read since the process started.
    pub read_bytes: u64,
    /// Bytes written since the process started.
    pub write_bytes: u64,
    /// Current read rate. Absent the first time a process is seen.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub read_bytes_per_s: Option<u64>,
    /// Current write rate. Absent the first time a process is seen.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub write_bytes_per_s: Option<u64>,
}

/// One cgroup v2 node.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Cgroup {
    /// Path relative to the cgroup root; the root itself is `/`.
    pub path: String,
    /// Tasks (processes and threads) in this cgroup and its descendants,
    /// from `pids.current`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pids: Option<u32>,
    /// CPU in use by this cgroup and its descendants, as a fraction of one
    /// CPU. Absent the first time a cgroup is seen.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        serialize_with = "finite::optional",
        deserialize_with = "finite::read_optional"
    )]
    pub cpu: Option<f64>,
    /// Total CPU time consumed (`usage_usec` in `cpu.stat`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpu_usage_us: Option<u64>,
    /// Memory charged to this cgroup and its descendants.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_current: Option<u64>,
    /// Hard memory limit, when one is set.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_max: Option<u64>,
    /// True when the kernel reports no memory limit (`max`). With this false
    /// and `memory_max` absent, the limit is unknown.
    #[serde(default)]
    pub memory_unlimited: bool,
    /// OOM kills in this cgroup and its descendants since it was created
    /// (`oom_kill` in `memory.events`). For the root cgroup, kills on the
    /// whole system since boot.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub oom_kills: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pressure: Option<Pressure>,
}

/// Something that happened at a point in time.
#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
pub struct Event {
    pub at_ms: u64,
    #[serde(flatten)]
    pub kind: EventKind,
}

#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[schemars(transform = open_tagged_enum)]
pub enum EventKind {
    /// The kernel OOM killer acted in this cgroup, or in a cgroup below it
    /// that no longer exists. The root (`/`) also stands for kills that no
    /// cgroup limit caused.
    OomKill { cgroup: String },
    /// Pressure on a resource crossed the configured threshold.
    PressureHigh {
        resource: Resource,
        /// Cgroup path, or absent for the whole system.
        #[serde(skip_serializing_if = "Option::is_none")]
        cgroup: Option<String>,
        #[serde(serialize_with = "finite::required")]
        avg10: f64,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(transform = open_string_enum)]
pub enum Resource {
    Cpu,
    Memory,
    Io,
    Irq,
    #[serde(other)]
    Unknown,
}

from_name!(Resource {
    "cpu" => Resource::Cpu,
    "memory" => Resource::Memory,
    "io" => Resource::Io,
    "irq" => Resource::Irq,
});

/// Lists that are read only up to a length (see [`limits`]).
pub(crate) mod bounded {
    use std::fmt;
    use std::marker::PhantomData;

    use serde::de::{Deserialize, Deserializer, Error, SeqAccess, Visitor};

    use crate::limits;

    struct Bounded<T> {
        most: usize,
        what: &'static str,
        item: PhantomData<T>,
    }

    impl<'de, T: Deserialize<'de>> Visitor<'de> for Bounded<T> {
        type Value = Vec<T>;

        fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
            write!(formatter, "a list of at most {} {}", self.most, self.what)
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut list: A) -> Result<Vec<T>, A::Error> {
            // Grown as items arrive: the length a sender announces is not
            // a reason to set memory aside.
            let mut items = Vec::new();
            while let Some(item) = list.next_element()? {
                if items.len() >= self.most {
                    return Err(A::Error::custom(format_args!(
                        "more than {} {}",
                        self.most, self.what
                    )));
                }
                items.push(item);
            }
            Ok(items)
        }
    }

    fn read<'de, D, T>(deserializer: D, most: usize, what: &'static str) -> Result<Vec<T>, D::Error>
    where
        D: Deserializer<'de>,
        T: Deserialize<'de>,
    {
        deserializer.deserialize_seq(Bounded {
            most,
            what,
            item: PhantomData,
        })
    }

    macro_rules! lists {
        ($($name:ident: $most:expr, $what:literal;)*) => {$(
            pub fn $name<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
            where
                D: Deserializer<'de>,
                T: Deserialize<'de>,
            {
                read(deserializer, $most, $what)
            }
        )*};
    }

    lists! {
        processes: limits::MAX_PROCESSES, "processes";
        cgroups: limits::MAX_CGROUPS, "cgroups";
        events: limits::MAX_SNAPSHOT_EVENTS, "events";
        collectors: limits::MAX_COLLECTORS, "collectors";
        cpus: limits::MAX_CPUS, "CPUs";
        // One more than is kept: the mark that some were dropped.
        args: limits::MAX_ARGS + 1, "arguments";
        rollup_entries: limits::MAX_ROLLUP_ENTRIES, "entries";
        versions: limits::MAX_VERSIONS, "versions";
        host_samples: limits::MAX_HOST_SAMPLES, "host samples";
        history_events: limits::MAX_HISTORY_EVENTS, "recorded events";
        series_points: limits::MAX_SERIES_POINTS, "points";
    }
}

/// A field of an event as it came: only text and numbers are kept, since
/// no field known here is anything else.
enum Field {
    Text(String),
    Whole(u64),
    Number(f64),
    Null,
    Other,
}

impl<'de> Deserialize<'de> for Field {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::{IgnoredAny, MapAccess, SeqAccess, Visitor};
        struct FieldVisitor;
        impl<'de> Visitor<'de> for FieldVisitor {
            type Value = Field;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a value")
            }
            fn visit_bool<E>(self, _: bool) -> Result<Field, E> {
                Ok(Field::Other)
            }
            fn visit_u64<E>(self, value: u64) -> Result<Field, E> {
                Ok(Field::Whole(value))
            }
            fn visit_i64<E>(self, value: i64) -> Result<Field, E> {
                Ok(Field::Number(value as f64))
            }
            fn visit_f64<E>(self, value: f64) -> Result<Field, E> {
                Ok(Field::Number(value))
            }
            fn visit_str<E>(self, value: &str) -> Result<Field, E> {
                Ok(Field::Text(value.to_owned()))
            }
            fn visit_unit<E>(self) -> Result<Field, E> {
                Ok(Field::Null)
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut list: A) -> Result<Field, A::Error> {
                while list.next_element::<IgnoredAny>()?.is_some() {}
                Ok(Field::Other)
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Field, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(Field::Other)
            }
        }
        deserializer.deserialize_any(FieldVisitor)
    }
}

/// Reads an event by hand instead of through serde's flattened, internally
/// tagged machinery. That machinery accepts a number as the kind (a variant
/// index, which the JSON Schema rejects and which would change meaning when
/// a variant is added) and buffers the whole event several times over. Here
/// nothing is kept of a field that is not known, however large it is.
impl<'de> Deserialize<'de> for Event {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::{Error, IgnoredAny, MapAccess, Visitor};

        #[derive(Deserialize)]
        #[serde(field_identifier, rename_all = "snake_case")]
        enum Name {
            AtMs,
            Kind,
            Cgroup,
            Resource,
            Avg10,
            #[serde(other)]
            Other,
        }

        struct EventVisitor;
        impl<'de> Visitor<'de> for EventVisitor {
            type Value = Event;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("an event")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Event, A::Error> {
                let (mut at_ms, mut kind) = (None, None);
                let (mut cgroup, mut resource, mut avg10) = (None, None, None);
                while let Some(name) = map.next_key::<Name>()? {
                    let field = match name {
                        Name::AtMs => &mut at_ms,
                        Name::Kind => &mut kind,
                        Name::Cgroup => &mut cgroup,
                        Name::Resource => &mut resource,
                        Name::Avg10 => &mut avg10,
                        Name::Other => {
                            map.next_value::<IgnoredAny>()?;
                            continue;
                        }
                    };
                    *field = Some(map.next_value::<Field>()?);
                }
                // The fields of a kind are looked at only for that kind: a
                // later one may use the same names for something else.
                let wrong = |name: &str| A::Error::custom(format_args!("event `{name}` is wrong"));
                let at_ms = match at_ms {
                    Some(Field::Whole(at_ms)) => at_ms,
                    Some(_) => return Err(wrong("at_ms")),
                    None => return Err(A::Error::missing_field("at_ms")),
                };
                let kind = match kind {
                    Some(Field::Text(kind)) => kind,
                    Some(_) => return Err(A::Error::custom("event `kind` must be a string")),
                    None => return Err(A::Error::missing_field("kind")),
                };
                let kind = match kind.as_str() {
                    "oom_kill" => EventKind::OomKill {
                        cgroup: match cgroup {
                            Some(Field::Text(cgroup)) => cgroup,
                            Some(_) => return Err(wrong("cgroup")),
                            None => return Err(A::Error::missing_field("cgroup")),
                        },
                    },
                    "pressure_high" => EventKind::PressureHigh {
                        resource: match resource {
                            Some(Field::Text(name)) => Resource::named(&name),
                            Some(_) => return Err(wrong("resource")),
                            None => return Err(A::Error::missing_field("resource")),
                        },
                        cgroup: match cgroup {
                            Some(Field::Text(cgroup)) => Some(cgroup),
                            Some(Field::Null) | None => None,
                            Some(_) => return Err(wrong("cgroup")),
                        },
                        avg10: match avg10 {
                            Some(Field::Number(share)) if share.is_finite() => share,
                            Some(Field::Whole(share)) => share as f64,
                            Some(_) => return Err(wrong("avg10")),
                            None => return Err(A::Error::missing_field("avg10")),
                        },
                    },
                    _ => EventKind::Unknown,
                };
                Ok(Event { at_ms, kind })
            }
        }
        deserializer.deserialize_map(EventVisitor)
    }
}

/// The JSON Schema of [`Snapshot`], pretty-printed.
pub fn json_schema_string() -> String {
    let schema = schemars::schema_for!(Snapshot);
    serde_json::to_string_pretty(&schema).expect("a JSON Schema always serializes")
}

/// The JSON Schema of [`HistoryPoint`], which is what a question about the
/// past is answered with, pretty-printed. It contains those of [`Snapshot`]
/// and [`Rollup`].
pub fn history_schema_string() -> String {
    let schema = schemars::schema_for!(HistoryPoint);
    serde_json::to_string_pretty(&schema).expect("a JSON Schema always serializes")
}

/// Rounds a ratio to four decimal places (0.01%), as the conventions of
/// this model require of writers.
pub fn round_ratio(value: f64) -> f64 {
    (value * 1e4).round() / 1e4
}

/// Readers and writers that refuse numbers JSON cannot carry. `serde_json`
/// would write them as `null`, which no reader of these types accepts, and
/// other encodings would carry them into a snapshot that then cannot be
/// written as JSON.
pub(crate) mod finite {
    use serde::de::Error as _;
    use serde::ser::Error as _;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    const NOT_FINITE: &str = "number is not finite";

    struct Finite(f64);

    impl Serialize for Finite {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            required(&self.0, serializer)
        }
    }

    pub fn required<S: Serializer>(value: &f64, serializer: S) -> Result<S::Ok, S::Error> {
        if value.is_finite() {
            serializer.serialize_f64(*value)
        } else {
            Err(S::Error::custom(NOT_FINITE))
        }
    }

    pub fn optional<S: Serializer>(value: &Option<f64>, serializer: S) -> Result<S::Ok, S::Error> {
        match value {
            Some(value) => serializer.serialize_some(&Finite(*value)),
            None => serializer.serialize_none(),
        }
    }

    pub fn read<'de, D: Deserializer<'de>>(deserializer: D) -> Result<f64, D::Error> {
        let value = f64::deserialize(deserializer)?;
        if value.is_finite() {
            Ok(value)
        } else {
            Err(D::Error::custom(NOT_FINITE))
        }
    }

    pub fn read_optional<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<f64>, D::Error> {
        match Option::<f64>::deserialize(deserializer)? {
            Some(value) if !value.is_finite() => Err(D::Error::custom(NOT_FINITE)),
            value => Ok(value),
        }
    }
}

/// Implements `Deserialize` for a string enum so that it reads only from a
/// string. The derived reader would also take a number (a variant index)
/// or a map, which the JSON Schema rejects. A name that is not listed reads
/// as `Unknown`.
macro_rules! from_name {
    ($type:ident { $($name:literal => $variant:expr),+ $(,)? }) => {
        impl $type {
            pub(crate) fn named(name: &str) -> Self {
                match name {
                    $($name => $variant,)+
                    _ => $type::Unknown,
                }
            }
        }

        impl<'de> Deserialize<'de> for $type {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                String::deserialize(deserializer).map(|name| Self::named(&name))
            }
        }
    };
}
pub(crate) use from_name;

/// Lets the schema of a string enum accept values added later, as the serde
/// reader does through its `Unknown` variant.
pub(crate) fn open_string_enum(schema: &mut Schema) {
    let known = schema.clone();
    *schema = json_schema!({ "anyOf": [known, { "type": "string" }] });
}

/// Lets the schema of an enum tagged by `kind` accept kinds added later.
/// Known kinds must still match their own variant.
fn open_tagged_enum(schema: &mut Schema) {
    let Some(variants) = schema
        .ensure_object()
        .get_mut("oneOf")
        .and_then(|variants| variants.as_array_mut())
    else {
        return;
    };
    let known: Vec<serde_json::Value> = variants
        .iter()
        .filter_map(|variant| variant.pointer("/properties/kind/const").cloned())
        .collect();
    variants.push(serde_json::json!({
        "type": "object",
        "properties": { "kind": { "type": "string", "not": { "enum": known } } },
        "required": ["kind"],
    }));
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    /// A snapshot with every optional value present.
    fn full() -> Snapshot {
        let line = PsiLine {
            avg10: 0.1,
            avg60: 0.125,
            avg300: 0.0,
            total_us: 67_146_790,
        };
        let pressure = Pressure {
            cpu: Some(PsiResource {
                some: Some(line.clone()),
                full: Some(line.clone()),
            }),
            memory: Some(PsiResource::default()),
            io: Some(PsiResource {
                some: Some(line.clone()),
                full: None,
            }),
            irq: Some(PsiResource {
                some: None,
                full: Some(line),
            }),
        };
        Snapshot {
            schema_version: SCHEMA_VERSION,
            taken_at_ms: 1_795_000_000_000,
            interval_ms: 5000,
            host: HostInfo {
                hostname: "example".into(),
                kernel: "7.0.0".into(),
                os: Some("Example Linux 1".into()),
                arch: "x86_64".into(),
                cpus: 2,
                boot_time_ms: 1_794_000_000_000,
            },
            capabilities: Capabilities {
                mode: Mode::User,
                collectors: vec![
                    CollectorStatus {
                        name: "proc".into(),
                        available: true,
                        reason: None,
                    },
                    CollectorStatus {
                        name: "systemd".into(),
                        available: false,
                        reason: Some("no systemd on this host".into()),
                    },
                ],
            },
            cpu: CpuStat {
                usage: 0.1,
                per_cpu: vec![
                    CpuCore { id: 0, usage: 0.15 },
                    CpuCore { id: 2, usage: 0.05 },
                ],
                load1: 1.31,
                load5: 1.0,
                load15: 0.5,
            },
            memory: MemStat {
                total: 8 << 30,
                available: 4 << 30,
                free: 1 << 30,
                buffers: 1 << 20,
                cached: 2 << 30,
                swap_total: 0,
                swap_free: 0,
            },
            pressure: Some(pressure.clone()),
            processes: vec![Process {
                pid: 4242,
                ppid: 1,
                uid: 1000,
                gid: 1000,
                name: "example".into(),
                cmdline: vec!["example".into(), "--token=***".into()],
                cmdline_redacted: true,
                state: ProcState::Running,
                start_time_ms: 1_794_500_000_000,
                start_ticks: 50_000_000,
                threads: 4,
                cpu: Some(1.5),
                cpu_time_us: 90_000_000,
                rss: 64 << 20,
                cgroup: Some("/user.slice/app-example.scope".into()),
                io: Some(ProcIo {
                    read_bytes: 4096,
                    write_bytes: 8192,
                    read_bytes_per_s: Some(0),
                    write_bytes_per_s: Some(512),
                }),
            }],
            cgroups: vec![Cgroup {
                path: "/user.slice".into(),
                pids: Some(12),
                cpu: Some(1.5),
                cpu_usage_us: Some(1_000_000),
                memory_current: Some(512 << 20),
                memory_max: Some(1 << 30),
                memory_unlimited: false,
                oom_kills: Some(1),
                pressure: Some(pressure),
            }],
            events: vec![
                Event {
                    at_ms: 1_794_999_999_000,
                    kind: EventKind::OomKill {
                        cgroup: "/user.slice".into(),
                    },
                },
                Event {
                    at_ms: 1_794_999_999_500,
                    kind: EventKind::PressureHigh {
                        resource: Resource::Cpu,
                        cgroup: Some("/user.slice".into()),
                        avg10: 0.25,
                    },
                },
            ],
        }
    }

    /// The same snapshot with every optional value absent.
    fn bare() -> Snapshot {
        let mut snapshot = full();
        snapshot.host.os = None;
        snapshot.pressure = None;
        snapshot.capabilities.collectors[1].reason = None;
        let process = &mut snapshot.processes[0];
        process.cpu = None;
        process.cgroup = None;
        process.io = None;
        snapshot.cgroups[0] = Cgroup {
            path: "/user.slice".into(),
            ..Cgroup::default()
        };
        snapshot.events[1].kind = EventKind::PressureHigh {
            resource: Resource::Cpu,
            cgroup: None,
            avg10: 0.25,
        };
        snapshot
    }

    /// What a newer writer of the same major version might send: extra
    /// fields and enum values this reader has never heard of.
    fn from_newer_writer() -> Value {
        let mut json = serde_json::to_value(full()).unwrap();
        json["added_later"] = json!({"x": 1});
        json["capabilities"]["mode"] = "container".into();
        json["processes"][0]["added_later"] = 7.into();
        json["processes"][0]["state"] = "parked".into();
        json["events"][0] = json!({"at_ms": 5, "kind": "unit_failed", "unit": "example.service"});
        json["events"][1]["resource"] = "gpu".into();
        json
    }

    /// A deserializer holding one number, including the ones JSON text
    /// cannot spell.
    struct Number(f64);

    impl<'de> Deserializer<'de> for Number {
        type Error = serde::de::value::Error;

        fn deserialize_any<V: serde::de::Visitor<'de>>(
            self,
            visitor: V,
        ) -> Result<V::Value, Self::Error> {
            visitor.visit_f64(self.0)
        }

        fn deserialize_option<V: serde::de::Visitor<'de>>(
            self,
            visitor: V,
        ) -> Result<V::Value, Self::Error> {
            visitor.visit_some(self)
        }

        serde::forward_to_deserialize_any! {
            bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
            bytes byte_buf unit unit_struct newtype_struct seq tuple
            tuple_struct map struct enum identifier ignored_any
        }
    }

    fn schema() -> jsonschema::Validator {
        let schema: Value = serde_json::from_str(&json_schema_string()).unwrap();
        jsonschema::validator_for(&schema).unwrap()
    }

    fn rollup() -> Rollup {
        let stat = |min, avg, max| Stat { min, avg, max };
        Rollup {
            schema_version: SCHEMA_VERSION,
            start_ms: 1_700_000_040_000,
            end_ms: 1_700_000_100_000,
            samples: 12,
            cpu_usage: stat(0.01, 0.1234, 0.9),
            load1: stat(0.0, 1.5, 3.25),
            memory_available: ByteStat {
                min: 1 << 30,
                avg: 2 << 30,
                max: 3 << 30,
            },
            swap_used: ByteStat {
                min: 0,
                avg: 0,
                max: 0,
            },
            pressure: RollupPressure {
                cpu: Some(stat(0.0, 0.02, 0.3)),
                memory: None,
                io: Some(stat(0.0, 0.0, 0.0)),
                irq: None,
            },
            processes: vec![RollupProcess {
                pid: 4242,
                start_ticks: 987_654,
                uid: 1000,
                name: "worker".into(),
                cmdline: vec!["worker".into(), "--token=***".into()],
                cgroup: Some("/user.slice/app.scope".into()),
                samples: 11,
                cpu_avg: 0.5,
                cpu_max: 1.75,
                rss_max: 123_456_789,
            }],
            cgroups: vec![RollupCgroup {
                path: "/user.slice".into(),
                cpu_avg: 0.6,
                cpu_max: 2.0,
                memory_max: 1 << 33,
            }],
        }
    }

    #[test]
    fn history_points_round_trip_and_match_their_schema() {
        let schema: Value = serde_json::from_str(&history_schema_string()).unwrap();
        let validator = jsonschema::validator_for(&schema).unwrap();
        let points = [
            HistoryPoint {
                requested_ms: 1_700_000_100_500,
                resolution: Resolution::Full,
                snapshot: Some(full()),
                rollup: None,
            },
            HistoryPoint {
                requested_ms: 1_700_000_100_500,
                resolution: Resolution::Rollup,
                snapshot: None,
                rollup: Some(rollup()),
            },
        ];
        for point in points {
            let json = serde_json::to_string(&point).unwrap();
            let value: Value = serde_json::from_str(&json).unwrap();
            assert!(
                validator.is_valid(&value),
                "{:?}",
                validator.validate(&value)
            );
            assert_eq!(serde_json::from_str::<HistoryPoint>(&json).unwrap(), point);
        }
    }

    #[test]
    fn a_series_round_trips_matches_its_schema_and_is_bounded() {
        let rollup = rollup();
        let point = SeriesPoint {
            at_ms: 1_700_000_100_000,
            samples: rollup.samples,
            cpu_usage: rollup.cpu_usage,
            load1: rollup.load1,
            memory_available: rollup.memory_available,
            swap_used: rollup.swap_used,
            pressure: rollup.pressure,
        };
        let mut series = Series {
            schema_version: SCHEMA_VERSION,
            since_ms: 1_700_000_100_500,
            until_ms: 1_700_000_200_500,
            step_ms: 60_000,
            points: vec![point; limits::MAX_SERIES_POINTS],
            damaged_records: 0,
        };
        let text = serde_json::to_string(&series).unwrap();
        assert_eq!(serde_json::from_str::<Series>(&text).unwrap(), series);
        let schema = serde_json::to_value(schemars::schema_for!(Series)).unwrap();
        let validator = jsonschema::validator_for(&schema).unwrap();
        assert!(validator.is_valid(&serde_json::to_value(&series).unwrap()));
        series.points.push(series.points[0].clone());
        let text = serde_json::to_string(&series).unwrap();
        assert!(serde_json::from_str::<Series>(&text).is_err());
    }

    #[test]
    fn a_history_point_of_a_later_kind_is_readable() {
        let schema: Value = serde_json::from_str(&history_schema_string()).unwrap();
        let later = json!({"requested_ms": 5, "resolution": "hourly", "hourly": {"x": 1}});

        assert!(jsonschema::validator_for(&schema).unwrap().is_valid(&later));
        let point: HistoryPoint = serde_json::from_value(later).unwrap();
        assert_eq!(point.resolution, Resolution::Unknown);
        assert_eq!((point.snapshot, point.rollup), (None, None));
    }

    #[test]
    fn rollups_with_numbers_that_are_not_finite_are_not_written() {
        let mut broken = rollup();
        broken.processes[0].cpu_avg = f64::NAN;
        assert!(serde_json::to_string(&broken).is_err());
        let mut broken = rollup();
        broken.cpu_usage.max = f64::INFINITY;
        assert!(serde_json::to_string(&broken).is_err());
    }

    #[test]
    fn snapshots_round_trip_through_json_text() {
        for original in [full(), bare()] {
            let json = serde_json::to_string(&original).unwrap();
            let parsed: Snapshot = serde_json::from_str(&json).unwrap();
            assert_eq!(parsed, original);
        }
    }

    #[test]
    fn absent_values_are_omitted_not_null() {
        let text = serde_json::to_string(&bare()).unwrap();
        assert!(!text.contains("null"), "{text}");

        let json: Value = serde_json::from_str(&text).unwrap();
        let absent = [
            (&json["host"], "os"),
            (&json, "pressure"),
            (&json["capabilities"]["collectors"][1], "reason"),
            (&json["processes"][0], "cpu"),
            (&json["processes"][0], "cgroup"),
            (&json["processes"][0], "io"),
            (&json["cgroups"][0], "pids"),
            (&json["cgroups"][0], "cpu"),
            (&json["cgroups"][0], "cpu_usage_us"),
            (&json["cgroups"][0], "memory_current"),
            (&json["cgroups"][0], "memory_max"),
            (&json["cgroups"][0], "oom_kills"),
            (&json["cgroups"][0], "pressure"),
            (&json["events"][1], "cgroup"),
        ];
        for (object, field) in absent {
            assert!(object.is_object(), "{field}: parent missing");
            assert!(object.get(field).is_none(), "{field} should be absent");
        }
    }

    #[test]
    fn interrupt_pressure_needs_no_some_line() {
        let json = r#"{"full":{"avg10":0.0,"avg60":0.0,"avg300":0.0,"total_us":7}}"#;

        let parsed: PsiResource = serde_json::from_str(json).unwrap();

        assert_eq!(parsed.some, None);
        assert_eq!(parsed.full.unwrap().total_us, 7);
    }

    #[test]
    fn events_are_flat_objects_tagged_by_kind() {
        let json = serde_json::to_value(full()).unwrap();
        let event = &json["events"][0];

        assert_eq!(event["kind"], "oom_kill");
        assert_eq!(event["cgroup"], "/user.slice");
        assert_eq!(event["at_ms"], 1_794_999_999_000_u64);
    }

    #[test]
    fn reader_tolerates_additions_from_a_newer_writer() {
        let text = from_newer_writer().to_string();

        let parsed: Snapshot = serde_json::from_str(&text).unwrap();

        assert_eq!(parsed.capabilities.mode, Mode::Unknown);
        assert_eq!(parsed.processes[0].state, ProcState::Unknown);
        assert_eq!(parsed.events[0].at_ms, 5);
        assert_eq!(parsed.events[0].kind, EventKind::Unknown);
        assert!(matches!(
            parsed.events[1].kind,
            EventKind::PressureHigh {
                resource: Resource::Unknown,
                ..
            }
        ));
    }

    #[test]
    fn lists_longer_than_a_reader_should_hold_are_refused() {
        let with_args = |count: usize| {
            let mut snapshot = serde_json::to_value(full()).unwrap();
            snapshot["processes"][0]["cmdline"] = json!(vec![""; count]);
            serde_json::from_value::<Snapshot>(snapshot)
        };
        // As many as a writer keeps, and the mark that there were more.
        assert!(with_args(limits::MAX_ARGS + 1).is_ok());
        let error = with_args(limits::MAX_ARGS + 2).unwrap_err().to_string();
        assert!(error.contains("more than 65 arguments"), "{error}");
        // The published schema says the same.
        let mut snapshot = serde_json::to_value(full()).unwrap();
        snapshot["processes"][0]["cmdline"] = json!(vec![""; limits::MAX_ARGS + 1]);
        assert!(schema().is_valid(&snapshot));
        snapshot["processes"][0]["cmdline"] = json!(vec![""; limits::MAX_ARGS + 2]);
        assert!(!schema().is_valid(&snapshot));

        let most = limits::MAX_ROLLUP_ENTRIES;
        for list in ["cgroups", "processes"] {
            let mut rollup = serde_json::to_value(rollup()).unwrap();
            rollup[list] = json!(vec![rollup[list][0].clone(); most]);
            let read = serde_json::from_value::<Rollup>(rollup.clone());
            assert!(read.is_ok(), "{list}");
            rollup[list] = json!(vec![rollup[list][0].clone(); most + 1]);
            let error = serde_json::from_value::<Rollup>(rollup).unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains(&format!("more than {most} entries")),
                "{list}: {error}"
            );
        }

        // The collectors a store refuses more of are refused by a reader.
        let mut snapshot = serde_json::to_value(full()).unwrap();
        let collector = snapshot["capabilities"]["collectors"][0].clone();
        let most = limits::MAX_COLLECTORS;
        snapshot["capabilities"]["collectors"] = json!(vec![collector.clone(); most]);
        assert!(serde_json::from_value::<Snapshot>(snapshot.clone()).is_ok());
        assert!(schema().is_valid(&snapshot));
        snapshot["capabilities"]["collectors"] = json!(vec![collector; most + 1]);
        assert!(!schema().is_valid(&snapshot));
        let error = serde_json::from_value::<Snapshot>(snapshot).unwrap_err();
        assert!(
            error
                .to_string()
                .contains(&format!("more than {most} collectors")),
            "{error}"
        );

        // Read from text too, where a list's length is not known ahead.
        let mut snapshot = serde_json::to_value(bare()).unwrap();
        snapshot["cpu"]["per_cpu"] = json!(vec![json!({"id": 0, "usage": 0.0}); 8193]);
        let text = serde_json::to_string(&snapshot).unwrap();
        let error = serde_json::from_str::<Snapshot>(&text).unwrap_err();
        assert!(error.to_string().contains("more than 8192 CPUs"), "{error}");
    }

    /// A list of `count` items, as text: its length is not known ahead.
    fn text(count: usize) -> String {
        format!("[{}]", vec!["0"; count].join(","))
    }

    /// Each list takes as many items as its limit says, and refuses
    /// one more, naming what it holds.
    #[test]
    fn every_list_holds_its_limit_and_no_more() {
        macro_rules! check {
            ($($read:ident: $most:expr, $what:literal;)*) => {$(
                let read = |count: usize| -> Result<Vec<u8>, serde_json::Error> {
                    bounded::$read(&mut serde_json::Deserializer::from_str(&text(count)))
                };
                assert_eq!(read($most).unwrap().len(), $most, $what);
                let error = read($most + 1).unwrap_err().to_string();
                let said = format!("more than {} {}", $most, $what);
                assert!(error.contains(&said), "{error}");
            )*};
        }
        check! {
            processes: limits::MAX_PROCESSES, "processes";
            cgroups: limits::MAX_CGROUPS, "cgroups";
            events: limits::MAX_SNAPSHOT_EVENTS, "events";
            collectors: limits::MAX_COLLECTORS, "collectors";
            cpus: limits::MAX_CPUS, "CPUs";
            args: limits::MAX_ARGS + 1, "arguments";
            rollup_entries: limits::MAX_ROLLUP_ENTRIES, "entries";
            versions: limits::MAX_VERSIONS, "versions";
            host_samples: limits::MAX_HOST_SAMPLES, "host samples";
            history_events: limits::MAX_HISTORY_EVENTS, "recorded events";
            series_points: limits::MAX_SERIES_POINTS, "points";
        }
    }

    /// Every list in the model is read through its `bounded` reader, and
    /// the published schema gives the same limit. This reads the source,
    /// as [`every_float_field_is_checked_for_finiteness`] does: a list
    /// that forgot its attribute would be read to any length, and nothing
    /// in the type system would say so.
    #[test]
    fn every_list_field_is_bounded_and_published_with_its_limit() {
        let lib = include_str!("lib.rs");
        // The limit of each reader, as `lists!` gives it.
        let start = lib.find("    lists! {\n").unwrap();
        let end = start + lib[start..].find("    }\n").unwrap();
        let limit_of: std::collections::HashMap<&str, &str> = lib[start..end]
            .lines()
            .filter_map(|line| {
                let (name, rest) = line.trim().split_once(": ")?;
                Some((name, rest.split_once(',')?.0))
            })
            .collect();
        assert_eq!(limit_of.len(), 11, "{limit_of:?}");
        // (lists, unbounded) in a source, before its tests.
        let lists = |source: &str| {
            let source = source.split("#[cfg(test)]").next().unwrap();
            let lines: Vec<&str> = source.lines().collect();
            let (mut count, mut unbounded) = (0, Vec::new());
            for (at, line) in lines.iter().enumerate() {
                let Some((field, _)) = line
                    .trim()
                    .strip_prefix("pub ")
                    .and_then(|field| field.split_once(": Vec<"))
                else {
                    continue;
                };
                count += 1;
                // The attributes and comments right above the field.
                let attributes: String = lines[..at]
                    .iter()
                    .rev()
                    .take_while(|above| {
                        let above = above.trim();
                        above.starts_with("#[") || above.starts_with("///")
                    })
                    .copied()
                    .collect();
                let reader = attributes
                    .split_once("deserialize_with = \"bounded::")
                    .and_then(|(_, rest)| rest.split_once('"'))
                    .map(|(reader, _)| reader);
                let published = attributes
                    .split_once("length(max = ")
                    .and_then(|(_, rest)| rest.split_once("))"))
                    .map(|(max, _)| max);
                match (reader.and_then(|reader| limit_of.get(reader)), published) {
                    (Some(limit), Some(max)) if *limit == max => {}
                    _ => unbounded.push(field.to_owned()),
                }
            }
            (count, unbounded)
        };
        assert_eq!(lists(lib), (6, vec![]));
        assert_eq!(lists(include_str!("history.rs")), (4, vec![]));
        assert_eq!(lists(include_str!("protocol.rs")), (2, vec![]));
    }

    #[test]
    fn optional_collections_default_to_empty() {
        let mut json = serde_json::to_value(bare()).unwrap();
        let object = json.as_object_mut().unwrap();
        object.remove("processes");
        object.remove("cgroups");
        object.remove("events");

        let parsed: Snapshot = serde_json::from_value(json).unwrap();

        assert!(parsed.processes.is_empty());
        assert!(parsed.cgroups.is_empty());
        assert!(parsed.events.is_empty());
    }

    #[test]
    fn non_finite_numbers_fail_to_serialize() {
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let mut snapshot = full();
            snapshot.cpu.usage = bad;
            assert!(serde_json::to_string(&snapshot).is_err());

            let mut snapshot = full();
            snapshot.processes[0].cpu = Some(bad);
            assert!(serde_json::to_string(&snapshot).is_err());

            let mut snapshot = full();
            snapshot.events[1].kind = EventKind::PressureHigh {
                resource: Resource::Io,
                cgroup: None,
                avg10: bad,
            };
            assert!(serde_json::to_string(&snapshot).is_err());
        }
    }

    #[test]
    fn non_finite_numbers_fail_to_deserialize() {
        assert_eq!(finite::read(Number(1.5)), Ok(1.5));
        assert_eq!(finite::read_optional(Number(0.25)), Ok(Some(0.25)));
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(finite::read(Number(bad)).is_err());
            assert!(finite::read_optional(Number(bad)).is_err());
        }
        // In JSON text the only way in is a literal too large for an f64.
        assert!(serde_json::from_str::<CpuCore>(r#"{"id":0,"usage":1e999}"#).is_err());
    }

    #[test]
    fn an_event_with_a_share_that_is_not_finite_is_not_read() {
        use serde::de::value::{Error, MapDeserializer};
        // Not from JSON, which has no way to write these.
        enum Value {
            Text(&'static str),
            Number(f64),
            Whole(u64),
        }
        impl<'de> serde::de::IntoDeserializer<'de> for Value {
            type Deserializer = Self;
            fn into_deserializer(self) -> Self {
                self
            }
        }
        impl<'de> Deserializer<'de> for Value {
            type Error = Error;
            fn deserialize_any<V: serde::de::Visitor<'de>>(
                self,
                visitor: V,
            ) -> Result<V::Value, Error> {
                match self {
                    Self::Text(text) => visitor.visit_str(text),
                    Self::Number(number) => visitor.visit_f64(number),
                    Self::Whole(whole) => visitor.visit_u64(whole),
                }
            }
            serde::forward_to_deserialize_any! {
                bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
                bytes byte_buf option unit unit_struct newtype_struct seq tuple
                tuple_struct map struct enum identifier ignored_any
            }
        }
        let read = |share| {
            Event::deserialize(MapDeserializer::new(
                [
                    ("at_ms", Value::Whole(1)),
                    ("kind", Value::Text("pressure_high")),
                    ("resource", Value::Text("io")),
                    ("avg10", Value::Number(share)),
                ]
                .into_iter(),
            ))
        };
        assert!(read(0.5).is_ok());
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(read(bad).is_err());
        }
    }

    /// Every float in the model must go through `finite`, in both
    /// directions. This reads the source, because nothing in the type
    /// system would notice a new field that forgot the attribute.
    #[test]
    fn every_float_field_is_checked_for_finiteness() {
        // Ten floats of the snapshot model are checked in both directions.
        // The eleventh, `avg10` of the pressure event, is checked by the
        // attribute when written. The hand-written reader checks it itself:
        // see `an_event_with_a_share_that_is_not_finite_is_not_read`.
        assert_eq!(float_checks(include_str!("lib.rs")), (10, 1, vec![]));
        // The history types: three in `Stat`, two each in the process and
        // cgroup summaries.
        assert_eq!(float_checks(include_str!("history.rs")), (7, 0, vec![]));
    }

    /// Looks at every float field declared in `source` (before its tests)
    /// and returns how many are checked for finiteness when both written
    /// and read, how many in one direction only, and those not at all.
    fn float_checks(source: &str) -> (usize, usize, Vec<String>) {
        let model = source.split("#[cfg(test)]").next().unwrap();
        let lines: Vec<&str> = model.lines().map(str::trim).collect();
        let is_field = |line: &str| {
            line.contains(": ") && line.ends_with(',') && !line.starts_with(['#', '/'])
        };
        let (mut both, mut one) = (0, 0);
        let mut unchecked = Vec::new();
        for (index, line) in lines.iter().enumerate() {
            if !is_field(line) || !(line.ends_with(": f64,") || line.ends_with("<f64>,")) {
                continue;
            }
            // The attributes of a field are the lines since the last field.
            let attributes: Vec<&str> = lines[..index]
                .iter()
                .rev()
                .take_while(|above| !is_field(above) && !above.ends_with('{'))
                .copied()
                .collect();
            let attributes = attributes.join(" ");
            let read = attributes.contains("deserialize_with = \"finite::");
            // "deserialize_with" contains "serialize_with"; look past it.
            let written = attributes
                .replace("deserialize_with", "")
                .contains("serialize_with = \"finite::");
            match (written, read) {
                (true, true) => both += 1,
                (false, false) => unchecked.push(format!("line {}: {line}", index + 1)),
                _ => one += 1,
            }
        }
        (both, one, unchecked)
    }

    #[test]
    fn enums_read_only_from_their_names() {
        for mode in [Mode::User, Mode::System, Mode::Unknown] {
            let name = serde_json::to_value(mode).unwrap();
            assert!(name.is_string());
            assert_eq!(serde_json::from_value::<Mode>(name).unwrap(), mode);
        }
        for state in [
            ProcState::Running,
            ProcState::Sleeping,
            ProcState::DiskSleep,
            ProcState::Idle,
            ProcState::Stopped,
            ProcState::TracingStop,
            ProcState::Zombie,
            ProcState::Dead,
            ProcState::Unknown,
        ] {
            let name = serde_json::to_value(state).unwrap();
            assert_eq!(serde_json::from_value::<ProcState>(name).unwrap(), state);
        }
        for resource in [
            Resource::Cpu,
            Resource::Memory,
            Resource::Io,
            Resource::Irq,
            Resource::Unknown,
        ] {
            let name = serde_json::to_value(resource).unwrap();
            assert_eq!(serde_json::from_value::<Resource>(name).unwrap(), resource);
        }

        // Serde's derived readers would take these as variant indices or
        // single-key maps.
        assert!(serde_json::from_str::<Mode>("1").is_err());
        assert!(serde_json::from_str::<Mode>(r#"{"system":null}"#).is_err());
        assert!(serde_json::from_str::<ProcState>("0").is_err());
        assert!(serde_json::from_str::<Resource>(r#"{"memory":null}"#).is_err());
    }

    #[test]
    fn events_read_only_from_a_string_kind_with_its_own_fields() {
        let read = |text: &str| serde_json::from_str::<Event>(text);

        assert_eq!(
            read(r#"{"kind":"oom_kill","cgroup":"/a","at_ms":3,"extra":[1,2]}"#).unwrap(),
            Event {
                at_ms: 3,
                kind: EventKind::OomKill {
                    cgroup: "/a".into()
                },
            }
        );
        assert_eq!(
            read(r#"{"at_ms":3,"kind":"later","cgroup":{"a":[1]},"avg10":null}"#)
                .unwrap()
                .kind,
            EventKind::Unknown
        );
        assert_eq!(
            read(r#"{"at_ms":3,"kind":"unknown"}"#).unwrap().kind,
            EventKind::Unknown
        );
        for bad in [
            r#"{"at_ms":1,"kind":0,"cgroup":"/victim"}"#,
            r#"{"at_ms":1,"kind":7}"#,
            r#"{"at_ms":1,"kind":{"oom_kill":null}}"#,
            r#"{"at_ms":1,"cgroup":"/a"}"#,
            r#"{"kind":"oom_kill","cgroup":"/a"}"#,
            r#"{"at_ms":1,"kind":"oom_kill"}"#,
            r#"{"at_ms":1,"kind":"pressure_high","resource":"cpu"}"#,
            r#"{"at_ms":-1,"kind":"unknown"}"#,
            r#"[1,"oom_kill"]"#,
        ] {
            assert!(read(bad).is_err(), "{bad} should be rejected");
        }
    }

    /// The schema's catch-all event branch must exclude exactly the kinds
    /// that have a branch of their own, or a known kind could slip through
    /// without its fields.
    #[test]
    fn schema_knows_every_event_kind() {
        let schema: Value = serde_json::from_str(&json_schema_string()).unwrap();
        let text = schema.to_string();
        let excluded = json!(["oom_kill", "pressure_high", "unknown"]).to_string();

        assert!(
            text.contains(&format!("\"not\":{{\"enum\":{excluded}}}")),
            "catch-all branch does not exclude {excluded}"
        );

        let validator = jsonschema::validator_for(&schema).unwrap();
        let mut incomplete = serde_json::to_value(full()).unwrap();
        incomplete["events"][0] = json!({"at_ms": 5, "kind": "pressure_high", "resource": "cpu"});
        assert!(!validator.is_valid(&incomplete));
    }

    #[test]
    fn numbers_keep_their_short_form_through_a_json_value() {
        let json = serde_json::to_value(full()).unwrap();

        assert_eq!(json["cpu"]["usage"].to_string(), "0.1");
        assert_eq!(json["cpu"]["load1"].to_string(), "1.31");
    }

    #[test]
    fn published_schema_accepts_what_the_writer_emits() {
        let schema = schema();
        for snapshot in [full(), bare()] {
            let json = serde_json::to_value(snapshot).unwrap();
            assert!(
                schema.is_valid(&json),
                "{:?}",
                schema
                    .iter_errors(&json)
                    .map(|e| e.to_string())
                    .collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn host_samples_round_trip_and_match_their_schema() {
        let snapshot = full();
        let sample = HostSample {
            schema_version: SCHEMA_VERSION,
            taken_at_ms: snapshot.taken_at_ms,
            interval_ms: 1000,
            cpu: snapshot.cpu,
            memory: snapshot.memory,
            pressure: snapshot.pressure,
        };
        let text = serde_json::to_string(&sample).unwrap();
        assert_eq!(serde_json::from_str::<HostSample>(&text).unwrap(), sample);
        let schema = serde_json::to_value(schemars::schema_for!(HostSample)).unwrap();
        let validator = jsonschema::validator_for(&schema).unwrap();
        let json: Value = serde_json::from_str(&text).unwrap();
        assert!(validator.is_valid(&json));
        // No pressure on the host: the field is left out, not null.
        let bare = HostSample {
            pressure: None,
            ..sample
        };
        let json = serde_json::to_value(&bare).unwrap();
        assert!(json.get("pressure").is_none());
        assert!(validator.is_valid(&json));
    }

    #[test]
    fn published_schema_accepts_additions_from_a_newer_writer() {
        let json = from_newer_writer();
        let schema = schema();

        assert!(
            schema.is_valid(&json),
            "{:?}",
            schema
                .iter_errors(&json)
                .map(|e| e.to_string())
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn published_schema_still_rejects_malformed_documents() {
        let schema = schema();

        let mut missing_field = serde_json::to_value(full()).unwrap();
        missing_field["host"]
            .as_object_mut()
            .unwrap()
            .remove("kernel");
        assert!(!schema.is_valid(&missing_field));

        let mut wrong_type = serde_json::to_value(full()).unwrap();
        wrong_type["capabilities"]["mode"] = 7.into();
        assert!(!schema.is_valid(&wrong_type));

        // A known event kind must still carry its own fields.
        let mut known_kind = serde_json::to_value(full()).unwrap();
        known_kind["events"][0] = json!({"at_ms": 5, "kind": "oom_kill"});
        assert!(!schema.is_valid(&known_kind));
    }
}
