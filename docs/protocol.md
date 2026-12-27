# The tmcore protocol

Version 0 (unstable, like schema version 0). The types are in
`tm-schema` (`protocol.rs`); `tmcore schema --protocol` prints their JSON
Schema. Decisions behind it: [ADR 0008](adr/0008-protocol.md).

## Transport

JSON-RPC 2.0, one message per line (newline-delimited JSON), UTF-8. The
same on every transport:

- The recorder's Unix socket: `$RUNTIME_DIRECTORY/tmcore.sock`, else
  `$XDG_RUNTIME_DIR/tm/tmcore.sock`, in a directory only its user may
  enter, mode 0600. Only the recorder's own user and root are served.
  At most 16 clients at once; one more is sent error `-32004` and
  closed. A client that does not read what it is sent for 10 seconds
  loses its session. ([ADR 0009](adr/0009-socket.md))
- `tmcore stdio`: standard input and output. Over ssh this is
  `ssh host tmcore stdio`. If a recorder serves
  `$XDG_RUNTIME_DIR/tm/tmcore.sock`, the session is passed on to it,
  with its history; `stdio` says `hello` to it first, and does not pass
  the session on to a recorder that is full, or that does not mask
  command lines (`features.redacted`) when `stdio` does. Otherwise `stdio` samples in its
  own process for as long as the session lasts and answers history
  questions from the history directory if there is one; its first
  snapshot comes a second after it starts, and `hello` waits up to three
  seconds for it.

A request line is at most 64 KiB, newline included; a longer one is
answered with error `-32003` and the session is ended. Responses and
notifications have no such limit: a snapshot can be tens of megabytes.
A client bounds what it reads itself (`tm-schema` bounds every list).

Requests with an `id` are answered in the order they arrive. Requests
without one (notifications) are not answered; of them, only `subscribe`
and `unsubscribe` are acted on. Batches are not supported.
Notifications from the server can come between responses, never inside
one.

## Handshake

`hello` must come first; anything else before it is answered with
`-32000`.

```json
{"jsonrpc":"2.0","id":1,"method":"hello","params":{"versions":[0],"client":"tm"}}
```

The answer (`Hello`) names the protocol version chosen, the server and
its version, the schema version, the mode (`user` or `system`), the
features offered (`live`, `subscribe`, `history`, `actions`), the
configured intervals, the limits (`max_request_bytes`, `max_wait_ms`),
and the collectors' capabilities from the newest snapshot (absent in the
first seconds). A client hides what is not offered. With no version in
common the answer is `-32001`.

## Methods

| Method | Params | Result |
|---|---|---|
| `hello` | `{versions, client?}` | `Hello` |
| `live.host` | `{after?, wait_ms?}` | `{samples: [{number, sample}], missed}` |
| `live.snapshot` | `{after?, wait_ms?}` | `{number, snapshot}` or `null` |
| `subscribe` | `{host?, snapshots?}` | `{host, snapshots}` |
| `unsubscribe` | | `true` |
| `history.at` | `{at_ms}` | a `HistoryPoint` (snapshot or rollup) |
| `history.events` | `{since_ms?, until_ms?}` | a list of `Event`s |
| `history.series` | `{since_ms?, until_ms?, points?}` | a `Series`: the host's figures over a period |
| `history.info` | | what the history holds (as `tmcore history`) |

Live items are numbered in the order the server made them. `after` asks
for what came after a number (0 for all that is kept: up to 300 host
samples, five minutes at the default second, and the three newest
snapshots); `wait_ms` waits that long, at
most `max_wait_ms` (60 s), for something newer if there is nothing yet.
`missed` counts items after `after` that are no longer kept.
`live.snapshot` answers with the newest snapshot after `after`.

`subscribe` sends, from then on, a `live.host` and/or `live.snapshot`
notification for each new item:

```json
{"jsonrpc":"2.0","method":"live.host","params":{"number":42,"missed":0,"sample":{...}}}
```

A second `subscribe` replaces the first; `unsubscribe` ends it. No
notification of a new subscription comes before the answer to
`subscribe`, and none of an ended one after the answer.

A question about a time (`history.at`) is answered to the millisecond, and
one about a period to the second. They are answered by a reader process
of their own (the server's own binary, which limits itself to 1 GiB of
address space and 60 seconds, given no environment), whose output is
passed on as the result; at most two run at once for
all clients, and a third question is answered `-32004`. A history the server has none
of is `-32002`, and so is a time nothing was recorded around. Answers
from history carry the redaction the recorder applied when it recorded
them. If the reader fails partway through its answer, the session is
ended, since the line cannot be mended. `history.events` answers with at
most 262,144 events, those recorded first, and does not say
when its answer was cut short or left out damaged records (the
command line does, on standard error).

`history.series` is for a timeline. It merges the one-minute summaries
of the period into at most `points` (512 if absent, and brought within
2 and 2,048), each covering `step_ms`, a whole number of minutes. A step
with nothing recorded has no point. Newer minutes than the last one
written are not in it: `live.host` has the last five. `damaged_records`
counts what was left out.

## Errors

| Code | Meaning |
|---|---|
| -32700 | Not JSON |
| -32600 | Not a JSON-RPC 2.0 request |
| -32601 | No such method |
| -32602 | Params of the wrong shape |
| -32000 | `hello` first |
| -32001 | No protocol version in common |
| -32002 | No history, or nothing recorded at that time |
| -32003 | Request line too long (the session ends) |
| -32004 | The server could not answer: a reader that failed, two readers already running, or (on connecting, with a null id) too many clients |

## Trust

Every string in an answer comes from the monitored host and is
untrusted (see `tm-schema`'s documentation): a client escapes it before
display and never treats it as instructions. A client reading from
another host bounds sizes itself and treats the hostname as a claim.
