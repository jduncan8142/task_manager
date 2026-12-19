// SPDX-License-Identifier: GPL-3.0-or-later
//! The backend: append-only segment files.
//!
//! Each tier is a directory of segment files. A segment holds the records
//! of one hour (full snapshots) or one day (the others), or less: a new
//! file is started once one reaches a few megabytes, so that old data can
//! always be removed in small pieces. A segment is a sequence of frames: a
//! 24-byte header (magic, start, end, payload length) followed by the
//! payload. Records are only ever appended, and old data is removed a whole
//! segment at a time, so nothing is rewritten in place.
//!
//! A segment's name is a time within the hour or day its records start in:
//! the start of that hour or day for the first segment, and for a later
//! one the start of its first record, or just after the name before it if
//! the clock has not moved on. Within an hour or day, names say in which
//! order segments were begun; they are not a bound on the times inside.
//!
//! A reader may run while a writer appends and removes. It sees whole
//! frames; a frame that is cut short (the writer was mid-append, or the
//! machine lost power) ends the segment as far as readers are concerned. So
//! does a frame whose header is damaged: there is no resynchronizing, and
//! the next writer to append to that segment cuts it off there. Damage
//! inside a payload is caught by the payload's checksum when it is decoded
//! and affects that record only. A segment that is removed while a reader
//! goes through the directory is, to that reader, simply gone.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use crate::backend::{Backend, MAX_RECORD_BYTES, Record, Tier, TierStats};

const MAGIC: [u8; 4] = *b"TMS1";
const HEADER_LEN: u64 = 24;
const HOUR_MS: u64 = 3_600_000;
const DAY_MS: u64 = 24 * HOUR_MS;
/// No record covers more time than this: a minute of snapshots, and for a
/// rollup one sampling interval before that, which `tmcore` keeps to five
/// minutes at most.
const LONGEST_RECORD_MS: u64 = 6 * 60_000;
/// A segment that has reached this size gets no more records. What the
/// size cap cannot remove is the segment being written, so this, plus one
/// record, is how far each tier can overshoot it.
const ROLL_BYTES: u64 = 8 << 20;

pub struct Segments {
    dir: PathBuf,
    /// The segment being appended to in each tier, by its name.
    open: [Option<(u64, File)>; 3],
    /// Where the record last appended to each tier starts: "now", as far
    /// as this writer knows.
    last_start: [Option<u64>; 3],
}

/// Where one record sits inside a segment file.
struct Frame {
    start_ms: u64,
    end_ms: u64,
    payload_offset: u64,
    payload_len: u64,
}

/// Turns "it is not there" into "there is nothing in it": a reader may
/// find a segment in a listing that the writer has removed since.
fn or_gone<T: Default>(result: io::Result<T>) -> io::Result<T> {
    match result {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(T::default()),
        other => other,
    }
}

impl Segments {
    /// Opens the backend rooted at `dir`. With `create`, the tier
    /// directories are made if missing (owner-only).
    pub fn open(dir: &Path, create: bool) -> io::Result<Self> {
        if create {
            for tier in Tier::ALL {
                let path = dir.join(tier.name());
                match fs::DirBuilder::new().mode(0o700).create(&path) {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(error) => return Err(error),
                }
                // Not followed if it is a link: the records would then go
                // wherever it points.
                let found = fs::symlink_metadata(&path)?;
                if !found.is_dir() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("{} is not a directory", path.display()),
                    ));
                }
                crate::ours_alone(&found, &path)?;
            }
        }
        Ok(Self {
            dir: dir.to_owned(),
            open: [None, None, None],
            last_start: [None; 3],
        })
    }

    /// Whether `dir` holds data of this backend.
    pub fn exists_in(dir: &Path) -> bool {
        dir.join(Tier::Full.name()).is_dir()
    }

    /// Length of time the segments of a tier are grouped by.
    fn span_ms(tier: Tier) -> u64 {
        match tier {
            Tier::Full => HOUR_MS,
            Tier::Rollup | Tier::Events => DAY_MS,
        }
    }

    fn slot(tier: Tier) -> usize {
        match tier {
            Tier::Full => 0,
            Tier::Rollup => 1,
            Tier::Events => 2,
        }
    }

    /// The end of the hour or day that a segment's records start in.
    fn group_end(tier: Tier, name: u64) -> u64 {
        let span = Self::span_ms(tier);
        (name / span * span).saturating_add(span)
    }

    fn path(&self, tier: Tier, name: u64) -> PathBuf {
        self.dir.join(tier.name()).join(format!("{name:016}.seg"))
    }

    /// Segment files of a tier by name, oldest first.
    fn segments(&self, tier: Tier) -> io::Result<Vec<(u64, PathBuf)>> {
        let entries = match fs::read_dir(self.dir.join(tier.name())) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };
        let mut segments = Vec::new();
        for entry in entries {
            let path = entry?.path();
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .and_then(|name| name.strip_suffix(".seg"))
                .and_then(|stem| stem.parse::<u64>().ok());
            if let Some(name) = name {
                segments.push((name, path));
            }
        }
        segments.sort();
        Ok(segments)
    }

    /// The complete frames of a segment, in file order. None if the
    /// segment has gone.
    fn frames(path: &Path) -> io::Result<Vec<Frame>> {
        or_gone(Self::scan(path).map(|(frames, _)| frames))
    }

    /// The complete frames of a segment and the offset just past the last
    /// one, which is where valid data ends.
    fn scan(path: &Path) -> io::Result<(Vec<Frame>, u64)> {
        let mut file = File::open(path)?;
        let file_len = file.metadata()?.len();
        let mut frames = Vec::new();
        let mut offset = 0;
        // Stop at the first frame that is incomplete or does not look like
        // one; nothing after it can be trusted.
        while offset + HEADER_LEN <= file_len {
            let mut header = [0u8; HEADER_LEN as usize];
            file.seek(SeekFrom::Start(offset))?;
            file.read_exact(&mut header)?;
            let field = |at: usize| u64::from_le_bytes(header[at..at + 8].try_into().unwrap());
            let payload_len = u64::from(u32::from_le_bytes(header[20..24].try_into().unwrap()));
            let payload_offset = offset + HEADER_LEN;
            if header[..4] != MAGIC
                || payload_len > MAX_RECORD_BYTES as u64
                || payload_offset + payload_len > file_len
            {
                break;
            }
            frames.push(Frame {
                start_ms: field(4),
                end_ms: field(12),
                payload_offset,
                payload_len,
            });
            offset = payload_offset + payload_len;
        }
        Ok((frames, offset))
    }

    /// Of the frames in the newest hour or day of `tier` that has any,
    /// the one that `later` puts last: `later(frame, found)` says whether
    /// `frame` comes after the one found so far. Headers only.
    fn last_written(
        &self,
        tier: Tier,
        later: impl Fn(&Frame, &Frame) -> bool,
    ) -> io::Result<Option<Frame>> {
        let span = Self::span_ms(tier);
        let segments = self.segments(tier)?;
        // As in `latest_at`: group by group from the newest, and all of a
        // group, since a segment's name within its hour or day does not
        // say when its records start.
        for group in segments.chunk_by(|a, b| a.0 / span == b.0 / span).rev() {
            let mut latest: Option<Frame> = None;
            for (_, path) in group {
                for frame in Self::frames(path)? {
                    let after = latest.as_ref().is_none_or(|found| later(&frame, found));
                    if after && frame.payload_len <= tier.max_payload_bytes() as u64 {
                        latest = Some(frame);
                    }
                }
            }
            if latest.is_some() {
                return Ok(latest);
            }
        }
        Ok(None)
    }

    /// The record in a frame. None if the segment has gone.
    fn read(path: &Path, frame: &Frame) -> io::Result<Option<Record>> {
        let payload = or_gone((|| {
            let mut file = File::open(path)?;
            file.seek(SeekFrom::Start(frame.payload_offset))?;
            let mut payload = vec![0; frame.payload_len as usize];
            file.read_exact(&mut payload)?;
            Ok(Some(payload))
        })())?;
        Ok(payload.map(|payload| Record {
            start_ms: frame.start_ms,
            end_ms: frame.end_ms,
            payload,
        }))
    }

    /// Opens the segment that a record starting at `start_ms` goes into:
    /// the newest of its hour or day if that still has room for
    /// `frame_len` more bytes, or else a new one.
    fn segment_for(&self, tier: Tier, start_ms: u64, frame_len: u64) -> io::Result<(u64, File)> {
        let group_end = Self::group_end(tier, start_ms);
        let newest = self
            .segments(tier)?
            .into_iter()
            .rfind(|(name, _)| Self::group_end(tier, *name) == group_end);
        let name = match newest {
            Some((name, path)) => {
                let has_room =
                    or_gone(fs::metadata(&path).map(|file| file.len()))? + frame_len <= ROLL_BYTES;
                // A new segment is named after its first record, or just
                // after the newest if the clock has not moved past that
                // (it was set back, or stands still). Only at the very end
                // of the hour or day is there no name left to give.
                let next = start_ms.max(name.saturating_add(1));
                if has_room || next >= group_end {
                    name
                } else {
                    next
                }
            }
            None => group_end - Self::span_ms(tier),
        };
        let path = self.path(tier, name);
        // One writer: what is not there now is made by the open below.
        let new = matches!(fs::symlink_metadata(&path), Err(error) if error.kind() == io::ErrorKind::NotFound);
        let file = OpenOptions::new()
            .append(true)
            .create(true)
            .mode(0o600)
            .custom_flags(crate::NOFOLLOW)
            .open(&path)?;
        crate::ours_alone(&file.metadata()?, &path)?;
        if new {
            // The new name is synced with its directory, before any record
            // in it is said to be written: syncing the file alone keeps
            // its name only on filesystems that commit the two together,
            // as ext4 does and others need not.
            File::open(self.dir.join(tier.name()))?.sync_all()?;
        }
        // A crash can leave half a frame at the end. Readers stop at it,
        // so anything appended after it would be invisible: cut it off.
        let (_, valid_len) = Self::scan(&path)?;
        if file.metadata()?.len() > valid_len {
            file.set_len(valid_len)?;
        }
        Ok((name, file))
    }

    fn remove(&mut self, tier: Tier, name: u64, path: &Path) -> io::Result<()> {
        let open = &mut self.open[Self::slot(tier)];
        if open.as_ref().is_some_and(|(open, _)| *open == name) {
            *open = None;
        }
        or_gone(fs::remove_file(path))
    }
}

impl Backend for Segments {
    fn append(&mut self, tier: Tier, start_ms: u64, end_ms: u64, payload: &[u8]) -> io::Result<()> {
        if payload.len() > tier.max_payload_bytes() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "record is larger than the store accepts",
            ));
        }
        let frame_len = HEADER_LEN + payload.len() as u64;
        let slot = Self::slot(tier);
        let reuse = match &self.open[slot] {
            Some((name, file)) => {
                Self::group_end(tier, *name) == Self::group_end(tier, start_ms)
                    && file.metadata()?.len() + frame_len <= ROLL_BYTES
            }
            None => false,
        };
        if !reuse {
            self.open[slot] = Some(self.segment_for(tier, start_ms, frame_len)?);
        }
        let (_, file) = self.open[slot].as_mut().expect("a segment was just opened");

        // One write call for the whole frame, so a concurrent reader sees
        // either none of it or a prefix it can recognise as incomplete.
        let mut frame = Vec::with_capacity(frame_len as usize);
        frame.extend_from_slice(&MAGIC);
        frame.extend_from_slice(&start_ms.to_le_bytes());
        frame.extend_from_slice(&end_ms.to_le_bytes());
        frame.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        frame.extend_from_slice(payload);
        let written = file.write_all(&frame).and_then(|()| file.sync_data());
        if written.is_err() {
            // Part of a frame may be in the file. Opening it afresh next
            // time cuts that off; appending after it would hide what
            // follows from readers.
            self.open[slot] = None;
        }
        self.last_start[slot] = Some(start_ms);
        written
    }

    fn latest_at(&self, tier: Tier, at_ms: u64) -> io::Result<Option<Record>> {
        let span = Self::span_ms(tier);
        let segments = self.segments(tier)?;
        // The hour or day a segment belongs to says when its records start;
        // its name within that does not (see the module documentation). So
        // go back group by group, and look through all of a group.
        for group in segments.chunk_by(|a, b| a.0 / span == b.0 / span).rev() {
            if group[0].0 / span * span > at_ms {
                continue;
            }
            let mut latest: Option<(&Path, Frame)> = None;
            for (_, path) in group {
                for frame in Self::frames(path)? {
                    let later = latest
                        .as_ref()
                        .is_none_or(|(_, found)| frame.start_ms >= found.start_ms);
                    let fits = frame.payload_len <= tier.max_payload_bytes() as u64;
                    if frame.start_ms <= at_ms && later && fits {
                        latest = Some((path, frame));
                    }
                }
            }
            if let Some((path, frame)) = latest
                && let Some(record) = Self::read(path, &frame)?
            {
                return Ok(Some(record));
            }
        }
        Ok(None)
    }

    fn newest(&self, tier: Tier) -> io::Result<Option<(u64, u64)>> {
        let latest = self.last_written(tier, |frame, found| frame.start_ms >= found.start_ms)?;
        Ok(latest.map(|frame| (frame.start_ms, frame.end_ms)))
    }

    fn latest_end(&self, tier: Tier) -> io::Result<Option<u64>> {
        let latest = self.last_written(tier, |frame, found| frame.end_ms >= found.end_ms)?;
        Ok(latest.map(|frame| frame.end_ms))
    }

    fn range(
        &self,
        tier: Tier,
        from_ms: u64,
        to_ms: u64,
        each: &mut dyn FnMut(Record) -> io::Result<bool>,
    ) -> io::Result<()> {
        let span = Self::span_ms(tier);
        let segments = self.segments(tier)?;
        // Where the records are, from the headers alone; a payload is read
        // only when its turn comes.
        let mut found = Vec::new();
        for (index, (name, path)) in segments.iter().enumerate() {
            // Records start within the segment's hour or day and may end a
            // little after it. (Only events are read this way so far, and
            // theirs do not: the margin is for any tier.)
            let ends_by = Self::group_end(tier, *name).saturating_add(LONGEST_RECORD_MS);
            if name / span * span > to_ms || ends_by <= from_ms {
                continue;
            }
            for frame in Self::frames(path)? {
                if frame.end_ms >= from_ms && frame.start_ms <= to_ms {
                    found.push((frame.start_ms, index, frame));
                }
            }
        }
        // By start; records with the same start in the order written.
        found.sort_by_key(|(start_ms, index, frame)| (*start_ms, *index, frame.payload_offset));
        for (_, index, frame) in found {
            let record = if frame.payload_len <= tier.max_payload_bytes() as u64 {
                Self::read(&segments[index].1, &frame)?
            } else {
                // Not read: see Backend::range.
                Some(Record {
                    start_ms: frame.start_ms,
                    end_ms: frame.end_ms,
                    payload: Vec::new(),
                })
            };
            if let Some(record) = record
                && !each(record)?
            {
                break;
            }
        }
        Ok(())
    }

    fn prune(&mut self, tier: Tier, before_ms: u64) -> io::Result<()> {
        for (name, path) in self.segments(tier)? {
            // Whole segments only: one goes when even a record starting at
            // the very end of its hour or day would have ended before the
            // cutoff. So data is kept about an hour or a day longer than
            // asked at most, never less.
            if Self::group_end(tier, name).saturating_add(LONGEST_RECORD_MS) <= before_ms {
                self.remove(tier, name, &path)?;
            }
        }
        Ok(())
    }

    fn drop_oldest(&mut self, tier: Tier) -> io::Result<Option<u64>> {
        let slot = Self::slot(tier);
        let span = Self::span_ms(tier);
        let segments = self.segments(tier)?;
        // The segment being written stays. Before anything is written, the
        // newest stands in for it.
        let kept = match &self.open[slot] {
            Some((name, _)) => Some(*name),
            None => segments.last().map(|(name, _)| *name),
        };
        let mut removable = segments.iter().filter(|(name, _)| Some(*name) != kept);
        // First to go is anything from an hour or day that has not begun
        // yet: what a clock that was ahead left behind. Then the oldest.
        let stray = self.last_start[slot]
            .and_then(|now| removable.clone().find(|(name, _)| name / span * span > now));
        match stray.or_else(|| removable.next()) {
            Some((name, path)) => {
                let freed = or_gone(fs::metadata(path).map(|file| file.len()))?;
                self.remove(tier, *name, path)?;
                Ok(Some(freed))
            }
            None => Ok(None),
        }
    }

    fn size_bytes(&self) -> io::Result<u64> {
        let mut total = 0;
        for tier in Tier::ALL {
            total += self.tier_bytes(tier)?;
        }
        Ok(total)
    }

    fn tier_bytes(&self, tier: Tier) -> io::Result<u64> {
        let mut total = 0;
        for (_, path) in self.segments(tier)? {
            total += or_gone(fs::metadata(path).map(|file| file.len()))?;
        }
        Ok(total)
    }

    fn stats(&self, tier: Tier) -> io::Result<TierStats> {
        let mut stats = TierStats::default();
        for (_, path) in self.segments(tier)? {
            for frame in Self::frames(&path)? {
                stats.records += 1;
                stats.payload_bytes += frame.payload_len;
                stats.oldest_ms = Some(
                    stats
                        .oldest_ms
                        .map_or(frame.start_ms, |ms| ms.min(frame.start_ms)),
                );
                stats.newest_ms = Some(
                    stats
                        .newest_ms
                        .map_or(frame.end_ms, |ms| ms.max(frame.end_ms)),
                );
            }
        }
        Ok(stats)
    }
}
