#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copies the pre-push hook into this clone's own git hooks directory.
#
# The hook is copied rather than enabled through core.hooksPath on purpose:
# with hooksPath pointing into the work tree, checking out someone else's
# branch would activate whatever hooks that branch carries. Run this again
# after the tracked hook changes.
set -euo pipefail
unset CDPATH
cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.."

# With core.hooksPath set, git ignores the hooks directory this script
# installs into, and that path may be shared with other repositories.
if configured=$(git config --get core.hooksPath); then
    echo "install-hooks: core.hooksPath is set to '$configured', so git would not run the hook." >&2
    echo "Unset it first: git config --unset core.hooksPath (add --global if it is set globally)." >&2
    exit 1
fi

hooks="$(git rev-parse --git-common-dir)/hooks"
mkdir -p "$hooks"
install -m 0755 scripts/hooks/pre-push "$hooks/pre-push"
echo "Installed $hooks/pre-push"
