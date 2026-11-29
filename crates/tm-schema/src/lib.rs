// SPDX-License-Identifier: GPL-3.0-or-later
//! Versioned data model shared by every `tm` component.
//!
//! Everything a front end, the JSON output, the MCP tools and the history
//! store exchange is one of these types.
//!
//! # Conventions
//!
//! - Sizes are bytes. Durations and time counters are microseconds (`_us`).
//!   Timestamps are milliseconds since the Unix epoch, UTC (`_ms`).
//! - Ratios are fractions, not percentages. Host CPU usage is a fraction of
//!   all CPUs (`0.0..=1.0`). Per-process and per-cgroup CPU usage is a
//!   fraction of one CPU and can exceed `1.0`. Pressure averages are the
//!   share of time stalled (`0.0..=1.0`).
//! - Numbers are always finite. Serializing a NaN or an infinity is an
//!   error, because JSON cannot carry them.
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
//! These types do not validate on deserialization. A reader of snapshots
//! from another host must bound sizes and counts itself, and must not treat
//! `hostname` as an identity: it is whatever the sender says.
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
//!   not know. A component that only relays data forwards the original JSON.
//! - The types need a self-describing format with named fields (JSON, CBOR,
//!   MessagePack). Positional formats such as postcard or bincode cannot
//!   represent omitted and flattened fields.

use schemars::{JsonSchema, Schema, json_schema};
use serde::{Deserialize, Serialize};

/// Size limits a writer applies to text that comes from the host. A reader of
/// data from another machine cannot assume the writer applied them.
pub mod limits {
    /// Process name. The kernel's own limit is 15 bytes.
    pub const MAX_NAME_CHARS: usize = 64;
    /// Cgroup path.
    pub const MAX_PATH_CHARS: usize = 4096;
    /// Command-line arguments kept per process.
    pub const MAX_ARGS: usize = 64;
    /// One command-line argument.
    pub const MAX_ARG_CHARS: usize = 512;
    /// Hostname, kernel release and distribution name.
    pub const MAX_HOST_TEXT_CHARS: usize = 256;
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
    #[serde(default)]
    pub processes: Vec<Process>,
    #[serde(default)]
    pub cgroups: Vec<Cgroup>,
    /// Discrete events observed during the window.
    #[serde(default)]
    pub events: Vec<Event>,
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
    pub collectors: Vec<CollectorStatus>,
}

/// Privilege mode the collector runs in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CollectorStatus {
    /// Collector name, e.g. `proc`, `cgroup`, `systemd`, `gpu`.
    pub name: String,
    pub available: bool,
    /// Why the collector is unavailable, for display.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct CpuStat {
    /// Fraction of all CPUs doing work. Idle time and time waiting for I/O
    /// do not count; interrupt handling and time stolen by a hypervisor do.
    #[serde(serialize_with = "finite::required")]
    pub usage: f64,
    /// The same fraction for each online logical CPU.
    #[serde(default)]
    pub per_cpu: Vec<CpuCore>,
    #[serde(serialize_with = "finite::required")]
    pub load1: f64,
    #[serde(serialize_with = "finite::required")]
    pub load5: f64,
    #[serde(serialize_with = "finite::required")]
    pub load15: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct CpuCore {
    /// The kernel's CPU number. Offline CPUs are absent, so ids can have
    /// gaps.
    pub id: u32,
    #[serde(serialize_with = "finite::required")]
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
    #[serde(serialize_with = "finite::required")]
    pub avg10: f64,
    #[serde(serialize_with = "finite::required")]
    pub avg60: f64,
    #[serde(serialize_with = "finite::required")]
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
    #[serde(default)]
    pub cmdline: Vec<String>,
    /// True when the writer applied redaction to `cmdline` (whether or not
    /// anything matched). This is the writer's claim, and its rules may be
    /// weaker than the reader's: anything that stores or forwards data it did
    /// not collect itself applies its own redaction regardless.
    #[serde(default)]
    pub cmdline_redacted: bool,
    pub state: ProcState,
    /// Derived from the boot time, so it shifts if the wall clock is
    /// stepped. Together with `pid` it identifies a process within one
    /// snapshot, not reliably across snapshots.
    pub start_time_ms: u64,
    pub threads: u32,
    /// CPU in use, as a fraction of one CPU. Absent the first time a
    /// process is seen.
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "finite::optional"
    )]
    pub cpu: Option<f64>,
    /// Total user and system CPU time consumed since the process started.
    pub cpu_time_us: u64,
    /// Resident set size.
    pub rss: u64,
    /// Path of the process's cgroup (v2), relative to the cgroup root.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cgroup: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub io: Option<ProcIo>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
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
        skip_serializing_if = "Option::is_none",
        serialize_with = "finite::optional"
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
    /// OOM kills in this cgroup itself, not its descendants, since it was
    /// created (`oom_kill` in `memory.events.local`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub oom_kills: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pressure: Option<Pressure>,
}

/// Something that happened at a point in time.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Event {
    pub at_ms: u64,
    #[serde(flatten)]
    pub kind: EventKind,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[schemars(transform = open_tagged_enum)]
pub enum EventKind {
    /// The kernel OOM killer acted in a cgroup.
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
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

/// The JSON Schema of [`Snapshot`], pretty-printed.
pub fn json_schema_string() -> String {
    let schema = schemars::schema_for!(Snapshot);
    serde_json::to_string_pretty(&schema).expect("a JSON Schema always serializes")
}

/// Serializers that refuse numbers JSON cannot carry. `serde_json` would
/// write them as `null`, which no reader of these types accepts.
mod finite {
    use serde::Serializer;
    use serde::ser::Error;

    pub fn required<S: Serializer>(value: &f64, serializer: S) -> Result<S::Ok, S::Error> {
        if value.is_finite() {
            serializer.serialize_f64(*value)
        } else {
            Err(S::Error::custom("number is not finite"))
        }
    }

    pub fn optional<S: Serializer>(value: &Option<f64>, serializer: S) -> Result<S::Ok, S::Error> {
        match value {
            Some(value) => required(value, serializer),
            None => serializer.serialize_none(),
        }
    }
}

/// Lets the schema of a string enum accept values added later, as the serde
/// reader does through its `Unknown` variant.
fn open_string_enum(schema: &mut Schema) {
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

    fn schema() -> jsonschema::Validator {
        let schema: Value = serde_json::from_str(&json_schema_string()).unwrap();
        jsonschema::validator_for(&schema).unwrap()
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
