// SPDX-License-Identifier: GPL-3.0-or-later
//! `tm-client` against tmcore: the recorder's socket, and a host reached
//! through `ssh` (a stand-in for it that runs `tmcore stdio` here).

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use tempfile::TempDir;
use tm_client::leash::Reach;
use tm_client::{Client, Notice, Target};

const TMCORE: &str = env!("CARGO_BIN_EXE_tmcore");

/// A recorder with its runtime directory in `runtime`, killed when
/// dropped.
struct Recorder(Child);

impl Recorder {
    fn start(runtime: &Path, state: &Path) -> Self {
        let child = Command::new(TMCORE)
            .env_remove("RUNTIME_DIRECTORY")
            .env("XDG_RUNTIME_DIR", runtime)
            .args(["run", "--interval", "1", "--state-dir"])
            .arg(state)
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let socket = runtime.join("tm").join("tmcore.sock");
        let started = Instant::now();
        while !socket.exists() {
            assert!(started.elapsed() < Duration::from_secs(20), "no socket");
            std::thread::sleep(Duration::from_millis(50));
        }
        Self(child)
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn the_local_recorder_answers_through_its_socket() {
    let (runtime, state) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let _recorder = Recorder::start(runtime.path(), state.path());
    let target = Target::local_in(|name| {
        (name == "XDG_RUNTIME_DIR").then(|| runtime.path().as_os_str().to_owned())
    })
    .unwrap();
    let mut client = Client::connect(&target).unwrap();
    assert_eq!(client.hello().intervals.snapshot_ms, 1000);
    assert!(client.hello().features.history);
    let snapshot = client.live_snapshot(0, 10_000).unwrap().unwrap();
    assert!(!snapshot.snapshot.processes.is_empty());
    let host = client.live_host(0, 10_000).unwrap();
    assert!(!host.samples.is_empty());
    assert!(client.history_info().unwrap().get().starts_with('{'));
    // Nothing may have been written yet; the answer is one all the same.
    let series = client.history_series(Some(0), None, 100).unwrap();
    assert!(series.points.len() <= 1, "{series:?}");
    client.subscribe(false, true).unwrap();
    match client.next_notice().unwrap() {
        Some(Notice::Snapshot(notice)) => assert!(notice.number > snapshot.number),
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_host_is_reached_through_ssh() {
    let dir = TempDir::new().unwrap();
    // Stands in for ssh: checks how it is called, then runs `tmcore stdio`
    // here, with no recorder to pass the session to.
    let ssh = dir.path().join("ssh");
    std::fs::write(
        &ssh,
        format!(
            "#!/bin/sh\n\
             case \"$*\" in *' -o BatchMode=yes '*' -- some-host tmcore stdio') ;; *) echo \"refused: $*\" >&2; exit 9 ;; esac\n\
             exec env -u XDG_RUNTIME_DIR -u RUNTIME_DIRECTORY '{TMCORE}' stdio --interval 1\n"
        ),
    )
    .unwrap();
    std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o700)).unwrap();
    let target = Target::ssh("some-host").unwrap();
    let mut client = Client::connect_via(&target, &Reach::by(&ssh)).unwrap();
    assert_eq!(client.hello().intervals.snapshot_ms, 1000);
    let snapshot = client.live_snapshot(0, 10_000).unwrap().unwrap();
    assert!(!snapshot.snapshot.processes.is_empty());
    drop(client);

    let refused = Client::connect_via(&Target::ssh("other-host").unwrap(), &Reach::by(&ssh));
    let Err(error) = refused else {
        panic!("ssh's exit ends the session");
    };
    assert!(error.to_string().contains("ssh said: refused"), "{error}");
}

#[test]
fn a_host_with_nothing_installed_is_read_by_the_probe() {
    let dir = TempDir::new().unwrap();
    // Stands in for ssh to a host without tmcore: runs the shell it is
    // asked for, here.
    let ssh = dir.path().join("ssh");
    std::fs::write(
        &ssh,
        "#!/bin/sh\n\
         case \"$*\" in\n\
         *' -o BatchMode=yes '*' -- bare-host sh -s') exec sh -s ;;\n\
         *' -- bare-host tmcore stdio') echo 'sh: 1: tmcore: not found' >&2; exit 127 ;;\n\
         *' -- locked-host '*) echo 'Permission denied (publickey).' >&2; exit 255 ;;\n\
         esac\n\
         exit 9\n",
    )
    .unwrap();
    std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o700)).unwrap();
    // tmcore is not found there: the probe answers.
    let snapshot = tm_client::probe::live_snapshot("bare-host", &Reach::by(&ssh)).unwrap();
    // A host that refuses the key is not probed: that is the answer.
    let refused = tm_client::probe::live_snapshot("locked-host", &Reach::by(&ssh)).unwrap_err();
    assert!(
        refused.to_string().contains("Permission denied"),
        "{refused}"
    );
    // The same machine as tmcore sees it.
    let ours: tm_schema::Snapshot = serde_json::from_slice(
        &Command::new(TMCORE)
            .args(["query", "--interval-ms", "200"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    assert_eq!(snapshot.host.hostname, ours.host.hostname);
    assert_eq!(snapshot.host.cpus, ours.host.cpus);
    assert_eq!(snapshot.memory.total, ours.memory.total);
    assert!(snapshot.processes.iter().any(|p| p.pid == 1));
    assert!(tm_client::probe::snapshot("-oProxyCommand=x", &Reach::by(&ssh)).is_err());
}
