// SPDX-License-Identifier: GPL-3.0-or-later
//! What a client and `tmcore` say to each other: the parameters and
//! results of the protocol's methods (docs/protocol.md). The envelope
//! around them is JSON-RPC 2.0, one message per line.
//!
//! The same conventions hold as for the rest of the model: a reader
//! ignores fields it does not know, lists are bounded when read, and
//! every string from the other end is untrusted.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{Capabilities, Event, HostSample, Mode, Series, Snapshot, bounded, limits};

/// The version of the protocol this model describes. Version 0 is
/// unstable, as schema version 0 is.
pub const PROTOCOL_VERSION: u32 = 0;

/// Method names.
pub mod method {
    pub const HELLO: &str = "hello";
    pub const LIVE_HOST: &str = "live.host";
    pub const LIVE_SNAPSHOT: &str = "live.snapshot";
    pub const SUBSCRIBE: &str = "subscribe";
    pub const UNSUBSCRIBE: &str = "unsubscribe";
    pub const HISTORY_AT: &str = "history.at";
    pub const HISTORY_EVENTS: &str = "history.events";
    pub const HISTORY_INFO: &str = "history.info";
    pub const HISTORY_SERIES: &str = "history.series";
}

/// Error codes beyond JSON-RPC's own (-32700 to -32600).
pub mod code {
    pub const PARSE_ERROR: i64 = -32700;
    pub const INVALID_REQUEST: i64 = -32600;
    pub const METHOD_NOT_FOUND: i64 = -32601;
    pub const INVALID_PARAMS: i64 = -32602;
    /// `hello` has not been answered yet.
    pub const HELLO_FIRST: i64 = -32000;
    /// No protocol version in common.
    pub const NO_COMMON_VERSION: i64 = -32001;
    /// There is no history to ask, or what was asked is not in it.
    pub const NO_HISTORY: i64 = -32002;
    /// The request line was longer than the server reads.
    pub const TOO_LARGE: i64 = -32003;
    /// The server could not answer (a reader that failed, say).
    pub const FAILED: i64 = -32004;
}

/// The parameters of `hello`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HelloParams {
    /// The protocol versions the client speaks. At most 16; a longer list
    /// is refused when read.
    #[serde(deserialize_with = "bounded::versions")]
    #[schemars(length(max = limits::MAX_VERSIONS))]
    pub versions: Vec<u32>,
    /// What the client calls itself, for the server's log.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client: Option<String>,
}

/// The answer to `hello`: what this server is and can do.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Hello {
    /// The version chosen: the highest both speak.
    pub protocol: u32,
    pub server: ServerInfo,
    /// The [`crate::SCHEMA_VERSION`] of what it sends.
    pub schema_version: u32,
    pub mode: Mode,
    pub features: Features,
    pub intervals: Intervals,
    pub limits: Limits,
    /// What the collector can see, from its newest snapshot; absent before
    /// the first one, a few seconds after it starts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capabilities: Option<Capabilities>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ServerInfo {
    pub name: String,
    pub version: String,
}

/// What the server offers. A client hides what is not offered.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Features {
    /// `live.host` and `live.snapshot`.
    pub live: bool,
    /// `subscribe` and `unsubscribe`.
    pub subscribe: bool,
    /// The `history.*` methods: a history directory exists to ask.
    pub history: bool,
    /// Live answers have secret-looking command-line arguments masked
    /// (`--no-redact` turns it off). History is as it was recorded.
    pub redacted: bool,
    /// Actions (kill, renice, unit control). None before version 1 of the
    /// project; reserved so that a client can ask.
    pub actions: bool,
}

/// How often the server samples, as configured. While it is over its
/// processor budget, snapshots come less often: each says the window it
/// covers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Intervals {
    pub host_ms: u64,
    pub snapshot_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Limits {
    /// Longest request line the server reads, newline included.
    pub max_request_bytes: u64,
    /// Longest `wait_ms` the server honours.
    pub max_wait_ms: u64,
}

/// The parameters of `live.host` and `live.snapshot`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct LiveParams {
    /// Only what came after this number. 0, the default, for all that is
    /// kept.
    #[serde(default)]
    pub after: u64,
    /// How long to wait for something newer than `after` if there is
    /// nothing yet. 0, the default, is not to wait.
    #[serde(default)]
    pub wait_ms: u64,
}

/// The answer to `live.host`: the host samples kept after the number
/// asked for, oldest first.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct HostSamples {
    /// At most 1,024; a longer list is refused when read.
    #[serde(deserialize_with = "bounded::host_samples")]
    #[schemars(length(max = limits::MAX_HOST_SAMPLES))]
    pub samples: Vec<NumberedHostSample>,
    /// How many came after the number asked for that are no longer kept.
    pub missed: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct NumberedHostSample {
    pub number: u64,
    pub sample: HostSample,
}

/// The answer to `live.snapshot` (or `null` when there is none newer
/// than asked for), and what a subscription sends.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct NumberedSnapshot {
    pub number: u64,
    pub snapshot: Snapshot,
}

/// The parameters of `subscribe`: which kinds to be sent as they come.
/// A second `subscribe` replaces the first.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SubscribeParams {
    #[serde(default)]
    pub host: bool,
    #[serde(default)]
    pub snapshots: bool,
}

/// A host sample sent to a subscriber: the params of a `live.host`
/// notification.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct HostNotice {
    pub number: u64,
    /// How many went before the subscriber was sent them.
    pub missed: u64,
    pub sample: HostSample,
}

/// A snapshot sent to a subscriber: the params of a `live.snapshot`
/// notification.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SnapshotNotice {
    pub number: u64,
    pub missed: u64,
    pub snapshot: Snapshot,
}

/// The parameters of `history.at`. The answer is a
/// [`crate::HistoryPoint`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AtParams {
    /// The time asked about, in milliseconds since the Unix epoch.
    /// Answered to the second.
    pub at_ms: u64,
}

/// The parameters of `history.events`. The answer is a list of
/// [`crate::Event`]s.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct EventsParams {
    /// Oldest wanted; all that are kept if absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since_ms: Option<u64>,
    /// Newest wanted; now if absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until_ms: Option<u64>,
}

/// The answer to `history.events`, oldest first: at most 262,144; a longer
/// list is refused when read.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(transparent)]
pub struct EventList(
    #[serde(deserialize_with = "bounded::history_events")]
    #[schemars(length(max = limits::MAX_HISTORY_EVENTS))]
    pub Vec<Event>,
);

/// The parameters of `history.series`. The answer is a [`crate::Series`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SeriesParams {
    /// Where the period begins; with the oldest summary kept if absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since_ms: Option<u64>,
    /// Where it ends; now if absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until_ms: Option<u64>,
    /// Most points wanted, 512 if absent. Brought within 2 and 2,048.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub points: Option<u32>,
}

/// The JSON Schema of every parameter and result type, pretty-printed: an
/// object whose `$defs` hold each by name.
pub fn protocol_schema_string() -> String {
    #[derive(JsonSchema)]
    #[allow(dead_code)]
    struct Protocol {
        hello_params: HelloParams,
        hello: Hello,
        live_params: LiveParams,
        host_samples: HostSamples,
        numbered_snapshot: Option<NumberedSnapshot>,
        subscribe_params: SubscribeParams,
        host_notice: HostNotice,
        snapshot_notice: SnapshotNotice,
        at_params: AtParams,
        events_params: EventsParams,
        events: EventList,
        series_params: SeriesParams,
        series: Series,
    }
    let schema = schemars::schema_for!(Protocol);
    serde_json::to_string_pretty(&schema).expect("a JSON Schema always serializes")
}
