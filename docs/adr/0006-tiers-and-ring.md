# 0006: Sampling tiers and the live ring

Date: 2026-12-21. Status: accepted (the plan's, PLAN.md section 4, C3
and C4; the numbers and the shape are the author's). Adds to
[0002](0002-collection.md) and [0005](0005-hardening.md), item 4.

## Context

Phase 3 brings live readers: front ends that connect to a running
recorder and follow it. The plan gives the sampler three tiers (host
every second, processes and cgroups every five, slow items every
sixty) and the recorder a ring buffer in memory to answer live
questions from, while questions about the past are answered by a
reader process of their own (ADR 0005, item 4). Until now a recorder
took one snapshot every `--interval` and kept nothing in memory past
what the store was writing.

## Decisions

1. **The fast tier is a host sample of its own.** `Sampler::sample_host`
   reads `/proc/stat`, `/proc/meminfo`, `/proc/loadavg` and
   `/proc/pressure/*` and nothing else, into a new schema type,
   `HostSample`, with its own `interval_ms`: the window since the
   previous host sample, kept apart from the snapshot's, so that either
   can run at any pace without moving the other's window. It raises no
   events; those stay with the snapshot, whose window history records.
   `tmcore run` takes one every `--host-interval` (1 second by default,
   1 to `--interval`). Host samples are not recorded: history keeps the
   snapshots as before.
2. **The middle tier is the snapshot, unchanged**, every `--interval`
   (5 seconds by default).
3. **The slow tier is time, not a count of readings.** What a process
   rarely changes (owner, command line, cgroup) was read again every
   twelfth snapshot whatever the interval: every 12 seconds at
   `--interval 1`, every hour at 300. It is now read about once a minute
   at any interval (`Options::identity_refresh` is set from the
   interval: 60 seconds divided by it, rounded up). The host's names
   (hostname, kernel release, distribution) join it: they were read at
   every snapshot and are now read at the first and then with the slow
   tier.
4. **The ring keeps the newest of each kind, numbered.** In `tmcore`
   (`live.rs`): 300 host samples (five minutes at a second) and 3
   snapshots (the newest and two before it), each ring bounded by count
   and by an estimate of the memory it holds (16 MiB of host samples,
   8 MiB of snapshots; the newest is kept whatever its size). Each item
   has a number in the order it came, so that a reader that follows can
   ask for what came after the last it saw and learn how many it
   missed. Snapshots are shared (`Arc`), not copied: `Store::record` now
   borrows the snapshot, taking its text out and putting it back in the
   rare case it is too large to keep whole, so the recorder hands the
   same snapshot to the store and the ring.

## Consequences

- Measured once in the sandbox (release builds side by side, about 490
  processes, 120 seconds, no readers): the recorder's peak resident
  memory went from 7.4 to 8.4 MiB, and its processor time from 0.14% to
  0.17% of one core. A first try kept twelve snapshots (a minute) and
  reached 12.2 MiB, against the footprint target of about 15 MiB, so the
  ring keeps three; the past beyond them is history's to answer, and a
  front end that wants a minute of a process at five-second steps
  builds it as it follows, or asks history.
- The fast tier runs whether or not anyone reads it, so that a front end
  that connects has the last five minutes of the host's figures at once.
  It costs four to seven small reads a second.
- Nothing reads the rings yet: the socket server is the next step of
  phase 3. Until then they are tested by themselves.
- A hostname that changes shows in snapshots up to a minute late.
- The self-footprint budget and back-off under pressure, which the plan
  puts with the tiers, are not in this change.
