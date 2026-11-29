# 0002: How the core collects

Date: 2026-11-28. Status: accepted.

## Context

Phase 1 built the first collectors (host, processes, cgroup v2 with pressure
stall information) and measured what they cost. See
[T2](../spikes/T2-footprint.md) and [T3](../spikes/T3-parsers.md).

## Decisions

1. **Reading is separate from parsing.** Collectors read through a `Source`
   (the local filesystem, or files captured elsewhere) and parse with pure
   functions. This is what will let the workstation parse `/proc` text
   captured from a host that has nothing installed.
2. **Parsers are written by hand**, not taken from the `procfs` crate. They
   were about 30% faster in the T3 measurement, they work on captured text,
   and owning them makes it practical to guarantee they never panic on
   hostile input.
3. **Everything read is treated as untrusted.** Files are capped at 256 KiB,
   strings are clipped to the limits published in `tm-schema`, arithmetic
   saturates, and numbers JSON cannot carry are rejected.
4. **Rates come from two consecutive readings.** The first reading only
   records a baseline, so a writer never emits a rate it has not measured. A
   value with no earlier reading to compare against is absent, not zero.
5. **Ratios are rounded to four decimal places.** Finer digits are noise;
   rounding keeps the JSON short and makes every ratio survive a round trip
   through JSON text exactly.
6. **Slow-changing process facts are reused between readings.** Owner,
   command line and cgroup are re-read every 12th reading, staggered by pid,
   and immediately when a process's name changes (as `exec` does). Together
   with reading each file in one call instead of three, this cut the CPU
   cost of a sample by about 40%. The price is that another kind of
   change to those three facts can take up to 12 readings to appear. That
   includes a deliberate one: a process chooses its own name, so one that
   keeps the name across an `exec`, or changes its user or cgroup without
   one, is shown with its old owner, command line and cgroup for up to 11
   more readings. The snapshot is therefore a view for people, not a basis
   for decisions. Anything that depends on a process's owner being current,
   such as the per-caller visibility rule of system mode, must read it
   fresh rather than use this cache.
7. **Command lines are redacted at collection**, on by default, so nothing
   downstream (history, export, MCP) ever holds the unredacted form unless
   the user turned redaction off. The rules are a heuristic: a value is
   masked when the name it is passed under sounds secret, wherever that name
   appears (an option, a nested assignment, a header, form or query data, a
   command line given to `sh -c`, a quoted name as in JSON, a list or
   connection string), and the user part of URLs is masked. An argument
   that as a whole is a secret assignment or header is masked to its end.
   A short table covers programs whose secret option has an uninformative
   name (`sshpass -p`, `docker login -p`, `redis-cli -a`,
   `mysql -pSECRET`), wherever on the command line they are named.
   Redaction sees each argument whole; clipping to the published length
   limit happens afterwards, so a long secret cannot escape by being cut
   in half, and when a command line is longer than is read at all, its
   last, incomplete argument is dropped. The work is linear in the length
   of the command line, which its owner controls, and a test holds it to
   that. The rules cannot recognise a
   secret passed as a bare argument, glued to or following an uninformative
   option of a program not in the table, under a name that does not sound
   secret, or as a value that itself looks like an option; the module
   documentation of `tm_collect::redact` has the full list and a test that
   pins it. They err towards masking too much. Redaction lowers the chance
   of a secret reaching history or a remote reader; it does not make a
   snapshot safe to publish.
8. **One sampling interval for now.** A snapshot has a single `interval_ms`.
   Sampling the host more often than processes is deferred to phase 3, where
   live subscribers give it a purpose, and will need a window per tier in
   the schema. The in-memory ring of recent snapshots, the budget for the
   core's own footprint and backing off under pressure move to phase 3 with
   it, for the same reason: until something subscribes, nothing would use
   them.
9. **A missing cgroup v2 mount or missing pressure information is reported,
   not fatal.** The snapshot's capability list says what is unavailable and
   why.
10. **An OOM kill is attributed to the deepest cgroup that still exists.**
    The kernel counts a kill in a cgroup and all its ancestors. A cgroup's
    own share is its increase minus that of its surviving children, so a
    kill in a cgroup that was removed straight afterwards (a service that
    died) is reported on its parent instead of being lost. The root uses the
    system-wide counter. A parent is read before its children, so a kill
    can show in a child one reading before it shows in the parent; what the
    children showed first is carried over, so that it is not reported a
    second time on the parent. When the tree was too large to read in full,
    a cgroup seen for the first time is not assumed to be new, and its
    earlier kills are not reported.
11. **A pressure event marks a crossing, with a gap before the next.** Once
    reported, a resource must fall below three quarters of the threshold
    before it can be reported again, so a value hovering at the threshold
    does not raise an event on every wobble.
12. **Two small runtime dependencies in the core.** `lexopt` parses
    arguments (no dependencies of its own, far smaller than a full CLI
    framework). `rustix` provides the clock tick rate, page size, machine
    name and effective user id through safe calls, which keeps `unsafe` out
    of this project's code.

## Consequences

- The CPU target of 0.5% of one core at the 5 second default is not met yet
  (about 0.8% measured). The remaining cost is mostly the cgroup tree; options
  are listed in the T2 write-up.
- A process that changes its command line or cgroup without changing its
  name shows stale values for up to a minute at the default interval.
