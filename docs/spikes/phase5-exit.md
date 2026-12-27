# Phase 5 exit check: "why was it slow at 14:05?"

Run on 2026-12-27 in the development sandbox (x86_64, 4 CPUs, Ubuntu
24.04), with release builds of main after #36. A recorder ran for four
minutes (`tmcore run --write-every 10`). From 14:33:53 to 14:35:33 sixteen
loops, `sh -c 'while :; do :; done' tm-exit-load --api-key=hunter2`, kept
the four CPUs busy. The question was asked after it, about 14:34.

From the command line, `tm why --at 14:34` (two of the three processes it
names are left out here):

```text
Busy  14:33:59
Tasks waited for a CPU 38.6% of the last ten seconds
  CPU pressure 38.6% (limit 20.0%), CPU 100.0% (limit 85.0%)
  From 14:33:00 to 14:36:00 at least
  Used by
    99.1% (4.0)   /
    7.0%            15802 (started 14:33:52) sh -c while :; do :; done tm-exit-load --api-key=***
Not seen: cgroups
```

From an MCP client (the Python SDK, `mcp` 2.4.1, which started `tm-mcp`
over stdio), `why_slow` with `{"at": "14:34"}`: the same finding, with the
same evidence in fields.

| | `tm why` | `why_slow` |
|---|---|---|
| Status | Busy | `busy` |
| What was short | waited for a CPU 38.6% | `kind: cpu`, the same words |
| Evidence | pressure 38.6% (limit 20%), CPU 100% (limit 85%) | `cpu_pressure` 0.3859 (0.2), `cpu_use` 1.0 (0.85) |
| How long | 14:33:00 to 14:36:00 at least | the same, `maybe_longer_after` |
| What used it | the loops, 15802 first | the same three, in the same order |
| The key in the command line | `***` | `***` |

The period is told in whole minutes, from the summaries: the load began 53
seconds into the first and ended 33 seconds into the last. This machine
has cgroup v2 only beside v1, at `/sys/fs/cgroup/unified`, where tmcore
does not read it, and both answers say so ("Not seen: cgroups"). The `/`
under "Used by" is the cgroup that the processes themselves name, and its
figure is their sum.

Asked about 14:33:33, twenty seconds before the load, `tm why` answers from
14:33:59, "the nearest to 14:33:33 that shows what was wrong".

`crates/tmcore/tests/mcp.rs` and `tests/tm.rs` hold the same for a shortage
of storage, on another host over (a stand-in for) ssh.

Not covered: a language model putting the question into a call and the
answer into words. The sandbox has a client and no model. Nor a cloud
client over HTTP ([T7](T7-mcp-http.md)).
