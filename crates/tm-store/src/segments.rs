// SPDX-License-Identifier: GPL-3.0-or-later
//! The default backend: append-only segment files.
//!
//! Each tier is a directory of segment files, one per hour for full
//! snapshots and one per day for the others. A segment is a sequence of
//! frames: a 24-byte header (magic, start, end, payload length) followed by
//! the payload. Records are only ever appended, and old data is removed a
//! whole segment at a time, so nothing is rewritten in place.
//!
//! A reader may run while a writer appends. It sees whole frames; a frame
//! that is cut short (the writer was mid-append, or the machine lost power)
//! ends the segment as far as readers are concerned. So does a frame whose
//! header is damaged: there is no resynchronizing, and the next writer to
//! append to that segment cuts it off there. Damage inside a payload is
//! caught by the payload's checksum when it is decoded and affects that
//! record only.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use crate::backend::{Backend, MAX_RECORD_BYTES, Record, Tier, TierStats};

const MAGIC: [u8; 4] = *b"TMS1";
const HEADER_LEN: u64 = 24;
const HOUR_MS: u64 = 3_600_000;
const DAY_MS: u64 = 24 * HOUR_MS;

pub struct Segments {
    dir: PathBuf,
    /// The segment being appended to.
    open: Option<(Tier, u64, File)>,
}

/// Where one record sits inside a segment file.
struct Frame {
    start_ms: u64,
    end_ms: u64,
    payload_offset: u64,
    payload_len: u64,
}

impl Segments {
    /// Opens the backend rooted at `dir`. With `create`, the tier
    /// directories are made if missing (owner-only).
    pub fn open(dir: &Path, create: bool) -> io::Result<Self> {
        if create {
            for tier in Tier::ALL {
                fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(dir.join(tier.name()))?;
            }
        }
        Ok(Self {
            dir: dir.to_owned(),
            open: None,
        })
    }

    /// Whether `dir` holds data of this backend.
    pub fn exists_in(dir: &Path) -> bool {
        dir.join(Tier::Full.name()).is_dir()
    }

    /// Length of time one segment of a tier covers.
    fn span_ms(tier: Tier) -> u64 {
        match tier {
            Tier::Full => HOUR_MS,
            Tier::Rollup | Tier::Events => DAY_MS,
        }
    }

    /// Segment files of a tier with the time each starts at, oldest first.
    fn segments(&self, tier: Tier) -> io::Result<Vec<(u64, PathBuf)>> {
        let entries = match fs::read_dir(self.dir.join(tier.name())) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };
        let mut segments = Vec::new();
        for entry in entries {
            let path = entry?.path();
            let starts_at = path
                .file_name()
                .and_then(|name| name.to_str())
                .and_then(|name| name.strip_suffix(".seg"))
                .and_then(|stem| stem.parse::<u64>().ok());
            if let Some(starts_at) = starts_at {
                segments.push((starts_at, path));
            }
        }
        segments.sort();
        Ok(segments)
    }

    /// The complete frames of a segment, in file order.
    fn frames(path: &Path) -> io::Result<Vec<Frame>> {
        Self::scan(path).map(|(frames, _)| frames)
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

    fn read(path: &Path, frame: &Frame) -> io::Result<Record> {
        let mut file = File::open(path)?;
        file.seek(SeekFrom::Start(frame.payload_offset))?;
        let mut payload = vec![0; frame.payload_len as usize];
        file.read_exact(&mut payload)?;
        Ok(Record {
            start_ms: frame.start_ms,
            end_ms: frame.end_ms,
            payload,
        })
    }

    fn remove(&mut self, tier: Tier, starts_at: u64, path: &Path) -> io::Result<()> {
        if matches!(&self.open, Some((open_tier, open_start, _)) if *open_tier == tier && *open_start == starts_at)
        {
            self.open = None;
        }
        fs::remove_file(path)
    }
}

impl Backend for Segments {
    fn append(&mut self, tier: Tier, start_ms: u64, end_ms: u64, payload: &[u8]) -> io::Result<()> {
        if payload.len() > MAX_RECORD_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "record is larger than the store accepts",
            ));
        }
        let span = Self::span_ms(tier);
        let starts_at = start_ms / span * span;
        let reuse = matches!(&self.open, Some((open_tier, open_start, _)) if *open_tier == tier && *open_start == starts_at);
        if !reuse {
            let path = self
                .dir
                .join(tier.name())
                .join(format!("{starts_at:016}.seg"));
            let file = OpenOptions::new()
                .append(true)
                .create(true)
                .mode(0o600)
                .custom_flags(crate::NOFOLLOW)
                .open(&path)?;
            // A crash can leave half a frame at the end. Readers stop at it,
            // so anything appended after it would be invisible: cut it off.
            let (_, valid_len) = Self::scan(&path)?;
            if file.metadata()?.len() > valid_len {
                file.set_len(valid_len)?;
            }
            self.open = Some((tier, starts_at, file));
        }
        let (_, _, file) = self.open.as_mut().expect("a segment was just opened");

        // One write call for the whole frame, so a concurrent reader sees
        // either none of it or a prefix it can recognise as incomplete.
        let mut frame = Vec::with_capacity(HEADER_LEN as usize + payload.len());
        frame.extend_from_slice(&MAGIC);
        frame.extend_from_slice(&start_ms.to_le_bytes());
        frame.extend_from_slice(&end_ms.to_le_bytes());
        frame.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        frame.extend_from_slice(payload);
        file.write_all(&frame)?;
        file.sync_data()
    }

    fn latest_at(&self, tier: Tier, at_ms: u64) -> io::Result<Option<Record>> {
        for (starts_at, path) in self.segments(tier)?.iter().rev() {
            if *starts_at > at_ms {
                continue;
            }
            let frames = Self::frames(path)?;
            let latest = frames
                .iter()
                .filter(|frame| frame.start_ms <= at_ms)
                .max_by_key(|frame| frame.start_ms);
            if let Some(frame) = latest {
                return Self::read(path, frame).map(Some);
            }
        }
        Ok(None)
    }

    fn range(&self, tier: Tier, from_ms: u64, to_ms: u64) -> io::Result<Vec<Record>> {
        let span = Self::span_ms(tier);
        let mut records = Vec::new();
        for (starts_at, path) in self.segments(tier)? {
            // A record sits in the segment its start falls in and may end
            // after that segment's span. Records are at most a few minutes
            // long, so one extra span of slack is plenty.
            if starts_at > to_ms || starts_at.saturating_add(2 * span) <= from_ms {
                continue;
            }
            for frame in Self::frames(&path)? {
                if frame.end_ms >= from_ms && frame.start_ms <= to_ms {
                    records.push(Self::read(&path, &frame)?);
                }
            }
        }
        records.sort_by_key(|record| record.start_ms);
        Ok(records)
    }

    fn prune(&mut self, tier: Tier, before_ms: u64) -> io::Result<()> {
        let span = Self::span_ms(tier);
        for (starts_at, path) in self.segments(tier)? {
            // Whole segments only: one goes when even a record starting at
            // its very end would have ended before the cutoff. Records are
            // at most a few minutes long; a span of slack covers that.
            if starts_at.saturating_add(2 * span) <= before_ms {
                self.remove(tier, starts_at, &path)?;
            }
        }
        Ok(())
    }

    fn drop_oldest(&mut self, tier: Tier) -> io::Result<bool> {
        let segments = self.segments(tier)?;
        // The newest segment is the one being written; it stays.
        if segments.len() < 2 {
            return Ok(false);
        }
        let (starts_at, path) = &segments[0];
        self.remove(tier, *starts_at, path)?;
        Ok(true)
    }

    fn size_bytes(&self) -> io::Result<u64> {
        let mut total = 0;
        for tier in Tier::ALL {
            for (_, path) in self.segments(tier)? {
                total += fs::metadata(path)?.len();
            }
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
