# 0001: Initial design decisions

Date: 2026-11-28. Status: accepted.

## Context

A survey of Linux task managers and system monitors found no tool that is at
once visual, deep enough for troubleshooting, available as GUI, CLI/TUI and
AI (MCP) interfaces, secure, light, Wayland-native, and able to show remote
systems. The gap is architectural: one light collector with a stable API
feeding several front ends, with history. PLAN.md has the full design.

## Decisions

1. **Core plus add-ons.** `tmcore` is one binary holding the collector,
   history store and JSON API. `tm` (CLI/TUI), `tm-gui` and `tm-mcp` are
   separate add-ons that talk to it through a shared client library. A system
   installs only what it needs; optional collectors become cargo features
   when they arrive (phase 6).
2. **Rust**, for memory safety and a small footprint. `unsafe` is forbidden
   by the workspace lint table. A crate that needs it (the eBPF helper,
   runtime loading of NVML) declares its own lint table instead of inheriting
   that one, which keeps the exception visible in one place.
3. **GPL-3.0-or-later**, developed in public on GitHub. This allows reuse of
   GPL code from existing monitors.
4. **Unprivileged by default.** The core runs as a user service. An optional
   system mode gives whole-machine depth. No setuid binaries, ever.
5. **System-mode visibility is per caller**, decided from socket peer
   credentials: full detail for processes the caller owns or whose group is
   one of the caller's groups; root sees everything; otherwise only what
   `/proc` already shows that user.
6. **Remote access over SSH only**, using the system `ssh(1)`:
   `ssh host tmcore --stdio`. The core never listens on the network. Hosts
   without the core are reached by an ephemeral static binary in the user's
   cache directory, or by a probe that writes nothing to the host. Remote
   targets are x86_64 and ARM64, with or without systemd.
7. **History**: 24 hours at full detail and 7 days of one-minute rollups on
   disk by default, configurable, with a hard size cap.
8. **Long-term export** goes to an existing external time-series server that
   is not part of this project. The server and protocol are not chosen yet,
   so export sits behind a sink trait. Off by default.
9. **Version 1 is read-only.** Kill, renice and unit control come later,
   through a polkit-gated helper with an audit log.
10. **Secret redaction** of command-line arguments is on by default in
    history, export and MCP, and is configurable.
11. **MCP** speaks stdio by default. An authenticated HTTP mode is optional
    and off unless the user enables it.
12. **Support floor**: Linux 5.10 and newer. cgroup v2 is the target; cgroup
    v1 hosts get best-effort support without cgroup features.
13. **The schema is the contract.** One versioned set of Rust types
    (`tm-schema`) defines the JSON output, the wire protocol payloads, the
    MCP tool results and the history records. Version 0 is unstable; from
    version 1 on, changes within a major version are additive only. The types
    need a self-describing encoding with named fields (JSON, CBOR,
    MessagePack), which rules out positional formats such as postcard.
14. **CI runs locally** for now (`scripts/ci.sh` and a pre-push hook copied
    into `.git/hooks`), not on GitHub Actions.
15. **The GUI toolkit is undecided.** It will be chosen by a measured spike
    when the GUI phase starts.

## Consequences

- The schema has to be designed early and changed carefully, since everything
  depends on it.
- A component that only relays snapshots inside one trust boundary forwards
  the original JSON; reading into the typed model and writing it back would
  drop anything a newer writer added. A component that passes data across a
  boundary (to a terminal, a model, another organisation) does the opposite
  and re-emits from the typed model, so nothing uninspected gets through.
- The JSON Schema describes shape only. A document that validates is
  well-formed, not safe: sizes and ranges are not bounded by it. (Since
  [0003](0003-history.md) it does bound how many items a list holds.)
- Text in a snapshot (process names, command lines, cgroup paths, hostname)
  is chosen by whatever runs on the host. The redaction flag on a command
  line is the writer's claim; every sink applies its own redaction to data
  it did not collect.
- Parsers are kept separate from file readers so the same code can parse
  `/proc` text captured from a remote host. That text is untrusted input, so
  parsers get fuzz targets.
- The HTTP mode of `tm-mcp` is the only optional network listener and the
  largest attack surface; it needs its own threat-model review before release.
- Local-only CI means nothing checks outside contributions automatically.
  This must change before the project accepts them.
