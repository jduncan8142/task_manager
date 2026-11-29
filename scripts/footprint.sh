#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Measures the CPU time and memory a command uses over a period.
#
# Usage: scripts/footprint.sh [--pty] <seconds> <command> [args...]
#
# --pty runs the command on a pseudo-terminal (160x50), for full-screen
# tools such as htop or btop. Prints one line:
#   <command>  cpu=<percent of one CPU>  rss=<KiB>  peak=<KiB>
set -euo pipefail

pty=false
if [ "${1:-}" = "--pty" ]; then
    pty=true
    shift
fi
if [ $# -lt 2 ]; then
    sed -n '4,9s/^# \{0,1\}//p' "$0" >&2
    exit 2
fi
seconds=$1
shift

if $pty; then
    quoted=$(printf '%q ' "$@")
    TERM=xterm-256color script -qfec "stty rows 50 cols 160; exec $quoted" /dev/null >/dev/null 2>&1 &
    wrapper=$!
    sleep 1
    pid=$(pgrep -P "$wrapper" | head -n 1)
else
    "$@" >/dev/null 2>&1 &
    wrapper=$!
    pid=$wrapper
fi
trap 'kill "$pid" "$wrapper" 2>/dev/null || true' EXIT

if [ -z "${pid:-}" ] || [ ! -d "/proc/$pid" ]; then
    echo "footprint: '$1' did not start" >&2
    exit 1
fi

# utime + stime, in clock ticks. Fields are counted after the command name,
# which may itself contain spaces.
ticks() { sed 's/.*) //' "/proc/$pid/stat" | awk '{ print $12 + $13 }'; }

before=$(ticks)
sleep "$seconds"
after=$(ticks)
rss=$(awk '/^VmRSS:/ { print $2 }' "/proc/$pid/status")
peak=$(awk '/^VmHWM:/ { print $2 }' "/proc/$pid/status")
awk -v name="$1" -v used="$((after - before))" -v hz="$(getconf CLK_TCK)" \
    -v seconds="$seconds" -v rss="$rss" -v peak="$peak" \
    'BEGIN { printf "%-10s cpu=%.2f%%  rss=%d KiB  peak=%d KiB\n", name, used / hz / seconds * 100, rss, peak }'
