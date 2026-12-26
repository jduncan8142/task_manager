# Phase 4 exit check: live, back in time and several hosts in a terminal

Run on 2026-12-26 in the development sandbox (x86_64, Ubuntu 24.04), with
release builds of the branch of ADR 0015, in a terminal emulated by
`pyte` (110 columns), with a real OpenSSH server on 127.0.0.1:2222:

- `web`: an account with `tmcore` installed and a recorder running for
  two minutes;
- `nas`: an account with nothing installed;
- `gone`: an account that refuses the key;
- `local`: this machine, with a recorder.

| What | Keys | Result |
|---|---|---|
| Live, four hosts | `tm --host web --host nas --host gone`, `n`, `h` | `web` live over ssh from its recorder; `nas` live by the probe; `gone` NO ANSWER, with what ssh said and when it is tried next; the list of hosts has all four, `local` without a status until it is shown |
| Back in time over ssh | `[`, `←`, `l` | `web` as it was a minute before, from the history of its recorder, laid out as live; back to live |
| Back in time with no history | `n` in the past, `l` | `nas` says that no history is recorded there; live again after |
| Connection lost | the server's process for the session killed | NO ANSWER within a second, live again after the first pause of a second |
| Leaving | `q` | exit 0 at once, the terminal as before, no ssh left behind |
| Several hosts in tables | `tm overview --host web --host nas --host gone --host local` | three rows, `gone` on standard error, exit status 1 |

A first run found a fault: a question about the past ended the session of
a host without history. It was mended, with what three reviews found, and
the run above is of the build after (the table of the last line, which
those did not change, is of the first). What a second review found was
mended after it, and is covered by tests.

The cost: `tm` watching this machine live from its recorder for 30
seconds, at 120 by 40, took 0.039 s of CPU over all its threads (0.13% of
one CPU) and 5.6 MB of memory at most.

Longer spans (an hour to seven days) were tried on this machine with 30
hours of made history. Not covered: hosts other than this one, aarch64
hardware, and terminals other than the emulated one.
