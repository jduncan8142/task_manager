#!/usr/bin/env bash
# Local CI. Run before pushing; the pre-push hook runs it automatically.
# CI is local-only for now (no GitHub Actions).
set -euo pipefail
cd "$(dirname "$0")/.."

if ! cargo deny --version >/dev/null 2>&1; then
    echo "cargo-deny is required: cargo install cargo-deny --locked" >&2
    exit 1
fi

step() { printf '\n==> %s\n' "$*"; }

step "cargo fmt --check"
cargo fmt --all -- --check

step "cargo clippy"
cargo clippy --workspace --all-targets --locked -- -D warnings

step "cargo test"
cargo test --workspace --locked

step "cargo deny check"
cargo deny check

printf '\nCI passed.\n'
