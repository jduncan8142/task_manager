# task_manager

A Linux task manager that is easy to read at a glance and deep enough for real
troubleshooting, with GUI, CLI/TUI and AI (MCP) front ends for local and remote
systems.

**Status: early development.** The core can sample a machine, print what it sees as JSON, record history and answer what the machine looked like at a past time. `tm` shows this machine and others over ssh in a terminal, and `tm-mcp` lets an AI client look at them. The history format may still change.

## Design in one paragraph

One light, unprivileged core (`tmcore`) collects metrics, keeps history and
serves a versioned JSON API over a Unix socket. Front ends are separate
add-ons: `tm` (CLI/TUI), `tm-gui`, and `tm-mcp`. Remote hosts are reached over
SSH only (`ssh host tmcore stdio`); the core never listens on the network.
Install only what a given system needs.

See [PLAN.md](PLAN.md) for the full design and phases, [TODO.md](TODO.md) for
progress, and [docs/adr](docs/adr) for recorded decisions.

## Build

Developed and tested with Rust 1.100. The declared minimum is 1.88:
nothing builds with it yet, and clippy checks only which parts of the
standard library are used.

```sh
cargo build --release
```

Static musl builds and aarch64 builds (glibc 2.31 or newer, and musl)
come from `scripts/build-release.sh`, which needs zig and
`cargo-zigbuild`; the script says how to install them, and
[ADR 0012](docs/adr/0012-builds.md) why.

## Use

### In a terminal: `tm`

```sh
tm                                   # the live view, now or back in time
tm --host web --host nas             # the same, with other machines
tm overview                          # how this machine is doing
tm why                               # why it is slow, with the evidence
tm why --at 14:05                    # why it was
tm top --by memory                   # what uses the most
tm ps firefox                        # processes by name or command line
tm cgroups                           # services, sessions, containers
tm overview --at 14:05               # as it was then, if it was recorded
tm events --since "1d ago"           # OOM kills and pressure spikes
tm overview --host web --host nas    # other machines, over ssh
tm hosts --check                     # which hosts are known and answer
```

`tm` asks the recorder (`tmcore run`) if one runs, and otherwise starts
`tmcore` for the moment: the one beside it, or on `PATH`. A host is
reached with your own `ssh`, by key: with tmcore on it, `ssh host tmcore
stdio` is asked, and without, a read-only script reads `/proc` and leaves
nothing behind (no history then). Hosts that `--all` stands for are
listed in `~/.config/tm/hosts`, one a line, with `agentless` after
those to read with the script without looking for tmcore. `--json` prints a line of
JSON for each host. The exit status is 1 if a host could not be asked
(not of the live view, which says so itself).

`tm why` begins with what tasks waited for (the kernel's pressure
figures), and for each resource that was short names the services or
sessions and their processes that used the most of it, how long it
lasted, and who waited. If nothing was wrong at the time asked about, it
explains the nearest trouble within five minutes and says so. Having used
the most makes something the likely cause, not the proven one
([ADR 0016](docs/adr/0016-analysis.md)).

In the live view, `←` and `→` (or `[` and `]` for more at a time) move
through recorded history and `l` goes back to now, `t` takes a time, `+`
and `-` change the length of the graph from five minutes to seven days,
`i` opens the diagnosis, `n`, `p` and `h` change hosts, and `?` lists the
other keys. A host that is lost is reached again by itself.

CPU% is of the whole machine, with the CPUs' worth beside it where that
is more than one, and `!` for a process that uses all of one CPU.

### For an AI client: `tm-mcp`

`tm-mcp` is a [Model Context Protocol](https://modelcontextprotocol.io)
server, which the client starts and speaks to over standard input and
output. With Claude Code:

```sh
claude mcp add tm -- /path/to/tm-mcp
```

Other clients take the same program in their configuration:

```json
{"mcpServers": {"tm": {"command": "/path/to/tm-mcp"}}}
```

Then ask "why was web slow at 14:05?". The tools only read: the hosts
there are, a host's overview, why it is or was slow, its top processes and
cgroups, one process, and its history and events. It reaches hosts as `tm`
does, but only this machine and those in `~/.config/tm/hosts`, or only
those given with `--host`.

What the client asks for goes to its model, so process names, command
lines (with secrets masked where they can be recognised, or [as you
say](#masking)) and host names leave the machine if the model runs
elsewhere. Any user of a host can name a process so that it reads like an
instruction. `tm-mcp` cuts and escapes such text and marks it as data, but
keep in mind what else your client is allowed to do ([ADR 0017](docs/adr/0017-mcp-server.md)).

#### Over HTTP

For a client that cannot start a program here, such as Claude on the web.
It is off unless you start it, serves 127.0.0.1 only, and needs a token:

```sh
mkdir -p ~/.config/tm
(umask 077; openssl rand -hex 32 > ~/.config/tm/mcp-token)
tm-mcp --http 7433
```

Claude Code on this machine then connects with the token from its
environment, where other users do not see it:

```sh
claude mcp add --transport http tm http://127.0.0.1:7433/mcp \
    --header 'Authorization: Bearer ${TM_MCP_TOKEN}'
TM_MCP_TOKEN=$(cat ~/.config/tm/mcp-token) claude
```

To let a cloud client in, put a proxy or a tunnel with TLS in front, which
passes requests on to `127.0.0.1` (not `localhost`), and tell `tm-mcp` its
name (`--public-name tm.example.com`). In Claude, add a custom connector for
`https://tm.example.com/mcp` with the token as its API key, or as a request
header `Authorization` with the value `Bearer` and the token. That is by
Claude's documentation: it has not been tried with a cloud client yet.
ChatGPT takes no token, so it needs a proxy that does OAuth. Before you do:

- Whoever has the token, and whoever runs the tunnel, can see the processes
  and history of every host it reaches. Narrow that with `--host`.
- What it shows is masked as `output mcp-http` says in the
  [masking file](#masking), which `output mcp` does not change.
- If the proxy can, let in only your client's addresses.

Each call is logged on standard error. `dist/systemd/user/tm-mcp.service`
runs it as a service; [ADR 0019](docs/adr/0019-mcp-over-http.md) has the
threat model.

### The core: `tmcore`

The core samples the machine it runs on and records its history. After
building, the binary is `target/release/tmcore`:

```sh
tmcore=target/release/tmcore
$tmcore query --pretty               # one snapshot as JSON
$tmcore schema                       # the JSON Schema of a snapshot

$tmcore run                          # record history until stopped (Ctrl-C)
$tmcore run --jsonl --no-store       # or just print a snapshot per line
$tmcore query --at "10m ago"         # the machine as it was then
$tmcore schema --history             # the JSON Schema of that answer
$tmcore query --at 2026-11-28T21:05:00-06:00
$tmcore events --since "1d ago"      # OOM kills and pressure spikes
$tmcore series --since "1d ago"      # the host's CPU, memory and pressure over time
$tmcore history --pretty             # how much is recorded, and where
```

A snapshot holds host CPU, memory and pressure, every process, and the
cgroup v2 tree. It runs unprivileged: details the kernel only shows to a
process's owner (such as per-process I/O) are simply absent for other users'
processes.

#### Masking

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

Rules of your own go in `~/.config/tm/redact`, one a line:

```
name pin               # the value of --pin, --db-pin, DB_PIN=, "pin":
keep max-key           # not a secret, though its name sounds like one
starts ghp_            # any word that starts so
option backup -k       # the value of this option of this program
hide vault             # everything after this program's name

output history hidden  # keep only the program's name in the history
output terminal plain  # tm shows all, as with --no-redact
output mcp masked      # what an output does without a line for it
output mcp-http hidden # the same over HTTP, which `mcp` does not set
```

`tm` and `tm-mcp` apply the file on this machine to what every host
answers; `tmcore` applies the one on its own machine to what it collects,
and reads it when it starts. What a recorder has masked it has not kept, so
`keep` and `plain` show no more than it did. A line that is not understood
stops a program that would mask by it, since passing over it would show a
secret. Names match by their last words (`pin` is not found in `DBPIN`),
and a program's rules hold from its name to the end of the command line
([ADR 0018](docs/adr/0018-masking.md)).

### History

`tmcore run` keeps full snapshots for 24 hours (up to about an hour more)
and one-minute summaries and events for 7 days (up to about a day more),
in `~/.local/state/tm/history` (or under `$XDG_STATE_HOME`), readable by
you only, within a 512 MiB cap (it can be over by what is being written:
per kind of record a file of up to 8 MiB and one record, usually a few
megabytes in all). Events may use an eighth of the cap; past that the
oldest events go. The retention and the cap are adjustable; see
`tmcore --help`. The recorder says on standard error how much was
removed for its size before its time, at most once an hour and when it
stops (not if it is killed). Another user of the machine can make the
history lose data by making it large; how, and how fast, is in
[ADR 0003](docs/adr/0003-history.md). A query for a past time answers
with a
full snapshot where one is kept and otherwise with that minute's summary
(extremes and averages for the host, and the processes and cgroups that
used the most CPU and memory), and says which it gave. Up to a minute and
two sampling intervals of the most recent history (70 seconds at the
default interval and usually 65; more if a sample or a write is late or
the clock is set back) is lost if the recorder is killed outright
(`kill -9`, power loss): what it
held in memory. Power loss has been tried in a guest on ext4 only.
Ctrl-C, `systemctl stop` and closing the terminal write it out first.

A recorder that starts looks at the end of its history for what a stop
that did not write out left out of what had been written, and makes it
again: a one-minute summary of the snapshots that have none, no further
back than ten minutes and of no more than about 256 MiB of them as text,
and the events of the newest snapshots if they were not written. It says
on standard error what it made, and what it left if that was not all. A
summary made this way is of the snapshots that were written, so it can
be of part of a minute, and what was only in memory is not recovered. At
the default of 60 a kill in the middle of a minute leaves nothing of
that minute written, and so nothing to make a summary of: there this
mends only a stop that fell between the writes at a minute's end.

`--write-every <seconds>` (10, 12, 15, 20, 30 or 60; default 60) has snapshots and
events written more often, so that less is lost: up to that long and two
sampling intervals, 20 seconds at `--write-every 10`. That is by
design. Below 60 one test kills a recorder just after a write and reads
back what it had written; a kill at the worst moment is not tested,
and no power cut was tried. The summary of the minute in progress is
lost with it; the next start makes one of the snapshots that were
written (above). Only lengths that divide a minute are accepted: a record
is also cut at the end of every minute, so any other length would
write about as often as the next shorter one that does, or more, while
losing more. A shorter setting costs disk, since snapshots
compress against the ones written with them: on the machine it was
measured on, a day of snapshots took 91 MiB at 60, 117 at 30 and 270 at
10 ([ADR 0003](docs/adr/0003-history.md) has the table). If the day no
longer fits under the cap the oldest snapshots go first; raise
`--max-mb` with it.

To record whenever you are logged in, there is a systemd user unit, which
nothing installs for you:

```sh
install -Dm755 target/release/tmcore ~/.local/bin/tmcore
install -Dm644 dist/systemd/user/tmcore.service ~/.config/systemd/user/tmcore.service
systemctl --user daemon-reload
systemctl --user enable --now tmcore
```

A recorder that cannot take a sample or write its history says so on
standard error, about once a minute while it lasts, and carries on: a
full disk loses what could not be written, and writing starts again once
there is room, which it also says. It stops after ten failed samples in
a row, or if its history directory or its lock file goes. It exits with
status 2 for a mistake on the command line and 3 for a history directory
it refuses or that another recorder is using; the unit does not restart
it for either, since starting again would meet the same.

History is kept in append-only segment files. SQLite was tried beside
them and removed: as built and measured it helped neither speed nor
what survives a power cut
([docs/spikes/T1-store-format.md](docs/spikes/T1-store-format.md)). A
history directory that an earlier build made in the SQLite format is
refused, with an error that names what it found. Nothing reads or
expires it any more, so delete it by hand: `history.sqlite`, and
`history.sqlite-wal` and `history.sqlite-shm` if they are beside it
(the second holds the newest records). The file can hold more than the
retention asked for, since SQLite leaves removed rows in its free pages
until they are written over; that matters if it is kept or handed on
and not deleted. To read one, build the commit before SQLite was
removed (`fde13ff`, #8) with `--features sqlite`.

## Development

CI is local for now: `scripts/ci.sh` runs rustfmt, clippy, the tests and
cargo-deny. It needs the `rustfmt` and `clippy` components and `cargo-deny`
(tested with 0.22; `cargo install cargo-deny --locked`).

```sh
./scripts/ci.sh
./scripts/install-hooks.sh   # once per clone: run CI before every push
./scripts/footprint.sh 60 target/release/tmcore run --jsonl --no-store   # CPU and memory used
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
