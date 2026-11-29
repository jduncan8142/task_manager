#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copies the pre-push hook into this clone's git hooks directory.
#
# The hook is copied rather than enabled through core.hooksPath on purpose:
# with hooksPath pointing into the work tree, checking out someone else's
# branch would activate whatever hooks that branch carries. Run this again
# after the tracked hook changes.
set -euo pipefail
unset CDPATH
cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.."

hooks=$(git rev-parse --git-path hooks)
mkdir -p "$hooks"
install -m 0755 scripts/hooks/pre-push "$hooks/pre-push"
echo "Installed $hooks/pre-push"
