# 0003: How history is kept

Date: 2026-11-28. Status: accepted, except the on-disk format, which is
provisional until spike [T1](../spikes/T1-store-format.md) has its 24-hour
run.

## Context

Phase 2 adds history: what the machine looked like at a time in the past.
[ADR 0001](0001-initial-decisions.md) set the shape (a day of full detail,
a week of one-minute summaries, a size cap, configurable) and left the
on-disk format to a spike.

## Decisions

1. **Three tiers, one record per minute.** The recorder buffers the
   snapshots of the current wall-clock minute. When the minute ends it
   writes them as one record of the *full* tier, a summary of them as one
   record of the *rollup* tier, and any events in them as one record of the
   *events* tier. Full records are kept for 24 hours, rollups and events for
   7 days; all three limits are options.
2. **A record is JSON lines compressed with zstd, with a checksum.** JSON
   because the schema types are the contract and need a self-describing
   encoding; one frame per minute because consecutive snapshots are nearly
   the same text, which is where the compression comes from (about 6 KB
   per snapshot on the dev workstation, against about 300 KB of JSON).
   Reading is bounded: a record larger than 64 MiB is refused, and one that
   decompresses to more than 256 MiB is rejected.
3. **Two backends behind one trait, until T1 decides.** `segments`
   (default): append-only files, one per hour of snapshots and one per day
   of rollups and of events; old data is removed a whole file at a time and
   nothing is rewritten in place. `sqlite`: one database in WAL mode, built
   only with the `sqlite` cargo feature because it adds about 2 MB to the
   binary (2.2 MB without it, 4.2 MB with). A history directory keeps the backend it was created with. The
   loser of T1 is removed.
4. **One writer, any number of readers.** The recorder holds an exclusive
   lock on the directory for as long as it runs; a second recorder on the
   same directory fails at once. `tmcore query --at`, `tmcore events` and
   `tmcore history` read the files directly, with the recorder running or
   not, and see everything up to the last finished minute. A stop signal
   (SIGINT, SIGTERM) writes out the unfinished minute first.
5. **A rollup is a summary, not a smaller snapshot.** It holds the
   minimum, mean and maximum of host CPU, load, available memory, swap and
   pressure, and the processes and cgroups that mattered: the union of the
   ten busiest and the ten largest of each. Everything else about that
   minute is gone once its full record ages out. Rollup types are part of
   `tm-schema`.
6. **A query for a time answers with the last thing recorded at or before
   it**: a full snapshot if one is kept, otherwise that minute's rollup, and
   the answer says which. If the nearest data is more than five minutes
   older than the time asked about, the answer is "nothing was recorded",
   not stale data presented as that moment.
7. **Retention follows the recorded timestamps, the size cap follows disk
   use.** After each write, records older than their tier's limit go, then,
   while the store is over its cap, the oldest data goes: full snapshots
   first, summaries last. Removal is in the backend's unit (a segment file,
   or an hour of rows) and the newest unit of each tier always stays, so
   the cap cannot be met if it is smaller than an hour of snapshots plus a
   day of rollups. The default cap is 512 MiB and the smallest accepted is
   16 MiB.
8. **History is private to its owner.** The directory is mode 0700 and
   files 0600, because it holds command lines (redacted at collection, see
   [ADR 0002](0002-collection.md), which lowers the risk and does not
   remove it). The recorder refuses a history directory that is a symbolic
   link and does not follow links when it opens its files. Reading bounds
   the size of what it decodes but otherwise trusts the directory: point
   `--state-dir` only at history you or your own recorder wrote.
9. **Where it lives.** `<state dir>/history`, where the state directory is
   `--state-dir`, else `$STATE_DIRECTORY` (systemd), else
   `$XDG_STATE_HOME/tm`, else `~/.local/state/tm`.
10. **A systemd user unit is shipped, not installed.**
    `dist/systemd/user/tmcore.service` runs `tmcore run` with the hardening
    options that need no privileges. Options that give a service its own
    view of the filesystem or of user ids are left out: in a user unit they
    imply a user namespace, in which every other user's processes appear to
    belong to "nobody", and the snapshots would record that.
11. **New dependencies.** `zstd` (the C library, built from the crate's
    bundled source) for compression; `signal-hook` to turn stop signals
    into a clean shutdown without `unsafe` in this workspace; `serde` in
    `tmcore` for the report types; `rusqlite` with bundled SQLite, only
    under the `sqlite` feature. `tempfile` is test-only. zstd and its
    bindings are BSD-licensed, which the license check now allows. The
    declared minimum Rust version rises from 1.88 to 1.89, which the
    `rusqlite` release with a fixed SQLite needs (RUSTSEC-2026-0459 affects
    the older bundled copy).

## Consequences and known limits

- The recorder keeps the current minute's snapshots in memory until the
  minute ends. That is why it uses about 12 MB at the 5 s default instead of
  the 4 MB of plain sampling, and it grows with a shorter interval or more
  processes. Compressing as snapshots arrive would remove this; it is not
  done yet.
- Up to a minute of history is lost if the recorder is killed without a
  chance to flush, or loses power.
- If a write fails (a full disk), that minute's snapshots are dropped and
  the recorder exits with the error; under the shipped unit systemd restarts
  it.
- Retention trusts the clock. A clock set far into the future makes the
  recorder treat everything it holds as expired. A clock stepped back makes
  records overlap in time; queries still answer, from whichever record
  starts latest before the time asked.
- A damaged frame header in a segment file hides the rest of that file (up
  to an hour of snapshots or a day of rollups), and the next write to it
  cuts the file there. A damaged payload fails its checksum and costs that
  one record; a query that lands on it reports the error rather than
  falling back to another tier.
- SQLite does not return freed pages to the filesystem, so the database
  file stays at its high-water mark, plus a write-ahead log of a few
  megabytes; the cap counts pages in use.
- CPU cost of recording is in the T1 write-up. The 0.5% target from
  [T2](../spikes/T2-footprint.md) is still not met.
