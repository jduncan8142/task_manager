# T1: which on-disk format for history?

Date: 2026-11-28, results added 2026-11-30, unclean stops 2026-12-02,
decision 2026-12-05.
Phase 2. **Measured over a day. Recommendation: keep segments and remove
SQLite. Decided 2026-12-05: segments. SQLite has been removed, and what
follows describes both as they were.**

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
hardening options was not recorded, so the run says nothing about B to F
under them: that is every SQLite recorder, and the two segments recorders
that showed retention and the cap. A is known to have run from the file,
and removed its first file of snapshots under those options. The state
directories looked at (A's, B's and E's) were as the store makes them:
directories 0700, and every file 0600, SQLite's write-ahead log and its
shared-memory file (`-shm`) among them.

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
backends is not much more than the spread within one. A also ran the
smaller binary. At their highest the segments recorders reached 12.6 to
13.8 MiB, inside the 14.3 MiB (15 MB) that T2 allows, and the three SQLite
recorders 15.3 to 17.7 MiB, over it.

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
After a stop that closes the database the log is gone and built again:
`systemctl stop` does that, and so did each of the exits below, which
return through `main`. After a kill or a power cut it stays and is read
back.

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
everything in it is old enough, so they hold about an hour more, as the
option's help says. To be exact it is an hour and seven minutes (six for
the longest a record can reach, and retention runs as a minute is
written), and 1.98 hours is only the longest the ten-minute log caught:
by the code the longest held was about 2.1 hours.

D's own count grew with its rollups to 10.3 MiB for 8.7 MiB of records.
That is not freed pages, which the count leaves out. A reviewer who
rebuilt such a table found the same ratio and the reason: a rollup of
3.1 KB takes a page of 4 KiB to itself. The same kind of slack, rows
that do not pack into pages of 4 KiB, is B's 3%.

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

F's own count never went over 64.0 MiB, and its directory was 68.2 MiB:
its cap counted pages in use. The file stays at its high-water mark (64.1 MiB after the run) and the
write-ahead log of about 4 MiB is beside it. On this machine that is 6.5%
at the smallest cap and would be under 1% at the default. The log can be
larger than it was here. When it starts again after a checkpoint it is
cut back to 8 MiB, or to the write then being made if that is larger,
and a single record can be tens of MiB on a crowded machine; and for as
long as a reader is in the middle of a query the log cannot start again
at all. None of that was measured. SQLite also keeps the rows that
retention or the cap removed in its free pages until they are written
over, so `--keep-full-hours` bounds what a query returns and not what
the file holds.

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
those tests: about one for each recorder each day on average (six in 146
recorder-hours), and unevenly: none to three for a recorder, and three of
the six within an hour. What else the machine was doing at those moments
was not recorded; one came 65 seconds after an I/O pressure event. After
every one the store was readable and recording carried on. Such an exit
loses only the sample that failed, the ten seconds until the restart and
the one interval a recorder needs after a start before its first
snapshot: `main` writes the minute in progress on its way out, which is
why an event recorded twenty seconds before one of the exits is in that
recorder's store.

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
- B to F under the unit's hardening options.
- What a stop loses that gives the recorder no chance to write. That was
  tested afterwards: see the next section.

## Unclean stops

Added 2026-12-02. Three questions: what does each backend sync, what does
a killed recorder leave, and what does a power cut leave. The scripts and
their logs are not in the repository.

### What each backend syncs

Both hold the minute being collected in memory and write it when the
next minute's first snapshot arrives, so a recorder that is stopped
without warning loses what it holds whatever the format: up to a minute
and two sampling intervals, which is 70 seconds at the default of 5 s.
Usually it is a minute and one interval where the interval divides a
minute, 65 seconds at the default. The second interval goes when a
recorder's samples fall a few milliseconds before a minute's end, so
that a minute now and then holds one snapshot more; and a late sample or
a slow write adds its delay. Reviewers measured the age of the newest stored
snapshot on the built binary: 65 s at 5 s for recorders started at
ordinary moments, and 70 s at some writes for two started 2 ms before a
5 s mark; 70 s at 7 s; 120 s at 40 s; 180 s at 90 s.

- **segments** write a record with one call and sync it (`fdatasync`)
  before going on. They never sync a directory (since #14 they do,
  when a file is made), so the name of a new
  file (one an hour, one a day, or at 8 MiB) is safe only because ext4
  commits it with the file's first sync, which is more than a filesystem
  has to do.
- **sqlite** was set to `synchronous=NORMAL`. In WAL mode that syncs
  nothing at a commit: only at a checkpoint, which comes about every
  4 MiB of log (some 40 minutes of the workstation's history, by two
  reviewers' simulations), and when a log is begun. Until then a record
  is as safe as the kernel's own write-back makes it. It was then set
  to `FULL` (#7), which synced the log at every commit. SQLite does sync the
  directory when it makes its log.

With `FULL`, a minute costs SQLite a sync for each record it adds, two or
three, which is what segments cost (an `fsync` where segments use
`fdatasync`). As measured for this section, on 2026-12-02, it cost one
more each time retention removed anything from a tier and for every
minute of records the cap removed, where segments remove a file without
a sync. Reviewers counted them then: two a minute for either format on
a new store; for SQLite three once retention removed snapshots each
minute and four once it removed rollups too; and about 950 to 1,570 in
one write, in three tests, when the cap had that many small records to
remove. One of those writes took over two seconds, which at an interval
of 1 or 2 s delayed the next sample, and the cap did the same again at
each write, for as long as large records kept coming, until the small
records were gone. One of the three figures is from a 4 MiB record of
events over rollups of 3 KB; the timing is one machine's, whose storage
was not recorded; and a week holds about 10,080 rollups, which is how
many there can be to remove.

On 2026-12-05, before SQLite was removed, all that a write removed was
made one transaction, and the size of the events' records was asked for
once a write, where the events' share of the cap as first written
summed them again at every removal. A reviewer's flood over 9,000 small
records of events had taken 3.5 to 10.3 s a write, for up to 1,768
removals and 1,792 syncs; after, the same writes took 0.06 to 0.13 s
and made 5 to 7 syncs (release builds on one machine, where a sync
costs about 0.25 ms; most of the time saved there was the sum). At the
cap, another reviewer's call that removed about 2,400 small records
made 6 syncs, and 2,423 with the transaction taken out (a debug build,
an 8 MiB cap).

### A killed recorder

On the dev workstation, a throwaway recorder for each backend at a 1 s
interval, killed with `SIGKILL` 50 times: 25 times somewhere in a
minute, and 25 times the moment a write to the store could be seen from
outside. After each kill the store was read with `tmcore history`,
`tmcore query --at now` and `tmcore events`, and the recorder started
again. Then, 20 times, a copy of the store had a file cut short at a
random point, was read, and was given to a recorder that ran a few
seconds and stopped cleanly. For SQLite the file was the write-ahead log
a kill had left, cut by up to 150 KB. For segments it was by turns a file
of snapshots, cut by up to 150 KB, and a file of rollups, cut by up to
2.5 KB; no kill had let a rollup be written, so a recorder was first run
for two clean minutes, and the ends that were cut had been written by
that run and not left by a kill. Four cuts of a file of snapshots as a
kill had left it, made before that and not counted below, went the same
way.

| | segments | sqlite, `NORMAL` | sqlite, `FULL` |
|---|---|---|---|
| Read back and recorder started again, of 50 kills | 50 | 50 | 50 |
| A record seen after one kill and missing after a later one | none | none | none |
| The record being written was lost, of 25 kills aimed at a write | 3 | 12 | 11 |
| Cut files read back, new records added and found, of 20 | 20 | 20 | 20 |

"Read back" here and below means that no command failed to read the
store. `tmcore query --at now` does exit 1, saying that nothing was
recorded around that time, when the newest snapshot is over five minutes
old or there is none: after the first kill of the segments run, after two
kills of the `NORMAL` run, and after six power cuts of the `NORMAL` run
below. That is the right answer from a store that has lost that much.
After a power cut each of the last eight minutes was asked for as well,
and some of those queries exited 1 too. What they printed was not kept;
which ones did fits a store that held nothing for that minute, in every
case.

- Two aimed kills left half a segment record on disk, and a third came
  as the next writer was cutting that off, before it wrote its own. None
  of the three records was there afterwards and nothing complained: a
  reader stops at half a frame and the next writer cuts it off, as
  designed.
- SQLite lost the record more often, most likely because it writes one
  in many small steps where segments use one call, and the kills were
  aimed at the first sign of a write. In ordinary running the time spent
  writing is a few milliseconds a minute for either, so these counts say
  that both recover, not how often a record is lost.
- The 25 kills "somewhere in a minute" fell, all but the first of each
  run, in the first 31 seconds of a minute, because each followed a kill
  at a minute's end. They show what is lost from memory and little else.
- With either format, a kill between a minute's snapshots and its rollup
  leaves that minute without a rollup: once the day of full detail has
  gone, a minute is missing from the week. Seen every time an aimed kill
  kept its record. Not fixed here (`TODO.md`).
- In the `NORMAL` run the SQLite database file was still 4 KB after 27
  minutes: everything was in the log, which the kernel keeps for a
  killed process. A kill cannot show what `NORMAL` risks.

### A power cut

A QEMU/KVM guest with the workstation's kernel (7.0), an ext4 filesystem
(ordered mode) on a virtual disk, and both recorders side by side at the
default 5 s interval. The guest ran a handful of processes, so a record
was about 3 KB. QEMU was killed at a random moment 65 to 150 seconds
after the recorders started, 16 times, with the kernel's default
write-back (dirty pages written after 30 seconds). Then 6 more times,
120 to 200 seconds in, with write-back put off to ten minutes in the
guest, to see what does not depend on the kernel's timing. After each
cut the guest was started again, the filesystem recovered its journal,
and each store was read as above, with a query for each of the last
eight minutes.

The same schedule was run twice: with SQLite as it was (`NORMAL`), and
with `FULL`. Segments ran both times.

| | segments (44 cuts) | sqlite, `NORMAL` (22) | sqlite, `FULL` (22) |
|---|---|---|---|
| Read back after the cut | 44 | 22 | 22 |
| Default write-back: cuts that lost minutes already written | 0 of 32 | 10 of 16 | 0 of 16 |
| Write-back put off: cuts that lost minutes already written | 0 of 12 | 6 of 6 | 0 of 6 |

- **segments** never lost a record they had written. What was gone was
  what had been in memory: the minute in progress, and in 2 cuts of the
  44 the minute before it as well, because the cut came within one
  interval of the minute's end, before it was written.
- **sqlite with `NORMAL`** lost the last minute it had written in 10 of
  the 16 cuts at default write-back: in one of them all it held, and
  three times in two cuts running, which left two minutes missing. With
  write-back put off it lost everything recorded since the guest
  started, every time: after six runs it held nothing newer than
  seventeen minutes.
- **sqlite with `FULL`** lost what segments lost, cut for cut. The two
  stores held the same number of records after every one of the 22.

What this does not show:

- A drive's own write cache. Killing QEMU loses the guest's memory, not
  what the guest had already handed to its disk.
- A machine of any size. A record was under one page of 4 KiB, so no cut
  fell inside a record of many pages for either format.
- A SQLite store that has made a checkpoint. In every test the database
  file was still 4 KB and everything was in the log, so nothing landed
  during or after a checkpoint, where a store spends most of its life.
- A filesystem other than ext4, which matters for segments: the name of
  a new file is not synced (above). The cuts did not test that even on
  ext4: none came within twenty seconds of a file being made, long after
  ext4 had committed it on its own. A reviewer tested it there with
  segments alone, and the name was on disk with the first sync.
- Each recorder on a filesystem of its own. The two shared one and its
  journal, so a sync by either committed the other's metadata as well.
- Events. None of these runs wrote one. A minute's events were written
  after its rollup (until #12, which writes them before it and makes
  them again at the next start), so a stop between the two left them out of what
  `tmcore events` reads; they are still in that minute's snapshots for
  the day those are kept.
- The shipped unit. The kill test ran from a script and the guest's
  recorders as root from an initramfs, so `FULL` has not run under the
  unit's options. A reviewer found that a sync that fails ends the
  recorder with an error, as for segments, and that one that hangs holds
  up sampling and a clean stop, since a recorder samples and writes on
  one thread; systemd would kill a recorder that took over its stop
  timeout, and the minute in memory would go.
- What `FULL` costs over a day. SQLite's figures over the day above were
  measured with `NORMAL`.

## Recommendation

By the rule above SQLite needed a clear advantage in query latency or in
disk use. In latency there is none: the two are within 5 ms of each other,
each ahead somewhere. In disk use it is behind: 3% more by its own count,
6% more on disk, and over its cap by its write-ahead log.

What it does better is hold retention to the minute and its count to the
cap, where segments keep about an hour more and give back an hour at a
time. Neither matters at this scale, and both are how segments are
documented to behave.

What it costs is 2.1 MB of binary, a few MiB of memory, the second of two
bundled C libraries with its advisories to follow (zstd stays either
way), and a minimum Rust version of 1.89 where 1.88 would do.

**Recommended: segments stay, and SQLite, the `sqlite` feature, `rusqlite`
and the `--backend` option go.** That was decided on 2026-12-05 and has
been done (below).

The tests of unclean stops, made after this was written, do not change
it. They found a fault in how SQLite was set up and, once that was put
right, nothing between the formats in what a power cut lost. Under kills
aimed at a write SQLite lost the record more often (11 of 25 against 3),
which says little about ordinary running.

## Decision

2026-12-01: the maintainer said he was thinking of keeping both formats
for now, until the power-loss case could be tested; that the project has
to make sure no data is lost in an unclean stop; and that the project
would need data for each app.

2026-12-05: the maintainer decided for segments: SQLite goes if it
helps neither performance nor durability. That it helps neither is the
author's reading of the measurements above, and it holds for SQLite as
built. One thing it could have done was not built: with one transaction
for all that a minute adds, a stop could not have left a minute without
its summary, or a minute's events out of what `tmcore events` reads.
Segments leave both of those small gaps (`TODO.md` names what would
close them). The question put with the tests of unclean stops, whether
power cuts in a guest are enough, was not answered separately; the
decision was made with those tests as they are. SQLite has been removed
(the backend, the `sqlite` feature, `rusqlite`, the `--backend`
option), and the minimum Rust version is 1.88 again. Its code is in the
repository's history up to #8. A directory that holds a SQLite history,
or the log one left behind, is still recognized, and refused.

On unclean stops, the maintainer accepted what is lost by design at the
default settings, up to about 70 seconds, and asked that how often
history is written be adjustable, with a test that sets its floor. That
was built next (#10, and #11 for which lengths are accepted):
`--write-every`, 10 to 60 seconds in lengths that divide a minute, with
the measurement behind the floor in ADR 0003. This write-up describes the
recorders as they were, writing once a minute.

On data per app, the maintainer meant both: what a summary holds for
each app, and one app's history over time. The second was looked at
that day. The summaries on the dev workstation, about 6.4 days of them
(9,287 records, 26.7 MiB as stored), were read and decoded in 0.35 s,
and a day of them in 0.06 s (a release build, segments, each timed
once), so one app's history can be had by going through the summaries,
for the minutes where the app is in them. SQLite as built is expected
to have done the same, since both formats kept the same compressed
records by time; that was not measured.
What a summary keeps for each app is in `TODO.md`, under phase 3.
