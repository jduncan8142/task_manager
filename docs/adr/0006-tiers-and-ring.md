# 0006: Sampling tiers and the live ring

Date: 2026-12-21. Status: accepted (the tiers and the ring are the
plan's, PLAN.md section 4, C3 and C4; the numbers and the shape are the
author's, and so is keeping the ring in `tmcore` rather than in
`tm-store`, beside the server that reads it). Adds to
[0005](0005-hardening.md), item 4, and amends
[0002](0002-collection.md), item 6 (identities re-read every twelfth
reading).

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
   `--interval 1`, every hour at 300. It is now read about once a minute,
   or at every snapshot when the interval is longer than that
   (`Options::identity_refresh` is set from the interval: 60 seconds
   divided by it, rounded up, and at least one). At `--interval 1` a
   process that rewrites its command line shows the earlier read for up
   to a minute where it was twelve seconds. The host's names
   (hostname, kernel release, distribution) join it: they were read at
   every snapshot and are now read at the first and then with the slow
   tier.
4. **The ring keeps the newest of each kind, numbered.** In `tmcore`
   (`live.rs`): 300 host samples (five minutes at a second) and 3
   snapshots (the newest and two before it), each ring bounded by count
   and by an estimate of the memory it holds (16 MiB of host samples,
   8 MiB of snapshots; the newest is kept whatever its size, so the
   snapshots' bound is 8 MiB or one snapshot, whichever is more). Each item
   has a number in the order it came, so that a reader that follows can
   ask for what came after the last it saw and learn how many it
   missed. Snapshots are shared (`Arc`), not copied: `Store::record` now
   borrows the snapshot, taking its text out and putting it back in the
   rare case it is too large to keep whole, so the recorder hands the
   same snapshot to the store and the ring.

5. **The lock is never handed to a reader.** A reader gets the numbers
   and the shared items it asked for and lets go at once, so nothing it
   does with them (writing to a client that does not read) can hold up
   the sampler. A wait for what comes next is bounded at 60 seconds
   whatever is asked. What a ring lets go is freed outside the lock.

## Consequences

- Measured once in the sandbox (release builds side by side, about 490
  processes, 120 seconds, no readers): the recorder's peak resident
  memory went from 7.4 to 8.4 MiB, and its processor time from 0.14% to
  0.17% of one core. A first try kept twelve snapshots (a minute) and
  reached 12.2 MiB, against the footprint target of about 15 MiB, so the
  ring keeps three; the past beyond them is history's to answer, and a
  front end that wants a minute of a process at five-second steps
  builds it as it follows, or asks history.
- Under a crowd of processes that someone makes to be expensive, the
  snapshots' ring holds one snapshot larger than its 8 MiB: about
  45 MiB as counted for the largest the sampler makes at its default
  limits (32,768 processes, 8 MiB of command lines and 8 MiB of their
  cgroup names, 20,000 cgroups and 4 MiB of their paths), and 50 to
  55 MiB allocated, by a security reviewer's arithmetic, not measured.
  A snapshot used to be freed once recorded; now it is kept until the
  next is published, so the peak while the next is taken is about two
  of them. The footprint target was already exceeded on that path
  before. Keeping a copy without its text past a size, as the store
  does, would lower it, and is left for when it is measured.
- The count is an estimate: string lengths rounded up to 16 bytes and
  16 more for each, and the lists' capacities; many tiny arguments are
  its weakest case.
- The fast tier runs whether or not anyone reads it, so that a front end
  that connects has the last five minutes of the host's figures at once.
  It costs seven small reads a second (the four pressure files fail at
  once where there is no PSI). When both tiers fall due together,
  `/proc/stat`, `/proc/meminfo` and `/proc/loadavg` are read twice.
- Nothing reads the rings yet: the socket server is the next step of
  phase 3. Until then they are tested by themselves.
- A hostname that changes shows in snapshots up to a minute late; one
  that could not be read is tried again at the next snapshot.
- For the socket step (security review of this change): the ring holds
  what `--jsonl` prints, so with `--no-redact` command lines unmasked,
  in system mode every user's, and whole snapshots the store cut. The
  socket must check its peer's credentials, filter by caller (PLAN.md
  section 8), and not become a way around a cut. A reader that holds an
  item keeps it alive past the ring, so the server bounds its clients
  and what each has in flight, and serializes a snapshot once for all
  of them.
- The self-footprint budget and back-off under pressure, which the plan
  puts with the tiers, are not in this change.
