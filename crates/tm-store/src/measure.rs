// SPDX-License-Identifier: GPL-3.0-or-later
//! What writing more often costs. A measurement, not a test: it asserts
//! nothing about the numbers, and [`MIN_WRITE_EVERY`] was chosen by
//! reading them.
//!
//! It replays the snapshots of a recorded history into a new store for
//! each write interval and prints what each took: disk, records (each is
//! one sync), the processor time and the time on the clock of the store's
//! own work, the longest single call, and how long a question about a
//! moment takes to answer. The source is only read, and may be the
//! history of a recorder that is running.
//!
//! The processor time is this thread's own: what the kernel does for a
//! sync on other threads is not in it. The questions are asked of a store
//! just written, so the answers come from memory and not from the disk.
//!
//! ```sh
//! TM_MEASURE_FROM=<a history directory> \
//! TM_MEASURE_IN=<an empty directory on a real disk, not a tmpfs> \
//! cargo test --release -p tm-store what_writing_more_often_costs -- --ignored --nocapture
//! ```
//!
//! `TM_MEASURE_HOURS` is how much of the source to replay, counted back
//! from its newest snapshot (default 24). Each store is a copy of the
//! snapshots replayed, command lines included: it is removed when it has
//! been measured, or when the measurement fails, and at most one exists
//! at a time. A run that is killed leaves its store behind, for the next
//! run to refuse and for whoever ran it to remove.

use std::path::PathBuf;
use std::time::Instant;

use super::*;

/// The write intervals measured, in seconds: those the store accepts
/// (only 12 is left out), and one below [`MIN_WRITE_EVERY`], to show
/// what lies past it.
const INTERVALS: [u64; 6] = [60, 30, 20, 15, 10, 5];

/// Nanoseconds this thread has spent on a processor, as the scheduler
/// counts them. Zero on a kernel that does not keep the count.
fn on_cpu_ns() -> u64 {
    fs::read_to_string("/proc/thread-self/schedstat")
        .ok()
        .and_then(|text| text.split_whitespace().next()?.parse().ok())
        .unwrap_or(0)
}

/// Removes a measured store when it goes out of scope, however that
/// happens.
struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn mib(bytes: u64) -> f64 {
    bytes as f64 / f64::from(1 << 20)
}

#[test]
#[ignore = "a measurement: set TM_MEASURE_FROM to a recorded history and TM_MEASURE_IN to an \
            empty directory on a disk"]
fn what_writing_more_often_costs() {
    let from = PathBuf::from(std::env::var_os("TM_MEASURE_FROM").expect("TM_MEASURE_FROM"));
    let scratch = PathBuf::from(std::env::var_os("TM_MEASURE_IN").expect("TM_MEASURE_IN"));
    let hours: u64 = std::env::var("TM_MEASURE_HOURS")
        .map(|hours| hours.parse().expect("TM_MEASURE_HOURS is a number"))
        .unwrap_or(24);
    assert!(detect(&from).unwrap(), "no history in TM_MEASURE_FROM");
    let source = open_backend(&from, false).unwrap();
    let to_ms = source.stats(Tier::Full).unwrap().newest_ms.unwrap();
    let from_ms = to_ms.saturating_sub(hours * 3_600_000);

    // Nothing is added to what an earlier run left, and that is found
    // out before any work is done.
    for seconds in INTERVALS {
        let dir = scratch.join(format!("every-{seconds}"));
        assert!(!dir.exists(), "{} is in the way", dir.display());
    }
    println!(
        "every  snapshots  records  syncs  full MiB  x      events MiB  rollup MiB  \
         cpu s    clock s  longest ms  answer ms"
    );
    let mut base = None;
    for seconds in INTERVALS {
        let dir = scratch.join(format!("every-{seconds}"));
        // Looked for again, in case one appeared since the run began.
        assert!(!dir.exists(), "{} is in the way", dir.display());
        let _scratch = Scratch(dir.clone());
        let mut store = Store::open(Config {
            // Nothing is to go for its age or its size while it is measured.
            full_retention: Duration::from_secs(400 * 86_400),
            rollup_retention: Duration::from_secs(400 * 86_400),
            max_bytes: 1 << 40,
            ..Config::new(&dir)
        })
        .unwrap();
        // Set past the check, so that what is below the floor is measured
        // as well.
        store.write_every_ms = seconds * 1000;

        let (mut snapshots, mut cpu_ns, mut clock, mut longest) = (0u64, 0u64, 0f64, 0f64);
        let (mut first_ms, mut last_ms) = (u64::MAX, 0);
        let mut timed = |work: &mut dyn FnMut()| {
            let (cpu, began) = (on_cpu_ns(), Instant::now());
            work();
            let took = began.elapsed().as_secs_f64();
            cpu_ns += on_cpu_ns().saturating_sub(cpu);
            clock += took;
            longest = took.max(longest);
        };
        source
            .range(Tier::Full, from_ms, to_ms, &mut |record| {
                // One larger than a record may be comes unread; it has
                // nothing to replay.
                if record.payload.is_empty() {
                    return Ok(true);
                }
                let (minute, _) =
                    codec::decode_within::<Snapshot>(&record.payload, codec::MAX_DECODED_BYTES)?;
                for snapshot in minute {
                    first_ms = first_ms.min(snapshot.taken_at_ms);
                    last_ms = last_ms.max(snapshot.taken_at_ms);
                    snapshots += 1;
                    let mut snapshot = Some(snapshot);
                    timed(&mut || store.record(&mut snapshot.take().unwrap()).unwrap());
                }
                Ok(true)
            })
            .unwrap();
        timed(&mut || store.flush().unwrap());

        let on_disk = |tier| store.backend.tier_bytes(tier).unwrap();
        let (full, rollup, events) = (
            on_disk(Tier::Full),
            on_disk(Tier::Rollup),
            on_disk(Tier::Events),
        );
        let records = |tier| store.backend.stats(tier).unwrap().records;
        let full_records = records(Tier::Full);
        let syncs = full_records + records(Tier::Rollup) + records(Tier::Events);
        drop(store);

        // A question about each of a hundred moments spread over the
        // period. One that falls where the recorder was not running has
        // no answer, and is timed all the same.
        let reader = Reader::open(&dir).unwrap();
        let began = Instant::now();
        let mut unanswered = 0;
        for step in 0..100 {
            let at = first_ms + (last_ms - first_ms) / 100 * step + 2_500;
            unanswered += u32::from(reader.at(at).unwrap().is_none());
        }
        let answer_ms = began.elapsed().as_secs_f64() * 10.0;
        drop(reader);

        let base = *base.get_or_insert(full);
        println!(
            "{seconds:>5}  {snapshots:>9}  {full_records:>7}  {syncs:>5}  {:>8.1}  {:<5.2}  \
             {:>10.2}  {:>10.2}  {:>7.1}  {:>7.1}  {:>10.1}  {answer_ms:>9.1}",
            mib(full),
            full as f64 / base as f64,
            mib(events),
            mib(rollup),
            cpu_ns as f64 / 1e9,
            clock,
            longest * 1000.0,
        );
        if seconds == INTERVALS[0] {
            println!(
                "       ({:.1} hours of snapshots replayed; {unanswered} of the hundred \
                 questions fell where nothing was recorded)",
                (last_ms - first_ms) as f64 / 3_600_000.0
            );
        }
    }
}
