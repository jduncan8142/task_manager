# 0012: Builds for musl and aarch64

Date: 2026-12-21. Status: accepted (glibc and static musl builds for
x86_64 and aarch64 are the plan's, PLAN.md section 5; zig as the cross
toolchain is the author's choice).

## Decisions

1. **`scripts/build-release.sh`** builds `tmcore` for
   `x86_64-unknown-linux-gnu` (natively), `x86_64-unknown-linux-musl`,
   `aarch64-unknown-linux-musl` and `aarch64-unknown-linux-gnu`, into
   `target/dist/<target>/tmcore` with a `SHA256SUMS`. The musl builds
   are static.
2. **zig, through `cargo-zigbuild`, cross-compiles and links.**
   `zstd-sys` (history compression) is C, so each target needs a C
   compiler for it: zig is one for all four, from one package
   (`pip install ziglang`, or a distribution's zig), where the
   alternative is a cross gcc per target (Ubuntu has none for aarch64
   musl). The release profile is unchanged.
3. **The aarch64 glibc build needs glibc 2.31 or newer** (Ubuntu 20.04,
   Debian 11, Raspberry Pi OS bullseye). The x86_64 glibc build is
   built against the build machine's glibc, as `cargo build` makes it.
4. **`--test`** runs the workspace's tests on x86_64 musl, and runs
   `tmcore query` from each aarch64 build under `qemu-aarch64` where it
   is installed (the glibc one with the cross libc at
   `/usr/aarch64-linux-gnu`, Debian's `libc6-arm64-cross`).
5. **Not in `scripts/ci.sh`**: it needs zig, three targets and about
   three minutes. Run it before a release and after changing a C or
   native dependency.

## Consequences

- Measured in the sandbox on 2026-12-21: all four build; the tests
  pass on x86_64 musl (the same counts as glibc); `tmcore query` and
  `tmcore stdio` answer from both aarch64 builds under qemu. Sizes:
  2.4 MiB (x86_64 glibc), 2.6 MiB (x86_64 musl), 2.2 MiB (each
  aarch64). No aarch64 hardware was used; the plan's Pi is phase 9.
- NVML (NVIDIA, phase 6) cannot be loaded by a static build, as the
  plan says; the musl builds will lack it.
- The tier-2 remote mode (a static binary copied to the host) can use
  the musl builds once it is built.
