# Architecture decision records

One file per decision or batch of related decisions, numbered in order.
Records are not edited after the fact: a later record supersedes an earlier
one and says so.

Each record states the context, the decision, and what follows from it.

| # | Title | Status |
|---|---|---|
| [0001](0001-initial-decisions.md) | Initial design decisions | Accepted |
| [0002](0002-collection.md) | How the core collects | Accepted; items 7 and 10 amended by 0004; item 6 amended by 0006 |
| [0003](0003-history.md) | How history is kept | Accepted; segment files (T1, decided 2026-12-05); how often history is written is adjustable; the size of the events' share (item 7) is the author's choice; what a failed write does amended by 0005 |
| [0004](0004-collection-limits.md) | Limits on what one sample may cost | Accepted |
| [0005](0005-hardening.md) | Hardening before the socket | Accepted (2026-12-19) |
| [0006](0006-tiers-and-ring.md) | Sampling tiers and the live ring | Accepted (2026-12-21) |
| [0007](0007-footprint-budget.md) | The recorder's CPU budget | Accepted in part (2026-12-21; decision 3 awaits the maintainer) |
| [0008](0008-protocol.md) | The protocol and `tmcore stdio` | Accepted (2026-12-21) |
| [0009](0009-socket.md) | The recorder's socket | Accepted (2026-12-21) |
| [0010](0010-client.md) | `tm-client` | Accepted (2026-12-21); fan-out and the project's own host list added by 0013 |
| [0011](0011-agentless-probe.md) | The agentless probe | Accepted (2026-12-21) |
| [0012](0012-builds.md) | Builds for musl and aarch64 | Accepted (2026-12-21) |
| [0013](0013-tm-command-line.md) | `tm`, the command line | Accepted (2026-12-26) |
| [0014](0014-history-series.md) | The host's figures over a period | Accepted (2026-12-26) |
| [0015](0015-live-view.md) | `tm live`, the view of the terminal | Accepted (2026-12-26) |
| [0016](0016-analysis.md) | Why a host is slow | Accepted (2026-12-27) |
| [0017](0017-mcp-server.md) | `tm-mcp`, for AI clients | Accepted (2026-12-27); masking is set by 0018, HTTP added by 0019 |
| [0018](0018-masking.md) | Masking as the user says | Accepted (2026-12-27) |
| [0019](0019-mcp-over-http.md) | `tm-mcp` over HTTP | Accepted (2026-12-27); not yet tried with a cloud client |
