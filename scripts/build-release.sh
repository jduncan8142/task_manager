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
# The builds use zig as C compiler and linker (zstd-sys is C), at the
# versions they were checked with:
#   pip install ziglang==0.17.1      (or zig 0.17 from ziglang.org,
#                                     checked against its signature)
#   cargo install cargo-zigbuild@0.25.1 --locked
#   rustup target add x86_64-unknown-linux-musl aarch64-unknown-linux-musl \
#       aarch64-unknown-linux-gnu
#
# The checksums say the files are whole, not who built them: the builds
# are not reproducible yet, and nothing is signed.
set -euo pipefail
unset CDPATH
cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.."
export CARGO_TARGET_DIR="$PWD/target"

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

# The glibc builds ask for nothing newer than glibc 2.31 (Ubuntu 20.04,
# Debian 11, Raspberry Pi OS bullseye). The x86_64 musl build is static
# and position-independent (static-pie), so ASLR moves its code too: zig
# compiles the C, and the system's cc links with Rust's own musl. The
# aarch64 musl build is static but not yet position-independent (zig's
# linker does not make static-pie; ADR 0012).
targets=(
    x86_64-unknown-linux-gnu
    x86_64-unknown-linux-musl
    aarch64-unknown-linux-musl
    aarch64-unknown-linux-gnu
)
glibc_floor=2.31

step() { printf '\n==> %s\n' "$*"; }

step "tools"
rustc --version
cargo-zigbuild --version
python3 -m ziglang version 2>/dev/null || zig version

if command -v zig >/dev/null; then zig=(zig); else zig=(python3 -m ziglang); fi
# zig as the C compiler of the x86_64 musl build, without the --target
# that the cc crate adds in Rust's spelling.
wrappers=$CARGO_TARGET_DIR/zig-cc
mkdir -p -- "$wrappers"
printf '#!/bin/sh\nfor a; do shift; case $a in --target=*) ;; *) set -- "$@" "$a" ;; esac; done\nexec %s cc -target x86_64-linux-musl -fno-sanitize=undefined "$@"\n' \
    "${zig[*]}" >"$wrappers/x86_64-musl-cc"
printf '#!/bin/sh\nexec %s ar "$@"\n' "${zig[*]}" >"$wrappers/ar"
chmod +x -- "$wrappers/x86_64-musl-cc" "$wrappers/ar"

# The builder's paths are not kept in the binaries.
remap="--remap-path-prefix=$PWD=. --remap-path-prefix=${CARGO_HOME:-$HOME/.cargo}=cargo"
remap+=" --remap-path-prefix=${RUSTUP_HOME:-$HOME/.rustup}=rustup"

out=target/dist
rm -rf -- "$out"
for target in "${targets[@]}"; do
    step "build $target"
    case $target in
        *-gnu)
            RUSTFLAGS="$remap" \
                cargo-zigbuild zigbuild --release --locked -p tmcore --target "$target.$glibc_floor" ;;
        x86_64-unknown-linux-musl)
            CC_x86_64_unknown_linux_musl="$wrappers/x86_64-musl-cc" \
                AR_x86_64_unknown_linux_musl="$wrappers/ar" \
                RUSTFLAGS="$remap -C relocation-model=pie -C target-feature=+crt-static" \
                cargo build --release --locked -p tmcore --target "$target" ;;
        *)
            RUSTFLAGS="$remap" \
                cargo-zigbuild zigbuild --release --locked -p tmcore --target "$target" ;;
    esac
    mkdir -p -- "$out/$target"
    cp -- "target/$target/release/tmcore" "$out/$target/tmcore"
done

if $test_too; then
    step "test on x86_64-unknown-linux-musl"
    CC_x86_64_unknown_linux_musl="$wrappers/x86_64-musl-cc" \
        AR_x86_64_unknown_linux_musl="$wrappers/ar" \
        cargo test --locked --workspace --target x86_64-unknown-linux-musl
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

if command -v file >/dev/null; then
    step "kinds"
    file -- "$out"/*/tmcore
    if ! file -- "$out/x86_64-unknown-linux-musl/tmcore" | grep -q 'static-pie linked'; then
        echo "x86_64-unknown-linux-musl: not a static-pie executable" >&2
        exit 1
    fi
fi

step "checksums"
(cd -- "$out" && sha256sum -- */tmcore | tee SHA256SUMS)
