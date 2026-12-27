# 0013: `tm`, the command line

Date: 2026-12-26. Status: accepted (a `tm` with tables, `--json`, `--at`
and `--host` is the plan's, PLAN.md A1; showing CPU as a share of the
whole machine with the CPUs' worth beside it, the mark on a process that
uses all of one CPU, "CPU" and not "core", and the words OK, Busy and
Degraded are the maintainer's, from the GUI mockups; the rest is the
author's). Builds on [0010](0010-client.md) and
[0011](0011-agentless-probe.md).

## Decisions

1. **A session, whichever way a host is reached**
   (`tm_client::session`), for every front end. This machine: the
   recorder's socket, or if none answers a `tmcore stdio` started for the
   session, from beside the program or an absolute entry of `$PATH`, if
   only this user or root (or a group they let write there) can have put
   it there.
   Another: tmcore over ssh, or the probe where the host has none.
2. **Many hosts at once** (`session::each`): up to 32 at a time, each
   with 60 seconds from when it is asked. One that has not answered by
   then has its ssh ended, with what that started (a `ProxyCommand`), and
   the next takes its place. One that fails
   is said on standard error, the others are printed, and the exit
   status is 1.
3. **tm's own list of hosts** is a text file, a host a line, with
   `agentless` after those not to look for tmcore on. `--all` means this
   machine and that list, not what `~/.ssh/config` names, which holds
   hosts that are not machines to watch (git servers, say). A line that
   is not understood is an error, not a host left out. What the front
   ends come to need beside it (pins, patterns to mask) gets a file of
   its own.
4. **Command lines are masked again** by `tm-client`, whatever the host
   says it did: its rules may be weaker or off. `--no-redact` turns that
   off, and the masking of the tmcore or probe that is run for the
   session; it cannot bring back what a recorder masked.
5. **Text is escaped where it is shown**, with the code tmcore uses,
   moved to `tm_schema::text`. JSON is written from the typed model, so a
   field `tm` does not know does not get through.
6. **The status word is a rule of thumb over one sample.** Degraded: an
   OOM kill in the window, under 5% of memory available, or memory
   pressure at 20% or more. Busy: under 10% available, CPU or I/O
   pressure at 20% or more, or CPU at 85% or more. The reasons are
   printed beside it. For the causes there are `tm why` and the
   Diagnosis panel ([0016](0016-analysis.md)).
7. **Times are typed and shown in the time zone of the machine `tm` runs
   on**, from the system's zone files (the `jiff` crate). `14:05` is the
   last time the clock here showed that, also in the hour that is shown
   twice when the clocks go back. `tmcore` still refuses a time
   without an offset: it is for programs.

## Consequences

- A one-minute summary does not say how many CPUs or how much memory the
  machine has, so `--at` for a time that only has a summary asks for a
  live snapshot too, and uses its figures: wrong for that time if the
  machine was changed since. Nor does it hold OOM kills: the events of
  its minute are asked for. If either cannot be had, the summary is shown
  without.
- User names are looked up in this machine's `/etc/passwd` and only for
  this machine; others show the number.
- A `tm` that is itself killed outright leaves its ssh to notice that its
  input closed.
