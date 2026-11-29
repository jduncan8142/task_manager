// SPDX-License-Identifier: GPL-3.0-or-later
//! History on disk: full snapshots for a day, one-minute rollups and events
//! for a week, under a hard size cap.
//!
//! A [`Store`] is the single writer. It buffers the snapshots of the current
//! wall-clock minute and, when the minute ends, writes them as one compressed
//! chunk together with their [`Rollup`](tm_schema::Rollup) and events. A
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
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Serialize;
use tm_schema::{Event, HistoryPoint, Resolution, Rollup, Snapshot};

use backend::Backend;
pub use backend::{Tier, TierStats};
pub use rollup::summarize;

pub const DEFAULT_FULL_RETENTION: Duration = Duration::from_secs(24 * 3600);
pub const DEFAULT_ROLLUP_RETENTION: Duration = Duration::from_secs(7 * 24 * 3600);
pub const DEFAULT_MAX_BYTES: u64 = 512 << 20;

const MINUTE_MS: u64 = 60_000;
/// Open flag: fail rather than follow a symbolic link at the final path.
pub(crate) const NOFOLLOW: i32 = rustix::fs::OFlags::NOFOLLOW.bits() as i32;
/// How old the nearest stored data may be and still answer a query. Beyond
/// this the recorder was evidently not running at the time asked about.
const STALE_AFTER_MS: u64 = 5 * MINUTE_MS;
/// Flushes a chunk even if the minute never changes (a stuck clock), so the
/// buffer cannot grow without bound.
const MAX_PENDING: usize = 1024;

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
    /// How long full snapshots are kept.
    pub full_retention: Duration,
    /// How long rollups and events are kept.
    pub rollup_retention: Duration,
    /// Disk space the store may use. When it is exceeded the oldest data
    /// goes, full snapshots first. Data goes in the backend's unit of
    /// removal and the newest unit of each tier always stays, so a cap
    /// smaller than that (with segment files: an hour of snapshots and a
    /// day of rollups) cannot be met.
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
    /// Snapshots of the minute in progress.
    pending: Vec<Snapshot>,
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
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&config.dir)?;
        // Someone who can write to the parent directory could point a link
        // at a directory of the user's choosing. Not following it here, and
        // owner-only permissions from here down, keep everything inside.
        if fs::symlink_metadata(&config.dir)?.file_type().is_symlink() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} is a symbolic link", config.dir.display()),
            ));
        }
        // A directory that already existed keeps the mode it had.
        fs::set_permissions(&config.dir, fs::Permissions::from_mode(0o700))?;

        let lock = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(NOFOLLOW)
            .open(config.dir.join("lock"))?;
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

        if let Some(existing) = detect(&config.dir)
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
            pending: Vec::new(),
            _lock: lock,
        })
    }

    /// Adds a snapshot. Snapshots are written out when their minute ends;
    /// call [`Store::flush`] before exiting to keep the last ones.
    pub fn record(&mut self, snapshot: Snapshot) -> io::Result<()> {
        let minute = |snapshot: &Snapshot| snapshot.taken_at_ms / MINUTE_MS;
        let new_minute = self
            .pending
            .first()
            .is_some_and(|first| minute(first) != minute(&snapshot));
        if new_minute || self.pending.len() >= MAX_PENDING {
            self.flush()?;
        }
        self.pending.push(snapshot);
        Ok(())
    }

    /// Writes out the buffered snapshots, their rollup and their events,
    /// then applies retention and the size cap.
    ///
    /// If writing fails the buffered snapshots are gone: a recorder that
    /// cannot write (a full disk, say) must not hoard them in memory.
    pub fn flush(&mut self) -> io::Result<()> {
        let mut chunk = std::mem::take(&mut self.pending);
        // In time order even if the clock stepped back within the minute.
        chunk.sort_by_key(|snapshot| snapshot.taken_at_ms);
        let (Some(first), Some(last)) = (chunk.first(), chunk.last()) else {
            return Ok(());
        };
        let (start_ms, end_ms) = (first.taken_at_ms, last.taken_at_ms);

        self.backend
            .append(Tier::Full, start_ms, end_ms, &codec::encode(&chunk)?)?;
        if let Some(rollup) = summarize(&chunk) {
            self.backend
                .append(Tier::Rollup, start_ms, end_ms, &codec::encode(&[rollup])?)?;
        }
        let events: Vec<&Event> = chunk.iter().flat_map(|snapshot| &snapshot.events).collect();
        if !events.is_empty() {
            self.backend
                .append(Tier::Events, start_ms, end_ms, &codec::encode(&events)?)?;
        }
        self.enforce_limits(end_ms)
    }

    /// Applies retention as of `now_ms`, then the size cap.
    fn enforce_limits(&mut self, now_ms: u64) -> io::Result<()> {
        let cutoff = |retention: Duration| {
            now_ms.saturating_sub(u64::try_from(retention.as_millis()).unwrap_or(u64::MAX))
        };
        self.backend
            .prune(Tier::Full, cutoff(self.config.full_retention))?;
        self.backend
            .prune(Tier::Rollup, cutoff(self.config.rollup_retention))?;
        self.backend
            .prune(Tier::Events, cutoff(self.config.rollup_retention))?;

        // Over the cap, give up detail before summaries.
        for tier in Tier::ALL {
            while self.backend.size_bytes()? > self.config.max_bytes {
                if !self.backend.drop_oldest(tier)? {
                    break;
                }
            }
        }
        Ok(())
    }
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
    /// history.
    pub fn open(dir: &Path) -> io::Result<Self> {
        let kind = detect(dir).ok_or_else(|| {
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
    /// before it or, where snapshots have aged out, the rollup of that
    /// minute. `None` if nothing was recorded around then.
    pub fn at(&self, at_ms: u64) -> io::Result<Option<HistoryPoint>> {
        let fresh = |recorded_ms: u64| at_ms.saturating_sub(recorded_ms) <= STALE_AFTER_MS;

        if let Some(record) = self.backend.latest_at(Tier::Full, at_ms)? {
            let snapshot = codec::decode::<Snapshot>(&record.payload)?
                .into_iter()
                .filter(|snapshot| snapshot.taken_at_ms <= at_ms)
                .max_by_key(|snapshot| snapshot.taken_at_ms);
            if let Some(snapshot) = snapshot.filter(|snapshot| fresh(snapshot.taken_at_ms)) {
                return Ok(Some(HistoryPoint {
                    requested_ms: at_ms,
                    resolution: Resolution::Full,
                    snapshot: Some(snapshot),
                    rollup: None,
                }));
            }
        }
        if let Some(record) = self.backend.latest_at(Tier::Rollup, at_ms)? {
            let rollup = codec::decode::<Rollup>(&record.payload)?.pop();
            if let Some(rollup) = rollup.filter(|rollup| fresh(rollup.end_ms)) {
                return Ok(Some(HistoryPoint {
                    requested_ms: at_ms,
                    resolution: Resolution::Rollup,
                    snapshot: None,
                    rollup: Some(rollup),
                }));
            }
        }
        Ok(None)
    }

    /// Events that happened in `from_ms..=to_ms`, oldest first.
    pub fn events(&self, from_ms: u64, to_ms: u64) -> io::Result<Vec<Event>> {
        let mut events = Vec::new();
        for record in self.backend.range(Tier::Events, from_ms, to_ms)? {
            events.extend(
                codec::decode::<Event>(&record.payload)?
                    .into_iter()
                    .filter(|event| (from_ms..=to_ms).contains(&event.at_ms)),
            );
        }
        events.sort_by_key(|event| event.at_ms);
        Ok(events)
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

/// Which backend, if any, has data in `dir`.
fn detect(dir: &Path) -> Option<BackendKind> {
    #[cfg(feature = "sqlite")]
    if sqlite::Sqlite::exists_in(dir) {
        return Some(BackendKind::Sqlite);
    }
    segments::Segments::exists_in(dir).then_some(BackendKind::Segments)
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
