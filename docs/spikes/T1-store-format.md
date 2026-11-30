# T1: which on-disk format for history?

Date: 2026-11-28, results added 2026-11-30. Phase 2. **Measured over a
day. Recommendation: keep segments and remove SQLite. That is for the
maintainer to decide; until then both are in the tree.**

## The candidates

Both are implemented behind the same trait in `crates/tm-store`, hold the
same records (a zstd-compressed minute of JSON, see
[ADR 0003](../adr/0003-history.md)) and pass the same tests.

- **segments** (default): append-only files, one per hour of snapshots, one
  per day of rollups and of events, or less: a new file is started at
  8 MiB. No dependency beyond zstd.
- **sqlite**: one SQLite database in WAL mode, a row per record. Behind the
  `sqlite` cargo feature.

## Decision rule

Set before the run: segments are the default because they need no extra
dependency and keep the binary smaller. SQLite has to earn its 2 MB: it
stays only if the run shows a clear advantage in query latency or disk use
that matters at this scale. Whichever loses is removed, along with the
`--backend` option.

## The run

Six recorders ran side by side on the dev workstation for 24.4 hours from
the morning of 2026-11-29, built from the commit that merged #4 (release
build, Rust 1.100, Linux 7.0, systemd 259), a Sunday morning to a Monday
morning. The machine was in ordinary use meanwhile: a desktop session
with a browser and an editor, builds, this repository's CI a few times,
and a night left idle. All six sampled
every 5 seconds, the default.

| | Backend | Options | There to show |
|---|---|---|---|
| A | segments | defaults | the recorder as it ships |
| B | sqlite | defaults | the comparison |
| C | segments | `--keep-full-hours 1` | retention |
| D | sqlite | `--keep-full-hours 1` | retention |
| E | segments | `--max-mb 64` | the size cap |
| F | sqlite | `--max-mb 64` | the size cap |

A ran the binary built without SQLite from `dist/systemd/user/tmcore.service`,
installed and enabled as the README says: the first time that unit was
loaded from its file. B to F ran the binary built with `--features sqlite`
as transient user units that systemd restarts ten seconds after a failure,
as the shipped unit does. Whether those five also carried the unit's
hardening options was not recorded, so the run says nothing about SQLite
under them. The state directories were as the store makes them:
directories 0700, and every file 0600, SQLite's write-ahead log and its
index among them.

Every ten minutes a timer logged, for each recorder, the CPU time of its
process (`utime + stime` in `/proc/<pid>/stat`), its `VmRSS` and `VmHWM`,
the memory peak of its cgroup, the size of its state directory
(`du -sb`) and what `tmcore history` printed: 148 entries each. The log
and the scripts that made and read it are not in the repository.

## Results

### What a recorder costs

| | Backend | CPU, share of one core | RSS, median | RSS, highest | Cgroup memory peak |
|---|---|---|---|---|---|
| A | segments | 0.87% | 9.5 MiB | 12.6 MiB | 33 MiB |
| B | sqlite | 0.86% | 13.6 MiB | 17.2 MiB | 42 MiB |
| C | segments | 0.85% | 10.6 MiB | 13.8 MiB | 21 MiB |
| D | sqlite | 0.87% | 14.3 MiB | 17.7 MiB | 25 MiB |
| E | segments | 0.86% | 12.5 MiB | 13.6 MiB | 35 MiB |
| F | sqlite | 0.86% | 13.3 MiB | 15.3 MiB | 43 MiB |

CPU is the ticks between consecutive log entries of the same process over
the time between them, so the minutes before an exit (see Restarts) are
not in it. The cgroup figure includes file cache charged to the unit.

CPU is the same for both. It is also above the 0.64% of the short runs
in [T2](T2-footprint.md), and the 0.5% target is still not met. Each
figure was measured with five other recorders sampling.

Memory is above the short runs too, which gave 8 to 9 MiB for segments.
SQLite holds about 4 MiB more than the segments recorder beside it, except
in the last pair, where it is under 1 MiB. The three segments recorders
differ among themselves by up to 3 MiB, so the difference between the
backends is not much more than the spread within one. Every segments
recorder stayed inside the 15 MB that T2 allows; B and D went to 17.2
and 17.7 MiB at their highest.

The binaries are 2.2 MB without SQLite and 4.3 MB with it (stripped
release).

### What a day takes on disk

Both backends wrote the same records at the same rate: one of snapshots
and one rollup a minute. The figures per day are the growth from hour 1
to hour 23, the same window for both. Sizes per record are in KB of
1,000 bytes, sizes per day in MiB.

| | Per record | Per day |
|---|---|---|
| Snapshots (a minute of twelve) | 73.8 KB, which is 6.1 KB a snapshot | 101.3 MiB |
| Rollups | 3.1 KB | 4.25 MiB |
| Events | six in the whole run | 548 bytes |

In MB that is 106 and 4.5 a day, against the 100 and 5 the short runs
extrapolated to.

After 24 hours A's directory held 105.6 MiB, which is the records and
nothing else to speak of. B's database was 108.3 MiB by `tmcore history`,
3% more than its records, and its directory 112.2 MiB. The difference is
the write-ahead log. The run's log does not hold its size, only the
directory and the store's own count, and those were never more than
about 4 MiB apart; the file itself was sized once, at the end, at 4.0 MiB.
After a stop, clean or not, the log is gone and built again.

At the default retention a store would settle at about 131 to 140 MiB: 24
to 25 hours of snapshots and 7 to 8 days of rollups. The 512 MiB default
cap is not approached.

### Retention

C and D kept snapshots for one hour (`--keep-full-hours 1`). From hour 3
to the end:

| | Snapshots held, shortest | median | longest | Directory, largest |
|---|---|---|---|---|
| C, segments | 1.15 h | 1.65 h | 1.98 h | 13.2 MiB |
| D, sqlite | 1.00 h | 1.02 h | 1.02 h | 14.4 MiB |

Both held. SQLite removes rows at the cutoff; segments remove a file once
everything in it is old enough, so they hold up to an hour more, as the
option's help says. To be exact it is an hour and six minutes, and 1.98
hours is only the longest the ten-minute log caught: by the code the
longest held was about 2.1 hours.

D's own count grew with its rollups to 10.3 MiB for 8.7 MiB of records.
That is not freed pages, which the count leaves out. A reviewer who
rebuilt such a table found the same ratio and the reason: a rollup of
3.1 KB takes a page of 4 KiB to itself. The same slack is B's 3%.

With the defaults, A removed its first file of snapshots between 24.2 and
24.4 hours (the log has an entry every ten minutes): the file of the run's
first hour, which held fifteen minutes.

### The size cap

E and F were capped at 64 MiB, the smallest `tmcore run` accepts. Both
reached it at about hour 15.

| | Directory, largest | Range once at the cap | Snapshots held at the cap | Rollups and events |
|---|---|---|---|---|
| E, segments | 63.9 MiB | 59.4 to 63.9 MiB | 12.8 to 15.0 h | all kept |
| F, sqlite | 68.2 MiB | 65.9 to 68.2 MiB | 13.2 to 14.6 h | all kept |

E was never seen over its cap in the log's 148 entries. Each time it
reaches it the oldest hour's file goes, some 4 MiB.

F's own count never went over 64.0 MiB, and its directory was 68.2 MiB.
[ADR 0003](../adr/0003-history.md) says why: the cap counts pages in use.
The file stays at its high-water mark (64.1 MiB after the run) and the
write-ahead log of about 4 MiB is beside it. On this machine that is 6.5%
at the smallest cap and would be under 1% at the default. The log can be
larger than it was here: it is cut back to 8 MiB after a checkpoint, and
a single record can be tens of MiB on a crowded machine. That was not
measured.

A 24-hour recording within its disk cap is an exit criterion of phase 2.
E meets it, on this day's data. No recorder at the default cap came near
it.

### Reading it back

Run against A's and B's stores after 24 hours, with their recorders still
writing: 21 runs of each command, the first not counted. Both stores were
read with the binary built with SQLite. The times include starting the
process. The file cache was warm. A `query --at`
answer is about 330 KB of JSON.

| Command | segments, median (range) | sqlite, median (range) |
|---|---|---|
| `tmcore query --at now` | 18.2 ms (17.2 to 19.4) | 13.6 ms (11.5 to 18.3) |
| `tmcore query --at "1h ago"` | 13.1 ms (11.6 to 15.2) | 13.4 ms (11.7 to 14.8) |
| `tmcore query --at "12h ago"` | 12.6 ms (11.5 to 13.9) | 12.9 ms (11.6 to 13.9) |
| `tmcore query --at "23h ago"` | 12.8 ms (10.8 to 15.2) | 13.4 ms (12.2 to 15.6) |
| `tmcore events` | 1.5 ms (0.9 to 2.1) | 1.8 ms (1.2 to 2.4) |
| `tmcore history` | 4.9 ms (4.0 to 5.8) | 7.3 ms (6.6 to 8.7) |

Everything answers in under 20 ms. The largest difference is 5 ms, for the
latest snapshot, in SQLite's favour; `tmcore history` is 2 ms the other
way.

### Restarts

Not planned: seven times a recorder exited with `cannot read /proc: No
such file or directory` and systemd restarted it ten seconds later. B did
three times, C twice, D and E once, A and F never. That is the fault #5
fixed, found by this run three hours in; the binaries of the run predate
the fix. One of C's exits came during a CI run of #5's own tests, which
start thousands of processes. The other six were not during a run of
those tests: about one for each recorder each day (six in 146
recorder-hours). What else the machine was doing at those moments was not
recorded; one came 65 seconds after an I/O pressure event. After every one the
store was readable and recording carried on. An event recorded twenty
seconds before one of the exits is in that recorder's store. What such an
exit loses of the minute being written was not measured.

Planned: at the end E and F were restarted with `systemctl restart`. Both
stopped and started within the same second. Eighty seconds later each
held two more rollups (the minute in progress, written at the stop, and
the next), and a query for 100 seconds earlier was answered with a
snapshot from before the restart.

### Events

Five recorders hold six events at the same moments, all `pressure_high`:
four for CPU and two for I/O, each with a ten-second average of 20 to 22%
against the threshold of 20%. C holds five. The one it lacks was recorded
by the others at 20.7%, which is the reading at which each first saw the
threshold crossed: recorders sample at moments of their own, and one that
barely crosses is seen by some and not by others. One of the CPU events is the
CI run. There were no OOM kills, and no recorder reported a snapshot too
large to store whole.

## What the run does not show

- Suspend and resume. The machine does not sleep.
- Latency with a cold file cache.
- Rollup retention, which takes more than seven days, and the default cap.
- The cap under what it is for: large records, or a flood of events
  ([ADR 0003](../adr/0003-history.md), under its consequences). Both
  recorders kept every rollup and event because nothing pressed on them.
- Another machine, or another day. This was one day, mostly a Sunday, on
  one desktop with about 600 processes and 200 cgroups.
- What an unplanned exit loses.

## Recommendation

By the rule above SQLite needed a clear advantage in query latency or in
disk use. In latency there is none: the two are within 5 ms of each other,
each ahead somewhere. In disk use it is behind: 3% more by its own count,
6% more on disk, and over its cap by its write-ahead log.

What it does better is hold retention to the minute and its count to the
cap, where segments keep up to an hour more and give back an hour at a
time. Neither matters at this scale, and both are how segments are
documented to behave.

What it costs is 2.1 MB of binary, a few MiB of memory, the second of two
bundled C libraries with its advisories to follow (zstd stays either
way), and a minimum Rust version of 1.89 where 1.88 would do.

**Recommended: segments stay, and SQLite, the `sqlite` feature, `rusqlite`
and the `--backend` option go.** That is not decided and not done here.
