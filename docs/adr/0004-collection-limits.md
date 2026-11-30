# 0004: Limits on what one sample may cost

Date: 2026-11-28, last changed 2026-11-30. Status: accepted. Adds to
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
   it may go to, and can be larger than the budget for that reason. If
   the command lines known do not fit, the longest are shortened until
   they do: whoever has the most to say gives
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
   limits), and the cgroup names of all processes together at most 8 MiB,
   which is 256 bytes for each of 32,768 processes; on container hosts
   they run to about 200. When they do not fit, the longest are left
   out, of names as long as each other those of the higher pids, and no
   more than it takes, so that while the crowd stands the same processes
   keep their names from one sample to the next. (When processes that
   had names exit, those left out get theirs as they are next read,
   which takes up to twelve samples.) A name cut short would be another
   cgroup's, so a name goes whole. To leave out the longest they must
   first be read, and a crowd of processes each in a cgroup with a name
   of kilobytes
   would be a gigabyte held for a moment, so a sample also reads at most
   8 MiB of processes' cgroup names. Past that a process shows the name
   it had or none, the snapshot says it is incomplete, and the process
   is among the first to be read at the next sample, as with command
   lines. A cgroup's children are listed only as far as there is room
   left for them, so one cgroup with a million children costs no more
   than the limit.
4. **A snapshot holds at most 32,768 processes and 20,000 cgroups** (two
   options of the sampler, which cannot be set above the 65,536 that the
   schema's types accept when read). Each costs a few hundred bytes however
   little it says, and whoever may start processes or make cgroups decides
   how many there are. Past the limit the processes with the lowest pids
   and the cgroups nearest the root are kept, and the collector's status
   says the list is incomplete. Ordinary machines have hundreds to a few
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
  says how to run it), three to five runs of each case on the dev
  workstation (release build, Rust 1.100, the code as merged in #3;
  what came after changed what becomes of a snapshot of 48 MiB or more
  and lets smaller ones share a record of up to 60 MiB where it was 48,
  and they were not run again) peaked at:

  | Case | Peak, MiB |
  |---|---|
  | 64 one-byte arguments each, everything new, a kill in every cgroup | 175 to 211 |
  | each process in a cgroup of its own with a 12 KB name, everything new | 159 to 188 |
  | 64 one-byte arguments each, nothing changing | 177 |
  | long command lines, nothing changing | 144 to 170 |
  | long command lines, everything new at every sample | 139 to 150 |
  | control characters, an OOM kill in every cgroup at every sample | 143 |
  | thousands of one-byte arguments, everything new | 127 to 140 |
  | 10,000 processes and 2,000 cgroups, everything new | 50 |
  | a made-up desktop: 600 processes, 150 cgroups | 8 to 9 |

  Run here in scopes with `MemoryMax=256M` and with `MemoryMax=384M`,
  no swap, the crowd cases all completed.

  These are one machine's figures for cases someone thought of, and
  both of those matter. Run to run they vary by tens of MiB with the
  allocator, also where the table shows one figure. Other machines gave
  more, and not for the same cases: on reviewers' machines, while
  processes' cgroup names still had 1 MiB between them and not 8,
  single cases reached 214 MiB, everything hostile at once 225 MiB, and
  a run of 1,700 samples that cycled through all of it 287 MiB, after
  which it stayed level. The room for 8 MiB of names added about 25 MiB
  here to the cases that use it, and is not in those figures. The first three
  cases in the table were each added after a reviewer found a kind of
  text that was held in full before any budget applied: many short
  arguments took the recorder to 463 MiB, and long cgroup names of
  processes to 911 MiB, and under the unit's limit it was killed. A
  reviewer then went through every place where something a local user
  controls becomes memory and found each bounded before it is held,
  with one exception that takes four million real tasks to reach (the
  list of pids is read whole before it is cut).

  The figures are the process's own peak. A memory limit also counts what
  the kernel holds on the process's behalf, mostly its record of the files
  under /proc and /sys that the recorder has looked at: with real processes
  a reviewer saw the count ride up to the limit, at 256 and at 384 MiB,
  while the recorder's own memory stayed between 60 and 176 MiB. That was
  with 1 MiB for names. With 8, the same reviewer saw the count reach 185
  to 194 MiB under limits of 256, 384 and 512 MiB with 14,000 real
  processes in cgroups with long names, and the recorder's own memory
  settle at 231 MiB over 600 samples of a made-up machine that cycled
  through everything hostile. With a record of snapshots holding 60 MiB
  where it held 48, a reviewer's recorder given snapshots of 50.8 MiB that
  were new at every sample peaked at 288 to 324 MiB (313 with SQLite), 50
  to 60 MiB more than before, when none of those snapshots was kept in
  full; nothing was killed under 384 or 512 MiB, and 288 MiB was the lowest
  limit it survived. The kernel gives the memory it holds back when the
  limit is reached, and in some thirty runs under a limit before that
  change nothing was killed.
  Someone watching the service's memory will see it at its limit on a
  crowded machine; that is not a leak. The shipped unit allows 512 MiB.
- Remembering the redaction of identical command lines. With the budget in
  place it would only save CPU in the benign case of many identical
  workers, which is already cheap.
