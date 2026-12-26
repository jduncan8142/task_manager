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
   subscriptions; a notice of an unknown kind is passed over. At most 4
   notices are kept unread (the oldest go, and are counted); a session
   whose server breaks the protocol or the limits below is ended.
2. **ssh is the system's.** A host is reached with
   `ssh -T -a -x -e none -o BatchMode=yes -o ClearAllForwardings=yes
   -o PermitLocalCommand=no -o ConnectTimeout=15
   -o ServerAliveInterval=15 -o ServerAliveCountMax=3 -- HOST tmcore stdio`:
   no terminal, no prompts (keys and agents only), no escape
   character, no agent, X11 or port forwarded to a host that is not
   trusted whatever the user's config says, no local command, a limit
   on connecting and a check that the other end is there. The host
   comes after `--`, and only letters, digits and `. _ - @ : % [ ]` are
   taken, not `-` first: ssh puts the name into commands that a shell
   runs (`ProxyCommand`, `Match exec`). The rest of the user's ssh
   configuration (keys, jump hosts, control masters) applies. What ssh
   writes on its standard error is kept (its last 4 KiB) and given, cut
   and escaped, in the error when the session ends, not written to the
   terminal.
3. **What comes back is not trusted.** A line is read up to 128 MiB and
   no further (a snapshot of a crowded machine is tens of megabytes; one
   read is held about three times over while it is decoded). The lists
   are bounded as `tm-schema` reads them. Each snapshot, host sample,
   history point and event is then checked against the limits a writer
   applies (`tm_schema::limits`, each with the ellipsis that marks a
   cut) and against the schema version. Control characters are passed
   on, as they are in snapshots of this machine: a front end escapes
   them when it shows them. The server's own words in an error are cut
   to 300 characters and escaped. A message's `id` is read as a number,
   string or null and nothing larger; `history.info` is passed on as
   the text it came as.
4. **A local socket of another user is refused**, as `tmcore stdio`
   refuses one (ADR 0009), by `SO_PEERCRED`: only this user's recorder
   or root's is told what is asked.
5. **Hosts from `~/.ssh/config`:** each pattern of a `Host` line that
   names one host (no `*`, `?`, `!`), in order. `Include` is not
   followed; ssh works out the rest of a host when it connects. A list
   of the project's own comes with the front ends' configuration
   (phase 4).

## Consequences

- No reconnecting and no fan-out to many hosts here: one `Client` is one
  session. Both are over many clients: [0013](0013-tm-command-line.md)
  and, for reconnecting, [0015](0015-live-view.md).
- No timeout on a read: over ssh, `ServerAliveInterval` ends a session
  whose other end has gone; a server that is there and does not answer
  holds the call. On the local socket the server is this user's own.
- `tm-schema` reads an event through a map, so an event with a large
  unknown field costs a client more than its bytes (tens of times, in
  the worst case, of what fits in a line). To mend there.
- `examples/query.rs` prints a snapshot from the local recorder, from a
  host (`--host`), or from history (`--at`): the query of phase 3's exit
  criterion until `tm` exists.
- A host with nothing installed is reached by the agentless probe
  ([0011](0011-agentless-probe.md)).
- A server that sends a line of 128 MiB costs the client up to twice
  that while it is read, and its decoding; a front end that watches many
  hosts may want a lower cap. How many events `history.events` answers
  with is bounded by the line alone.
