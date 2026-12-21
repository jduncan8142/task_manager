# 0011: The agentless probe

Date: 2026-12-21. Status: accepted (a fixed, read-only shell snippet
that batches `/proc`, `/sys` and cgroup files into one stream, parsed on
the workstation with the same collectors, live only, is the plan's,
PLAN.md section 5, tier 3; the form of the stream and its limits are
the author's). Builds on [0010](0010-client.md).

## Decisions

1. **A fixed script, `crates/tm-client/src/probe.sh`,** sent to
   `sh -s` over ssh with the options of ADR 0010. It reads, and writes
   nothing but its standard output: the host's facts (clock ticks, page
   size, architecture, uid), then the files the collectors read, twice
   a second apart, each as `od -An -v -tx1 -N 262144` writes it. Only
   POSIX tools and `find -maxdepth` and `head -n` (GNU and busybox
   both have them). At most 20,000 processes and 2,000 cgroups.
2. **Read with the collectors of this machine.** The files go into a
   `MemSource` for each capture, and `tm-collect`'s `Sampler` takes its
   two readings from them, with the captures' uptimes as its clock: the
   same snapshot as `tmcore query`, redacted the same way.
3. **Not trusted.** The output is read up to 256 MiB, each file up to
   what a collector reads of one, at most 200,000 files a capture. A
   path that leaves `/`, has empty, `.` or `..` parts, or control
   characters, is not taken; a file whose text is not od's is passed
   over (a cgroup with a line break in its name breaks only its own
   files). The snapshot made is checked as one from tmcore is.
4. **The order of tiers is the front end's.** `examples/query.rs --host`
   asks tmcore and falls back to the probe when that cannot be reached;
   `--agentless` goes to the probe. Tier 2 of the plan, a static binary
   copied to the host, is not built.

## Consequences

- A probe costs the host a process for each file read: about two
  seconds for 90 processes in the sandbox, so some seconds for a few
  hundred. Its rates cover the time between the captures, a second and
  the time of reading.
- What another user's processes keep from a user who is not root
  (`io`, sometimes `status`) is missing, as it is for `tmcore` run by
  that user.
- No history and no subscriptions: one snapshot per run.
- The parsers that read remote text are run, in the tests, on 100
  altered copies of a real probe's output (a mutation test on stable
  Rust); fuzz targets for a fuzzer are still to come.
