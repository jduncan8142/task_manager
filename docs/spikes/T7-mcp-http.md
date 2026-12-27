# T7: MCP over HTTP for cloud AI clients

2026-12-27. The question: what sign-in do the clients require, and how is
the server exposed safely?

## What the clients take

From their documentation, read on the day:

| Client | A fixed bearer token | OAuth | None |
|---|---|---|---|
| Claude Code, over HTTP | yes, `--header "Authorization: Bearer ..."` ([docs](https://code.claude.com/docs/en/mcp.md)) | yes | yes |
| Claude's custom connectors (web, desktop, mobile) | yes, as "API key" or a request header, on all plans according to the [page for users](https://claude.com/docs/connectors/custom/remote-mcp.md); a beta for some organizations according to the [page for developers](https://claude.com/docs/connectors/building/authentication.md) | yes | yes |
| ChatGPT | not mentioned | yes | yes ([docs](https://developers.openai.com/api/docs/guides/developer-mode.md)) |

Claude's connectors call from Anthropic's servers, so the address has to be
reachable from the internet, with TLS, on port 443. They come from
`160.79.104.0/21`, which a proxy can allow and nothing else. ChatGPT also
offers a tunnel of its own.

The protocol's current revision (2026-07-28) has no sessions: a request
stands alone. It requires the check of `Origin`, and recommends to bind to
127.0.0.1 and to authenticate every connection
([transport](https://modelcontextprotocol.io/specification/draft/basic/transports/streamable-http.md)).

## The answer

A bearer token, on 127.0.0.1, behind a proxy or tunnel of the user's
choosing that has the TLS: [ADR 0019](../adr/0019-mcp-over-http.md). It
covers Claude. OAuth would mean an authorization server with a page to
sign in on, for one user; a proxy that does OAuth can stand in front for
ChatGPT.

## What was tried

`tm-mcp --http` with Claude Code of the sandbox (`claude mcp add
--transport http ... --header ...`, then `claude mcp list`: connected), with
`curl`, and with the requests of `crates/tm-mcp/tests/http.rs`.

**Not tried: a cloud client.** The plan asks for one. It takes a public
name, a tunnel and somebody's account, which the sandbox has none of. Until
that has been done, that claude.ai works with it rests on its
documentation.
