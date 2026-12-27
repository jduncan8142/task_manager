// SPDX-License-Identifier: GPL-3.0-or-later
//! `tm` against tmcore: this machine's recorder, a tmcore started when
//! there is none, and hosts through a stand-in for `ssh`.

use std::ffi::OsString;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use serde_json::Value;
use tempfile::TempDir;
use tm::clock::Clock;
use tm::tui::worker::{Desk, News, Period, Watch, Worker};
use tm::{Setup, Terminal};
use tm_client::hosts::Host;
use tm_client::session::{Via, Ways};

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

/// A worker of the live view, and the screen's end of it.
struct Watched {
    desk: Arc<Desk>,
    news: mpsc::Receiver<(usize, News)>,
}

impl Watched {
    fn start(host: &str, setup: &Setup) -> Self {
        let desk = Arc::new(Desk::default());
        let (sender, news) = mpsc::sync_channel(64);
        Worker {
            index: 7,
            host: Host::named(host, false).unwrap(),
            ways: setup.ways.clone(),
            redact: true,
            desk: Arc::clone(&desk),
            news: sender,
        }
        .start()
        .unwrap();
        Self { desk, news }
    }

    /// The first news that `wanted` makes something of.
    fn until<T>(&self, mut wanted: impl FnMut(News) -> Option<T>) -> T {
        let until = Instant::now() + Duration::from_secs(30);
        loop {
            let left = until.saturating_duration_since(Instant::now());
            let (index, news) = self.news.recv_timeout(left).expect("no such news");
            assert_eq!(index, 7);
            if let Some(found) = wanted(news) {
                return found;
            }
        }
    }
}

impl Drop for Watched {
    fn drop(&mut self) {
        self.desk.quit();
    }
}

fn reached(news: News) -> Option<(Via, bool)> {
    match news {
        News::Reached { via, history, .. } => Some((via, history)),
        _ => None,
    }
}

#[test]
fn the_live_view_follows_a_recorder_asks_it_about_the_past_and_outlives_it() {
    let dir = TempDir::new().unwrap();
    let recorder = Recorder::start(dir.path());
    let setup = setup(dir.path());
    let watched = Watched::start("local", &setup);
    // Not reached before it is wanted.
    let quiet = watched.news.recv_timeout(Duration::from_millis(300));
    assert!(quiet.is_err());
    watched.desk.watch(Watch::Live);
    assert_eq!(watched.until(reached), (Via::Recorder, true));
    let mut sampled = 0;
    let now = watched.until(|news| match news {
        News::Samples(samples) => {
            sampled += samples.len();
            None
        }
        News::Now(moment) if sampled >= 3 => Some(moment),
        _ => None,
    });
    assert!(!now.processes.is_empty());

    // Written every ten seconds: asked until it has been.
    watched.desk.watch(Watch::Past);
    let at_ms = now.at_ms;
    let started = Instant::now();
    let then = loop {
        watched.desk.at(at_ms);
        let found = watched.until(|news| match news {
            News::Then { at_ms: of, found } if of == at_ms => Some(found),
            _ => None,
        });
        match found {
            Ok(moment) => break moment,
            Err(why) => assert!(started.elapsed() < Duration::from_secs(25), "{why}"),
        }
        std::thread::sleep(Duration::from_millis(500));
    };
    assert!(then.at_ms <= at_ms);
    let period = Period {
        since_ms: at_ms - 3_600_000,
        until_ms: at_ms,
    };
    watched.desk.period(period);
    let past = watched.until(|news| match news {
        News::Past { period: of, found } if of == period => Some(found),
        _ => None,
    });
    assert_eq!(past.unwrap().series.step_ms, 60_000);

    // The recorder goes: the view goes on with a tmcore of its own.
    watched.desk.watch(Watch::Live);
    drop(recorder);
    let mut lost = false;
    let via = watched.until(|news| {
        lost |= matches!(news, News::Down { .. });
        reached(news)
    });
    assert!(lost);
    assert_eq!(via.0, Via::Started);
    watched.until(|news| matches!(news, News::Now(_)).then_some(()));
}

#[test]
fn the_live_view_reaches_a_host_again_once_it_answers() {
    let dir = TempDir::new().unwrap();
    let setup = setup(dir.path());
    let watched = Watched::start("down", &setup);
    watched.desk.watch(Watch::Live);
    let (why, _) = watched.until(|news| match news {
        News::Down { why, retry } => Some((why, retry)),
        _ => None,
    });
    assert!(why.contains("No route to host"), "{why}");
    // It is up again, with nothing installed.
    let script = "#!/bin/sh\ncase \"$*\" in\n\
                  *' sh -s') exec sh -s ;;\n\
                  esac\n\
                  echo 'sh: tmcore: not found' >&2; exit 127\n";
    let new = dir.path().join("ssh.new");
    std::fs::write(&new, script).unwrap();
    std::fs::set_permissions(&new, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::rename(&new, &setup.ways.ssh).unwrap();
    watched.desk.retry();
    assert_eq!(watched.until(reached), (Via::Agentless, false));
    watched.until(|news| matches!(news, News::Now(_)).then_some(()));
    // It has no history: that is the answer, and not the end of the session.
    watched.desk.watch(Watch::Past);
    watched.desk.at(1_700_000_000_000);
    let period = Period {
        since_ms: 1_700_000_000_000,
        until_ms: 1_700_003_600_000,
    };
    watched.desk.period(period);
    let mut said = Vec::new();
    watched.until(|news| {
        match news {
            News::Then { found, .. } => said.push(found.unwrap_err()),
            News::Past { found, .. } => said.push(found.unwrap_err()),
            News::Down { why, .. } => panic!("lost: {why}"),
            _ => {}
        }
        (said.len() == 2).then_some(())
    });
    assert_eq!(said, ["no history is recorded there"; 2]);
    watched.desk.watch(Watch::Live);
    watched.until(|news| match news {
        News::Now(_) => Some(()),
        News::Down { why, .. } => panic!("lost: {why}"),
        _ => None,
    });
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

#[test]
fn a_bad_answer_about_the_past_is_said_and_the_host_reached_again() {
    let dir = TempDir::new().unwrap();
    let _recorder = Recorder::start(dir.path());
    let setup = setup(dir.path());
    // A server whose answers from history lack a field.
    let script = format!(
        "#!/bin/sh\nXDG_RUNTIME_DIR='{}' '{TMCORE}' stdio | sed -u 's/\"requested_ms\"/\"r\"/'\n",
        dir.path().display()
    );
    std::fs::write(&setup.ways.ssh, script).unwrap();
    let watched = Watched::start("odd", &setup);
    watched.desk.watch(Watch::Live);
    let now = watched.until(|news| match news {
        News::Now(moment) => Some(moment),
        _ => None,
    });
    watched.desk.watch(Watch::Past);
    let started = Instant::now();
    // Refused in good order until something is written. The history is
    // asked to the second before: at its own time, the first snapshot
    // would never be found.
    loop {
        watched.desk.at(now.at_ms + 1000);
        let why = watched.until(|news| match news {
            News::Then { found, .. } => Some(found.unwrap_err()),
            _ => None,
        });
        if why.contains("requested_ms") {
            break;
        }
        assert!(started.elapsed() < Duration::from_secs(25), "{why}");
        std::thread::sleep(Duration::from_millis(500));
    }
    assert!(watched.until(reached).1);
    watched.desk.watch(Watch::Live);
    watched.until(|news| matches!(news, News::Now(_)).then_some(()));
}

#[test]
fn a_host_that_drops_sessions_is_not_reached_without_a_pause() {
    let dir = TempDir::new().unwrap();
    let setup = setup(dir.path());
    let tried = dir.path().join("tried");
    let script = format!("#!/bin/sh\necho >> '{}'\nexit 255\n", tried.display());
    std::fs::write(&setup.ways.ssh, script).unwrap();
    let watched = Watched::start("down", &setup);
    watched.desk.watch(Watch::Live);
    let down = |news| matches!(news, News::Down { .. }).then_some(());
    let started = Instant::now();
    let times = || std::fs::read(&tried).unwrap().len();
    watched.until(down);
    // Whatever else is wished meanwhile.
    for at_ms in 0..30 {
        watched.desk.watch(Watch::Past);
        watched.desk.at(at_ms);
        std::thread::sleep(Duration::from_millis(10));
    }
    // The first pause is a second long.
    let before = times();
    assert!(before <= 1 + started.elapsed().as_secs() as usize);
    watched.desk.retry();
    watched.until(down);
    assert!(times() > before);
}

#[test]
fn the_live_view_is_refused_where_there_is_no_terminal() {
    let dir = TempDir::new().unwrap();
    let setup = setup(dir.path());
    for args in [&[][..], &["live"]] {
        let (out, err, status) = tm(&setup, args);
        assert_eq!((out.as_str(), status), ("", 1));
        assert!(err.contains("needs a terminal"), "{err}");
    }
}

/// Records a history for `web` that ends an hour before now: calm, and
/// for two minutes something that reads a lot while everything waits.
/// Returns when that began.
fn record_trouble(dir: &Path) -> u64 {
    let query = Command::new(TMCORE).arg("query").output().unwrap();
    let mut snapshot: tm_schema::Snapshot = serde_json::from_slice(&query.stdout).unwrap();
    let mut store = tm_store::Store::open(tm_store::Config::new(dir.join("none/tm/history")));
    let store = store.as_mut().unwrap();
    let began_ms = (snapshot.taken_at_ms / 60_000 - 60) * 60_000;
    let mut calm = snapshot.processes[0].clone();
    calm.cgroup = Some("/app".into());
    calm.cpu = Some(0.0);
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

#[test]
fn why_a_host_was_slow_is_answered_with_what_did_it_and_for_how_long() {
    let dir = TempDir::new().unwrap();
    let setup = setup(dir.path());
    let began_ms = record_trouble(dir.path());
    let at = |ms: u64| format!("@{}", ms / 1000);
    let why = |at: &str| {
        let (out, err, status) = tm(&setup, &["why", "--host", "web", "--json", "--at", at]);
        assert_eq!((err.as_str(), status), ("", 0));
        json_lines(&out).remove(0)
    };

    // In the middle of it, and two minutes before.
    let times = [(began_ms + 60_000, false), (began_ms - 120_000, true)];
    for (ms, asked) in times {
        let answer = why(&at(ms));
        assert_eq!(answer["status"], "busy", "{answer}");
        assert_eq!(
            answer["asked_ms"],
            if asked { ms.into() } else { Value::Null }
        );
        let finding = &answer["findings"][0];
        assert_eq!(finding["kind"], "io");
        assert_eq!(finding["evidence"][0]["value"], 0.7);
        assert_eq!(finding["lasted"]["from_ms"], began_ms);
        assert_eq!(finding["lasted"]["to_ms"], began_ms + 120_000);
        assert_eq!(finding["lasted"]["maybe_longer_before"], false);
        let cause = &finding["causes"][0];
        assert_eq!(cause["cgroup"], "/backup.service");
        assert_eq!(cause["processes"][0]["pid"], 4242);
        // `web` does not mask.
        assert_eq!(cause["processes"][0]["cmdline"][1], "--password=***");
    }

    // Before anything was recorded, but near.
    let answer = why(&at(began_ms - 280_000));
    assert_eq!(answer["findings"][0]["kind"], "io", "{answer}");
    // Too far from anything.
    let far = at(began_ms - 3_600_000);
    let (_, err, status) = tm(&setup, &["why", "--host", "web", "--at", &far]);
    assert_eq!(status, 1, "{err}");

    let typed = at(began_ms - 120_000);
    let (out, _, status) = tm(&setup, &["why", "--host", "web", "--at", &typed]);
    assert_eq!(status, 0);
    for text in ["Busy  ", "The nearest to ", "50.0 MiB/s", "4242 rsync"] {
        assert!(out.contains(text), "no {text:?} in {out}");
    }

    // Now, of a host without history and of one read by the probe.
    let hosts = ["why", "--host", "local", "--host", "nas", "--json"];
    let (out, err, status) = tm(&setup, &hosts);
    assert_eq!((err.as_str(), status), ("", 0));
    for answer in json_lines(&out) {
        assert!(answer["findings"].is_array(), "{answer}");
        assert!(answer["asked_ms"].is_null());
    }
}
