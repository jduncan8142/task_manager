# 0014: The host's figures over a period

Date: 2026-12-26. Status: accepted (looking back in time in the terminal
is the plan's, PLAN.md phase 4; the method and its form are the
author's). Builds on [0003](0003-history.md) and
[0008](0008-protocol.md).

## Why

A front end that looks back needs a line to look along: how busy the
host was over the last hour, day or week. `history.at` answers for one
moment, with every process; asking it hundreds of times would start as
many reader processes.

## Decisions

1. **`history.series` `{since_ms?, until_ms?, points?}`**, and `tmcore
   series`, answer with the host's processor use, load, available
   memory, swap and pressure over a period, each as its smallest, mean
   and largest value. No process, cgroup or text of the host's is in it.
2. **From the one-minute summaries only.** They cover the whole of what
   is kept, and reading the snapshots of a day to draw one line would
   read all of the history. So no step is shorter than a minute.
3. **At most `points`** (512 if not said; 2 to 2,048). Summaries are
   merged into steps of whole minutes, which begin at multiples of their
   length: asked again a minute later, the same steps come back, and a
   line drawn of them does not shimmer. Means are weighted by samples.
4. **A summary belongs to the step its middle is in.** Its ends are off
   the minute by up to a sampling interval; by its start, two could fall
   in one step and leave the next empty. One that only reaches into the
   period from a step beside it is not in the answer.
5. **A step with nothing recorded has no point,** so that a gap can be
   shown as one. A damaged record is left out and counted in the answer.

## Consequences

- The newest minute, which is written once it is over, is not in it. A
  front end has the last five minutes from `live.host`.
- Summaries do not hold the size of the memory or the number of CPUs: a
  front end takes those from a snapshot.
- Every summary of the period is read. A week of crowded ones (10,080,
  each 7.6 KB of JSON) took 0.5 s in the sandbox and answered with 124
  KB; a year at that rate is within the reader's 60 seconds, ten years
  are not.
- A front end that wants the same steps each time gives both ends of the
  period, the same length apart. They are taken to the second.
- A recorder from before this answers `-32601`.
