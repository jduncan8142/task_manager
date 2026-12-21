// SPDX-License-Identifier: GPL-3.0-or-later
//! What a running recorder keeps in memory for live readers: the newest
//! host samples and snapshots, in rings bounded by count and by size.
//!
//! History on disk answers questions about the past, from another process
//! (ADR 0005, item 4); these rings answer questions about now, and the
//! last few minutes of the host's own figures, from the recorder itself.
//! Each item is numbered in the order it came, so that a reader that
//! follows along can ask for what came after the last one it saw, and
//! can tell when it fell so far behind that some went before it read
//! them.

use std::collections::VecDeque;
use std::mem::size_of;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use tm_schema::{Cgroup, Event, EventKind, HostSample, Process, Snapshot};

/// Host samples kept: five minutes at the fast tier's default of a
/// second. One is about a kilobyte on a machine of sixteen CPUs.
pub const HOST_SAMPLES: usize = 300;
/// Snapshots kept: the newest, which is what a live reader asks for,
/// and two before it, so that a follower that is a little late misses
/// none. Not more: each costs what a snapshot does, about 400 KiB in
/// memory at 500 processes, where a minute of them (twelve) raised the
/// recorder's resident memory from 7.6 to 12.2 MiB in one run. The past
/// beyond these is history's to answer.
pub const SNAPSHOTS: usize = 3;
/// What the snapshots kept may take, as [`snapshot_bytes`] counts them.
/// A crowded machine keeps fewer than [`SNAPSHOTS`]; the newest is kept
/// whatever its size, so the bound is this or one snapshot, whichever is
/// more: about 45 MiB as counted for the largest the sampler makes at
/// its default limits (ADR 0006).
pub const SNAPSHOT_BYTES: usize = 8 << 20;
/// What the host samples kept may take, as [`host_sample_bytes`] counts
/// them: room for [`HOST_SAMPLES`] of a machine with about three
/// thousand CPUs.
pub const HOST_SAMPLE_BYTES: usize = 16 << 20;

/// The newest items of one kind, numbered from 1 in the order they came.
#[derive(Debug)]
pub struct Ring<T> {
    items: VecDeque<Kept<T>>,
    /// The number the next item gets.
    next: u64,
    bytes: usize,
    max_items: usize,
    max_bytes: usize,
}

#[derive(Debug)]
struct Kept<T> {
    number: u64,
    item: Arc<T>,
    bytes: usize,
}

/// What came after a number a reader gave.
#[derive(Debug)]
pub struct Since<T> {
    /// The items, oldest first, each with its number.
    pub items: Vec<(u64, Arc<T>)>,
    /// How many came after the number given that are no longer kept.
    pub missed: u64,
}

impl<T> Ring<T> {
    /// A ring of at most `max_items` items and `max_bytes` bytes. The
    /// newest item is kept even if it alone is larger.
    pub fn new(max_items: usize, max_bytes: usize) -> Self {
        Self {
            items: VecDeque::new(),
            next: 1,
            bytes: 0,
            max_items: max_items.max(1),
            max_bytes,
        }
    }

    /// Adds an item that takes `bytes`, letting the oldest go to make
    /// room, and returns its number and what went. What went is handed
    /// back for the caller to drop outside any lock: freeing the last
    /// reference to a large snapshot takes a while.
    pub fn push(&mut self, item: Arc<T>, bytes: usize) -> (u64, Vec<Arc<T>>) {
        let number = self.next;
        self.next += 1;
        self.items.push_back(Kept {
            number,
            item,
            bytes,
        });
        self.bytes += bytes;
        let mut gone = Vec::new();
        while self.items.len() > self.max_items
            || (self.bytes > self.max_bytes && self.items.len() > 1)
        {
            let oldest = self.items.pop_front().expect("more than one item");
            self.bytes -= oldest.bytes;
            gone.push(oldest.item);
        }
        (number, gone)
    }

    /// The newest item and its number.
    #[cfg(test)]
    pub fn latest(&self) -> Option<(u64, Arc<T>)> {
        self.items
            .back()
            .map(|kept| (kept.number, Arc::clone(&kept.item)))
    }

    /// The number of the newest item, or 0 before the first.
    pub fn newest(&self) -> u64 {
        self.next - 1
    }

    /// The items kept that came after `number`, and how many after it are
    /// no longer kept. `0` asks for everything kept.
    pub fn since(&self, number: u64) -> Since<T> {
        let oldest = self.items.front().map_or(self.next, |kept| kept.number);
        let missed = oldest.saturating_sub(number.saturating_add(1));
        let items = self
            .items
            .iter()
            .filter(|kept| kept.number > number)
            .map(|kept| (kept.number, Arc::clone(&kept.item)))
            .collect();
        Since { items, missed }
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.items.len()
    }

    /// What the items kept take, as counted when they were added.
    #[cfg(test)]
    pub fn bytes(&self) -> usize {
        self.bytes
    }
}

/// The rings of a running recorder.
#[derive(Debug)]
pub struct Rings {
    pub host: Ring<HostSample>,
    pub snapshots: Ring<Snapshot>,
}

impl Default for Rings {
    fn default() -> Self {
        Self {
            host: Ring::new(HOST_SAMPLES, HOST_SAMPLE_BYTES),
            snapshots: Ring::new(SNAPSHOTS, SNAPSHOT_BYTES),
        }
    }
}

/// The longest [`Live::wait_after`] waits, whatever it is asked: a reader
/// that wants longer asks again.
pub const MAX_WAIT: Duration = Duration::from_secs(60);

/// The rings, shared between the thread that samples and those that
/// read, with a way for a reader to wait for what comes next.
///
/// The lock is never handed out: a reader gets the numbers and the shared
/// items, so nothing it does with them afterwards (writing to a client
/// that does not read, say) can hold up the sampler.
#[derive(Debug, Default)]
pub struct Live {
    rings: Mutex<Rings>,
    added: Condvar,
}

impl Live {
    pub fn publish_host(&self, sample: HostSample) -> u64 {
        let bytes = host_sample_bytes(&sample);
        let (number, gone) = self.lock().host.push(Arc::new(sample), bytes);
        self.added.notify_all();
        drop(gone);
        number
    }

    pub fn publish_snapshot(&self, snapshot: Arc<Snapshot>) -> u64 {
        let bytes = snapshot_bytes(&snapshot);
        let (number, gone) = self.lock().snapshots.push(snapshot, bytes);
        self.added.notify_all();
        drop(gone);
        number
    }

    /// Reads the rings with `read`, which must be quick and do no I/O:
    /// the sampler waits on the lock while it runs.
    pub fn read<R>(&self, read: impl FnOnce(&Rings) -> R) -> R {
        read(&self.lock())
    }

    fn lock(&self) -> MutexGuard<'_, Rings> {
        // A reader that panicked while holding it left nothing half done:
        // every change to the rings is made whole before it lets go.
        self.rings
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Waits until a host sample newer than `host` or a snapshot newer
    /// than `snapshots` has been added, or `timeout` passes (at most
    /// [`MAX_WAIT`]), and returns what came after each number either way.
    pub fn wait_after(
        &self,
        host: u64,
        snapshots: u64,
        timeout: Duration,
    ) -> (Since<HostSample>, Since<Snapshot>) {
        let until = Instant::now() + timeout.min(MAX_WAIT);
        let mut rings = self.lock();
        while rings.host.newest() <= host && rings.snapshots.newest() <= snapshots {
            let Some(left) = until.checked_duration_since(Instant::now()) else {
                break;
            };
            rings = self
                .added
                .wait_timeout(rings, left)
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .0;
        }
        (rings.host.since(host), rings.snapshots.since(snapshots))
    }
}

/// About what a host sample takes in memory.
pub fn host_sample_bytes(sample: &HostSample) -> usize {
    size_of::<HostSample>() + sample.cpu.per_cpu.capacity() * size_of::<tm_schema::CpuCore>()
}

/// What one allocation is counted as costing beside its bytes: about what
/// an allocator adds and rounds up to.
const ALLOCATION_COST: usize = 16;

/// About what a snapshot takes in memory: its structures and the text
/// they own. An estimate, cheap to make: it walks the lists once and
/// reads lengths, and counts each string as its length rounded up to
/// sixteen bytes and sixteen more, about what an allocator makes of it.
pub fn snapshot_bytes(snapshot: &Snapshot) -> usize {
    let text = |text: &str| text.len().next_multiple_of(ALLOCATION_COST) + ALLOCATION_COST;
    let host = &snapshot.host;
    let mut bytes = size_of::<Snapshot>()
        + text(&host.hostname)
        + text(&host.kernel)
        + host.os.as_deref().map_or(0, text)
        + text(&host.arch)
        + snapshot.cpu.per_cpu.capacity() * size_of::<tm_schema::CpuCore>();
    for status in &snapshot.capabilities.collectors {
        bytes += size_of::<tm_schema::CollectorStatus>()
            + text(&status.name)
            + status.reason.as_deref().map_or(0, text);
    }
    bytes += snapshot.processes.capacity() * size_of::<Process>();
    for process in &snapshot.processes {
        bytes += text(&process.name)
            + process.cgroup.as_deref().map_or(0, text)
            + process.cmdline.capacity() * size_of::<String>()
            + process.cmdline.iter().map(|arg| text(arg)).sum::<usize>();
    }
    bytes += snapshot.cgroups.capacity() * size_of::<Cgroup>();
    for cgroup in &snapshot.cgroups {
        bytes += text(&cgroup.path);
    }
    bytes += snapshot.events.capacity() * size_of::<Event>();
    for event in &snapshot.events {
        bytes += match &event.kind {
            EventKind::OomKill { cgroup } => text(cgroup),
            EventKind::PressureHigh { cgroup, .. } => cgroup.as_deref().map_or(0, text),
            EventKind::Unknown => 0,
        };
    }
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    #[test]
    fn a_ring_keeps_the_newest_by_count() {
        let mut ring = Ring::new(3, usize::MAX);
        assert_eq!(ring.newest(), 0);
        assert!(ring.latest().is_none());
        for n in 1..=5u32 {
            assert_eq!(ring.push(Arc::new(n), 1).0, u64::from(n));
        }
        assert_eq!(ring.len(), 3);
        assert_eq!(ring.newest(), 5);
        assert_eq!(*ring.latest().unwrap().1, 5);
        let all = ring.since(0);
        let numbers: Vec<u64> = all.items.iter().map(|(n, _)| *n).collect();
        assert_eq!(numbers, [3, 4, 5]);
        // Two went before a reader that had seen none read them.
        assert_eq!(all.missed, 2);
    }

    #[test]
    fn a_reader_gets_what_came_after_what_it_saw_and_what_it_missed() {
        let mut ring = Ring::new(3, usize::MAX);
        for n in 1..=5u32 {
            ring.push(Arc::new(n), 1);
        }
        let caught_up = ring.since(4);
        assert_eq!(caught_up.missed, 0);
        assert_eq!(*caught_up.items[0].1, 5);
        assert_eq!(caught_up.items.len(), 1);
        assert!(ring.since(5).items.is_empty());
        assert_eq!(ring.since(5).missed, 0);
        // Saw 1; 2 has gone.
        let behind = ring.since(1);
        assert_eq!(behind.missed, 1);
        assert_eq!(behind.items.len(), 3);
        // A number from the future (another recorder's) is nothing missed.
        assert_eq!(ring.since(99).missed, 0);
        assert!(ring.since(99).items.is_empty());
        assert_eq!(ring.since(u64::MAX).missed, 0);
    }

    #[test]
    fn a_ring_keeps_within_its_bytes_and_always_the_newest() {
        let mut ring = Ring::new(100, 10);
        ring.push(Arc::new('a'), 4);
        ring.push(Arc::new('b'), 4);
        assert_eq!((ring.len(), ring.bytes()), (2, 8));
        ring.push(Arc::new('c'), 4);
        assert_eq!((ring.len(), ring.bytes()), (2, 8));
        assert_eq!(*ring.since(0).items[0].1, 'b');
        // Larger than the whole: kept alone, and what went is handed back.
        let (_, gone) = ring.push(Arc::new('d'), 50);
        assert_eq!(gone.iter().map(|c| **c).collect::<String>(), "bc");
        assert_eq!((ring.len(), ring.bytes()), (1, 50));
        assert_eq!(*ring.latest().unwrap().1, 'd');
        ring.push(Arc::new('e'), 1);
        assert_eq!((ring.len(), ring.bytes()), (1, 1));
    }

    #[test]
    fn a_ring_of_nothing_still_keeps_the_newest() {
        let mut ring = Ring::new(0, 0);
        ring.push(Arc::new(1), 5);
        assert_eq!(ring.len(), 1);
    }

    fn sample(at: u64) -> HostSample {
        HostSample {
            schema_version: 0,
            taken_at_ms: at,
            interval_ms: 1000,
            cpu: tm_schema::CpuStat {
                usage: 0.0,
                per_cpu: Vec::new(),
                load1: 0.0,
                load5: 0.0,
                load15: 0.0,
            },
            memory: tm_schema::MemStat {
                total: 1,
                available: 1,
                free: 1,
                buffers: 0,
                cached: 0,
                swap_total: 0,
                swap_free: 0,
            },
            pressure: None,
        }
    }

    #[test]
    fn a_reader_waits_for_what_comes_next() {
        let live = Arc::new(Live::default());
        live.publish_host(sample(1));
        // Nothing newer: the wait ends with the timeout, with nothing.
        let started = Instant::now();
        let (host, snapshots) = live.wait_after(1, 0, Duration::from_millis(50));
        assert!(host.items.is_empty() && snapshots.items.is_empty());
        assert!(started.elapsed() >= Duration::from_millis(50));
        // Something newer while it waits: the wait ends early, with it.
        let publisher = Arc::clone(&live);
        let handle = thread::spawn(move || {
            thread::sleep(Duration::from_millis(20));
            publisher.publish_host(sample(2));
        });
        let started = Instant::now();
        let (host, _) = live.wait_after(1, 0, Duration::from_secs(30));
        assert_eq!(host.items.len(), 1);
        assert_eq!(host.items[0].1.taken_at_ms, 2);
        assert!(started.elapsed() < Duration::from_secs(30));
        handle.join().unwrap();
        // Already newer: no wait at all, and everything kept.
        let (host, _) = live.wait_after(0, 0, Duration::MAX);
        assert_eq!(host.items.len(), 2);
        assert_eq!(live.read(|rings| rings.host.newest()), 2);
    }

    #[test]
    fn a_wait_asked_for_ever_is_bounded() {
        let live = Live::default();
        // Does not overflow the clock; returns within the bound. Checked
        // with a publisher, since waiting out MAX_WAIT would be slow.
        thread::scope(|scope| {
            scope.spawn(|| {
                thread::sleep(Duration::from_millis(20));
                live.publish_host(sample(1));
            });
            let (host, _) = live.wait_after(0, 0, Duration::MAX);
            assert_eq!(host.items.len(), 1);
        });
    }

    #[test]
    fn what_a_snapshot_takes_grows_with_its_text() {
        let small = Snapshot {
            schema_version: 0,
            taken_at_ms: 0,
            interval_ms: 0,
            host: tm_schema::HostInfo {
                hostname: String::new(),
                kernel: String::new(),
                os: None,
                arch: String::new(),
                cpus: 1,
                boot_time_ms: 0,
            },
            capabilities: tm_schema::Capabilities {
                mode: tm_schema::Mode::User,
                collectors: Vec::new(),
            },
            cpu: sample(0).cpu,
            memory: sample(0).memory,
            pressure: None,
            processes: Vec::new(),
            cgroups: Vec::new(),
            events: Vec::new(),
        };
        let base = snapshot_bytes(&small);
        assert!(base >= size_of::<Snapshot>());
        let mut large = small.clone();
        large.events.push(Event {
            at_ms: 0,
            kind: EventKind::OomKill {
                cgroup: "x".repeat(10_000),
            },
        });
        assert!(snapshot_bytes(&large) >= base + 10_000);
    }
}
