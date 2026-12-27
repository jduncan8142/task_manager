# 0017: `tm-mcp`, for AI clients

Date: 2026-12-27. Status: accepted (an add-on of its own, stdio first,
read-only, fields and not prose, text capped and escaped, are the plan's,
PLAN.md A3 and section 8; the rest is the author's). Builds on
[0010](0010-client.md), [0013](0013-tm-command-line.md) and
[0016](0016-analysis.md).

## Decisions

1. **The official Rust SDK, `rmcp` 3**, without its default features: no
   HTTP and no `chrono` (since [0019](0019-mcp-over-http.md) with its HTTP). It follows the protocol's revisions, which still
   come every few months, and serves clients of older ones. It brings
   tokio, which only `tm-mcp` is built with.
2. **It reaches only the hosts that the user named**: this machine and
   tm's own list, or those given with `--host`, and nothing else a call
   asks for. Not those of `~/.ssh/config` either. What a model asks for
   may come from text it has read, and a host name is a way out: `ssh`
   to a name of somebody else's choosing tells them something.
3. **Text of a host's has a type of its own** (`HostText`), which only
   what cuts and escapes can make. The plain text in an answer is this
   program's own words, and those of `tm-analyze`, which hold none of a
   host's (ADR 0016). Invisible and control characters are
   escaped, and lengths are capped: 100 characters for a name, 300 for a
   path or a command line, 4,000 for the command line of the one process
   asked about. The type's description, which clients are given with each
   tool, says that it is data; so do the server's instructions.
4. **Eight tools**, each for one host: `list_hosts`, `overview`,
   `why_slow`, `top_processes`, `process`, `top_cgroups`, `history`,
   `events`. PLAN.md's seven, and the list of hosts. Each has a schema of
   its answer, made from the types it is made of, and is marked read-only.
5. **Answers have types of their own, not the protocol's.** A model reads
   every character: a whole snapshot is megabytes. Names of fields carry
   their unit, CPU is a share of the machine with the CPUs' worth beside
   it, as everywhere, and times are written out with their offset, since
   a model that has to work out 1,798,376,700,000 gets it wrong. They
   have their milliseconds, and history is now asked for the exact time:
   cut to the second, a time led to the snapshot before. What a summary
   does not know is left out.
6. **Every list has an end**: 50 processes or cgroups, 121 points, 100
   events. How many matched is said beside those listed.
7. **Times are read as `tm` reads them**: "14:05" is the last time it was
   that on the server's clock. `list_hosts` tells the time and the zone.
8. **Secrets are always masked**; there is no `--no-redact`. What masking
   can be set to, for each way out, comes with the configurable patterns.
   (Since [0018](0018-masking.md) the user's file sets it, `plain`
   included. A call still cannot.)
9. **A session for each call**, as `tm` has for each command. Four are
   open at once at most, two of them with one host, so that one host
   that hangs does not hold up the others (two can, for that minute). At
   most 32 calls run or wait. Each has a
   minute, waiting included, and ends if the client cancels it.
10. **An error is an answer in words**, not one of the protocol, so that
    the model can read what was wrong and ask again. Why a host could not
    be asked may be in words of the host's, so it stands in quotes that
    it cannot leave.

## Consequences

- Escaping keeps text from hiding or looking like something else. It does
  not keep a model from doing what a process name tells it to. That
  nothing here can change a host, or reach one that was not named, bounds
  what comes of it; what the client's other tools can do, it does not.
- What is asked goes to the AI's maker, if the model is theirs: process
  names, command lines and host names leave the machine, by the client.
- Without a recorder on this machine each call starts a tmcore, and takes
  a second or two; a host over ssh takes a handshake each time.
- A host can make a call cost a few hundred megabytes for a moment, with
  the largest answer that `tm-client` takes. Notices that nobody
  subscribed to are no longer read, in any front end: a few of those cost
  a gigabyte.
- An escape looks the same as text that has a backslash in it. Backslashes
  stay as they are, since paths of cgroups have them.
- A client that leaves while a host is asked waits for a few seconds.
- The descriptions and schemas of the tools take about 30 KB, which some
  clients put before the model in each conversation.
