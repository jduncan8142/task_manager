# 0008: The protocol and `tmcore stdio`

Date: 2026-12-21. Status: accepted (JSON-RPC over newline-delimited
JSON, a capability handshake, subscribe, and the same protocol on the
socket and over ssh are the plan's, PLAN.md sections 3 and 4, C5; the
methods, numbers and the reader process's form are the author's).
Builds on [0005](0005-hardening.md), item 4, and
[0006](0006-tiers-and-ring.md).

## Decisions

1. **JSON-RPC 2.0, a message a line**, specified in
   [docs/protocol.md](../protocol.md), with its parameter and result
   types in `tm-schema` and their JSON Schema from
   `tmcore schema --protocol`. Version 0, unstable.
2. **`hello` first**, answered with the server, its features, intervals,
   limits and the collectors' capabilities. `actions` is reserved and
   false.
3. **Live answers from the ring, by number.** `live.host` and
   `live.snapshot` take `after` and `wait_ms` (long polling, at most 60
   s); `subscribe` pushes each new item as a notification. Each
   connection has one thread for its requests and one for its
   notifications; neither holds the ring's lock while it writes.
4. **History answered by a reader process.** The server runs its own
   binary (`/proc/self/exe`, so the same version after an upgrade) as
   `tmcore --as-reader query --at …` (or `events`, `history`), with the
   state directory it worked out and no environment. A reader limits
   itself, since no code may run between fork and exec under the
   workspace's ban on `unsafe`: 1 GiB of address space (the soft limit,
   within the hard one) and 60 seconds, after which it ends itself; it
   exits with status 4 when there is nothing to answer with. The server
   also kills it if its answer has not ended 65 seconds after it began,
   killing only before it waits for it, so never a pid gone to another
   process. Its standard output is passed on as the result while it is
   written, checked to be one whole JSON value without a line break
   inside. This is D4 as decided on 2026-12-19.
5. **`tmcore stdio`** is `tmcore run` without recording, serving
   standard input and output, ending when its input does. Its sampling
   options are `run`'s. A subcommand, as every other mode of `tmcore`
   is, where the plan and ADR 0001 wrote `tmcore --stdio`; the plan and
   README now say `tmcore stdio`.

## Consequences

- A request line is bounded (64 KiB); answers are not, since snapshots
  can be tens of megabytes.
- A snapshot is serialized once for each client that asks for it or
  subscribes; it is not kept as text. With few clients that costs less
  than holding the text. (Changed by [0009](0009-socket.md): the newest
  is serialized once and shared.)
- A failed reader that had begun its answer ends the session.
  `history.events` cannot say that its answer was cut short.
- `history.at` is answered to the millisecond, as `query --at
  @<seconds>.<fraction>` is (to the second until
  [0017](0017-mcp-server.md)).
- No test yet of a reader killed for its time or its memory.
- A failed answer marks the connection broken: nothing more is written
  to it, not even notices.
- The 60 seconds of a reader include time spent waiting on a slow
  client, so a large answer over a slow link can be cut off.
- `features.history` is decided when `stdio` starts.
- A notice to a client that does not read holds that connection's
  subscription, and so its `subscribe` and `unsubscribe`, until the
  write goes through or fails. With `stdio` the process still ends when
  its input does.
- Over ssh, each session is a process of its own with its own sampler:
  someone holding a key can start as many as sshd allows. (Changed by
  [0009](0009-socket.md): with a recorder running, a session is passed
  on to it, and costs a relay process.)
- Before the socket (security review of this change; done in
  [0009](0009-socket.md), filtering by serving the recorder's own user
  and root alone): a bound on
  connections and on reader processes at once; write timeouts, and a
  subscriber that falls behind skipping to the newest; a snapshot
  serialized once for every client that asks for it; filtering by the
  peer's credentials, for live answers and in the reader (whose output
  is passed on unread); and error messages and `history.info`'s `dir`
  not showing the service's paths to other users.
