# 0011: The agentless probe

Date: 2026-12-21. Status: accepted (a fixed, read-only shell snippet
that batches `/proc`, `/sys` and cgroup files into one stream, parsed on
the workstation with the same collectors, live only, tried after the
installed core, is the plan's, PLAN.md section 5, tier 3, and C/A0; the
form of the stream and its limits are the author's). Builds on
[0010](0010-client.md).

## Decisions

1. **A fixed script, `crates/tm-client/src/probe.sh`,** sent to
   `sh -s` over ssh with the options of ADR 0010. It reads, and writes
   nothing but its standard output (no here-documents, which some
   shells keep in temporary files): the host's facts (clock ticks, page
   size, architecture, uid), then the files the collectors read, twice
   a second apart, each as `od -An -v -tx1 -N 262144` writes it. It
   needs `od` with `-A`, `-t` and `-N` (POSIX; busybox's only when
   built with `CONFIG_DESKTOP`), `find` with `-mindepth`/`-maxdepth`,
   and `date +%s`; `getconf` is used if it is there.
2. **Limits on the host.** At most 4,000 processes (in the order the
   shell lists `/proc`) and 2,000 cgroups, read level by level nearest
   the root first as the collector reads the tree, down to 64 levels,
   on the cgroup filesystem alone (`-xdev`). Reaching either limit is
   sent (`T processes`, `T cgroups`) and said in the snapshot, in the
   reason of the `proc` or `cgroup` collector. Each file costs the host
   a process: about two seconds for 90 processes in the sandbox, some
   seconds for a few thousand.
3. **Read with the collectors of this machine.** The files go into a
   `MemSource` for each capture, and `tm-collect`'s `Sampler` takes its
   two readings from them, with the captures' uptimes as its clock and
   their times as the wall clock: the same snapshot as `tmcore query`,
   redacted the same way, here.
4. **Not trusted.** Lines before the header (`H tmprobe1 …`, from a
   login script) are passed over. The output is read up to 64 MiB and
   for at most 120 seconds, after which ssh is killed; each file up to
   what a collector reads of one, at most 50,000 files a capture. A path
   that leaves `/`, has empty, `.` or `..` parts, or control characters,
   is not taken; a file whose text is not od's is passed over; an
   uptime that is not a duration is refused. The snapshot made is
   checked as one from tmcore is (ADR 0010).
5. **Tried after tmcore.** `tm_client::probe::live_snapshot` asks
   `tmcore stdio` on the host and probes only when the host's shell
   says tmcore is not found; a refused key, an unreachable host or a
   tmcore that answers wrongly is the answer, not a reason to probe.
   `examples/query.rs --host` uses it; `--agentless` probes at once.
   Tier 2 of the plan, a static binary copied to the host, is not built.

## Consequences

- Command lines cross ssh as the host has them and are redacted on the
  workstation, before they are shown or kept (as tmcore redacts them
  before it sends them). Masking them in POSIX shell on the host is not
  attempted.
- What another user's processes keep from a user who is not root
  (`io`, sometimes `status`) is missing, as it is for `tmcore` run by
  that user.
- The rates cover the time between the captures: a second and the time
  of reading.
- No history and no subscriptions: one snapshot per run.
- The parsers that read remote text are run, in the tests, on 100
  altered copies of a probe of the machine the tests run on (a mutation
  test on stable Rust, which checks only that nothing panics); fuzz
  targets for a fuzzer are still to come.
