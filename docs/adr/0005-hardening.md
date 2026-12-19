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
     end of every minute is said every time. Its mending is said once,
     when a write goes through (a snapshot that is only held is not a
     write), or a sample works.
   - What will not mend: a write that finds its history directory gone
     (status 1, so a unit starts it again and the directory is made
     anew), and a lock file that was removed or replaced, checked after
     each write (status 1; the next start meets the other recorder, if
     there is one, and stops with status 3).
   - Status 3 for a history refused on purpose: one another user could
     have tampered with, a link, what is not a directory, history in the
     SQLite format, a lock that is a link, and one another recorder
     holds. The maintainer's list was a bad option, a refused directory
     and a bad `--write-every`; another recorder is the author's
     addition. An error the system raised is not a refusal, even a
     permission denied, so a home directory not mounted yet is still
     tried again. The shipped unit names 3 and the usage status 2 in
     `RestartPreventExitStatus=`.
   - Reports go to standard error from a thread of their own through a
     queue of 64 lines; past that they are dropped and counted, and the
     count is said with the next report that fits and at the end. The
     end waits at most a second for the queue.
2. **`Store::record` accepts only what `tmcore`'s sampler can make.** It
   requires a `proc` collector, keeps the number of collectors below the
   limit a reader accepts, and bounds the reason it repeats. Today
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

- Decision 1 is built in the first hardening change (#13); 2 and 3 in
  the second; the streaming that 4 needs in the third. The reader
  process itself comes with the socket work.
- A full disk no longer restarts the recorder every ten seconds. What is
  lost is what was to be written when a write failed, the snapshot that
  set the write off among it (as ADR 0003 says of a failed write).
- Still restarted every ten seconds: a full disk at the start, where the
  lock file cannot be made, and a part of the path to the history that
  is not a directory, both status 1.
- A write into a segment file that is already open still succeeds after
  the history directory is removed, so that is seen only when a new
  file is to be made.
- A start that cannot make again all that a stop left out says the
  first reason of each kind (reading, writing, and the limit on what it
  reads), not only the first of all.
- Not tested: the stop after ten failed samples (no test makes the
  sampler fail); a full disk as such (the tests make writing fail by
  taking away the permission to write); the second's wait at the end.
  The tests of a failed write need a user other than root, and pass
  without checking it as root.
