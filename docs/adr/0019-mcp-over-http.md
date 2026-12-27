# 0019: `tm-mcp` over HTTP

Date: 2026-12-27. Status: accepted (off by default, loopback, mandatory
authentication, checks of Host and Origin, a rate limit, a log of calls,
and a setting of its own to turn masking off are the plan's, PLAN.md
section 8; the rest is the author's). Builds on
[0017](0017-mcp-server.md) and [0018](0018-masking.md). What clients take
is in [T7](../spikes/T7-mcp-http.md).

## Decisions

1. **An option of `tm-mcp`, `--http PORT`.** Without it nothing listens.
   The address is 127.0.0.1 and cannot be set.
2. **A bearer token, always**: from this machine too, where any user can
   reach the port. It is in a file that the user makes
   (`~/.config/tm/mcp-token` or `--token-file`), of 32 characters or more,
   and `tm-mcp` does not start if others may read the file. Not on the
   command line or in the environment, which `ps` and children see. No
   OAuth: see T7.
3. **The token is looked for first**, before the path, the method or the
   body, so that who has none learns only that one is needed.
4. **TLS and the way in from outside are a proxy's or a tunnel's.** The
   user sets it up on purpose, and names it with `--public-name`: a request
   for any other host is refused.
5. **No web page is a client**: a request with an `Origin` is refused, with
   the token or without.
6. **No sessions.** Each request stands alone, in the protocol's newest
   revision and in the older ones that it is served in, on a connection of
   its own, and is answered with one JSON object. A client that hangs up
   cancels its call. The notice that the older revisions cancel with is
   passed over: it names a request by a number that other clients use too.
   Such a call ends after its minute.
7. **Limits**: 64 connections, for two minutes each at most; 15 seconds to
   send the headers, and 15 more for the body, of 16 KiB; and of requests
   with the token, 60 at once and 2 a second after that. They are for all
   clients together, and so are the limits on calls that ADR 0017 has.
8. **Each call is said on standard error**, for the journal: the tool, what
   was asked (escaped, 300 characters at most), how it ended and how long
   it took. The first request refused for each reason is said too, and the
   number of others once a minute, so that they cannot fill the log.
9. **`output mcp-http`** in the masking file is for this mode alone;
   `output mcp plain` does not reach it. If it is `plain`, that is said at
   each start.
10. **`hyper` serves it**, which `rmcp`'s HTTP part is made to work with,
    and no web framework. That part and `hyper` bring 16 more packages into
    `tm-mcp`, and into nothing else.

## Threat model

Who could do what, reviewed for PLAN.md's T7:

| Who | Could | What stands against it | What is left |
|---|---|---|---|
| Anyone on the internet, through the proxy | try tokens, flood | 128 bits, if made as the README says (32 characters are required); answered before the body is read; connection and time limits. Guesses are not slowed down | can use up the 64 connections: no service for the user meanwhile. An allow-list in the proxy helps |
| Another user of this machine | reach the port | the same token | the same; and take the port first, while `tm-mcp` is not running, or the same port of `::1` at any time, and be sent the token by a client that is told `localhost`: give it `127.0.0.1` |
| A web page in the user's browser | send requests to 127.0.0.1, or by DNS rebinding | no token; Host and Origin are checked | nothing known |
| Who runs the proxy or tunnel | read and change all that passes, the token included | nothing: it ends the TLS | trust in it is the user's choice |
| Who gets the token | ask what the user can ask: processes, command lines, history of every host in tm's list, and nothing else | read-only; hosts only from the list or `--host`; masking; the log | until the token is changed (a new file, and a restart) |
| A process on a watched host | put instructions to the model in its name | ADR 0017: fields, escaped and cut | the model may still follow them, with whatever other tools it has |
| The AI's maker | keep what it is told | masking, `output mcp-http hidden`, `--host` | process and host names do leave |

## Consequences

- It is one user's server. There is one token, and no telling apart who
  uses it.
- A token that leaks shows no more than the client could see, but that is
  much: `--host` narrows it.
- The calls of a cloud model start `ssh` from the user's own account, so
  its keys have to work without a password being typed.
- The log holds what was asked, which can name processes and hosts.
