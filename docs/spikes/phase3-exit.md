# Phase 3 exit check: the same query locally, over ssh, and agentless

Run on 2026-12-21 in the development sandbox (x86_64, Ubuntu, cgroup
v1), at commit `main` after #25, with a real OpenSSH server on
127.0.0.1:2222 and two accounts reached by key:

- `withcore`: `tmcore` installed (in `/opt/tm/bin`, on its `PATH`), no
  recorder running for it, so `tmcore stdio` samples for the session;
- `bare`: nothing installed (`command -v tmcore` finds nothing).

The query is `crates/tm-client/examples/query.rs` (a live snapshot, or
`--at` for history), built with `cargo build --release --examples`.

| How | Command | Result |
|---|---|---|
| Local, through the recorder's socket | `query` (recorder: `tmcore run --interval 2`) | snapshot: 89 processes, mode system, 2 s window |
| Local history | `query --at <5 s ago>` | full snapshot from history, 90 processes |
| ssh, tmcore installed | `query --host withcore` | snapshot from `tmcore stdio`: 94 processes, mode user, 1 s window |
| ssh, nothing installed | `query --host bare` | tmcore not found, so the agentless probe: 95 processes, mode user, 1.48 s window |
| ssh, probe asked for | `query --host bare --agentless` | 95 processes, 1.45 s window |

Every answer names the same host and the same memory total
(16,868,483,072 bytes). Process counts differ by the sessions' own
processes (ssh, sh, od). The recorder and sshd were stopped after.

Not covered here: a remote recorder answering over ssh with its history
(the integration test `a_recorder_serves_its_socket_and_stdio_passes_sessions_to_it`
covers `stdio` passing a session to a recorder; over a real sshd the
remote account had no runtime directory), aarch64 hardware, and hosts
other than this one.
