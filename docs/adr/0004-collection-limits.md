# 0004: Limits on what one sample may cost

Date: 2026-11-28. Status: accepted. Adds to
[0002](0002-collection.md); replaces what its items 7 and 10 say about
command-line length and about OOM kills seen first in a child.

## Context

Once the core records history (ADR [0003](0003-history.md)) it runs for
days, under a memory limit if it runs from the shipped unit. The third
review round of
phase 1 measured what local users can make that cost without doing
anything forbidden: 400 processes sharing one 256 KiB command line took a
sample from 0.04 s to 4.6 s of CPU, and 2,000 processes with 37 KB of
arguments each took a snapshot to 290 MB. Both grow in step with the
input, which is all phase 1 promised. A recorder needs a ceiling.

## Decisions

1. **A command line is at most 4,096 bytes in a snapshot**, over all its
   arguments (`limits::MAX_CMDLINE_BYTES`), on top of the existing 64
   arguments of 512 characters. Arguments past it are dropped and an
   ellipsis marks the cut. This is applied after redaction, like the
   per-argument limit. Ordinary command lines are far shorter; the long
   ones are mostly class paths and lists of feature flags, of which the
   start is the useful part.
2. **A sample reads at most 8 MiB of command lines, and a snapshot holds
   at most that** (one option of the sampler). Reading and redacting are
   what a long command line costs, and both stop at the budget. A read is
   charged for its bytes or for what is kept of it, whichever is more:
   64 arguments of one byte take 128 bytes to read and about 3 KB to
   hold. No more
   than 16 KiB of one command line is read, four times what is kept of
   one, so a single process cannot use much of the budget; an argument the
   read stopped inside of is shown as an ellipsis, since half a secret is
   not recognised as one. A process whose command line could not be read
   shows the one last read for it under the same name (after an `exec` the
   old arguments would be wrong), or an ellipsis if there is none. Those
   waiting are read first at the next sample, the longest wait first. A
   process that makes itself new again by renaming itself is read once
   more at the place it had and from then on joins at the end of the
   line, so processes that force a re-read every time cannot starve the
   rest. In a snapshot the budget counts a command line as it is stored,
   in JSON (a control character takes six bytes there), plus 48 bytes for
   each argument, which is about what an argument costs in memory however
   short it is. What `tmcore` prints is escaped further, for the terminal
   it may go to, and can be larger than the budget for that reason. If the command lines known do not fit, the
   longest are shortened until they do: whoever has the most to say gives
   way first. The same holds for what is remembered between samples.
   Whenever a command line shown is not a fresh and whole one for any of
   these reasons, the `proc` collector's status says the list is
   incomplete. A machine's command lines normally total well under 100 KB,
   and only a twelfth are re-read per sample, so none of this happens in
   ordinary use. Worst case, a sample that uses the whole budget cost 0.4
   to 0.55 s of CPU when the first review round of phase 2 measured it.
3. **Cgroup names are bounded too**, because whoever may make cgroups
   chooses them: the cgroup list of a snapshot holds at most 4 MiB of
   paths (the walk stops there and says so, as it does at its other
   limits), and the cgroup names of all processes together at most 1 MiB
   (the longest are left out first; a name cut short would be another
   cgroup's). To leave out the longest they must first be read, and a
   crowd of processes each in a cgroup with a name of kilobytes would be
   a gigabyte held for a moment, so a sample reads at most 4 MiB of
   processes' cgroup names. Past that a process shows the name it had or
   none, the snapshot says it is incomplete, and the process is among
   the first to be read at the next sample, as with command lines. A cgroup's children are listed only as far as there is room
   left for them, so one cgroup with a million children costs no more
   than the limit.
4. **A snapshot holds at most 32,768 processes and 20,000 cgroups** (two
   options of the sampler, which cannot be set above the 65,536 that the
   schema's types accept when read). Each costs a few hundred bytes however little
   it says, and whoever may start processes or make cgroups decides how
   many there are. Past the limit the processes with the lowest pids and
   the cgroups nearest the root are kept, and the collector's status says
   the list is incomplete. Ordinary machines have hundreds to a few
   thousand of each.
5. **A rollup in the making is bounded by the size of a snapshot.** It
   follows every process and cgroup in the latest snapshot, since
   forgetting one that is still there would restart its count. Of those
   that have gone it keeps the 40 that lead by CPU and the 40 that lead by
   memory: their numbers no longer change, so one outside the first ten
   of them cannot be among the ten of the result, and the rest is margin.
   The result is therefore the same as if nothing were forgotten, with
   one exception: a process or cgroup that is missing from a snapshot
   and back in a later one (a read that failed, a list cut at its limit)
   is counted from when it came back, unless it was among those leaders.
6. **Events are bounded in a record and in an answer.** No snapshot is
   added to a record that already holds 16,384 events or 4 MiB of them,
   because one snapshot can bring an event for every cgroup, each with
   its path. A record so holds less than that and the events of one more
   snapshot (about 9 MiB at the default limits, 11 at the most the
   sampler can be set to), and the events wait compressed, like the
   snapshots. A reader accepts 32 MiB of events
   from one record and 64 KiB for one event, and counts a record beyond
   either as damaged. For one question it takes 64 MiB of events into
   memory, counted as text or as held, whichever is more (with what the
   count leaves out, about twice that); a period that holds more is
   answered with the events of the records that start earliest and an
   error that says so.
7. **OOM kills are settled from the leaves up.** What is known to have
   happened below a cgroup (its children's kills, and what they in turn
   know) is passed to its parent, and a cgroup owes its parent's view only
   until the next reading. A kill seen first in a grandchild is therefore
   not reported again on a surviving ancestor, a counter that never catches
   up (non-hierarchical counters) does not swallow a later kill, and a
   cgroup whose children could not be listed marks the tree incomplete, so
   that those children are not taken for new when they reappear.
8. **A token in the place of a user is a secret.** In a URL or after `-u`,
   when the password is empty or a placeholder (`x`, `x-oauth-basic`), the
   user part is masked instead; `-u :token` masks the token.

## Not done

- Making the limits small enough to be invisible. A local user who
  starts tens of thousands of processes or makes that many cgroups still
  costs the recorder memory. With 40,000 processes and 25,000 cgroups
  made up for the purpose (`crates/tmcore/tests/footprint.rs`, which
  says how to run it), three or four runs of each case on the dev
  workstation (release build, Rust 1.100) peaked at:

  | Case | Peak, MiB |
  |---|---|
  | 64 one-byte arguments each, nothing changing | 161 to 191 |
  | 64 one-byte arguments each, everything new, a kill in every cgroup | 168 to 186 |
  | each process in a cgroup of its own with a 12 KB name, everything new | 121 to 167 |
  | long command lines, nothing changing | 137 to 166 |
  | long command lines, everything new at every sample | 120 to 150 |
  | thousands of one-byte arguments, everything new | 118 to 132 |
  | control characters, an OOM kill in every cgroup at every sample | 126 to 138 |
  | 10,000 processes and 2,000 cgroups, everything new | 50 to 51 |
  | a made-up desktop: 600 processes, 150 cgroups | 9 |

  These are one machine's figures. Run to run they vary with the
  allocator, and other machines gave more, and not for the same cases:
  on a reviewer's machine the worst was the one with control characters
  and kills, at 207 to 214 MiB where it gave 135 to 138 here on the same
  commit, with 218 MiB counted against a memory limit. They are the
  process's own peak; a limit also counts what the kernel holds on the
  process's behalf, which one reviewer saw add about a fifth with real
  processes and another 2% without. And they are for cases someone
  thought of. The first three were each added after a reviewer found a
  kind of text that was held in full before any budget applied: many
  short arguments took the recorder to 463 MiB, and long cgroup names
  of processes to 911 MiB, and under the unit's limit it was killed.
  Run here in scopes with `MemoryMax=256M` and with `MemoryMax=384M`,
  no swap, the crowd cases all completed. The shipped unit allows
  384 MiB.
- Remembering the redaction of identical command lines. With the budget in
  place it would only save CPU in the benign case of many identical
  workers, which is already cheap.
