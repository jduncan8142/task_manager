// SPDX-License-Identifier: GPL-3.0-or-later
//! History on disk: full snapshots for a day, one-minute rollups and events
//! for a week, under a size cap.
//!
//! A [`Store`] is the single writer. It compresses snapshots as they
//! arrive and writes them, with their events, as one record each time a
//! stretch of the wall clock ends ([`Config::write_every`], a minute
//! unless set shorter). When the minute ends it writes the minute's
//! [`Rollup`](tm_schema::Rollup) as well. A [`Reader`] answers questions
//! about the past and may run in another process while the store writes;
//! it sees everything that has been written.
//!
//! The directory and everything in it is readable by its owner only: it
//! holds command lines.

mod backend;
mod codec;
mod rollup;
mod segments;
mod series;

use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Serialize;
use tm_schema::limits::MAX_HISTORY_EVENTS;
use tm_schema::{Event, HistoryPoint, Resolution, Rollup, Series, Snapshot};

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
/// How often snapshots and events are written unless asked otherwise, and
/// the longest that can be asked for: a rollup is of a minute, and is
/// written when its minute ends.
pub const DEFAULT_WRITE_EVERY: Duration = Duration::from_secs(60);
/// The shortest [`Config::write_every`]. Writing more often costs disk
/// more than anything: each record is compressed by itself, and snapshots
/// compress well only against the ones before them in the same record.
/// What each setting costs was measured (`measure.rs`, and ADR 0003).
pub const MIN_WRITE_EVERY: Duration = Duration::from_secs(10);
/// What [`Config::write_every`] may be: the lengths from
/// [`MIN_WRITE_EVERY`] to [`DEFAULT_WRITE_EVERY`] that divide a minute.
/// A record is cut at the end of every minute as well, so any other
/// length would write up to one record more a minute, about as many as
/// the next shorter of these or more, while losing more to a kill.
pub const WRITE_EVERY: [Duration; 6] = [
    Duration::from_secs(10),
    Duration::from_secs(12),
    Duration::from_secs(15),
    Duration::from_secs(20),
    Duration::from_secs(30),
    Duration::from_secs(60),
];
const _: () = assert!(
    WRITE_EVERY[0].as_secs() == MIN_WRITE_EVERY.as_secs()
        && WRITE_EVERY[WRITE_EVERY.len() - 1].as_secs() == DEFAULT_WRITE_EVERY.as_secs()
);

const MINUTE_MS: u64 = 60_000;
/// How far back from its newest snapshot a store that is opened looks
/// for snapshots without a rollup, to make their rollups again
/// ([`Rebuilt`]). A bound on what a start costs: it reads the snapshots
/// of at most this long, however much is missing.
const REBUILD_AT_MOST_MS: u64 = 10 * MINUTE_MS;
/// How much of those snapshots, counted as text, it reads at most: no
/// record is begun once this much has been read. Ten minutes bound the
/// work only where snapshots are of an ordinary size; a machine made to
/// look very large can fill a record with every sample. Reading took
/// three to six milliseconds a mebibyte where it was measured (ADR
/// 0003), and this is a bound on what is read, not on time.
const REBUILD_AT_MOST_BYTES: u64 = 256 << 20;
/// How much of the reason is kept when not all of it could be made.
const REBUILD_FAILED_AT_MOST_CHARS: usize = 200;
/// What a history in the SQLite format was made of: the database, its
/// write-ahead log and the index of that log. The log can outlive the
/// database, and holds its newest pages.
const SQLITE_FILES: [&str; 3] = ["history.sqlite", "history.sqlite-wal", "history.sqlite-shm"];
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

#[derive(Debug, Clone)]
pub struct Config {
    pub dir: PathBuf,
    /// How long full snapshots are kept at least. Segment files go whole,
    /// so about an hour longer at most.
    pub full_retention: Duration,
    /// How long rollups and events are kept at least; with segment files
    /// about a day longer at most.
    pub rollup_retention: Duration,
    /// Disk space the store may use. When it is exceeded the oldest data
    /// goes, full snapshots first. What is being written stays (per tier
    /// a segment file of up to 8 MiB and one record), and that is how far
    /// the store can be over. The
    /// records of events may use an eighth of it
    /// ([`EVENTS_SHARE_OF_CAP`]): past that the oldest events go, whatever
    /// room is left.
    pub max_bytes: u64,
    /// How often snapshots and events are written: when the first
    /// snapshot of a later stretch of this length arrives, counted from
    /// the Unix epoch. One of [`WRITE_EVERY`]; the default is the
    /// longest, a minute. What is not yet
    /// written is what a kill or a power cut loses. The one-minute rollup
    /// is written when its minute ends, whatever this is.
    pub write_every: Duration,
}

impl Config {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            full_retention: DEFAULT_FULL_RETENTION,
            rollup_retention: DEFAULT_ROLLUP_RETENTION,
            max_bytes: DEFAULT_MAX_BYTES,
            write_every: DEFAULT_WRITE_EVERY,
        }
    }
}

/// The writer. At most one exists per directory, across all processes.
pub struct Store {
    backend: Box<dyn Backend>,
    config: Config,
    /// [`Config::write_every`] in milliseconds.
    write_every_ms: u64,
    /// The rollup in progress.
    minute: Option<Minute>,
    /// The record of snapshots and the record of events in progress.
    chunk: Option<Chunk>,
    cut: Cut,
    removed: Removed,
    rebuilt: Rebuilt,
    /// Held for as long as the store lives; the lock goes when it closes.
    lock: File,
    lock_path: PathBuf,
    /// Writes that went through, of any tier (see [`Store::written`]).
    written: u64,
}

impl Store {
    /// Opens the directory for writing, creating it if needed.
    ///
    /// Fails with [`io::ErrorKind::WouldBlock`] if another store has it
    /// open, with [`io::ErrorKind::Unsupported`] if it holds history
    /// in the SQLite format, which is no longer read, and with
    /// [`io::ErrorKind::InvalidInput`], before anything is made, if
    /// [`Config::write_every`] is not one of [`WRITE_EVERY`].
    pub fn open(config: Config) -> io::Result<Self> {
        if !WRITE_EVERY.contains(&config.write_every) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "history is written every 10, 12, 15, 20, 30 or 60 seconds, not every {:?}",
                    config.write_every
                ),
            ));
        }
        // One of six, so it fits and is not zero.
        let write_every_ms = config.write_every.as_millis() as u64;
        // What is refused here is refused on purpose, and starting again
        // meets the same until someone changes it: such an error is
        // marked (see [`is_refusal`]). An error the system raised, as a
        // home directory not yet mounted can, is not.
        private_dir(&config.dir).map_err(refusal)?;
        // Before the lock is made, so that a directory refused for what
        // it holds gets no lock file in it.
        // It marks its own refusals; what the system raised it does not.
        detect(&config.dir)?;

        let lock_path = config.dir.join("lock");
        let not_a_file = || {
            marked(
                io::ErrorKind::InvalidInput,
                format!("{} is not a regular file", lock_path.display()),
            )
        };
        // Without waiting: a FIFO by its name would otherwise hold the
        // open until something read it.
        let lock = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(NOFOLLOW | rustix::fs::OFlags::NONBLOCK.bits() as i32)
            .open(&lock_path)
            .map_err(|error| {
                let errno = error.raw_os_error();
                if errno == Some(rustix::io::Errno::LOOP.raw_os_error()) {
                    marked(
                        io::ErrorKind::InvalidInput,
                        format!("{} is a symbolic link", lock_path.display()),
                    )
                } else if errno == Some(rustix::io::Errno::ISDIR.raw_os_error())
                    || errno == Some(rustix::io::Errno::NXIO.raw_os_error())
                {
                    not_a_file()
                } else {
                    error
                }
            })?;
        if !lock.metadata()?.is_file() {
            return Err(not_a_file());
        }
        ours_alone(&lock.metadata()?, &lock_path).map_err(refusal)?;
        rustix::fs::flock(&lock, rustix::fs::FlockOperation::NonBlockingLockExclusive).map_err(
            |errno| {
                if errno == rustix::io::Errno::WOULDBLOCK {
                    marked(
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
        let backend = open_backend(&config.dir, true).map_err(refusal)?;

        let mut store = Self {
            backend,
            lock_path,
            written: 0,
            config,
            write_every_ms,
            minute: None,
            chunk: None,
            cut: Cut::default(),
            removed: Removed::default(),
            rebuilt: Rebuilt::default(),
            lock,
        };
        // What an unclean stop left without its rollup or its events is
        // made again from the snapshots that were written. A history that
        // cannot be mended is still one that can be added to, so a
        // failure here is kept to be reported and is not this call's.
        let reasons = match store.rebuild(REBUILD_AT_MOST_BYTES) {
            Ok(reasons) => reasons,
            Err(error) => vec![error],
        };
        if !reasons.is_empty() {
            // A reason can quote a record that could not be read, at any
            // length: the start of each is enough to say. Each is said,
            // so that one going wrong does not hide another.
            let why: Vec<String> = reasons
                .iter()
                .map(|error| {
                    let mut why = error.to_string();
                    if let Some((cut, _)) = why.char_indices().nth(REBUILD_FAILED_AT_MOST_CHARS) {
                        why.truncate(cut);
                        why.push_str("...");
                    }
                    why
                })
                .collect();
            store.rebuilt.failed = Some(why.join("; "));
        }
        Ok(store)
    }

    /// What this store made again when it was opened.
    pub fn rebuilt(&self) -> &Rebuilt {
        &self.rebuilt
    }

    /// Makes again what a stop without a flush left out, from the
    /// snapshots that were written before it: the rollups of the minutes
    /// after the newest rollup, and the newest record's events if they
    /// are in no record of events. A record of snapshots is written
    /// before its events, and those before the rollup, so a kill or a
    /// power cut can leave snapshots without either. Counts into
    /// [`Store::rebuilt`] as it goes.
    ///
    /// After a stop that wrote everything the newest rollup reaches as
    /// far as the newest snapshots, and this reads nothing but where the
    /// two end. Otherwise it reads no further back than
    /// [`REBUILD_AT_MOST_MS`] and begins no record once it has read
    /// `at_most_bytes` of text; what it then leaves undone it returns,
    /// one reason for each kind of thing that went wrong, after writing
    /// what it made. An error is what stopped it before it could make
    /// anything.
    fn rebuild(&mut self, at_most_bytes: u64) -> io::Result<Vec<io::Error>> {
        let Some(newest) = self.backend.newest(Tier::Full)? else {
            return Ok(Vec::new());
        };
        // The latest end of the rollups written last, not the end of the
        // one with the latest start: what this writes must be seen by the
        // next start whatever the times of a rollup before it say.
        let summarized = self.backend.latest_end(Tier::Rollup)?;
        if summarized.is_some_and(|end_ms| end_ms >= newest.1) {
            return Ok(Vec::new());
        }
        if newest.1 < newest.0 {
            // No recorder wrote that. Nothing made from it could be told
            // from missing at the next start, which would make it again.
            return Err(io::Error::other(
                "the newest record of snapshots ends before it begins",
            ));
        }
        // Snapshots later than the newest rollup have none. No further
        // back than the bound, and then from the start of a minute, so
        // that no rollup is made of the end of one.
        let after = summarized.map_or(0, |end_ms| end_ms.saturating_add(1));
        let bound = newest.1.saturating_sub(REBUILD_AT_MOST_MS);
        let from_ms = if after < bound {
            bound.div_ceil(MINUTE_MS) * MINUTE_MS
        } else {
            after
        };

        let mut rollups = Vec::new();
        let mut minute: Option<Minute> = None;
        // The events of the newest record of snapshots.
        let mut events = Vec::new();
        let mut unread = None;
        let (mut read_bytes, mut left_unread) = (0u64, false);
        self.backend
            .range(Tier::Full, from_ms, u64::MAX, &mut |record| {
                if read_bytes >= at_most_bytes {
                    left_unread = true;
                    return Ok(false);
                }
                // Read through first, to its checksum: a rollup is kept
                // a week and has a checksum of its own, so none is made
                // from a damaged record. That one is passed over whole,
                // and the ones after it can still have their rollups.
                let whole =
                    codec::check(&record.payload, codec::MAX_DECODED_BYTES, &mut read_bytes);
                if let Err(error) = whole {
                    // A record larger than its tier allows comes unread
                    // (see Backend::range), which says nothing of damage.
                    let error = if record.payload.is_empty() {
                        io::Error::new(
                            io::ErrorKind::InvalidData,
                            "a record of snapshots is larger than a record may be",
                        )
                    } else {
                        error
                    };
                    unread.get_or_insert(error);
                    return Ok(true);
                }
                // Then one snapshot at a time. Held at once: the record
                // as stored; one snapshot of it as text, as read, and
                // what the minute's summary copies of it (each process's
                // name, command line and cgroup); the events of the
                // record; the rollups made so far. A record whose text
                // is not snapshots is passed over from where it is not.
                let read = snapshots_of(&record.payload, &mut |snapshot| {
                    if snapshot.taken_at_ms >= from_ms {
                        let number = snapshot.taken_at_ms / MINUTE_MS;
                        if minute.as_ref().is_some_and(|open| open.number != number) {
                            rollups.extend(minute.take().and_then(|done| done.summary.finish()));
                        }
                        minute
                            .get_or_insert_with(|| Minute::new(number))
                            .summarize(&snapshot);
                    }
                    if record.start_ms == newest.0 {
                        events.extend(snapshot.events);
                    }
                });
                if let Err(error) = read {
                    unread.get_or_insert(error);
                }
                Ok(true)
            })?;

        // The events of the newest record of snapshots first, as a
        // recorder writes them: a record of events is written after its
        // snapshots, so only the newest can be without one. A record of
        // events that ends no earlier than these snapshots begin is
        // theirs.
        // Each tier is written whether or not the other could be, as in
        // a flush: the first failure is kept and said at the end.
        let mut unwritten = None;
        let recorded = self.backend.latest_end(Tier::Events)?;
        if !events.is_empty() && recorded.is_none_or(|end_ms| end_ms < newest.0) {
            let written = codec::encode(&events).and_then(|payload| {
                self.backend
                    .append(Tier::Events, newest.0, newest.1, &payload)
            });
            match written {
                Ok(()) => self.rebuilt.events += 1,
                Err(error) => unwritten = Some(error),
            }
        }
        rollups.extend(minute.and_then(|done| done.summary.finish()));
        for rollup in rollups {
            let written = codec::encode(std::slice::from_ref(&rollup)).and_then(|payload| {
                self.backend
                    .append(Tier::Rollup, rollup.start_ms, rollup.end_ms, &payload)
            });
            match written {
                Ok(()) => self.rebuilt.rollups += 1,
                Err(error) => {
                    // In order, so that the next start goes on from the
                    // last one written.
                    unwritten.get_or_insert(error);
                    break;
                }
            }
        }
        let mut reasons: Vec<io::Error> = unwritten.into_iter().chain(unread).collect();
        if left_unread {
            reasons.push(io::Error::other(format!(
                "the snapshots without a summary are more than {} MiB as text; those after \
                 the first {} MiB were left as they are",
                at_most_bytes >> 20,
                read_bytes >> 20
            )));
        }
        Ok(reasons)
    }

    /// Adds a snapshot. Snapshots and their events are written out when
    /// their stretch of [`Config::write_every`] ends, and the rollup when
    /// its minute ends; call [`Store::flush`] before exiting to keep the
    /// last ones.
    ///
    /// A snapshot too large for a record is kept without its command lines
    /// and its processes' cgroup names, and says so in its `proc`
    /// collector's status; its summary and events are of the whole of it.
    /// One too large even then is kept as summary and events only. Both
    /// are counted (see [`Store::snapshots_cut`]).
    ///
    /// The snapshot is borrowed mutably only to take its text out while
    /// the copy without it is made, and is as it was when this returns,
    /// so that a caller can go on to share it (the live ring) without a
    /// copy of its own.
    ///
    /// Refused, with [`io::ErrorKind::InvalidInput`] and nothing kept or
    /// summarized: a snapshot without a `proc` collector, whose status is
    /// where a cut is said, and one with more collectors than a reader
    /// accepts. `tmcore`'s sampler makes neither.
    pub fn record(&mut self, snapshot: &mut Snapshot) -> io::Result<()> {
        let collectors = &snapshot.capabilities.collectors;
        if collectors.len() > tm_schema::limits::MAX_COLLECTORS {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "a snapshot with {} collectors is more than a reader accepts ({})",
                    collectors.len(),
                    tm_schema::limits::MAX_COLLECTORS
                ),
            ));
        }
        if !collectors.iter().any(|status| status.name == "proc") {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a snapshot without a `proc` collector is not recorded",
            ));
        }
        let mut json = serde_json::to_vec(&snapshot).map_err(io::Error::other)?;
        let whole = (json.len() as u64) < MAX_CHUNK_BYTES;
        if !whole {
            // What can go is the text, which is also what makes a snapshot
            // this large. It is put back for the summary.
            drop(std::mem::take(&mut json));
            let text = Text::take(snapshot);
            let without = serde_json::to_vec(&*snapshot).map_err(io::Error::other);
            text.put_back(snapshot);
            json = without?;
        }
        let kept = (json.len() as u64) < MAX_CHUNK_BYTES;
        let number = snapshot.taken_at_ms / MINUTE_MS;
        let stretch = snapshot.taken_at_ms / self.write_every_ms;
        // What ends the rollup with the record: a new minute, a clock
        // that stands still, and a record that is full, so that a minute
        // too large for one record has a rollup for each.
        let ended = self
            .minute
            .as_ref()
            .is_some_and(|minute| minute.number != number || minute.samples >= MAX_PENDING)
            || self.chunk.as_ref().is_some_and(|chunk| {
                let full = chunk.snapshots.raw_bytes() + json.len() as u64 >= MAX_CHUNK_BYTES;
                chunk.events.items() >= MAX_RECORD_EVENTS
                    || chunk.events.raw_bytes() >= MAX_RECORD_EVENT_BYTES
                    // One that is not kept takes no room among the snapshots.
                    || (kept && full)
            });
        if ended {
            self.flush()?;
        } else if self
            .chunk
            .as_ref()
            .is_some_and(|chunk| chunk.stretch != stretch)
        {
            // The minute goes on, and its rollup with it.
            self.write_chunk()?;
        }
        let minute = match &mut self.minute {
            Some(minute) => minute,
            empty => empty.insert(Minute::new(number)),
        };
        let chunk = match &mut self.chunk {
            Some(chunk) => chunk,
            empty => empty.insert(Chunk::new(stretch)?),
        };
        // Summarized as it came, whatever is kept of it.
        minute.summarize(snapshot);
        chunk.note(snapshot)?;
        if kept {
            chunk.keep(&json, snapshot.taken_at_ms)?;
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

    /// Writes out what is in progress (snapshots, their events, then the
    /// rollup of the minute so far), then applies retention and the size
    /// cap.
    ///
    /// If writing fails what was to be written is gone: a recorder that
    /// cannot write (a full disk, say) must not hoard it in memory. When
    /// it is [`Store::record`] that meets the failure, the snapshot it
    /// was given is gone as well, and is in no record and no rollup.
    pub fn flush(&mut self) -> io::Result<()> {
        let chunk = self.chunk.take();
        let minute = self.minute.take();
        let now_ms = match (&chunk, &minute) {
            (Some(chunk), _) => chunk.taken.1,
            (None, Some(minute)) => match minute.summary.taken() {
                Some((_, last_ms)) => last_ms,
                None => return Ok(()),
            },
            (None, None) => return Ok(()),
        };
        // Each tier is written whether or not another could be: the summary
        // of a minute is worth having without its snapshots. The first
        // failure is what is reported. The rollup goes last, after the
        // snapshots and their events: a rollup that reaches as far as the
        // newest snapshots then says that a stop left nothing out, and
        // the next store to open need read no record to know it
        // ([`Store::rebuild`]).
        let (snapshots, events) = match chunk {
            Some(chunk) => chunk.finish(),
            None => (None, None),
        };
        let mut results = Vec::new();
        results.extend(snapshots.map(|record| self.append(Tier::Full, record)));
        results.extend(events.map(|record| self.append(Tier::Events, record)));
        if let Some(rollup) = minute.and_then(|minute| minute.summary.finish()) {
            // Filed under the start of its window, which is one interval
            // before the first snapshot, so that a question about any
            // moment in the window finds it.
            let payload = codec::encode(std::slice::from_ref(&rollup));
            results.push(self.append(Tier::Rollup, (rollup.start_ms, rollup.end_ms, payload)));
        }
        results.push(self.enforce_limits(now_ms));
        self.count_written(results)
    }

    /// Counts a write out as gone through if every part of it did, and
    /// says the first failure if not.
    /// The last of `results` is that of applying the limits, which writes
    /// nothing; with no record before it, nothing was written.
    fn count_written(&mut self, results: Vec<io::Result<()>>) -> io::Result<()> {
        let appended = results.len() > 1;
        let result: io::Result<()> = results.into_iter().collect();
        if result.is_ok() && appended {
            self.written += 1;
        }
        result
    }

    /// How many times this store has written out what it held, in a
    /// flush or at the end of a stretch, with nothing failing. A
    /// [`Store::record`] that returns `Ok` most often writes nothing:
    /// this is how to tell that writing works.
    pub fn written(&self) -> u64 {
        self.written
    }

    /// Whether the lock file this store holds is still the one at its
    /// name. If it was removed or replaced, another recorder can take a
    /// lock of its own and write beside this one.
    pub fn holds_lock(&self) -> io::Result<bool> {
        let held = self.lock.metadata()?;
        match fs::symlink_metadata(&self.lock_path) {
            Ok(named) => Ok(named.dev() == held.dev() && named.ino() == held.ino()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        }
    }

    /// Writes out the snapshots and the events in progress, and applies
    /// retention and the size cap; the minute's rollup stays in the
    /// making. What [`Store::flush`] says of a failure holds here.
    fn write_chunk(&mut self) -> io::Result<()> {
        let Some(chunk) = self.chunk.take() else {
            return Ok(());
        };
        let now_ms = chunk.taken.1;
        let (snapshots, events) = chunk.finish();
        let mut results = Vec::new();
        results.extend(snapshots.map(|record| self.append(Tier::Full, record)));
        results.extend(events.map(|record| self.append(Tier::Events, record)));
        results.push(self.enforce_limits(now_ms));
        self.count_written(results)
    }

    fn append(&mut self, tier: Tier, record: Pending) -> io::Result<()> {
        let (start_ms, end_ms, payload) = record;
        self.backend.append(tier, start_ms, end_ms, &payload?)
    }

    /// Applies retention as of `now_ms`, then the events' share of the
    /// size cap, then the cap.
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

        // The records of events make way for newer ones, not snapshots
        // and summaries for them. Their size is asked for once, and each
        // removal says what it freed.
        let share = self.config.max_bytes / EVENTS_SHARE_OF_CAP;
        let mut events = self.backend.tier_bytes(Tier::Events)?;
        while events > share {
            let Some(freed) = self.backend.drop_oldest(Tier::Events)? else {
                break;
            };
            self.removed.events_bytes += freed;
            events = events.saturating_sub(freed);
        }
        // Over the cap, give up detail before summaries.
        for tier in Tier::ALL {
            while self.backend.size_bytes()? > self.config.max_bytes {
                let Some(freed) = self.backend.drop_oldest(tier)? else {
                    break;
                };
                match tier {
                    Tier::Full => self.removed.full_bytes += freed,
                    Tier::Rollup => self.removed.rollup_bytes += freed,
                    Tier::Events => self.removed.events_bytes += freed,
                }
            }
        }
        Ok(())
    }
}

/// A record on its way to a tier: the time it spans, and its payload if
/// that could be finished.
type Pending = (u64, u64, io::Result<Vec<u8>>);

/// The rollup in the making: what is summarized of the snapshots of
/// (usually) a wall-clock minute.
struct Minute {
    /// Minutes since the Unix epoch.
    number: u64,
    summary: Summary,
    samples: usize,
}

impl Minute {
    fn new(number: u64) -> Self {
        Self {
            number,
            summary: Summary::default(),
            samples: 0,
        }
    }

    fn summarize(&mut self, snapshot: &Snapshot) {
        self.summary.add(snapshot);
        self.samples += 1;
    }
}

/// A record of snapshots and a record of events in the making: those of
/// one stretch of [`Config::write_every`], compressed as they arrive.
struct Chunk {
    /// Stretches since the Unix epoch.
    stretch: u64,
    snapshots: codec::Writer,
    /// When the first and last of the snapshots kept in full were taken.
    kept: (u64, u64),
    /// The events of the snapshots, kept in full or not.
    events: codec::Writer,
    /// When the first and last of the snapshots were taken, kept in full
    /// or not.
    taken: (u64, u64),
}

impl Chunk {
    fn new(stretch: u64) -> io::Result<Self> {
        Ok(Self {
            stretch,
            snapshots: codec::Writer::new()?,
            kept: (u64::MAX, 0),
            events: codec::Writer::new()?,
            taken: (u64::MAX, 0),
        })
    }

    /// Takes a snapshot's events into the record of events.
    fn note(&mut self, snapshot: &Snapshot) -> io::Result<()> {
        let at = snapshot.taken_at_ms;
        self.taken = (self.taken.0.min(at), self.taken.1.max(at));
        for event in &snapshot.events {
            let json = serde_json::to_vec(event).map_err(io::Error::other)?;
            self.events.push_json(&json)?;
        }
        Ok(())
    }

    /// Takes a snapshot, as it is to be stored, into the record of
    /// snapshots.
    fn keep(&mut self, json: &[u8], taken_at_ms: u64) -> io::Result<()> {
        self.snapshots.push_json(json)?;
        self.kept = (self.kept.0.min(taken_at_ms), self.kept.1.max(taken_at_ms));
        Ok(())
    }

    /// The record of snapshots and the record of events, where there is
    /// anything for one.
    fn finish(self) -> (Option<Pending>, Option<Pending>) {
        let snapshots = (self.snapshots.items() > 0)
            .then(|| (self.kept.0, self.kept.1, self.snapshots.finish()));
        let events =
            (self.events.items() > 0).then(|| (self.taken.0, self.taken.1, self.events.finish()));
        (snapshots, events)
    }
}

/// Hands `each` the snapshots of a record of snapshots, one at a time, so
/// that beside the record as stored no more than one snapshot, as text
/// and as read, is held at once here; what `each` keeps of it is its
/// own.
fn snapshots_of(payload: &[u8], each: &mut dyn FnMut(Snapshot)) -> io::Result<()> {
    codec::each_line(payload, codec::MAX_DECODED_BYTES, &mut |line| {
        each(codec::parse(line)?);
        Ok(())
    })
}

/// What a store made again when it was opened, from the snapshots a stop
/// without a flush (a kill, a power cut) left without them. Only what
/// follows the newest rollup, no more than the last ten minutes of
/// snapshots, and no more than 256 MiB of them as text: a rollup made
/// this way is of the snapshots that were written, so it can be of part
/// of a minute, and its `samples` says how many.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Rebuilt {
    /// Rollups made, one for each minute that had snapshots and none.
    pub rollups: u64,
    /// Records of events made: at most one, of the newest snapshots.
    pub events: u64,
    /// Why not everything could be made again, if so. The store is open
    /// all the same.
    pub failed: Option<String>,
}

/// How much a store removed of each kind of record because of its size
/// (the cap, or for events their share of it) and not its age: the bytes
/// of the segment files that went.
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

/// How much of the reason the `proc` collector gave before a cut is
/// repeated after it.
const EARLIER_REASON_AT_MOST_CHARS: usize = 512;

/// What [`Text::take`] took out of a snapshot, to be put back.
struct Text {
    /// Each process's command line and cgroup name, in the snapshot's
    /// order.
    processes: Vec<(Vec<String>, Option<String>)>,
    /// The reason the `proc` collector gave before.
    proc_reason: Option<String>,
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
        // There is one: Store::record refuses a snapshot without it.
        let status = snapshot
            .capabilities
            .collectors
            .iter_mut()
            .find(|status| status.name == "proc")
            .expect("a snapshot that is recorded has a proc collector");
        let earlier = status.reason.take();
        status.reason = Some(match &earlier {
            Some(earlier) => {
                // Repeated at most this long: what was said before is
                // anyone's text, and a status is kept with every snapshot.
                let mut before = earlier.clone();
                if let Some((cut, _)) = before.char_indices().nth(EARLIER_REASON_AT_MOST_CHARS) {
                    before.truncate(cut);
                    before.push('\u{2026}');
                }
                format!("{TEXT_LEFT_OUT}; before that, {before}")
            }
            None => TEXT_LEFT_OUT.to_owned(),
        });
        let proc_reason = earlier;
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
        if let Some(status) = snapshot
            .capabilities
            .collectors
            .iter_mut()
            .find(|status| status.name == "proc")
        {
            status.reason = self.proc_reason;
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
}

/// What a history directory currently holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StoreStats {
    /// Bytes the store occupies on disk, as its size cap counts them.
    pub disk_bytes: u64,
    pub full: TierStats,
    pub rollup: TierStats,
    pub events: TierStats,
}

impl Reader {
    /// Opens `dir`. Fails with [`io::ErrorKind::NotFound`] if it holds no
    /// history or is not a directory, and with
    /// [`io::ErrorKind::Unsupported`] if it holds history in the SQLite
    /// format, which is no longer read. A failure to look into it at all
    /// (no permission, say) is passed on.
    pub fn open(dir: &Path) -> io::Result<Self> {
        if !detect(dir)? {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("no history in {}", dir.display()),
            ));
        }
        Ok(Self {
            backend: open_backend(dir, false)?,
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
    /// one is read in full; of the others, only when they were taken. The
    /// record is read a snapshot at a time, and of its text only the one
    /// found so far is kept: not the whole of it, which can be 60 MiB.
    /// Nothing is made of it before the record has been read to its end
    /// and checksum.
    fn latest_snapshot(payload: &[u8], at_ms: u64) -> io::Result<Option<Snapshot>> {
        #[derive(serde::Deserialize)]
        struct Taken {
            taken_at_ms: u64,
        }
        let mut latest: Option<(u64, Vec<u8>)> = None;
        codec::each_line_owned(payload, codec::MAX_DECODED_BYTES, &mut |line| {
            let Taken { taken_at_ms } = codec::parse(line)?;
            let later = latest
                .as_ref()
                .is_none_or(|(found, _)| taken_at_ms >= *found);
            if taken_at_ms <= at_ms && later {
                // Taken, not copied.
                latest = Some((taken_at_ms, std::mem::take(line)));
            }
            Ok(())
        })?;
        latest.map(|(_, line)| codec::parse(&line)).transpose()
    }

    /// Events that happened in `from_ms..=to_ms`. A damaged record is left
    /// out and counted, so that one bad minute does not hide a week.
    ///
    /// A period that holds more than a reader should take into memory at
    /// once (tens of megabytes of events, or [`MAX_HISTORY_EVENTS`]) is
    /// answered with the events of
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
                let mut wanted = events
                    .into_iter()
                    .filter(|event| (from_ms..=to_ms).contains(&event.at_ms));
                let room = MAX_HISTORY_EVENTS - log.events.len();
                log.events.extend(wanted.by_ref().take(room));
                log.truncated = wanted.next().is_some();
                Ok(!log.truncated)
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

    /// The host's figures from `since_ms` (or the oldest summary kept) to
    /// `until_ms`, in at most `points`. See [`Series`].
    pub fn series(
        &self,
        since_ms: Option<u64>,
        until_ms: u64,
        points: usize,
    ) -> io::Result<Series> {
        let since_ms = match since_ms {
            Some(since_ms) => since_ms,
            None => {
                let oldest = self.backend.stats(Tier::Rollup)?.oldest_ms;
                oldest.unwrap_or(until_ms).min(until_ms)
            }
        };
        series::read(self.backend.as_ref(), since_ms, until_ms, points)
    }

    pub fn stats(&self) -> io::Result<StoreStats> {
        Ok(StoreStats {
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
    if !found.is_dir() {
        // Said before anything is changed: a file of the user's own in
        // its place keeps the mode it had.
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "{} is not a directory; history is not kept there",
                dir.display()
            ),
        ));
    }
    // Ours alone, whatever mode it had.
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))
}

/// What marks an error as a refusal: see [`is_refusal`].
#[derive(Debug)]
struct Refused(String);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Refused {}

fn marked(kind: io::ErrorKind, why: String) -> io::Error {
    io::Error::new(kind, Refused(why))
}

/// Marks an error this crate made to refuse something; leaves one that
/// the system raised as it is.
fn refusal(error: io::Error) -> io::Error {
    let deliberate = error.raw_os_error().is_none()
        && matches!(
            error.kind(),
            io::ErrorKind::PermissionDenied
                | io::ErrorKind::InvalidInput
                | io::ErrorKind::Unsupported
        );
    if deliberate {
        marked(error.kind(), error.to_string())
    } else {
        error
    }
}

/// Whether [`Store::open`] refused the directory on purpose: one that
/// another user could have tampered with, a link, what is not a
/// directory, history in the SQLite format, or another recorder at work
/// there. Starting again meets the same until someone changes it. An
/// error the system raised is not a refusal, even a permission denied.
pub fn is_refusal(error: &io::Error) -> bool {
    error.get_ref().is_some_and(|inner| inner.is::<Refused>())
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

/// Whether `dir` holds history. An error if it holds history in the SQLite
/// format, or any part of one: nothing reads that any more, and nothing
/// must be started beside it as if it were not there. No recorder can open
/// it to expire it, so the error names the files, which are the user's to
/// delete. The names are looked at and not followed, so that a link by one
/// of them is called a link and not a history. A `dir` that is not there,
/// or is not a directory, holds none; any other failure to look is an
/// error.
fn detect(dir: &Path) -> io::Result<bool> {
    for name in SQLITE_FILES {
        let path = dir.join(name);
        let found = match fs::symlink_metadata(&path) {
            Ok(found) => found,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                continue;
            }
            // Not marked as a refusal: the system raised it.
            Err(error) => {
                return Err(io::Error::new(
                    error.kind(),
                    format!("cannot look for history in {}: {error}", dir.display()),
                ));
            }
        };
        // A recorder has made sure the directory is its user's own. A
        // reader may be looking into someone else's.
        let ours = rustix::process::geteuid().as_raw();
        let whose_to_remove = match fs::metadata(dir) {
            Ok(dir) if dir.uid() == ours => "yours",
            _ => "for the owner of the directory",
        };
        let kind = found.file_type();
        let what = if kind.is_file() {
            // The index of the log holds no records.
            let holds = if name.ends_with("-shm") {
                "It"
            } else {
                "It may hold command lines, and"
            };
            let whose = if found.uid() == ours {
                ""
            } else {
                " (it belongs to another user)"
            };
            format!(
                "{}{whose} has the name of a part of a history in the SQLite format, which \
                 tmcore no longer reads or expires. {holds} is {whose_to_remove} to delete, \
                 with any of {} beside it",
                path.display(),
                SQLITE_FILES.join(", ")
            )
        } else {
            let kind = if kind.is_symlink() {
                "a symbolic link"
            } else if kind.is_dir() {
                "a directory"
            } else {
                "not a regular file"
            };
            format!(
                "{} is {kind}, and tmcore kept history in the SQLite format under that \
                 name; it is {whose_to_remove} to remove",
                path.display()
            )
        };
        return Err(marked(io::ErrorKind::Unsupported, what));
    }
    Ok(segments::Segments::exists_in(dir))
}

fn open_backend(dir: &Path, write: bool) -> io::Result<Box<dyn Backend>> {
    Ok(Box::new(segments::Segments::open(dir, write)?))
}

#[cfg(test)]
mod measure;
#[cfg(test)]
mod tests;
