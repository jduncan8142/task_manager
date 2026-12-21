# SPDX-License-Identifier: GPL-3.0-or-later
#
# tm agentless probe: read by `sh -s` on a host with nothing installed.
# It reads, and writes nothing but its standard output: the files tm
# samples from, twice, a second apart, each file as hex (od).
#
#   H tmprobe1 <clock ticks> <page size> <arch> <uid>   once, first
#   C <unix seconds>                             at each capture
#   F <path>                                     a file; its bytes follow
#   <hex lines>                                  as od -An -v -tx1 writes
#   T processes|cgroups                          a capture was cut short
#   X                                            the end
#
# Paths are relative to /. Lines before the H line (a login script's
# chatter) are passed over by the reader. Needs od with -A, -t and -N
# (POSIX; busybox's with CONFIG_DESKTOP), find with -maxdepth and
# -mindepth, and date +%s.
export LC_ALL=C
cd / || exit 1
MAX_PROCESSES=4000
MAX_CGROUPS=2000
dump() {
    for f in "$@"; do
        [ -r "$f" ] || continue
        # Only a file that could be read is sent.
        x=$(od -An -v -tx1 -N 262144 "$f" 2>/dev/null) || continue
        printf 'F %s\n%s\n' "$f" "$x"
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
        if [ "$n" -gt "$MAX_PROCESSES" ]; then
            printf 'T processes\n'
            break
        fi
        dump "$d/stat" "$d/status" "$d/cmdline" "$d/cgroup" "$d/io"
    done
    [ -r sys/fs/cgroup/cgroup.controllers ] || return 0
    # Level by level, nearest the root first, as tm reads the tree, so a
    # cut costs the deepest levels. Names are split at line breaks (no
    # here-document: some shells keep one in a temporary file); the
    # pieces of a name with a line break in it that are not below
    # sys/fs/cgroup are passed over.
    n=0
    depth=0
    set -f
    newline='
'
    while [ "$depth" -le 64 ]; do
        found=$(find sys/fs/cgroup -xdev -mindepth "$depth" -maxdepth "$depth" -type d 2>/dev/null)
        [ -n "$found" ] || break
        saved_ifs=$IFS
        IFS=$newline
        for d in $found; do
            IFS=$saved_ifs
            case $d in sys/fs/cgroup | sys/fs/cgroup/*) ;; *) continue ;; esac
            n=$((n + 1))
            if [ "$n" -gt "$MAX_CGROUPS" ]; then
                printf 'T cgroups\n'
                set +f
                return 0
            fi
            dump "$d/cgroup.controllers" "$d/cpu.stat" "$d/memory.events" \
                "$d/memory.max" "$d/memory.current" "$d/pids.current" \
                "$d/cpu.pressure" "$d/memory.pressure" "$d/io.pressure" \
                "$d/irq.pressure"
        done
        IFS=$saved_ifs
        depth=$((depth + 1))
    done
    set +f
}
ticks=$(getconf CLK_TCK 2>/dev/null) || ticks=100
page=$(getconf PAGESIZE 2>/dev/null) || page=4096
printf 'H tmprobe1 %s %s %s %s\n' "${ticks:-100}" "${page:-4096}" "$(uname -m)" "$(id -u)"
capture
sleep 1
capture
printf 'X\n'
