# TODO — Task Manager

See PLAN.md for design and phase exit criteria. Check items off as they complete.

## Now: planning
- [x] Landscape research (2026-11-28)
- [x] Module breakdown and first design decisions
- [x] PLAN.md draft v1
- [x] Answer open questions, round 1 (PLAN.md v2)
- [x] Names: `tmcore`, `tm`, `tm-gui`, `tm-mcp`, `tm-helper`
- [x] Kernel floor 5.10 and system-mode visibility rule confirmed
- [ ] Records server protocol (unknown; decide at phase 7)
- [ ] Check crates.io availability of `tm-*` names

## Phase 0 — Foundations
- [x] `git init`, GPL-3.0-or-later LICENSE, README, .gitignore
- [x] Public GitHub repo, synced locally
- [x] Cargo workspace with `tm-schema` and `tmcore`; other crates are added when their phase starts
- [x] Local CI: `scripts/ci.sh` (fmt, clippy, test, cargo-deny) + pre-push hook. No GitHub Actions for now.
- [x] ADR log (`docs/adr/`), record decisions from PLAN.md section 2
- [x] `tm-schema` v0: host, process, cgroup, pressure, event, capability types + JSON Schema generation (query/response types come with the protocol in phase 3)
- [x] `tmcore schema` prints the JSON Schema
- [ ] Review schema v0 and merge the Phase 0 PR (Jason)
- [ ] Capture and sanitize `/proc`, `/sys`, cgroup fixtures for parser tests (public repo: no real command lines, hostnames or usernames)

## Phase 1 — Core MVP
- [ ] `Source` abstraction (local fs vs captured blob)
- [ ] Collectors: `host`, `proc`, `cgroup` (+PSI)
- [ ] Sampler with tiered intervals and self-budget
- [ ] RAM ring buffer
- [ ] `tmcore query --json`
- [ ] Benchmark harness vs htop/btop/below (T2)
- [ ] Parser choice: crates vs hand-rolled (T3)

## Phase 2 — History
- [ ] Store format spike (T1)
- [ ] `tm-store`: full-res tier, rollup tier, retention, hard size cap
- [ ] Event log: OOM kills, PSI threshold crossings
- [ ] `--at` queries
- [ ] systemd user unit for the recorder

## Phase 3 — API + remote
- [ ] Protocol spec (JSON-RPC over NDJSON), versioning, capability handshake
- [ ] Unix socket server with peer-cred check; `--stdio` mode
- [ ] Subscribe/stream
- [ ] `tm-client`: local, SSH, host registry from `~/.ssh/config`
- [ ] Agentless probe script + parsing
- [ ] musl + aarch64 builds
- [ ] Fuzz targets for parsers

## Phase 4 — CLI/TUI
- [ ] `tm` subcommands: overview, top, ps, cgroups, history, hosts
- [ ] ratatui TUI: live, time scrub, host switch

## Phase 5 — Analysis + MCP
- [ ] `tm-analyze`: PSI-first triage with evidence
- [ ] `tm why` in CLI/TUI
- [ ] Redaction layer (default on, configurable), shared by history, export, MCP
- [ ] `tm-mcp` read-only tools over stdio; text capping
- [ ] Test with an MCP client end to end
- [ ] MCP HTTP auth spike (T7) and threat-model review
- [ ] `tm-mcp` HTTP service mode: loopback bind, mandatory auth, Host/Origin checks, call log

## Phase 6 — Depth
- [ ] Collectors: `systemd`, `gpu`, `hwmon`, `containers`, `journal`, `detail`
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
- [ ] Install test: Ubuntu, Raspberry Pi, Alpine

## Post-v1
- [ ] Actions (kill/renice/units) via polkit helper + audit log
- [ ] Alerts
- [ ] Optional restricted agent
- [ ] Flatpak GUI
