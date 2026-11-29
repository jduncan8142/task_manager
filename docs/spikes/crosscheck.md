# Phase 1 exit check: does a snapshot agree with other tools?

Date: 2026-11-28. PLAN.md asks that a snapshot be correct against other
tools before Phase 1 closes. `scripts/crosscheck.sh` takes one snapshot and
compares it with `ps`, `/proc` and `systemd-cgtop` on the same machine at
nearly the same moment.

## Result

All 30 comparisons agree. This is the output on the dev workstation
(Linux 7.0, cgroup v2, about 560 processes), from a release build of the
tree this file was last changed with. Values that describe the session it
ran in and say nothing about the result (the kernel build, the boot time,
and what the second process is) are replaced by placeholders; `<same>`
means the two values were equal.

```
ok   memory.total                       tmcore=     24913297408 reference=     24913297408 (exact)
ok   memory.available                   tmcore=     19300749312 reference=     19310579712 (within 5%)
ok   host.cpus                          tmcore=              16 reference=              16 (exact)
ok   host.kernel                        tmcore=       <release> reference=       <release> (exact)
ok   cpu.usage (share of all CPUs)      tmcore=          0.0812 reference=          0.0828 (within 0.05)
ok   number of processes                tmcore=             555 reference=             556 (within 3% or 10)
ok   pid 1 cgroup                       tmcore=     /init.scope reference=     /init.scope (exact)
ok   pid 1 program                      tmcore=      /sbin/init reference=      /sbin/init (exact)
ok   pid 1 name                         tmcore=         systemd reference=         systemd (exact)
ok   pid 1 ppid                         tmcore=               0 reference=               0 (exact)
ok   pid 1 effective uid                tmcore=               0 reference=               0 (exact)
ok   pid 1 effective gid                tmcore=               0 reference=               0 (exact)
ok   pid 1 threads                      tmcore=               1 reference=               1 (within 20%)
ok   pid 1 rss (bytes)                  tmcore=        15265792 reference=        15937536 (within 10% or 2097152)
ok   pid 1 cpu time (s)                 tmcore=               5 reference=               5 (within 5%)
ok   pid 1 start time (s)               tmcore=     <boot time> reference=     <boot time> (within 2)
ok   pid <busy> cgroup                 tmcore=        <same> reference=        <same> (exact)
ok   pid <busy> program                tmcore=        <same> reference=        <same> (exact)
ok   pid <busy> name                   tmcore=        <same> reference=        <same> (exact)
ok   pid <busy> ppid                   tmcore=        <same> reference=        <same> (exact)
ok   pid <busy> effective uid          tmcore=            1000 reference=            1000 (exact)
ok   pid <busy> effective gid          tmcore=            1000 reference=            1000 (exact)
ok   pid <busy> threads                tmcore=              27 reference=              27 (within 20%)
ok   pid <busy> rss (bytes)            tmcore=       910942208 reference=       911351808 (within 10% or 2097152)
ok   pid <busy> cpu time (s)           tmcore=            1402 reference=            1402 (within 5%)
ok   pid <busy> start time (s)         tmcore=        <same> reference=        <same> (within 2)
ok   /system.slice tasks                tmcore=             243 reference=             243 (within 5% or 5)
ok   /system.slice memory (bytes)       tmcore=       783519744 reference=       783519744 (within 5%)
ok   /user.slice tasks                  tmcore=            1545 reference=            1545 (within 5% or 5)
ok   /user.slice memory (bytes)         tmcore=     21635399680 reference=     21636083712 (within 5%)
```

## What this does and does not show

Compared: host memory, CPU count, kernel version and CPU use over the
snapshot's window; the number of processes; for process 1 and for the
invoking user's long-lived process with the most CPU time, the name, the
start of the program's path, parent, effective user and group, cgroup,
thread count, memory, CPU time and start time; for `/system.slice` and
`/user.slice`, the task count and memory. A process or slice that the
reference tool reports and the snapshot lacks counts as a difference.

Not compared: per-process and per-cgroup CPU rates and I/O rates, because
no second tool reports those over the same window and a comparison would
mostly measure the difference between two windows; and pressure, load
averages, swap, process state, I/O totals and cgroup CPU totals, which the
script simply does not look at yet. All of these rest on unit tests that
feed the parsers and the sampler known input (`parse.rs`, `sampler.rs`).
Per-process CPU time, from which the per-process rate is derived, is
compared, at a resolution of whole seconds.

Memory per process is allowed 10% or 2 MiB: tmcore reads it from
`/proc/<pid>/stat`, where the kernel keeps an approximate counter, and `ps`
reads the exact one.

One machine, one run. On a machine without cgroup v2 or without
`systemd-cgtop` the cgroup comparisons are skipped, and the script says so.
