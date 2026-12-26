# 0015: `tm live`, the view of the terminal

Date: 2026-12-26. Status: accepted (a ratatui view with live figures,
time scrubbing, host switching and reconnecting is the plan's, PLAN.md
phase 4; that the past is laid out as the present, units on both axes,
the status word with its reason only when asked for, and no text on the
screen about how the program works are the maintainer's, from the GUI
mockups; the rest is the author's). Builds on
[0013](0013-tm-command-line.md) and [0014](0014-history-series.md).

## Decisions

1. **`tm` without a command is `tm live`.** It needs a terminal, for its
   input and its output; without one it says so and ends with an error.
2. **One screen for now and then**: status and figures, one graph (CPU,
   each CPU, memory or pressure), and one list (processes, cgroups or
   events). A time shown moves all three together. Live, the graph has
   the last five minutes from the recorder's ring, and longer spans, up
   to seven days, from `history.series`.
3. **A host has a thread, and the screen never waits for one.** The
   screen says what it wants of a host (how closely to watch it, one
   moment, one period); a newer wish of a kind takes the place of the
   older, so that holding an arrow key down asks for the last place and
   not for each. Answers come over a bounded channel.
4. **A host is reached when it is wanted**: the ones named with `--host`
   or `--all` at once, others of the list when they are first shown. One
   not shown is looked at every 15 seconds, or every minute by the probe.
   In the past, nothing live is asked for.
5. **A lost host is reached again** after 1, 2, 5, 10 and then every 30
   seconds, or at once with `r`. What it last said stays on the screen,
   with NO ANSWER and since when in place of the time and no status. A
   question that was not answered is asked again.
6. **What a host refuses, or a host without history, is an answer** and
   does not end its session.
7. **ratatui with crossterm**, without its default features. Colors are
   the terminal's own eight, and nothing is told by color alone; they go
   with `--color never` or `NO_COLOR`.

## Consequences

- Text from a host is cleaned of control characters and of those that
  turn the direction of text, as in the other commands.
- In the sandbox `tm live` used 0.17% of one CPU and 5.5 MB while it
  watched this machine.
- When the recorder of this machine goes away the view goes on with a
  `tmcore` it starts, and stays with that until it ends: it does not go
  back to a recorder that is started again.
- A signal that kills `tm` (SIGTERM, SIGKILL) leaves the terminal as the
  view had it; `reset` mends that. Ctrl-C is a key, and leaves properly.
- The probe has no history and a reading every three seconds or so.
