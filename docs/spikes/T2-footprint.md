# T2: how much does the core cost to run?

Date: 2026-11-28. Phase 1. Question from PLAN.md: can the core stay under
about 15 MB of memory and 0.5% of one CPU at its default interval?

Memory figures in this write-up are resident set sizes in MiB (what
`scripts/footprint.sh` prints, divided by 1024).

**Answer so far: memory yes (about 4 MiB sampling, 8 to 9 MiB recording), CPU
not yet (0.6 to 0.8% at the 5 second default).**

Those are short runs. Over a day ([T1](T1-store-format.md), 2026-11-30)
the recorder as shipped used 0.87% of one core and a median of 9.5 MiB,
12.6 MiB at its highest: memory still yes, CPU further from the target.
That CPU figure was taken with five other recorders sampling beside it.
Its cgroup, which also counts the cache of the files it wrote, peaked at
33 MiB, where the short run below saw 7.4.

## Setup

- One machine: 16 logical CPUs, 24 GB, Linux 7.0, about 580 processes and 176
  cgroups at the time. An ordinary desktop session was running.
- Release build of `tmcore` (about 813 KiB then, 850 KiB at the end of
  phase 1), run as
  `tmcore run --jsonl --interval N` with output discarded (from phase 2
  on, with `--no-store`, or it records history as well).
- Measured with `scripts/footprint.sh`: CPU time (user + system) from
  `/proc/<pid>/stat` over the window, as a share of one CPU, and resident
  memory at the end. Windows were 30 seconds, 60 for the 5 second interval.
- htop and btop ran on a 160x50 pseudo-terminal with their default refresh.
  They draw a screen as well as sample, so they are context, not a
  like-for-like comparison. `below` was not installed and is not measured.

## Results

| What | Interval | CPU (one core) | Memory |
|---|---|---|---|
| tmcore, first version | 5 s | 1.23% | 3.8 MiB |
| tmcore, first version | 2 s | 2.60% | 3.7 MiB |
| tmcore, first version | 1 s | 4.47% | 3.8 MiB |
| **tmcore, after the changes below** | **5 s** | **0.73%** | **4.1 MiB** |
| tmcore, after the changes below | 2 s | 1.83% | 4.0 MiB |
| tmcore, after the changes below | 1 s | 3.73% | 4.1 MiB |
| htop | 1.5 s (default) | 7.30% | 9.0 MiB |
| btop | 2 s (default) | 0.93% | 7.4 MiB |

One sample now costs about 37 ms of CPU, nearly all of it kernel time spent
generating `/proc` and cgroup files. Per sample, the first version made about
4,000 `open` and 15,600 `read` calls; it now makes about 3,400 and 5,900.

## Measured again at the end of phase 1

The rows above were measured on the first version of this phase's code.
Review then changed a good deal of it (redaction, the cgroup walk, OOM
attribution), so the final code was measured again, alternating with a
build of the earlier code so that both saw the same machine. Runs are
listed in the order they were taken:

| Interval | Window | Order | Earlier build | Final build |
|---|---|---|---|---|
| 5 s | 150 s | earlier, final, earlier, final | 0.66%, 0.75% | 0.74%, 0.82% |
| 2 s | 60 s | | | 1.88% |
| 1 s | 60 s | | | 4.12% |
| 1 s, quiet machine | 30 s | earlier, final, final, earlier, twice | 3.87%, 2.87%, 2.83%, 2.83% | 3.17%, 2.90%, 3.03%, 2.90% |

Memory was 3.9 to 4.1 MiB throughout. A disk-image build unrelated to this
project was running on the machine during the first three rows; the last
row was taken after it finished.

What this supports:

- The final build read higher than the earlier one in both 5 s pairs (by
  0.08 and 0.07 points, about a tenth) and, leaving out the first run of
  each, by 0.10 points at 1 s (2.94% against 2.84%, about a thirtieth).
- Both builds make the same system calls (about 3,150 `open` and 5,600
  `read` per sample), and their user and system CPU time over 20 samples at
  1 s, in three alternating runs, overlapped completely (0.12 to 0.20 s
  user, 0.49 to 0.71 s system).
- Redacting every command line on the machine takes about 0.7 ms, and only
  a twelfth of them are redacted per sample.

So the review changes may have cost something, between nothing and about a
tenth, and these measurements cannot say where in that range. The same
build measured twice differs by as much: single runs here vary by 10 to
15%, and by more with what else the machine is doing.

## Measured again in phase 2

At the 5 s default, on a quiet machine. Three sets of runs. Between the
first and the second, an hour apart, the recorder was changed to compress
snapshots as they arrive instead of holding a minute of them. The third
was taken a day later, in the third review round, after the limits of ADR
0004 were added (about 575 processes and 192 cgroups that day). The last
changes of the review came after it: how events wait to be written, what
a command-line read is charged, and how processes' cgroup names are read
and kept.

| What | First set (150 s runs) | Second set (130 s runs) | Third set (130 s runs) |
|---|---|---|---|
| sampling only (`--no-store`) | 0.61% and 0.79%, 4.3 MiB | 0.78%, 4.2 MiB | 0.65%, 4.1 MiB |
| recording, segment files | 0.70%, 11.6 MiB | 0.62%, 8.9 MiB | 0.64%, 8.4 MiB |
| recording, SQLite | 0.81%, 14.5 MiB | 0.66%, 11.6 MiB | 0.64%, 10.9 MiB |

SQLite was then set to sync less often than it later was
([T1](T1-store-format.md), under unclean stops), and has since been
removed.

The sampling-only runs range from 0.61% to 0.79%,
and in the second set recording came out cheaper than not recording. **The
honest figure for the 5 s default is 0.6 to 0.8% of one core, recording or
not**; these runs cannot resolve what recording adds. The 0.5% target is
not met. Memory is steadier: recording costs 4 to 5 MiB more than
sampling with segment files and about 7 MiB more with SQLite. Run from the
shipped unit's options at a 1 s interval, the recorder's whole cgroup
peaked at 7.4 MiB (the second set's build; not repeated since).

## Where the time goes

Time to read one kind of file for every process or cgroup (a single pass,
measured from Python, so each figure includes a few microseconds of
interpreter overhead per file):

| File | Files | Total |
|---|---|---|
| `/proc/<pid>/status` | 592 | 7.6 ms |
| `/proc/<pid>/stat` | 592 | 5.3 ms |
| `/proc/<pid>/cgroup` | 592 | 3.5 ms |
| `/proc/<pid>/cmdline` | 592 | 2.7 ms |
| `/proc/<pid>/io` (readable ones) | 153 | 2.1 ms |
| each cgroup file (`cpu.stat`, `pids.current`, `memory.*`, `*.pressure`) | 176 | 1.3 to 1.7 ms each, about 12 ms for all eight |

## What was changed

1. **One read call per file instead of three.** The read buffer now starts at
   4 KiB, so a typical file arrives in one `read` plus the one that reports
   end of file.
2. **Slow-changing process facts are reused.** A process's owner, command
   line and cgroup come from three of the five per-process files and almost
   never change. They are now re-read every 12th reading (staggered by pid so
   no reading pays for all of them), and at once when a process's name
   changes, which is what `exec` does. The cost is that any other change to
   them can take up to 12 readings (a minute at the default) to show up.

## What is left

About half of the remaining file reads are the cgroup tree. Options, roughly
in order of expected gain for the least added complexity:

- Re-read `memory.max` rarely; it is configuration, not a measurement.
- Skip the pressure files of cgroups that hold no tasks.
- Keep `/proc/<pid>/stat` open between readings and re-read it in place,
  saving an `open` and a `close` per process, at the cost of one file
  descriptor per process.
- Sample cgroups less often than processes (the tiers planned for phase 3).

## Caveats

One machine, short windows, a single run of each. The btop figure is lower
than expected and was not investigated. The numbers will move with process
and cgroup count, so they should be re-measured on a small ARM board and on
a busy server before the targets are called met or missed for good.
