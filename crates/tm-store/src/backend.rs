// SPDX-License-Identifier: GPL-3.0-or-later
//! The storage seam: an ordered set of opaque, timestamped records per tier.
//!
//! Everything about what a record means (encoding, chunking, rollups,
//! retention policy) lives above this trait, so that the two backends
//! differ only in how they keep bytes on disk.

use std::io;

use serde::Serialize;

/// Largest payload a record of any tier may carry. A minute of snapshots
/// from a very large host is a few megabytes compressed.
pub const MAX_RECORD_BYTES: usize = 64 << 20;

/// What kind of data a record holds. Each tier has its own retention.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tier {
    /// Complete snapshots, a chunk per minute.
    Full,
    /// One summary per minute.
    Rollup,
    /// Discrete events.
    Events,
}

impl Tier {
    pub const ALL: [Tier; 3] = [Tier::Full, Tier::Rollup, Tier::Events];

    pub fn name(self) -> &'static str {
        match self {
            Tier::Full => "full",
            Tier::Rollup => "rollup",
            Tier::Events => "events",
        }
    }

    /// Largest payload a record of this tier may carry. Neither written
    /// nor read beyond it: a reader holds one payload at a time, and what
    /// it holds should not depend on what a file claims to contain.
    /// Summaries and events are small next to snapshots (at most about a
    /// megabyte and eleven megabytes before compression).
    pub fn max_payload_bytes(self) -> usize {
        match self {
            Tier::Full => MAX_RECORD_BYTES,
            Tier::Rollup => 4 << 20,
            Tier::Events => 16 << 20,
        }
    }
}

/// One stored record: the time span it covers and its bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    pub start_ms: u64,
    pub end_ms: u64,
    pub payload: Vec<u8>,
}

/// What a tier currently holds.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct TierStats {
    pub records: u64,
    /// Size of the record payloads, without the backend's own overhead.
    pub payload_bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub oldest_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub newest_ms: Option<u64>,
}

pub trait Backend {
    /// Adds a record. Records arrive in time order, apart from clock steps.
    fn append(&mut self, tier: Tier, start_ms: u64, end_ms: u64, payload: &[u8]) -> io::Result<()>;

    /// The record with the latest start at or before `at_ms`.
    fn latest_at(&self, tier: Tier, at_ms: u64) -> io::Result<Option<Record>>;

    /// Hands `each` the records overlapping `from_ms..=to_ms`, in order of
    /// their start, one at a time, until it returns false. One at a time
    /// because a period can hold far more than fits in memory.
    fn range(
        &self,
        tier: Tier,
        from_ms: u64,
        to_ms: u64,
        each: &mut dyn FnMut(Record) -> io::Result<bool>,
    ) -> io::Result<()>;

    /// All records of [`Backend::range`] at once.
    #[cfg(test)]
    fn range_all(&self, tier: Tier, from_ms: u64, to_ms: u64) -> io::Result<Vec<Record>> {
        let mut records = Vec::new();
        self.range(tier, from_ms, to_ms, &mut |record| {
            records.push(record);
            Ok(true)
        })?;
        Ok(records)
    }

    /// Removes records that ended before `before_ms`. A backend may keep
    /// some of them a little longer if it removes data in larger units.
    fn prune(&mut self, tier: Tier, before_ms: u64) -> io::Result<()>;

    /// Removes the oldest data of a tier and returns how many bytes that
    /// took off the tier, as [`Backend::tier_bytes`] counts them. None if
    /// there is nothing it can remove.
    fn drop_oldest(&mut self, tier: Tier) -> io::Result<Option<u64>>;

    /// Says that removals follow, up to [`Backend::end_removals`], which a
    /// backend may make durable in one step instead of one each. A write
    /// can remove thousands of small records, and a sync for each is
    /// seconds in which nothing is sampled. Nothing is to be appended in
    /// between: with SQLite it would be part of the step, unseen by
    /// readers until its end and undone with it.
    fn begin_removals(&mut self) -> io::Result<()> {
        Ok(())
    }

    /// Ends what [`Backend::begin_removals`] began. With `keep` false a
    /// backend that can undo the removals does (SQLite); segment files
    /// that were removed stay removed.
    fn end_removals(&mut self, keep: bool) -> io::Result<()> {
        let _ = keep;
        Ok(())
    }

    /// Bytes this backend occupies on disk.
    fn size_bytes(&self) -> io::Result<u64>;

    /// Bytes one tier occupies on disk, or as near as the backend can
    /// tell: its segment files, or with SQLite its payloads, without the
    /// pages' own overhead.
    fn tier_bytes(&self, tier: Tier) -> io::Result<u64>;

    fn stats(&self, tier: Tier) -> io::Result<TierStats>;
}
