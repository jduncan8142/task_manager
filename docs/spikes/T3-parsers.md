# T3: hand-rolled parsers or the `procfs` crate?

Date: 2026-11-28. Phase 1.

**Decision: hand-rolled parsers** (`crates/tm-collect/src/parse.rs`).

## Measurement

A full pass over the process table, reading and parsing `stat`, `status`,
`cmdline`, `cgroup` and `io` for every process, 40 passes each, alternating,
release builds, on the dev workstation (578 processes):

| | Fastest | Median | Slowest |
|---|---|---|---|
| Hand-rolled (`tm-collect` parsers) | 19.0 ms | 21.1 ms | 24.6 ms |
| `procfs` 0.18 (no default features) | 28.2 ms | 30.1 ms | 34.6 ms |

A second run gave medians of 21.7 ms and 31.9 ms. The hand-rolled pass is
about 30% faster, mostly because it parses only the handful of fields it
needs and allocates less.

The comparison ran from a throwaway program that is not kept in the
repository, so `procfs` does not become a dependency.

## Why else

- The collectors must parse text captured on another host (the no-install
  remote probe), so parsing has to be separate from reading files. The
  hand-rolled parsers are plain functions over text and work on anything.
- That captured text is untrusted. Owning the parsers makes it practical to
  guarantee they never panic, cap what they keep, and fuzz them (fuzz
  targets are scheduled for phase 3; for now unit tests feed them malformed
  input).
- It keeps the dependency tree of the core small.

## Not measured

- A machine with around 5,000 processes, as PLAN.md asked. Only the dev
  workstation's process count was tested; both approaches scale linearly
  with it, so the ratio should hold, but that is an expectation, not a
  measurement.
- The `sysinfo` crate, which is aimed at cross-platform use and does not
  expose cgroups or PSI.
