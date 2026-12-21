# 0010: `tm-client`

Date: 2026-12-21. Status: accepted (a client library that reaches the
local socket or `ssh host tmcore stdio` through the system's `ssh`, with
hosts from `~/.ssh/config`, is the plan's, PLAN.md C/A0 and section 5;
the limits and checks are the author's). Builds on
[0008](0008-protocol.md) and [0009](0009-socket.md).

## Decisions

1. **One crate, `tm-client`, for every front end.** `Client::connect`
   takes a `Target`: the recorder's socket
   (`$XDG_RUNTIME_DIR/tm/tmcore.sock`, where `tmcore stdio` looks) or a
   host for `ssh`. It says `hello` and refuses a server that chose a
   protocol version not offered or writes another schema version.
   Typed calls for every method of version 0, and `next_notice` for
   subscriptions; a notice of an unknown kind is passed over.
2. **ssh is the system's.** A host is reached with
   `ssh -T -o BatchMode=yes -e none -- HOST tmcore stdio`: no terminal,
   no prompts (keys and agents only), no escape character, and the host
   after `--` so that it cannot be read as an option. A host name that
   starts with `-` or holds spaces or control characters is refused
   before ssh runs. The user's ssh configuration (keys, jump hosts,
   control masters) applies as it does to any ssh.
3. **What comes back is not trusted.** A line is read up to 128 MiB and
   no further (a snapshot of a crowded machine is tens of megabytes; one
   read is held about three times over while it is decoded). The lists
   are bounded as `tm-schema` reads them. Each snapshot, host sample,
   history point and event is then checked against the limits a writer
   applies (`tm_schema::limits`, each with the ellipsis that marks a
   cut) and against the schema version. Control characters are passed
   on, as they are in snapshots of this machine: a front end escapes
   them when it shows them.
4. **A local socket of another user is refused**, as `tmcore stdio`
   refuses one (ADR 0009), by `SO_PEERCRED`: only this user's recorder
   or root's is told what is asked.
5. **Hosts from `~/.ssh/config`:** each pattern of a `Host` line that
   names one host (no `*`, `?`, `!`), in order. `Include` is not
   followed; ssh works out the rest of a host when it connects. A list
   of the project's own comes with the front ends' configuration
   (phase 4).

## Consequences

- No reconnecting and no fan-out to many hosts yet: one `Client` is one
  session. Both are the front ends' (phase 4), over many clients.
- `examples/query.rs` prints a snapshot from the local recorder, from a
  host (`--host`), or from history (`--at`): the query of phase 3's exit
  criterion until `tm` exists.
- A host with nothing installed is reached by the agentless probe, next.
- A server that sends a line of 128 MiB costs the client that much and
  its decoding; a front end that watches many hosts may want a lower
  cap.
