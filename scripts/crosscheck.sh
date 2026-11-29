#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Compares one tmcore snapshot with what ps, /proc and systemd-cgtop report
# for the same machine at (nearly) the same moment.
#
# Usage: scripts/crosscheck.sh [path-to-tmcore]
#
# Prints one line per comparison and exits 1 if any differs by more than the
# tolerance noted on the line. Values that move between two readings (memory,
# task counts) are compared loosely; identities are compared exactly.
#
# What it does not cover: rates other than host CPU use (per-process and
# per-cgroup CPU, I/O), which no second tool reports over the same window;
# and pressure, load, swap, process state, I/O totals and cgroup CPU totals.
# Those rest on the unit tests, which feed the sampler known input.
set -euo pipefail
unset CDPATH
cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.."

tmcore=${1:-target/release/tmcore}
snapshot=$(mktemp)
trap 'rm -f "$snapshot"' EXIT
# The host's CPU counters just before and just after, to compare its use
# over (nearly) the window the snapshot covers.
read -r stat_before </proc/stat
"$tmcore" query --interval-ms 1000 >"$snapshot"
read -r stat_after </proc/stat

cgtop=""
if command -v systemd-cgtop >/dev/null 2>&1; then
    cgtop=$(systemd-cgtop --batch --iterations=1 --raw --order=path 2>/dev/null || true)
fi

SNAPSHOT="$snapshot" CGTOP="$cgtop" STAT_BEFORE="$stat_before" STAT_AFTER="$stat_after" \
    python3 - <<'PY'
import json, os, subprocess, sys

snapshot = json.load(open(os.environ["SNAPSHOT"]))
failures = 0

def check(label, ours, theirs, tolerance=0.0, slack=0):
    """tolerance is a fraction of the reference value and slack an absolute
    allowance; with neither, the values must be equal."""
    global failures
    if isinstance(theirs, (int, float)) and (tolerance or slack):
        ok = abs(ours - theirs) <= max(tolerance * abs(theirs), slack)
    else:
        ok = ours == theirs
    failures += not ok
    allowed = ([f"{tolerance:.0%}"] if tolerance else []) + ([str(slack)] if slack else [])
    note = "within " + " or ".join(allowed) if allowed else "exact"
    print(f"{'ok  ' if ok else 'DIFF'} {label:34} tmcore={ours!s:>16} reference={theirs!s:>16} ({note})")

def ps(pid, field):
    return subprocess.run(["ps", "-o", f"{field}=", "-p", str(pid)],
                          capture_output=True, text=True).stdout.strip()

meminfo = {line.split(":")[0]: int(line.split()[1]) * 1024
           for line in open("/proc/meminfo") if line.split()[1].isdigit()}
check("memory.total", snapshot["memory"]["total"], meminfo["MemTotal"])
check("memory.available", snapshot["memory"]["available"], meminfo["MemAvailable"], 0.05)
check("host.cpus", snapshot["host"]["cpus"], os.cpu_count())
check("host.kernel", snapshot["host"]["kernel"], os.uname().release)

def cpu_times(line):
    """Busy and total time from the first line of /proc/stat. Idle and
    iowait are not busy; guest time is already part of user time."""
    values = [int(field) for field in line.split()[1:9]]
    return sum(values) - values[3] - values[4], sum(values)

busy_before, total_before = cpu_times(os.environ["STAT_BEFORE"])
busy_after, total_after = cpu_times(os.environ["STAT_AFTER"])
check("cpu.usage (share of all CPUs)", snapshot["cpu"]["usage"],
      round((busy_after - busy_before) / max(total_after - total_before, 1), 4), slack=0.05)

count = sum(1 for name in os.listdir("/proc") if name.isdigit())
check("number of processes", len(snapshot["processes"]), count, 0.03, 10)

def proc_file(pid, name):
    try:
        return open(f"/proc/{pid}/{name}", "rb").read()
    except OSError:
        return None

def fail(label, why):
    global failures
    failures += 1
    print(f"DIFF {label:34} {why}")

# Process 1, and the busiest long-lived process of the invoking user: one
# with CPU time and threads worth comparing.
mine = subprocess.run(["ps", "-u", str(os.getuid()), "-o", "pid=,etimes=,cputimes=", "--sort=-cputimes"],
                      capture_output=True, text=True).stdout.split("\n")
mine = [int(line.split()[0]) for line in mine if line.split() and int(line.split()[1]) > 60]
by_pid = {p["pid"]: p for p in snapshot["processes"]}
for pid in [1] + mine[:1]:
    ours = by_pid.get(pid)
    if ours is None:
        fail(f"pid {pid}", "is not in the snapshot")
        continue
    membership = proc_file(pid, "cgroup")
    if membership is not None:
        paths = [line.split("::", 1)[1] for line in membership.decode().splitlines()
                 if line.startswith("0::")]
        check(f"pid {pid} cgroup", ours.get("cgroup"), paths[0] if paths else None)
    arguments = proc_file(pid, "cmdline")
    if arguments:
        # The start of the program only: later arguments may be masked,
        # and a long first argument is clipped (some programs rewrite their
        # command line into one long string).
        check(f"pid {pid} program", ours["cmdline"][0][:48],
              arguments.split(b"\0")[0].decode(errors="replace")[:48])
    check(f"pid {pid} name", ours["name"], ps(pid, "comm")[:15])
    check(f"pid {pid} ppid", ours["ppid"], int(ps(pid, "ppid")))
    check(f"pid {pid} effective uid", ours["uid"], int(ps(pid, "euid")))
    check(f"pid {pid} effective gid", ours["gid"], int(ps(pid, "egid")))
    check(f"pid {pid} threads", ours["threads"], int(ps(pid, "nlwp")), 0.2)
    # tmcore takes this from /proc/<pid>/stat, where the kernel keeps an
    # approximate counter; ps reads the exact VmRSS.
    check(f"pid {pid} rss (bytes)", ours["rss"], int(ps(pid, "rss")) * 1024, 0.10, 2 << 20)
    hours, minutes, seconds = (int(x) for x in ps(pid, "cputimes").split(":")) \
        if ":" in ps(pid, "cputimes") else (0, 0, int(ps(pid, "cputimes")))
    check(f"pid {pid} cpu time (s)", ours["cpu_time_us"] // 1_000_000,
          hours * 3600 + minutes * 60 + seconds, 0.05)
    start = int(float(subprocess.run(
        ["date", "-d", ps(pid, "lstart"), "+%s"], capture_output=True, text=True).stdout))
    check(f"pid {pid} start time (s)", ours["start_time_ms"] // 1000, start, slack=2)

cgroups = {c["path"]: c for c in snapshot["cgroups"]}
compared = 0
for line in os.environ["CGTOP"].splitlines():
    fields = line.split()
    # Columns: path (no leading slash below the root), tasks, %cpu, memory,
    # input/s, output/s.
    path = "/" + fields[0].lstrip("/") if fields else ""
    if len(fields) < 4 or path not in ("/user.slice", "/system.slice"):
        continue
    ours = cgroups.get(path)
    if ours is None:
        compared += 1
        fail(path, "is reported by systemd-cgtop and is not in the snapshot")
        continue
    if fields[1].isdigit() and ours.get("pids") is not None:
        compared += 1
        check(f"{path} tasks", ours["pids"], int(fields[1]), 0.05, 5)
    if fields[3].isdigit() and ours.get("memory_current") is not None:
        compared += 1
        check(f"{path} memory (bytes)", ours["memory_current"], int(fields[3]), 0.05)
if not compared:
    print("skip cgroups: systemd-cgtop listed neither /user.slice nor /system.slice "
          "(not installed, or no cgroup v2)")

sys.exit(1 if failures else 0)
PY
