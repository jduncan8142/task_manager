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
//! - An `Option` field is `None`, and omitted from JSON, when its source does
//!   not exist on the host (see [`Capabilities`]) or cannot be read with the
//!   collector's privileges.
//!
//! # Compatibility
//!
//! Within one [`SCHEMA_VERSION`] changes are additive only. Readers ignore
//! fields they do not know, and every enum has an `Unknown` variant so that a
//! newer writer does not break an older reader.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Major version of the data model. Bumped only for breaking changes.
/// Version 0 is unstable and may change without notice.
pub const SCHEMA_VERSION: u32 = 0;

/// The state of one host at one moment.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Snapshot {
    pub schema_version: u32,
    pub taken_at_ms: u64,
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
    /// Discrete events observed since the previous snapshot.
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
    /// Fraction of all CPUs in use.
    pub usage: f32,
    /// Fraction in use per logical CPU, in CPU order.
    #[serde(default)]
    pub per_cpu: Vec<f32>,
    pub load1: f32,
    pub load5: f32,
    pub load15: f32,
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
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Pressure {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpu: Option<PsiResource>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory: Option<PsiResource>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub io: Option<PsiResource>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PsiResource {
    /// At least one task was stalled.
    pub some: PsiLine,
    /// All non-idle tasks were stalled at once.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub full: Option<PsiLine>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PsiLine {
    /// Share of the last 10 seconds spent stalled.
    pub avg10: f32,
    pub avg60: f32,
    pub avg300: f32,
    /// Total stall time since boot.
    pub total_us: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Process {
    pub pid: u32,
    pub ppid: u32,
    pub uid: u32,
    pub gid: u32,
    /// Short name (`comm`).
    pub name: String,
    /// Command line. Secret-looking arguments are masked when
    /// `cmdline_redacted` is set. Empty for kernel threads.
    #[serde(default)]
    pub cmdline: Vec<String>,
    /// True when redaction was applied to `cmdline` (whether or not anything
    /// matched).
    #[serde(default)]
    pub cmdline_redacted: bool,
    pub state: ProcState,
    pub start_time_ms: u64,
    pub threads: u32,
    /// CPU in use, as a fraction of one CPU.
    pub cpu: f32,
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
    /// Current read rate, bytes per second.
    pub read_bps: u64,
    /// Current write rate, bytes per second.
    pub write_bps: u64,
}

/// One cgroup v2 node.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Cgroup {
    /// Path relative to the cgroup root; the root itself is `/`.
    pub path: String,
    /// Processes in this cgroup and its descendants.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pids: Option<u32>,
    /// CPU in use, as a fraction of one CPU.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpu: Option<f32>,
    /// Total CPU time consumed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpu_usage_us: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_current: Option<u64>,
    /// Hard memory limit. `None` when unlimited or unreadable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_max: Option<u64>,
    /// OOM kills in this cgroup since it was created.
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
pub enum EventKind {
    /// The kernel OOM killer acted in a cgroup.
    OomKill { cgroup: String },
    /// Pressure on a resource crossed the configured threshold.
    PressureHigh {
        resource: Resource,
        /// Cgroup path, or `None` for the whole system.
        #[serde(skip_serializing_if = "Option::is_none")]
        cgroup: Option<String>,
        avg10: f32,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Resource {
    Cpu,
    Memory,
    Io,
    #[serde(other)]
    Unknown,
}

/// The JSON Schema of [`Snapshot`], pretty-printed.
pub fn json_schema_string() -> String {
    let schema = schemars::schema_for!(Snapshot);
    serde_json::to_string_pretty(&schema).expect("a JSON Schema always serializes")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Snapshot {
        let psi = PsiResource {
            some: PsiLine {
                avg10: 0.25,
                avg60: 0.125,
                avg300: 0.0,
                total_us: 67_146_790,
            },
            full: None,
        };
        Snapshot {
            schema_version: SCHEMA_VERSION,
            taken_at_ms: 1_795_000_000_000,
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
                usage: 0.5,
                per_cpu: vec![0.75, 0.25],
                load1: 1.5,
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
            pressure: Some(Pressure {
                cpu: Some(psi.clone()),
                memory: None,
                io: None,
            }),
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
                cpu: 1.5,
                rss: 64 << 20,
                cgroup: Some("/user.slice/app-example.scope".into()),
                io: None,
            }],
            cgroups: vec![Cgroup {
                path: "/user.slice".into(),
                pids: Some(12),
                cpu: Some(1.5),
                cpu_usage_us: Some(1_000_000),
                memory_current: Some(512 << 20),
                memory_max: None,
                oom_kills: Some(1),
                pressure: None,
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
                        cgroup: None,
                        avg10: 0.25,
                    },
                },
            ],
        }
    }

    #[test]
    fn snapshot_round_trips_through_json() {
        let original = sample();
        let json = serde_json::to_string(&original).unwrap();
        let parsed: Snapshot = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, original);
    }

    #[test]
    fn absent_values_are_omitted_not_null() {
        let json = serde_json::to_value(sample()).unwrap();
        let process = &json["processes"][0];
        assert!(process.get("io").is_none());
        assert!(json["pressure"].get("memory").is_none());
        assert!(!json.to_string().contains("null"));
    }

    #[test]
    fn events_are_flat_objects_tagged_by_kind() {
        let json = serde_json::to_value(sample()).unwrap();
        let event = &json["events"][0];
        assert_eq!(event["kind"], "oom_kill");
        assert_eq!(event["cgroup"], "/user.slice");
        assert_eq!(event["at_ms"], 1_794_999_999_000_u64);
    }

    /// An older reader must accept output from a newer writer of the same
    /// major version: extra fields and new enum values.
    #[test]
    fn reader_tolerates_additions_from_a_newer_writer() {
        let mut json = serde_json::to_value(sample()).unwrap();
        json["added_later"] = serde_json::json!({"x": 1});
        json["capabilities"]["mode"] = "container".into();
        json["processes"][0]["added_later"] = 7.into();
        json["processes"][0]["state"] = "parked".into();
        json["events"][0] = serde_json::json!({
            "at_ms": 5, "kind": "unit_failed", "unit": "example.service"
        });
        json["events"][1]["resource"] = "gpu".into();

        let parsed: Snapshot = serde_json::from_value(json).unwrap();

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
        let mut json = serde_json::to_value(sample()).unwrap();
        let object = json.as_object_mut().unwrap();
        object.remove("processes");
        object.remove("cgroups");
        object.remove("events");
        object.remove("pressure");

        let parsed: Snapshot = serde_json::from_value(json).unwrap();

        assert!(parsed.processes.is_empty());
        assert!(parsed.cgroups.is_empty());
        assert!(parsed.events.is_empty());
        assert_eq!(parsed.pressure, None);
    }

    #[test]
    fn json_schema_describes_the_snapshot() {
        let schema: serde_json::Value = serde_json::from_str(&json_schema_string()).unwrap();
        assert_eq!(schema["title"], "Snapshot");
        let properties = schema["properties"].as_object().unwrap();
        for field in ["schema_version", "host", "processes", "cgroups", "events"] {
            assert!(properties.contains_key(field), "schema lacks {field}");
        }
    }
}
