# 0005: Hardening before the socket

Date: 2026-12-19. Status: accepted (decided by the maintainer,
2026-12-19, on the triage of the hardening step). Adds to
[0003](0003-history.md).

## Context

Phase 2 closed with its open boxes moved to a hardening step at the
start of phase 3, ahead of any socket code (the maintainer, 2026-12-05).
Four of them were questions rather than work. The author put each with a
recommendation; the maintainer accepted all four as recommended.

## Decisions

1. **`tmcore run` carries on after a failed sample or a failed write.**
   Each is said on standard error, at most once a minute per kind, with a
   running count, and so is its mending. A failed write loses what was to
   be written (as before, nothing is hoarded in memory); the next stretch
   is written if it can be, so a full disk costs what was recorded while
   it was full and nothing after. The recorder still ends on ten failed
   samples in a row, and on a write that finds its history directory
   gone. A history it refuses to open, or that another recorder holds,
   ends it with status 3, which the shipped unit names with the usage
   status 2 in `RestartPreventExitStatus=`. Reports go to standard error
   from a thread of their own through a queue of 64 lines; past that they
   are dropped and counted, so a standard error nobody reads cannot stop
   recording.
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

- Decision 1 is built in the first hardening change; 2 and 3 in the
  second; the streaming that 4 needs in the third. The reader process
  itself comes with the socket work.
- A full disk no longer restarts the recorder every ten seconds; it runs,
  says once a minute that writing fails, and says when it works again.
- Ten failed samples in a row is the author's number.
- A write that finds the history directory gone ends the recorder with
  status 1, so a unit starts it again and the directory is made anew
  with its lock. A write into a segment file that is already open still
  succeeds after the directory is removed, so this is seen only when a
  new file is to be made.
- Not tested: the stop after ten failed samples (no test makes the
  sampler fail).
