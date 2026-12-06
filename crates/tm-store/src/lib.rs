// SPDX-License-Identifier: GPL-3.0-or-later
//! History on disk: full snapshots for a day, one-minute rollups and events
//! for a week, under a size cap.
//!
//! A [`Store`] is the single writer. It compresses the snapshots of the
//! current wall-clock minute as they arrive and, when the minute ends,
//! writes them as one record together with their
//! [`Rollup`](tm_schema::Rollup) and events. A
//! [`Reader`] answers questions about the past and may run in another
//! process while the store writes; it sees everything up to the last
//! finished minute.
//!
//! The directory and everything in it is readable by its owner only: it
//! holds command lines.

mod backend;
mod codec;
mod rollup;
mod segments;
#[cfg(feature = "sqlite")]
mod sqlite;

use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Serialize;
use tm_schema::{CollectorStatus, Event, HistoryPoint, Resolution, Rollup, Snapshot};

use backend::Backend;
pub use backend::{Tier, TierStats};
pub use rollup::{Summary, summarize};

pub const DEFAULT_FULL_RETENTION: Duration = Duration::from_secs(24 * 3600);
pub const DEFAULT_ROLLUP_RETENTION: Duration = Duration::from_secs(7 * 24 * 3600);
pub const DEFAULT_MAX_BYTES: u64 = 512 << 20;
/// The records of events may use this part of the size cap: an eighth.
/// Someone else on the machine can make events in bulk (a kill in every
/// cgroup of theirs, each with its path), and without a share of their
/// own their records would be the last to go, after every snapshot and
/// summary.
pub const EVENTS_SHARE_OF_CAP: u64 = 8;

const MINUTE_MS: u64 = 60_000;
/// The file that marks a directory as holding SQLite history.
const SQLITE_FILE: &str = "history.sqlite";
/// Open flag: fail rather than follow a symbolic link at the final path.
pub(crate) const NOFOLLOW: i32 = rustix::fs::OFlags::NOFOLLOW.bits() as i32;
/// How old the nearest stored data may be and still answer a query. Beyond
/// this the recorder was evidently not running at the time asked about.
const STALE_AFTER_MS: u64 = 5 * MINUTE_MS;
/// Ends a record even if the minute never changes (a stuck clock), so that
/// one record cannot grow without bound.
const MAX_PENDING: usize = 1024;
/// A record is ended once it holds this many events, or this much of them
/// as written. One snapshot can bring an event for every cgroup, each with
/// the cgroup's path, and a minute of those is not to be held in memory,
/// nor handed to a reader in one piece. A record then holds less than this
/// and the events of one more snapshot: about 9 MiB at the sampler's
/// default limits and 11 MiB at the most it can be set to.
const MAX_RECORD_EVENTS: usize = 16_384;
const MAX_RECORD_EVENT_BYTES: u64 = 4 << 20;
/// Most decompressed bytes of one record of events that a reader accepts,
/// about three times what a record written here can hold.
const MAX_EVENT_RECORD_BYTES: u64 = 32 << 20;
/// Longest event a reader accepts, as written. An event names one cgroup,
/// whose path is at most 4,096 characters of at most six bytes each.
const MAX_EVENT_LINE_BYTES: usize = 64 << 10;
/// How much of events one query counts: the events' text, or what they
/// take once read if that is more. Past this the answer is cut short and
/// says so. What is in memory is about twice the count (the record being
/// read, and each event's own allocation).
const MAX_EVENT_QUERY_BYTES: u64 = 64 << 20;
/// Most decompressed bytes of one rollup record that a reader accepts. One
/// written here is about a megabyte at the very most.
const MAX_ROLLUP_RECORD_BYTES: u64 = 4 << 20;
/// Most uncompressed bytes of snapshots in one record. A minute that holds
/// more is written as several records. A single snapshot as large as this
/// is kept without its text, or failing that not kept (see
/// [`Store::record`]). The collector at its default limits makes
/// snapshots this large only when names and numbers are about as long as
/// they can be (figures in ADR 0003, item 2). It is below what a reader
/// accepts of one record, decompressed and as stored.
pub const MAX_CHUNK_BYTES: u64 = 60 << 20;
const _: () = assert!(MAX_CHUNK_BYTES <= codec::MAX_DECODED_BYTES);
// As stored: zstd adds at most 1/256 and a few dozen bytes to what does
// not compress at all.
const _: () = assert!(
    MAX_CHUNK_BYTES + (MAX_CHUNK_BYTES >> 8) + (64 << 10) <= backend::MAX_RECORD_BYTES as u64
);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendKind {
    /// Append-only segment files. The default.
    Segments,
    /// One SQLite database.
    #[cfg(feature = "sqlite")]
    Sqlite,
}

impl BackendKind {
    pub fn name(self) -> &'static str {
        match self {
            BackendKind::Segments => "segments",
            #[cfg(feature = "sqlite")]
            BackendKind::Sqlite => "sqlite",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Config {
    pub dir: PathBuf,
    pub backend: BackendKind,
    /// How long full snapshots are kept at least. Segment files go whole,
    /// so about an hour longer at most.
    pub full_retention: Duration,
    /// How long rollups and events are kept at least; with segment files
    /// about a day longer at most.
    pub rollup_retention: Duration,
    /// Disk space the store may use. When it is exceeded the oldest data
    /// goes, full snapshots first. What is being written stays (per tier
    /// a segment file of up to 8 MiB and one record, or with SQLite the
    /// last record), and that is how far the store can be over. The
    /// records of events may use an eighth of it
    /// ([`EVENTS_SHARE_OF_CAP`]): past that the oldest events go, whatever
    /// room is left.
    pub max_bytes: u64,
}

impl Config {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            backend: BackendKind::Segments,
            full_retention: DEFAULT_FULL_RETENTION,
            rollup_retention: DEFAULT_ROLLUP_RETENTION,
            max_bytes: DEFAULT_MAX_BYTES,
        }
    }
}

/// The writer. At most one exists per directory, across all processes.
pub struct Store {
    backend: Box<dyn Backend>,
    config: Config,
    /// The record in progress.
    minute: Option<Minute>,
    cut: Cut,
    removed: Removed,
    /// Held for as long as the store lives; the lock goes when it closes.
    _lock: File,
}

impl Store {
    /// Opens the directory for writing, creating it if needed.
    ///
    /// Fails with [`io::ErrorKind::WouldBlock`] if another store has it
    /// open, and with [`io::ErrorKind::InvalidInput`] if it already holds
    /// history written by a different backend.
    pub fn open(config: Config) -> io::Result<Self> {
        private_dir(&config.dir)?;

        let lock = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(NOFOLLOW)
            .open(config.dir.join("lock"))?;
        ours_alone(&lock.metadata()?, &config.dir.join("lock"))?;
        rustix::fs::flock(&lock, rustix::fs::FlockOperation::NonBlockingLockExclusive).map_err(
            |errno| {
                if errno == rustix::io::Errno::WOULDBLOCK {
                    io::Error::new(
                        io::ErrorKind::WouldBlock,
                        format!(
                            "another recorder is already writing to {}",
                            config.dir.display()
                        ),
                    )
                } else {
                    io::Error::from(errno)
                }
            },
        )?;

        if let Some(existing) = detect(&config.dir)?
            && existing != config.backend
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "{} already holds history in the {} format",
                    config.dir.display(),
                    existing.name()
                ),
            ));
        }
        Ok(Self {
            backend: open_backend(&config.dir, config.backend, true)?,
            config,
            minute: None,
            cut: Cut::default(),
            removed: Removed::default(),
            _lock: lock,
        })
    }

    /// Adds a snapshot. Snapshots are written out when their minute ends;
    /// call [`Store::flush`] before exiting to keep the last ones.
    ///
    /// A snapshot too large for a record is kept without its command lines
    /// and its processes' cgroup names, and says so in its `proc`
    /// collector's status; its summary and events are of the whole of it.
    /// One too large even then is kept as summary and events only. Both
    /// are counted (see [`Store::snapshots_cut`]).
    pub fn record(&mut self, mut snapshot: Snapshot) -> io::Result<()> {
        let mut json = serde_json::to_vec(&snapshot).map_err(io::Error::other)?;
        let whole = (json.len() as u64) < MAX_CHUNK_BYTES;
        if !whole {
            // What can go is the text, which is also what makes a snapshot
            // this large. It is put back for the summary.
            drop(std::mem::take(&mut json));
            let text = Text::take(&mut snapshot);
            let without = serde_json::to_vec(&snapshot).map_err(io::Error::other);
            text.put_back(&mut snapshot);
            json = without?;
        }
        let kept = (json.len() as u64) < MAX_CHUNK_BYTES;
        let number = snapshot.taken_at_ms / MINUTE_MS;
        let ended = self.minute.as_ref().is_some_and(|minute| {
            let full = minute.snapshots.raw_bytes() + json.len() as u64 >= MAX_CHUNK_BYTES;
            minute.number != number
                || minute.summary_samples >= MAX_PENDING
                || minute.events.items() >= MAX_RECORD_EVENTS
                || minute.events.raw_bytes() >= MAX_RECORD_EVENT_BYTES
                // One that is not kept takes no room among the snapshots.
                || (kept && full)
        });
        if ended {
            self.flush()?;
        }
        let minute = match &mut self.minute {
            Some(minute) => minute,
            empty => empty.insert(Minute::new(number)?),
        };
        // Summarized as it came, whatever is kept of it.
        minute.summarize(&snapshot)?;
        if kept {
            minute.keep(&json, snapshot.taken_at_ms)?;
            self.cut.without_text += u64::from(!whole);
        } else {
            self.cut.not_kept += 1;
        }
        Ok(())
    }

    /// How many snapshots this store was given that were too large to keep
    /// whole.
    pub fn snapshots_cut(&self) -> Cut {
        self.cut
    }

    /// How much this store has removed for its size, not its age, since
    /// it was opened.
    pub fn removed_for_size(&self) -> Removed {
        self.removed
    }

    /// Writes out the record in progress (snapshots, their rollup and their
    /// events), then applies retention and the size cap.
    ///
    /// If writing fails the snapshots of that record are gone: a recorder
    /// that cannot write (a full disk, say) must not hoard them in memory.
    pub fn flush(&mut self) -> io::Result<()> {
        let Some(minute) = self.minute.take() else {
            return Ok(());
        };
        let Some((first_ms, last_ms)) = minute.summary.taken() else {
            return Ok(());
        };
        // Each tier is written whether or not another could be: the summary
        // of a minute is worth having without its snapshots. The first
        // failure is what is reported.
        let mut results = Vec::new();
        if minute.snapshots.items() > 0 {
            let (start_ms, end_ms) = minute.kept;
            results.push(
                minute.snapshots.finish().and_then(|payload| {
                    self.backend.append(Tier::Full, start_ms, end_ms, &payload)
                }),
            );
        }
        if let Some(rollup) = minute.summary.finish() {
            // Filed under the start of its window, which is one interval
            // before the first snapshot, so that a question about any
            // moment in the window finds it.
            results.push(
                codec::encode(std::slice::from_ref(&rollup)).and_then(|payload| {
                    self.backend
                        .append(Tier::Rollup, rollup.start_ms, rollup.end_ms, &payload)
                }),
            );
        }
        if minute.events.items() > 0 {
            results.push(minute.events.finish().and_then(|payload| {
                self.backend
                    .append(Tier::Events, first_ms, last_ms, &payload)
            }));
        }
        results.push(self.enforce_limits(last_ms));
        results.into_iter().collect()
    }

    /// Applies retention as of `now_ms`, then the events' share of the
    /// size cap, then the cap, as one step for a backend that has such
    /// steps.
    fn enforce_limits(&mut self, now_ms: u64) -> io::Result<()> {
        self.backend.begin_removals()?;
        let outcome = self.remove_what_is_due(now_ms);
        let ended = self.backend.end_removals(outcome.is_ok());
        let removed = outcome?;
        ended?;
        self.removed.full_bytes += removed.full_bytes;
        self.removed.rollup_bytes += removed.rollup_bytes;
        self.removed.events_bytes += removed.events_bytes;
        Ok(())
    }

    /// What [`Store::enforce_limits`] removes. Returns what went for size.
    fn remove_what_is_due(&mut self, now_ms: u64) -> io::Result<Removed> {
        let cutoff = |retention: Duration| {
            now_ms.saturating_sub(u64::try_from(retention.as_millis()).unwrap_or(u64::MAX))
        };
        self.backend
            .prune(Tier::Full, cutoff(self.config.full_retention))?;
        self.backend
            .prune(Tier::Rollup, cutoff(self.config.rollup_retention))?;
        self.backend
            .prune(Tier::Events, cutoff(self.config.rollup_retention))?;

        let mut removed = Removed::default();
        // The records of events make way for newer ones, not snapshots
        // and summaries for them. Their size is asked for once: with
        // SQLite it is a sum over every record of them.
        let share = self.config.max_bytes / EVENTS_SHARE_OF_CAP;
        let mut events = self.backend.tier_bytes(Tier::Events)?;
        while events > share {
            let Some(freed) = self.backend.drop_oldest(Tier::Events)? else {
                break;
            };
            removed.events_bytes += freed;
            events = events.saturating_sub(freed);
        }
        // Over the cap, give up detail before summaries.
        for tier in Tier::ALL {
            while self.backend.size_bytes()? > self.config.max_bytes {
                let Some(freed) = self.backend.drop_oldest(tier)? else {
                    break;
                };
                match tier {
                    Tier::Full => removed.full_bytes += freed,
                    Tier::Rollup => removed.rollup_bytes += freed,
                    Tier::Events => removed.events_bytes += freed,
                }
            }
        }
        Ok(removed)
    }
}

/// One record in the making: the snapshots of (usually) a wall-clock
/// minute, compressed as they arrive, and what is summarized from them.
struct Minute {
    /// Minutes since the Unix epoch.
    number: u64,
    snapshots: codec::Writer,
    /// When the first and last of the snapshots kept in full were taken.
    kept: (u64, u64),
    summary: Summary,
    summary_samples: usize,
    /// The events of the snapshots, compressed as they arrive like the
    /// snapshots themselves.
    events: codec::Writer,
}

impl Minute {
    fn new(number: u64) -> io::Result<Self> {
        Ok(Self {
            number,
            snapshots: codec::Writer::new()?,
            kept: (u64::MAX, 0),
            summary: Summary::default(),
            summary_samples: 0,
            events: codec::Writer::new()?,
        })
    }

    /// Takes a snapshot into the summary and its events into the record.
    fn summarize(&mut self, snapshot: &Snapshot) -> io::Result<()> {
        self.summary.add(snapshot);
        self.summary_samples += 1;
        for event in &snapshot.events {
            let json = serde_json::to_vec(event).map_err(io::Error::other)?;
            self.events.push_json(&json)?;
        }
        Ok(())
    }

    /// Takes a snapshot, as it is to be stored, into the record.
    fn keep(&mut self, json: &[u8], taken_at_ms: u64) -> io::Result<()> {
        self.snapshots.push_json(json)?;
        self.kept = (self.kept.0.min(taken_at_ms), self.kept.1.max(taken_at_ms));
        Ok(())
    }
}

/// How much a store removed of each kind of record because of its size
/// (the cap, or for events their share of it) and not its age: the bytes
/// of the segment files, or with SQLite of the records. Counted when a
/// write's removals are done; a write that fails part of the way does not
/// count what it had removed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Removed {
    pub full_bytes: u64,
    pub rollup_bytes: u64,
    pub events_bytes: u64,
}

/// Snapshots that were too large to keep whole, by what became of them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Cut {
    /// Kept without command lines and processes' cgroup names.
    pub without_text: u64,
    /// Not kept; only their summaries and events were.
    pub not_kept: u64,
}

/// What the `proc` collector of a snapshot says that is stored without
/// its text.
const TEXT_LEFT_OUT: &str = "incomplete: this snapshot was too large to store whole, and is \
    stored without command lines and without the cgroup names of processes";

/// What [`Text::take`] took out of a snapshot, to be put back.
struct Text {
    /// Each process's command line and cgroup name, in the snapshot's
    /// order.
    processes: Vec<(Vec<String>, Option<String>)>,
    /// The reason the `proc` collector gave before, or `None` if it had no
    /// status and one was added at the end.
    proc_reason: Option<Option<String>>,
}

impl Text {
    /// Takes out of a snapshot the text that whoever runs processes
    /// chooses, and says so where a reader looks for what is missing.
    fn take(snapshot: &mut Snapshot) -> Self {
        let processes = snapshot.processes.iter_mut().map(|process| {
            // A process without a command line (a kernel thread) stays so.
            let mark = match process.cmdline.is_empty() {
                true => Vec::new(),
                false => vec!["\u{2026}".to_owned()],
            };
            let cmdline = std::mem::replace(&mut process.cmdline, mark);
            (cmdline, process.cgroup.take())
        });
        let processes = processes.collect();
        let collectors = &mut snapshot.capabilities.collectors;
        let proc_reason = match collectors.iter_mut().find(|status| status.name == "proc") {
            Some(status) => {
                let earlier = status.reason.take();
                status.reason = Some(match &earlier {
                    Some(earlier) => format!("{TEXT_LEFT_OUT}; before that, {earlier}"),
                    None => TEXT_LEFT_OUT.to_owned(),
                });
                Some(earlier)
            }
            None => {
                collectors.push(CollectorStatus {
                    name: "proc".to_owned(),
                    available: true,
                    reason: Some(TEXT_LEFT_OUT.to_owned()),
                });
                None
            }
        };
        Self {
            processes,
            proc_reason,
        }
    }

    /// Makes the snapshot what it was before [`Text::take`].
    fn put_back(self, snapshot: &mut Snapshot) {
        for (process, (cmdline, cgroup)) in snapshot.processes.iter_mut().zip(self.processes) {
            process.cmdline = cmdline;
            process.cgroup = cgroup;
        }
        let collectors = &mut snapshot.capabilities.collectors;
        match self.proc_reason {
            Some(earlier) => {
                if let Some(status) = collectors.iter_mut().find(|status| status.name == "proc") {
                    status.reason = earlier;
                }
            }
            None => {
                collectors.pop();
            }
        }
    }
}

/// Events found in a period, and how much could not be read.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct EventLog {
    /// Oldest first.
    pub events: Vec<Event>,
    /// Records of the period that were damaged and left out.
    pub damaged_records: usize,
    /// There were more events in the period than one query reads. Those
    /// here are from the records that start earliest.
    pub truncated: bool,
}

/// Read-only access to a history directory.
pub struct Reader {
    backend: Box<dyn Backend>,
    kind: BackendKind,
}

/// What a history directory currently holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StoreStats {
    pub backend: &'static str,
    /// Bytes the store occupies on disk, as its size cap counts them.
    pub disk_bytes: u64,
    pub full: TierStats,
    pub rollup: TierStats,
    pub events: TierStats,
}

impl Reader {
    /// Opens `dir`. Fails with [`io::ErrorKind::NotFound`] if it holds no
    /// history, and with [`io::ErrorKind::Unsupported`] if it holds history
    /// in a format this build cannot read.
    pub fn open(dir: &Path) -> io::Result<Self> {
        let kind = detect(dir)?.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("no history in {}", dir.display()),
            )
        })?;
        Ok(Self {
            backend: open_backend(dir, kind, false)?,
            kind,
        })
    }

    /// The state of the host at `at_ms`: the last snapshot taken at or
    /// before it or, where snapshots have aged out or cannot be read, the
    /// rollup whose window holds it. `None` if nothing was recorded around
    /// then: the nearest data is older than five minutes and than two of
    /// the sampling intervals in use at the time.
    pub fn at(&self, at_ms: u64) -> io::Result<Option<HistoryPoint>> {
        let fresh = |recorded_ms: u64, interval_ms: u64| {
            at_ms.saturating_sub(recorded_ms) <= STALE_AFTER_MS.max(interval_ms.saturating_mul(2))
        };

        let mut damaged = None;
        if let Some(record) = self.backend.latest_at(Tier::Full, at_ms)? {
            match Self::latest_snapshot(&record.payload, at_ms) {
                Ok(snapshot) => {
                    let snapshot = snapshot
                        .filter(|snapshot| fresh(snapshot.taken_at_ms, snapshot.interval_ms));
                    if let Some(snapshot) = snapshot {
                        return Ok(Some(HistoryPoint {
                            requested_ms: at_ms,
                            resolution: Resolution::Full,
                            snapshot: Some(snapshot),
                            rollup: None,
                        }));
                    }
                }
                // The summary of that minute may still be readable.
                Err(error) => damaged = Some(error),
            }
        }
        // A window begins just after its start: the snapshot taken at that
        // very millisecond is the last of the window before.
        if let Some(record) = self
            .backend
            .latest_at(Tier::Rollup, at_ms.saturating_sub(1))?
        {
            let (mut rollups, _) =
                codec::decode_within::<Rollup>(&record.payload, MAX_ROLLUP_RECORD_BYTES)?;
            let rollup = rollups.pop();
            let covers = |rollup: &Rollup| {
                // A window is at least as long as one sampling interval.
                fresh(rollup.end_ms, rollup.end_ms.saturating_sub(rollup.start_ms))
            };
            if let Some(rollup) = rollup.filter(covers) {
                return Ok(Some(HistoryPoint {
                    requested_ms: at_ms,
                    resolution: Resolution::Rollup,
                    snapshot: None,
                    rollup: Some(rollup),
                }));
            }
        }
        match damaged {
            Some(error) => Err(error),
            None => Ok(None),
        }
    }

    /// The last snapshot of a record taken at or before `at_ms`. Only that
    /// one is read in full; of the others, only when they were taken.
    fn latest_snapshot(payload: &[u8], at_ms: u64) -> io::Result<Option<Snapshot>> {
        #[derive(serde::Deserialize)]
        struct Taken {
            taken_at_ms: u64,
        }
        let text = codec::decompress(payload, codec::MAX_DECODED_BYTES)?;
        let mut latest: Option<(u64, &[u8])> = None;
        for line in codec::lines(&text) {
            let Taken { taken_at_ms } = codec::parse(line)?;
            let later = latest.is_none_or(|(found, _)| taken_at_ms >= found);
            if taken_at_ms <= at_ms && later {
                latest = Some((taken_at_ms, line));
            }
        }
        latest.map(|(_, line)| codec::parse(line)).transpose()
    }

    /// Events that happened in `from_ms..=to_ms`. A damaged record is left
    /// out and counted, so that one bad minute does not hide a week.
    ///
    /// A period that holds more than a reader should take into memory at
    /// once (tens of megabytes of events) is answered with the events of
    /// the records that start earliest, marked as cut short.
    pub fn events(&self, from_ms: u64, to_ms: u64) -> io::Result<EventLog> {
        self.events_within(from_ms, to_ms, MAX_EVENT_QUERY_BYTES)
    }

    fn events_within(&self, from_ms: u64, to_ms: u64, budget: u64) -> io::Result<EventLog> {
        let mut log = EventLog::default();
        let mut left = budget;
        self.backend
            .range(Tier::Events, from_ms, to_ms, &mut |record| {
                let Ok((events, size)) = Self::events_of(&record.payload) else {
                    log.damaged_records += 1;
                    return Ok(true);
                };
                // Short events take more once read than as text.
                let held = (events.len() * size_of::<Event>()) as u64;
                let cost = size.max(held);
                if cost > left {
                    log.truncated = true;
                    return Ok(false);
                }
                left -= cost;
                log.events.extend(
                    events
                        .into_iter()
                        .filter(|event| (from_ms..=to_ms).contains(&event.at_ms)),
                );
                Ok(true)
            })?;
        log.events.sort_by_key(|event| event.at_ms);
        Ok(log)
    }

    /// The events of one record and their size as text.
    fn events_of(payload: &[u8]) -> io::Result<(Vec<Event>, u64)> {
        let text = codec::decompress(payload, MAX_EVENT_RECORD_BYTES)?;
        let mut events = Vec::new();
        for line in codec::lines(&text) {
            // Reading an event takes several times its length for a
            // moment, whatever is in it.
            if line.len() > MAX_EVENT_LINE_BYTES {
                return Err(codec::invalid("an event is longer than any written here"));
            }
            events.push(codec::parse(line)?);
        }
        Ok((events, text.len() as u64))
    }

    pub fn stats(&self) -> io::Result<StoreStats> {
        Ok(StoreStats {
            backend: self.kind.name(),
            disk_bytes: self.backend.size_bytes()?,
            full: self.backend.stats(Tier::Full)?,
            rollup: self.backend.stats(Tier::Rollup)?,
            events: self.backend.stats(Tier::Events)?,
        })
    }
}

/// Makes `dir`, with any missing parents, a directory only its owner can
/// use, after checking that no other user is in a position to redirect or
/// replace any part of the path to it.
///
/// Refused: a symbolic link on the path made by another user; a directory
/// on the real path owned by another user; one that everybody may write to
/// without the sticky bit (as `/tmp` has); and `dir` itself being a link.
/// Members of a group that may write to a directory on the path are
/// trusted, as they are with everything else below it.
fn private_dir(dir: &Path) -> io::Result<()> {
    let dir = std::path::absolute(dir)?;
    let me = rustix::process::geteuid().as_raw();
    let ours = |uid: u32| uid == 0 || uid == me;
    let refuse = |path: &Path, why: &str| {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{} {why}; history is not kept there", path.display()),
        )
    };

    // What is missing is made one directory at a time, with the path
    // checked again before each. Made all at once, a link that someone put
    // where a directory was about to be made would be followed. Checked
    // first, whatever is found there is refused unless it is ours: what
    // passed the checks cannot be replaced by anyone else, and what was
    // just made is ours inside a directory that passed them.
    let mut rounds = dir.components().count() + 8;
    loop {
        // The path as given, as far as it exists.
        let mut existing = PathBuf::new();
        let mut missing = None;
        let mut prefix = PathBuf::new();
        for part in dir.components() {
            prefix.push(part);
            match fs::symlink_metadata(&prefix) {
                Ok(found) if found.file_type().is_symlink() && !ours(found.uid()) => {
                    return Err(refuse(&prefix, "is a symbolic link made by another user"));
                }
                Ok(_) => existing.clone_from(&prefix),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    missing = Some(prefix);
                    break;
                }
                Err(error) => return Err(error),
            }
        }
        // Where that really is.
        let mut prefix = PathBuf::new();
        for part in existing.canonicalize()?.components() {
            prefix.push(part);
            let found = fs::symlink_metadata(&prefix)?;
            let open_to_all = found.mode() & 0o002 != 0 && found.mode() & 0o1000 == 0;
            if !ours(found.uid()) {
                return Err(refuse(&prefix, "belongs to another user"));
            }
            if open_to_all {
                return Err(refuse(&prefix, "can be rearranged by any user"));
            }
        }
        let Some(missing) = missing else {
            break;
        };
        rounds -= 1;
        if rounds == 0 {
            return Err(refuse(&missing, "keeps appearing and vanishing"));
        }
        match fs::DirBuilder::new().mode(0o700).create(&missing) {
            Ok(()) => {}
            // Something was put there since the look above. The next round
            // says whether it may stay.
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }

    let found = fs::symlink_metadata(&dir)?;
    if found.file_type().is_symlink() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is a symbolic link", dir.display()),
        ));
    }
    if found.uid() != me {
        return Err(refuse(&dir, "belongs to another user"));
    }
    // A directory that already existed keeps the mode it had.
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))
}

/// Refuses what another user made. Nothing of the kind can appear inside a
/// directory that is ours alone; in one that was not always ours, something
/// may have been left.
pub(crate) fn ours_alone(found: &fs::Metadata, path: &Path) -> io::Result<()> {
    if found.uid() == rustix::process::geteuid().as_raw() {
        return Ok(());
    }
    Err(io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!("{} belongs to another user", path.display()),
    ))
}

/// Which backend, if any, has data in `dir`. An error if it is one this
/// build was made without.
fn detect(dir: &Path) -> io::Result<Option<BackendKind>> {
    if dir.join(SQLITE_FILE).is_file() {
        #[cfg(feature = "sqlite")]
        return Ok(Some(BackendKind::Sqlite));
        #[cfg(not(feature = "sqlite"))]
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!(
                "{} holds history in the sqlite format, which this build of tmcore cannot read",
                dir.display()
            ),
        ));
    }
    Ok(segments::Segments::exists_in(dir).then_some(BackendKind::Segments))
}

fn open_backend(dir: &Path, kind: BackendKind, write: bool) -> io::Result<Box<dyn Backend>> {
    Ok(match kind {
        BackendKind::Segments => Box::new(segments::Segments::open(dir, write)?),
        #[cfg(feature = "sqlite")]
        BackendKind::Sqlite => Box::new(sqlite::Sqlite::open(dir, write)?),
    })
}

#[cfg(test)]
mod tests;
