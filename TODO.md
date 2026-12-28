# TODO — Task Manager

See PLAN.md for design and phase exit criteria. Check items off as they complete.

## Planning
- [x] Landscape research (2026-11-28)
- [x] Module breakdown and first design decisions
- [x] PLAN.md draft v1
- [x] Answer open questions, round 1 (PLAN.md v2)
- [x] Names: `tmcore`, `tm`, `tm-gui`, `tm-mcp`, `tm-helper`
- [x] Kernel floor 5.10 and system-mode visibility rule confirmed
- [ ] Records server protocol (unknown; decide at phase 7)
- [x] crates.io names checked: `tm` and `tm-store` are taken; rename before publishing (PLAN.md open question 3)

## Phase 0 — Foundations
- [x] `git init`, GPL-3.0-or-later LICENSE, README, .gitignore
- [x] Public GitHub repo, synced locally
- [x] Cargo workspace with `tm-schema` and `tmcore`; other crates are added when their phase starts
- [x] Local CI: `scripts/ci.sh` (fmt, clippy, test, cargo-deny) + pre-push hook installed by `scripts/install-hooks.sh`. No GitHub Actions for now.
- [x] ADR log (`docs/adr/`) recording the design decisions
- [x] `tm-schema` v0: host, process, cgroup, pressure, event, capability types + JSON Schema generation (query/response types come with the protocol in phase 3; unit, gpu and sensor types with their collectors in phase 6)
- [x] `tmcore schema` prints the JSON Schema
- [x] Phase 0 PR through the review gate (code, security, scope) and merged (#1)

## Phase 1 — Core MVP
- [x] `Source` abstraction (local fs vs captured blob)
- [x] Synthetic `/proc`, `/sys`, cgroup fixtures for parser tests (public repo: no real command lines, hostnames or usernames)
- [x] Collectors: `host`, `proc`, `cgroup` (+PSI), with OOM-kill and pressure events
- [x] Command-line redaction, on by default (heuristic; configurable patterns come in phase 5)
- [x] Sampler: rates from consecutive readings, one interval; slow-changing process facts re-read every 12th reading
- [x] `tmcore query` (one snapshot) and `tmcore run --jsonl` (stream)
- [x] Snapshot cross-checked against `ps`, `/proc` and `systemd-cgtop` (`scripts/crosscheck.sh`; result in docs/spikes/crosscheck.md)
- [x] Footprint measured with `scripts/footprint.sh` against htop and btop (T2, docs/spikes/T2-footprint.md): memory target met (4 MiB), CPU target not yet (0.6 to 0.8% at 5s)
- [x] Parser choice (T3, docs/spikes/T3-parsers.md): hand-rolled
- [x] Phase 1 PR through the review gate and merged (#2)

## Phase 2 — History

Closed 2026-12-05, by the author's reading of the maintainer's answer on the open boxes (below). What it left open is the hardening step at the start of phase 3.

- [x] Minor findings of the last Phase 1 review round: redaction (values ending where a shell would end them, pair data with spaces, programs inside shell punctuation, tokens in the user's place), OOM kills settled from the leaves up, limits on command-line size per process and per sample (ADR 0004), crosscheck script and its record
- [x] `tm-store`: full-res tier, rollup tier, retention, size cap (ADR 0003)
- [x] Both candidate formats behind one trait: segment files and SQLite (a cargo feature, removed once T1 was decided)
- [x] Event log: OOM kills, PSI threshold crossings; `tmcore events`
- [x] `tmcore run` records history; `tmcore query --at`; `tmcore history`
- [x] systemd user unit for the recorder (`dist/systemd/user/tmcore.service`; shipped, not installed)
- [x] Phase 2 PR through the review gate and merged (seven rounds)
- [x] Follow-up: a record of snapshots holds 60 MiB; a snapshot too large for one is stored without its command lines and processes' cgroup names and says so; `tmcore run` reports snapshots that were cut
- [x] Follow-up: a process that exits while `/proc` is being listed no longer stops the recorder (found by the 24-hour run, where it ended a recorder seven times in all, each restarted by systemd)
- [x] Store format spike (T1): 24h run with both formats, written up with a recommendation (docs/spikes/T1-store-format.md): segments
- [x] Unclean stops tested for both formats: kills on the dev workstation, power cuts in a guest (T1 write-up). SQLite was made to sync at every commit (`synchronous=FULL`); as first set up it lost written minutes in 16 of 22 power cuts
- [x] The records of events have a share of the cap, an eighth (ADR 0003, item 7 and its consequences), so snapshots and summaries make way for no more than that eighth of events, or for what is being written if that is more: in a test at the smallest cap a flood pushed out older events and the full snapshots of ten of its fifty minutes (nine with SQLite), and no rollup. `tmcore run` says on standard error how much history was removed for its size and not its age. The share, and that the oldest events go past it, were the choice of the change that added them (#8). On 2026-12-05 the maintainer confirmed that the oldest go. He did not speak to the size of the share: the eighth stays as built, which is the author's choice
- [x] T1 decided (phase exit criterion): segments. On 2026-12-01 the maintainer was thinking of keeping both formats until unclean stops were tested; the tests were done, and on 2026-12-05 the maintainer decided that SQLite goes if it helps neither performance nor durability. As built and measured it helped neither (T1 write-up, under its decision, with the one thing SQLite could have done and was not made to)
- [x] SQLite removed: the backend, the `sqlite` feature, `rusqlite` and the `--backend` option, and `tmcore history` no longer names a format. The minimum Rust version is 1.88 again. A directory that holds a SQLite history, or the log one left behind, is refused, with an error that names the files as the user's to delete: nothing expires them now that no recorder can open them
- [x] How often history is written, adjustable: `--write-every`, 10, 12, 15, 20, 30 or 60 seconds, default 60 (ADR 0003, item 1 and its consequences). The maintainer accepted on 2026-12-05 that a kill or a power cut loses what is in memory at the default settings, up to about 70 seconds, and asked for the setting, with a test that sets its floor, so that a short interval does not cost too much; he thought about 10 s would do on most current machines. The test is read here as a measurement (`crates/tm-store/src/measure.rs`): a day of the dev workstation's history replayed at 60, 30, 20, 15, 10 and 5 seconds. Disk is what a short interval costs: 91 MiB of snapshots a day at 60, 270 at 10, 500 at 5, with the store's processor time 12 to 24 seconds a day. The floor of 10 is the author's reading of that, and the ceiling of 60 the author's choice. At first (#10) every length from 10 to 60 was accepted. One that does not divide a minute writes up to one record more a minute, about as many as the next shorter one that does, or more, and loses more (ADR 0003, item 1). Put to the maintainer on 2026-12-06 as "at least as many records", he decided that only the six that divide a minute are accepted; review then found the "about as many, or more", and he was told. Snapshots and events are written at the interval; the one-minute summary is still written when its minute ends, so below 60 an unclean stop leaves a minute whose snapshots are partly kept and whose summary is missing until the next start, and of those snapshots only then (#12). Doing this before the phase closed was the author's choice
- [x] Two questions put to the maintainer on 2026-12-05, answered the same day. Past their share, which events go: the oldest, as built. Whether the open boxes of this phase can wait: yes, for a hardening step at the start of phase 3, ahead of the socket work. They are under phase 3 now, and with that this phase is closed: its exit criteria (T1 decided, a day's recording within the cap, a replay query that works) were met before. One question put to him the same day was answered on 2026-12-06: yes, the recorder is to make missing summaries again from stored snapshots when it starts. He approved the plan for it the same day, and it is built (#12; ADR 0003, under the consequences)
- [x] 24h recording shown to stay within the disk cap (phase exit criterion): the segments recorder with `--max-mb 64` stayed between 59 and 64 MiB once it reached the cap, as logged every ten minutes, and the pair with `--keep-full-hours 1` showed retention (docs/spikes/T1-store-format.md). The default cap of 512 MiB was not approached, and SQLite's directory took 68 MiB under a cap of 64
- [x] Limits on what a crowded machine can cost the recorder: processes and cgroups per snapshot, rollup in the making, events per record and per answer, command-line reads (ADR 0004); measured with `crates/tmcore/tests/footprint.rs`
- [x] Compress and summarize snapshots as they arrive instead of buffering a minute in memory (recorder uses 8 to 9 MiB in short runs and a median of 9.5 to 12.5 MiB over a day with segments, 4 MiB without history)
- [x] Limits on what a reader takes into memory from a history directory: one record at a time, a size per kind of record, lists no longer than the schema allows (ADR 0003 item 2)

## Phase 3 — API + remote

Closed 2026-12-26: the exit criterion was met on 2026-12-21 (docs/spikes/phase3-exit.md), and the maintainer chose to close the phase and carry its open boxes. They stay below, where their context is, and are taken up alongside phase 4 or in the phase each one names.

Hardening first, ahead of the socket work (the maintainer, 2026-12-05). These are the boxes phase 2 left open:
- [ ] Hardening step
  - [x] Settle four things (the maintainer, 2026-12-19; ADR 0005: carry on, tighten `Store::record`, cheap caps, queries outside the recorder). Three are in the boxes below: whether `tmcore run` carries on after a failed sample or write; what `Store::record` accepts (collectors, the reason it repeats); and what another user of the machine can still make the history lose, which has a box of its own. The fourth is new: where history queries are answered, since reading back a record at the limit takes more memory than the unit's ceiling leaves beside a recorder at its peak
  - [x] Built in #13 (ADR 0005 item 1): `tmcore run` carries on after a failed sample or write; a failure is said when it is the first of its kind or about a minute (50 s) after the last of that kind was said, and its mending once, when a write goes through; it ends after ten failed samples in a row, when a write finds its history directory gone, or when its lock file is removed or replaced; status 3 for a history refused on purpose or held by another recorder, kept from restarting by the unit; reports through a queue of 64 lines that drops and counts rather than block; the first reason of each kind a start could not make everything again is said, not only the first of all; a `history` that is a file is refused by name before its mode is changed; the lock is made only after the SQLite check, and a lock that is a link is refused
  - [x] Built in #14 (ADR 0005 item 2, and #13's carried minors): `Store::record` refuses a snapshot without a `proc` collector or with more collectors than a reader accepts, and repeats at most 512 characters of the reason before a cut; a record larger than its kind allows is counted as damaged by `tmcore events` and named at a start (not by `query --at`); a new segment file's directory is synced; a lock that is a FIFO or a directory is refused (status 3) without waiting; the end of a run that lost its lock writes nothing; failures of two kinds by turns are each limited; a stretch with nothing kept is not counted as a write
  - [x] Built in #15 (ADR 0005 item 3): a sample keeps at most 8 OOM kills for each owner (a user by `/user.slice/user-UID.slice`, or the tree at the top) and 64 in all, and counts those left out in the `cgroup` collector's status; a share of the events' tier for each owner is left for later, as the maintainer chose on 2026-12-21 (the store would need to account by owner across segments)
  - [x] Built in the protocol's change (ADR 0005 item 4, ADR 0008 item 4): history questions over the protocol are answered by a reader process that limits itself to 1 GiB of address space and 60 seconds. The reader's memory for a directory made to be expensive (about 900 MiB, below) is now due to be measured again
  - [x] Built in #16 (for ADR 0005 item 4): every JSON answer is written to standard output as it is made, escaped as it goes, and `query --at` reads a record a snapshot at a time, keeping only the one it answers with
  - [ ] Carried from #13 and #14's reviews: `tmcore run`'s last error line, and a refusal's, are written to standard error after the queue is finished, outside its second's bound (a full pipe nobody reads holds the exit); `query --at` passes over a record larger than its kind allows without counting it; segment files are opened without `O_NONBLOCK`, so a FIFO named like one in the owner's own history directory holds a reader
  - [ ] What another user of the machine can still make the history lose (since #15 a flood of one user's kills is bounded to 8 events a sample, ADR 0005; what follows is from before it, and its parts on cgroups with long names and rollups stand), which needs no socket (figures in ADR 0003, under its consequences): the machine's own older events, and more cheaply than before events had a share; the day of full detail, down to minutes, by cgroups and processes with long names, with events or without; rollups, by rollups made large and one a sample. Below 60 seconds of `--write-every`, what such a user adds to every sample costs up to as many times as much as there are records in a minute (6 at 10), so the day of full detail goes, and the events' share fills, up to that much sooner; the worst cases above and the rollups are unchanged (ADR 0003). Such a user can also keep the recorder from writing by filling a filesystem they share with it; since #13 it keeps running and says so, and writes again when there is room. Options that reviewers named: a stored snapshot leaves its events to the events' records; cgroup paths stored once for a record; a limit on events, or on the bytes of paths, for each cgroup subtree; a bound on the text a rollup carries; one rollup a minute however many records the minute is split into; a floor for rollups. For events over their share the maintainer chose on 2026-12-05 that the oldest go, as built: one burst (about 26 samples at the default cap) erases the week of events before it, and hiding later events takes a flood that is kept up. The other rule, new events refused and counted, was not taken: the same burst would fill the share, and nothing new would be recorded until those events were a week old. Nothing in the history says that the cap removed data, so `tmcore history` cannot
  - [ ] Carried from the reviews of the Phase 2 PR; none of them held up phase 2:
    - Tests still missing (since #17, every list reader of the schema is tested at its limit and one past it, a test of the source checks that every list field uses its reader and publishes the same limit, and the order of records that start at the same time is tested): the sampler's clamp to the list limits; the size limits per kind of record on decompressing (rollup 4 MiB, events 32 MiB, snapshots 64 MiB); `tmcore events` cut short (message and exit status, at the command line); the open segment dropped after a failed write (needs a full disk); the ownership checks and the step-by-step directory creation (need a second user); a departed process that leads by memory only; rollup text "as last seen" with names that change; that `tmcore run` says on standard error when snapshots are too large to keep whole (the rule for when it speaks is tested; that the recorder applies it is not, since no machine makes such a snapshot to order); a sampler made to produce the largest snapshot there can be (reviewers built ones of 59.4 to 71.1 MiB with sources of their own; the measurement here makes 51.6 MiB)
    - Since #17 the `tmcore run` tests no longer wait fixed times for a recorder to be ready: they wait for its second snapshot on standard output, for up to 30 s. Fixed times that remain assume a sample takes well under a second, and fail on a machine crowded with tens of thousands of processes: the test that kills a recorder at `--write-every 10` assumes its first record is written within 23 s of its start, and waits for a minute with that much room; two tests give the next write 15 s (history directory removed, lock removed); the test of a recorder that cannot write waits 25 s and 12 s and expects 2 or 3 failed stretches
    - A reader still takes up to about 900 MiB for a directory made to be expensive (figures in ADR 0003, under its consequences). Since #16 output is written as it is made and `query --at` keeps only the snapshot it answers with of a record's text (one record of two 28 MiB snapshots: 121 MiB at the peak before, 95 after, in the sandbox); the 900 MiB was not measured again, and a lower limit on decompressed snapshots was not taken, since it would refuse records the recorder writes (lowering the writer's limit with it would keep fewer large snapshots whole; the maintainer chose on 2026-12-21 to keep it and measure again once queries run outside the recorder); `tmcore events` still holds its period's events (up to 64 MiB) to sort them; an answer that fails to serialize partway (a number that is not finite, in a live `run --jsonl` snapshot) now leaves half a line on standard output before the error
    - The command line is held twice, in what is remembered of a process and in the snapshot; sharing it would lower the recorder's worst case
    - `/proc/stat` is read up to 256 KiB and refused if cut short, which a machine with several thousand CPUs would reach: recording would stop there; and CPUs past 8,192 are dropped without the snapshot saying so
    - The list of pids is read whole before it is cut to the process limit (harmless short of millions of tasks)
    - When processes that had cgroup names exit on a machine with more names than fit, those left out get theirs only as they are next read (up to twelve samples); putting them in the waiting line would do it at once
    - The wording of `tmcore events` when an answer is cut short, and of the `proc` collector's reason when a snapshot is incomplete, changed during review without a note anywhere but the code
    - A rollup does not say when a full snapshot of its minute could not be kept even without its text; only the recorder's log does, and its counts start again when the recorder does. That takes a snapshot of more than 60 MiB without command lines and processes' cgroup names. Nobody has built one: the most a snapshot built through the sampler at its default limits has reached without its text is 54.55 MiB (ADR 0003, item 2)
    - #3's description says of its last review round that its findings were addressed, where some were carried here; and it gives 8 MiB for processes' cgroup names as kept, without saying that a sample also reads at most 8 MiB of them
  - [ ] Carried from the reviews of #4 (its second round), #5 and #7, and from the 24-hour run; none of them held up phase 2:
    - Tests still missing from #4: that `tmcore run` applies the rule for reporting snapshots that were cut (move `last` into `cut_line` and write to a `&mut dyn Write`); a snapshot of exactly the limit and of a byte less; a measurement that builds the widest snapshot the sampler makes and checks its size without text against the limit
    - For up to five minutes after the last snapshot that was kept, `tmcore query --at` answers a time whose snapshots were not kept with that older snapshot and not the rollup of the time asked (the same before #4)
    - Wording in ADR 0004: "288 to 324 MiB" beside "288 MiB was the lowest limit it survived". Rewording it needs the notes of that run, which are in the review of #4's second round and not in the repository
    - Both churn tests fail, loudly, on a machine with no `true` on `PATH`, and on a machine with far less process churn the listing test could miss a revert
    - What a kill or a power cut leaves out of what had been written, the recorder now makes again when it next starts (#12): the rollup of a minute whose snapshots were written and whose rollup was not, which below 60 is every such stop, and the events of the newest snapshots. What it does not mend is in ADR 0003 under the consequences: what was in memory; a gap behind a later rollup (from before #12, or where one tier could not be written while another could); and it is not tested with a power cut. A start is bounded in what it reads (ten minutes, and 256 MiB of snapshots as text and one record more), not in time or below the recorder's own memory: on histories made large in a sandbox, release builds, once or twice each, it took 0.8 to 1.6 seconds, and 47 to 65 MiB for a record of twelve large snapshots, and 142 to 245 MiB with 90 to 197 MiB still held for single snapshots of 48 to 59 MiB (ADR 0003 has each figure and who made it). Open: whether to give that memory back; a start on a slow or busy disk; that the snapshots left unread by the limit are the newest and never get a rollup; and a record's header has no checksum, so wrong times in one are met case by case (two cases are, in #12). The plan the maintainer approved said about a second; review found 1.6, 13.6 and 20 to 28 seconds before the limit on text was added. Only the owner of the history can do these to a start: a record made by hand at every list limit of the schema took it to 620 MiB in review, and under the unit's 512 MiB the recorder is then killed at every start, every ten seconds (noting the record before reading it and passing over it the next time, or reading in a child, would end that); and the reads at a start, like those of the commands that read history, follow a link put in place of a segment file and wait on a FIFO put there (opening with `O_NOFOLLOW` and `O_NONBLOCK` and asking for a regular file would refuse both). With SQLite, one transaction for all that a minute adds would have left no such gap, and was not built
    - Not tested for unclean stops: a drive's own write cache; a filesystem other than ext4 (since #14 a new segment's directory is synced when it is made); a machine of any size; each recorder on a filesystem of its own; a minute with events; the shipped unit and its idle I/O class under load, where a sync that hangs holds up sampling and a clean stop
    - What the largest snapshots take as stored has not been measured through the sampler (ADR 0003's item 2 gives their sizes before compression; ones a reviewer made by hand took 8 to 30 MiB), so whether the smallest cap, 64 MiB, still holds what must stay is not known
    - With segments, a file that has gone when it comes to be removed counts as nothing freed, and the events' size is not asked for again; harmless, since someone else would have to be removing files in a directory only its owner can use
    - The tests of the store write tens of megabytes to the temporary directory, which a run that is killed leaves behind, and the flood test takes about a minute in a debug build on a slow machine. Compiling zstd with optimization in the dev profile would shorten all of them. The end-to-end test of the report keeps 70 MiB beside the build instead; killed, it leaves that until its next run, and its recorder running if that had started, as the other tests of `tmcore run` do in the temporary directory
    - Data can outstay its retention by an hour and seven minutes, which was tested, and for the daily tiers by a day and seven minutes, which is by the same code and was not
    - Suspend and resume: not tried, the dev workstation does not sleep
    - An event that barely crosses its threshold is recorded or not depending on when a recorder happens to sample: one of six recorders missed an I/O pressure event that the others recorded at 20.7% against 20%
  - [ ] Carried from the reviews of #9, and from #10; none of them held up phase 2:
    - No hint when `--backend` is passed: it is an unknown option, with the usage text. (The restart loop that followed from it, and from a refused directory, is gone: status 2 and 3 are in the unit's `RestartPreventExitStatus=`, #13.)
    - No test of what `enforce_limits` counts when a write fails partway, nor of the refusal's wording for a file that belongs to another user (it needs a second user)
    - Left from #8: "a minute or two" for snapshots of 8 to 30 MiB and "44.1 MiB as stored" in ADR 0003, and "until its next run" above
    - The measurement's figures are of a quiet disk. At `--write-every 10` there are 3.5 times as many syncs, each in line with sampling; what a sync costs under another user's I/O load was not measured

Then:
- [x] RAM ring buffer for live queries and subscribers (ADR 0006): 300 host samples and 3 snapshots, numbered, bounded by count and size; nothing reads it until the socket server
- [x] Sampling tiers (host faster than processes), with a window per tier in the schema (ADR 0006): `HostSample` every `--host-interval` (default 1 s) with its own `interval_ms`; snapshots every `--interval`; the slow tier (identities, host names) about once a minute, or at every snapshot above a minute
- [x] Self-footprint budget and back-off (ADR 0007): `--cpu-budget` (default 1% of a core, to a tenth, checked about once a minute); over it the snapshot interval doubles, up to eight times and at most a minute; under half, one doubling undone. Host samples are not stretched
  - [x] Back-off on system pressure: not built, by the maintainer's decision on 2026-12-27 (only the recorder's own CPU budget stretches the interval)
  - [ ] Another user can hold the recorder at eight times `--interval` (ADR 0007): work out pressure crossings from host samples, and say in history that the interval was stretched
- [ ] Bring CPU at the 5s default under 0.5% of one core (carried from phase 1, which closed at 0.6 to 0.8%; 0.85 to 0.87% over the day of T1's run; options in the T2 write-up, tiers among them)
- [ ] Footprint of `below` for comparison (carried from phase 1; not installed on the dev machine)
- [x] Protocol spec (JSON-RPC over NDJSON), versioning, capability handshake (docs/protocol.md, ADR 0008; types in `tm-schema`, `tmcore schema --protocol`)
- [x] Unix socket server with peer-cred check; `tmcore stdio` mode (ADR 0008, ADR 0009: the recorder's own user and root are served, 16 clients and 2 reader processes at once, 10 s write timeout; `stdio` passes a session on to a running recorder, else samples in its own process, with history from a reader process with a 1 GiB limit, D4)
  - [ ] Per-caller filtering, so that a system-mode recorder can serve other users (PLAN.md section 8, phase 6)
  - [x] Tests of the write timeout and of the cap of two reader processes (2026-12-27; they found that a client that stops reading was waited for once more than it should be)
  - [ ] A client that subscribes, asks for history and reads slowly holds a reader's place past the 65 seconds, 200 seconds at worst so far (ADR 0009); only the recorder's own user and root can
  - [ ] A test of a client of another user being refused (it needs a second user)
- [x] Subscribe/stream (`subscribe`, and `live.*` with `after`/`wait_ms`)
- [x] `tm-client`: local, SSH, host registry from `~/.ssh/config` (ADR 0010; `examples/query.rs`)
  - [x] Multi-host fan-out and the project's own host list (ADR 0013)
  - [x] Reconnect (in the live view, ADR 0015)
- [x] Agentless probe script + parsing (ADR 0011: `tm_client::probe`, a POSIX script read by `sh -s` over ssh, parsed into the collectors)
  - [ ] Tier 2, a static binary copied to the host's cache directory (PLAN.md section 5)
- [x] musl + aarch64 builds (ADR 0012: `scripts/build-release.sh`, zig for C and the cross links; x86_64 musl is static-pie; tests pass on x86_64 musl, aarch64 builds answer under qemu)
  - [ ] Run on real aarch64 hardware (the Pi of phase 9)
  - [ ] The aarch64 musl build as static-pie (zig's linker makes a fixed-address static binary; ADR 0012)
  - [ ] Signed checksums and reproducible builds (phase 9)
- [x] Exit criterion: the same query works locally, over ssh, and against a host with nothing installed (docs/spikes/phase3-exit.md, 2026-12-21)
- [x] `a_recorder_says_when_its_size_limit_removes_history` (tests/cli.rs) failed now and then with 6 records left: the test counted them, and a recorder that ran past a minute wrote two new ones and made up for the one it removed. It looks at the age of the oldest now (2026-12-27)
- [ ] Fuzz targets for parsers (a mutation test of the probe's output runs with the tests, ADR 0011; targets for cargo-fuzz still to come)
- [ ] What a one-minute summary keeps for each app, before the protocol fixes it. The maintainer's rule, 2026-12-05: the ten that lead by CPU, by memory, by disk, by network and by GPU, and the apps a user pins in the configuration, whatever they use. He named the five measures and the pins; that the ten are apps, and that the place is the one-minute summary, is how the author reads it. A pin matches name patterns against the unit or cgroup and against the command name: proposed by the author and agreed by the maintainer the same day. One app's history over time is read by going through the summaries: those of the dev workstation, about 6.4 days of them (9,287 records, 26.7 MiB as stored), were read and decoded in 0.35 s, and a day's in 0.06 s, each timed once. That finds an app only in the minutes where it led or was pinned. A summary today keeps the machine's totals and up to twenty processes and up to twenty cgroups: of each, the ten that lead by CPU together with the ten that lead by memory
  - What each measure needs. Disk per process is collected already. Network per process needs the optional privileged eBPF helper (phase 6), so on an install without it the list by network stays empty. GPU per process comes with its collector (phase 6). What an app is, beyond a process or a cgroup, comes with the systemd collector
  - Still to weigh, size: up to fifty leaders of each kind and the pins, where a summary has up to twenty
  - Still to weigh, what it keeps about the user. A process in a summary carries its command line, so more command lines are kept for seven days where they were kept for one. A pinned app that is recorded whatever it uses is a record, minute by minute for a week, of when it ran. Network per app for a week is a kind of data the history has not held. The list of pins says what its user watches, so the mode of the configuration file matters
  - Still to weigh, what another user can do with it. A pin matches names that any user of the machine can give a process or a unit, so how many things one pin can match has to be bounded, or they have to be summed into one entry; otherwise it is one more way to make rollups large (the box in the hardening step above). A process that any user names like a pinned app is recorded as that app: a false record of when it ran, and if matches are summed, its usage added to the real app's. Whether a pin matches other users' processes at all is to be decided. The patterns should be globs, or something else with a bounded cost, since they are tried against every process at every sample
  - The GUI mockups, which are not in the repository, assume totals per app (CPU, memory, threads, disk, network), and figures per device as well, for any minute of the week
- [x] Bound and validate snapshots read from another host (sizes, counts, `schema_version`, 128 MiB line cap): `tm_client::check`, ADR 0010
  - [x] Control characters: passed on as they come, as in local snapshots, for front ends to escape when they show them (the author's reading, told to the maintainer 2026-12-21); `tm` escapes them with what tmcore uses (`tm_schema::text`)
  - [x] Events are read a field at a time: an unknown one is passed over and not kept (it cost a reader many times its bytes, ADR 0010)
- [ ] Every sink re-applies redaction to data it did not collect (`tm` does, through `tm-client`'s sessions, ADR 0013, and `tm-mcp`, ADR 0017; export to come)

## Phase 4 — CLI/TUI

Closed 2026-12-27: the exit criterion was met on 2026-12-26 (docs/spikes/phase4-exit.md), and the maintainer chose to close the phase and carry the open boxes of phase 3 on to phase 5. Reconnect and fan-out, which were carried here, are done.

- [x] `tm` subcommands: overview, top, ps, cgroups, events, history, hosts (ADR 0013); several hosts at once, tm's own host list, a tmcore started when no recorder runs, command lines masked again
- [x] `history.series`: the host's figures over a period in one answer, for a timeline to scrub along (ADR 0014)
- [x] ratatui TUI: live, time scrub, host switch, reconnect (`tm live`, ADR 0015)
- [x] Exit check: live, time scrub and several hosts in a terminal (docs/spikes/phase4-exit.md)

## Phase 5 — Analysis + MCP

Closed 2026-12-28: the exit criterion was met on 2026-12-27 (docs/spikes/phase5-exit.md), and the maintainer chose to close the phase and carry its open items to phase 6.

- [x] `tm-analyze`: PSI-first triage with evidence (ADR 0016)
- [x] `tm why` in the CLI, and the Diagnosis panel (`i`) of the live view
- [x] Configurable redaction patterns and per-sink overrides: `~/.config/tm/redact` (ADR 0018); MCP over HTTP has an output of its own (ADR 0019), and export gets one when it comes
- [x] `tm-mcp` read-only tools over stdio; text capping (ADR 0017)
- [x] Test with an MCP client end to end (`crates/tmcore/tests/mcp.rs`)
- [x] MCP HTTP auth spike (T7, docs/spikes/T7-mcp-http.md) and threat-model review (ADR 0019)
  - [ ] Try it with a cloud client, through a proxy or tunnel of the maintainer's
- [x] `tm-mcp` HTTP service mode: loopback bind, mandatory auth, Host/Origin checks, rate limit, call log (ADR 0019)
- [x] Exit check: the question answered from `tm why` and from an MCP client with the same evidence (docs/spikes/phase5-exit.md)

## Phase 6 — Depth

Carried from phase 3 through phases 4 and 5 (open boxes under phase 3's heading): the rest of the hardening step, the stretched interval, CPU under 0.5% of a core, `below`'s footprint, a socket test with another user, what a summary keeps for each app, redaction in every sink, fuzz targets. Per-caller filtering, tier 2 of the probe, aarch64 hardware and static-pie, and signed builds wait for the phases they name.

Carried from phase 5 (open box under its heading): trying `tm-mcp` over HTTP with a cloud client, which needs a proxy or tunnel of the maintainer's.

- [ ] Collectors: `disk`, `net`, `systemd`, `gpu`, `hwmon`, `containers`, `journal`, `detail`
- [ ] A cargo feature per collector, so a build carries only what a system needs
- [ ] GPU reuse-vs-rewrite spike (T4)
- [ ] `tm-helper` eBPF spike (T5), then per-process net + I/O latency
- [ ] System mode: service user, capabilities, sandboxing
- [ ] Per-caller visibility from peer uid/groups (own + own groups; root all)
- [ ] NVIDIA test on the NVIDIA box; ARM64 test on the Pi

## Phase 7 — Export
- [ ] `tmcore export --since <cursor> --format ...` to stdout
- [ ] Sink trait + first push sink for the existing records server (T8)
- [ ] Credential handling (0600 file / systemd credentials), TLS
- [ ] Gap backfill test

## Phase 8 — GUI
- [ ] Toolkit spike (T6)
- [ ] `tm-gui`: overview, process/app list, why-slow, time slider, host switcher

## Phase 9 — Release
- [ ] deb packages per component, static tarballs
- [ ] Docs: install, security model, remote setup with forced-command keys
- [ ] Security review
- [ ] Reproducible paths in release binaries (`trim-paths`), so builds do not leak the builder's home path
- [ ] Check the declared minimum Rust version in CI
- [ ] Move CI to GitHub Actions before accepting outside contributions
- [ ] Install test: Ubuntu, Raspberry Pi, Alpine

## Post-v1
- [ ] Actions (kill/renice/units) via polkit helper + audit log
- [ ] Alerts
- [ ] Optional restricted agent
- [ ] Flatpak GUI
