# 0007: The recorder's CPU budget

Date: 2026-12-21. Status: accepted in part (the budget and back-off are
the plan's, PLAN.md section 4, C3; the numbers and the rule are the
author's; decision 3 awaits the maintainer). Adds to
[0006](0006-tiers-and-ring.md).

## Context

What a snapshot costs grows with the processes and cgroups on the
machine, and whoever runs them decides how many there are. The limits of
[0004](0004-collection-limits.md) bound what one sample may hold, not how
often a crowded machine pays for one. The footprint target is about 0.5%
of one core at the defaults (T2), not yet met on the dev workstation,
where a day averaged 0.85 to 0.87%.

## Decisions

1. **A budget for the recorder's own processor time**, `--cpu-budget`,
   in percent of one CPU to a tenth, default 1, 0 for none. It is
   measured with `CLOCK_PROCESS_CPUTIME_ID` (all threads), and checked
   at the first snapshot a minute or more after the last check, over
   the time since. A clock the kernel will not read leaves it unchecked.
   The default is above what the dev workstation averaged over a day;
   its busiest minutes were not measured, so a minute over 1% there
   would back off one step and come back once under half.
2. **Back-off by doubling the snapshot interval.** Over budget, the
   time between snapshots is doubled, up to eight times `--interval`
   and at most a minute (unless `--interval` asked for longer), so that
   every minute of history keeps a snapshot and a summary. It backs off
   only as far as doubling still lengthens the interval: not at all at
   `--interval 60` or more. Under half the budget, one doubling is
   undone; the gap between the two keeps it from swinging between two
   levels whose costs straddle the budget. Each change is said on
   standard error with the share used and the new interval. The host
   tier is not stretched: what a host sample costs does not grow with
   what others run.
3. **Only the recorder's own cost counts.** It does not back off because
   the machine as a whole is under pressure: that is when its detail is
   most wanted, and its own budget already bounds what it adds. Put to
   the maintainer on 2026-12-21 with this as the recommendation, built
   as recommended, and decided so by the maintainer on 2026-12-27.

## Consequences

- Readers see a stretched interval as one: each snapshot carries the
  window it covers (`interval_ms`).
- The slow tier is counted in snapshots, so while backed off it comes
  round less often too: about eight minutes apart at most.
- Tried once in the sandbox with about 2,600 processes and
  `--interval 1` (host samples were then stretched too, as first
  built): 4.07% of a CPU in the first minute, then 2.22% at 2 s,
  1.11% at 4 s, and it settled at 8 s.
- **Another user of the machine can make it sample less** (security
  review). A few thousand idle processes, or long command lines at the
  limits of ADR 0004, hold it at eight times `--interval` for as long
  as they are kept up, and it takes about three checks (four minutes)
  to come back once they go. At the defaults that is a snapshot every
  40 s: processes that live less than that may never appear, a
  process's identity is read again about every eight minutes, and a
  pressure spike between two snapshots can be missed, since crossings
  are worked out from snapshots. OOM kills are still counted (the
  kernel's counters are cumulative), but placed only within the 40 s.
  Host samples keep their second. Before this, the same user could
  only make each sample cost more. Without the budget, such a user can
  make the recorder spend as much CPU as they like: the budget trades
  that for detail, and is the author's choice. Follow-ups in TODO.md:
  work out pressure crossings from host samples, and say in history
  that the interval was stretched (only standard error says so now).
- A sample that takes longer than its interval was already followed by
  the next one at once rather than a burst; the budget is what makes
  such a machine sample less, not only late.
