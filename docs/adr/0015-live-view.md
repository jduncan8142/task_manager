# 0015: `tm live`, the view of the terminal

Date: 2026-12-26. Status: accepted (a ratatui view with live figures,
time scrubbing, host switching and reconnecting is the plan's, PLAN.md
phase 4; that the past is laid out as the present, units on both axes,
the status word with its reason only when asked for, and no text on the
screen about how the program works are the maintainer's, from the GUI
mockups; the rest is the author's). Builds on
[0013](0013-tm-command-line.md) and [0014](0014-history-series.md).

## Decisions

1. **`tm` without a command is `tm live`**, with that one's options. It needs a terminal, for its
   input and its output; without one it says so and ends with an error.
2. **One screen for now and then**: status and figures, one graph (CPU,
   each CPU, memory or pressure), and one list (processes, cgroups or
   events). At a time of the past the figures and the list are of that
   time, and the graph marks it and moves when it is left. Live, the graph has
   the last five minutes from the recorder's ring, and longer spans, up
   to seven days, from `history.series`.
3. **A host has a thread, and the screen never waits for one.** The
   screen says what it wants of a host (how closely to watch it, one
   moment, one period); a newer wish of a kind takes the place of the
   older, so that holding an arrow key down asks for the last place and
   not for each. Answers come over a short bounded channel. The worker
   sets the pace, not the host: a round of questions every 0.4 s at most
   and a snapshot every 0.9 s.
4. **A host is reached when it is wanted**: the ones named with `--host`
   or `--all` at once (the first 32), others of the list when they are first shown. One
   not shown is looked at every 15 seconds, or every minute by the probe.
   The one shown is not watched live while its past is.
5. **A lost host is reached again** after 1, 2, 5, 10 and then every 30
   seconds, or at once with `r` and with nothing else; the pauses start
   over once a session has lasted a minute, so that a host that takes
   sessions and drops them is not reached every second. What it last said
   stays on the screen, with NO ANSWER and since when, and no status until
   it says how it is again. A question that a broken connection left is
   asked again.
   - A host watched live that answers nothing for 10 seconds (45 by the
     probe) is shown as lost too. After 90, or if it has not begun to
     answer by then, its session is ended and another begun.
6. **What a host refuses, or a host without history,** is said, and does
   not end its session. An answer that breaks the limits is said too and
   not asked for again, but the session is over, and another begun.
7. **ratatui with crossterm**, without its default features. Colors are
   the terminal's own; with `NO_COLOR` there are none, and lines of a
   graph differ by what they are drawn with.
8. **Now is what the host's clock says** where that is more than ten
   seconds from this machine's, for a time that is typed too. `--at` goes
   by this machine's: no host has been reached yet.

## Consequences

- Text from a host is cleaned as in the other commands: control
  characters, those that turn or hide text, and more than four marks on
  one letter are escaped.
- What it costs is in [the exit check](../spikes/phase4-exit.md).
- A panic over what one host said ends that host's session, not the
  view.
- When the recorder of this machine goes away the view goes on with a
  `tmcore` it starts, and stays with that until it ends: it does not go
  back to a recorder that is started again.
- When its window is closed (SIGHUP) or it is told to end (SIGTERM), `tm`
  ends its sessions and puts the terminal back. SIGKILL leaves both;
  `reset` mends the terminal. Ctrl-C is a key, and leaves properly.
- crossterm's own wait for a key does not return once the terminal is
  gone, and takes a whole CPU: `tm` waits by itself.
- The probe has no history, and a pause of three seconds between two
  readings, each of which takes a second or more.
