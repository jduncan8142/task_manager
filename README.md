# task_manager

A Linux task manager that is easy to read at a glance and deep enough for real
troubleshooting, with GUI, CLI/TUI and AI (MCP) front ends for local and remote
systems.

**Status: early development.** The core can sample a machine and print what it sees as JSON. There is no history, remote access or front end yet.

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
cargo build --release
```

## Use

So far there is only the core, which samples the machine it runs on. After
building, the binary is `target/release/tmcore`:

```sh
tmcore=target/release/tmcore
$tmcore query --pretty               # one snapshot as JSON
$tmcore run --jsonl --interval 5     # one snapshot per line, every 5 seconds
$tmcore schema                       # the JSON Schema of a snapshot
```

A snapshot holds host CPU, memory and pressure, every process, and the
cgroup v2 tree. It runs unprivileged: details the kernel only shows to a
process's owner (such as per-process I/O) are simply absent for other users'
processes.

Secret-looking command-line arguments are masked by default: values passed
under a secret-sounding name (`--password x`, `TOKEN=x`,
`--env=DB_PASSWORD=x`, `Authorization: ...`, `?token=x`,
`{"password": "x"}`, `Server=db;Pwd=x`), passwords and tokens in URLs,
`user:password` after `-u`, the same inside a command line given to
`sh -c`, and the password options of a few programs whose option name says
nothing (`sshpass -p`, `docker login -p`, `redis-cli -a`,
`mysql -pSECRET`). `--no-redact` turns it off.

This is a heuristic, so treat a snapshot as you would the output of `ps`.
It cannot catch a secret passed as a bare argument (`login hunter2`), under
a name that does not sound secret (`--pin`), glued to or following a short
option of a program it has no rule for, or as a value that itself looks
like an option. The full list is in the documentation of
`crates/tm-collect/src/redact.rs`.

## Development

CI is local for now: `scripts/ci.sh` runs rustfmt, clippy, the tests and
cargo-deny. It needs the `rustfmt` and `clippy` components and `cargo-deny`
(tested with 0.22; `cargo install cargo-deny --locked`).

```sh
./scripts/ci.sh
./scripts/install-hooks.sh   # once per clone: run CI before every push
./scripts/footprint.sh 60 target/release/tmcore run --jsonl   # CPU and memory used
./scripts/crosscheck.sh      # compare a snapshot with ps and systemd-cgtop
```

The hook refuses to push unless the working tree is clean and the commit
being pushed is the one checked out, because that is what CI tested. It is
copied into `.git/hooks` rather than enabled through `core.hooksPath`, so
that checking out someone else's branch cannot activate hooks from it. Run
the install script again when `scripts/hooks/pre-push` changes. If you ever
ran `git config core.hooksPath .githooks` in this clone, undo it with
`git config --unset core.hooksPath`; the install script refuses to run while
it is set.

## License

Copyright (C) 2026 the task_manager authors.

This program is free software: you can redistribute it and/or modify it
under the terms of the GNU General Public License as published by the Free
Software Foundation, either version 3 of the License, or (at your option) any
later version. It comes with no warranty. See [LICENSE](LICENSE).
