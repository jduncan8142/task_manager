// SPDX-License-Identifier: GPL-3.0-or-later
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;

use tempfile::TempDir;
use tm_schema::{
    Capabilities, Cgroup, CpuStat, EventKind, HostInfo, MemStat, Mode, Pressure, ProcState,
    Process, PsiLine, PsiResource, SCHEMA_VERSION,
};

use tm_schema::{ByteStat, RollupCgroup, RollupPressure, Stat};

use super::*;

const SECOND: u64 = 1000;
const HOUR: u64 = 3600 * SECOND;
/// The start of a minute, and of an hour, on the wall clock.
const T0: u64 = 1_700_002_800_000;

fn process(pid: u32, cpu: Option<f64>, rss: u64) -> Process {
    Process {
        pid,
        ppid: 1,
        uid: 1000,
        gid: 1000,
        name: format!("proc{pid}"),
        cmdline: vec![format!("proc{pid}"), "--flag".into()],
        cmdline_redacted: true,
        state: ProcState::Sleeping,
        start_time_ms: T0 - 10 * SECOND,
        start_ticks: 5000,
        threads: 1,
        cpu,
        cpu_time_us: 1,
        rss,
        cgroup: Some("/a".into()),
        io: None,
    }
}

fn cgroup(path: &str, cpu: Option<f64>, memory: Option<u64>) -> Cgroup {
    Cgroup {
        path: path.into(),
        cpu,
        memory_current: memory,
        ..Cgroup::default()
    }
}

/// A small synthetic snapshot taken at `at_ms`.
fn snapshot(at_ms: u64) -> Snapshot {
    Snapshot {
        schema_version: SCHEMA_VERSION,
        taken_at_ms: at_ms,
        interval_ms: 5 * SECOND,
        host: HostInfo {
            hostname: "example".into(),
            kernel: "7.0.0-test".into(),
            os: None,
            arch: "x86_64".into(),
            cpus: 2,
            boot_time_ms: T0 - HOUR,
        },
        capabilities: Capabilities {
            mode: Mode::User,
            // As the sampler makes it: a store refuses a snapshot without.
            collectors: vec![tm_schema::CollectorStatus {
                name: "proc".into(),
                available: true,
                reason: None,
            }],
        },
        cpu: CpuStat {
            usage: 0.5,
            per_cpu: Vec::new(),
            load1: 1.0,
            load5: 1.0,
            load15: 1.0,
        },
        memory: MemStat {
            total: 8 << 30,
            available: 4 << 30,
            free: 1 << 30,
            buffers: 0,
            cached: 0,
            swap_total: 2 << 30,
            swap_free: 2 << 30,
        },
        pressure: None,
        processes: vec![process(1, Some(0.25), 64 << 20)],
        cgroups: vec![
            cgroup("/", Some(0.5), None),
            cgroup("/a", Some(0.25), Some(1 << 20)),
        ],
        events: Vec::new(),
    }
}

fn oom_kill(at_ms: u64) -> Event {
    Event {
        at_ms,
        kind: EventKind::OomKill {
            cgroup: "/a".into(),
        },
    }
}

fn store(dir: &TempDir) -> Store {
    Store::open(config(dir)).unwrap()
}

fn config(dir: &TempDir) -> Config {
    Config::new(dir.path().join("history"))
}

fn reader(dir: &TempDir) -> Reader {
    Reader::open(&dir.path().join("history")).unwrap()
}

/// Records one snapshot every 5 seconds for a minute starting at `from_ms`.
fn record_minute(store: &mut Store, from_ms: u64) {
    for step in 1..=12 {
        store
            .record(&mut snapshot(from_ms + step * 5 * SECOND - 1))
            .unwrap();
    }
}

fn mode(path: &std::path::Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

// ---- backends

fn payloads(records: &[backend::Record]) -> Vec<&[u8]> {
    records
        .iter()
        .map(|record| record.payload.as_slice())
        .collect()
}

#[test]
fn the_backend_stores_and_finds_records() {
    let dir = TempDir::new().unwrap();
    let mut backend = open_backend(dir.path(), true).unwrap();
    backend.append(Tier::Full, 1000, 1900, b"one").unwrap();
    backend.append(Tier::Full, 2000, 2900, b"two").unwrap();
    backend.append(Tier::Rollup, 1000, 1900, b"rollup").unwrap();

    let latest = |tier, at| {
        backend
            .latest_at(tier, at)
            .unwrap()
            .map(|record| record.payload)
    };
    assert_eq!(latest(Tier::Full, 999), None);
    assert_eq!(latest(Tier::Full, 1000).as_deref(), Some(&b"one"[..]));
    assert_eq!(latest(Tier::Full, 1999).as_deref(), Some(&b"one"[..]));
    assert_eq!(latest(Tier::Full, 2000).as_deref(), Some(&b"two"[..]));
    assert_eq!(latest(Tier::Full, u64::MAX).as_deref(), Some(&b"two"[..]));
    assert_eq!(latest(Tier::Rollup, 5000).as_deref(), Some(&b"rollup"[..]));
    assert_eq!(latest(Tier::Events, 5000), None);

    let range = |from, to| backend.range_all(Tier::Full, from, to).unwrap();
    assert_eq!(payloads(&range(1500, 2100)), [b"one", b"two"]);
    assert_eq!(payloads(&range(1900, 1999)), [b"one"]);
    assert_eq!(payloads(&range(2900, 9000)), [b"two"]);
    assert!(range(0, 999).is_empty());
    assert!(range(1901, 1999).is_empty());
    assert!(range(2901, 9000).is_empty());

    assert_eq!(
        backend.stats(Tier::Full).unwrap(),
        TierStats {
            records: 2,
            payload_bytes: 6,
            oldest_ms: Some(1000),
            newest_ms: Some(2900),
        }
    );
    assert_eq!(backend.stats(Tier::Events).unwrap(), TierStats::default());
    assert!(backend.size_bytes().unwrap() > 0);

    let read_only = open_backend(dir.path(), false).unwrap();
    let seen = read_only.latest_at(Tier::Full, 5000).unwrap().unwrap();
    assert_eq!(
        (seen.start_ms, seen.end_ms, &seen.payload[..]),
        (2000, 2900, &b"two"[..])
    );
}

/// One record per hour for six hours, each starting 58 minutes into its
/// hour and lasting a minute.
fn six_hours() -> (TempDir, Box<dyn Backend>) {
    let dir = TempDir::new().unwrap();
    let mut backend = open_backend(dir.path(), true).unwrap();
    for hour in 0..6u64 {
        let start = T0 + hour * HOUR + 58 * 60 * SECOND;
        backend
            .append(Tier::Full, start, start + 60 * SECOND, &[hour as u8; 8192])
            .unwrap();
    }
    (dir, backend)
}

fn hours_left(backend: &dyn Backend) -> Vec<u8> {
    backend
        .range_all(Tier::Full, 0, u64::MAX / 2)
        .unwrap()
        .iter()
        .map(|record| record.payload[0])
        .collect()
}

#[test]
fn pruning_removes_old_records_and_keeps_current_ones() {
    let (_dir, mut backend) = six_hours();

    // In the middle of the fourth hour's record: it is still current.
    backend
        .prune(Tier::Full, T0 + 3 * HOUR + 58 * 60 * SECOND + 30 * SECOND)
        .unwrap();
    let left = hours_left(backend.as_ref());
    assert!(left.contains(&3) && left.contains(&5), "{left:?}");

    backend.prune(Tier::Full, T0 + 5 * HOUR).unwrap();

    let left = hours_left(backend.as_ref());
    // Nothing that was still current at the cutoff is lost, and nothing
    // survives that ended more than the backend's unit of removal (an
    // hour of snapshots) before it.
    assert!(left.contains(&5), "{left:?}");
    assert!(left.iter().all(|hour| *hour >= 4), "{left:?}");
    backend.prune(Tier::Rollup, u64::MAX / 2).unwrap();
}

#[test]
fn dropping_the_oldest_stops_at_the_newest_data() {
    let (_dir, mut backend) = six_hours();
    let size_before = backend.size_bytes().unwrap();

    let full_before = backend.tier_bytes(Tier::Full).unwrap();
    // What a removal says it freed is what the tier lost.
    let freed = backend.drop_oldest(Tier::Full).unwrap().unwrap();
    assert!(freed > 0);
    assert_eq!(backend.tier_bytes(Tier::Full).unwrap(), full_before - freed);
    assert_eq!(hours_left(backend.as_ref()), [1, 2, 3, 4, 5]);
    while backend.drop_oldest(Tier::Full).unwrap().is_some() {}

    assert_eq!(hours_left(backend.as_ref()), [5]);
    assert!(backend.size_bytes().unwrap() < size_before);
    assert_eq!(backend.drop_oldest(Tier::Events).unwrap(), None);
}

fn segment_path(dir: &TempDir) -> std::path::PathBuf {
    let mut segments: Vec<_> = fs::read_dir(dir.path().join("full"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    segments.sort();
    segments.pop().unwrap()
}

#[test]
fn a_torn_frame_ends_a_segment_for_readers_and_is_cut_off_by_the_next_writer() {
    let dir = TempDir::new().unwrap();
    let mut writer = segments::Segments::open(dir.path(), true).unwrap();
    writer.append(Tier::Full, T0, T0 + 1, b"first").unwrap();
    drop(writer);

    // A header that promises more payload than was written before a crash.
    let mut torn = Vec::from(*b"TMS1");
    torn.extend_from_slice(&(T0 + 2).to_le_bytes());
    torn.extend_from_slice(&(T0 + 3).to_le_bytes());
    torn.extend_from_slice(&1000u32.to_le_bytes());
    torn.extend_from_slice(b"only this much");
    fs::OpenOptions::new()
        .append(true)
        .open(segment_path(&dir))
        .unwrap()
        .write_all(&torn)
        .unwrap();

    let reader = segments::Segments::open(dir.path(), false).unwrap();
    assert_eq!(reader.stats(Tier::Full).unwrap().records, 1);

    let mut writer = segments::Segments::open(dir.path(), true).unwrap();
    writer
        .append(Tier::Full, T0 + 4, T0 + 5, b"second")
        .unwrap();
    let records = reader.range_all(Tier::Full, 0, u64::MAX).unwrap();
    assert_eq!(payloads(&records), [&b"first"[..], b"second"]);
}

#[test]
fn garbage_and_foreign_files_are_ignored() {
    let dir = TempDir::new().unwrap();
    let mut backend = segments::Segments::open(dir.path(), true).unwrap();
    backend.append(Tier::Full, T0, T0 + 1, b"kept").unwrap();
    fs::write(dir.path().join("full/notes.txt"), "not a segment").unwrap();
    fs::write(dir.path().join("full/abc.seg"), "not a segment either").unwrap();
    fs::write(
        dir.path().join("full/0000000000000042.seg"),
        "TMS1 but far too short",
    )
    .unwrap();
    fs::write(
        dir.path().join("full/0000000000000043.seg"),
        vec![0xff; 4096],
    )
    .unwrap();

    assert_eq!(backend.stats(Tier::Full).unwrap().records, 1);
    let found = backend.latest_at(Tier::Full, T0 + 9).unwrap().unwrap();
    assert_eq!(found.payload, b"kept");
    assert!(backend.latest_at(Tier::Full, 50).unwrap().is_none());
}

#[test]
fn oversized_records_are_refused() {
    let dir = TempDir::new().unwrap();
    let mut backend = open_backend(dir.path(), true).unwrap();
    let too_big = vec![0u8; backend::MAX_RECORD_BYTES + 1];

    let error = backend.append(Tier::Full, T0, T0, &too_big).unwrap_err();

    assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    assert_eq!(backend.stats(Tier::Full).unwrap().records, 0);
}

// ---- store and reader

#[test]
fn a_minute_is_written_when_the_next_one_starts() {
    let dir = TempDir::new().unwrap();
    let mut store = store(&dir);
    record_minute(&mut store, T0);

    // Still buffered: a reader in another process sees nothing yet.
    assert_eq!(reader(&dir).stats().unwrap().full.records, 0);
    assert_eq!(reader(&dir).at(T0 + 30 * SECOND).unwrap(), None);

    store.record(&mut snapshot(T0 + 65 * SECOND)).unwrap();

    let stats = reader(&dir).stats().unwrap();
    assert_eq!(
        (
            stats.full.records,
            stats.rollup.records,
            stats.events.records
        ),
        (1, 1, 0)
    );
    assert_eq!(stats.full.oldest_ms, Some(T0 + 5 * SECOND - 1));
    assert_eq!(stats.full.newest_ms, Some(T0 + 60 * SECOND - 1));
    assert!(stats.disk_bytes > 0);

    store.flush().unwrap();
    assert_eq!(reader(&dir).stats().unwrap().full.records, 2);
    store.flush().unwrap();
    assert_eq!(reader(&dir).stats().unwrap().full.records, 2);
}

#[test]
fn a_query_returns_the_last_snapshot_at_or_before_the_time_asked() {
    let dir = TempDir::new().unwrap();
    let mut store = store(&dir);
    record_minute(&mut store, T0);
    record_minute(&mut store, T0 + 60 * SECOND);
    store.flush().unwrap();
    let reader = reader(&dir);

    let taken_at = |at_ms| {
        let point = reader.at(at_ms).unwrap()?;
        assert_eq!(point.requested_ms, at_ms);
        assert_eq!(point.resolution, Resolution::Full);
        assert!(point.rollup.is_none());
        Some(point.snapshot.unwrap().taken_at_ms)
    };
    // Snapshots sit one millisecond before each 5 second mark.
    assert_eq!(taken_at(T0 + 31 * SECOND), Some(T0 + 30 * SECOND - 1));
    assert_eq!(taken_at(T0 + 30 * SECOND - 1), Some(T0 + 30 * SECOND - 1));
    assert_eq!(taken_at(T0 + 30 * SECOND - 2), Some(T0 + 25 * SECOND - 1));
    // The first snapshot of the second minute's chunk.
    assert_eq!(taken_at(T0 + 67 * SECOND), Some(T0 + 65 * SECOND - 1));
    // Before the first snapshot, but inside the interval it measured:
    // the minute's rollup covers that.
    let early = reader.at(T0 + 2 * SECOND).unwrap().unwrap();
    assert_eq!(early.resolution, Resolution::Rollup);
    assert_eq!(early.rollup.unwrap().start_ms, T0 - 1);
    // Before anything was recorded.
    assert_eq!(taken_at(T0 - SECOND), None);
    assert_eq!(taken_at(T0 - HOUR), None);
}

#[test]
fn a_query_long_after_recording_stopped_finds_nothing() {
    let dir = TempDir::new().unwrap();
    let mut store = store(&dir);
    record_minute(&mut store, T0);
    store.flush().unwrap();
    let reader = reader(&dir);

    assert!(
        reader
            .at(T0 + 60 * SECOND + STALE_AFTER_MS - 1)
            .unwrap()
            .is_some()
    );
    assert_eq!(reader.at(T0 + 60 * SECOND + STALE_AFTER_MS).unwrap(), None);
    assert_eq!(reader.at(T0 + 3 * HOUR).unwrap(), None);
}

#[test]
fn once_snapshots_age_out_a_query_returns_the_rollup() {
    let dir = TempDir::new().unwrap();
    let mut config = config(&dir);
    config.full_retention = Duration::from_secs(3600);
    let mut store = Store::open(config).unwrap();
    record_minute(&mut store, T0);
    record_minute(&mut store, T0 + 4 * HOUR);
    store.flush().unwrap();

    let old = reader(&dir).at(T0 + 30 * SECOND).unwrap().unwrap();
    assert_eq!(old.resolution, Resolution::Rollup);
    assert!(old.snapshot.is_none());
    let rollup = old.rollup.unwrap();
    assert_eq!(rollup.samples, 12);
    assert_eq!(rollup.end_ms, T0 + 60 * SECOND - 1);

    let recent = reader(&dir)
        .at(T0 + 4 * HOUR + 30 * SECOND)
        .unwrap()
        .unwrap();
    assert_eq!(recent.resolution, Resolution::Full);
}

#[test]
fn the_instant_a_rollup_window_begins_at_belongs_to_the_one_before() {
    let dir = TempDir::new().unwrap();
    let mut config = config(&dir);
    config.full_retention = Duration::from_secs(3600);
    let mut store = Store::open(config).unwrap();
    record_minute(&mut store, T0);
    record_minute(&mut store, T0 + 60 * SECOND);
    record_minute(&mut store, T0 + 4 * HOUR);
    store.flush().unwrap();
    // The second window begins at the millisecond the last snapshot of
    // the first was taken, and that snapshot is in the first.
    let seam = T0 + 60 * SECOND - 1;
    let window_end = |at_ms: u64| {
        let point = reader(&dir).at(at_ms).unwrap().unwrap();
        point.rollup.unwrap().end_ms
    };

    assert_eq!(window_end(seam), seam);
    assert_eq!(window_end(seam + 1), T0 + 120 * SECOND - 1);
}

#[test]
fn rollups_age_out_too() {
    let dir = TempDir::new().unwrap();
    let mut config = config(&dir);
    config.full_retention = Duration::from_secs(3600);
    config.rollup_retention = Duration::from_secs(24 * 3600);
    let mut store = Store::open(config).unwrap();
    let mut first = snapshot(T0 + SECOND);
    first.events.push(oom_kill(T0 + SECOND));
    store.record(&mut first).unwrap();
    record_minute(&mut store, T0 + 100 * HOUR);
    store.flush().unwrap();

    let reader = reader(&dir);
    assert_eq!(reader.at(T0 + 30 * SECOND).unwrap(), None);
    assert!(reader.events(0, T0 + HOUR).unwrap().events.is_empty());
    assert!(reader.at(T0 + 100 * HOUR + 30 * SECOND).unwrap().is_some());
}

#[test]
fn a_flood_of_events_is_written_in_several_records_and_read_back_whole() {
    let dir = TempDir::new().unwrap();
    let mut store = store(&dir);
    // Three snapshots in one minute, each with a kill in every one of
    // ten thousand cgroups.
    for second in [5, 10, 15] {
        let mut snapshot = snapshot(T0 + second * SECOND);
        snapshot.events = (0..10_000)
            .map(|_| oom_kill(T0 + second * SECOND))
            .collect();
        store.record(&mut snapshot).unwrap();
    }
    store.flush().unwrap();
    let reader = reader(&dir);

    let log = reader.events(T0, T0 + 60 * SECOND).unwrap();

    assert_eq!(log.events.len(), 30_000);
    assert!(!log.truncated);
    // The record was ended early, not held until the minute was over.
    assert_eq!(reader.stats().unwrap().events.records, 2);
}

#[test]
fn a_question_about_more_events_than_are_read_at_once_is_answered_in_part_and_says_so() {
    let dir = TempDir::new().unwrap();
    let mut store = store(&dir);
    // A hundred events in each of three minutes.
    for minute in 0..3 {
        let at_ms = T0 + minute * 60 * SECOND + 5 * SECOND;
        let mut snapshot = snapshot(at_ms);
        snapshot.events = (0..100).map(|_| oom_kill(at_ms)).collect();
        store.record(&mut snapshot).unwrap();
    }
    store.flush().unwrap();
    let reader = reader(&dir);
    let (from, to) = (T0, T0 + 5 * 60 * SECOND);

    let whole = reader.events(from, to).unwrap();
    // Room for two of the three records and half of the third.
    let line = serde_json::to_vec(&oom_kill(T0)).unwrap().len() as u64 + 1;
    let cut = reader.events_within(from, to, 250 * line).unwrap();

    assert_eq!((whole.events.len(), whole.truncated), (300, false));
    assert_eq!((cut.events.len(), cut.truncated), (200, true));
    assert_eq!(cut.events[..], whole.events[..200]);
}

#[test]
fn events_with_long_paths_end_a_record_by_their_size() {
    let dir = TempDir::new().unwrap();
    let mut store = store(&dir);
    // Six snapshots in one minute, each with 500 kills in cgroups whose
    // paths are as long as paths get: 2 MiB of events apiece.
    let path = format!("/{}", "x".repeat(4090));
    for second in [5, 10, 15, 20, 25, 30] {
        let mut snapshot = snapshot(T0 + second * SECOND);
        let event = Event {
            at_ms: T0 + second * SECOND,
            kind: EventKind::OomKill {
                cgroup: path.clone(),
            },
        };
        snapshot.events = vec![event; 500];
        store.record(&mut snapshot).unwrap();
    }
    store.flush().unwrap();
    let reader = reader(&dir);

    let log = reader.events(T0, T0 + 60 * SECOND).unwrap();

    // A record was ended once it held 4 MiB of them, after three
    // snapshots, so none grew towards what a reader refuses, and none
    // is taken for damaged.
    assert_eq!(reader.stats().unwrap().events.records, 2);
    assert_eq!((log.events.len(), log.damaged_records), (3000, 0));
}

#[test]
fn an_event_longer_than_any_written_here_makes_its_record_damaged_not_read() {
    let dir = TempDir::new().unwrap();
    let mut store = store(&dir);
    let mut snapshot = snapshot(T0 + 5 * SECOND);
    snapshot.events.push(oom_kill(T0 + 5 * SECOND));
    store.record(&mut snapshot).unwrap();
    store.flush().unwrap();
    drop(store);
    // A record from elsewhere: one event of a kind not known here,
    // with a member that would take megabytes to read.
    let padded = serde_json::json!({
        "at_ms": T0 + 70 * SECOND,
        "kind": "later",
        "padding": vec![0; 40_000],
    });
    let payload = codec::encode(&[padded]).unwrap();
    let mut backend = open_backend(&dir.path().join("history"), true).unwrap();
    backend
        .append(Tier::Events, T0 + 70 * SECOND, T0 + 70 * SECOND, &payload)
        .unwrap();
    drop(backend);

    let log = reader(&dir).events(T0, T0 + 120 * SECOND).unwrap();

    assert_eq!((log.events.len(), log.damaged_records), (1, 1));
}

#[test]
fn the_backend_refuses_to_write_a_record_larger_than_its_tier_allows() {
    let dir = TempDir::new().unwrap();
    let mut backend = open_backend(dir.path(), true).unwrap();
    for tier in [Tier::Rollup, Tier::Events] {
        let most = vec![0u8; tier.max_payload_bytes()];
        backend.append(tier, T0, T0, &most).unwrap();
        let more = vec![0u8; tier.max_payload_bytes() + 1];
        let refused = backend.append(tier, T0 + 1, T0 + 1, &more);
        assert_eq!(refused.unwrap_err().kind(), io::ErrorKind::InvalidInput);
        assert_eq!(backend.stats(tier).unwrap().records, 1);
    }
}

#[test]
fn a_record_larger_than_its_tier_allows_is_neither_written_nor_read() {
    let dir = TempDir::new().unwrap();
    let mut backend = open_backend(dir.path(), true).unwrap();
    backend.append(Tier::Events, T0, T0, b"small").unwrap();
    let too_large = vec![0u8; Tier::Events.max_payload_bytes() + 1];
    let refused = backend.append(Tier::Events, T0, T0, &too_large);
    assert_eq!(refused.unwrap_err().kind(), io::ErrorKind::InvalidInput);
    drop(backend);
    // A frame that claims such a payload, in a file that is mostly a hole:
    // it takes no room on disk, and must take none in memory either.
    let path = fs::read_dir(dir.path().join("events"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
    let mut header = Vec::new();
    header.extend_from_slice(b"TMS1");
    header.extend_from_slice(&(T0 + 1).to_le_bytes());
    header.extend_from_slice(&(T0 + 1).to_le_bytes());
    header.extend_from_slice(&(too_large.len() as u32).to_le_bytes());
    file.write_all(&header).unwrap();
    let len = file.metadata().unwrap().len();
    file.set_len(len + too_large.len() as u64).unwrap();
    drop(file);

    let backend = open_backend(dir.path(), false).unwrap();

    // Handed over unread, with no payload, so that a reader counts it.
    let found = backend.range_all(Tier::Events, 0, u64::MAX / 2).unwrap();
    assert_eq!(payloads(&found), [b"small".as_slice(), b"".as_slice()]);
    assert_eq!(found[1].start_ms, T0 + 1);
    let latest = backend
        .latest_at(Tier::Events, T0 + SECOND)
        .unwrap()
        .unwrap();
    assert_eq!(latest.payload, b"small");
}

#[test]
fn events_can_be_queried_by_time() {
    let dir = TempDir::new().unwrap();
    let mut store = store(&dir);
    for (second, has_event) in [(5, true), (10, false), (15, true), (65, true)] {
        let mut snapshot = snapshot(T0 + second * SECOND);
        if has_event {
            snapshot.events.push(oom_kill(T0 + second * SECOND));
        }
        store.record(&mut snapshot).unwrap();
    }
    store.flush().unwrap();
    let reader = reader(&dir);

    let times = |from, to| -> Vec<u64> {
        let events = reader
            .events(T0 + from * SECOND, T0 + to * SECOND)
            .unwrap()
            .events;
        events
            .iter()
            .map(|event| (event.at_ms - T0) / SECOND)
            .collect()
    };
    assert_eq!(times(0, 120), [5, 15, 65]);
    assert_eq!(times(6, 64), [15]);
    assert_eq!(times(15, 15), [15]);
    assert!(times(16, 64).is_empty());
    assert_eq!(reader.stats().unwrap().events.records, 2);
}

/// Bytes of incompressible-looking text, different for each `seed`.
fn noise(seed: u64, len: usize) -> String {
    let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            char::from(b'a' + (state % 26) as u8)
        })
        .collect()
}

/// A snapshot that takes about `bytes` on disk even when compressed. The
/// bulk is in a place that a rollup does not carry over.
fn bulky(at_ms: u64, bytes: usize) -> Snapshot {
    let mut snapshot = snapshot(at_ms);
    snapshot
        .capabilities
        .collectors
        .push(tm_schema::CollectorStatus {
            name: "bulk".into(),
            available: true,
            reason: Some(noise(at_ms, bytes * 2)),
        });
    snapshot
}

#[test]
fn the_size_cap_gives_up_snapshots_before_summaries() {
    let dir = TempDir::new().unwrap();
    let mut config = config(&dir);
    // Room for about two of the six hours' snapshots, and for every
    // rollup many times over.
    config.max_bytes = 600 << 10;
    let mut store = Store::open(config).unwrap();
    for hour in 0..6 {
        store
            .record(&mut bulky(T0 + hour * HOUR + SECOND, 200 << 10))
            .unwrap();
    }
    store.flush().unwrap();

    let reader = reader(&dir);
    let stats = reader.stats().unwrap();
    assert!(stats.disk_bytes <= 600 << 10, "{stats:?}");
    assert!((1..6).contains(&stats.full.records), "{stats:?}");
    // What went for its size is counted, by kind.
    let removed = store.removed_for_size();
    assert!(removed.full_bytes > 200 << 10, "{removed:?}");
    assert_eq!(
        (removed.rollup_bytes, removed.events_bytes),
        (0, 0),
        "{removed:?}"
    );
    // The newest snapshots are the ones that stay...
    let newest = reader.at(T0 + 5 * HOUR + 2 * SECOND).unwrap().unwrap();
    assert_eq!(newest.resolution, Resolution::Full);
    // ...and every hour still has its summary.
    assert_eq!(stats.rollup.records, 6, "{stats:?}");
    let oldest = reader.at(T0 + 2 * SECOND).unwrap().unwrap();
    assert_eq!(oldest.resolution, Resolution::Rollup);
}

#[test]
fn a_cap_too_small_for_anything_keeps_only_what_is_being_written() {
    let dir = TempDir::new().unwrap();
    let mut config = config(&dir);
    config.max_bytes = 1;
    let mut store = Store::open(config).unwrap();
    for hour in 0..3 {
        record_minute(&mut store, T0 + hour * HOUR);
    }
    store.flush().unwrap();

    let reader = reader(&dir);
    let stats = reader.stats().unwrap();
    assert_eq!((stats.full.records, stats.rollup.records), (1, 1));
    assert!(reader.at(T0 + 2 * HOUR + 30 * SECOND).unwrap().is_some());
    assert_eq!(reader.at(T0 + 30 * SECOND).unwrap(), None);
}

#[test]
fn the_cap_holds_within_an_hour_too() {
    // A burst of large records, all in one hour: old ones go while the
    // hour is still being written.
    let dir = TempDir::new().unwrap();
    let mut config = config(&dir);
    config.max_bytes = 24 << 20;
    let mut store = Store::open(config).unwrap();
    for minute in 0..12 {
        store
            .record(&mut bulky(T0 + minute * 60 * SECOND + SECOND, 6 << 20))
            .unwrap();
    }
    store.flush().unwrap();

    let stats = reader(&dir).stats().unwrap();
    // Over by no more than the segment being written and one record.
    assert!(stats.disk_bytes <= (24 + 16) << 20, "{stats:?}");
    assert!(stats.full.records < 12, "{stats:?}");
    assert_eq!(stats.rollup.records, 12, "{stats:?}");
}

/// Kills in `count` cgroups whose paths are about as long as paths get
/// and do not compress: about 4 KiB each as written.
fn kills_with_long_paths(at_ms: u64, count: u64) -> Vec<Event> {
    (1..=count)
        .map(|n| Event {
            at_ms,
            kind: EventKind::OomKill {
                cgroup: format!("/{}", noise(n, 4000)),
            },
        })
        .collect()
}

#[test]
fn a_flood_of_events_makes_way_for_newer_events_and_no_summary_for_it() {
    let dir = TempDir::new().unwrap();
    let mut config = config(&dir);
    // The smallest cap `tmcore run` accepts; an eighth of it is 8 MiB.
    config.max_bytes = 64 << 20;
    let mut store = Store::open(config).unwrap();
    // A minute on each of three days, the first with an event of its
    // own.
    for day in 0..3 {
        let mut first = snapshot(T0 + day * 24 * HOUR);
        if day == 0 {
            first.events = vec![oom_kill(T0)];
        }
        store.record(&mut first).unwrap();
        record_minute(&mut store, T0 + day * 24 * HOUR);
    }
    // Then, on the fourth day, 600 kills a minute for fifty minutes in
    // cgroups with long names: about 69 MiB of events as stored, more
    // than the whole cap.
    let flood = kills_with_long_paths(0, 600);
    let minute = |n: u64| T0 + 72 * HOUR + n * 60 * SECOND + SECOND;
    for n in 0..50 {
        let mut snapshot = snapshot(minute(n));
        snapshot.events = flood.clone();
        for event in &mut snapshot.events {
            event.at_ms = minute(n);
        }
        store.record(&mut snapshot).unwrap();
    }
    store.flush().unwrap();

    let reader = reader(&dir);
    let stats = reader.stats().unwrap();
    let removed = store.removed_for_size();
    // Every minute still has its summary, the three old days too.
    assert_eq!(stats.rollup.records, 53, "{stats:?}");
    assert_eq!(removed.rollup_bytes, 0, "{removed:?}");
    assert_eq!(
        reader.at(T0 + 30 * SECOND).unwrap().unwrap().resolution,
        Resolution::Rollup
    );
    // The events hold their share, an eighth of the cap, which is
    // 8 MiB: what went made room for the rest.
    assert!(stats.events.payload_bytes <= 8 << 20, "{stats:?}");
    assert!(removed.events_bytes > 50 << 20, "{removed:?}");
    // The newest events are the ones kept. The oldest have gone, the
    // ordinary one among them.
    let newest = reader.events(minute(49), minute(49)).unwrap();
    assert_eq!(newest.events.len(), 600);
    assert!(reader.events(T0, T0 + HOUR).unwrap().events.is_empty());
    // A snapshot carries its events, so the flood's snapshots are
    // large too, and the oldest of those go as full detail does under
    // any cap. The newest stay.
    assert!((30..50).contains(&stats.full.records), "{stats:?}");
    assert!(removed.full_bytes > 10 << 20, "{removed:?}");
    assert_eq!(
        reader.at(minute(49)).unwrap().unwrap().resolution,
        Resolution::Full
    );
    // Over the cap by no more than what is being written.
    assert!(stats.disk_bytes <= (64 + 8 + 2) << 20, "{stats:?}");
}

#[test]
fn events_over_their_share_go_though_the_cap_has_room() {
    let dir = TempDir::new().unwrap();
    let mut config = config(&dir);
    // An eighth of this is 128 KiB, and each day below has about
    // 150 KiB of events: sixty-five kills in cgroups with long names.
    config.max_bytes = 1 << 20;
    let share = config.max_bytes / EVENTS_SHARE_OF_CAP;
    let mut store = Store::open(config).unwrap();
    for day in 0..3 {
        let at_ms = T0 + day * 24 * HOUR + SECOND;
        let mut snapshot = snapshot(at_ms);
        snapshot.events = kills_with_long_paths(at_ms, 65);
        store.record(&mut snapshot).unwrap();
    }
    store.flush().unwrap();

    let reader = reader(&dir);
    let stats = reader.stats().unwrap();
    let removed = store.removed_for_size();
    // The cap was never reached, and removed nothing...
    assert!(stats.disk_bytes < 1 << 20, "{stats:?}");
    assert_eq!(
        (removed.full_bytes, removed.rollup_bytes),
        (0, 0),
        "{removed:?}"
    );
    assert_eq!(stats.rollup.records, 3, "{stats:?}");
    // ...but the two older days' events went for the share. The
    // record being written stays though it is over the share alone.
    assert_eq!(stats.events.records, 1, "{stats:?}");
    assert!(stats.events.payload_bytes > share, "{stats:?}");
    assert!(removed.events_bytes > 2 * share, "{removed:?}");
    let log = reader.events(T0, T0 + 72 * HOUR).unwrap();
    assert_eq!(log.events.len(), 65);
    assert!(log.events.iter().all(|event| event.at_ms > T0 + 48 * HOUR));
}

#[test]
fn data_from_a_clock_that_was_ahead_is_the_first_to_go_under_the_cap() {
    let dir = TempDir::new().unwrap();
    let mut config = config(&dir);
    // Room for about two of the snapshots written below.
    config.max_bytes = 500 << 10;
    let mut store = Store::open(config).unwrap();
    // A minute recorded while the clock was a year ahead.
    let ahead = T0 + 365 * 24 * HOUR;
    store.record(&mut bulky(ahead + SECOND, 200 << 10)).unwrap();
    for hour in 0..3 {
        store
            .record(&mut bulky(T0 + hour * HOUR + SECOND, 200 << 10))
            .unwrap();
    }
    store.flush().unwrap();

    let reader = reader(&dir);
    // The stray snapshot went before any of the current ones did.
    let stray = reader.at(ahead + 2 * SECOND).unwrap();
    assert!(
        stray.is_none_or(|point| point.resolution != Resolution::Full),
        "the stray snapshot is still there"
    );
    for hour in 1..3 {
        let point = reader.at(T0 + hour * HOUR + 2 * SECOND).unwrap().unwrap();
        assert_eq!(point.resolution, Resolution::Full, "hour {hour}");
    }
}

#[test]
fn a_clock_step_back_inside_an_hour_does_not_defeat_the_cap_or_hide_records() {
    let dir = TempDir::new().unwrap();
    let mut config = config(&dir);
    config.max_bytes = 16 << 20;
    let mut store = Store::open(config).unwrap();
    let minute = |number: u64| T0 + number * 60 * SECOND + SECOND;
    // Enough to roll over to new segment files within the hour...
    for number in 40..46 {
        store.record(&mut bulky(minute(number), 3 << 20)).unwrap();
    }
    // ...then the clock is set back half an hour, and recording goes on.
    for number in 5..35 {
        store.record(&mut bulky(minute(number), 3 << 20)).unwrap();
    }
    store.flush().unwrap();

    let reader = reader(&dir);
    let stats = reader.stats().unwrap();
    // No single file grew past its size, so the cap could do its work.
    assert!(stats.disk_bytes <= (16 + 12) << 20, "{stats:?}");
    for segment in fs::read_dir(dir.path().join("history/full")).unwrap() {
        let len = segment.unwrap().metadata().unwrap().len();
        assert!(len <= 12 << 20, "a segment of {len} bytes");
    }
    // The latest minutes written are found in full, though the files they
    // are in have names later than their times.
    for number in [33, 34] {
        let point = reader.at(minute(number) + SECOND).unwrap().unwrap();
        assert_eq!(point.resolution, Resolution::Full, "minute {number}");
        assert_eq!(point.snapshot.unwrap().taken_at_ms, minute(number));
    }
}

#[test]
fn a_range_finds_records_filed_after_a_step_back_under_a_later_name() {
    let dir = TempDir::new().unwrap();
    let mut backend = open_backend(dir.path(), true).unwrap();
    let minute = |number: u64| T0 + number * 60 * SECOND;
    // Enough for a second file in this hour, named for when it was begun...
    let large = vec![7u8; 3 << 20];
    for number in [40, 41, 42, 43] {
        let start = minute(number);
        backend
            .append(Tier::Full, start, start + SECOND, &large)
            .unwrap();
    }
    // ...then the clock steps back, and the next record goes into it.
    backend
        .append(Tier::Full, minute(5), minute(5) + SECOND, b"early")
        .unwrap();
    assert_eq!(fs::read_dir(dir.path().join("full")).unwrap().count(), 2);

    let found = backend.range_all(Tier::Full, minute(4), minute(6)).unwrap();

    assert_eq!(payloads(&found), [b"early".as_slice()]);
}

#[test]
fn a_record_that_reaches_past_its_hour_is_kept_until_it_has_ended() {
    let dir = TempDir::new().unwrap();
    let mut backend = open_backend(dir.path(), true).unwrap();
    // The longest a record gets: it starts as the hour ends and covers a
    // minute of snapshots taken at the longest interval.
    let start = T0 + HOUR - SECOND;
    let end = start + 6 * 60 * SECOND;
    backend.append(Tier::Full, start, end, b"late").unwrap();

    backend.prune(Tier::Full, end - SECOND).unwrap();
    assert_eq!(backend.stats(Tier::Full).unwrap().records, 1);

    backend.prune(Tier::Full, end + SECOND).unwrap();
    assert_eq!(backend.stats(Tier::Full).unwrap().records, 0);
}

#[test]
fn a_clock_that_stands_still_does_not_grow_one_segment_without_bound() {
    let dir = TempDir::new().unwrap();
    let mut backend = open_backend(dir.path(), true).unwrap();
    // Twenty records of 3 MiB, all claiming the same start.
    for _ in 0..20 {
        backend
            .append(Tier::Full, T0 + SECOND, T0 + SECOND, &vec![7u8; 3 << 20])
            .unwrap();
    }

    let mut files = 0;
    for segment in fs::read_dir(dir.path().join("full")).unwrap() {
        files += 1;
        let len = segment.unwrap().metadata().unwrap().len();
        assert!(len <= 9 << 20, "a segment of {len} bytes");
    }
    assert!(files >= 7, "{files} files");
    assert_eq!(backend.stats(Tier::Full).unwrap().records, 20);
    assert!(
        backend
            .latest_at(Tier::Full, T0 + 2 * SECOND)
            .unwrap()
            .is_some()
    );
}

#[test]
fn records_are_read_by_start_and_those_with_the_same_start_in_the_order_written() {
    let dir = TempDir::new().unwrap();
    let mut backend = open_backend(dir.path(), true).unwrap();
    // Enough of them, 3 MiB each, to fill more than one segment.
    for nth in 0..8u8 {
        backend
            .append(Tier::Full, T0 + SECOND, T0 + SECOND, &vec![nth; 3 << 20])
            .unwrap();
    }
    // And one written last that starts before them all.
    backend
        .append(Tier::Full, T0, T0 + SECOND, &[0xEE; 16])
        .unwrap();
    let segments = fs::read_dir(dir.path().join("full")).unwrap().count();
    assert!(segments >= 2, "{segments} segment(s)");

    let read = backend.range_all(Tier::Full, T0, T0 + SECOND).unwrap();

    let order: Vec<u8> = read.iter().map(|record| record.payload[0]).collect();
    assert_eq!(order, [0xEE, 0, 1, 2, 3, 4, 5, 6, 7]);
}

#[test]
fn a_restart_into_a_full_segment_starts_a_new_one() {
    let dir = TempDir::new().unwrap();
    for round in 0..3u64 {
        // A new writer each time, as after a restart.
        let mut backend = open_backend(dir.path(), true).unwrap();
        let start = T0 + round * 60 * SECOND;
        backend
            .append(
                Tier::Full,
                start,
                start + SECOND,
                &vec![round as u8; 7 << 20],
            )
            .unwrap();
    }

    let backend = open_backend(dir.path(), false).unwrap();
    assert_eq!(fs::read_dir(dir.path().join("full")).unwrap().count(), 3);
    assert_eq!(backend.stats(Tier::Full).unwrap().records, 3);
    let latest = backend
        .latest_at(Tier::Full, T0 + 90 * SECOND)
        .unwrap()
        .unwrap();
    assert_eq!(latest.payload[0], 1);
}

#[test]
fn each_tier_is_written_even_if_another_cannot_be() {
    let dir = TempDir::new().unwrap();
    let mut store = store(&dir);
    // Where the snapshot files should go there is a plain file: nothing
    // can be created below it, whoever tries.
    let full = dir.path().join("history/full");
    fs::remove_dir(&full).unwrap();
    fs::write(&full, b"in the way").unwrap();
    let mut snapshot = snapshot(T0 + SECOND);
    snapshot.events.push(oom_kill(T0 + SECOND));
    store.record(&mut snapshot).unwrap();

    let result = store.flush();

    assert!(result.is_err());
    // Put the directory back so that the history can be read.
    fs::remove_file(&full).unwrap();
    fs::create_dir(&full).unwrap();
    let reader = reader(&dir);
    let stats = reader.stats().unwrap();
    assert_eq!(
        (
            stats.full.records,
            stats.rollup.records,
            stats.events.records
        ),
        (0, 1, 1)
    );
    let point = reader.at(T0 + 2 * SECOND).unwrap().unwrap();
    assert_eq!(point.resolution, Resolution::Rollup);
}

#[test]
fn a_frame_that_claims_more_than_a_record_may_hold_ends_the_segment() {
    let dir = TempDir::new().unwrap();
    let mut backend = open_backend(dir.path(), true).unwrap();
    backend.append(Tier::Full, T0, T0, b"first").unwrap();
    drop(backend);
    // A header announcing a payload over the limit, with nothing behind it
    // that a reader should try to allocate for.
    let path = segment_path(&dir);
    let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
    let mut header = Vec::new();
    header.extend_from_slice(b"TMS1");
    header.extend_from_slice(&(T0 + 1).to_le_bytes());
    header.extend_from_slice(&(T0 + 1).to_le_bytes());
    header.extend_from_slice(&(backend::MAX_RECORD_BYTES as u32 + 1).to_le_bytes());
    file.write_all(&header).unwrap();
    drop(file);

    let backend = open_backend(dir.path(), false).unwrap();

    assert_eq!(backend.stats(Tier::Full).unwrap().records, 1);
    let latest = backend.latest_at(Tier::Full, T0 + SECOND).unwrap().unwrap();
    assert_eq!(latest.payload, b"first");
}

/// A store that writes every `seconds`.
fn store_writing_every(dir: &TempDir, seconds: u64) -> Store {
    Store::open(Config {
        write_every: Duration::from_secs(seconds),
        ..config(dir)
    })
    .unwrap()
}

#[test]
fn by_default_nothing_is_written_until_the_minute_ends() {
    let dir = TempDir::new().unwrap();
    assert_eq!(config(&dir).write_every, Duration::from_secs(60));
    let mut store = store(&dir);
    for step in 0..12 {
        store.record(&mut snapshot(T0 + step * 5 * SECOND)).unwrap();
    }
    let reader = reader(&dir);
    let stats = reader.stats().unwrap();
    assert_eq!((stats.full.records, stats.rollup.records), (0, 0));

    store.record(&mut snapshot(T0 + 60 * SECOND)).unwrap();

    let stats = reader.stats().unwrap();
    assert_eq!((stats.full.records, stats.rollup.records), (1, 1));
}

#[test]
fn snapshots_and_events_are_written_as_each_stretch_ends_and_the_rollup_with_the_minute() {
    let dir = TempDir::new().unwrap();
    let mut store = store_writing_every(&dir, 10);
    // A snapshot every five seconds, two of them with an event.
    fn record(store: &mut Store, seconds: std::ops::RangeInclusive<u64>) {
        for second in seconds.step_by(5) {
            let mut snapshot = snapshot(T0 + second * SECOND);
            if second == 5 || second == 35 {
                snapshot.events.push(oom_kill(snapshot.taken_at_ms));
            }
            store.record(&mut snapshot).unwrap();
        }
    }

    // 25 seconds in: two stretches of ten seconds have ended.
    record(&mut store, 0..=25);
    let reader = reader(&dir);
    let stats = reader.stats().unwrap();
    assert_eq!(
        (
            stats.full.records,
            stats.rollup.records,
            stats.events.records
        ),
        (2, 0, 1)
    );
    // What a reader finds is what a kill now would leave: all but the
    // stretch in progress.
    let point = reader.at(T0 + 25 * SECOND).unwrap().unwrap();
    assert_eq!(point.resolution, Resolution::Full);
    assert_eq!(point.snapshot.unwrap().taken_at_ms, T0 + 15 * SECOND);
    assert_eq!(reader.events(T0, T0 + 25 * SECOND).unwrap().events.len(), 1);

    // The minute ends: its last stretch is written, and its one rollup.
    record(&mut store, 30..=65);
    let stats = reader.stats().unwrap();
    assert_eq!(
        (
            stats.full.records,
            stats.rollup.records,
            stats.events.records
        ),
        (6, 1, 2)
    );
    let point = reader.at(T0 + 59 * SECOND).unwrap().unwrap();
    assert_eq!(point.snapshot.unwrap().taken_at_ms, T0 + 55 * SECOND);
    // The rollup is of the whole minute, not of its last stretch.
    let rollups = open_backend(&dir.path().join("history"), false)
        .unwrap()
        .range_all(Tier::Rollup, 0, u64::MAX)
        .unwrap();
    let rollup = &codec::decode::<Rollup>(&rollups[0].payload).unwrap()[0];
    assert_eq!(rollup.samples, 12);
    assert_eq!(rollup.end_ms, T0 + 55 * SECOND);

    // A stop writes out the rest: the stretch and the minute in progress.
    store.flush().unwrap();
    let stats = reader.stats().unwrap();
    assert_eq!((stats.full.records, stats.rollup.records), (7, 2));
    let point = reader.at(T0 + 65 * SECOND).unwrap().unwrap();
    assert_eq!(point.snapshot.unwrap().taken_at_ms, T0 + 65 * SECOND);
}

#[test]
fn the_cap_is_applied_when_a_stretch_is_written() {
    let dir = TempDir::new().unwrap();
    let mut store = Store::open(Config {
        write_every: Duration::from_secs(10),
        max_bytes: 10 << 20,
        ..config(&dir)
    })
    .unwrap();
    // 55 seconds inside one minute, of snapshots of megabytes each: far
    // more than the cap by the time the minute ends.
    for step in 0..12 {
        store
            .record(&mut bulky(T0 + step * 5 * SECOND, 3 << 20))
            .unwrap();
    }

    let stats = reader(&dir).stats().unwrap();
    // The minute has not ended, and the cap has been applied all the
    // same: what is on disk is within it and the file being written.
    assert_eq!(stats.rollup.records, 0);
    assert!(stats.disk_bytes <= (10 + 8) << 20, "{stats:?}");
    assert!(store.removed_for_size().full_bytes > 0);
}

#[test]
fn a_stretch_that_cannot_be_written_is_dropped_and_the_minute_keeps_its_rollup() {
    // Once with a flush while the tier is still broken, as a recorder
    // makes on its way out, and once without: the stretch must be gone
    // after the failed write itself, not only after a flush.
    for flushed_while_broken in [true, false] {
        let dir = TempDir::new().unwrap();
        let mut store = store_writing_every(&dir, 10);
        // Where the snapshots go there is a file, so none can be written.
        let full = dir.path().join("history/full");
        fs::remove_dir(&full).unwrap();
        fs::write(&full, b"").unwrap();
        let mut first = snapshot(T0);
        first.events.push(oom_kill(T0));
        store.record(&mut first).unwrap();
        store.record(&mut snapshot(T0 + 5 * SECOND)).unwrap();

        // The stretch ends with the next snapshot, and its write fails.
        assert!(store.record(&mut snapshot(T0 + 10 * SECOND)).is_err());
        if flushed_while_broken {
            // The rest is written; the tier that is not there may make
            // that an error too.
            let _ = store.flush();
            assert!(full.is_file());
        }
        // The stretch is gone, not kept for another try: with the tier
        // back, the stretches that follow are written and it is not,
        // neither when the next one ends nor at the flush.
        fs::remove_file(&full).unwrap();
        fs::create_dir(&full).unwrap();
        store.record(&mut snapshot(T0 + 15 * SECOND)).unwrap();
        store.record(&mut snapshot(T0 + 20 * SECOND)).unwrap();
        store.flush().unwrap();

        let backend = open_backend(&dir.path().join("history"), false).unwrap();
        let records = |tier| backend.range_all(tier, 0, u64::MAX).unwrap();
        let starts: Vec<_> = records(Tier::Full)
            .iter()
            .map(|record| (record.start_ms - T0) / SECOND)
            .collect();
        assert_eq!(starts, [15, 20], "{flushed_while_broken}");
        // The events of the stretch were written though its snapshots
        // were not. The snapshot that met the failure is in no record
        // and no rollup: the rollups are of the two before it and the two
        // after, in one if the minute was not flushed in between.
        assert_eq!(records(Tier::Events).len(), 1, "{flushed_while_broken}");
        let samples: Vec<_> = records(Tier::Rollup)
            .iter()
            .map(|record| codec::decode::<Rollup>(&record.payload).unwrap()[0].samples)
            .collect();
        let expected: &[u32] = if flushed_while_broken { &[2, 2] } else { &[4] };
        assert_eq!(samples, expected, "{flushed_while_broken}");
    }
}

/// Puts a file where a tier's directory was, so that nothing can be
/// written to the tier.
fn break_tier(dir: &TempDir, tier: &str) {
    let path = dir.path().join("history").join(tier);
    fs::remove_dir_all(&path).unwrap();
    fs::write(&path, b"").unwrap();
}

/// Undoes [`break_tier`].
fn mend_tier(dir: &TempDir, tier: &str) {
    let path = dir.path().join("history").join(tier);
    fs::remove_file(&path).unwrap();
    fs::create_dir(&path).unwrap();
}

/// How many snapshots each stored rollup is of, in order.
fn rollup_samples(dir: &TempDir) -> Vec<u32> {
    open_backend(&dir.path().join("history"), false)
        .unwrap()
        .range_all(Tier::Rollup, 0, u64::MAX)
        .unwrap()
        .iter()
        .map(|record| codec::decode::<Rollup>(&record.payload).unwrap()[0].samples)
        .collect()
}

#[test]
fn a_store_opened_after_a_kill_makes_the_rollup_of_what_was_written() {
    let dir = TempDir::new().unwrap();
    let mut killed = store_writing_every(&dir, 10);
    // A whole minute, which gets its rollup when it ends. Then 25
    // seconds into the next: two stretches are written, the third is in
    // memory, and so is that minute's rollup.
    record_minute(&mut killed, T0 - 60 * SECOND);
    for second in (0..=25).step_by(5) {
        killed.record(&mut snapshot(T0 + second * SECOND)).unwrap();
    }
    // No flush: nothing more reaches the disk, as after a kill.
    drop(killed);
    assert_eq!(rollup_samples(&dir), [12]);

    let mut store = store_writing_every(&dir, 10);

    // One rollup is made, of the four snapshots that were written of
    // the minute that had none. The minute before keeps the one it has.
    assert_eq!(
        *store.rebuilt(),
        Rebuilt {
            rollups: 1,
            events: 0,
            failed: None
        }
    );
    assert_eq!(rollup_samples(&dir), [12, 4]);
    let rollups = open_backend(&dir.path().join("history"), false)
        .unwrap()
        .range_all(Tier::Rollup, 0, u64::MAX)
        .unwrap();
    let rollup = &codec::decode::<Rollup>(&rollups[1].payload).unwrap()[0];
    assert_eq!(rollup.end_ms, T0 + 15 * SECOND);

    // The recorder goes on in the same minute: the rest of the minute
    // gets a rollup of its own when it ends, as a minute too large for
    // one record does.
    for second in (30..=60).step_by(5) {
        store.record(&mut snapshot(T0 + second * SECOND)).unwrap();
    }
    assert_eq!(rollup_samples(&dir), [12, 4, 6]);
    store.flush().unwrap();
    drop(store);

    // Opened again after a stop that wrote everything: nothing is made.
    let store = store_writing_every(&dir, 10);
    assert_eq!(*store.rebuilt(), Rebuilt::default());
    assert_eq!(rollup_samples(&dir), [12, 4, 6, 1]);
}

#[test]
fn a_store_opened_after_a_stop_between_a_minutes_snapshots_and_its_rollup_makes_the_rollup() {
    let dir = TempDir::new().unwrap();
    let mut stopped = store(&dir);
    record_minute(&mut stopped, T0);
    // The snapshots can be written and the rollup cannot, which is what
    // a stop between the two leaves.
    break_tier(&dir, "rollup");
    assert!(stopped.flush().is_err());
    drop(stopped);
    mend_tier(&dir, "rollup");
    assert_eq!(reader(&dir).stats().unwrap().full.records, 1);

    let store = store(&dir);

    assert_eq!(store.rebuilt().rollups, 1);
    assert_eq!(store.rebuilt().failed, None);
    assert_eq!(rollup_samples(&dir), [12]);
}

/// A backend that notes which tier each record is appended to, in order,
/// and how many times records were read, and otherwise is the one it
/// wraps; but it can refuse what is appended to one tier.
struct Noting {
    inner: Box<dyn Backend>,
    refused: Option<Tier>,
    appended: std::rc::Rc<std::cell::RefCell<Vec<Tier>>>,
    reads: std::rc::Rc<std::cell::Cell<u32>>,
}

impl Noting {
    /// Puts one around the backend of `store`, and returns what it notes.
    #[allow(clippy::type_complexity)]
    fn around(
        store: &mut Store,
        dir: &TempDir,
    ) -> (
        std::rc::Rc<std::cell::RefCell<Vec<Tier>>>,
        std::rc::Rc<std::cell::Cell<u32>>,
    ) {
        let appended = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let reads = std::rc::Rc::new(std::cell::Cell::new(0));
        store.backend = Box::new(Noting {
            inner: open_backend(&dir.path().join("history"), true).unwrap(),
            refused: None,
            appended: appended.clone(),
            reads: reads.clone(),
        });
        (appended, reads)
    }

    /// Puts one around the backend of `store` that refuses what is
    /// appended to `tier`.
    fn refusing(store: &mut Store, dir: &TempDir, tier: Tier) {
        store.backend = Box::new(Noting {
            inner: open_backend(&dir.path().join("history"), true).unwrap(),
            refused: Some(tier),
            appended: Default::default(),
            reads: Default::default(),
        });
    }
}

impl Backend for Noting {
    fn append(&mut self, tier: Tier, start_ms: u64, end_ms: u64, payload: &[u8]) -> io::Result<()> {
        if self.refused == Some(tier) {
            return Err(io::Error::other("refused"));
        }
        self.appended.borrow_mut().push(tier);
        self.inner.append(tier, start_ms, end_ms, payload)
    }
    fn latest_at(&self, tier: Tier, at_ms: u64) -> io::Result<Option<backend::Record>> {
        self.reads.set(self.reads.get() + 1);
        self.inner.latest_at(tier, at_ms)
    }
    fn newest(&self, tier: Tier) -> io::Result<Option<(u64, u64)>> {
        self.inner.newest(tier)
    }
    fn latest_end(&self, tier: Tier) -> io::Result<Option<u64>> {
        self.inner.latest_end(tier)
    }
    fn range(
        &self,
        tier: Tier,
        from_ms: u64,
        to_ms: u64,
        each: &mut dyn FnMut(backend::Record) -> io::Result<bool>,
    ) -> io::Result<()> {
        self.reads.set(self.reads.get() + 1);
        self.inner.range(tier, from_ms, to_ms, each)
    }
    fn prune(&mut self, tier: Tier, before_ms: u64) -> io::Result<()> {
        self.inner.prune(tier, before_ms)
    }
    fn drop_oldest(&mut self, tier: Tier) -> io::Result<Option<u64>> {
        self.inner.drop_oldest(tier)
    }
    fn size_bytes(&self) -> io::Result<u64> {
        self.inner.size_bytes()
    }
    fn tier_bytes(&self, tier: Tier) -> io::Result<u64> {
        self.inner.tier_bytes(tier)
    }
    fn stats(&self, tier: Tier) -> io::Result<TierStats> {
        self.inner.stats(tier)
    }
}

#[test]
fn snapshots_are_written_first_then_their_events_and_the_rollup_last() {
    let dir = TempDir::new().unwrap();
    let mut store = store_writing_every(&dir, 30);
    let (appended, _) = Noting::around(&mut store, &dir);
    // A minute in two stretches, each with an event, and the start of the
    // next minute.
    for second in (0..=60).step_by(5) {
        let mut snapshot = snapshot(T0 + second * SECOND);
        if second == 5 || second == 35 {
            snapshot.events.push(oom_kill(snapshot.taken_at_ms));
        }
        store.record(&mut snapshot).unwrap();
    }

    // The rollup is the last thing written of a minute: one that is
    // there says that the snapshots and events before it are.
    use Tier::{Events, Full, Rollup};
    assert_eq!(*appended.borrow(), [Full, Events, Full, Events, Rollup]);
}

/// A store stopped after it had written two snapshots, one with an event,
/// with `broken` tiers unwritable at the time: what a kill between the
/// writes of a flush leaves, since snapshots are written first, then
/// their events, then the rollup.
fn stopped_between_writes(dir: &TempDir, broken: &[&str]) {
    let mut stopped = store(dir);
    let mut with_event = snapshot(T0 + 5 * SECOND);
    with_event.events.push(oom_kill(T0 + 5 * SECOND));
    stopped.record(&mut snapshot(T0)).unwrap();
    stopped.record(&mut with_event).unwrap();
    for tier in broken {
        break_tier(dir, tier);
    }
    assert!(stopped.flush().is_err());
    drop(stopped);
    for tier in broken {
        mend_tier(dir, tier);
    }
    assert_eq!(reader(dir).stats().unwrap().full.records, 1);
}

#[test]
fn a_store_opened_after_a_stop_before_the_events_were_written_writes_them_once() {
    let dir = TempDir::new().unwrap();
    // After the snapshots: neither their events nor the rollup.
    stopped_between_writes(&dir, &["events", "rollup"]);
    let reader = reader(&dir);
    assert_eq!(reader.events(0, u64::MAX).unwrap().events.len(), 0);

    let opened = store(&dir);

    assert_eq!(
        *opened.rebuilt(),
        Rebuilt {
            rollups: 1,
            events: 1,
            failed: None
        }
    );
    let found = reader.events(0, u64::MAX).unwrap().events;
    assert_eq!(found, [oom_kill(T0 + 5 * SECOND)]);
    assert_eq!(rollup_samples(&dir), [2]);
    drop(opened);

    // Not a second time.
    let opened = store(&dir);
    assert_eq!(*opened.rebuilt(), Rebuilt::default());
    assert_eq!(reader.events(0, u64::MAX).unwrap().events.len(), 1);
    assert_eq!(reader.stats().unwrap().events.records, 1);
    assert_eq!(rollup_samples(&dir), [2]);
}

#[test]
fn a_store_opened_after_a_stop_before_the_rollup_does_not_write_the_events_again() {
    let dir = TempDir::new().unwrap();
    // After the snapshots and their events: no rollup.
    stopped_between_writes(&dir, &["rollup"]);
    let reader = reader(&dir);
    assert_eq!(reader.stats().unwrap().events.records, 1);

    let opened = store(&dir);

    assert_eq!(
        *opened.rebuilt(),
        Rebuilt {
            rollups: 1,
            events: 0,
            failed: None
        }
    );
    assert_eq!(reader.stats().unwrap().events.records, 1);
    assert_eq!(reader.events(0, u64::MAX).unwrap().events.len(), 1);
}

#[test]
fn a_rollup_that_reaches_the_newest_snapshots_says_nothing_was_left_out() {
    let dir = TempDir::new().unwrap();
    // The rollup is there and the events are not. No kill leaves that,
    // since the rollup is written last; an events tier that could not be
    // written does, and so did a kill under a build that wrote the
    // rollup before the events. It is not looked for: a store that opens
    // after a stop that wrote everything reads no record.
    stopped_between_writes(&dir, &["events"]);

    let mut opened = store(&dir);

    assert_eq!(*opened.rebuilt(), Rebuilt::default());
    assert_eq!(reader(&dir).stats().unwrap().events.records, 0);
    let (appended, reads) = Noting::around(&mut opened, &dir);
    rebuild(&mut opened, REBUILD_AT_MOST_BYTES).unwrap();
    assert_eq!((reads.get(), appended.borrow().len()), (0, 0));
}

#[test]
fn events_left_out_are_written_when_older_records_of_events_are_there() {
    let dir = TempDir::new().unwrap();
    // A minute written whole, with an event and its record.
    let mut whole = store(&dir);
    let mut with_event = snapshot(T0);
    with_event.events.push(oom_kill(T0));
    whole.record(&mut with_event).unwrap();
    whole.flush().unwrap();
    drop(whole);
    // Then the snapshots of a later minute and nothing else of it, put
    // there directly: one has an event.
    let mut left = snapshot(T0 + 65 * SECOND);
    left.events.push(oom_kill(T0 + 65 * SECOND));
    let payload = codec::encode(&[snapshot(T0 + 60 * SECOND), left]).unwrap();
    open_backend(&dir.path().join("history"), true)
        .unwrap()
        .append(Tier::Full, T0 + 60 * SECOND, T0 + 65 * SECOND, &payload)
        .unwrap();
    let reader = reader(&dir);
    assert_eq!(reader.stats().unwrap().events.records, 1);

    let opened = store(&dir);

    // The record of events that is there is the earlier minute's, and
    // does not stand for this one's.
    assert_eq!(
        *opened.rebuilt(),
        Rebuilt {
            rollups: 1,
            events: 1,
            failed: None
        }
    );
    let found = reader.events(0, u64::MAX).unwrap().events;
    assert_eq!(found, [oom_kill(T0), oom_kill(T0 + 65 * SECOND)]);
    assert_eq!(rollup_samples(&dir), [1, 2]);
}

#[test]
fn a_store_stopped_while_making_them_again_goes_on_from_what_it_had_made() {
    let dir = TempDir::new().unwrap();
    stopped_between_writes(&dir, &["events", "rollup"]);
    // The events are made again first and the rollups after them. A
    // stop between the two leaves the events this store made and no
    // rollup: here the rollup it made is taken away again.
    drop(store(&dir));
    break_tier(&dir, "rollup");
    mend_tier(&dir, "rollup");
    let reader = reader(&dir);
    assert_eq!(reader.stats().unwrap().events.records, 1);
    assert_eq!(rollup_samples(&dir), [0u32; 0]);

    let opened = store(&dir);

    // The record of events it had made is known for the newest
    // snapshots' and is not made a second time.
    assert_eq!(
        *opened.rebuilt(),
        Rebuilt {
            rollups: 1,
            events: 0,
            failed: None
        }
    );
    assert_eq!(reader.stats().unwrap().events.records, 1);
    assert_eq!(reader.events(0, u64::MAX).unwrap().events.len(), 1);
    assert_eq!(rollup_samples(&dir), [2]);
}

#[test]
fn a_record_cut_short_by_the_stop_is_not_there_and_the_ones_before_it_get_their_rollup() {
    let dir = TempDir::new().unwrap();
    let mut killed = store_writing_every(&dir, 10);
    for second in (0..=25).step_by(5) {
        killed.record(&mut snapshot(T0 + second * SECOND)).unwrap();
    }
    drop(killed);
    // Two records of snapshots were written. The second is cut short, as
    // a stop in the middle of writing it leaves it.
    let path = fs::read_dir(dir.path().join("history/full"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let bytes = fs::read(&path).unwrap();
    fs::write(&path, &bytes[..bytes.len() - 3]).unwrap();
    assert_eq!(reader(&dir).stats().unwrap().full.records, 1);

    let mut store = store_writing_every(&dir, 10);

    assert_eq!(
        *store.rebuilt(),
        Rebuilt {
            rollups: 1,
            events: 0,
            failed: None
        }
    );
    assert_eq!(rollup_samples(&dir), [2]);
    // And what is recorded next is kept: it is written where the whole
    // records end.
    for second in (30..=40).step_by(5) {
        store.record(&mut snapshot(T0 + second * SECOND)).unwrap();
    }
    assert_eq!(reader(&dir).stats().unwrap().full.records, 2);
}

#[test]
fn a_store_killed_twice_in_a_minute_makes_a_rollup_of_each_part_once() {
    let dir = TempDir::new().unwrap();
    let mut killed = store_writing_every(&dir, 10);
    for second in (0..=25).step_by(5) {
        killed.record(&mut snapshot(T0 + second * SECOND)).unwrap();
    }
    drop(killed);
    // Started again in the same minute, and killed again: of 30 to 45
    // seconds, the stretch of 30 and 35 was written.
    let mut killed = store_writing_every(&dir, 10);
    assert_eq!(rollup_samples(&dir), [4]);
    for second in (30..=45).step_by(5) {
        killed.record(&mut snapshot(T0 + second * SECOND)).unwrap();
    }
    drop(killed);

    let store = store_writing_every(&dir, 10);

    // A rollup of the two snapshots written since the one made at the
    // start before, which stays as it was.
    assert_eq!(store.rebuilt().rollups, 1);
    assert_eq!(rollup_samples(&dir), [4, 2]);
    let rollups = open_backend(&dir.path().join("history"), false)
        .unwrap()
        .range_all(Tier::Rollup, 0, u64::MAX)
        .unwrap();
    assert_eq!(
        rollups
            .iter()
            .map(|rollup| (rollup.start_ms, rollup.end_ms))
            .collect::<Vec<_>>(),
        // A rollup begins where its first snapshot's interval began.
        [
            (T0 - 5 * SECOND, T0 + 15 * SECOND),
            (T0 + 25 * SECOND, T0 + 35 * SECOND)
        ]
    );
}

/// The only segment file of a tier.
fn only_segment(dir: &TempDir, tier: &str) -> std::path::PathBuf {
    let mut files = fs::read_dir(dir.path().join("history").join(tier)).unwrap();
    let path = files.next().unwrap().unwrap().path();
    assert!(files.next().is_none());
    path
}

#[test]
fn no_rollup_is_made_from_a_record_whose_checksum_fails() {
    let dir = TempDir::new().unwrap();
    let mut killed = store_writing_every(&dir, 10);
    for second in (0..=25).step_by(5) {
        // Large enough that a reader has their text before it comes to
        // the end of the record.
        let mut large = bulky(T0 + second * SECOND, 1 << 20);
        killed.record(&mut large).unwrap();
    }
    drop(killed);
    // Two records of snapshots. The last byte of the first is changed:
    // its text still comes out whole, and its checksum, which is at its
    // end, does not agree.
    let path = only_segment(&dir, "full");
    let mut bytes = fs::read(&path).unwrap();
    let payload_len = u32::from_le_bytes(bytes[20..24].try_into().unwrap()) as usize;
    bytes[24 + payload_len - 1] ^= 0x01;
    fs::write(&path, bytes).unwrap();

    let store = store_writing_every(&dir, 10);

    // The rollup is of the second record only, and the first is said.
    assert_eq!(store.rebuilt().rollups, 1);
    assert!(store.rebuilt().failed.is_some());
    assert_eq!(rollup_samples(&dir), [2]);
}

#[test]
fn a_rollup_whose_times_are_wrong_does_not_have_the_same_made_at_every_start() {
    let dir = TempDir::new().unwrap();
    let mut killed = store_writing_every(&dir, 10);
    record_minute(&mut killed, T0 - 60 * SECOND);
    for second in (0..=25).step_by(5) {
        killed.record(&mut snapshot(T0 + second * SECOND)).unwrap();
    }
    drop(killed);
    // The one rollup there is, of the minute before, with its start
    // changed to half an hour on: a header has no checksum. By its start
    // it is now the newest whatever is written after it, and its end is
    // before the newest snapshots'.
    let path = only_segment(&dir, "rollup");
    let mut bytes = fs::read(&path).unwrap();
    bytes[4..12].copy_from_slice(&(T0 + 1800 * SECOND).to_le_bytes());
    fs::write(&path, bytes).unwrap();

    let first = store_writing_every(&dir, 10);
    assert_eq!(first.rebuilt().rollups, 1);
    drop(first);
    let second = store_writing_every(&dir, 10);

    // What the first start made is seen by the second.
    assert_eq!(*second.rebuilt(), Rebuilt::default());
    // In order of their starts, as the headers give them.
    assert_eq!(rollup_samples(&dir), [4, 12]);
}

#[test]
fn nothing_is_made_from_a_newest_record_that_ends_before_it_begins() {
    let dir = TempDir::new().unwrap();
    drop(store(&dir));
    let mut with_event = snapshot(T0 + 60 * SECOND);
    with_event.events.push(oom_kill(T0 + 60 * SECOND));
    let payload = codec::encode(&[with_event]).unwrap();
    open_backend(&dir.path().join("history"), true)
        .unwrap()
        .append(Tier::Full, T0 + 60 * SECOND, T0, &payload)
        .unwrap();

    for _ in 0..2 {
        let opened = store(&dir);

        // A record of its events would begin after it ends, and the next
        // start would not know it for this record's: none is written,
        // and it is said.
        let rebuilt = opened.rebuilt();
        assert_eq!((rebuilt.rollups, rebuilt.events), (0, 0));
        assert!(rebuilt.failed.as_ref().unwrap().contains("ends before"));
        let stats = reader(&dir).stats().unwrap();
        assert_eq!((stats.events.records, stats.rollup.records), (0, 0));
    }
}

#[test]
fn the_reason_kept_is_short_whatever_the_record_held() {
    let dir = TempDir::new().unwrap();
    drop(store(&dir));
    // A long string where a snapshot is expected: the reason quotes it.
    let payload = codec::encode(&["é".repeat(10_000)]).unwrap();
    open_backend(&dir.path().join("history"), true)
        .unwrap()
        .append(Tier::Full, T0, T0, &payload)
        .unwrap();

    let opened = store(&dir);

    let why = opened.rebuilt().failed.as_ref().unwrap();
    assert_eq!(why.chars().count(), 203, "{why}");
    assert!(why.ends_with("..."));
}

#[test]
fn a_record_of_events_whose_times_are_wrong_does_not_have_the_newest_written_twice() {
    let dir = TempDir::new().unwrap();
    // A minute with an event, written whole. Then a later one with an
    // event, stopped after its events were written.
    let mut stopped = store(&dir);
    let mut first = snapshot(T0);
    first.events.push(oom_kill(T0));
    stopped.record(&mut first).unwrap();
    let mut second = snapshot(T0 + 60 * SECOND);
    second.events.push(oom_kill(T0 + 60 * SECOND));
    stopped.record(&mut second).unwrap();
    break_tier(&dir, "rollup");
    assert!(stopped.flush().is_err());
    drop(stopped);
    mend_tier(&dir, "rollup");
    // The first record of events with its start changed to half an hour
    // on: by its start it is the newest, and it ends before the newest
    // snapshots begin.
    let path = only_segment(&dir, "events");
    let mut bytes = fs::read(&path).unwrap();
    bytes[4..12].copy_from_slice(&(T0 + 1800 * SECOND).to_le_bytes());
    fs::write(&path, bytes).unwrap();
    let reader = reader(&dir);
    assert_eq!(reader.stats().unwrap().events.records, 2);

    let opened = store(&dir);

    // The record of the newest snapshots' events is found by its end.
    assert_eq!(opened.rebuilt().events, 0);
    assert_eq!(reader.stats().unwrap().events.records, 2);
}

#[test]
fn what_is_made_again_is_written_events_first() {
    let dir = TempDir::new().unwrap();
    stopped_between_writes(&dir, &["events", "rollup"]);
    let mut opened = store(&dir);
    assert_eq!((opened.rebuilt().events, opened.rebuilt().rollups), (1, 1));
    // The same again, with the writes noted.
    for tier in ["events", "rollup"] {
        break_tier(&dir, tier);
        mend_tier(&dir, tier);
    }
    let (appended, _) = Noting::around(&mut opened, &dir);

    rebuild(&mut opened, REBUILD_AT_MOST_BYTES).unwrap();

    // A stop between the two leaves the events without the rollup, which
    // the next start sees; the rollup without the events it would take
    // for nothing left out.
    assert_eq!(*appended.borrow(), [Tier::Events, Tier::Rollup]);
}

#[test]
fn only_the_newest_records_events_are_written_when_older_records_are_read_too() {
    let dir = TempDir::new().unwrap();
    // Two minutes, each with an event. The first is written whole; of
    // the second only the snapshots are there. No rollup of either, so
    // both records are read.
    let mut whole = store(&dir);
    let mut first = snapshot(T0);
    first.events.push(oom_kill(T0));
    whole.record(&mut first).unwrap();
    whole.flush().unwrap();
    drop(whole);
    break_tier(&dir, "rollup");
    mend_tier(&dir, "rollup");
    let mut second = snapshot(T0 + 60 * SECOND);
    second.events.push(oom_kill(T0 + 60 * SECOND));
    let payload = codec::encode(&[second]).unwrap();
    open_backend(&dir.path().join("history"), true)
        .unwrap()
        .append(Tier::Full, T0 + 60 * SECOND, T0 + 60 * SECOND, &payload)
        .unwrap();

    let opened = store(&dir);

    assert_eq!((opened.rebuilt().rollups, opened.rebuilt().events), (2, 1));
    let found = reader(&dir).events(0, u64::MAX).unwrap().events;
    assert_eq!(found, [oom_kill(T0), oom_kill(T0 + 60 * SECOND)]);
}

#[test]
fn a_newest_record_read_in_part_has_its_rollup_made_once() {
    let dir = TempDir::new().unwrap();
    drop(store(&dir));
    // Three snapshots and then a line that is not one, in a record whose
    // times say it goes on to the fourth.
    let mut writer = codec::Writer::new().unwrap();
    for second in [0, 5, 10] {
        let line = serde_json::to_vec(&snapshot(T0 + second * SECOND)).unwrap();
        writer.push_json(&line).unwrap();
    }
    writer.push_json(b"\"not a snapshot\"").unwrap();
    let payload = writer.finish().unwrap();
    open_backend(&dir.path().join("history"), true)
        .unwrap()
        .append(Tier::Full, T0, T0 + 15 * SECOND, &payload)
        .unwrap();

    for start in 0..3 {
        let opened = store(&dir);

        // The rollup never reaches the end of the record, so every start
        // reads it; only the first has snapshots without a rollup.
        assert_eq!(opened.rebuilt().rollups, u64::from(start == 0));
        assert!(opened.rebuilt().failed.is_some());
        assert_eq!(rollup_samples(&dir), [3]);
    }
}

#[test]
fn the_events_of_a_record_of_one_snapshot_are_not_written_again() {
    let dir = TempDir::new().unwrap();
    // One snapshot, with an event: its record begins and ends at the same
    // moment, and so does the record of its events. Stopped before the
    // rollup.
    let mut stopped = store(&dir);
    let mut only = snapshot(T0);
    only.events.push(oom_kill(T0));
    stopped.record(&mut only).unwrap();
    break_tier(&dir, "rollup");
    assert!(stopped.flush().is_err());
    drop(stopped);
    mend_tier(&dir, "rollup");
    let reader = reader(&dir);
    assert_eq!(reader.stats().unwrap().events.records, 1);

    let opened = store(&dir);

    assert_eq!((opened.rebuilt().rollups, opened.rebuilt().events), (1, 0));
    assert_eq!(reader.stats().unwrap().events.records, 1);
}

#[test]
fn the_rollups_are_made_when_the_events_cannot_be_written() {
    let dir = TempDir::new().unwrap();
    stopped_between_writes(&dir, &["events", "rollup"]);
    let mut opened = store(&dir);
    // The same again, with the events refused.
    for tier in ["events", "rollup"] {
        break_tier(&dir, tier);
        mend_tier(&dir, tier);
    }
    Noting::refusing(&mut opened, &dir, Tier::Events);
    opened.rebuilt = Rebuilt::default();

    let said = rebuild(&mut opened, REBUILD_AT_MOST_BYTES);

    // Each tier is written whether or not the other could be, and the
    // failure is said.
    assert_eq!(said.unwrap_err().to_string(), "refused");
    assert_eq!((opened.rebuilt.rollups, opened.rebuilt.events), (1, 0));
    assert_eq!(rollup_samples(&dir), [2]);
}

#[test]
fn snapshots_written_after_the_clock_was_set_back_are_not_looked_for() {
    let dir = TempDir::new().unwrap();
    let mut killed = store_writing_every(&dir, 10);
    record_minute(&mut killed, T0);
    // The clock is set back ten minutes. The minute that was open is
    // written with its rollup, then a stretch of the earlier time, and
    // the recorder is killed.
    for second in [0, 5, 10] {
        let at_ms = T0 - 600 * SECOND + second * SECOND;
        killed.record(&mut snapshot(at_ms)).unwrap();
    }
    drop(killed);
    let before = reader(&dir).stats().unwrap();
    assert_eq!(rollup_samples(&dir), [12]);

    let store = store_writing_every(&dir, 10);

    // A limit, and not what would be wished: what was left out is looked
    // for after the newest rollup, and these snapshots are before it.
    // They stay as snapshots, without a rollup.
    assert_eq!(*store.rebuilt(), Rebuilt::default());
    assert_eq!(reader(&dir).stats().unwrap(), before);
    assert_eq!(before.full.records, 7);
}

/// What [`Store::rebuild`] says: nothing when all was made, and
/// otherwise each reason, joined as [`Store::open`] joins them.
fn rebuild(store: &mut Store, at_most_bytes: u64) -> Result<(), String> {
    match store.rebuild(at_most_bytes) {
        Ok(reasons) if reasons.is_empty() => Ok(()),
        Ok(reasons) => Err(reasons
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("; ")),
        Err(error) => Err(error.to_string()),
    }
}

#[test]
fn every_reason_a_start_could_not_make_everything_is_said() {
    let dir = TempDir::new().unwrap();
    let mut stopped = store(&dir);
    for minute in 0..3 {
        record_minute(&mut stopped, T0 + minute * 60 * SECOND);
    }
    stopped.flush().unwrap();
    drop(stopped);
    let mut opened = store(&dir);
    break_tier(&dir, "rollup");
    mend_tier(&dir, "rollup");
    Noting::refusing(&mut opened, &dir, Tier::Rollup);
    opened.rebuilt = Rebuilt::default();

    // Its rollup cannot be written, and the other records are not read.
    let said = rebuild(&mut opened, 1).unwrap_err();

    assert!(said.contains("refused"), "{said}");
    assert!(said.contains("more than 0 MiB"), "{said}");
}

/// How long the snapshots of a record of them are as text.
fn text_bytes(payload: &[u8]) -> u64 {
    codec::decompress(payload, codec::MAX_DECODED_BYTES)
        .unwrap()
        .len() as u64
}

#[test]
fn no_record_is_begun_once_as_much_text_as_allowed_has_been_read() {
    let dir = TempDir::new().unwrap();
    let mut stopped = store(&dir);
    for minute in 0..5 {
        record_minute(&mut stopped, T0 + minute * 60 * SECOND);
    }
    stopped.flush().unwrap();
    drop(stopped);
    let history = dir.path().join("history");
    let records = open_backend(&history, false)
        .unwrap()
        .range_all(Tier::Full, 0, u64::MAX)
        .unwrap();
    assert_eq!(records.len(), 5);
    let a_minute = text_bytes(&records[0].payload);
    let mut opened = store(&dir);
    // Five minutes of snapshots with an event in the last, and no rollup
    // or events of any of it, three times over.
    let mut made = |at_most_bytes: u64| {
        break_tier(&dir, "rollup");
        mend_tier(&dir, "rollup");
        opened.backend = open_backend(&history, true).unwrap();
        opened.rebuilt = Rebuilt::default();
        let said = rebuild(&mut opened, at_most_bytes);
        (
            opened.rebuilt.rollups,
            said.map_err(|error| error.to_string()),
        )
    };

    // Allowed less than a record: the first is read, since nothing had
    // been read when it was begun, and no other.
    let (rollups, said) = made(1);
    assert_eq!(rollups, 1);
    assert!(said.unwrap_err().contains("more than 0 MiB"));
    assert_eq!(rollup_samples(&dir), [12]);

    // Allowed exactly a record: that much has been read when the second
    // would be begun.
    let (rollups, said) = made(a_minute);
    assert_eq!((rollups, said.is_err()), (1, true));

    // Allowed a byte more than a record: the second is begun too, and
    // they are the oldest two.
    let (rollups, said) = made(a_minute + 1);
    assert_eq!(rollups, 2);
    assert!(said.is_err());
    let rollups = open_backend(&history, false)
        .unwrap()
        .range_all(Tier::Rollup, 0, u64::MAX)
        .unwrap();
    assert_eq!(rollups[1].end_ms, T0 + 2 * 60 * SECOND - 1);

    // Allowed exactly what there is: all of it is read, and reading it
    // all is not a failure.
    let (rollups, said) = made(5 * a_minute);
    assert_eq!((rollups, said), (5, Ok(())));
}

#[test]
fn the_events_of_the_newest_record_are_not_made_again_when_it_was_not_read() {
    let dir = TempDir::new().unwrap();
    let mut stopped = store(&dir);
    // Two records of snapshots, each with an event.
    for at_ms in [T0, T0 + 60 * SECOND] {
        let mut with_event = snapshot(at_ms);
        with_event.events.push(oom_kill(at_ms));
        stopped.record(&mut with_event).unwrap();
    }
    stopped.flush().unwrap();
    drop(stopped);
    let mut opened = store(&dir);
    for tier in ["rollup", "events"] {
        break_tier(&dir, tier);
        mend_tier(&dir, tier);
    }
    opened.backend = open_backend(&dir.path().join("history"), true).unwrap();
    opened.rebuilt = Rebuilt::default();

    // Only the first of the two records is read.
    assert!(rebuild(&mut opened, 1).is_err());

    // It is not the newest, and only the newest can be without its
    // events: its own are not written as the newest's, whose snapshots
    // were not read.
    assert_eq!(opened.rebuilt.rollups, 1);
    assert_eq!(opened.rebuilt.events, 0);
    assert_eq!(reader(&dir).stats().unwrap().events.records, 0);
}

#[test]
fn a_store_opened_after_a_stop_that_wrote_everything_makes_nothing() {
    let dir = TempDir::new().unwrap();
    let mut stopped = store_writing_every(&dir, 10);
    for second in (0..=65).step_by(5) {
        let mut snapshot = snapshot(T0 + second * SECOND);
        // The newest snapshots have events, and a record of them.
        if second == 5 || second == 65 {
            snapshot.events.push(oom_kill(snapshot.taken_at_ms));
        }
        stopped.record(&mut snapshot).unwrap();
    }
    stopped.flush().unwrap();
    drop(stopped);
    let before = reader(&dir).stats().unwrap();

    let mut opened = store_writing_every(&dir, 10);

    assert_eq!(*opened.rebuilt(), Rebuilt::default());
    assert_eq!(reader(&dir).stats().unwrap(), before);
    // And it read no record to know: where the newest rollup and the
    // newest snapshots end is enough.
    let (appended, reads) = Noting::around(&mut opened, &dir);
    rebuild(&mut opened, REBUILD_AT_MOST_BYTES).unwrap();
    assert_eq!((reads.get(), appended.borrow().len()), (0, 0));
}

#[test]
fn a_store_opened_makes_the_rollups_of_no_more_than_its_last_ten_minutes() {
    let dir = TempDir::new().unwrap();
    let mut stopped = store(&dir);
    for minute in 0..30 {
        record_minute(&mut stopped, T0 + minute * 60 * SECOND);
    }
    stopped.flush().unwrap();
    drop(stopped);
    // Half an hour of snapshots, and no rollup of any of it.
    break_tier(&dir, "rollup");
    mend_tier(&dir, "rollup");

    let opened = store(&dir);

    // The last ten minutes, each whole.
    assert_eq!(opened.rebuilt().rollups, 10);
    assert_eq!(rollup_samples(&dir), [12; 10]);
    let first = open_backend(&dir.path().join("history"), false)
        .unwrap()
        .range_all(Tier::Rollup, 0, u64::MAX)
        .unwrap()[0]
        .end_ms;
    assert_eq!(first, T0 + 21 * 60 * SECOND - 1);
}

#[test]
fn a_store_still_opens_when_what_was_left_cannot_be_read() {
    let dir = TempDir::new().unwrap();
    drop(store(&dir));
    // Two records of snapshots without a rollup. The first is not
    // snapshots at all.
    let mut backend = open_backend(&dir.path().join("history"), true).unwrap();
    let nonsense = codec::encode(&["not a snapshot"]).unwrap();
    backend
        .append(Tier::Full, T0, T0 + 5 * SECOND, &nonsense)
        .unwrap();
    let sound = codec::encode(&[snapshot(T0 + 10 * SECOND)]).unwrap();
    backend
        .append(Tier::Full, T0 + 10 * SECOND, T0 + 10 * SECOND, &sound)
        .unwrap();
    drop(backend);

    let mut opened = store(&dir);

    // What can be read has its rollup, the failure is kept to be said,
    // and the store records.
    assert_eq!(opened.rebuilt().rollups, 1);
    assert!(opened.rebuilt().failed.is_some());
    assert_eq!(rollup_samples(&dir), [1]);
    opened.record(&mut snapshot(T0 + 120 * SECOND)).unwrap();
    opened.flush().unwrap();
    assert_eq!(rollup_samples(&dir), [1, 1]);
}

#[test]
fn a_record_never_runs_across_the_end_of_a_minute() {
    let dir = TempDir::new().unwrap();
    let mut store = store_writing_every(&dir, 10);
    // Not a length the store accepts, and set past its check: this is
    // why. Stretches of 25 seconds begin 0, 25, 50 and 75 seconds after
    // T0. The third runs across the end of the minute and is cut there,
    // which makes four records of what would be three.
    store.write_every_ms = 25_000;
    for second in (0..=75).step_by(5) {
        store.record(&mut snapshot(T0 + second * SECOND)).unwrap();
    }

    let records = open_backend(&dir.path().join("history"), false)
        .unwrap()
        .range_all(Tier::Full, 0, u64::MAX)
        .unwrap();
    let spans: Vec<_> = records
        .iter()
        .map(|record| {
            (
                (record.start_ms - T0) / SECOND,
                (record.end_ms - T0) / SECOND,
            )
        })
        .collect();
    assert_eq!(spans, [(0, 20), (25, 45), (50, 55), (60, 70)]);
    assert_eq!(reader(&dir).stats().unwrap().rollup.records, 1);
}

#[test]
fn only_a_write_interval_that_divides_a_minute_is_accepted_and_nothing_is_made_for_another() {
    let accepted = [10_000, 12_000, 15_000, 20_000, 30_000, 60_000];
    assert_eq!(WRITE_EVERY.map(|every| every.as_millis()), accepted);
    // Every whole second from none to past a minute, and a few that are
    // not whole or not sane.
    let whole = (0..=61).map(|seconds| seconds * 1000);
    let odd = [9_999, 10_001, 12_500, 59_999, 60_001, 120_000, u64::MAX];
    for millis in whole.chain(odd) {
        let dir = TempDir::new().unwrap();
        let opened = Store::open(Config {
            write_every: Duration::from_millis(millis),
            ..config(&dir)
        });
        match opened {
            Ok(_) => assert!(accepted.contains(&u128::from(millis)), "{millis}"),
            Err(error) => {
                assert!(!accepted.contains(&u128::from(millis)), "{millis}: {error}");
                assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "{error}");
                let said = error.to_string();
                assert!(said.contains("10, 12, 15, 20, 30 or 60 seconds"), "{said}");
                assert!(!dir.path().join("history").exists(), "{millis}");
            }
        }
    }
    // Ten seconds and a little is not ten seconds.
    let dir = TempDir::new().unwrap();
    let opened = Store::open(Config {
        write_every: Duration::from_micros(10_000_500),
        ..config(&dir)
    });
    assert!(opened.is_err());
}

#[test]
fn a_minute_too_large_for_one_record_is_written_as_several() {
    let dir = TempDir::new().unwrap();
    let mut store = store(&dir);
    // Five snapshots of 20 MiB in one minute: more than one record holds.
    for step in 0..5 {
        store
            .record(&mut bulky(T0 + step * 5 * SECOND, 10 << 20))
            .unwrap();
    }
    store.flush().unwrap();

    let reader = reader(&dir);
    let stats = reader.stats().unwrap();
    assert!(stats.full.records >= 2, "{stats:?}");
    // Each part of the minute has a summary of its own.
    assert_eq!(stats.rollup.records, stats.full.records, "{stats:?}");
    for step in 0..5 {
        let at = T0 + step * 5 * SECOND;
        let point = reader.at(at).unwrap().unwrap();
        assert_eq!(point.snapshot.unwrap().taken_at_ms, at);
    }
}

#[test]
fn a_snapshot_too_large_for_any_record_is_summarized_only() {
    let dir = TempDir::new().unwrap();
    let mut store = store(&dir);
    let mut huge = bulky(T0 + SECOND, 0);
    huge.capabilities.collectors[1].reason = Some("x".repeat(MAX_CHUNK_BYTES as usize));
    huge.events.push(oom_kill(T0 + SECOND));
    store.record(&mut huge).unwrap();
    store.record(&mut snapshot(T0 + 6 * SECOND)).unwrap();
    store.flush().unwrap();
    // The store says how many it could not keep, for its user to report.
    let cut = store.snapshots_cut();
    assert_eq!((cut.without_text, cut.not_kept), (0, 1));

    let reader = reader(&dir);
    let stats = reader.stats().unwrap();
    assert_eq!(stats.full.records, 1, "{stats:?}");
    let rollups = reader.at(T0 + 90 * 60 * SECOND);
    assert!(rollups.unwrap().is_none());
    assert_eq!(reader.events(0, T0 + HOUR).unwrap().events.len(), 1);
    let point = reader.at(T0 + 7 * SECOND).unwrap().unwrap();
    assert_eq!(point.snapshot.unwrap().taken_at_ms, T0 + 6 * SECOND);
}

#[test]
fn a_snapshot_that_is_not_kept_does_not_end_the_record_in_progress() {
    let dir = TempDir::new().unwrap();
    let mut store = store(&dir);
    store.record(&mut snapshot(T0 + SECOND)).unwrap();
    let mut huge = bulky(T0 + 6 * SECOND, 0);
    huge.capabilities.collectors[1].reason = Some("x".repeat(MAX_CHUNK_BYTES as usize));
    store.record(&mut huge).unwrap();
    store.record(&mut snapshot(T0 + 11 * SECOND)).unwrap();
    store.flush().unwrap();
    assert_eq!(store.snapshots_cut().not_kept, 1);

    // The minute is one record of each kind: the two snapshots that are
    // kept are together, and there is one summary, not three.
    let reader = reader(&dir);
    let stats = reader.stats().unwrap();
    assert_eq!(
        (stats.full.records, stats.rollup.records),
        (1, 1),
        "{stats:?}"
    );
    let first = reader.at(T0 + 2 * SECOND).unwrap().unwrap();
    assert_eq!(first.snapshot.unwrap().taken_at_ms, T0 + SECOND);
    let last = reader.at(T0 + 12 * SECOND).unwrap().unwrap();
    assert_eq!(last.snapshot.unwrap().taken_at_ms, T0 + 11 * SECOND);
}

#[test]
fn a_snapshot_too_large_for_a_record_is_kept_without_its_text_and_says_so() {
    let dir = TempDir::new().unwrap();
    let mut store = store(&dir);
    store.record(&mut snapshot(T0 + SECOND)).unwrap();
    // Sixteen thousand processes with command lines and cgroup names as
    // long as they get: more than a record holds.
    let mut large = snapshot(T0 + 6 * SECOND);
    large.processes = (0..16_000u32)
        .map(|pid| {
            let mut process = process(10 + pid, Some(0.5), u64::from(pid));
            process.cmdline = vec![format!("run-{pid}"), "x".repeat(4000)];
            process.cgroup = Some(format!("/{}", "c".repeat(250)));
            process
        })
        .collect();
    // One of them is a kernel thread, which has no command line.
    large.processes[0].cmdline = Vec::new();
    large.capabilities.collectors[0].reason = Some("incomplete: earlier reason".into());
    assert!(serde_json::to_vec(&large).unwrap().len() as u64 > MAX_CHUNK_BYTES);
    store.record(&mut large).unwrap();
    // What it was given is as it was: the live ring shares it after.
    assert_eq!(large.processes[5].cmdline.len(), 2);
    assert_eq!(
        large.processes[5].cgroup.as_deref().map(str::len),
        Some(251)
    );
    assert_eq!(
        large.capabilities.collectors[0].reason.as_deref(),
        Some("incomplete: earlier reason")
    );
    store.flush().unwrap();
    let cut = store.snapshots_cut();
    assert_eq!((cut.without_text, cut.not_kept), (1, 0));

    // It is there, with every process and its numbers, and says what it
    // lacks, after what it said before.
    let point = reader(&dir).at(T0 + 7 * SECOND).unwrap().unwrap();
    let kept = point.snapshot.unwrap();
    assert_eq!(kept.taken_at_ms, T0 + 6 * SECOND);
    assert_eq!(kept.processes.len(), 16_000);
    assert_eq!(kept.processes[5].rss, 5);
    assert_eq!(kept.processes[5].cmdline, ["\u{2026}"]);
    assert_eq!(kept.processes[5].cgroup, None);
    assert!(kept.processes[0].cmdline.is_empty());
    let status = kept
        .capabilities
        .collectors
        .iter()
        .find(|c| c.name == "proc");
    let reason = status.unwrap().reason.clone().unwrap();
    assert!(
        reason.starts_with("incomplete: this snapshot was too large"),
        "{reason}"
    );
    assert!(
        reason.ends_with("before that, incomplete: earlier reason"),
        "{reason}"
    );
    // The snapshot before it was not held back by it.
    let before = reader(&dir).at(T0 + 2 * SECOND).unwrap().unwrap();
    assert_eq!(before.snapshot.unwrap().taken_at_ms, T0 + SECOND);
    // The summary of the minute was made from the whole of it.
    let backend = open_backend(&dir.path().join("history"), false).unwrap();
    let rollups = backend.range_all(Tier::Rollup, 0, u64::MAX / 2).unwrap();
    let rollups: Vec<Rollup> = rollups
        .iter()
        .flat_map(|record| codec::decode::<Rollup>(&record.payload).unwrap())
        .collect();
    let mut listed = rollups.iter().flat_map(|rollup| &rollup.processes);
    let largest = listed.find(|process| process.pid == 16_009).unwrap();
    assert_eq!(largest.cmdline, ["run-15999".to_owned(), "x".repeat(4000)]);
    assert_eq!(largest.cgroup, Some(format!("/{}", "c".repeat(250))));
}

#[test]
fn a_damaged_snapshot_record_falls_back_to_the_minutes_rollup() {
    let dir = TempDir::new().unwrap();
    let mut store = store(&dir);
    record_minute(&mut store, T0);
    store.flush().unwrap();
    drop(store);
    // Flip a byte in the middle of the only snapshot record's payload.
    let path = fs::read_dir(dir.path().join("history/full"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let mut bytes = fs::read(&path).unwrap();
    let middle = bytes.len() / 2;
    bytes[middle] ^= 0x55;
    fs::write(&path, bytes).unwrap();

    let point = reader(&dir).at(T0 + 30 * SECOND).unwrap().unwrap();

    assert_eq!(point.resolution, Resolution::Rollup);
}

#[test]
fn a_damaged_event_record_is_counted_and_the_rest_are_read() {
    let dir = TempDir::new().unwrap();
    let mut store = store(&dir);
    for minute in 0..3 {
        let mut snapshot = snapshot(T0 + minute * 60 * SECOND + SECOND);
        snapshot.events.push(oom_kill(snapshot.taken_at_ms));
        store.record(&mut snapshot).unwrap();
    }
    store.flush().unwrap();
    drop(store);
    let path = fs::read_dir(dir.path().join("history/events"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let mut bytes = fs::read(&path).unwrap();
    // Inside the first record's payload, just after its header.
    bytes[30] ^= 0x55;
    bytes[31] ^= 0x55;
    fs::write(&path, bytes).unwrap();

    let log = reader(&dir).events(0, T0 + HOUR).unwrap();

    assert_eq!(log.damaged_records, 1);
    assert_eq!(log.events.len(), 2);
}

/// Records three minutes, nothing for one, and another: with a processor
/// use of 0.1 to 0.3 and 0.5.
fn four_minutes(dir: &TempDir) {
    let mut store = store(dir);
    for minute in [0, 1, 2, 4u32] {
        for step in 1..=12 {
            let at_ms = T0 + (u64::from(minute) * 60 + step * 5) * SECOND - 1;
            let mut snapshot = snapshot(at_ms);
            snapshot.cpu.usage = f64::from(minute + 1) / 10.0;
            snapshot.memory.available = u64::from(minute + 1) << 30;
            store.record(&mut snapshot).unwrap();
        }
    }
    store.flush().unwrap();
}

#[test]
fn a_series_has_a_point_for_each_minute_recorded_and_none_for_the_others() {
    let dir = TempDir::new().unwrap();
    four_minutes(&dir);

    let series = reader(&dir)
        .series(Some(T0), T0 + 10 * 60 * SECOND, 100)
        .unwrap();

    assert_eq!(series.step_ms, 60 * SECOND);
    assert_eq!(series.damaged_records, 0);
    let points: Vec<_> = series
        .points
        .iter()
        .map(|point| ((point.at_ms - T0) / SECOND, point.cpu_usage.avg))
        .collect();
    assert_eq!(points, [(0, 0.1), (60, 0.2), (120, 0.3), (240, 0.5)]);
    assert!(series.points.iter().all(|point| point.samples == 12));
    // Without a beginning, from the oldest there is.
    let all = reader(&dir)
        .series(None, T0 + 10 * 60 * SECOND, 100)
        .unwrap();
    assert_eq!(all.points, series.points);
    // Only what is in the period, and nothing for one that ends first.
    let part = reader(&dir).series(Some(T0 + 61 * SECOND), T0 + 179 * SECOND, 100);
    assert_eq!(part.unwrap().points, series.points[1..3]);
    let none = reader(&dir).series(Some(T0 + HOUR), T0, 100).unwrap();
    assert_eq!(none.points, []);
}

#[test]
fn a_series_of_fewer_points_merges_the_minutes_of_each() {
    let dir = TempDir::new().unwrap();
    four_minutes(&dir);

    let series = reader(&dir)
        .series(Some(T0), T0 + 10 * 60 * SECOND - 1, 3)
        .unwrap();

    assert_eq!(series.step_ms, 5 * 60 * SECOND);
    let [point] = &series.points[..] else {
        panic!("{series:?}");
    };
    assert_eq!((point.at_ms, point.samples), (T0, 48));
    // The mean of all samples, the extremes of any.
    assert_eq!(
        point.cpu_usage,
        Stat {
            min: 0.1,
            avg: 0.275,
            max: 0.5
        }
    );
    assert_eq!(
        point.memory_available,
        ByteStat {
            min: 1 << 30,
            avg: 11 << 28,
            max: 5 << 30
        }
    );
    assert_eq!(point.pressure, RollupPressure::default());
}

/// A summary of a window, as the store writes it.
fn window(start_ms: u64, end_ms: u64, samples: u32, cpu: f64, waiting: Option<f64>) -> Rollup {
    let mut snapshot = snapshot(end_ms);
    snapshot.cpu.usage = cpu;
    let mut rollup = summarize(&[snapshot]).unwrap();
    (rollup.start_ms, rollup.end_ms, rollup.samples) = (start_ms, end_ms, samples);
    rollup.pressure.io = waiting.map(|avg| Stat {
        min: 0.0,
        avg,
        max: 0.9,
    });
    rollup
}

fn series_of(windows: &[Rollup], since_ms: u64, until_ms: u64, points: usize) -> Series {
    let dir = TempDir::new().unwrap();
    drop(store(&dir));
    let mut backend = open_backend(&dir.path().join("history"), true).unwrap();
    for window in windows {
        let payload = codec::encode(std::slice::from_ref(window)).unwrap();
        backend
            .append(Tier::Rollup, window.start_ms, window.end_ms, &payload)
            .unwrap();
    }
    let reader = reader(&dir);
    reader.series(Some(since_ms), until_ms, points).unwrap()
}

#[test]
fn a_series_weighs_means_by_samples_and_pressure_by_those_that_have_it() {
    let minute = 60 * SECOND;
    let windows = [
        window(T0, T0 + minute, 30, 0.1, Some(0.2)),
        window(T0 + minute, T0 + 2 * minute, 10, 0.5, None),
        window(T0 + 2 * minute, T0 + 3 * minute, 10, 0.5, Some(0.6)),
    ];
    let series = series_of(&windows, T0, T0 + 10 * minute - 1, 3);
    assert_eq!(series.points.len(), 1);
    let point = &series.points[0];
    assert_eq!((point.samples, point.cpu_usage.avg), (50, 0.26));
    let io = point.pressure.io.as_ref().unwrap();
    assert_eq!((io.min, io.avg, io.max), (0.0, 0.3, 0.9));
    assert_eq!(point.pressure.cpu, None);
}

#[test]
fn a_summary_is_in_the_step_its_middle_is_in_whatever_the_period() {
    // Windows begin with the last snapshot of the minute before.
    let minute = 60 * SECOND;
    let windows = [
        window(T0 - 2 * SECOND, T0 + 58 * SECOND, 12, 0.1, None),
        window(T0 + 58 * SECOND, T0 + 118 * SECOND, 12, 0.9, None),
    ];
    let shown = |since_ms, until_ms| {
        let series = series_of(&windows, since_ms, until_ms, 100);
        let points = series.points.iter();
        points
            .map(|point| (point.at_ms - T0, point.cpu_usage.avg))
            .collect::<Vec<_>>()
    };
    assert_eq!(shown(T0, T0 + 57 * SECOND), [(0, 0.1)]);
    // The second reaches into this period, and is not of its last step.
    assert_eq!(shown(T0, T0 + 59 * SECOND), [(0, 0.1)]);
    assert_eq!(shown(T0, T0 + minute), [(0, 0.1), (minute, 0.9)]);
    assert_eq!(shown(T0 + minute, T0 + HOUR), [(minute, 0.9)]);
}

#[test]
fn a_damaged_summary_is_counted_and_the_rest_of_a_series_is_read() {
    let dir = TempDir::new().unwrap();
    four_minutes(&dir);
    let path = fs::read_dir(dir.path().join("history/rollup"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let mut bytes = fs::read(&path).unwrap();
    // Inside the first record's payload, just after its header.
    bytes[30] ^= 0x55;
    bytes[31] ^= 0x55;
    fs::write(&path, bytes).unwrap();

    let series = reader(&dir).series(Some(T0), T0 + HOUR, 100).unwrap();

    assert_eq!(series.damaged_records, 1);
    assert_eq!(series.points.len(), 3);
}

#[test]
fn snapshots_taken_less_often_are_not_stale_between_readings() {
    let dir = TempDir::new().unwrap();
    let mut store = store(&dir);
    // One snapshot every ten minutes.
    for step in 0..6 {
        let mut snapshot = snapshot(T0 + step * 600 * SECOND);
        snapshot.interval_ms = 600 * SECOND;
        store.record(&mut snapshot).unwrap();
    }
    store.flush().unwrap();
    let reader = reader(&dir);

    for minute in 0..50 {
        let at = T0 + minute * 60 * SECOND + 30 * SECOND;
        let point = reader.at(at).unwrap();
        assert!(point.is_some(), "nothing at minute {minute}");
    }
    // Well after the last one, there is nothing.
    assert_eq!(reader.at(T0 + 50 * 600 * SECOND).unwrap(), None);
}

#[test]
fn records_on_both_sides_of_an_hour_and_a_day_are_found() {
    let dir = TempDir::new().unwrap();
    let mut store = store(&dir);
    // T0 starts an hour; the day turns 20 hours and 20 minutes later.
    let midnight = T0 - T0 % (24 * HOUR) + 24 * HOUR;
    for edge in [T0 + HOUR, midnight] {
        store.record(&mut snapshot(edge - 2 * SECOND)).unwrap();
        store.record(&mut snapshot(edge + 3 * SECOND)).unwrap();
    }
    store.flush().unwrap();
    let reader = reader(&dir);

    for edge in [T0 + HOUR, midnight] {
        let before = reader.at(edge - SECOND).unwrap().unwrap();
        assert_eq!(before.snapshot.unwrap().taken_at_ms, edge - 2 * SECOND);
        // Just over the edge, the answer is still the earlier snapshot.
        let over = reader.at(edge + SECOND).unwrap().unwrap();
        assert_eq!(over.snapshot.unwrap().taken_at_ms, edge - 2 * SECOND);
        let after = reader.at(edge + 4 * SECOND).unwrap().unwrap();
        assert_eq!(after.snapshot.unwrap().taken_at_ms, edge + 3 * SECOND);
    }
}

#[test]
fn a_clock_step_across_minutes_keeps_every_record_findable() {
    let dir = TempDir::new().unwrap();
    let mut store = store(&dir);
    record_minute(&mut store, T0 + 10 * 60 * SECOND);
    // The clock is set back eight minutes.
    record_minute(&mut store, T0 + 2 * 60 * SECOND);
    record_minute(&mut store, T0 + 3 * 60 * SECOND);
    store.flush().unwrap();
    let reader = reader(&dir);

    for minute in [2, 3, 10] {
        let at = T0 + minute * 60 * SECOND + 31 * SECOND;
        let point = reader.at(at).unwrap().unwrap();
        assert_eq!(point.snapshot.unwrap().taken_at_ms, at - SECOND - 1);
    }
    assert_eq!(reader.stats().unwrap().full.records, 3);
}

#[test]
fn a_reader_is_not_disturbed_by_a_writer_removing_segments() {
    let dir = TempDir::new().unwrap();
    let mut config = config(&dir);
    config.full_retention = Duration::from_secs(3600);
    config.rollup_retention = Duration::from_secs(3600);
    let mut store = Store::open(config).unwrap();
    record_minute(&mut store, T0);
    store.flush().unwrap();
    let history = dir.path().join("history");
    let reading = std::thread::spawn(move || {
        let reader = Reader::open(&history).unwrap();
        for round in 0..3000u64 {
            reader.stats().unwrap();
            reader.at(T0 + round * 60 * SECOND).unwrap();
            reader.events(0, u64::MAX / 2).unwrap();
        }
    });
    // Each step forward makes everything before it expire.
    for step in 1..200 {
        record_minute(&mut store, T0 + step * 3 * HOUR);
    }
    store.flush().unwrap();

    reading.join().unwrap();
}

#[test]
fn a_clock_that_steps_back_within_a_minute_still_gives_an_ordered_record() {
    let dir = TempDir::new().unwrap();
    let mut store = store(&dir);
    for at in [T0 + 30 * SECOND, T0 + 35 * SECOND, T0 + 20 * SECOND] {
        store.record(&mut snapshot(at)).unwrap();
    }
    store.flush().unwrap();

    let reader = reader(&dir);
    let stats = reader.stats().unwrap();
    assert_eq!(stats.full.oldest_ms, Some(T0 + 20 * SECOND));
    assert_eq!(stats.full.newest_ms, Some(T0 + 35 * SECOND));
    let point = reader.at(T0 + 32 * SECOND).unwrap().unwrap();
    assert_eq!(point.snapshot.unwrap().taken_at_ms, T0 + 30 * SECOND);
    let rollup = reader.at(T0 + 24 * HOUR + 36 * SECOND);
    assert!(rollup.unwrap().is_none(), "nothing is that recent");
}

#[test]
fn a_history_directory_that_is_a_symbolic_link_is_refused() {
    let dir = TempDir::new().unwrap();
    let elsewhere = dir.path().join("elsewhere");
    fs::create_dir(&elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, dir.path().join("history")).unwrap();

    let error = Store::open(config(&dir)).err().unwrap();

    assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    assert!(error.to_string().contains("symbolic link"), "{error}");
    assert_eq!(fs::read_dir(&elsewhere).unwrap().count(), 0);
}

#[test]
fn a_tier_directory_that_is_a_symbolic_link_is_refused() {
    let dir = TempDir::new().unwrap();
    let history = dir.path().join("history");
    fs::create_dir(&history).unwrap();
    let elsewhere = dir.path().join("elsewhere");
    fs::create_dir(&elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, history.join("full")).unwrap();

    let error = Store::open(config(&dir)).err().unwrap();

    assert!(error.to_string().contains("not a directory"), "{error}");
    assert_eq!(fs::read_dir(&elsewhere).unwrap().count(), 0);
}

#[test]
fn missing_directories_on_the_way_are_made_for_the_owner_only() {
    let dir = TempDir::new().unwrap();

    let _store = Store::open(Config::new(dir.path().join("a/b/history"))).unwrap();

    for made in ["a", "a/b", "a/b/history"] {
        assert_eq!(mode(&dir.path().join(made)), 0o700, "{made}");
    }
}

#[test]
fn a_link_to_nowhere_on_the_way_is_not_made_into_a_directory() {
    let dir = TempDir::new().unwrap();
    let elsewhere = dir.path().join("elsewhere");
    std::os::unix::fs::symlink(&elsewhere, dir.path().join("a")).unwrap();

    let result = Store::open(Config::new(dir.path().join("a/history")));

    assert!(result.is_err());
    assert!(!elsewhere.exists());
}

#[test]
fn a_summary_holds_what_is_there_and_little_of_what_has_gone() {
    let mut summary = rollup::Summary::default();
    for sample in 0..12u32 {
        let mut snapshot = snapshot(T0 + u64::from(sample) * 5 * SECOND);
        // Thousands that are new in every snapshot, each with a long
        // command line, and one of each kind that is there throughout.
        snapshot.processes = (0..3000u32)
            .map(|n| {
                let mut process = process(1_000_000 + sample * 3000 + n, Some(0.01), 4096);
                process.cmdline = vec!["x".repeat(4000)];
                process
            })
            .collect();
        snapshot.processes.push(process(7, Some(0.9), 1 << 30));
        snapshot.cgroups = (0..3000)
            .map(|n| cgroup(&format!("/gone-{sample}-{n}"), Some(0.01), Some(4096)))
            .collect();
        snapshot
            .cgroups
            .push(cgroup("/steady", Some(0.8), Some(1 << 30)));
        summary.add(&snapshot);

        let (processes, cgroups) = summary.held();
        let most = 3001 + 2 * rollup::DEPARTED_KEPT;
        assert!(processes <= most, "{processes} processes");
        assert!(cgroups <= most, "{cgroups} cgroups");
    }

    let rollup = summary.finish().unwrap();
    let steady = rollup.processes.iter().find(|p| p.pid == 7).unwrap();
    assert_eq!(steady.samples, 12);
    assert_eq!(steady.cmdline, ["proc7", "--flag"]);
    assert!(rollup.cgroups.iter().any(|c| c.path == "/steady"));
}

/// Counts a window's processes with nothing forgotten, to compare a rollup
/// with.
#[derive(Default)]
struct CountedInFull {
    /// By pid: samples, sum and number of CPU readings, largest memory.
    processes: std::collections::HashMap<u32, (u32, f64, u32, u64)>,
}

impl CountedInFull {
    fn add(&mut self, snapshot: &Snapshot) {
        for process in &snapshot.processes {
            let seen = self.processes.entry(process.pid).or_default();
            seen.0 += 1;
            if let Some(cpu) = process.cpu {
                seen.1 += cpu;
                seen.2 += 1;
            }
            seen.3 = seen.3.max(process.rss);
        }
    }

    /// By pid: samples, mean CPU and largest memory of the ten that lead
    /// by CPU and the ten that lead by memory.
    fn leading(&self) -> std::collections::BTreeMap<u32, (u32, f64, u64)> {
        let mut rows: Vec<(u32, u32, f64, u64)> = self
            .processes
            .iter()
            .map(|(pid, (samples, sum, readings, rss))| {
                let mean = if *readings == 0 {
                    0.0
                } else {
                    sum / f64::from(*readings)
                };
                (*pid, *samples, tm_schema::round_ratio(mean), *rss)
            })
            .collect();
        let mut leading = std::collections::BTreeMap::new();
        rows.sort_by(|a, b| b.2.total_cmp(&a.2).then(b.3.cmp(&a.3)).then(a.0.cmp(&b.0)));
        leading.extend(
            rows.iter()
                .take(10)
                .map(|row| (row.0, (row.1, row.2, row.3))),
        );
        rows.sort_by(|a, b| b.3.cmp(&a.3).then(a.0.cmp(&b.0)));
        leading.extend(
            rows.iter()
                .take(10)
                .map(|row| (row.0, (row.1, row.2, row.3))),
        );
        leading
    }
}

#[test]
fn a_rollup_of_a_crowded_minute_is_what_counting_everything_gives() {
    let mut summary = rollup::Summary::default();
    let mut counted = CountedInFull::default();
    // By path: sum and number of CPU readings, largest memory.
    let mut cgroups_counted: std::collections::HashMap<String, (f64, u32, u64)> =
        std::collections::HashMap::new();
    let samples = 30u32;
    for sample in 0..samples {
        let mut snapshot = snapshot(T0 + u64::from(sample) * 2 * SECOND);
        let mut processes = Vec::new();
        // A crowd that idles all minute, each a different size.
        processes.extend((1000..6000u32).map(|pid| process(pid, Some(0.0), u64::from(pid) << 12)));
        // Ten at a steady few percent.
        processes.extend((10..20u32).map(|pid| process(pid, Some(0.05 + f64::from(pid) / 1e4), 1)));
        // Fifteen that idle until the last two samples, then work hard.
        let late = if sample >= samples - 2 { 0.6 } else { 0.0 };
        processes.extend((30..45u32).map(|pid| process(pid, Some(late), 1)));
        // One that works hard for the first third and then exits.
        if sample < 10 {
            processes.push(process(50, Some(0.5), 1));
        }
        // Hundreds that are there for one sample only, one of them busy.
        processes.extend((0..300u32).map(|n| {
            let cpu = if n == 0 {
                0.2 + f64::from(sample) / 1e3
            } else {
                0.01
            };
            process(100_000 + sample * 300 + n, Some(cpu), 2)
        }));
        snapshot.processes = processes;

        let mut cgroups: Vec<Cgroup> = (0..5000)
            .map(|n| cgroup(&format!("/idle-{n}"), Some(0.0), Some(n)))
            .collect();
        cgroups.extend((0..10).map(|n| cgroup(&format!("/steady-{n}"), Some(0.2), Some(1))));
        cgroups.extend((0..15).map(|n| cgroup(&format!("/late-{n}"), Some(late), Some(1))));
        // A hundred that are there for one sample only: one of them busy,
        // one of them large.
        cgroups.extend((0..100u32).map(|n| {
            let cpu = if n == 0 {
                0.5 + f64::from(sample) / 1e3
            } else {
                0.01
            };
            let memory = if n == 1 {
                1_000_000 + u64::from(sample)
            } else {
                2
            };
            cgroup(&format!("/brief-{sample}-{n}"), Some(cpu), Some(memory))
        }));
        snapshot.cgroups = cgroups;

        summary.add(&snapshot);
        counted.add(&snapshot);
        for cgroup in &snapshot.cgroups {
            let seen = cgroups_counted.entry(cgroup.path.clone()).or_default();
            seen.0 += cgroup.cpu.unwrap();
            seen.1 += 1;
            seen.2 = seen.2.max(cgroup.memory_current.unwrap());
        }
    }
    let mut rows: Vec<(String, f64, u64)> = cgroups_counted
        .into_iter()
        .map(|(path, (sum, readings, memory))| {
            let mean = tm_schema::round_ratio(sum / f64::from(readings));
            (path, mean, memory)
        })
        .collect();
    let mut cgroups_leading = std::collections::BTreeMap::new();
    rows.sort_by(|a, b| b.1.total_cmp(&a.1).then(b.2.cmp(&a.2)).then(a.0.cmp(&b.0)));
    cgroups_leading.extend(
        rows.iter()
            .take(10)
            .cloned()
            .map(|row| (row.0, (row.1, row.2))),
    );
    rows.sort_by(|a, b| b.2.cmp(&a.2).then(a.0.cmp(&b.0)));
    cgroups_leading.extend(
        rows.iter()
            .take(10)
            .cloned()
            .map(|row| (row.0, (row.1, row.2))),
    );

    let rollup = summary.finish().unwrap();

    let listed: std::collections::BTreeMap<u32, (u32, f64, u64)> = rollup
        .processes
        .iter()
        .map(|p| (p.pid, (p.samples, p.cpu_avg, p.rss_max)))
        .collect();
    assert_eq!(listed, counted.leading());
    // The one that left early leads, with what it was last seen with.
    assert_eq!(rollup.processes[0].pid, 50);
    assert_eq!(rollup.processes[0].samples, 10);
    assert_eq!(rollup.processes[0].cmdline, ["proc50", "--flag"]);
    // The same for cgroups, most of which had gone by the end.
    let listed: std::collections::BTreeMap<String, (f64, u64)> = rollup
        .cgroups
        .iter()
        .map(|c| (c.path.clone(), (c.cpu_avg, c.memory_max)))
        .collect();
    assert_eq!(listed, cgroups_leading);
    assert!(listed.keys().any(|path| path.starts_with("/brief-")));
    // Both lists busiest first.
    assert!(
        rollup
            .cgroups
            .windows(2)
            .all(|pair| pair[0].cpu_avg >= pair[1].cpu_avg)
    );
    assert!(
        rollup
            .processes
            .windows(2)
            .all(|pair| pair[0].cpu_avg >= pair[1].cpu_avg)
    );
}

#[test]
fn a_process_that_left_before_it_came_to_lead_keeps_its_command_line() {
    let mut summary = rollup::Summary::default();
    for sample in 0..60u32 {
        let mut snapshot = snapshot(T0 + u64::from(sample) * SECOND);
        // Forty-five that work flat out for a third of the minute and idle
        // for the rest of it, and one at half that which then exits. While
        // it was there it ranked behind all of them.
        let busy = if sample < 20 { 1.0 } else { 0.0 };
        snapshot.processes = (100..145u32)
            .map(|pid| process(pid, Some(busy), 1))
            .collect();
        if sample < 20 {
            snapshot.processes.push(process(7, Some(0.5), 1));
        }
        summary.add(&snapshot);
    }

    let rollup = summary.finish().unwrap();

    let first = &rollup.processes[0];
    assert_eq!((first.pid, first.samples, first.cpu_avg), (7, 20, 0.5));
    assert_eq!(first.cmdline, ["proc7", "--flag"]);
    assert_eq!(first.cgroup.as_deref(), Some("/a"));
}

#[test]
fn files_planted_as_links_inside_the_directory_are_not_followed() {
    let dir = TempDir::new().unwrap();
    let history = dir.path().join("history");
    fs::create_dir(&history).unwrap();
    let target = dir.path().join("target");
    fs::write(&target, b"precious").unwrap();
    std::os::unix::fs::symlink(&target, history.join("lock")).unwrap();

    assert!(Store::open(config(&dir)).is_err());
    assert_eq!(fs::read(&target).unwrap(), b"precious");
}

#[test]
fn a_write_that_fails_is_an_error_and_the_minute_is_dropped() {
    let dir = TempDir::new().unwrap();
    let mut store = store(&dir);
    record_minute(&mut store, T0);
    // The directory can no longer be written to. (As root this would not
    // stop anything, so the check below is skipped there.)
    let full = dir.path().join("history/full");
    fs::set_permissions(&full, fs::Permissions::from_mode(0o500)).unwrap();
    let blocked = fs::File::create(full.join("probe")).is_err();

    let result = store.flush();

    fs::set_permissions(&full, fs::Permissions::from_mode(0o700)).unwrap();
    if blocked {
        assert!(result.is_err());
        // The snapshots are gone, not kept for another try: a recorder
        // that cannot write must not hoard them.
        store.flush().unwrap();
        assert_eq!(reader(&dir).stats().unwrap().full.records, 0);
    }
}

#[test]
fn a_sqlite_history_is_refused_and_not_ignored() {
    // The database, or what an unclean stop or a half-done delete leaves
    // of one: its log, which holds the newest pages, and the log's index.
    for left in [
        &["history.sqlite"][..],
        &["history.sqlite-wal", "history.sqlite-shm"],
        &["history.sqlite-wal"],
        &["history.sqlite-shm"],
    ] {
        let dir = TempDir::new().unwrap();
        let history = dir.path().join("history");
        fs::create_dir(&history).unwrap();
        for name in left {
            fs::write(history.join(name), b"SQLite format 3\0").unwrap();
        }

        let reading = Reader::open(&history).err().unwrap();
        let writing = Store::open(config(&dir)).err().unwrap();

        for error in [&reading, &writing] {
            assert_eq!(error.kind(), io::ErrorKind::Unsupported, "{left:?}");
            let said = error.to_string();
            assert!(said.contains("SQLite"), "{said}");
            assert!(said.contains("delete"), "{said}");
            // It names the one found, and all three to look for.
            assert!(
                said.contains(&format!("/{} has the name", left[0])),
                "{said}"
            );
            for name in [
                "history.sqlite,",
                "history.sqlite-wal,",
                "history.sqlite-shm",
            ] {
                assert!(said.contains(name), "{said}");
            }
            // The index of the log holds no records, and is not said to.
            let index = left[0].ends_with("-shm");
            assert_eq!(said.contains("may hold command lines"), !index, "{said}");
            // It is this user's own file, in this user's own directory.
            assert!(!said.contains("another user"), "{said}");
            assert!(said.contains("is yours to delete"), "{said}");
        }
        assert!(is_refusal(&writing), "{left:?}");
        // Nothing was started beside it, not even the lock.
        assert!(!history.join("full").exists(), "{left:?}");
        assert!(!history.join("lock").exists(), "{left:?}");
    }
}

#[test]
fn a_history_that_is_a_file_is_refused_by_name_and_left_as_it_was() {
    use std::os::unix::fs::PermissionsExt;
    let dir = TempDir::new().unwrap();
    let history = dir.path().join("history");
    fs::write(&history, b"mine").unwrap();
    fs::set_permissions(&history, fs::Permissions::from_mode(0o644)).unwrap();

    let error = Store::open(config(&dir)).err().unwrap();

    assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    let said = error.to_string();
    assert!(said.contains("is not a directory"), "{said}");
    assert!(said.contains(&history.display().to_string()), "{said}");
    let mode = fs::metadata(&history).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o644);
    assert!(is_refusal(&error));
}

#[test]
fn what_is_refused_on_purpose_is_told_from_what_the_system_raised() {
    // A link where the history should be, and a lock held by another
    // recorder, are refusals.
    let dir = TempDir::new().unwrap();
    let elsewhere = dir.path().join("elsewhere");
    fs::create_dir(&elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, dir.path().join("history")).unwrap();
    assert!(is_refusal(&Store::open(config(&dir)).err().unwrap()));

    let dir = TempDir::new().unwrap();
    let _first = Store::open(config(&dir)).unwrap();
    let busy = Store::open(config(&dir)).err().unwrap();
    assert_eq!(busy.kind(), io::ErrorKind::WouldBlock);
    assert!(is_refusal(&busy));

    // A lock file that is a link is refused, not followed.
    let dir = TempDir::new().unwrap();
    let history = dir.path().join("history");
    fs::create_dir(&history).unwrap();
    std::os::unix::fs::symlink(dir.path().join("target"), history.join("lock")).unwrap();
    let linked = Store::open(config(&dir)).err().unwrap();
    assert!(is_refusal(&linked), "{linked}");
    assert!(
        linked.to_string().contains("is a symbolic link"),
        "{linked}"
    );
    assert!(!dir.path().join("target").exists());

    // What the system raised is not, even a permission denied.
    assert!(!is_refusal(&io::Error::from_raw_os_error(13)));
    assert!(!is_refusal(&refusal(io::Error::from_raw_os_error(13))));
    assert!(is_refusal(&refusal(io::Error::new(
        io::ErrorKind::PermissionDenied,
        "belongs to another user"
    ))));
}

#[test]
fn a_store_says_when_it_has_written_and_whether_its_lock_is_still_its_own() {
    let dir = TempDir::new().unwrap();
    let mut store = store_writing_every(&dir, 10);
    assert_eq!(store.written(), 0);

    // Held, not written, until the stretch ends.
    store.record(&mut snapshot(T0)).unwrap();
    store.record(&mut snapshot(T0 + 5 * SECOND)).unwrap();
    assert_eq!(store.written(), 0);
    store.record(&mut snapshot(T0 + 10 * SECOND)).unwrap();
    assert_eq!(store.written(), 1);
    store.flush().unwrap();
    assert_eq!(store.written(), 2);
    // A flush with nothing in it writes nothing.
    store.flush().unwrap();
    assert_eq!(store.written(), 2);

    let lock = dir.path().join("history/lock");
    assert!(store.holds_lock().unwrap());
    fs::remove_file(&lock).unwrap();
    assert!(!store.holds_lock().unwrap());
    // Another file by its name is not the lock held.
    fs::write(&lock, b"").unwrap();
    assert!(!store.holds_lock().unwrap());
}

#[test]
fn a_link_by_the_name_of_a_sqlite_history_is_not_followed() {
    // A link to a file, a link to nothing and a directory, by each of the
    // names: none is called a history that holds command lines, and none
    // is ignored.
    for name in ["history.sqlite", "history.sqlite-wal", "history.sqlite-shm"] {
        for (kind, said_to_be) in [
            ("link", "is a symbolic link"),
            ("dangling", "is a symbolic link"),
            ("directory", "is a directory"),
        ] {
            let dir = TempDir::new().unwrap();
            let history = dir.path().join("history");
            fs::create_dir(&history).unwrap();
            let target = dir.path().join("target");
            fs::write(&target, b"SQLite format 3\0").unwrap();
            let at = history.join(name);
            match kind {
                "link" => std::os::unix::fs::symlink(&target, &at).unwrap(),
                "dangling" => std::os::unix::fs::symlink("nowhere", &at).unwrap(),
                _ => fs::create_dir(&at).unwrap(),
            }

            let reading = Reader::open(&history).err().unwrap();
            let writing = Store::open(config(&dir)).err().unwrap();

            for error in [reading, writing] {
                assert_eq!(error.kind(), io::ErrorKind::Unsupported, "{name} {kind}");
                let said = error.to_string();
                assert!(said.contains(said_to_be), "{said}");
                assert!(said.contains("it is yours to remove"), "{said}");
                assert!(!said.contains("command lines"), "{said}");
                assert!(!said.contains("target"), "{said}");
            }
            assert!(!history.join("full").exists(), "{name} {kind}");
        }
    }
}

#[test]
fn a_reader_says_no_history_where_there_is_none_and_passes_on_what_it_cannot_tell() {
    let dir = TempDir::new().unwrap();
    // Not there; there and empty; a file where the directory would be.
    let missing = dir.path().join("missing");
    let empty = dir.path().join("empty");
    fs::create_dir(&empty).unwrap();
    let file = dir.path().join("file");
    fs::write(&file, b"").unwrap();
    for path in [&missing, &empty, &file] {
        let error = Reader::open(path).err().unwrap();
        assert_eq!(error.kind(), io::ErrorKind::NotFound, "{error}");
        assert!(error.to_string().contains("no history in"), "{error}");
    }

    // A path that cannot be looked into is not "no history": the error
    // is passed on, and names the directory, not a file nobody had.
    let around = dir.path().join("around");
    std::os::unix::fs::symlink("around", &around).unwrap();
    let error = Reader::open(&around.join("history")).err().unwrap();
    assert_ne!(error.kind(), io::ErrorKind::NotFound, "{error}");
    assert_ne!(error.kind(), io::ErrorKind::Unsupported, "{error}");
    let said = error.to_string();
    assert!(said.contains("cannot look for history in"), "{said}");
    assert!(!said.contains("sqlite"), "{said}");
}

#[test]
fn history_is_not_kept_below_a_directory_anyone_can_rearrange() {
    let dir = TempDir::new().unwrap();
    let open = dir.path().join("open");
    fs::create_dir(&open).unwrap();
    // Everybody may write, and no sticky bit: anyone could swap what
    // is inside for a link.
    fs::set_permissions(&open, fs::Permissions::from_mode(0o777)).unwrap();
    let config = Config::new(open.join("state/history"));

    let error = Store::open(config).err().unwrap();

    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    assert!(error.to_string().contains("any user"), "{error}");
    assert_eq!(fs::read_dir(&open).unwrap().count(), 0, "nothing was made");

    // With the sticky bit, as on /tmp, what we make there is ours.
    fs::set_permissions(&open, fs::Permissions::from_mode(0o1777)).unwrap();
    let config = Config::new(open.join("state/history"));
    Store::open(config).unwrap();
    assert_eq!(mode(&open.join("state/history")), 0o700);
}

#[test]
fn a_roomy_size_cap_drops_nothing() {
    let dir = TempDir::new().unwrap();
    let mut store = store(&dir);
    for hour in 0..3 {
        let mut first = snapshot(T0 + hour * HOUR);
        first.events = vec![oom_kill(T0 + hour * HOUR); 5];
        store.record(&mut first).unwrap();
        record_minute(&mut store, T0 + hour * HOUR);
    }
    store.flush().unwrap();

    let stats = reader(&dir).stats().unwrap();
    assert_eq!(stats.full.records, 3);
    assert_eq!(stats.events.records, 3);
    assert_eq!(store.removed_for_size(), Removed::default());
}

#[test]
fn only_one_store_may_write_to_a_directory() {
    let dir = TempDir::new().unwrap();
    let first = store(&dir);

    let error = Store::open(config(&dir)).err().unwrap();
    assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
    assert!(error.to_string().contains("another recorder"));

    drop(first);
    Store::open(config(&dir)).unwrap();
}

#[test]
fn history_is_readable_by_its_owner_only() {
    let dir = TempDir::new().unwrap();
    let history = dir.path().join("history");
    // A directory that already exists with a wider mode is narrowed.
    fs::create_dir(&history).unwrap();
    fs::set_permissions(&history, fs::Permissions::from_mode(0o755)).unwrap();
    let mut store = store(&dir);
    record_minute(&mut store, T0);
    store.flush().unwrap();

    assert_eq!(mode(&history), 0o700);
    let mut pending = vec![history.clone()];
    let mut files = 0;
    while let Some(path) = pending.pop() {
        for entry in fs::read_dir(path).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                assert_eq!(mode(&path), 0o700, "{}", path.display());
                pending.push(path);
            } else {
                files += 1;
                assert_eq!(mode(&path), 0o600, "{}", path.display());
            }
        }
    }
    assert!(files >= 2, "the lock and at least one data file");
}

#[test]
fn a_stuck_clock_cannot_grow_the_buffer_without_bound() {
    let dir = TempDir::new().unwrap();
    let mut store = store(&dir);

    for _ in 0..=MAX_PENDING {
        store.record(&mut snapshot(T0)).unwrap();
    }

    assert_eq!(reader(&dir).stats().unwrap().full.records, 1);
}

#[test]
fn a_damaged_record_is_an_error_not_a_panic() {
    let dir = TempDir::new().unwrap();
    drop(store(&dir));
    let history = dir.path().join("history");
    let mut backend = open_backend(&history, true).unwrap();
    backend
        .append(Tier::Full, T0, T0, b"this is not a compressed record")
        .unwrap();
    drop(backend);

    let error = reader(&dir).at(T0 + SECOND).unwrap_err();

    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
}

#[test]
fn a_directory_without_history_cannot_be_read() {
    let dir = TempDir::new().unwrap();

    let error = Reader::open(dir.path()).err().unwrap();

    assert_eq!(error.kind(), io::ErrorKind::NotFound);
    assert!(Reader::open(&dir.path().join("missing")).is_err());
}

// ---- rollups

#[test]
fn nothing_summarizes_to_nothing() {
    assert_eq!(summarize(&[]), None);
}

#[test]
fn a_rollup_covers_its_window_and_summarizes_the_host() {
    let mut snapshots = vec![
        snapshot(T0 + 5000),
        snapshot(T0 + 10_000),
        snapshot(T0 + 15_000),
    ];
    for (snapshot, (usage, available, swap_free)) in snapshots.iter_mut().zip([
        (0.2, 4u64 << 30, 2u64 << 30),
        (0.4, 2 << 30, 1 << 30),
        (0.9, 3 << 30, 2 << 30),
    ]) {
        snapshot.cpu.usage = usage;
        snapshot.memory.available = available;
        snapshot.memory.swap_free = swap_free;
    }

    let rollup = summarize(&snapshots).unwrap();

    assert_eq!(rollup.schema_version, SCHEMA_VERSION);
    assert_eq!(
        (rollup.start_ms, rollup.end_ms, rollup.samples),
        (T0, T0 + 15_000, 3)
    );
    assert_eq!(
        rollup.cpu_usage,
        Stat {
            min: 0.2,
            avg: 0.5,
            max: 0.9
        }
    );
    assert_eq!(
        rollup.load1,
        Stat {
            min: 1.0,
            avg: 1.0,
            max: 1.0
        }
    );
    assert_eq!(
        rollup.memory_available,
        ByteStat {
            min: 2 << 30,
            avg: 3 << 30,
            max: 4 << 30
        }
    );
    assert_eq!(rollup.swap_used.max, 1 << 30);
    assert_eq!(rollup.swap_used.min, 0);
    assert_eq!(rollup.pressure, RollupPressure::default());
}

#[test]
fn a_rollup_takes_the_headline_pressure_of_each_resource() {
    let line = |avg10| PsiLine {
        avg10,
        avg60: 0.0,
        avg300: 0.0,
        total_us: 0,
    };
    let mut snapshots = vec![snapshot(T0), snapshot(T0 + 5000)];
    for (snapshot, stalled) in snapshots.iter_mut().zip([0.1, 0.3]) {
        snapshot.pressure = Some(Pressure {
            cpu: Some(PsiResource {
                some: Some(line(stalled)),
                full: Some(line(0.9)),
            }),
            memory: None,
            io: None,
            // Interrupts only report `full`.
            irq: Some(PsiResource {
                some: None,
                full: Some(line(stalled / 10.0)),
            }),
        });
    }

    let pressure = summarize(&snapshots).unwrap().pressure;

    assert_eq!(
        pressure.cpu,
        Some(Stat {
            min: 0.1,
            avg: 0.2,
            max: 0.3
        })
    );
    assert_eq!(
        pressure.irq,
        Some(Stat {
            min: 0.01,
            avg: 0.02,
            max: 0.03
        })
    );
    assert_eq!((pressure.memory, pressure.io), (None, None));
}

#[test]
fn a_rollup_tracks_each_process_across_the_window() {
    let mut snapshots = vec![snapshot(T0), snapshot(T0 + 5000), snapshot(T0 + 10_000)];
    snapshots[0].processes = vec![process(7, None, 10)];
    snapshots[1].processes = vec![process(7, Some(0.5), 30)];
    snapshots[2].processes = vec![process(7, Some(1.5), 20)];
    snapshots[2].processes[0].name = "renamed".into();
    // The same pid, started later: a different process.
    let mut reused = process(7, Some(0.1), 5);
    reused.start_ticks = 9000;
    snapshots[2].processes.push(reused);

    let processes = summarize(&snapshots).unwrap().processes;

    assert_eq!(processes.len(), 2);
    let first = &processes[0];
    assert_eq!((first.pid, first.start_ticks, first.samples), (7, 5000, 3));
    assert_eq!(
        (first.cpu_avg, first.cpu_max, first.rss_max),
        (1.0, 1.5, 30)
    );
    assert_eq!(first.name, "renamed");
    assert_eq!(first.cgroup.as_deref(), Some("/a"));
    assert_eq!((processes[1].start_ticks, processes[1].samples), (9000, 1));
}

#[test]
fn a_rollup_keeps_the_busiest_and_the_largest_processes() {
    let mut snapshot = snapshot(T0);
    snapshot.processes = (1..=30)
        .map(|pid| process(pid, Some(f64::from(pid) / 100.0), u64::from(pid) * 1000))
        .collect();
    // Idle, but holding far more memory than anything else.
    snapshot.processes.push(process(99, Some(0.0), 1 << 40));

    let processes = summarize(&[snapshot]).unwrap().processes;

    let pids: Vec<u32> = processes.iter().map(|process| process.pid).collect();
    assert_eq!(
        pids[..rollup::TOP],
        [30, 29, 28, 27, 26, 25, 24, 23, 22, 21]
    );
    assert!(pids.contains(&99));
    assert!(!pids.contains(&1));
    assert!(pids.len() <= 2 * rollup::TOP);
}

#[test]
fn a_rollup_ranks_cgroups_and_leaves_out_the_root() {
    let mut snapshots = vec![snapshot(T0), snapshot(T0 + 5000)];
    snapshots[0].cgroups = vec![
        cgroup("/", Some(3.0), None),
        cgroup("/busy", Some(1.0), Some(100)),
        cgroup("/big", None, Some(1 << 30)),
    ];
    snapshots[1].cgroups = vec![
        cgroup("/", Some(3.0), None),
        cgroup("/busy", Some(2.0), Some(300)),
        cgroup("/big", Some(0.0), None),
    ];

    let cgroups = summarize(&snapshots).unwrap().cgroups;

    assert_eq!(
        cgroups,
        [
            RollupCgroup {
                path: "/busy".into(),
                cpu_avg: 1.5,
                cpu_max: 2.0,
                memory_max: 300
            },
            RollupCgroup {
                path: "/big".into(),
                cpu_avg: 0.0,
                cpu_max: 0.0,
                memory_max: 1 << 30
            },
        ]
    );
}

#[test]
fn a_stored_rollup_reads_back_unchanged() {
    let mut snapshots = vec![snapshot(T0), snapshot(T0 + 5000)];
    snapshots[1].cpu.usage = 0.3333;
    let rollup = summarize(&snapshots).unwrap();

    let stored = codec::encode(std::slice::from_ref(&rollup)).unwrap();

    assert_eq!(codec::decode::<Rollup>(&stored).unwrap(), [rollup]);
}

#[test]
fn a_snapshot_the_sampler_could_not_have_made_is_refused_and_nothing_of_it_kept() {
    let dir = TempDir::new().unwrap();
    let mut store = store(&dir);
    let mut without_proc = snapshot(T0 + SECOND);
    without_proc.capabilities.collectors.clear();
    let mut too_many = snapshot(T0 + SECOND);
    too_many
        .capabilities
        .collectors
        .extend(
            (0..tm_schema::limits::MAX_COLLECTORS).map(|n| tm_schema::CollectorStatus {
                name: format!("c{n}"),
                available: true,
                reason: None,
            }),
        );

    for (mut refused, said) in [
        (without_proc, "without a `proc` collector"),
        (too_many, "65 collectors"),
    ] {
        let error = store.record(&mut refused).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(error.to_string().contains(said), "{error}");
    }
    store.flush().unwrap();

    // Neither kept nor summarized.
    let stats = reader(&dir).stats().unwrap();
    assert_eq!(
        (stats.full.records, stats.rollup.records),
        (0, 0),
        "{stats:?}"
    );
    // As many as a reader accepts are fine.
    let mut most = snapshot(T0 + 2 * SECOND);
    most.capabilities
        .collectors
        .extend(
            (1..tm_schema::limits::MAX_COLLECTORS).map(|n| tm_schema::CollectorStatus {
                name: format!("c{n}"),
                available: true,
                reason: None,
            }),
        );
    store.record(&mut most).unwrap();
}

#[test]
fn the_reason_repeated_when_a_snapshot_is_cut_is_bounded() {
    let mut snapshot = snapshot(T0);
    snapshot.capabilities.collectors[0].reason = Some("é".repeat(10_000));

    let text = Text::take(&mut snapshot);
    let reason = snapshot.capabilities.collectors[0].reason.clone().unwrap();
    let repeated = reason.split_once("before that, ").unwrap().1;
    assert_eq!(repeated.chars().count(), EARLIER_REASON_AT_MOST_CHARS + 1);
    assert!(repeated.ends_with('\u{2026}'));

    // And put back as it was.
    text.put_back(&mut snapshot);
    assert_eq!(
        snapshot.capabilities.collectors[0].reason,
        Some("é".repeat(10_000))
    );
}

#[test]
fn text_taken_out_of_a_snapshot_is_put_back_as_it_was() {
    let mut snapshot = snapshot(T0);
    // A kernel thread: no command line, and none made up for it.
    let mut kernel_thread = process(2, None, 0);
    kernel_thread.cmdline.clear();
    kernel_thread.cgroup = None;
    snapshot.processes.push(kernel_thread);
    assert!(snapshot.processes.iter().any(|p| p.cgroup.is_some()));
    let before = snapshot.clone();

    let text = Text::take(&mut snapshot);
    for process in &snapshot.processes {
        assert!(process.cgroup.is_none());
        assert!(process.cmdline.is_empty() || process.cmdline == ["\u{2026}"]);
    }
    assert_eq!(
        snapshot.processes.last().unwrap().cmdline,
        Vec::<String>::new()
    );
    assert_eq!(
        snapshot.capabilities.collectors[0].reason.as_deref(),
        Some(TEXT_LEFT_OUT)
    );

    text.put_back(&mut snapshot);
    assert_eq!(snapshot, before);

    // With a reason the proc collector gave already, long enough to be
    // cut where it is repeated, and another collector beside it.
    snapshot.capabilities.collectors[0].reason = Some("r".repeat(EARLIER_REASON_AT_MOST_CHARS * 2));
    snapshot
        .capabilities
        .collectors
        .push(tm_schema::CollectorStatus {
            name: "other".into(),
            available: false,
            reason: Some("its own".into()),
        });
    let before = snapshot.clone();
    let text = Text::take(&mut snapshot);
    assert_eq!(
        snapshot.capabilities.collectors[1],
        before.capabilities.collectors[1]
    );
    assert_ne!(
        snapshot.capabilities.collectors[0],
        before.capabilities.collectors[0]
    );
    text.put_back(&mut snapshot);
    assert_eq!(snapshot, before);
}

#[test]
fn a_record_of_events_larger_than_its_kind_allows_is_counted_as_damaged() {
    let dir = TempDir::new().unwrap();
    let mut store = store(&dir);
    let mut with_event = snapshot(T0);
    with_event.events.push(oom_kill(T0));
    store.record(&mut with_event).unwrap();
    store.flush().unwrap();
    drop(store);
    let events = dir.path().join("history/events");
    let path = fs::read_dir(&events)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let too_large = Tier::Events.max_payload_bytes() as u64 + 1;
    let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
    let mut header = Vec::new();
    header.extend_from_slice(b"TMS1");
    header.extend_from_slice(&(T0 + 1).to_le_bytes());
    header.extend_from_slice(&(T0 + 1).to_le_bytes());
    header.extend_from_slice(&(too_large as u32).to_le_bytes());
    file.write_all(&header).unwrap();
    let len = file.metadata().unwrap().len();
    file.set_len(len + too_large).unwrap();
    drop(file);

    let log = reader(&dir).events(0, T0 + HOUR).unwrap();

    assert_eq!(log.events.len(), 1);
    assert_eq!(log.damaged_records, 1);
}

#[test]
fn a_lock_that_is_not_a_regular_file_is_refused_without_waiting() {
    for make in ["fifo", "dir"] {
        let dir = TempDir::new().unwrap();
        let history = dir.path().join("history");
        fs::create_dir(&history).unwrap();
        let lock = history.join("lock");
        match make {
            "fifo" => rustix::fs::mknodat(
                rustix::fs::CWD,
                &lock,
                rustix::fs::FileType::Fifo,
                rustix::fs::Mode::from_raw_mode(0o600),
                0,
            )
            .unwrap(),
            _ => fs::create_dir(&lock).unwrap(),
        }

        // A FIFO would hold an open that waits until something reads it.
        let error = Store::open(config(&dir)).err().unwrap();

        assert!(is_refusal(&error), "{make}: {error}");
        assert!(
            error.to_string().contains("is not a regular file"),
            "{make}: {error}"
        );
    }
}

#[test]
fn a_stretch_with_nothing_kept_in_it_is_not_counted_as_written() {
    let dir = TempDir::new().unwrap();
    let mut store = store_writing_every(&dir, 10);
    let mut huge = bulky(T0 + SECOND, 0);
    huge.capabilities.collectors[1].reason = Some("x".repeat(MAX_CHUNK_BYTES as usize));
    store.record(&mut huge).unwrap();
    assert_eq!(store.snapshots_cut().not_kept, 1);

    // Its stretch ends with nothing to write.
    store.record(&mut snapshot(T0 + 11 * SECOND)).unwrap();
    assert_eq!(store.written(), 0);
    store.record(&mut snapshot(T0 + 21 * SECOND)).unwrap();
    assert_eq!(store.written(), 1);
}
