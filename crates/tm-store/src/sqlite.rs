// SPDX-License-Identifier: GPL-3.0-or-later
//! The alternative backend: one SQLite database.
//!
//! It exists so that spike T1 can compare it with segment files on the same
//! data. Records are rows; SQLite's write-ahead log gives readers a
//! consistent view while the writer appends.

use std::fs::OpenOptions;
use std::io;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use rusqlite::config::DbConfig;
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};

use crate::backend::{Backend, Record, Tier, TierStats};

const FILE: &str = crate::SQLITE_FILE;
/// How much time `drop_oldest` removes at once: a minute, which is one
/// record of each tier in ordinary use.
const DROP_SPAN_MS: i64 = 60_000;

pub struct Sqlite {
    connection: Connection,
    /// Where the last record appended to each tier starts.
    last_start: [Option<i64>; 3],
    /// The row last written to each tier.
    last_row: [Option<i64>; 3],
}

impl Sqlite {
    /// Opens the database in `dir`. With `create`, it is made if missing
    /// (owner-only) and opened for writing; otherwise it is opened read-only.
    pub fn open(dir: &Path, create: bool) -> io::Result<Self> {
        let path = dir.join(FILE);
        let connection = if create {
            // Create the file ourselves so that it is never, even briefly,
            // readable by others. SQLite gives its journal files the same
            // permissions as the database.
            let file = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(false)
                .mode(0o600)
                .custom_flags(crate::NOFOLLOW)
                .open(&path)?;
            crate::ours_alone(&file.metadata()?, &path)?;
            let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW;
            let connection = Connection::open_with_flags(&path, flags).map_err(other)?;
            connection
                .pragma_update(None, "journal_mode", "WAL")
                .map_err(other)?;
            // The write-ahead log is cut back to this after a checkpoint,
            // instead of staying as large as the largest burst of writes.
            connection
                .pragma_update(None, "journal_size_limit", 8 << 20)
                .map_err(other)?;
            // Synced at every commit. With NORMAL, which this was, a
            // write-ahead log is not synced at a commit, only at a
            // checkpoint, about every 4 MiB, and when it is begun. A store
            // lost minutes it had already written when the power went:
            // all of them where write-back had been put off (spike T1,
            // under unclean stops). A minute costs a sync for each record
            // it adds, two or three, as it does with segment files, and
            // here one more when retention, the events' share or the size
            // cap removes anything: all that a write removes is one
            // transaction.
            connection
                .pragma_update(None, "synchronous", "FULL")
                .map_err(other)?;
            connection
                .execute_batch(
                    "CREATE TABLE IF NOT EXISTS records (
                         tier INTEGER NOT NULL,
                         start_ms INTEGER NOT NULL,
                         end_ms INTEGER NOT NULL,
                         payload BLOB NOT NULL
                     );
                     CREATE INDEX IF NOT EXISTS records_by_start ON records (tier, start_ms);",
                )
                .map_err(other)?;
            connection
        } else {
            let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW;
            Connection::open_with_flags(&path, flags).map_err(other)?
        };
        // The file is data, not code: nothing in its schema (views,
        // triggers, virtual tables) is to be trusted or run.
        connection
            .set_db_config(DbConfig::SQLITE_DBCONFIG_DEFENSIVE, true)
            .map_err(other)?;
        connection
            .set_db_config(DbConfig::SQLITE_DBCONFIG_TRUSTED_SCHEMA, false)
            .map_err(other)?;
        // A reader and the writer can briefly need the same lock (a
        // checkpoint); wait for it rather than fail.
        connection
            .busy_timeout(std::time::Duration::from_secs(5))
            .map_err(other)?;
        Ok(Self {
            connection,
            last_start: [None; 3],
            last_row: [None; 3],
        })
    }
}

fn tier_id(tier: Tier) -> i64 {
    match tier {
        Tier::Full => 0,
        Tier::Rollup => 1,
        Tier::Events => 2,
    }
}

impl Sqlite {
    /// Undoes a transaction that a failure left open, before anything is
    /// written: what was written inside it would not be committed, nor
    /// seen by readers.
    fn settle(&self) -> io::Result<()> {
        if self.connection.is_autocommit() {
            return Ok(());
        }
        self.connection.execute_batch("ROLLBACK").map_err(other)
    }
}

/// SQLite integers are signed; times and sizes here never get near the top
/// bit, and anything that would is clamped rather than wrapped.
fn signed(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

fn unsigned(value: i64) -> u64 {
    u64::try_from(value).unwrap_or(0)
}

fn other(error: rusqlite::Error) -> io::Error {
    io::Error::other(error)
}

fn record(row: &rusqlite::Row) -> rusqlite::Result<Record> {
    Ok(Record {
        start_ms: unsigned(row.get(0)?),
        end_ms: unsigned(row.get(1)?),
        payload: row.get(2)?,
    })
}

impl Backend for Sqlite {
    fn append(&mut self, tier: Tier, start_ms: u64, end_ms: u64, payload: &[u8]) -> io::Result<()> {
        if payload.len() > tier.max_payload_bytes() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "record is larger than the store accepts",
            ));
        }
        self.settle()?;
        self.connection
            .execute(
                "INSERT INTO records (tier, start_ms, end_ms, payload) VALUES (?1, ?2, ?3, ?4)",
                params![tier_id(tier), signed(start_ms), signed(end_ms), payload],
            )
            .map_err(other)?;
        self.last_start[tier_id(tier) as usize] = Some(signed(start_ms));
        self.last_row[tier_id(tier) as usize] = Some(self.connection.last_insert_rowid());
        Ok(())
    }

    fn latest_at(&self, tier: Tier, at_ms: u64) -> io::Result<Option<Record>> {
        self.connection
            .query_row(
                "SELECT start_ms, end_ms, payload FROM records
                 WHERE tier = ?1 AND start_ms <= ?2 AND LENGTH(payload) <= ?3
                 ORDER BY start_ms DESC LIMIT 1",
                params![
                    tier_id(tier),
                    signed(at_ms),
                    tier.max_payload_bytes() as i64
                ],
                record,
            )
            .optional()
            .map_err(other)
    }

    fn range(
        &self,
        tier: Tier,
        from_ms: u64,
        to_ms: u64,
        each: &mut dyn FnMut(Record) -> io::Result<bool>,
    ) -> io::Result<()> {
        let mut statement = self
            .connection
            .prepare(
                "SELECT start_ms, end_ms, payload FROM records
                 WHERE tier = ?1 AND end_ms >= ?2 AND start_ms <= ?3 AND LENGTH(payload) <= ?4
                 ORDER BY start_ms, rowid",
            )
            .map_err(other)?;
        let mut rows = statement
            .query(params![
                tier_id(tier),
                signed(from_ms),
                signed(to_ms),
                tier.max_payload_bytes() as i64
            ])
            .map_err(other)?;
        // A row, and with it its payload, is read only when its turn comes.
        while let Some(row) = rows.next().map_err(other)? {
            if !each(record(row).map_err(other)?)? {
                break;
            }
        }
        Ok(())
    }

    fn prune(&mut self, tier: Tier, before_ms: u64) -> io::Result<()> {
        self.connection
            .execute(
                "DELETE FROM records WHERE tier = ?1 AND end_ms < ?2",
                params![tier_id(tier), signed(before_ms)],
            )
            .map(drop)
            .map_err(other)
    }

    fn drop_oldest(&mut self, tier: Tier) -> io::Result<Option<u64>> {
        let tier = tier_id(tier);
        // The record last written stays, whatever its time says about its
        // age (a clock that was ahead leaves rows from the future). Before
        // anything is written, the newest stands in for it.
        // It is told apart by its row, not its time: with a clock that
        // stands still every record has the same time.
        let kept = match self.last_row[tier as usize] {
            Some(last) => Some(last),
            None => self
                .connection
                .query_row(
                    "SELECT rowid FROM records WHERE tier = ?1
                     ORDER BY start_ms DESC, rowid DESC LIMIT 1",
                    params![tier],
                    |row| row.get::<_, i64>(0),
                )
                .optional()
                .map_err(other)?,
        };
        let Some(kept) = kept else {
            return Ok(None);
        };
        // First to go is anything dated after the record last written:
        // what a clock that was ahead left behind. Then the oldest.
        let stray: Option<i64> = match self.last_start[tier as usize] {
            Some(now) => self
                .connection
                .query_row(
                    "SELECT MIN(start_ms) FROM records WHERE tier = ?1 AND start_ms > ?2",
                    params![tier, now.saturating_add(DROP_SPAN_MS)],
                    |row| row.get(0),
                )
                .map_err(other)?,
            None => None,
        };
        let oldest: Option<i64> = match stray {
            Some(stray) => Some(stray),
            None => self
                .connection
                .query_row(
                    "SELECT MIN(start_ms) FROM records WHERE tier = ?1 AND rowid <> ?2",
                    params![tier, kept],
                    |row| row.get(0),
                )
                .map_err(other)?,
        };
        let Some(oldest) = oldest else {
            return Ok(None);
        };
        let span = params![tier, oldest, oldest.saturating_add(DROP_SPAN_MS), kept];
        let freed: i64 = self
            .connection
            .query_row(
                "SELECT COALESCE(SUM(LENGTH(payload)), 0) FROM records
                 WHERE tier = ?1 AND start_ms >= ?2 AND start_ms < ?3 AND rowid <> ?4",
                span,
                |row| row.get(0),
            )
            .map_err(other)?;
        let removed = self
            .connection
            .execute(
                "DELETE FROM records
                 WHERE tier = ?1 AND start_ms >= ?2 AND start_ms < ?3 AND rowid <> ?4",
                span,
            )
            .map_err(other)?;
        Ok((removed > 0).then_some(unsigned(freed)))
    }

    fn begin_removals(&mut self) -> io::Result<()> {
        self.settle()?;
        self.connection
            .execute_batch("BEGIN IMMEDIATE")
            .map_err(other)
    }

    fn end_removals(&mut self, keep: bool) -> io::Result<()> {
        let ended = if keep {
            self.connection.execute_batch("COMMIT")
        } else {
            self.connection.execute_batch("ROLLBACK")
        };
        if ended.is_err() && !self.connection.is_autocommit() {
            // Nothing may stay open: the next write would be part of it.
            let _ = self.connection.execute_batch("ROLLBACK");
        }
        ended.map_err(other)
    }

    /// Pages in use times the page size. The file itself does not shrink
    /// when rows are deleted (freed pages are reused), so its length would
    /// make the size cap delete everything.
    fn size_bytes(&self) -> io::Result<u64> {
        let pragma = |name: &str| {
            self.connection
                .query_row(&format!("PRAGMA {name}"), [], |row| row.get::<_, i64>(0))
                .map_err(other)
        };
        let used_pages = pragma("page_count")? - pragma("freelist_count")?;
        Ok(unsigned(used_pages * pragma("page_size")?))
    }

    fn tier_bytes(&self, tier: Tier) -> io::Result<u64> {
        self.connection
            .query_row(
                "SELECT COALESCE(SUM(LENGTH(payload)), 0) FROM records WHERE tier = ?1",
                params![tier_id(tier)],
                |row| row.get::<_, i64>(0),
            )
            .map(unsigned)
            .map_err(other)
    }

    fn stats(&self, tier: Tier) -> io::Result<TierStats> {
        self.connection
            .query_row(
                "SELECT COUNT(*), COALESCE(SUM(LENGTH(payload)), 0), MIN(start_ms), MAX(end_ms)
                 FROM records WHERE tier = ?1",
                params![tier_id(tier)],
                |row| {
                    Ok(TierStats {
                        records: unsigned(row.get(0)?),
                        payload_bytes: unsigned(row.get(1)?),
                        oldest_ms: row.get::<_, Option<i64>>(2)?.map(unsigned),
                        newest_ms: row.get::<_, Option<i64>>(3)?.map(unsigned),
                    })
                },
            )
            .map_err(other)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_writer_is_set_to_sync_its_log_at_every_commit() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = Sqlite::open(dir.path(), true).unwrap();
        let setting = |name: &str| -> String {
            store
                .connection
                .query_row(&format!("PRAGMA {name}"), [], |row| {
                    row.get::<_, rusqlite::types::Value>(0)
                })
                .map(|value| match value {
                    rusqlite::types::Value::Integer(number) => number.to_string(),
                    rusqlite::types::Value::Text(text) => text,
                    other => format!("{other:?}"),
                })
                .unwrap()
        };
        assert_eq!(setting("journal_mode"), "wal");
        // 2 is FULL. 1, NORMAL, leaves commits to the kernel's timing.
        assert_eq!(setting("synchronous"), "2");
    }

    /// A store with a rollup of 100 bytes in each of five minutes, and a
    /// reader of it on a connection of its own.
    fn five_minutes(dir: &tempfile::TempDir) -> (Sqlite, Sqlite) {
        let mut store = Sqlite::open(dir.path(), true).unwrap();
        for minute in 0..5 {
            let start_ms = minute * 60_000;
            store
                .append(Tier::Rollup, start_ms, start_ms + 59_000, &[7; 100])
                .unwrap();
        }
        let reader = Sqlite::open(dir.path(), false).unwrap();
        (store, reader)
    }

    fn rollups(backend: &Sqlite) -> u64 {
        backend.stats(Tier::Rollup).unwrap().records
    }

    #[test]
    fn removals_are_one_step_that_others_see_only_when_it_ends() {
        let dir = tempfile::TempDir::new().unwrap();
        let (mut store, reader) = five_minutes(&dir);

        store.begin_removals().unwrap();
        assert_eq!(store.drop_oldest(Tier::Rollup).unwrap(), Some(100));
        assert_eq!(store.drop_oldest(Tier::Rollup).unwrap(), Some(100));
        // The writer counts what it has removed so far; a reader does not
        // see it yet.
        assert_eq!(store.tier_bytes(Tier::Rollup).unwrap(), 300);
        assert_eq!((rollups(&store), rollups(&reader)), (3, 5));
        store.end_removals(true).unwrap();

        assert!(store.connection.is_autocommit());
        assert_eq!((rollups(&store), rollups(&reader)), (3, 3));
    }

    #[test]
    fn removals_that_are_not_kept_are_undone() {
        let dir = tempfile::TempDir::new().unwrap();
        let (mut store, reader) = five_minutes(&dir);
        let size = store.size_bytes().unwrap();

        store.begin_removals().unwrap();
        while store.drop_oldest(Tier::Rollup).unwrap().is_some() {}
        assert_eq!(rollups(&store), 1);
        store.end_removals(false).unwrap();

        assert!(store.connection.is_autocommit());
        assert_eq!((rollups(&store), rollups(&reader)), (5, 5));
        assert_eq!(store.tier_bytes(Tier::Rollup).unwrap(), 500);
        assert_eq!(store.size_bytes().unwrap(), size);
    }

    #[test]
    fn a_step_left_open_by_a_failure_does_not_take_in_what_is_written_next() {
        let dir = tempfile::TempDir::new().unwrap();
        let (mut store, reader) = five_minutes(&dir);
        // As if a step had failed to end, part of the way through.
        store.begin_removals().unwrap();
        store.drop_oldest(Tier::Rollup).unwrap();

        store
            .append(Tier::Rollup, 300_000, 359_000, &[7; 100])
            .unwrap();

        // The half-made step was undone, and the record is committed.
        assert!(store.connection.is_autocommit());
        assert_eq!((rollups(&store), rollups(&reader)), (6, 6));
        // And the next step is one of its own.
        store.connection.execute_batch("BEGIN IMMEDIATE").unwrap();
        store.begin_removals().unwrap();
        store.end_removals(true).unwrap();
        assert!(store.connection.is_autocommit());
    }
}
