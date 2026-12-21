#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Builds tmcore for the targets of PLAN.md section 5: glibc and static
# musl, for x86_64 and aarch64 (ADR 0012). The binaries go to
# target/dist/<target>/tmcore, with a SHA256SUMS beside them.
#
#   scripts/build-release.sh           build all four
#   scripts/build-release.sh --test    also run the tests on x86_64 musl,
#                                      and smoke-test the aarch64 builds
#                                      under qemu-aarch64 if it is there
#
# The cross builds use zig as C compiler and linker (zstd-sys is C):
#   pip install ziglang        (or zig from your distribution, 0.13+)
#   cargo install cargo-zigbuild --locked
#   rustup target add x86_64-unknown-linux-musl aarch64-unknown-linux-musl \
#       aarch64-unknown-linux-gnu
set -euo pipefail
unset CDPATH
cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.."

test_too=false
case "${1:-}" in
    "") ;;
    --test) test_too=true ;;
    *) echo "usage: $0 [--test]" >&2; exit 2 ;;
esac

if ! command -v cargo-zigbuild >/dev/null; then
    echo "cargo-zigbuild is required: cargo install cargo-zigbuild --locked" >&2
    exit 1
fi

# The glibc build for aarch64 asks for nothing newer than glibc 2.31
# (Ubuntu 20.04, Debian 11, Raspberry Pi OS bullseye); the native x86_64
# one is built against the build machine's glibc.
targets=(
    x86_64-unknown-linux-gnu
    x86_64-unknown-linux-musl
    aarch64-unknown-linux-musl
    aarch64-unknown-linux-gnu
)
glibc_floor=2.31

step() { printf '\n==> %s\n' "$*"; }

out=target/dist
rm -rf -- "$out"
for target in "${targets[@]}"; do
    step "build $target"
    case $target in
        x86_64-unknown-linux-gnu)
            cargo build --release --locked -p tmcore --target "$target" ;;
        *-gnu)
            cargo zigbuild --release --locked -p tmcore --target "$target.$glibc_floor" ;;
        *)
            cargo zigbuild --release --locked -p tmcore --target "$target" ;;
    esac
    mkdir -p -- "$out/$target"
    cp -- "target/$target/release/tmcore" "$out/$target/tmcore"
done

if $test_too; then
    step "test on x86_64-unknown-linux-musl"
    cargo-zigbuild test --locked --workspace --target x86_64-unknown-linux-musl
    for target in aarch64-unknown-linux-musl aarch64-unknown-linux-gnu; do
        if [[ $target == *-gnu && ! -d /usr/aarch64-linux-gnu ]]; then
            echo "(no aarch64 glibc at /usr/aarch64-linux-gnu: $target not run)"
            continue
        fi
        if command -v qemu-aarch64 >/dev/null; then
            step "smoke test $target under qemu"
            qemu-aarch64 -L /usr/aarch64-linux-gnu "$out/$target/tmcore" query >/dev/null
            echo "query: ok"
        else
            echo "(no qemu-aarch64: $target not run)"
        fi
    done
fi

step "checksums"
(cd -- "$out" && sha256sum -- */tmcore | tee SHA256SUMS)
file -- "$out"/*/tmcore
