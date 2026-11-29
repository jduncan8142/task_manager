# TODO — Task Manager

See PLAN.md for design and phase exit criteria. Check items off as they complete.

## Planning
- [x] Landscape research (2026-11-28)
- [x] Module breakdown and first design decisions
- [x] PLAN.md draft v1
- [x] Answer open questions, round 1 (PLAN.md v2)
- [x] Names: `tmcore`, `tm`, `tm-gui`, `tm-mcp`, `tm-helper`
- [x] Kernel floor 5.10 and system-mode visibility rule confirmed
- [ ] Records server protocol (unknown; decide at phase 7)
- [x] crates.io names checked: `tm` and `tm-store` are taken; rename before publishing (PLAN.md open question 3)

## Phase 0 — Foundations
- [x] `git init`, GPL-3.0-or-later LICENSE, README, .gitignore
- [x] Public GitHub repo, synced locally
- [x] Cargo workspace with `tm-schema` and `tmcore`; other crates are added when their phase starts
- [x] Local CI: `scripts/ci.sh` (fmt, clippy, test, cargo-deny) + pre-push hook installed by `scripts/install-hooks.sh`. No GitHub Actions for now.
- [x] ADR log (`docs/adr/`) recording the design decisions
- [x] `tm-schema` v0: host, process, cgroup, pressure, event, capability types + JSON Schema generation (query/response types come with the protocol in phase 3; unit, gpu and sensor types with their collectors in phase 6)
- [x] `tmcore schema` prints the JSON Schema
- [x] Phase 0 PR through the review gate (code, security, scope) and merged (#1)

## Phase 1 — Core MVP
- [x] `Source` abstraction (local fs vs captured blob)
- [x] Synthetic `/proc`, `/sys`, cgroup fixtures for parser tests (public repo: no real command lines, hostnames or usernames)
- [x] Collectors: `host`, `proc`, `cgroup` (+PSI), with OOM-kill and pressure events
- [x] Command-line redaction, on by default (heuristic; configurable patterns come in phase 5)
- [x] Sampler: rates from consecutive readings, one interval; slow-changing process facts re-read every 12th reading
- [x] `tmcore query` (one snapshot) and `tmcore run --jsonl` (stream)
- [x] Snapshot cross-checked against `ps`, `/proc` and `systemd-cgtop` (`scripts/crosscheck.sh`; result in docs/spikes/crosscheck.md)
- [x] Footprint measured with `scripts/footprint.sh` against htop and btop (T2, docs/spikes/T2-footprint.md): memory target met (4 MiB), CPU target not yet (0.6 to 0.8% at 5s)
- [x] Parser choice (T3, docs/spikes/T3-parsers.md): hand-rolled
- [x] Phase 1 PR through the review gate and merged (#2)

## Phase 2 — History
- [x] Minor findings of the last Phase 1 review round: redaction (values ending where a shell would end them, pair data with spaces, programs inside shell punctuation, tokens in the user's place), OOM kills settled from the leaves up, limits on command-line size per process and per sample (ADR 0004), crosscheck script and its record
- [x] `tm-store`: full-res tier, rollup tier, retention, size cap (ADR 0003)
- [x] Both candidate formats behind one trait: segment files (default) and SQLite (cargo feature `sqlite`)
- [x] Event log: OOM kills, PSI threshold crossings; `tmcore events`
- [x] `tmcore run` records history; `tmcore query --at`; `tmcore history`
- [x] systemd user unit for the recorder (`dist/systemd/user/tmcore.service`; shipped, not installed)
- [x] Phase 2 PR through the review gate and merged (seven rounds)
- [x] Follow-up: a record of snapshots holds 60 MiB; a snapshot too large for one is stored without its command lines and processes' cgroup names and says so; `tmcore run` reports snapshots that were cut
- [x] Follow-up: a process that exits while `/proc` is being listed no longer stops the recorder (found by the 24-hour run: one recorder of six exited once in its first seven hours and was restarted by systemd)
- [ ] Store format spike (T1): 24h run with both formats, then decide and remove the loser (docs/spikes/T1-store-format.md). If SQLite goes, the minimum Rust version can go back to 1.88.
- [ ] 24h recording shown to stay within the disk cap (phase exit criterion). A run at the defaults cannot show it, nor retention: it needs the extra recorders of item 4 in docs/spikes/T1-store-format.md
- [x] Limits on what a crowded machine can cost the recorder: processes and cgroups per snapshot, rollup in the making, events per record and per answer, command-line reads (ADR 0004); measured with `crates/tmcore/tests/footprint.rs`
- [x] Compress and summarize snapshots as they arrive instead of buffering a minute in memory (recorder uses 8 to 9 MiB, 4 MiB without history)
- [x] Limits on what a reader takes into memory from a history directory: one record at a time, a size per kind of record, lists no longer than the schema allows (ADR 0003 item 2)
- [ ] Carried from the reviews of the Phase 2 PR, none of them blocking:
  - Tests still missing: each list limit of the schema beyond the three that are tested, and the sampler's clamp to them; the size limits per kind of record with SQLite on reading, and with either backend on decompressing (rollup 4 MiB, events 32 MiB, snapshots 64 MiB); the order of records that start at the same time; `tmcore events` cut short (message and exit status, at the command line); the open segment dropped after a failed write (needs a full disk); the ownership checks and the step-by-step directory creation (need a second user); a departed process that leads by memory only; rollup text "as last seen" with names that change; that `tmcore run` says on standard error when snapshots are too large to keep whole (the rule for when it speaks is tested; that the recorder applies it is not, since no machine makes such a snapshot to order); a sampler made to produce the largest snapshot there can be (reviewers built ones of 59.4 to 71.1 MiB with sources of their own; the measurement here makes 51.6 MiB)
  - Four `tmcore run` tests assume a sample takes well under a second and fail on a machine crowded with tens of thousands of processes
  - `tmcore events` and `tmcore query --at` build their whole output before printing it; streaming would halve what they hold
  - A reader still takes up to about 900 MiB for a directory made to be expensive (figures in ADR 0003, under its consequences); a lower limit on decompressed snapshots and streaming output would bring that down
  - The command line is held twice, in what is remembered of a process and in the snapshot; sharing it would lower the recorder's worst case
  - A record larger than its kind allows is skipped by readers without being counted as damaged
  - `/proc/stat` is read up to 256 KiB and refused if cut short, which a machine with several thousand CPUs would reach: recording would stop there; and CPUs past 8,192 are dropped without the snapshot saying so
  - The list of pids is read whole before it is cut to the process limit (harmless short of millions of tasks)
  - When processes that had cgroup names exit on a machine with more names than fit, those left out get theirs only as they are next read (up to twelve samples); putting them in the waiting line would do it at once
  - The wording of `tmcore events` when an answer is cut short, and of the `proc` collector's reason when a snapshot is incomplete, changed during review without a note anywhere but the code
  - Under the size cap events are the last to go, and a local user who can cause OOM kills in cgroups with long names can fill the cap with them, which pushes out full snapshots and then rollups (ADR 0003, under its consequences; the same before and after #4). Events could have a share of the cap of their own, or go before rollups, and `tmcore history` could say when the cap removed data
  - A rollup does not say when a full snapshot of its minute could not be kept even without its text; only the recorder's log does, and its counts start again when the recorder does. That takes a snapshot of more than 60 MiB without command lines and processes' cgroup names, which by the reviewers' figures (ADR 0003, item 2) the collector does not make at its default limits
  - #3's description says of its last review round that its findings were addressed, where some were carried here; and it gives 8 MiB for processes' cgroup names as kept, without saying that a sample also reads at most 8 MiB of them

## Phase 3 — API + remote
- [ ] RAM ring buffer for live queries and subscribers
- [ ] Sampling tiers (host faster than processes), with a window per tier in the schema; self-footprint budget and back-off
- [ ] Bring CPU at the 5s default under 0.5% of one core (carried from phase 1, which closed at 0.6 to 0.8%; options in the T2 write-up, tiers among them)
- [ ] Footprint of `below` for comparison (carried from phase 1; not installed on the dev machine)
- [ ] Protocol spec (JSON-RPC over NDJSON), versioning, capability handshake
- [ ] Unix socket server with peer-cred check; `--stdio` mode
- [ ] Subscribe/stream
- [ ] `tm-client`: local, SSH, host registry from `~/.ssh/config`
- [ ] Agentless probe script + parsing
- [ ] musl + aarch64 builds
- [ ] Fuzz targets for parsers
- [ ] Bound and validate snapshots read from another host (sizes, counts, `schema_version`, control characters); size the frame cap for in-memory expansion
- [ ] Every sink re-applies redaction to data it did not collect

## Phase 4 — CLI/TUI
- [ ] `tm` subcommands: overview, top, ps, cgroups, history, hosts
- [ ] ratatui TUI: live, time scrub, host switch

## Phase 5 — Analysis + MCP
- [ ] `tm-analyze`: PSI-first triage with evidence
- [ ] `tm why` in CLI/TUI
- [ ] Configurable redaction patterns and per-sink overrides (collection-time redaction already exists)
- [ ] `tm-mcp` read-only tools over stdio; text capping
- [ ] Test with an MCP client end to end
- [ ] MCP HTTP auth spike (T7) and threat-model review
- [ ] `tm-mcp` HTTP service mode: loopback bind, mandatory auth, Host/Origin checks, call log

## Phase 6 — Depth
- [ ] Collectors: `disk`, `net`, `systemd`, `gpu`, `hwmon`, `containers`, `journal`, `detail`
- [ ] A cargo feature per collector, so a build carries only what a system needs
- [ ] GPU reuse-vs-rewrite spike (T4)
- [ ] `tm-helper` eBPF spike (T5), then per-process net + I/O latency
- [ ] System mode: service user, capabilities, sandboxing
- [ ] Per-caller visibility from peer uid/groups (own + own groups; root all)
- [ ] NVIDIA test on the NVIDIA box; ARM64 test on the Pi

## Phase 7 — Export
- [ ] `tmcore export --since <cursor> --format ...` to stdout
- [ ] Sink trait + first push sink for the existing records server (T8)
- [ ] Credential handling (0600 file / systemd credentials), TLS
- [ ] Gap backfill test

## Phase 8 — GUI
- [ ] Toolkit spike (T6)
- [ ] `tm-gui`: overview, process/app list, why-slow, time slider, host switcher

## Phase 9 — Release
- [ ] deb packages per component, static tarballs
- [ ] Docs: install, security model, remote setup with forced-command keys
- [ ] Security review
- [ ] Reproducible paths in release binaries (`trim-paths`), so builds do not leak the builder's home path
- [ ] Check the declared minimum Rust version in CI
- [ ] Move CI to GitHub Actions before accepting outside contributions
- [ ] Install test: Ubuntu, Raspberry Pi, Alpine

## Post-v1
- [ ] Actions (kill/renice/units) via polkit helper + audit log
- [ ] Alerts
- [ ] Optional restricted agent
- [ ] Flatpak GUI
