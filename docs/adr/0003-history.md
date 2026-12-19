# 0003: How history is kept

Date: 2026-11-28, last changed 2026-12-05. Status: accepted; the size
of the events' share of the cap is the author's choice. The on-disk format is segment files: spike
[T1](../spikes/T1-store-format.md) compared them with SQLite over a day
and under unclean stops. On 2026-12-05 the maintainer decided that
SQLite goes if it helps neither performance nor durability; as built and
measured it helped neither, and it has been removed. The share in item 7, and that the oldest events go
past it, were the choice of the change that added them (#8). On
2026-12-05 the maintainer confirmed that the oldest go. The size of the
share was recommended to him with that and he did not speak to it: the
eighth stays as built, which is the author's choice.

## Context

Phase 2 adds history: what the machine looked like at a time in the past.
[ADR 0001](0001-initial-decisions.md) set the shape (a day of full detail,
a week of one-minute summaries, a size cap, configurable) and left the
on-disk format to a spike.

## Decisions

1. **Three tiers, one record per minute.** The recorder compresses the
   snapshots of the current wall-clock minute as they arrive, and
   summarizes them as it goes. When the minute ends it writes them as one
   record of the *full* tier, the summary as one record of the *rollup*
   tier, and any events in them as one record of the *events* tier:
   the snapshots first, then their events, and the rollup last, so that
   after a stop a rollup that reaches as far as the newest snapshots
   says that their events were written too (a tier that could not be
   written while the others could is another matter). Each
   tier is written whether or not another could be. `--write-every`
   (10, 12, 15, 20, 30 or 60 seconds, default 60) has the snapshots and
   the events written more often: a record of each when a stretch of
   that length on the wall clock ends, counted from the Unix epoch. The
   rollup stays one a minute, written when the minute ends, which is why
   60 is the longest setting as well as the default; that, like the
   floor, is the author's choice. Only lengths that divide a minute are
   accepted (the maintainer, 2026-12-06). A record is cut at the end of
   every minute as well, so any other length would have up to one
   record more a minute, the short one that the end of the minute cuts
   off: about as many records as the next shorter length that does
   divide a minute, or more, while losing more. 45 would write as often
   as 30, and 25 a little more often than 20; reviewers measured that
   while every length from 10 to 60 was accepted, as it was when the
   setting was added (#10). The setting is not checked against
   `--interval`: where the sampling interval is as long or longer,
   every snapshot is a record of its own, as it is at the default from
   `--interval 60` up. That too is the author's choice. What a short
   setting costs is under the consequences.
   Full records are kept
   for 24 hours, rollups and events for 7 days; both limits are options.
   "Kept for" is a minimum: the store removes a whole segment
   file once everything in it is old enough, so snapshots can stay about
   an hour longer at most, and rollups and events about a day longer.
2. **A record is JSON lines compressed with zstd, with a checksum.** JSON
   because the schema types are the contract and need a self-describing
   encoding; one frame per minute (unless `--write-every` asks for
   shorter) because consecutive snapshots are nearly
   the same text, which is where the compression comes from (about 6 KB
   per snapshot on the dev workstation, against about 300 KB of JSON).
   Sizes are bounded on both sides. The writer adds no snapshot to a
   record that would then hold 60 MiB of snapshots before compression,
   or that holds 16,384 events or 4 MiB of events, so a minute too large
   for one record becomes several, each with a summary of its own: a
   machine whose snapshots are over 30 MiB each gets a summary for every
   snapshot, not one a minute. A single snapshot of 60 MiB or more is
   stored without its command lines (each one that is not empty becomes
   the single argument `…`) and its processes' cgroup names, which is up
   to 16 MiB of it, and its `proc` collector's status says
   so; its summary and events are made from the whole of it. One that is
   too large even then is kept as summary and events only, without
   ending the record in progress. `tmcore run` reports both on standard
   error, at most once a minute and once more as it stops. How large a
   snapshot gets at the collector's default limits depends on how long
   every name and number on the machine is. The measurement in
   `crates/tmcore/tests/footprint.rs` makes one of 51.6 MiB. Reviewers of
   the change that set this limit built larger ones with sources of their
   own: 59.4 and 59.5 MiB with the longest text and ids a kernel reports,
   kept whole with about half a megabyte to spare (a recorder given the
   first seven times over peaked at 218 MiB); 60.3 and 61.5 MiB with
   numbers wider than a kernel prints; and 71.1 MiB with names as long as
   the sampler itself allows. The last three are over the limit and were
   built before snapshots were stored without their text. Their text is
   about 16 MiB, so by arithmetic they are now stored without it.
   Reviewers of the change that stores them so built others through the
   sampler at its default limits and recorded them: 60.8 MiB (46.5 MiB
   without its text, before compression), 68.2 MiB, and 69.1 to 69.2 MiB
   (54.5 MiB without their text, before compression), each read back.
   The most any reached without its text was 54.55 MiB, 9% under the
   limit, a margin nothing in the code guarantees. A test in
   `tm-store` stores one without its text with a
   snapshot made by hand. A reader takes one record into memory at a time,
   and does not take what no writer here produces. It passes over a record
   of more than 64 MiB of snapshots, 4 MiB of a summary or 16 MiB of events
   as stored (since #14 counted as damaged where damage is counted,
   which is by `tmcore events`; ADR [0005](0005-hardening.md)). It refuses one that
   decompresses to more than 64 MiB, 4 MiB and 32 MiB; a compression window
   over 16 MiB (this writer's is 2 MiB); a single event longer than 64 KiB;
   and a list longer than the schema's types accept: in a snapshot 65,536
   processes, 65,536 cgroups, 65,600 events, 8,192 CPUs, 64 collectors and
   65 arguments to a process, in a summary 64 processes and 64 cgroups. The
   published JSON Schema states the same limits (`maxItems`); it bounds
   nothing else. A snapshot record is first read only for when its
   snapshots were taken, and then the one asked for is read in full.
3. **Append-only segment files, behind a trait.** A file holds an hour
   of snapshots, or a
   day of rollups or of events, or less: a new one is started at 8 MiB, so
   that old data can always be removed in small pieces. Old data is removed
   a whole file at a time and nothing is rewritten in place. A file's name
   says which hour or day its records start in and in what order the files
   of that hour or day were begun, no more: readers look through all the
   files of an hour or day, so records written after the clock stepped
   back are found like any others. Until 2026-12-05 there was a second
   backend behind the same trait, SQLite, built with a cargo feature; T1
   compared the two and it was removed. A directory that holds a SQLite
   history, or what is left of one (`history.sqlite`, or its log
   `history.sqlite-wal`, or `history.sqlite-shm`), is refused, instead
   of a second history being started beside it, with an error that names
   the files as the user's to delete: nothing reads them any more,
   nothing expires them, and the first two may hold command lines. The
   names are looked at and not followed, so a link or a directory by one
   of them is refused as a link or a directory, and not called a
   history.
4. **One writer, any number of readers.** The recorder holds an exclusive
   lock on the directory for as long as it runs; a second recorder on the
   same directory fails at once. `tmcore query --at`, `tmcore events` and
   `tmcore history` read the files directly, with the recorder running or
   not, and see everything that has been written, which is up to the
   last finished minute, or stretch of `--write-every`; a file the
   recorder removes meanwhile is, to them, simply gone. A stop signal
   (SIGINT, SIGTERM, SIGHUP, SIGQUIT) writes out the unfinished minute
   first. A recorder that opens the history first makes again what a
   stop without that left out of what had been written (the maintainer,
   2026-12-06; under the consequences, with its limits).
5. **A rollup is a summary, not a smaller snapshot.** It holds the
   minimum, mean and maximum of host CPU, load, available memory, swap and
   pressure, and the processes and cgroups that mattered: the union of the
   ten busiest and the ten largest of each. Everything else about that
   minute is gone once its full record ages out. Rollup types are part of
   `tm-schema`. On 2026-12-05 the maintainer asked for more per app: the
   ten that lead by CPU, by memory, by disk, by network and by GPU, and
   the apps a user pins in the configuration, whatever they use. A pin
   matches name patterns against the unit or cgroup and against the
   command name (proposed to him, and agreed). That is decided and not
   built; what it takes, what of it is the author's reading, and what
   is still to weigh, is in `TODO.md` under phase 3.
6. **A query for a time answers with the last thing recorded at or before
   it**: a full snapshot if one is kept and readable, otherwise the rollup
   whose window holds that time, and the answer says which. A rollup's
   window begins one sampling interval before its first snapshot, which is
   when the first measurement in it began; `tmcore run` accepts intervals
   up to five minutes, so no record spans more than six. If the nearest
   data is older
   than five minutes, and older than two of the sampling intervals in use
   at the time, the answer is "nothing was recorded", not stale data
   presented as that moment.
7. **Retention follows the recorded timestamps, the size cap follows disk
   use.** After each write, records older than their tier's limit go (a
   segment file once the hour or day it is named for, and the six minutes
   a record can reach beyond it, are past the limit). Then, while the
   records of events take more than their share of the cap, an eighth,
   the oldest events go. Then, while the store is over its cap, the
   oldest data goes: full
   snapshots first, then rollups, events last. What is being written
   always stays: a
   segment file (up to 8 MiB and one record) per tier. That is how far
   the store can be over its cap,
   and it is what is protected, not whatever carries the latest timestamp:
   data dated later than what is being written, left by a clock that was
   ahead, is the first to go. The default cap is 512 MiB. The smallest
   `tmcore run` accepts is 64 MiB: below that the snapshots that must stay
   (one record can be tens of megabytes on a machine made to look huge:
   the largest a reviewer made was 44.1 MiB as stored, which with the
   8 MiB files being written for rollups and for events is 60 MiB)
   could use the whole cap and push out every rollup and event. What
   the largest snapshots of item 2 take as stored has not been measured
   through the sampler; snapshots a reviewer made by hand at its default
   limits took 8 to 30 MiB.
8. **History is private to its owner.** The directory is mode 0700 and
   files 0600, because it holds command lines (redacted at collection, see
   [ADR 0002](0002-collection.md), which lowers the risk and does not
   remove it). Before making or using the directory, the recorder checks
   that no other user could redirect or replace part of the path to it: it
   refuses a symbolic link on the path made by another user, a directory on
   the real path owned by another user or writable by everyone without the
   sticky bit, the history directory itself being a link or someone
   else's, and, inside it, a lock file, tier directory, segment or
   database that is a link or someone else's. Directories that are missing
   are made one at a time, with the path checked again before each, so
   that a link put in the place of one about to be made is found and not
   followed. "Another user" does not include root, whose links and
   directories are everywhere on the way. Members of a
   group that may write to a directory on the path are trusted. Reading
   bounds the size of what it decodes but otherwise trusts the directory:
   point `--state-dir` only at history you or your own recorder wrote.
9. **Where it lives.** `<state dir>/history`, where the state directory is
   `--state-dir`, else `$STATE_DIRECTORY` (systemd), else
   `$XDG_STATE_HOME/tm`, else `~/.local/state/tm`.
10. **A systemd user unit is shipped, not installed.**
    `dist/systemd/user/tmcore.service` runs `tmcore run` with the hardening
    options that need no privileges. Options that give a service its own
    view of the filesystem or of user ids are left out: in a user unit they
    imply a user namespace, in which every other user's processes appear to
    belong to "nobody", and the snapshots would record that. It ran
    from the file for the 24 hours of T1's run, installed as the README
    says.
11. **New dependencies.** `zstd` (the C library, built from the crate's
    bundled source) for compression; `signal-hook` to turn stop signals
    into a clean shutdown without `unsafe` in this workspace; `serde` in
    `tmcore` for the report types. `tempfile` is test-only. They are not
    free: the binary grows from about 0.85 MB at the end of phase 1
    to 2.2 MB, nearly all of it zstd (built without its legacy-format
    decoders and dictionary builder, which nothing here uses). zstd and its
    bindings are BSD-licensed, which the license check now allows. The
    declared minimum Rust version is 1.88; it was 1.89 while the SQLite
    backend was there, which the `rusqlite` release with a fixed SQLite
    needed (RUSTSEC-2026-0459 affects the older bundled copy).

## Consequences and known limits

- The recorder holds the compressed minute in progress, its summary, and
  one snapshot at a time: 8 to 9 MiB at the 5 s default in short runs (a
  median of 9.5 to 12.5 MiB over the day of T1's run, with segments)
  against 4 MiB for
  sampling alone, and it does not grow with a shorter interval. It does
  grow with the size of a snapshot, which ADR
  [0004](0004-collection-limits.md) bounds: on a machine made to look as
  large as is read at all, the recorder peaked between 127 and 211 MiB
  here and at up to 324 MiB elsewhere (the figures, and what they do and
  do not cover, are in that ADR). The shipped unit allows 512 MiB.
- Up to a minute and two sampling intervals of history, 70 seconds at
  the default interval, is lost if the recorder is killed without a
  chance to flush (SIGKILL, the OOM killer), or loses power: what it held
  in memory. Usually it is a minute and one interval where the interval
  divides a minute, 65 seconds at the default. A late sample or a slow
  write adds its delay, and so does a clock that is set back within the
  minute being collected, or stands still: that minute stays open, for
  1,024 samples at most, which is 85 minutes at the default interval.
  The recorder was killed and had its power cut in a guest, and in
  those tests no stop lost more (T1 write-up, under unclean stops, with
  what they do not show); a recorder killed again before its first
  minute is written has stored nothing of that run either. On
  2026-12-05 the maintainer accepted what is lost by design at the
  default settings, up to about 70 seconds, and asked that how often
  history is written be adjustable, with a test that sets its floor.
  That is `--write-every`: with it, what is lost of snapshots and
  events is up to that long and two sampling intervals, 20 seconds at
  10. The tests of unclean stops above were made at 60 only; at a
  shorter setting there is one test, which kills a recorder and reads
  back what it had written. The rollup of the minute in progress is
  lost at any setting, and the next recorder to start makes one of the
  snapshots that were written (next).
- A recorder that starts makes again what a stop without a flush left
  out of what had been written. The maintainer decided for it on
  2026-12-06 and approved a plan. The outline is the plan's: once, when
  the history is opened; only what follows the newest rollup, and no
  further back than ten minutes; the events of the newest snapshots; a
  line on standard error; and a rollup of its own for each part of a
  minute the recorder is started again in. The particulars are the
  author's, and three of them change what the plan said: the order of
  the writes, that it goes on past what it cannot read, and how much it
  reads at most (each below). A record of snapshots is
  written before its events, and the rollup after both, so a kill or a
  power cut can leave snapshots without one or both. When it opens the
  history the recorder looks where the newest rollup and the newest
  snapshots end, which takes their headers and no record. If the
  rollup reaches as far, nothing was left out and no record is read.
  If not, it reads the snapshots after the newest
  rollup, no further back than ten minutes from the newest and then
  from the start of a minute, and writes a rollup for each minute of
  them; and if the newest record of snapshots holds events and no
  record of events ends as late as it begins, it writes their record.
  It says on standard error what it found and made, as what a run that
  stopped without writing out leaves; the history does not say why it
  is so.
  - A rollup made this way is of the snapshots that were written, so
    after a kill below 60 it is of part of a minute, and says so in
    its count of samples. If the recorder is started again within that
    minute, the rest of the minute gets a rollup of its own when it
    ends, as a minute too large for one record has several. At 60 a
    kill in the middle of a minute leaves nothing written of it, so
    there is nothing to make a rollup of; there it mends only a stop
    between the writes of a minute's end. What was in memory when the
    recorder was stopped is gone at any setting.
  - It is made from the snapshots as stored. One stored without its
    command lines is summarized without them, and one that was too
    large to store at all is in no rollup made this way, nor are its
    events made again, where the recorder's own rollup and events are
    of every snapshot as it came.
  - Only the end of the history is looked at. A minute left without a
    rollup, or events left out of their record, before a later rollup
    was written stay as they are: gaps from before this change, a
    rollup or a record of events that could not be written while the
    snapshots could, and what a kill left under a build that wrote the
    rollup before the events. Events left out of their record are
    still in their snapshots, for as long as those are kept, and a
    minute left without a rollup is missing from the week once its
    snapshots have gone. After a clock set back the newest record by
    its start need not be the last written: snapshots written after
    it are then not looked for (a test holds that), and a start can
    make rollups for up to ten minutes that have them. Under a clock
    that stands still, snapshots written at the very moment the newest
    rollup ends get none.
  - It does what it can. A record is read through to its checksum
    before anything is made of it, since a rollup is kept a week under
    a checksum of its own: one that fails is passed over whole, the
    rollups of the ones after it are still made, the events and the
    rollups are each written whether or not the other could be, the
    first failure is said on standard error in at most 200 characters
    (it can quote the record), and the recorder starts. The author
    added that to the plan and told the maintainer of it before the
    change was made. Review of a first version, which read a record
    once, changed one bit in a record 4,000 times: 3,544 still got a
    rollup, 260 of those with a command line no snapshot had. The
    headers of records have no checksum. Where the newest rollup's
    header has wrong times, what a start makes is found by the next
    start by the latest end among the newest rollups, not by the
    latest start; and nothing is made from a newest record of
    snapshots that ends before it begins. Review found one start in
    thirty of a history damaged at random writing the same records
    again at every start before that. Other damage to a header was
    not gone through case by case.
  - The order of the writes was snapshots, rollup, events. With the
    rollup last, a rollup that reaches the newest snapshots says their
    events were written too, and a start after a stop that wrote
    everything reads no record. A first version kept the old order
    and read the newest record at every start: with that record made
    large it took a recorder that had stopped cleanly to 122 MiB each
    time (a sandbox, once, a version that is not in the tree). The
    change of order is the author's and was not put to the maintainer
    before it was made.
  - How much it reads. The plan said that ten minutes would keep a
    start to about a second. Ten minutes bound the work only where
    snapshots are of an ordinary size. Review made histories on which
    the first version took 1.6 seconds to open (ten records, each of
    twelve snapshots of 4 to 5 MiB), 13.6 seconds (120 records in the
    ten minutes, each 52.8 MiB as text) and 20 to 28 seconds (ten
    minutes written by the sampler itself from a made-up machine of
    40,000 processes: 124 records, 33 MiB on disk). So it also begins
    no record once it has read 256 MiB of snapshots as text, leaves
    the later ones as they are, and says so; one record more can
    follow the 256, and a record is 64 MiB of text at most. The number
    is the author's. With it, in a sandbox, release builds, twice
    each, by a test that is not in the tree: ten records of twelve
    4.2 MiB snapshots opened in 0.80 and 0.83 seconds, six of them
    read; forty such in a history of 1.2 GiB in 0.78 and 1.03; and
    120 records of one 48 MiB snapshot each, five seconds apart, in
    1.2 and 1.6. That is 3 to 6 ms for a MiB of text. It is a bound
    on what is read and not on time: nothing was measured on a slow
    or a busy disk, and review's 20 to 28 seconds were not run again.
    The snapshots left are the newest of them, and stay without a
    rollup once the recorder has written its next one.
  - What it costs on an ordinary history, measured once on a copy of
    two hours of the dev workstation's own (120 records, a release
    build): opening with ten minutes to make again took 124 ms, and
    with nothing to make again 0.2 ms (a first version, by a test
    that is not in the tree; not measured again since a record is
    read through twice). The recorder's memory 2.5 seconds after it
    started stood at 9.7 MiB in the first case and 4.4 MiB in the
    second, against 4.1 MiB on an empty history.
  - What it costs in memory on a history made large. Held at once:
    one record as stored; one snapshot of it as text, the same as
    read, and what the minute's summary copies of it (each process's
    name, command line and cgroup); the newest record's events; and
    the rollups made so far. That follows the largest snapshot, at
    the record as stored and two to four times the snapshot's text.
    All of these are peaks of a start in a sandbox, release builds,
    once or twice each, with what was still held afterwards where it
    was read:

    | Left without its rollup | Peak, MiB | Held after, MiB | Whose |
    |---|---|---|---|
    | A record of twelve snapshots of 4.2 to 4.4 MiB | 47 to 65 | the same | author, review |
    | One snapshot at the sampler's default limits on text (32,768 processes; 28 MiB) | 124 | 124 | review |
    | One snapshot of 48 to 59 MiB | 142 to 219 | 90 to 165 | author, review |
    | Records written by the sampler from a made-up machine of 40,000 processes | 141 to 214 | 99 to 154 | review |
    | 120 records of one 48 MiB snapshot each, six of them read | 245 | 197 | author |

    Whether to give the memory back was not looked at. Review recorded
    after such a start and found what was held used again and not
    added to (peaks of 214 to 266 MiB against 226 and 246 without a
    rebuild first), and ran the largest under limits of 512 and
    256 MiB without a failure (under 192 it was killed). An earlier wording here put a start
    below what ADR [0004](0004-collection-limits.md) records for
    sampling, and it is not: recording snapshots that large took the
    recorder 127 to 324 MiB there, and a start that mends them takes
    about as much. The shipped unit allows 512 MiB. After a stop that
    wrote everything, a start on the same histories costs what an
    empty one does (3.5 MiB). It is one more thing another user of the
    machine can make the recorder do, by running enough processes
    when it is killed; by review's count what such a user reaches
    alone is the snapshots since the last rollup, 85 to 159 MiB and
    under a second.
  - What only the owner of the history can do to a start. A record
    made by hand of one snapshot at every list limit of the schema
    (65,536 processes of 65 one-byte arguments; 114 KB as stored; no
    sampler writes it) took a start to 620 MiB in review, and under a
    limit of 512 MiB the recorder was killed at every start, which
    the unit repeats every ten seconds. Before this change only the
    commands that read history read stored records. Reading at a
    start also follows a link put in place of a segment file and
    waits on a FIFO put there, as those commands do. Both need the
    owner's account; neither is mended here (`TODO.md`).
  - Tested through the store: a kill at a short setting; a stop
    between each two of the writes, which is made by having a tier
    refuse its write and not by a kill at that point; events left out
    where older records of events exist; a stop while making them
    again, the order they are made in, and the events refused; a
    record cut short; a second kill in the same minute; a record of
    one snapshot; the ten minutes; the limit on text; a record that
    fails its checksum, one that is not snapshots, and one that is
    snapshots in part; a rollup and a record of events whose headers
    have wrong times; a newest record that ends before it begins; a
    clock set back. At the command line, by killing a recorder and
    starting another. Review ran a sweep of 1,836 cases through the
    first version (every setting, a kill after every write of 135
    seconds, a restart in the same minute, the next and hours later,
    a rebuild killed after each of its writes) and found each stored
    snapshot in exactly one rollup and each event stored once; that
    sweep is not in the tree. Not tested with a power cut.
- Writing more often costs disk, and little else. Snapshots compress
  against the ones in the same record, so a record of fewer snapshots
  is larger for each. A day of the dev workstation's own history
  (17,279 snapshots, one every 5 seconds) was replayed into a new store
  at each setting, once each, with the measurement in
  `crates/tm-store/src/measure.rs`:

  | `--write-every` | Snapshots, MiB a day | Against 60 | Records written a day | Store's processor time, s a day | A question about a moment, ms |
  |---|---|---|---|---|---|
  | 60 | 90.8 | 1.00 | 2,901 | 11.7 | 5.8 |
  | 30 | 117.0 | 1.29 | 4,342 | 12.4 | 3.5 |
  | 20 | 154.5 | 1.70 | 5,783 | 13.3 | 2.6 |
  | 15 | 193.1 | 2.13 | 7,224 | 14.3 | 2.3 |
  | 10 | 269.6 | 2.97 | 10,102 | 16.5 | 2.1 |
  | 5, not accepted | 499.9 | 5.51 | 18,739 | 23.5 | 2.1 |

  Each record written is one sync. Rollups took 4.0 MiB a day and
  events next to nothing at every setting, and the longest single call
  into the store was 10 to 12 ms at every setting. The processor time
  is the store's own work, without sampling: at 10 it is 5 seconds a
  day more than at 60, where the recorder as a whole uses about 740
  (0.86% of a core, T1). What limits the setting is disk. At 10 the
  day of snapshots is a little over half the default cap here. At 5,
  which is the default sampling interval, every snapshot is a record of
  its own, and with the week of rollups (28 MiB) the day no longer fits
  under 512 MiB. The floor of 10 seconds is the author's reading of
  these figures; the maintainer had thought about 10 would do on most
  current machines. They are of one
  machine and one day, replayed and not recorded live, on ext4. A
  machine with larger snapshots takes more at every setting, and how
  much more a short setting takes depends on how many snapshots share
  a record, which changes with `--interval`; neither was measured. The
  most it can be is as many times as there are records in a minute,
  `60 / write-every`, which is 6 at 10, for text that is the same from
  one sample to the next and is paid for once a record: a reviewer of
  the change that added the setting put 100 KiB to 1.9 MiB of such
  text into every snapshot and got 2.0 times as much at 30 and 6.0 at
  10. That
  is also what a short setting gives another user of the machine (see
  the ways listed under the events' share, below).
  Two more limits of the figures: the processor time is that of the
  recorder's own thread, so what the kernel does for each sync on
  other threads is not in it, and syncs are what a short setting adds;
  and the questions were asked just after the store was written, so
  they were answered from memory the kernel still held, not from disk.
  When the day does not fit under the cap, the oldest snapshots go
  first, and the recorder says so on standard error.
- If a write fails (a full disk), what was to be written is dropped:
  the minute at 60, and below 60 the stretch. The snapshot that arrived
  as the write failed is dropped with it, and is in no record and no
  rollup. The recorder exits with the error, writing on its way out
  what it still holds, which below 60 is the rollup of the minute so
  far; under the shipped unit systemd restarts it.
- Retention trusts the clock. A clock set far into the future makes the
  recorder treat everything it holds as expired. Data recorded while the
  clock was ahead outlives its retention until real time catches up or the
  cap squeezes it out. A clock stepped back makes records overlap in time;
  queries still answer, from whichever record starts latest before the
  time asked.
- A damaged frame header in a segment file hides the rest of that file (at
  most 8 MiB, or an hour of snapshots or a day of rollups), and the next
  write to it cuts the file there. A damaged payload fails its checksum and
  costs that one record: a question about that minute is answered from its
  rollup, and `tmcore events` leaves the record out, prints the rest and
  exits with an error that says how many were left out.
- A minute written as several records because it is too large for one
  has several rollups, each covering part of it. A minute written in
  stretches by `--write-every` has one.
- `tmcore events` counts at most 64 MiB of events for one question, read
  a record at a time; with what the count leaves out, that is about
  twice as much in memory. A period that holds more is
  answered with the events of the records that start earliest and an
  error that says so; `--since` and `--until` choose a shorter one.
  Printing them takes about as much again.
- A directory made to be expensive costs a reader more than its size.
  Before the limits in item 2, a reviewer made `tmcore events` use 1.5 GiB
  with a directory of 112 KB and `tmcore query --at` 2.3 GiB with one of 40
  KB. With them, reviewers' worst were 335 MiB for `tmcore query --at`, and
  396 MiB with `--pretty` (a snapshot at every list limit, 6 KB on disk),
  and 259 MiB for `tmcore events` (176 KB on disk); nothing grew with what
  a file claimed to hold instead of what it held. A later review, of the
  change that let a record hold 60 MiB, found more, with text that is
  written six bytes to the character: 793 MiB for `tmcore query --at` and
  912 MiB with `--pretty` for a snapshot at every list limit (4.1 KB on
  disk), and 580 MiB for one that is a single string of 64 MiB. These are
  the same with the limit at 48 MiB; nobody had made them before. A record
  that the recorder itself wrote, at the 60 MiB limit, cost 352 MiB and 377
  MiB with `--pretty`.
- The records of events may use an eighth of the cap, and past it the
  oldest events go, whatever room the cap has left. Before they had a
  share they were the last to go, and someone who could cause OOM kills
  in cgroups with long names could fill the cap with them: full
  snapshots and then rollups made way (a reviewer did it at the default
  cap in about 150 samples). Now those records hold their share, or
  what is being written if that is more. At the smallest cap, 64 MiB,
  the share is the size of one segment file, so under a flood only the
  file being written is left. In a test there, with 1.4 MiB of events a
  minute for fifty minutes, no rollup was removed, and the snapshots of
  forty of those minutes stayed. With the share taken out, five stayed
  and the rollups of three earlier days went. A history made before this that
  holds more events than the share loses the oldest of them at the
  first write.
- The share narrows one way for another user of the machine to push
  history out: snapshots and rollups make way for no more than an
  eighth of the cap in events' records, or for what is being written if
  that is more. They do still make way for that much. In the test
  above, by a reviewer's arithmetic, five of the ten minutes of
  snapshots that went would have fitted but for the events' file. And
  it leaves other ways. Reviewers of the change measured these through
  the store, with what the sampler's limits allow; only the first is
  new with the share, and the figures for the default cap, and the
  counts of samples, are arithmetic from the sizes measured.
  - (Since #15 a sample keeps at most eight kills for each owner, one
    user or one tree at the top, and 64 in all, which bounds the floods
    below that rest on kills; ADR [0005](0005-hardening.md) has the
    arithmetic. The figures below are from before it. The bullets on
    cgroups with long names in full snapshots and on rollups made large
    stand as they are.)
  - The machine's own week of events is cheaper to push out than it
    was: an eighth of the cap in events does it, where it took the
    whole cap. One sample's events at the limit on paths made a record
    of 2.4 MiB, so about 26 samples at the default cap and 4 at the
    smallest. Events older than the full snapshots are kept nowhere
    else: older than a day by default, and than minutes under the
    floods below.
  - Full snapshots grow with the cgroups and processes another user
    makes, with events or without. 13,000 cgroups with 255-character
    names made a snapshot of 2.4 MiB as stored with no event in it and
    of 4.8 MiB with a kill in each, and a record saves nothing between
    one sample and the next. At the default cap that brings the day of
    full detail down to about a quarter of an hour at 5 s without
    kills, and with a kill in each at every sample to about 90
    snapshots, some eight minutes, while the events' records hold about
    26 samples. With tens of thousands of processes as well, which is
    the case ADR [0004](0004-collection-limits.md) takes, it is less
    again: what the largest snapshots take as stored has not been
    measured through the sampler, and ones a reviewer made by hand at
    its default limits took 8 to 30 MiB, which is a minute or two at
    the default cap. The test above shows less than any of this: its
    snapshots carry events and no cgroups for them, and it had no
    earlier day of snapshots to lose.
  - Rollups can be pushed out by rollups. A record that ends early for
    its events has a rollup of its own, so a flood makes up to one a
    sample where there was one a minute, and a rollup carries the names
    and command lines of whatever leads: one with twenty leading
    processes with long command lines and cgroup names was 145 KiB as
    stored. At the smallest cap one reviewer had earlier rollups
    removed after 38 minutes of that, with the events' records under
    their share throughout, and another after 68 minutes with rollups
    of 25 KiB over 29.7 MiB of the machine's own. At the default cap it
    is about five hours with a record a sample.
  - Below 60 seconds of `--write-every`, what such a user adds to
    every sample costs up to `60 / write-every` times as much, which
    is how many records a minute has, so the
    same effort pushes out the day of full detail, and fills the
    events' share, that much sooner. A reviewer of the change that
    added the setting measured it through the store, ten minutes at
    5 s: text that stays the same from sample to sample (under 2 MiB a
    snapshot, which is the compressor's window) took 2.0 times as much
    at 30 and 6.0 at 10, and twenty kills a sample in cgroups with
    long names took 2.0 and 5.9 to 6.0 times, in the events' records and in
    the snapshots alike. By arithmetic from those sizes, twenty kills
    a sample fill the events' share of the default cap in about four
    hours at 10, against about 23 at 60. The worst cases above are not
    made worse: a snapshot too large to save anything between samples
    costs the same at every setting, and rollups are no more frequent.
  - At the smallest cap the flood of the test above removes rollups
    once the machine's own take more than about 50 MiB (47.5 MiB lost
    none, 53.4 MiB lost 397): what must stay of each kind no longer
    fits beside them.
  - Taking a flood in costs the recorder time as well: a sample with a
    kill in each of 13,000 cgroups took the store 0.15 s in a release
    build in one reviewer's test, before anything is written.
  - Another user who fills a filesystem they share with the history
    stops the recorder at its next write: a write that fails ends it
    (above).
- `tmcore run` says on standard error how much history was removed for
  its size and not its age, at most once an hour and when it stops. A
  recorder that is killed says nothing of its last hour, the amounts
  start again when the recorder does, and they do not tell the
  machine's own data from a flood's. The history itself does not
  say; `tmcore history` shows only the oldest record moving.
- What a recorder costs in CPU, sampling included, is in the T1 write-up:
  0.85 to 0.87% of one core over a day. The 0.5% target from
  [T2](../spikes/T2-footprint.md) is still not met.
