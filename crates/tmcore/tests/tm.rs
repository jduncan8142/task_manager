// SPDX-License-Identifier: GPL-3.0-or-later
//! `tm` against tmcore: this machine's recorder, a tmcore started when
//! there is none, and hosts through a stand-in for `ssh`.

use std::ffi::OsString;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;
use tempfile::TempDir;
use tm::clock::Clock;
use tm::{Setup, Terminal};
use tm_client::session::Ways;

const TMCORE: &str = env!("CARGO_BIN_EXE_tmcore");

/// A recorder with everything of its own in `dir`, killed when dropped.
struct Recorder(Child);

impl Recorder {
    fn start(dir: &Path) -> Self {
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

/// Stands in for ssh to three hosts: `web` has tmcore, `nas` has nothing,
/// and `down` does not answer.
fn setup(dir: &Path) -> Setup {
    let ssh = dir.join("ssh");
    std::fs::write(
        &ssh,
        format!(
            "#!/bin/sh\n\
             case \"$*\" in\n\
             *' -- web tmcore stdio'*) exec env -u XDG_RUNTIME_DIR -u RUNTIME_DIRECTORY XDG_STATE_HOME='{}' '{TMCORE}' stdio --interval 1 --no-redact ;;\n\
             *' -- nas sh -s') exec sh -s ;;\n\
             *' -- nas tmcore stdio'*) echo 'sh: 1: tmcore: not found' >&2; exit 127 ;;\n\
             esac\n\
             echo 'ssh: connect to host down port 22: No route to host' >&2\n\
             exit 255\n",
            dir.join("none").display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o700)).unwrap();
    Setup {
        ways: Ways {
            socket: Some(dir.join("tm/tmcore.sock")),
            tmcore: Some(TMCORE.into()),
            ssh,
        },
        hosts: Some(dir.join("hosts")),
        ssh_config: Some(dir.join("ssh_config")),
        clock: Clock::local(),
    }
}

/// What `tm` prints, on standard output and standard error, and its status.
fn tm(setup: &Setup, args: &[&str]) -> (String, String, u8) {
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let status = tm::run(
        args.iter().map(OsString::from),
        setup,
        &Terminal::default(),
        &mut out,
        &mut err,
    );
    let text = |bytes| String::from_utf8(bytes).unwrap();
    (text(out), text(err), status)
}

fn json_lines(out: &str) -> Vec<Value> {
    out.lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[test]
fn this_machine_is_shown_now_and_as_it_was() {
    let dir = TempDir::new().unwrap();
    let _recorder = Recorder::start(dir.path());
    let setup = setup(dir.path());

    let (out, err, status) = tm(&setup, &["overview"]);
    assert_eq!((err.as_str(), status), ("", 0));
    assert!(
        out.starts_with("Status ") && out.contains("\nMemory "),
        "{out}"
    );

    // This test itself, found by its pid.
    let me = std::process::id();
    let (out, _, status) = tm(&setup, &["ps", "--json"]);
    assert_eq!(status, 0);
    let answer = &json_lines(&out)[0];
    let mine = |answer: &Value| {
        let processes = answer["processes"].as_array().unwrap();
        processes.iter().any(|process| process["pid"] == me)
    };
    assert_eq!(answer["host"], "local");
    assert!(mine(answer));

    // And from history, once it has been written.
    let started = Instant::now();
    let then = loop {
        let (out, err, status) = tm(&setup, &["ps", "--json", "--at", "now"]);
        if status == 0 {
            break json_lines(&out).remove(0);
        }
        assert!(started.elapsed() < Duration::from_secs(40), "{err}");
        std::thread::sleep(Duration::from_millis(500));
    };
    assert_eq!(then["summary"], false);
    assert!(mine(&then));
    let (out, _, status) = tm(&setup, &["history"]);
    assert_eq!(status, 0);
    assert!(out.contains("full detail"), "{out}");
    let (_, _, status) = tm(&setup, &["events", "--since", "1h ago"]);
    assert_eq!(status, 0);
    // A time before there was a history.
    let (out, err, status) = tm(&setup, &["overview", "--at", "2020-01-01 00:00"]);
    assert_eq!((out.as_str(), status), ("", 1));
    assert!(err.starts_with("tm: local: "), "{err}");
}

#[test]
fn several_hosts_answer_together_and_one_that_is_down_is_said() {
    let dir = TempDir::new().unwrap();
    let setup = setup(dir.path());
    std::fs::write(dir.path().join("hosts"), "web\nnas # bare\ndown\n").unwrap();
    std::fs::write(dir.path().join("ssh_config"), "Host web other\n").unwrap();

    // No recorder here: a tmcore is started for this machine.
    let (out, err, status) = tm(&setup, &["overview", "--all"]);
    assert_eq!(status, 1);
    let hosts: Vec<&str> = out
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .collect();
    assert_eq!(hosts, ["HOST", "local", "web", "nas"], "{out}");
    assert!(
        err.starts_with("tm: down: ") && err.contains("No route to host"),
        "{err}"
    );

    let (out, _, status) = tm(&setup, &["hosts", "--check", "--json"]);
    assert_eq!(status, 1);
    let lines = json_lines(&out);
    let told: Vec<_> = lines
        .iter()
        .map(|line| {
            let word = |key: &str| line[key].as_str().unwrap_or("-");
            (word("host"), word("from"), word("via"))
        })
        .collect();
    assert_eq!(
        told,
        [
            ("local", "this machine", "started"),
            ("web", "list", "ssh"),
            ("nas", "list", "agentless"),
            ("down", "list", "-"),
            ("other", "ssh config", "-"),
        ]
    );
    // Neither of these has a history.
    let (_, err, status) = tm(&setup, &["events", "--host", "nas", "--host", "web"]);
    assert_eq!(status, 1);
    assert_eq!(err.matches("no history").count(), 2, "{err}");
}

/// A process with a secret on its command line, ended when dropped.
struct Secret(Child);

impl Secret {
    fn start() -> Self {
        let mut sh = Command::new("sh");
        // `read` waits on the pipe, so nothing else is started.
        sh.args(["-c", "read x", "tm-test", "--password=hunter2"]);
        Self(sh.stdin(Stdio::piped()).spawn().unwrap())
    }
}

impl Drop for Secret {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn a_secret_is_masked_here_whatever_the_host_does_unless_asked_not_to() {
    let dir = TempDir::new().unwrap();
    let setup = setup(dir.path());
    let _secret = Secret::start();
    // `web` runs tmcore without masking; `nas` is read by the probe; and
    // a tmcore is started here.
    for host in ["web", "nas", "local"] {
        let (out, err, status) = tm(&setup, &["ps", "tm-test", "--host", host]);
        assert_eq!((err.as_str(), status), ("", 0), "{host}");
        assert!(out.contains("--password=***"), "{host}: {out}");
        assert!(!out.contains("hunter2"), "{host}: {out}");
        let (out, _, _) = tm(&setup, &["ps", "tm-test", "--host", host, "--no-redact"]);
        assert!(out.contains("--password=hunter2"), "{host}: {out}");
    }
}

#[test]
fn an_agentless_host_that_is_down_does_not_answer_a_check() {
    let dir = TempDir::new().unwrap();
    let setup = setup(dir.path());
    std::fs::write(dir.path().join("hosts"), "down agentless\n").unwrap();
    let (out, _, status) = tm(&setup, &["hosts", "--check", "--host", "down"]);
    assert_eq!(status, 1);
    assert!(out.contains("No route to host"), "{out}");
}

#[test]
fn a_list_that_cannot_be_read_is_an_error_and_not_an_empty_one() {
    let dir = TempDir::new().unwrap();
    let setup = setup(dir.path());
    std::fs::write(dir.path().join("hosts"), "web agentles\n").unwrap();
    let (out, err, status) = tm(&setup, &["overview", "--all"]);
    assert_eq!((out.as_str(), status), ("", 1));
    assert!(err.contains("line 1") && err.contains("agentles"), "{err}");
    // This machine alone does not need it.
    assert_eq!(tm(&setup, &["overview"]).2, 0);
}
