# T2: how much does the core cost to run?

Date: 2026-11-28. Phase 1. Question from PLAN.md: can the core stay under
about 15 MB of memory and 0.5% of one CPU at its default interval?

**Answer so far: memory yes (about 4 MB), CPU not yet (0.73% at the 5 second
default).**

## Setup

- One machine: 16 logical CPUs, 24 GB, Linux 7.0, about 580 processes and 176
  cgroups at the time. An ordinary desktop session was running.
- Release build of `tmcore` (about 813 KiB), run as
  `tmcore run --jsonl --interval N` with output discarded.
- Measured with `scripts/footprint.sh`: CPU time (user + system) from
  `/proc/<pid>/stat` over the window, as a share of one CPU, and resident
  memory at the end. Windows were 30 seconds, 60 for the 5 second interval.
- htop and btop ran on a 160x50 pseudo-terminal with their default refresh.
  They draw a screen as well as sample, so they are context, not a
  like-for-like comparison. `below` was not installed and is not measured.

## Results

| What | Interval | CPU (one core) | Memory |
|---|---|---|---|
| tmcore, first version | 5 s | 1.23% | 3.8 MB |
| tmcore, first version | 2 s | 2.60% | 3.7 MB |
| tmcore, first version | 1 s | 4.47% | 3.8 MB |
| **tmcore, now** | **5 s** | **0.73%** | **4.1 MB** |
| tmcore, now | 2 s | 1.83% | 4.0 MB |
| tmcore, now | 1 s | 3.73% | 4.1 MB |
| htop | 1.5 s (default) | 7.30% | 9.0 MB |
| btop | 2 s (default) | 0.93% | 7.4 MB |

One sample now costs about 37 ms of CPU, nearly all of it kernel time spent
generating `/proc` and cgroup files. Per sample, the first version made about
4,000 `open` and 15,600 `read` calls; it now makes about 3,400 and 5,900.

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
