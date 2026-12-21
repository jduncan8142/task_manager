# 0012: Builds for musl and aarch64

Date: 2026-12-21. Status: accepted (glibc and static musl builds for
x86_64 and aarch64 are the plan's, PLAN.md section 5; zig as the cross
toolchain is the author's choice).

## Decisions

1. **`scripts/build-release.sh`** builds `tmcore` for
   `x86_64-unknown-linux-gnu`, `x86_64-unknown-linux-musl`,
   `aarch64-unknown-linux-musl` and `aarch64-unknown-linux-gnu`, into
   `target/dist/<target>/tmcore` with a `SHA256SUMS`, and prints the
   versions of the tools it used. The musl builds are static.
2. **zig compiles the C, and links the cross builds.** `zstd-sys`
   (history compression) is C, so each target needs a C compiler: zig
   is one for all four, from one package, where the alternative is a
   cross gcc per target (Ubuntu has none for aarch64 musl). The glibc
   builds and the aarch64 musl build are linked by zig through
   `cargo-zigbuild`. The x86_64 musl build is linked by the system's
   `cc` with Rust's own musl, which makes a static-pie executable (zig's
   linker does not), so ASLR moves its code as it does a glibc
   build's. The versions it was checked with are pinned in the script's
   header: `ziglang==0.17.1` from PyPI (a repackaging of zig's release;
   zig's own tarball, checked against its signature, does as well) and
   `cargo-zigbuild@0.25.1`.
3. **The glibc builds need glibc 2.31 or newer** (Ubuntu 20.04,
   Debian 11, Raspberry Pi OS bullseye), for both architectures.
4. **`--test`** runs the workspace's tests on x86_64 musl, and runs
   `tmcore query` from each aarch64 build under `qemu-aarch64` where it
   is installed (the glibc one with the cross libc at
   `/usr/aarch64-linux-gnu`, Debian's `libc6-arm64-cross`).
5. **Not in `scripts/ci.sh`**: it needs zig, three targets and some
   minutes. Run it before a release and after changing a C or native
   dependency.

## Consequences

- Measured in the sandbox on 2026-12-21: all four build; the tests
  pass on x86_64 musl (the same counts as glibc); `tmcore query` answers
  from both aarch64 builds under qemu, and `tmcore stdio` from the musl
  one. Sizes about 2.2 to 2.6 MiB each. No aarch64 hardware was used;
  the plan's Pi is phase 9.
- The aarch64 musl build is static but not position-independent: its
  code sits at a fixed address. To mend before it is shipped or copied
  to hosts (tier 2).
- The checksums say the files are whole, not who built them: nothing is
  signed, and the builds are not reproducible (the builder's paths are
  remapped out, but nothing else is fixed). Signing and reproducible
  builds are phase 9's (release).
- NVML (NVIDIA, phase 6) cannot be loaded by a static build, as the
  plan says; the musl builds will lack it.
