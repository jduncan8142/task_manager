// SPDX-License-Identifier: GPL-3.0-or-later
//! Samples the machine the tests run on, through the real `/proc`.

use std::time::{Duration, Instant, SystemTime};

use tm_collect::{HostFacts, LocalFs, Options, Sampler};
use tm_schema::{Mode, Snapshot};

#[test]
fn samples_the_running_system() {
    let facts = HostFacts {
        clock_ticks_per_s: 100,
        page_size: 4096,
        arch: std::env::consts::ARCH.to_owned(),
        mode: Mode::User,
    };
    let source = LocalFs::new();
    let mut sampler = Sampler::new(facts, Options::default());
    let started = Instant::now();
    let wall_ms = || {
        SystemTime::UNIX_EPOCH
            .elapsed()
            .map_or(0, |since| since.as_millis() as u64)
    };

    let baseline = sampler
        .sample(&source, wall_ms(), started.elapsed())
        .unwrap();
    std::thread::sleep(Duration::from_millis(50));
    let snapshot = sampler
        .sample(&source, wall_ms(), started.elapsed())
        .unwrap()
        .unwrap();

    assert!(baseline.is_none());
    assert!(snapshot.interval_ms >= 50);
    assert!(snapshot.memory.total > 0);
    assert!(snapshot.host.cpus > 0);
    assert!((0.0..=1.0).contains(&snapshot.cpu.usage));
    let me = snapshot
        .processes
        .iter()
        .find(|process| process.pid == std::process::id())
        .expect("the test process is in the snapshot");
    assert!(me.rss > 0);
    assert!(me.threads >= 1);
    assert!(me.cmdline_redacted);

    // What the collector produces must survive its own wire format.
    let json = serde_json::to_string(&snapshot).unwrap();
    let parsed: Snapshot = serde_json::from_str(&json).unwrap();
    // Not assert_eq!: a failure would print every process on this machine.
    assert!(parsed == snapshot, "snapshot changed in a JSON round trip");
}
