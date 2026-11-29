# Phase 1 exit check: does a snapshot agree with other tools?

Date: 2026-11-28. PLAN.md asks that a snapshot be correct against other
tools before Phase 1 closes. `scripts/crosscheck.sh` takes one snapshot and
compares it with `ps`, `/proc` and `systemd-cgtop` on the same machine at
nearly the same moment.

## Result

All 30 comparisons agree. This is the output on the dev workstation
(Linux 7.0, cgroup v2, about 600 processes), from a release build of the
tree this file was committed with. Three values that say something about
the session it ran in, and nothing about the result, are replaced by
placeholders.

```
ok   memory.total                       tmcore=     24913297408 reference=     24913297408 (exact)
ok   memory.available                   tmcore=     19130798080 reference=     19127721984 (within 5%)
ok   host.cpus                          tmcore=              16 reference=              16 (exact)
ok   host.kernel                        tmcore=7.0.0-44-generic reference=7.0.0-44-generic (exact)
ok   cpu.usage (share of all CPUs)      tmcore=          0.0792 reference=          0.0804 (within 0.05)
ok   number of processes                tmcore=             550 reference=             551 (within 3% or 10)
ok   pid 1 cgroup                       tmcore=     /init.scope reference=     /init.scope (exact)
ok   pid 1 program                      tmcore=      /sbin/init reference=      /sbin/init (exact)
ok   pid 1 name                         tmcore=         systemd reference=         systemd (exact)
ok   pid 1 ppid                         tmcore=               0 reference=               0 (exact)
ok   pid 1 effective uid                tmcore=               0 reference=               0 (exact)
ok   pid 1 effective gid                tmcore=               0 reference=               0 (exact)
ok   pid 1 threads                      tmcore=               1 reference=               1 (within 20%)
ok   pid 1 rss (bytes)                  tmcore=        15921152 reference=        16601088 (within 10% or 2097152)
ok   pid 1 cpu time (s)                 tmcore=               5 reference=               5 (within 5%)
ok   pid 1 start time (s)               tmcore=      1795914770 reference=      1795914770 (within 2)
ok   pid <parent> cgroup                tmcore=  <its session scope> reference=  <its session scope> (exact)
ok   pid <parent> program                tmcore=            bash reference=            bash (exact)
ok   pid <parent> name                   tmcore=            bash reference=            bash (exact)
ok   pid <parent> ppid                   tmcore=           <pid> reference=           <pid> (exact)
ok   pid <parent> effective uid          tmcore=            1000 reference=            1000 (exact)
ok   pid <parent> effective gid          tmcore=            1000 reference=            1000 (exact)
ok   pid <parent> threads                tmcore=               1 reference=               1 (within 20%)
ok   pid <parent> rss (bytes)            tmcore=         3354624 reference=         3694592 (within 10% or 2097152)
ok   pid <parent> cpu time (s)           tmcore=               0 reference=               0 (within 5%)
ok   pid <parent> start time (s)         tmcore=          <time> reference=          <time> (within 2)
ok   /system.slice tasks                tmcore=             243 reference=             243 (within 5% or 5)
ok   /system.slice memory (bytes)       tmcore=       762867712 reference=       762867712 (within 5%)
ok   /user.slice tasks                  tmcore=            1562 reference=            1563 (within 5% or 5)
ok   /user.slice memory (bytes)         tmcore=     20240052224 reference=     20248289280 (within 5%)
```

## What this does and does not show

Compared: host memory, CPU count, kernel version and CPU use over the
snapshot's window; the number of processes; for process 1 and for the
script's parent, the name, program, parent, effective user and group,
cgroup, thread count, memory, CPU time and start time; for `/system.slice`
and `/user.slice`, the task count and memory.

Not compared: per-process and per-cgroup CPU rates and I/O rates. No second
tool reports those over the same window, so a comparison would mostly
measure the difference between two windows. They rest on unit tests that
feed the sampler counters with known differences (`sampler.rs`), and on
the totals they are derived from (CPU time, above) agreeing.

Memory per process is allowed 10% or 2 MiB: tmcore reads it from
`/proc/<pid>/stat`, where the kernel keeps an approximate counter, and `ps`
reads the exact one.

One machine, one run. On a machine without cgroup v2 or without
`systemd-cgtop` the cgroup comparisons are skipped, and the script says so.
