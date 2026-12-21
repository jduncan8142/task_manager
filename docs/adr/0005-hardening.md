# 0005: Hardening before the socket

Date: 2026-12-19. Status: accepted (decided by the maintainer,
2026-12-19, on the triage of the hardening step). Adds to
[0003](0003-history.md), and replaces what it says under its
consequences of a recorder exiting on a failed write for systemd to
restart.

## Context

Phase 2 closed with its open boxes moved to a hardening step at the
start of phase 3, ahead of any socket code (the maintainer, 2026-12-05).
Four of them were questions rather than work. The author put each with a
recommendation; the maintainer accepted all four as recommended. What
follows each decision as "built" is how the author built it; the
choices in it are the author's unless said otherwise.

## Decisions

1. **`tmcore run` carries on after a failed sample or a failed write**,
   and ends only on what will not mend or after ten failed samples in a
   row (both the maintainer's, as recommended). A full disk keeps it
   sampling, drops the writes and lets it write again when there is
   room.

   Built:
   - A failure is said on standard error when it is the first of its
     kind (sampling or writing, and the kind of error), and otherwise no
     sooner than 50 seconds after the last one of that kind was said,
     with a running count. 50 and not 60, so that a write failing at the
     end of every minute is said every time. Each kind keeps its own
     time (#14), so two kinds failing by turns are each limited. Its mending is said once,
     when a write goes through (a snapshot that is only held is not a
     write), or a sample works.
   - What will not mend: a write that finds its history directory gone
     (status 1, so a unit starts it again and the directory is made
     anew), and a lock file that was removed or replaced, checked after
     each write (status 1; the next start meets the other recorder, if
     there is one, and stops with status 3). A run that ends for its
     lock writes nothing more, not even what it held (#14).
   - Status 2, as before, for a mistake on the command line, a bad
     `--write-every` among them. Status 3 for a history refused on
     purpose: one another user could have tampered with, a link, what is
     not a directory, history in the SQLite format, a lock that is a
     link, a FIFO or a directory (#14), and one another recorder holds.
     The maintainer's list was a bad option, a refused directory and a
     bad `--write-every`, all now kept from restarting; another recorder
     is the author's addition. An error the system raised is not a refusal, even a
     permission denied, so a home directory not mounted yet is still
     tried again. The shipped unit names 3 and the usage status 2 in
     `RestartPreventExitStatus=`.
   - Reports go to standard error from a thread of their own through a
     queue of 64 lines; past that they are dropped and counted, and the
     count is said with the next report that fits and at the end. The
     end waits at most a second for the queue.
2. **`Store::record` accepts only what `tmcore`'s sampler can make.** It
   requires a `proc` collector, keeps the number of collectors within the
   limit a reader accepts, and bounds the reason it repeats. The
   maintainer's words were "below the 64-status limit"; the author reads
   that as at most 64, since with `proc` required no status is added to
   make a 65th, which was what went wrong. Today
   nothing reaches it but the sampler; behind a socket the store is a
   boundary.
3. **What another local user can make the history lose: cheap caps now,
   the rest stated.** Bounds on what one sample keeps of text that any
   user chooses (cgroup names beside the command-line limits of
   [0004](0004-collection-limits.md)), and a count of what was cut. What
   remains after them is stated in ADR 0003 under its consequences; full
   accounting by user is left for later.
4. **History queries are not answered in the recorder.** The recorder
   answers live questions from its ring buffer in memory only. A
   question about the past is answered by a short-lived reader process
   with a memory limit of its own, printing as it reads. Reading back a
   record at the size limits takes more memory than the unit's ceiling
   leaves beside a recorder at its peak; kept apart, neither can take the
   other down.

## Consequences

- Decision 1 is built in the first hardening change (#13), 2 in the
  second (#14), 3 in the third, and the streaming that 4 needs in the
  fourth. The reader process itself comes with the socket work.
- Since #14 `Store::record` refuses, with nothing kept or summarized, a
  snapshot without a `proc` collector or with more than 64 collectors,
  and repeats at most 512 characters (the author's number) of what the
  `proc` collector said before a cut. A record larger than its kind
  allows is handed to readers unread and counted as damaged where
  damage is counted (`tmcore events`; at a start, a reason of its own);
  `tmcore query --at` still passes over one, to an older snapshot or a
  rollup, without saying so. A new
  segment file's directory is synced when the file is made, so its
  name does not rest on ext4 committing it with the file's data.
- A full disk no longer restarts the recorder every ten seconds. What is
  lost is what was to be written when a write failed, the snapshot that
  set the write off among it (as ADR 0003 says of a failed write).
- Still restarted every ten seconds: a full disk at the start, where the
  lock file cannot be made, and a part of the path to the history that
  is not a directory, both status 1.
- Decision 3, as built in #15: a sample keeps at most 8 OOM kills for
  each owner and at most 64 in all; pressure crossings (at most four,
  for the whole system) are always kept. An owner is a user, by
  `/user.slice/user-UID.slice` and matched only there, or else the
  cgroup at the top of the tree (`system.slice`, `machine.slice`, a
  container's own); of each owner's kills the shallowest go first, and
  of the 64 those outside users' slices. The numbers are the author's.
  - That one user's flood takes 8 events a sample rests on an
    assumption about the layout systemd makes: a user's own cgroups,
    their user manager's and what it delegates, are all below their
    slice. On a host without it every cgroup is under some top, and a
    flood takes the 8 of its top. A tree delegated elsewhere (a
    container, a service with `Delegate=`) is one owner, whatever slices
    it names inside.
  - What that costs the history, by arithmetic and not measured: 8 kills
    with paths of 4,096 characters are 33 KiB a sample at one byte a
    character, and up to about 190 KiB at the six bytes a character a
    path may take when stored escaped. Against the default cap's events'
    share (64 MiB) that is from about 340 to about 2,000 samples of a
    kept-up flood, half an hour to three hours at 5 s, and less below 60
    seconds of `--write-every` (ADR 0003 has the multiplier). Before, it
    was about 26 samples. Compression, which such names may defeat, is
    left out. Several owners flooding at once reach the 64: about 264 KiB
    to 1.5 MiB a sample, some 45 to 250 samples of the share.
  - The 64 are filled from the trees outside users' slices first, in
    order of their names. A host with eight or more such trees with
    kills in the same sample (eight containers, say, each with its own
    top-level cgroup) leaves out every kill in `system.slice` and in
    users' slices that sample; it is counted. Making such trees takes
    root on the host, so no one gains by it who could not stop the
    recorder; taking one kill from each owner in turn would spread it.
  - The count of what was left out is said in the `cgroup` collector's
    status of the snapshot, so it lasts as long as the full snapshot (a
    day by default, minutes under the floods ADR 0003 describes), not as
    long as the events; `tmcore events` does not show it.
  - The other ways in ADR 0003 are as they were: cgroups with long names
    in full snapshots (their text was already bounded, 4 MiB of paths a
    sample), and rollups made large. A flood of one user's kills alone no
    longer reaches the size at which a record of events ends early, so
    the rollup a sample that took is from the kills of many owners now.
  - A share of the events' tier for each owner, which the recommendation
    named, is not built. The owner can be told from an OOM kill's cgroup
    (pressure crossings have none), but the store would have to account
    for each owner across its segments and remove the oldest of the one
    over its share, which is not cheap; the bound per sample is. It is
    left for later: the maintainer chose so on 2026-12-21.
- For decision 4, #16 makes the reading side cheaper before it moves
  out of the recorder: every JSON answer is written as it is made, with
  terminal-steering characters escaped as it goes, rather than built
  whole first, and `query --at` reads a record a snapshot at a time,
  keeping only the one it answers with rather than the whole text. On
  one record of two 28 MiB snapshots, measured once in the sandbox, its
  peak went from 121 to 95 MiB; what is left is mostly the snapshot as
  text and as read, together while it is read. `tmcore events` still
  holds the events of its period (up to its 64 MiB budget) to sort
  them. The lower limit on decompressed snapshots the triage named was
  not taken: it would refuse records the recorder writes (up to 60 MiB
  of text). Lowering the writer's limit with it would keep fewer large
  snapshots whole, without their text instead. Put to the maintainer
  on 2026-12-21, he chose to keep the writer's limit as it is and to
  measure again once queries are answered outside the recorder
  (decision 4), when the reader's memory no longer counts against the
  recorder's unit.
- Whether an error at the start is a refusal is said by the store,
  which marks those it makes on purpose. Errors it makes from the
  system's (a failed look for SQLite files, with its path added) are
  not marked.
- A write into a segment file that is already open still succeeds after
  the history directory is removed, so that is seen only when a new
  file is to be made.
- A start that cannot make again all that a stop left out says the
  first reason of each kind (reading, writing, and the limit on what it
  reads), not only the first of all.
- Not tested: the sync of a new segment file's directory, and that a run
  that lost its lock writes nothing at the end (#14); the stop after ten
  failed samples (no test makes the sampler fail); a full disk as such (the tests make writing fail by
  taking away the permission to write); the second's wait at the end.
  The tests of a failed write need a user other than root, and pass
  without checking it as root.
