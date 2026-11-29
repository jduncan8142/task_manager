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

Developed and tested with Rust 1.100. The declared minimum is 1.88, which
nothing checks yet.

```sh
cargo build
cargo run -p tmcore -- schema   # print the JSON Schema of the data model
```

## Development

CI is local for now: `scripts/ci.sh` runs rustfmt, clippy, the tests and
cargo-deny. It needs the `rustfmt` and `clippy` components and `cargo-deny`
(tested with 0.22; `cargo install cargo-deny --locked`).

```sh
./scripts/ci.sh
./scripts/install-hooks.sh   # once per clone: run CI before every push
```

The hook refuses to push unless the working tree is clean and the commit
being pushed is the one checked out, because that is what CI tested. It is
copied into `.git/hooks` rather than enabled through `core.hooksPath`, so
that checking out someone else's branch cannot activate hooks from it. Run
the install script again when `scripts/hooks/pre-push` changes.

## License

Copyright (C) 2026 the task_manager authors.

This program is free software: you can redistribute it and/or modify it
under the terms of the GNU General Public License as published by the Free
Software Foundation, either version 3 of the License, or (at your option) any
later version. It comes with no warranty. See [LICENSE](LICENSE).
