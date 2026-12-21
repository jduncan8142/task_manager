# 0007: The recorder's CPU budget

Date: 2026-12-21. Status: accepted (the budget and back-off are the
plan's, PLAN.md section 4, C3; the numbers and the rule are the
author's). Adds to [0006](0006-tiers-and-ring.md).

## Context

What a sample costs grows with the processes and cgroups on the machine,
and whoever runs them decides how many there are. The limits of
[0004](0004-collection-limits.md) bound what one sample may hold, not how
often a crowded machine pays for one. The footprint target is about 0.5%
of one core at the defaults (T2), not yet met on the dev workstation.

## Decisions

1. **A budget for the recorder's own processor time**, `--cpu-budget`,
   in percent of one CPU, default 1 (twice the target, so that an
   ordinary machine never meets it), 0 for none. It is measured with
   `CLOCK_PROCESS_CPUTIME_ID` (all threads) and checked once a minute,
   over the minute.
2. **Back-off by doubling.** Over budget for a minute, both tiers'
   intervals are doubled, up to eight times what was asked
   (`--interval` and `--host-interval`); snapshots stop at a minute
   apart, so that every minute of history keeps a snapshot and a
   summary (unless `--interval` asked for longer), and host samples are
   never further apart than snapshots. Under half the budget for a
   minute, one doubling is undone. The gap between the two keeps it
   from swinging between two levels whose costs straddle the budget.
   Each change is said on standard error with the share used and the
   new intervals.
3. **Only the recorder's own cost counts.** It does not back off because
   the machine as a whole is under pressure: that is when its detail is
   most wanted, and its own budget already bounds what it adds. (Put to
   the maintainer on 2026-12-21 with this as the recommendation; built
   as recommended while the question is open.)

## Consequences

- Readers see a stretched interval as one: each snapshot and host
  sample carries the window it covers (`interval_ms`).
- The slow tier is counted in snapshots, so while backed off it comes
  round less often too: up to eight minutes apart.
- Tried once in the sandbox with about 2,600 processes and
  `--interval 1`: 4.07% of a CPU in the first minute, then 2.22% at 2 s,
  1.11% at 4 s, and it settled at 8 s.
- A sample that takes longer than its interval was already followed by
  the next one at once rather than a burst; the budget is what makes
  such a machine sample less, not only late.
