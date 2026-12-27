// SPDX-License-Identifier: GPL-3.0-or-later
//! Hosts for front ends to be tried against: a recorder, a stand-in for
//! `ssh`, and a history with something wrong in it.

// Not every test file uses all of it.
#![allow(dead_code)]

use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use tm_client::session::Ways;

pub const TMCORE: &str = env!("CARGO_BIN_EXE_tmcore");

/// A recorder with everything of its own in `dir`, killed when dropped.
pub struct Recorder(Child);

impl Recorder {
    pub fn start(dir: &Path) -> Self {
        let child = Command::new(TMCORE)
            .env_remove("RUNTIME_DIRECTORY")
            .env("XDG_RUNTIME_DIR", dir)
            .args(["run", "--interval", "1", "--write-every", "10"])
            .arg("--state-dir")
            .arg(dir.join("state"))
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let recorder = Self(child);
        let started = Instant::now();
        while !dir.join("tm/tmcore.sock").exists() {
            assert!(started.elapsed() < Duration::from_secs(20), "no socket");
            std::thread::sleep(Duration::from_millis(50));
        }
        recorder
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Makes a program of `text`. It is written by another process: a file that
/// this one has open for writing may be open in a child of another test's
/// too, for a moment, and cannot be run then.
pub fn program(path: &std::path::Path, text: &str) {
    let write = r#"printf %s "$2" > "$1" && chmod 700 "$1""#;
    let mut sh = std::process::Command::new("sh");
    sh.args(["-c", write, "sh"]).arg(path).arg(text);
    assert!(sh.status().unwrap().success());
}

/// Stands in for ssh to four hosts: `web` has tmcore, `nas` has nothing,
/// `hang` never answers (and `hung` has a line for each try), and `down`
/// is down.
pub fn ways(dir: &Path) -> Ways {
    let ssh = dir.join("ssh");
    program(
        &ssh,
        &format!(
            "#!/bin/sh\n\
             case \"$*\" in\n\
             *' -- web tmcore stdio'*) exec env -u XDG_RUNTIME_DIR -u RUNTIME_DIRECTORY XDG_STATE_HOME='{}' '{TMCORE}' stdio --interval 1 --no-redact ;;\n\
             *' -- nas sh -s') exec sh -s ;;\n\
             *' -- nas tmcore stdio'*) echo 'sh: 1: tmcore: not found' >&2; exit 127 ;;\n\
             *' -- hang '*) echo >> '{}'; exec sleep 600 ;;\n\
             esac\n\
             echo 'ssh: connect to host down port 22: No route to host' >&2\n\
             exit 255\n",
            dir.join("none").display(),
            dir.join("hung").display()
        ),
    );
    Ways {
        socket: Some(dir.join("tm/tmcore.sock")),
        tmcore: Some(TMCORE.into()),
        ssh,
    }
}

/// A process that waits, with a command line of its own choosing, ended
/// when dropped.
pub struct Named(Child);

impl Named {
    pub fn start(args: &[&str]) -> Self {
        let mut sh = Command::new("sh");
        // `read` waits on the pipe, so nothing else is started.
        sh.args(["-c", "read x"]).args(args);
        Self(sh.stdin(Stdio::piped()).spawn().unwrap())
    }

    /// One with a secret in it.
    pub fn secret() -> Self {
        Self::start(&["tm-test", "--password=hunter2"])
    }

    pub fn pid(&self) -> u32 {
        self.0.id()
    }
}

impl Drop for Named {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Records a history for `web` that ends an hour before now: calm, and
/// for two minutes something that reads a lot while everything waits.
/// Returns when that began.
pub fn record_trouble(dir: &Path) -> u64 {
    let query = Command::new(TMCORE).arg("query").output().unwrap();
    let mut snapshot: tm_schema::Snapshot = serde_json::from_slice(&query.stdout).unwrap();
    let mut store = tm_store::Store::open(tm_store::Config::new(dir.join("none/tm/history")));
    let store = store.as_mut().unwrap();
    let began_ms = (snapshot.taken_at_ms / 60_000 - 60) * 60_000;
    let mut calm = snapshot.processes[0].clone();
    calm.cgroup = Some("/app".into());
    calm.cpu = Some(0.0);
    // Long before: one that started just then is told with its start.
    calm.start_time_ms = began_ms - 86_400_000;
    let mut reader = calm.clone();
    (reader.pid, reader.name) = (4242, "rsync".into());
    reader.cmdline = vec!["rsync".into(), "--password=hunter2".into()];
    reader.cgroup = Some("/backup.service".into());
    reader.io = Some(tm_schema::ProcIo {
        read_bytes: 0,
        write_bytes: 0,
        read_bytes_per_s: Some(50 << 20),
        write_bytes_per_s: None,
    });
    snapshot.interval_ms = 5000;
    snapshot.cpu.usage = 0.1;
    snapshot.memory.available = snapshot.memory.total / 2;
    snapshot.cgroups.clear();
    for step in 0..120 {
        let at_ms = began_ms - 240_000 + step * 5000;
        let trouble = (began_ms..began_ms + 120_000).contains(&at_ms);
        snapshot.taken_at_ms = at_ms;
        snapshot.processes = vec![calm.clone()];
        let line = tm_schema::PsiLine {
            avg10: if trouble { 0.7 } else { 0.0 },
            avg60: 0.0,
            avg300: 0.0,
            total_us: 0,
        };
        snapshot.pressure = Some(tm_schema::Pressure {
            io: Some(tm_schema::PsiResource {
                some: Some(line),
                full: None,
            }),
            ..Default::default()
        });
        snapshot.events.clear();
        // One bad moment in a minute before: not what is looked for, nor
        // to be found when its minute is looked into.
        let blip = at_ms == began_ms - 105_000;
        snapshot.cpu.usage = if blip { 0.9 } else { 0.1 };
        if trouble {
            snapshot.processes.push(reader.clone());
        }
        if at_ms == began_ms {
            snapshot.events.push(tm_schema::Event {
                at_ms,
                kind: tm_schema::EventKind::PressureHigh {
                    resource: tm_schema::Resource::Io,
                    cgroup: None,
                    avg10: 0.7,
                },
            });
        }
        store.record(&mut snapshot).unwrap();
    }
    store.flush().unwrap();
    began_ms
}
