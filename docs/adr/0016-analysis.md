# 0016: Why a host is slow

Date: 2026-12-27. Status: accepted (rules without a language model, from
pressure to cgroups to processes to evidence, are the plan's, PLAN.md C6;
the name "Diagnosis" in the view is the maintainer's, from the GUI
mockups; the rest is the author's). Builds on
[0013](0013-tm-command-line.md) and [0014](0014-history-series.md).

## Decisions

1. **It begins with what waited, not with what is used most.** A host
   whose CPUs are all busy with nothing waiting is not slow. The limits
   are those of the status word (ADR 0013), which moved to `tm-analyze`,
   so that the word and the diagnosis cannot differ about a sample.
2. **Worked out by the front ends, through `tm-client`**
   (`Session::why`), and not by `tmcore`, which PLAN.md had it in. The
   probe has no tmcore to ask, and a host with an older one would answer
   by older rules or not at all. This way every host is judged the same,
   the protocol does not grow, and what it says is made of figures that
   were checked and masked here. Every front end still gives the same
   answer, as they share the library.
3. **A cgroup is named for the CPU it used beyond the cgroups below it
   that are named**, if that is a tenth of all that was used. So the
   service is named and not its slice, and a slice of many small parts is
   named itself. The CPU figures are the kernel's for the cgroup, and so
   have what processes used that were gone before a sample.
4. **For memory, what a cgroup's processes hold, up to what it is charged
   with.** The charge alone has the files it read, which the kernel drops
   when memory is wanted: a backup would be blamed for a leak elsewhere.
   For I/O, what its processes read and wrote.
5. **Used the most of what was short is "likely", and no more.** The
   evidence stands beside it: each figure with the limit it passed, how
   long it held, and who waited. I/O that waits while memory is short is
   put down to the memory.
6. **Waiting for a CPU while CPUs are free is told apart**, if a cgroup
   that waits is using some: a quota, or tasks bound to few CPUs. If none
   is, the load has just stopped, and the ten-second mean has not
   forgotten it, and nobody is named for the little that is still used.
7. **A time asked about that does not show anything wrong is not the end
   of it.** "At 14:05" is what a person remembers. The nearest trouble
   within five minutes is explained in its place, and the answer says so.
   What was wrong at the time itself is never replaced by something else.
8. **Of a one-minute summary, the worst figures of the host count**, not
   the means the overview shows: a mean hides ten bad seconds. The
   overview of such a minute can say OK where `tm why` says Busy.
9. **What does not make the host slow is told without a status**: a
   cgroup at its own memory limit, a process that uses all of one CPU.
10. **A kill is put down to what held the most memory**, if the
    machine was short of it and neither the cgroup it was in nor one above
    has a limit: the kernel counts a kill where the victim was, also when
    the whole machine ran out. Otherwise only where it was is told.
11. **The diagnosis keeps the host's text apart from its own words**, for
    a front end to escape and for a language model not to take for more
    than data.

## Consequences

- What cannot be seen is said: no pressure figures, other users' I/O, no
  cgroups, only a summary.
- Memory in tmpfs and shared memory is in no process's figure in full, or
  in several: it is not blamed on anything, or up to the cgroup's charge.
- A summary has no I/O of processes and no pressure of cgroups. Pressure
  a day back is told with when and how long, and not with who.
- A user of the machine can mislead it: I/O spread evenly over more than
  ten cgroups names none of them; many nested cgroups that wait crowd
  others out of the list of those; and a kill in a small cgroup of their
  own is told as Degraded, before what is Busy.
- For how long something lasted, the half hours before and after are
  looked at, as the worst of each minute: one bad second in each looks
  like all of the time. The newest minute is not written yet.
- `tm why` at a time of the past asks two questions of the history, and
  up to two dozen where trouble nearby is looked for among summaries. Each is a reader
  process there, one after the other.
- The panel of the live view goes by what the view already has, and asks
  nothing more of the host; so it does not look for trouble nearby.
