# T1: which on-disk format for history?

Date: 2026-11-28. Phase 2. **Not decided yet: the 24-hour run has not
happened.**

## The candidates

Both are implemented behind the same trait in `crates/tm-store`, hold the
same records (a zstd-compressed minute of JSON, see
[ADR 0003](../adr/0003-history.md)) and pass the same tests.

- **segments** (default): append-only files, one per hour of snapshots, one
  per day of rollups and of events, or less: a new file is started at
  8 MiB. No dependency beyond zstd.
- **sqlite**: one SQLite database in WAL mode, a row per record. Behind the
  `sqlite` cargo feature.

## What is known so far

Short smoke runs (130 s each, 5 s interval, dev workstation, about 575
processes and 192 cgroups, release build, `scripts/footprint.sh`; the
third set in [T2](T2-footprint.md), which says how far it is from the
code as it is now):

| | no history | segments | sqlite |
|---|---|---|---|
| CPU, share of one core | 0.65% | 0.64% | 0.64% |
| Memory (RSS) | 4.1 MiB | 8.4 MiB | 10.9 MiB |
| Binary size (stripped release, Rust 1.100) | | 2.2 MB | 4.3 MB |
| `query --at` (1 and 2 minutes ago) | | about 10 ms | about 10 ms |

Both wrote about 6 KB per snapshot and 3.6 KB per one-minute rollup, which
extrapolates to roughly 100 MB a day of snapshots and 5 MB a day of
rollups: about 140 MB for the default retention, well inside the 512 MiB
default cap.

These runs are far too short to choose on. Two minutes means two or three
writes, and the three CPU figures are within what single runs vary by
(in an earlier set the run without history came out dearer than either
run with it, see [T2](T2-footprint.md)): the first row says nothing about
which is cheaper. The query latency and the sizes per snapshot and per
rollup are from an earlier build and have not been measured again since.
The
extrapolated sizes assume the first minutes of a run are typical of a day,
and query latency over a day of data is not measured at all.

## What the 24-hour run has to answer

1. Bytes per day for each tier, as actually written over a working day
   (process churn, browser tabs, builds), and real disk use including
   SQLite's file high-water mark and write-ahead log.
2. CPU and memory of the recorder over the day, for each backend.
3. Latency of `tmcore query --at` for now, an hour ago and 23 hours ago,
   and of `tmcore events` and `tmcore history`, with a day of data.
4. That retention and the size cap hold. With the defaults a 24-hour run
   cannot show either: a segment file goes only once everything in it is
   over 24 hours old, so the snapshot tier first shrinks at about 25 hours,
   and at an estimated 140 MB the 512 MiB cap is never reached. So either
   the run lasts at least 27 hours, or (better, and they can run
   alongside) more recorders show one thing each: a pair with
   `--keep-full-hours 1` for retention, which then keeps too little to
   reach any cap, and a pair with `--max-mb 64`, the smallest accepted,
   for the cap, which at the estimated 100 MB a day of snapshots is
   reached after about 15 hours.
5. Behaviour across suspend and resume, and across a recorder restart.

## How it could be run

Two recorders side by side, one per backend, each with its own
`--state-dir`, so both see the same day. The segments one should run from
the shipped systemd unit, which so far has only been tried as a transient
unit for a few seconds, never loaded from the file. SQLite removes rows
exactly at the cutoff and segment files go a file at a time, so sizes are
compared over equal windows, not at one moment. That doubles the sampling load
while it runs, which does not disturb the comparison between them but does
mean the CPU figures are each measured, not shared. The alternative is one
backend per day, which compares two different days.

## Decision rule

Segments are the default because they need no extra dependency and keep
the binary smaller. SQLite has to earn its 2 MB: it stays only if the run
shows a clear advantage in query latency or disk use that matters at this
scale. Whichever loses is removed, along with the `--backend` option.
