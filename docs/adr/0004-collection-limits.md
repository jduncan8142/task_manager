# 0004: Limits on what one sample may cost

Date: 2026-11-28. Status: accepted. Adds to
[0002](0002-collection.md); replaces what its items 7 and 10 say about
command-line length and about OOM kills seen first in a child.

## Context

Once the core records history (ADR [0003](0003-history.md)) it runs for
days and keeps a minute of snapshots in memory. The third review round of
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
   what a long command line costs, and both stop at the budget. A process
   whose command line could not be read keeps the one last read for it, or
   shows an ellipsis if there is none, and is first in line at the next
   sample, so that processes which force a re-read every time cannot
   starve the rest. If the command lines known do not fit a snapshot, the
   longest are shortened until they do: whoever has the most to say gives
   way first. The same holds for what is remembered between samples.
   Either way the `proc` collector's status says the list is incomplete. A
   machine's command lines normally total well under 100 KB, and only a
   twelfth are re-read per sample, so none of this happens in ordinary
   use. Worst case, redaction then costs about half a second per sample.
3. **Cgroup names are bounded too**, because whoever may make cgroups
   chooses them: the cgroup list of a snapshot holds at most 4 MiB of
   paths (the walk stops there and says so, as it does at its other
   limits), and the cgroup names of all processes together at most 1 MiB
   (the longest are left out first; a name cut short would be another
   cgroup's).
4. **OOM kills are settled from the leaves up.** What is known to have
   happened below a cgroup (its children's kills, and what they in turn
   know) is passed to its parent, and a cgroup owes its parent's view only
   until the next reading. A kill seen first in a grandchild is therefore
   not reported again on a surviving ancestor, a counter that never catches
   up (non-hierarchical counters) does not swallow a later kill, and a
   cgroup whose children could not be listed marks the tree incomplete, so
   that those children are not taken for new when they reappear.
5. **A token in the place of a user is a secret.** In a URL or after `-u`,
   when the password is empty or a placeholder (`x`, `x-oauth-basic`), the
   user part is masked instead; `-u :token` masks the token.

## Not done

- A ceiling on the number of processes or cgroups in a snapshot. Each
  costs a few hundred bytes besides its text, so a machine with tens of
  thousands of them makes snapshots of several megabytes, and the recorder
  holds one at a time plus a summary of about the same size. A user who
  can start that many processes can cost the recorder tens of megabytes;
  the shipped unit caps it at 256 MB.
- Remembering the redaction of identical command lines. With the budget in
  place it would only save CPU in the benign case of many identical
  workers, which is already cheap.
