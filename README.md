# task_manager

A Linux task manager that is easy to read at a glance and deep enough for real
troubleshooting, with GUI, CLI/TUI and AI (MCP) front ends for local and remote
systems.

**Status: early development (Phase 0).** Nothing here is usable yet.

## Design in one paragraph

One light, unprivileged core (`tmcore`) collects metrics, keeps history and
serves a versioned JSON API over a Unix socket. Front ends are separate
add-ons: `tm` (CLI/TUI), `tm-gui`, and `tm-mcp`. Remote hosts are reached over
SSH only (`ssh host tmcore --stdio`); the core never listens on the network.
Install only what a given system needs.

See [PLAN.md](PLAN.md) for the full design and phases, [TODO.md](TODO.md) for
progress, and [docs/adr](docs/adr) for recorded decisions.

## Build

Requires Rust 1.85 or newer.

```sh
cargo build
cargo run -p tmcore -- schema   # print the JSON Schema of the data model
./scripts/ci.sh                 # fmt, clippy, tests, cargo-deny
```

## Development

CI is local for now. Enable the pre-push hook once per clone so every push
runs it:

```sh
git config core.hooksPath .githooks
```

`scripts/ci.sh` needs `cargo-deny` (`cargo install cargo-deny --locked`).

## License

GPL-3.0-or-later. See [LICENSE](LICENSE).
