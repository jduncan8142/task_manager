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
   binary (`query --at`, `events`, `history`) with the address-space
   limit of 1 GiB passed in an environment variable that `tmcore` applies
   to itself at start (no code runs between fork and exec, which the
   workspace's ban on `unsafe` would not allow), kills it after 60
   seconds, and passes its standard output on as the result while it is
   written, checking that it ends as one whole JSON value. This is D4 as
   decided on 2026-12-19.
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
  than holding the text.
- A failed reader that had begun its answer ends the session.
  `history.events` cannot say that its answer was cut short.
- Errors from the reader are told apart by their wording (nothing
  recorded, no such directory: `-32002`), which ties the protocol's
  codes to the command line's messages.
- `history.at` is answered to the second, as `query --at @<seconds>` is.
- No test yet of a reader killed for its time or its memory.
- Not yet: the socket, the peer check, `stdio` passing a session on to a
  running recorder, a bound on the number of connections, and write
  timeouts for a client that does not read. Those come with the socket.
