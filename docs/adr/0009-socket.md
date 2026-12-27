# 0009: The recorder's socket

Date: 2026-12-21. Status: accepted (a socket in `$XDG_RUNTIME_DIR`,
mode 0600, with peer credentials checked, and `stdio` passing a session
on to the recorder, are the plan's, PLAN.md sections 3, 4 and 8; the
`tm` subdirectory, `$RUNTIME_DIRECTORY` first, the lock, the limits and
the rule for who is served are the author's). Builds on
[0008](0008-protocol.md).

## Decisions

1. **Where.** `$RUNTIME_DIRECTORY/tmcore.sock` (the first entry, as
   systemd sets it for a unit with `RuntimeDirectory=`), else
   `$XDG_RUNTIME_DIR/tm/tmcore.sock`. The user unit sets
   `RuntimeDirectory=tm` and `RuntimeDirectoryMode=0700`, so both name
   the same file. With neither set, the recorder records without a
   socket and says so; `tmcore run --no-socket` asks for that. A client
   (`tmcore stdio`) looks only in `$XDG_RUNTIME_DIR/tm`: the unit's
   variable is not to send a session started elsewhere, or by an ssh
   client that may set it, to another socket.
2. **Who may connect.** The directory must be a directory (not a link)
   of the recorder's user that nobody else may enter; the recorder makes
   it if it is missing and refuses to serve otherwise. The socket is
   0600. Each client's `SO_PEERCRED` is checked as well: only the
   recorder's own user, or root, is served; anyone else is closed on
   without an answer. That stands in for the per-caller filtering that
   ADR 0008 listed before the socket: no other user is answered, so
   nothing needs filtering yet, and error messages and
   `history.info`'s `dir` reach no one who could not read them anyway.
   A system-mode recorder, running as a service user, serves that user
   and root until answers are filtered per caller (PLAN.md section 8,
   phase 6). The maintainer may yet prefer filtering to this; it is the
   simpler of the two and can be widened later.
3. **One recorder a socket.** The recorder holding `tmcore.lock`
   (`flock`) beside the socket owns the path, for as long as it runs: a
   second one says so and records without a socket (its history lock
   refuses it first when both share a history directory). The holder
   replaces a socket it finds there as stale. Anything other than a
   socket at the path is left alone and refused. The socket is bound
   under a name of its own, made 0600 and renamed into place, so it
   appears listening with its mode set; it is removed when the recorder
   ends.
4. **Limits.** At most 16 clients at once, each with its two threads
   (ADR 0008, decision 3); the 17th is told `-32004` "too many clients
   at once" and closed. At most two reader processes at once across all
   clients; a third history question is answered `-32004`, "ask
   again". A write to a client that does not read for 10 seconds fails,
   which ends that client's session: what was written of the message
   marks the connection broken, and the socket is shut down so that its
   requests are not waited for either. A snapshot is serialized once and the
   text shared by every client answered or notified with it.
5. **`stdio` passes the session on.** `tmcore stdio` checks the
   directory as the recorder does, connects, and says `hello` itself.
   If the recorder answers, and masks command lines when `stdio` would
   (`features.redacted`, new in the handshake; a forced `tmcore stdio`
   cannot turn masking off, PLAN.md section 8), it copies standard input
   to the socket and the socket to standard output until the recorder
   ends the session, and its own sampling options do not apply. The
   client's own `hello` is answered in turn. A socket served by another
   user (other than root) is an error, not a fallback, so the mistake is
   seen. If nothing answers, the recorder is full, or it does not mask,
   `stdio` samples in its own process as before (ADR 0008, decision 5).

## Consequences

- Over ssh, an installed recorder answers with its history and its
  intervals, and a session costs a relay process, not a sampler.
- A client that connects and sends nothing holds one of the 16 places
  until it goes. Only the recorder's own user and root can connect, and
  either can stop the recorder outright, so no timeout is set before
  `hello`.
- A notice blocked on a slow client is let go after 10 seconds, so a
  subscriber that stops reading loses its session, not the recorder's
  memory. One that reads slowly but within that skips to the newest
  items, with `missed` saying how many (ADR 0008).
- A client that reads a few bytes every few seconds is not let go by
  the write timeout, which is for each write: one that takes part of a
  message is waited for once more. A history answer to it is still ended
  by the reader's 65 seconds (ADR 0008), which frees its reader place,
  unless it also subscribed: the answer then waits for a notice that is
  being written, and the place was seen held for up to 200 seconds.
- `connect` to a recorder whose queue of connections is full (one that
  is stopped, say) waits without a limit; only the recorder's own user
  or root can bring that about.
- Answers from history carry the masking the recorder recorded with,
  as before: `features.redacted` speaks for live answers.
- Not tested: a client of another user being refused (it needs a second
  user). The write timeout and the cap of two readers are, since
  2026-12-27.
