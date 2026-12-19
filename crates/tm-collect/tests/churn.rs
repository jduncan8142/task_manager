// SPDX-License-Identifier: GPL-3.0-or-later
//! Reads the real `/proc` while processes come and go. A process that
//! exits between being listed and being looked at must not fail a
//! listing, or a sample. Before that was so, six recorders on the dev
//! workstation were ended by it six times in 146 recorder-hours at the
//! default interval, which is 17,280 listings a day. That is once a day
//! for a recorder on average; in fact none to three each, three of the
//! six within an hour, and a seventh time while these tests ran beside
//! them.

use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};

use tm_collect::{HostFacts, LocalFs, Options, Sampler, Source};
use tm_schema::Mode;

/// Runs `work` until it returns, with four threads starting processes
/// that exit at once. Returns how many were started. The threads stop
/// when `work` panics, too: else the failing test would never end.
fn with_churn(work: impl FnOnce()) -> u64 {
    struct Stops<'a>(&'a AtomicBool);
    impl Drop for Stops<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
        }
    }
    let stop = AtomicBool::new(false);
    let started = AtomicU64::new(0);
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                while !stop.load(Ordering::Relaxed) {
                    let child = Command::new("true").stdout(Stdio::null()).spawn();
                    if let Ok(mut child) = child {
                        started.fetch_add(1, Ordering::Relaxed);
                        let _ = child.wait();
                    }
                }
            });
        }
        let _stops = Stops(&stop);
        work();
    });
    started.into_inner()
}

#[test]
fn listing_proc_survives_processes_that_exit_meanwhile() {
    let source = LocalFs::new();
    let mut listings = 0u64;
    let mut failures = Vec::new();
    let churned = with_churn(|| {
        let began = Instant::now();
        while began.elapsed() < Duration::from_secs(3) {
            listings += 1;
            if let Err(error) = source.dirs("proc") {
                failures.push(error.to_string());
            }
        }
    });
    assert!(churned > 0, "no process could be started");
    assert!(
        failures.is_empty(),
        "{} of {listings} listings failed, the first with: {}",
        failures.len(),
        failures[0]
    );
}

#[test]
fn sampling_survives_processes_that_exit_meanwhile() {
    let facts = HostFacts {
        clock_ticks_per_s: 100,
        page_size: 4096,
        arch: std::env::consts::ARCH.to_owned(),
        mode: Mode::User,
    };
    let source = LocalFs::new();
    let mut sampler = Sampler::new(facts, Options::default());
    let clock = Instant::now();
    let mut samples = 0u64;
    let mut failures = Vec::new();
    let churned = with_churn(|| {
        while clock.elapsed() < Duration::from_secs(3) {
            let wall_ms = SystemTime::UNIX_EPOCH
                .elapsed()
                .map_or(0, |since| since.as_millis() as u64);
            samples += 1;
            if let Err(error) = sampler.sample(&source, wall_ms, clock.elapsed()) {
                failures.push(error.to_string());
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    });
    assert!(churned > 0, "no process could be started");
    assert!(
        failures.is_empty(),
        "{} of {samples} samples failed, the first with: {}",
        failures.len(),
        failures[0]
    );
}
