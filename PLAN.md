# Task Manager — Development Plan

Status: v22, 2026-12-28. Phases 0 to 5 closed; phase 6 not started, with the open items of phases 3 and 5 carried to it (`TODO.md`). History is kept in segment files (the maintainer, 2026-12-05; SQLite has been removed), how often it is written is adjustable, and a recorder that starts makes again the summaries a kill left out. Names: `tmcore` (core), `tm` (cli/tui), `tm-gui`, `tm-mcp`, `tm-helper`; crates prefixed `tm-`. They do not clash with binaries installed or packaged on Ubuntu 26.04. On crates.io, `tm` and `tm-store` belong to unrelated projects (see open questions).

## 1. Goal

A Linux task manager that is easy to read at a glance, deep enough for real troubleshooting, and reachable from GUI, CLI/TUI and AI (MCP), for local and remote systems, while staying secure and light. Landscape research (2026-11-28) found no existing tool that covers all of this; the gap is architectural: one light collector with a stable API feeding many front ends, with history.

## 2. Decisions made

| Area | Decision |
|---|---|
| Split | Core app = collector + history + JSON. Add-ons = cli/tui, gui, mcp. Build/install only what a system needs. |
| Language | Rust (core and add-ons) |
| License / hosting | GPL-3.0-or-later. Public GitHub repo from day one. Allows reuse of GPL code (Magpie, nvtop, Resources helpers). |
| Privileges | User service by default, zero privileges. Optional system mode for whole-machine depth. Never setuid. |
| Remote transport | SSH only: `ssh host tmcore stdio`. No listening network port. |
| Remote targets | x86_64 systemd, ARM64, non-systemd/containers, and hosts where nothing can be installed |
| History | 24h full detail + 7d of 1-minute rollups on disk, configurable. In append-only segment files (spike T1, decided 2026-12-05). |
| History per app | The ten that lead by CPU, by memory, by disk, by network and by GPU, and the apps pinned in the configuration whatever they use (the maintainer, 2026-12-05). That the ten are apps, and that the place is the one-minute summary, is the author's reading. A pin matches name patterns against the unit or cgroup and the command name (proposed to him, and agreed). Network per app needs the optional privileged helper. To build, see `TODO.md` under phase 3. |
| Unclean stops | A kill or a power cut loses what is in memory, up to about 70 seconds at the default settings. Accepted by the maintainer 2026-12-05, who asked that how often history is written be adjustable, with a test that sets its floor. Built as `--write-every`: 10, 12, 15, 20, 30 or 60 seconds, default 60; the test is read as a measurement, and the floor of 10 is the author's reading of it, and the ceiling of 60 the author's choice (ADR 0003). Only lengths that divide a minute are accepted (the maintainer, 2026-12-06). Any other would write about as many records as the next shorter one that does, or more, and lose more. A recorder that starts after a stop that did not write out makes again, from the snapshots that were written, the one-minute summaries that are missing (no further back than ten minutes) and the newest events (the maintainer, 2026-12-06, who approved the plan; that it carries on past a record it cannot read, the order of the writes that lets a clean start read nothing, and a limit of 256 MiB on the text it reads are the author's, the last because the ten minutes did not keep a start to the second the plan said: ADR 0003). Shorter costs disk: about three times as much for snapshots at 10 on the dev workstation. |
| Long-term export | To an existing external time-series server, not something this project builds. User-configured, off by default. Server and protocol not chosen yet, so sinks stay pluggable. |
| Actions | v1 is read-only. Kill/renice/unit control come after v1. |
| GUI toolkit | Decide by spike at GUI phase (Qt6/QML vs GTK4 vs iced), measured on KDE Plasma Wayland |
| No-install hosts | Both supported: an ephemeral static binary in the user's cache dir, and a probe that writes nothing |
| System-mode visibility | A caller sees full detail only for processes it owns or that belong to one of its groups; root sees everything |
| Secret redaction | On by default in history, export and MCP; configurable |
| MCP transport | stdio by default. Optional HTTP service mode for remote/cloud AI clients, off unless the user enables it |
| Support floor | Kernel 5.10+. cgroup v2 is the target; cgroup v1 is best-effort. |
| Test hardware | AMD iGPU (dev workstation), an NVIDIA box, a Raspberry Pi. No Intel GPU yet |
| CI | Local only for now (`scripts/ci.sh` + a pre-push hook installed by `scripts/install-hooks.sh`). No GitHub Actions yet. |
| Unsafe code | Forbidden by the workspace lint table. A crate that needs it (eBPF helper, runtime loading of NVML) declares its own lint table. |

Reference dev workstation: Ubuntu 26.04.1, kernel 7.0, KDE Plasma Wayland, cgroup v2, PSI enabled, systemd 259, Ryzen 9 6900HX, Radeon 680M, Rust 1.100. `unprivileged_bpf_disabled=2`, `ptrace_scope=1`, `perf_event_paranoid=4`, so eBPF and cross-user inspection need explicit privilege.

## 3. Architecture

```
                       workstation                                   remote host
 ┌────────┐ ┌────────┐ ┌────────┐                              ┌──────────────────┐
 │ tm-gui │ │ tm     │ │ tm-mcp │   add-ons                    │ tmcore (core only)│
 └───┬────┘ └───┬────┘ └───┬────┘                              └────────▲─────────┘
     └──────────┼──────────┘                                            │ stdio
          ┌─────▼─────┐   ssh host tmcore stdio  ───────────────────────┘
          │ tm-client │── or agentless /proc probe over ssh (no install) ──► any host
          └─────┬─────┘
                │ unix socket ($XDG_RUNTIME_DIR, 0600, SO_PEERCRED)
          ┌─────▼──────────────────────────────────────────────┐
          │ tmcore: collectors → sampler → store → api          │
          │         export · (actions, post-v1)                 │
          └─────┬──────────────────────────────────────────────┘
                │ optional, separate binary, capability-scoped
          ┌─────▼─────┐
          │ tm-helper │ eBPF: per-process net, I/O latency
          └───────────┘
```

Principles:
- The schema is the product. Every front end, the JSON output, the MCP tool schemas and the history format derive from one versioned set of Rust types (serde + JSON Schema generation).
- Same protocol on the Unix socket and on SSH stdio. A remote host looks identical to the local one.
- Capability handshake. Core reports which collectors are available (no systemd, no PSI, no GPU, user vs system mode); front ends hide what is missing rather than erroring.
- Cheap by default, deep on demand. The always-on sample set is small. Threads, fds, sockets, maps are collected only while a client asks for them.
- Parsers are separate from readers. Each collector parses bytes from a `Source` (local filesystem or a blob captured remotely). This is what makes the no-install fallback possible and makes parsers testable and fuzzable.

## 4. Modules

### Core app (`tmcore`, one binary)

| # | Crate | Responsibility | Notes |
|---|---|---|---|
| C1 | `tm-schema` | Versioned data model: host, process, cgroup, event, capability types. Unit, gpu and sensor types arrive with their collectors (phase 6), query/response types with the protocol (phase 3). | Version 0 is unstable; additive changes within a major version after that. Generates a JSON Schema that accepts the same additions. |
| C2 | `tm-collect` | One collector per source, each with a runtime probe. Cargo features to compile them in or out come in phase 6, when there are optional ones; `host`, `proc` and `cgroup` are always built. | See collector list below |
| C3 | sampler (in `tm-collect`) | Tiered schedule, on-demand detail, self-footprint budget and back-off under pressure | Tiers are built ([ADR 0006](docs/adr/0006-tiers-and-ring.md)): a host sample (`HostSample`, with its own window) every `--host-interval` (default 1s), snapshots every `--interval` (default 5s), and the slow tier (process identities, host names) about every 60s, set from the interval. A CPU budget for the recorder doubles the snapshot interval while it is exceeded ([ADR 0007](docs/adr/0007-footprint-budget.md)); back-off on system pressure is not built (asked). |
| C4 | `tm-store` | On-disk full-res tier (24h), rollup tier (7d) and event log; retention and size cap ([ADR 0003](docs/adr/0003-history.md)). The RAM ring buffer for live readers is in `tmcore`, beside the server that reads it, not here ([ADR 0006](docs/adr/0006-tiers-and-ring.md)). | Segment files. SQLite was the other candidate and was removed (section 7, T1) |
| C5 | api (in `tmcore`) | Unix socket server, `tmcore stdio` mode, request/response + subscribe stream, one-shot `tmcore query --json [--at T]` | v1 wire: newline-delimited JSON-RPC. A binary encoding is negotiable later if measured overhead warrants, but it must be self-describing with named fields (CBOR, MessagePack); the schema types rule out positional formats. |
| C6 | `tm-analyze` | "Why is it slow": PSI → responsible cgroups/units → processes → evidence. Deterministic, no LLM. | Library, used by the front ends through `tm-client`, so that each gives the same answer for every host, one read by the probe too ([ADR 0016](docs/adr/0016-analysis.md)) |
| C7 | actions | Post-v1. Kill/renice/unit control through a polkit-gated one-shot helper, audit logged | The protocol reserves a capability flag for actions when it lands (phase 3) |
| C8 | `tm-helper` | Optional separate binary: eBPF per-process network and I/O latency, with CAP_BPF/CAP_PERFMON only | Installed and enabled explicitly |
| C9 | `tm-export` | Sends rollups/events to an existing external time-series server, user-configured | Section 6 |

Collectors (each a feature flag from phase 6 on): `host` (cpu, mem, swap/zram, load), `proc` (process table, tree, per-process cpu/mem/io), `cgroup` (cgroup v2 tree, PSI, memory.events/OOM), `disk` (I/O, fs usage, SMART later), `net` (interfaces; per-process via helper), `systemd` (units, slices, scopes for app grouping), `gpu` (DRM fdinfo; NVML loaded at runtime), `hwmon` (temps, fans, power, battery), `containers` (Docker/Podman via cgroup + runtime metadata), `journal` (journald lines for a time window), `detail` (on-demand threads, fds, sockets, namespaces).

### Add-ons

| # | Crate / binary | Responsibility |
|---|---|---|
| A0 | `tm-client` (lib) | Connects to local socket or `ssh host tmcore stdio` using system `ssh(1)`; host list from `~/.ssh/config` plus own config; agentless probe fallback; reconnect; multi-host fan-out |
| A1 | `tm` (cli/tui) | Human CLI (tables, `--json`, `--at`, `--host`) and ratatui TUI with time scrubbing and the "why slow" view |
| A2 | `tm-gui` | Native Wayland GUI. Simple overview by default, expert panes one click away, time slider, host switcher. App grouping via systemd scopes; KWin/COSMIC window mapping where available. |
| A3 | `tm-mcp` | MCP server (rmcp). stdio by default; optional authenticated HTTP mode that can run as a service. Read-only tools: overview, top consumers, process detail, cgroup/unit view, history query, why-slow, events. Runs on the workstation and reaches remote hosts through A0, and only those the user named (ADR 0017). |

### What gets installed where

| System | Installs |
|---|---|
| Headless server | `tmcore` only (collectors trimmed by feature) |
| Server, nothing installable | nothing; workstation uses agentless probe |
| Workstation | `tmcore` + whichever of `tm`, `tm-gui`, `tm-mcp` |
| Records server | Nothing from this project; it is an existing TSDB (section 6) |

## 5. Remote design

1. **Installed core (preferred).** Workstation runs `ssh host tmcore stdio`. If the host's core service is running, the stdio process proxies to its socket and history is available. If not, it collects live in-process for the session.
2. **Ephemeral push.** Copy a static musl `tmcore` to the user's cache dir on the host and run it over SSH. No root, no service, live only.
3. **Agentless probe (nothing written to host).** A fixed, read-only shell snippet batches `/proc`, `/sys`, cgroup files into one stream; the workstation parses it with the same collectors. Live only, reduced depth.

The client tries these in order per host. A per-host setting can forbid tier 2, so nothing is ever written there.

Builds: glibc and static musl for x86_64 and aarch64. Static builds cannot load NVML, so NVIDIA support is glibc-only; DRM fdinfo (AMD/Intel) works everywhere.

Non-systemd and container hosts: `systemd`/`journal` collectors report unavailable; everything else works. cgroup v1 hosts get process and host data without cgroup features.

## 6. History and export

- Local store: full-resolution tier for 24h, 1-minute rollup tier for 7d, discrete events (OOM kills and PSI threshold crossings now; unit failures once the systemd collector exists, phase 6) kept for the rollup window. All limits configurable, with a disk cap that the store enforces by trimming oldest data, full detail before summaries. The records of events may use an eighth of the cap and make way for newer events past it, so snapshots and summaries make way for no more than that eighth of events (or for what is being written, if that is more). That narrows one of the ways another user of the machine can push history out, and makes the machine's own older events the cheapest thing to push out; snapshots and summaries that such a user makes large still do it (ADR 0003, under its consequences). The share and its rule were the choice of the change that added them (#8); on 2026-12-05 the maintainer confirmed the rule, that the oldest events go. He did not speak to the size of the share: the eighth stays as built, which is the author's choice. Trimming is by segment and the segment being written in each tier stays, so the cap has a floor (64 MiB is the smallest accepted).
- Files are owner-only (0600); they contain command lines.
- Export (C9), user-configured, off by default. The records server is an existing TSDB outside this project, so core is only ever a client:
  - **Push sinks**, one cargo feature each behind a common sink trait. Candidates: Prometheus remote-write, OTLP, InfluxDB line protocol. The first sink is whichever the server in use speaks (open question 1).
  - **Stdout export** (`tmcore export --since <cursor> --format openmetrics|influx|json`), so an existing collector (Telegraf, Vector, OTel Collector, cron) can pull over SSH instead. Keeps a host credential-free where that matters.
  - Cursor-based and resumable: a network gap is backfilled from the local 7d rollups rather than lost.
  - Rollups and events by default; full-res is opt-in. Redaction is applied before data leaves the host.
  - Push means monitored hosts hold a credential for the records server and make outbound connections. Credentials come from a 0600 file or systemd credentials, never the command line; TLS required for non-loopback targets.

## 7. Technical spikes (answer by measurement, not opinion)

| # | Question | Method | When |
|---|---|---|---|
| T1 | Store format: SQLite with compressed time-chunk blobs vs below-style append-only compressed frames | Record 24h on the dev workstation with both; compare bytes/day, write CPU, `--at` query latency. Measured over 24.4 hours with six recorders ([docs/spikes/T1-store-format.md](docs/spikes/T1-store-format.md)): the same CPU and the same query latency within 5 ms (SQLite then synced less often than it later did), and SQLite takes 3 to 6% more disk, about 4 MiB more memory in two pairs of three (under 1 MiB in the third) and 2.1 MB more binary. **Recommendation: segments. On 2026-12-01 the maintainer was thinking of keeping both until unclean stops were tested, and said that the project would need data for each app. The tests were done: killed, or with the power cut in a guest, both lost only what was in memory, once SQLite synced at every commit; before, it lost minutes it had written. Decided 2026-12-05: segments. The maintainer's condition was that SQLite goes if it helps neither performance nor durability; as built and measured it helped neither. SQLite has been removed.** | Phase 2 |
| T2 | Footprint budget: is core < ~15 MB RSS and < ~0.5% of one core at default intervals achievable? | Measured in phase 1 ([docs/spikes/T2-footprint.md](docs/spikes/T2-footprint.md)): 4 MiB RSS, 0.6 to 0.8% of one core at 5s depending on the run. Memory target met, CPU target not yet. Recording history (phase 2) raises memory to 8 to 9 MiB in short runs, and to a median of 9.5 to 12.5 MiB over the day of T1's run with segments; its CPU cost is not distinguishable from sampling alone in short runs. Over the 24-hour run of T1 each recorder used 0.85 to 0.87% of one core. | Phase 1, re-measured each phase |
| T3 | `procfs`/`sysinfo` crates vs hand-rolled parsers for the hot path | Decided in phase 1 ([docs/spikes/T3-parsers.md](docs/spikes/T3-parsers.md)): hand-rolled, about 30% faster at 580 processes and able to parse captured text. Not measured at 5000 processes. | Phase 1 |
| T4 | Reuse vs rewrite for GPU: bind nvtop's C code, reuse Magpie libs, or native DRM fdinfo + NVML | Prototype on Radeon 680M and the NVIDIA box; Intel untested (no hardware) | Phase 6 |
| T5 | eBPF helper: aya vs libbpf-rs; minimum kernel; capability set | Prototype per-process net accounting | Phase 6 |
| T6 | GUI toolkit | Same one screen (live process table + 2 graphs) in two toolkits; measure RSS, idle CPU, theme fit on Plasma | Phase 8 |
| T7 | MCP over HTTP for cloud AI clients: what auth do the target clients require (bearer token vs OAuth), and how is it exposed safely (tunnel / reverse proxy)? | Prototype against one cloud client; threat-model review before shipping | Phase 5: a bearer token, which Claude takes, behind the user's proxy or tunnel ([record](docs/spikes/T7-mcp-http.md), ADR 0019). Not yet tried with a cloud client |
| T8 | First export sink | Decided by the records server in use; verify backfill after a forced gap | Phase 7 |

## 8. Security model

- No setuid binaries, no embedded SSH implementation (system `ssh(1)` only). `tmcore` never listens on the network. The only optional network listener in the project is `tm-mcp` HTTP mode (below).
- Local socket in `$XDG_RUNTIME_DIR`, mode 0600, peer credentials checked. System mode: dedicated service user, narrow capabilities, systemd sandboxing (`NoNewPrivileges`, `ProtectSystem=strict`, etc.).
- System-mode visibility is decided per caller from socket peer credentials (uid, gid, supplementary groups): full detail for processes the caller owns or whose group is one of the caller's groups; root sees everything; for all other processes only what `/proc` already exposes to that user.
- Remote: recommend a dedicated key restricted to a forced command (`restrict,command="/usr/bin/tmcore stdio"`), so the key cannot open a shell or forward ports, agents or X11. With it the client cannot add arguments, so cannot turn redaction off.
- Input is untrusted: `/proc` text from remote hosts and process names/command lines are attacker-controllable. Parsers get fuzz targets (phase 3, before they first read text from another host; until then they are covered by unit tests on malformed input), and collectors clip all strings to the limits published in `tm-schema`. A reader of snapshots from another host cannot assume the sender did so: it bounds sizes and counts itself, treats the hostname as a claim rather than an identity, and re-applies its own redaction (phase 3).
- Redaction: secret-looking command-line arguments are masked by the collector, so before they reach history, export or MCP. On by default; it can be turned off, and the user's own rules and how much each output shows are in one file ([ADR 0018](docs/adr/0018-masking.md)). It is a heuristic keyed on argument names, URL shapes and a short table of known programs. It cannot catch a secret passed as a bare argument, under a name that does not sound secret, or under an uninformative option of a program it has no rule for, unless the user has added one, so a snapshot is as sensitive as `ps` output and is handled that way. Environment variables are never collected.
- AI interface: process names and command lines can carry prompt-injection text. MCP returns structured fields and caps and escapes free text, and reaches only the hosts the user named, whatever a call asks for ([ADR 0017](docs/adr/0017-mcp-server.md)). Read-only in v1.
- MCP HTTP mode is the largest attack surface in the project and is off by default. It binds to loopback, refuses to start without authentication configured, checks Host/Origin (DNS rebinding), rate-limits and logs every call ([ADR 0019](docs/adr/0019-mcp-over-http.md), with its threat model). Reaching it from a cloud AI means the user deliberately puts a tunnel or reverse proxy in front, and process data then leaves the machine; turning redaction off for this mode needs a separate explicit setting (`output mcp-http plain`).
- Export credentials live in a 0600 file or systemd credentials; TLS for non-loopback targets.
- The recorder's CPU budget means another local user can make it sample less, down to a snapshot every eight intervals, by making samples expensive; host samples keep their pace ([ADR 0007](docs/adr/0007-footprint-budget.md)).
- Supply chain: `cargo-deny` (licenses, advisories, bans, sources) in the local CI script; minimal dependency set in core; pinned MCP SDK major version.
- When actions arrive (post-v1): polkit-gated one-shot helper, fixed signal list, refuse PID 1, audit log, separate MCP tools marked destructive and off by default.

## 9. Phases

Each phase ends with something usable. From phase 1 on, each also ends with a measured footprint.

| Phase | Deliverable | Exit criteria |
|---|---|---|
| 0 Foundations | Public GitHub repo, cargo workspace, GPL-3.0-or-later, local CI (fmt, clippy, test, deny), ADR log, `tm-schema` v0 | Local CI green; schema reviewed |
| 1 Core MVP | `host`, `proc`, `cgroup` collectors; redaction; sampler; `tmcore query` and `tmcore run --jsonl` | JSON snapshot agrees with `ps`, `/proc` and `systemd-cgtop` (`scripts/crosscheck.sh`, recorded in [docs/spikes/crosscheck.md](docs/spikes/crosscheck.md)); T2, T3 measured |
| 2 History | `tm-store`, rollups, retention, events, `--at`, systemd user unit | T1 decided; 24h recording within disk cap; replay query works. The code is merged first with both formats; the 24h run that decides T1 and shows the cap holding follows it, and the phase is not closed until then. A run at the defaults shows neither retention nor the cap, so the run had a pair of recorders for each. It is done: the cap held for segments at 64 MiB in every ten-minute reading, and retention held at one hour (T1 write-up). T1 is decided (segments) and SQLite is removed. How often history is written was made adjustable, which the maintainer asked for on 2026-12-05 (doing it within this phase was the author's choice). The boxes the phase left open, what another user of the machine can still make the history lose and the carried review findings, do not hold it up: the maintainer decided on 2026-12-05 that they wait for a hardening step at the start of phase 3. With that the phase is closed, which is the author's reading of his answer and not something he said. |
| 3 API + remote | A hardening step first, ahead of the socket work: the boxes phase 2 left open (`TODO.md`). Then RAM ring buffer and sampling tiers, socket + stdio protocol, subscribe, capability handshake, `tm-client`, SSH, agentless probe, musl/aarch64 builds | Same query works local, over SSH, and against a host with nothing installed. Met 2026-12-21 (docs/spikes/phase3-exit.md); the phase was closed on 2026-12-26 with its open boxes carried, as the maintainer chose |
| 4 CLI/TUI | `tm` | Live + time-scrub + multi-host in terminal. Met 2026-12-26 (docs/spikes/phase4-exit.md); the phase was closed on 2026-12-27, as the maintainer chose |
| 5 Analysis + MCP | `tm-analyze`, `tm-mcp` read-only: stdio first, HTTP mode after T7 | "Why was it slow at 14:05?" answered from CLI and from an MCP client with cited evidence. Met 2026-12-27 ([record](docs/spikes/phase5-exit.md)); the phase was closed on 2026-12-28 with its open items carried, as the maintainer chose |
| 6 Depth | `disk`, `net`, `systemd`, `gpu`, `hwmon`, `containers`, `journal`, `detail`, `tm-helper` | Each collector behind a feature, degrades cleanly; T4, T5 decided |
| 7 Export | `tm-export`: stdout export, then first push sink (T8) | A week of rollups lands on the existing records server and backfills after a gap |
| 8 GUI | Toolkit spike (T6), then `tm-gui` | Overview, process/app list, why-slow, time slider, host switcher on Plasma Wayland |
| 9 Release | deb packages per component, static tarballs, docs, security review | Clean install on Ubuntu, a Pi, and Alpine |
| Post-v1 | Actions, alerts, optional restricted agent, Flatpak GUI | — |

## 10. Open questions

1. Records server and protocol: unknown for now. Decide at phase 7; until then export stays behind the sink trait.
2. Intel GPU: no test hardware, so Intel support ships untested until a box or a contributor turns up.
3. Crate names: `tm` and `tm-store` are taken on crates.io by unrelated projects. Harmless while the crates are unpublished path dependencies (`publish = false`); rename before ever publishing, and never tell users to `cargo install tm`.
4. CI moves from local to GitHub Actions before the project accepts outside contributions; scheduled under phase 9 unless that happens sooner.

Resolved 2026-11-28: names, license wording, hosting, records server is external, no-install tiers, redaction default, MCP transports, kernel floor 5.10, cgroup v1 best-effort, system-mode visibility rule, NVIDIA and Pi test hardware, local-only CI.
