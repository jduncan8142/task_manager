# SPDX-License-Identifier: GPL-3.0-or-later
#
# tm agentless probe: read by `sh -s` on a host with nothing installed.
# It reads, and writes nothing but its standard output: the files tm
# samples from, twice, a second apart, each file as hex (od, POSIX).
#
#   H <clock ticks> <page size> <arch> <uid>     once, first
#   C <unix seconds>                             at each capture
#   F <path>                                     a file; its bytes follow
#   <hex lines>                                  as od -An -v -tx1 writes
#   X                                            the end
#
# Paths are relative to /. A name with a line break in it breaks only
# its own file, which the reader passes over.
export LC_ALL=C
cd / || exit 1
dump() {
    for f in "$@"; do
        [ -r "$f" ] || continue
        printf 'F %s\n' "$f"
        od -An -v -tx1 -N 262144 "$f" 2>/dev/null
    done
}
capture() {
    printf 'C %s\n' "$(date +%s)"
    dump proc/uptime proc/stat proc/meminfo proc/loadavg proc/vmstat \
        proc/pressure/cpu proc/pressure/memory proc/pressure/io proc/pressure/irq \
        proc/sys/kernel/hostname proc/sys/kernel/osrelease etc/os-release
    n=0
    for d in proc/[0-9]*; do
        n=$((n + 1))
        [ "$n" -le 20000 ] || break
        dump "$d/stat" "$d/status" "$d/cmdline" "$d/cgroup" "$d/io"
    done
    if [ -r sys/fs/cgroup/cgroup.controllers ]; then
        find sys/fs/cgroup -maxdepth 8 -type d 2>/dev/null | head -n 2000 |
            while IFS= read -r d; do
                dump "$d/cgroup.controllers" "$d/cpu.stat" "$d/memory.events" \
                    "$d/memory.max" "$d/memory.current" "$d/pids.current" \
                    "$d/cpu.pressure" "$d/memory.pressure" "$d/io.pressure" \
                    "$d/irq.pressure"
            done
    fi
}
printf 'H %s %s %s %s\n' "$(getconf CLK_TCK)" "$(getconf PAGESIZE)" "$(uname -m)" "$(id -u)"
capture
sleep 1
capture
printf 'X\n'
