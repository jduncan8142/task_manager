# T1: which on-disk format for history?

Date: 2026-11-28, results added 2026-11-30. Phase 2. **Measured over a
day. Recommendation: keep segments and remove SQLite. SQLite is still in
the tree; removing it is a change of its own.**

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
build, Rust 1.100, Linux 7.0, systemd 259). The machine was in ordinary
use meanwhile: a desktop session with a browser and an editor, builds,
this repository's CI a few times, and a night left idle. All six sampled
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
as the shipped unit does.

Every ten minutes a timer logged, for each recorder, the CPU time of its
process (`utime + stime` in `/proc/<pid>/stat`), its `VmRSS` and `VmHWM`,
the memory peak of its cgroup, the size of its state directory
(`du -sb`) and what `tmcore history` printed: 148 entries each. The log
and the scripts that made and read it are not in the repository.

## Results

### What a recorder costs

| | Backend | CPU, share of one core | RSS, median | RSS, highest | Cgroup memory peak |
|---|---|---|---|---|---|
| A | segments | 0.87% | 9.6 MiB | 12.6 MiB | 33 MiB |
| B | sqlite | 0.86% | 13.6 MiB | 17.2 MiB | 42 MiB |
| C | segments | 0.85% | 10.6 MiB | 13.8 MiB | 21 MiB |
| D | sqlite | 0.87% | 14.4 MiB | 17.7 MiB | 26 MiB |
| E | segments | 0.86% | 12.5 MiB | 13.6 MiB | 35 MiB |
| F | sqlite | 0.86% | 13.3 MiB | 15.3 MiB | 43 MiB |

CPU is the ticks between consecutive log entries of the same process over
the time between them, so the minutes before an exit (see Restarts) are
not in it. The cgroup figure includes file cache charged to the unit.

CPU is the same for both. It is also above the 0.64% of the short runs
in [T2](T2-footprint.md), and the 0.5% target is still not met. Each
figure was measured with five other recorders sampling.

SQLite holds about 4 MiB more than the segments recorder beside it, except
in the last pair, where it is under 1 MiB. C and E ran the larger binary
and sit 1 to 3 MiB above A, so some of what is charged to SQLite here is
the binary and not the store. The binaries are 2.2 MB without SQLite and
4.3 MB with it (stripped release).

### What a day takes on disk

Both backends wrote the same records at the same rate: one of snapshots
and one rollup a minute.

| | Per record | Per day |
|---|---|---|
| Snapshots (a minute of twelve) | 73.8 KB, which is 6.1 KB a snapshot | 101.3 MiB |
| Rollups | 3.1 KB | 4.25 MiB |
| Events | six in the whole run | 548 bytes |

That is what the short runs extrapolated to (about 100 MB and 5 MB).

After 24 hours A's directory held 105.6 MiB, which is the records and
nothing else to speak of. B's database was 108.3 MiB by `tmcore history`,
3% more than its records, and its directory 112.2 MiB: the write-ahead log
stayed at about 4 MiB for the whole run. After a clean stop the log is gone
and the file alone remains.

At the default retention a store settles at about 135 to 140 MiB: 24 to 25
hours of snapshots and 7 to 8 days of rollups. The 512 MiB default cap is
not approached.

### Retention

C and D kept snapshots for one hour (`--keep-full-hours 1`). From hour 3
to the end:

| | Snapshots held, shortest | median | longest | Directory, largest |
|---|---|---|---|---|
| C, segments | 1.15 h | 1.65 h | 1.98 h | 13.2 MiB |
| D, sqlite | 1.00 h | 1.02 h | 1.02 h | 14.4 MiB |

Both held. SQLite removes rows at the cutoff; segments remove a file once
everything in it is old enough, so they hold up to an hour more, as the
option's help says. D's database stayed at 10.3 MiB while holding 8.7 MiB
of records: SQLite reuses freed pages and does not give them back.

With the defaults, A removed its first file of snapshots between 24.2 and
24.4 hours (the log has an entry every ten minutes): the file of the run's
first hour, which held fifteen minutes.

### The size cap

E and F were capped at 64 MiB, the smallest `tmcore run` accepts. Both
reached it at about hour 15.

| | Directory, largest | Range once at the cap | Snapshots held at the cap | Rollups and events |
|---|---|---|---|---|
| E, segments | 63.9 MiB | 59.4 to 63.9 MiB | 12.8 to 15.0 h | all kept |
| F, sqlite | 68.2 MiB | about 68 MiB | 13.2 to 14.6 h | all kept |

E never went over its cap. Each time it reaches it an hour's file goes,
about 4.5 MiB, which is the range.

F's own count never went over 64.0 MiB, and its directory was 68.2 MiB.
[ADR 0003](../adr/0003-history.md) says why: the cap counts pages in use.
The file stays at its high-water mark (64.1 MiB after the run) and the
write-ahead log of about 4 MiB is beside it. The log does not grow with the
cap, so this is 6.5% at the smallest cap and under 1% at the default.

A 24-hour recording within its disk cap is an exit criterion of phase 2.
E meets it. No recorder at the default cap came near it.

### Reading it back

Run against A's and B's stores after 24 hours, with their recorders still
writing: 21 runs of each command, the first not counted. The times
include starting the process. The file cache was warm. A `query --at`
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
start thousands of processes. The other six came unprovoked: about one for
each recorder each day (six in 146 recorder-hours). After every one the
store was readable and recording carried on. An event recorded twenty
seconds before one of the exits is in that recorder's store. What such an
exit loses of the minute being written was not measured.

Planned: at the end E and F were restarted with `systemctl restart`. Both
stopped and started within the same second. Eighty seconds later each
held two more rollups (the minute in progress, written at the stop, and
the next), and a query for 100 seconds earlier was answered with a
snapshot from before the restart.

### Events

Five recorders hold the same six events, all `pressure_high`: four for
CPU and two for I/O, each with a ten-second average of 20 to 22% against
the threshold of 20%. C holds five. The one it lacks peaked at 20.7%:
recorders sample at moments of their own, and one that barely crosses the
threshold is seen by some and not by others. One of the CPU events is the
CI run. There were no OOM kills, and no recorder reported a snapshot too
large to store whole.

## What the run does not show

- Suspend and resume. The machine does not sleep.
- Latency with a cold file cache.
- Rollup retention, which takes more than seven days, and the default cap.
- Another machine, or another day. This was one day on one desktop with
  about 600 processes and 200 cgroups.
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

What it costs is 2.1 MB of binary, a few MiB of memory, a bundled C
library with advisories of its own to follow, and a minimum Rust version of
1.89 where 1.88 would do.

**Segments stay. SQLite, the `sqlite` feature, `rusqlite` and the
`--backend` option should go.** That is not done here.
