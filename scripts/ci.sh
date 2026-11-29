#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Local CI. Run before pushing; the pre-push hook runs it automatically.
# CI is local-only for now (no GitHub Actions).
set -euo pipefail
unset CDPATH
cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.."

if ! cargo deny --version >/dev/null 2>&1; then
    echo "cargo-deny is required: cargo install cargo-deny --locked" >&2
    exit 1
fi

step() { printf '\n==> %s\n' "$*"; }

step "cargo fmt --check"
cargo fmt --all -- --check

step "cargo clippy"
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings

step "cargo test"
cargo test --workspace --all-features --locked

# The default build leaves optional features out; it has to work too.
step "cargo clippy and test, default features"
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked --quiet

step "cargo deny check"
cargo deny check

printf '\nCI passed.\n'
