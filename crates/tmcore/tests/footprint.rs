// SPDX-License-Identifier: GPL-3.0-or-later
//! How much memory collecting and recording takes when a machine has as
//! many processes and cgroups as are read at all. Not run with the other
//! tests: each case reports the peak memory of the process it runs in, so
//! each is run on its own, one command per case:
//!
//! ```text
//! cargo test --release -p tmcore --test footprint -- --ignored --nocapture --exact crowd_standing
//! ```
//!
//! Two cases in one process would each report the larger of the two. The
//! figure is the process's own peak. A memory limit on its cgroup counts
//! more than that (what the kernel holds on its behalf), so to see whether
//! a limit holds, run a case under that limit:
//!
//! ```text
//! systemd-run --user --scope -p MemoryMax=512M -p MemorySwapMax=0 <test binary> --ignored --nocapture --exact crowd_standing
//! ```
//! The figures are in `docs/adr/0004-collection-limits.md`.

use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use tempfile::TempDir;
use tm_collect::{HostFacts, Options, Sampler, Source};
use tm_schema::Mode;
use tm_store::{Config, Store};

/// A machine made up on the spot, so that it takes no memory itself.
struct Made {
    processes: u32,
    cgroups: u32,
    /// Every process and cgroup is a new one at each sample.
    turnover: bool,
    /// Every process is in a cgroup of its own whose name is as long as
    /// names get, in characters of three bytes.
    long_cgroups: bool,
    /// Every cgroup reports another OOM kill at each sample.
    kills: bool,
    /// The command line every process has.
    cmdline: Vec<u8>,
    sample: AtomicU64,
}

impl Made {
    fn shift(&self) -> u32 {
        if self.turnover {
            self.sample.load(Ordering::Relaxed) as u32 * self.processes.max(self.cgroups)
        } else {
            0
        }
    }
}

impl Source for Made {
    fn read(&self, path: &str) -> io::Result<Vec<u8>> {
        let missing = || io::Error::from(io::ErrorKind::NotFound);
        let text = match path {
            "proc/stat" => {
                "cpu  100 0 0 800 0 0 0 0\ncpu0 100 0 0 800 0 0 0 0\nbtime 1700000000\n".to_owned()
            }
            "proc/meminfo" => {
                "MemTotal: 8000 kB\nMemFree: 1000 kB\nMemAvailable: 4000 kB\n".to_owned()
            }
            "proc/loadavg" => "0.50 0.25 0.10 1/100 4242\n".to_owned(),
            "proc/sys/kernel/hostname" => "example\n".to_owned(),
            "proc/sys/kernel/osrelease" => "7.0.0-test\n".to_owned(),
            "sys/fs/cgroup/cgroup.controllers" => "cpu memory pids\n".to_owned(),
            _ => {
                if let Some(rest) = path.strip_prefix("proc/") {
                    let (pid, file) = rest.split_once('/').ok_or_else(missing)?;
                    let pid: u32 = pid.parse().map_err(|_| missing())?;
                    match file {
                        "stat" => format!(
                            "{pid} (made{pid}) R 1 {pid} {pid} 0 -1 0 0 0 0 0 5 0 0 0 20 0 3 0 {pid} 1000000 256"
                        ),
                        "status" => "Uid:\t1000\t1000\t0\t0\nGid:\t1000\t1000\t0\t0\n".to_owned(),
                        "cmdline" => return Ok(self.cmdline.clone()),
                        "cgroup" if self.long_cgroups => {
                            format!("0::/{}-{pid}\n", "\u{20ac}".repeat(4000))
                        }
                        "cgroup" => format!("0::/made.slice/{}-{pid}.scope\n", "n".repeat(24)),
                        "io" => "rchar: 1\nread_bytes: 5\nwrite_bytes: 6\n".to_owned(),
                        _ => return Err(missing()),
                    }
                } else if let Some(rest) = path.strip_prefix("sys/fs/cgroup/") {
                    match rest.rsplit('/').next() {
                        Some("cpu.stat") => "usage_usec 5\n".to_owned(),
                        Some("pids.current") => "7\n".to_owned(),
                        Some("memory.current") => "1048576\n".to_owned(),
                        Some("memory.max") => "max\n".to_owned(),
                        Some("memory.events") => {
                            let kills = if self.kills {
                                self.sample.load(Ordering::Relaxed)
                            } else {
                                0
                            };
                            format!("oom_kill {kills}\n")
                        }
                        _ => return Err(missing()),
                    }
                } else {
                    return Err(missing());
                }
            }
        };
        Ok(text.into_bytes())
    }

    fn dirs(&self, path: &str) -> io::Result<Vec<String>> {
        let first = 100 + self.shift();
        Ok(match path {
            "proc" => (first..first + self.processes)
                .map(|pid| pid.to_string())
                .collect(),
            "sys/fs/cgroup" => (first..first + self.cgroups)
                .map(|n| format!("{}-{n}.slice", "c".repeat(100)))
                .collect(),
            _ => Vec::new(),
        })
    }
}

/// Peak resident memory of this process so far, in MiB.
fn peak_mib() -> u64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let line = status.lines().find(|line| line.starts_with("VmHWM:"));
    let kib: u64 = line
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|number| number.parse().ok())
        .unwrap();
    kib / 1024
}

/// Three minutes of five-second samples, recorded.
fn measure(label: &str, machine: Made) {
    let before = peak_mib();
    let state = TempDir::new().unwrap();
    let mut store = Store::open(Config::new(state.path().join("history"))).unwrap();
    let facts = HostFacts {
        clock_ticks_per_s: 100,
        page_size: 4096,
        arch: "x86_64".to_owned(),
        mode: Mode::User,
    };
    let mut sampler = Sampler::new(facts, Options::default());
    let mut incomplete = false;
    for sample in 0..37u64 {
        machine.sample.store(sample, Ordering::Relaxed);
        let wall_ms = 1_700_000_100_000 + sample * 5000;
        let mono = Duration::from_secs(sample * 5);
        if let Some(snapshot) = sampler.sample(&machine, wall_ms, mono).unwrap() {
            incomplete |= snapshot
                .capabilities
                .collectors
                .iter()
                .filter_map(|collector| collector.reason.as_deref())
                .any(|reason| reason.starts_with("incomplete"));
            store.record(snapshot).unwrap();
        }
    }
    store.flush().unwrap();
    println!(
        "{label}: peak {} MiB (the test harness alone: {before} MiB), {}",
        peak_mib(),
        if incomplete {
            "snapshots marked incomplete"
        } else {
            "snapshots complete"
        }
    );
}

fn machine(processes: u32, cgroups: u32, turnover: bool, cmdline: &[u8]) -> Made {
    Made {
        processes,
        cgroups,
        turnover,
        long_cgroups: false,
        kills: false,
        cmdline: cmdline.to_vec(),
        sample: AtomicU64::new(0),
    }
}

/// A command line of the longest arguments that are kept whole.
fn long_arguments() -> Vec<u8> {
    [vec![b'a'; 500], vec![0]].concat().repeat(40)
}

/// A command line of as many arguments as are kept, each one byte.
fn many_arguments() -> Vec<u8> {
    b"a\0".repeat(5000)
}

#[test]
#[ignore = "a measurement; see the top of the file"]
fn desktop() {
    measure(
        "600 processes, 150 cgroups",
        machine(
            600,
            150,
            false,
            b"/usr/bin/some-program\0--with\0--arguments\0",
        ),
    );
}

#[test]
#[ignore = "a measurement; see the top of the file"]
fn crowd_standing() {
    measure(
        "40000 processes, 25000 cgroups, long arguments, standing",
        machine(40_000, 25_000, false, &long_arguments()),
    );
}

#[test]
#[ignore = "a measurement; see the top of the file"]
fn crowd_turning_over() {
    measure(
        "40000 processes, 25000 cgroups, long arguments, all new each sample",
        machine(40_000, 25_000, true, &long_arguments()),
    );
}

#[test]
#[ignore = "a measurement; see the top of the file"]
fn crowd_of_many_arguments() {
    measure(
        "40000 processes, 25000 cgroups, many arguments, all new each sample",
        machine(40_000, 25_000, true, &many_arguments()),
    );
}

/// The command line that costs most to hold for what it takes to read:
/// as many arguments as are kept, each one byte.
#[test]
#[ignore = "a measurement; see the top of the file"]
fn crowd_of_short_arguments_standing() {
    measure(
        "40000 processes, 25000 cgroups, 64 one-byte arguments, standing",
        machine(40_000, 25_000, false, &b"a\0".repeat(64)),
    );
}

#[test]
#[ignore = "a measurement; see the top of the file"]
fn crowd_of_short_arguments_turning_over() {
    let mut machine = machine(40_000, 25_000, true, &b"a\0".repeat(64));
    machine.kills = true;
    measure(
        "40000 processes, 25000 cgroups, 64 one-byte arguments, all new each sample, kills",
        machine,
    );
}

#[test]
#[ignore = "a measurement; see the top of the file"]
fn crowd_in_long_cgroups() {
    let mut machine = machine(
        40_000,
        25_000,
        true,
        b"/usr/bin/some-program\0--with\0--arguments\0",
    );
    machine.long_cgroups = true;
    measure(
        "40000 processes, 25000 cgroups, each process in a cgroup with a 12 KB name, all new each sample",
        machine,
    );
}

#[test]
#[ignore = "a measurement; see the top of the file"]
fn crowd_with_kills() {
    // Arguments of control characters, which take six bytes each written.
    let cmdline = [vec![1u8; 500], vec![0]].concat().repeat(40);
    let mut machine = machine(40_000, 25_000, false, &cmdline);
    machine.kills = true;
    measure(
        "40000 processes, 25000 cgroups, control characters, a kill in every cgroup at every sample",
        machine,
    );
}

#[test]
#[ignore = "a measurement; see the top of the file"]
fn churn_within_the_caps() {
    measure(
        "10000 processes, 2000 cgroups, long arguments, all new each sample",
        machine(10_000, 2000, true, &long_arguments()),
    );
}
