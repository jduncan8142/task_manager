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
   change to those three facts can take up to 12 readings to appear.
   Decisions that depend on a process's owner being current, such as the
   per-caller visibility rule of system mode, must read it fresh rather than
   use this cache.
7. **Command lines are redacted at collection**, on by default, so nothing
   downstream (history, export, MCP) ever holds the unredacted form unless
   the user turned redaction off. The rules are a heuristic: a value is
   masked when the name it is passed under sounds secret, wherever that name
   appears (an option, a nested assignment, a header, form or query data, a
   command line given to `sh -c`), and the user part of URLs is masked. They
   cannot recognise a secret passed as a bare argument, glued to a short
   option, or starting with a dash, and they err towards masking too much.
8. **One sampling interval for now.** A snapshot has a single `interval_ms`.
   Sampling the host more often than processes is deferred to phase 3, where
   live subscribers give it a purpose, and will need a window per tier in
   the schema.
9. **A missing cgroup v2 mount or missing pressure information is reported,
   not fatal.** The snapshot's capability list says what is unavailable and
   why.
10. **An OOM kill is attributed to the deepest cgroup that still exists.**
    The kernel counts a kill in a cgroup and all its ancestors. A cgroup's
    own share is its increase minus that of its surviving children, so a
    kill in a cgroup that was removed straight afterwards (a service that
    died) is reported on its parent instead of being lost. The root uses the
    system-wide counter.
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
  (0.73% measured). The remaining cost is mostly the cgroup tree; options
  are listed in the T2 write-up.
- A process that changes its command line or cgroup without changing its
  name shows stale values for up to a minute at the default interval.
