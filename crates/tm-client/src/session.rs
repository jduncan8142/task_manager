// SPDX-License-Identifier: GPL-3.0-or-later
//! One way to ask any host, whichever way it is reached: this machine's
//! recorder, a tmcore started for the session, tmcore over ssh, or the
//! agentless probe. And [`each`], to ask many at once.
//!
//! Command lines are masked again here ([`tm_collect::redact`]) unless
//! the caller says not to: what another host sent is masked by its rules,
//! which may be weaker than these, or not at all.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tm_collect::rules::Masking;
use tm_schema::limits::MAX_PATH_CHARS;
use tm_schema::protocol::{HostSamples, NumberedSnapshot};
use tm_schema::{Event, HistoryPoint, Series, Snapshot};

use crate::hosts::Host;
use crate::leash::{Leash, Reach};
use crate::{Client, Error, Target, check, probe, quoted};

/// Longest a snapshot is waited for when there is none yet.
const FIRST_SNAPSHOT_MS: u64 = 10_000;
/// Most hosts asked at once by [`each`].
pub const AT_ONCE: usize = 32;

/// Where the programs and the socket are that hosts are reached with.
#[derive(Debug, Clone)]
pub struct Ways {
    /// The recorder's socket on this machine.
    pub socket: Option<PathBuf>,
    /// The tmcore to start on this machine when no recorder answers.
    pub tmcore: Option<PathBuf>,
    pub ssh: PathBuf,
}

impl Ways {
    /// Those of the user running this program. tmcore is the one beside
    /// it, or else the first on `$PATH`.
    pub fn find(env: impl Fn(&str) -> Option<OsString>) -> Self {
        let socket = match Target::local_in(&env) {
            Some(Target::Local(path)) => Some(path),
            _ => None,
        };
        let beside = std::env::current_exe()
            .ok()
            .and_then(|exe| Some(exe.parent()?.to_owned()));
        // Relative entries are passed over: what they name depends on
        // where this was started.
        let on_path = env("PATH")
            .map(|path| std::env::split_paths(&path).collect::<Vec<_>>())
            .unwrap_or_default();
        let on_path: Vec<PathBuf> = on_path
            .into_iter()
            .filter(|dir| dir.is_absolute())
            .collect();
        let tmcore = beside
            .iter()
            .chain(&on_path)
            .map(|dir| dir.join("tmcore"))
            .find(|path| trusted(path));
        let ssh = on_path
            .iter()
            .map(|dir| dir.join("ssh"))
            .find(|path| runs(path))
            .unwrap_or_else(|| "/usr/bin/ssh".into());
        Self {
            socket,
            tmcore,
            ssh,
        }
    }
}

/// Whether `path` is a program that nobody but this user and root can
/// have put there or can change: it and its directory, wherever links
/// lead, belong to one of them, and are not for everybody to write to. (A
/// `tm` copied to `/tmp` does not run the `tmcore` someone else left
/// beside it.) Members of a group that may write there are trusted, as
/// the history store trusts them with the directories above it: where
/// each user has a group of their own, that is what files are made with.
fn trusted(path: &Path) -> bool {
    let own = rustix::process::geteuid().as_raw();
    let ours = |found: &std::fs::Metadata| {
        (found.uid() == own || found.uid() == 0) && found.mode() & 0o002 == 0
    };
    let Ok(path) = path.canonicalize() else {
        return false;
    };
    let file = std::fs::metadata(&path);
    let dir = path.parent().map(std::fs::metadata);
    matches!((file, dir), (Ok(file), Some(Ok(dir)))
        if file.is_file() && file.mode() & 0o111 != 0 && ours(&file) && ours(&dir))
}

/// Whether `path` is a file that somebody may run.
fn runs(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|file| file.is_file() && file.mode() & 0o111 != 0)
}

/// How a host is answering.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Via {
    /// This machine's recorder, by its socket.
    Recorder,
    /// A tmcore started here for the session.
    Started,
    /// tmcore on the host, over ssh.
    Ssh,
    /// The probe, over ssh.
    Agentless,
}

/// What a history holds, as `history.info` tells it. Fields of a later
/// server are passed over.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryInfo {
    pub dir: String,
    pub disk_bytes: u64,
    pub full: TierInfo,
    pub rollup: TierInfo,
    pub events: TierInfo,
}

/// What one kind of record takes, and how far back it goes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TierInfo {
    pub records: u64,
    pub payload_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oldest_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub newest_ms: Option<u64>,
}

enum Reached {
    Client(Box<Client>),
    Agentless { host: String, reach: Reach },
}

/// A host, reached.
pub struct Session {
    reached: Reached,
    via: Via,
    masking: Masking,
    /// Snapshots the probe has taken.
    probed: u64,
}

impl Session {
    /// Reaches `host`. Command lines are masked here as `masking` says, and
    /// if that is not at all, by nothing that can be turned off from here. What it starts to reach the host is held by `leash`.
    pub fn open(host: &Host, ways: &Ways, masking: &Masking, leash: &Leash) -> Result<Self, Error> {
        let reach = Reach {
            ssh: ways.ssh.clone(),
            masking: masking.clone(),
            leash: leash.clone(),
        };
        let (reached, via) = match host {
            Host::Local => local(ways, &reach)?,
            Host::Ssh { name, agentless } => {
                let probed = || Reached::Agentless {
                    host: name.clone(),
                    reach: reach.clone(),
                };
                if *agentless {
                    (probed(), Via::Agentless)
                } else {
                    match Client::connect_via(&Target::ssh(name)?, &reach) {
                        Ok(client) => (Reached::Client(Box::new(client)), Via::Ssh),
                        Err(Error::NoTmcore(_)) => (probed(), Via::Agentless),
                        Err(error) => return Err(error),
                    }
                }
            }
        };
        Ok(Self {
            reached,
            via,
            masking: masking.clone(),
            probed: 0,
        })
    }

    pub fn via(&self) -> Via {
        self.via
    }

    /// How far apart the host's own figures are; 0 from the probe.
    pub fn host_ms(&self) -> u64 {
        match &self.reached {
            Reached::Client(client) => client.hello().intervals.host_ms,
            Reached::Agentless { .. } => 0,
        }
    }

    /// Whether there is a history to ask.
    pub fn has_history(&self) -> bool {
        match &self.reached {
            Reached::Client(client) => client.hello().features.history,
            Reached::Agentless { .. } => false,
        }
    }

    /// The newest snapshot after `after`, waiting up to `wait_ms` for one.
    /// The probe takes one each time it is asked, whatever `wait_ms` is.
    pub fn snapshot_after(
        &mut self,
        after: u64,
        wait_ms: u64,
    ) -> Result<Option<NumberedSnapshot>, Error> {
        let mut numbered = match &mut self.reached {
            Reached::Client(client) => client.live_snapshot(after, wait_ms)?,
            Reached::Agentless { host, reach } => {
                let snapshot = probe::snapshot(host, reach)?;
                self.probed += 1;
                Some(NumberedSnapshot {
                    number: self.probed,
                    snapshot,
                })
            }
        };
        if let Some(numbered) = &mut numbered {
            self.mask(&mut numbered.snapshot);
        }
        Ok(numbered)
    }

    /// The host's own figures newer than `after`, waiting up to `wait_ms`
    /// for some; `None` from the probe, which has none between snapshots.
    pub fn host_samples(&mut self, after: u64, wait_ms: u64) -> Result<Option<HostSamples>, Error> {
        match &mut self.reached {
            Reached::Client(client) => client.live_host(after, wait_ms).map(Some),
            Reached::Agentless { .. } => Ok(None),
        }
    }

    /// The host as it is now.
    pub fn snapshot(&mut self) -> Result<Snapshot, Error> {
        let wait_ms = match &self.reached {
            Reached::Client(client) => client.hello().limits.max_wait_ms.min(FIRST_SNAPSHOT_MS),
            Reached::Agentless { .. } => 0,
        };
        self.snapshot_after(0, wait_ms)?
            .map(|numbered| numbered.snapshot)
            .ok_or_else(|| Error::Invalid("no snapshot yet".into()))
    }

    /// The host as it was at `at_ms`.
    pub fn at(&mut self, at_ms: u64) -> Result<HistoryPoint, Error> {
        let mut point = self.with_history()?.history_at(at_ms)?;
        if let Some(snapshot) = &mut point.snapshot {
            self.mask(snapshot);
        }
        if let Some(rollup) = point.rollup.as_mut() {
            for process in &mut rollup.processes {
                self.masking.mask(&mut process.cmdline);
            }
        }
        Ok(point)
    }

    pub fn events(
        &mut self,
        since_ms: Option<u64>,
        until_ms: Option<u64>,
    ) -> Result<Vec<Event>, Error> {
        self.with_history()?.history_events(since_ms, until_ms)
    }

    /// The host's figures over a period: see [`Client::history_series`].
    pub fn series(
        &mut self,
        since_ms: Option<u64>,
        until_ms: Option<u64>,
        points: u32,
    ) -> Result<Series, Error> {
        self.with_history()?
            .history_series(since_ms, until_ms, points)
    }

    pub fn history_info(&mut self) -> Result<HistoryInfo, Error> {
        let info = self.with_history()?.history_info()?;
        let info: HistoryInfo = serde_json::from_str(info.get()).map_err(|error| {
            Error::Invalid(format!("history.info: {}", quoted(&error.to_string())))
        })?;
        check::text("history directory", &info.dir, MAX_PATH_CHARS)?;
        Ok(info)
    }

    fn with_history(&mut self) -> Result<&mut Client, Error> {
        let none = || Error::Invalid("no history is recorded there".into());
        match &mut self.reached {
            Reached::Client(client) if client.hello().features.history => Ok(client),
            _ => Err(none()),
        }
    }

    fn mask(&self, snapshot: &mut Snapshot) {
        if !self.masking.is_plain() {
            for process in &mut snapshot.processes {
                self.masking.mask(&mut process.cmdline);
                process.cmdline_redacted = true;
            }
        }
    }
}

/// This machine: its recorder, or a tmcore started for the session if
/// none answers, or the one that does has no room.
fn local(ways: &Ways, reach: &Reach) -> Result<(Reached, Via), Error> {
    let refused = match &ways.socket {
        Some(socket) => match Client::connect_via(&Target::Local(socket.clone()), reach) {
            Ok(client) => return Ok((Reached::Client(Box::new(client)), Via::Recorder)),
            Err(error @ Error::Io(_)) | Err(error @ Error::Remote { .. }) => Some(error),
            Err(error) => return Err(error),
        },
        None => None,
    };
    let Some(tmcore) = &ways.tmcore else {
        let why = refused.map_or(String::new(), |error| format!(" ({error})"));
        return Err(Error::Io(io::Error::new(
            io::ErrorKind::NotFound,
            format!("no recorder answers here{why}, and there is no tmcore to start"),
        )));
    };
    let client = Client::start(tmcore, reach)?;
    Ok((Reached::Client(Box::new(client)), Via::Started))
}

/// Asks each of `hosts` at the same time (at most [`AT_ONCE`]), and
/// returns the answers in their order. A host that has not answered
/// `at_most` after it was asked is given up: its answer is an error, the
/// programs `ask` started with the leash it was given are ended, and the
/// next host takes its place.
pub fn each<T: Send + 'static>(
    hosts: &[Host],
    at_most: Duration,
    ask: impl Fn(&Host, &Leash) -> Result<T, Error> + Send + Sync + 'static,
) -> Vec<Result<T, Error>> {
    let ask = Arc::new(ask);
    let (sender, receiver) = mpsc::channel();
    let mut answers: Vec<Option<Result<T, Error>>> = hosts.iter().map(|_| None).collect();
    let mut waiting = hosts.iter().cloned().enumerate();
    // Those being asked, the one asked first in front.
    let mut asked: VecDeque<(usize, Instant, Leash)> = VecDeque::new();
    loop {
        while asked.len() < AT_ONCE
            && let Some((index, host)) = waiting.next()
        {
            let leash = Leash::default();
            let (ask, sender, held) = (Arc::clone(&ask), sender.clone(), leash.clone());
            let started = thread::Builder::new().spawn(move || {
                let _ = sender.send((index, ask(&host, &held)));
            });
            match started {
                Ok(_) => asked.push_back((index, Instant::now() + at_most, leash)),
                Err(error) => answers[index] = Some(Err(error.into())),
            }
        }
        let Some((_, until, _)) = asked.front() else {
            break;
        };
        match receiver.recv_timeout(until.saturating_duration_since(Instant::now())) {
            // One given up may still answer: it is not waited for.
            Ok((index, answer)) => {
                if let Some(at) = asked.iter().position(|(asked, ..)| *asked == index) {
                    asked.remove(at);
                    answers[index] = Some(answer);
                }
            }
            Err(_) => {
                if let Some((index, _, leash)) = asked.pop_front() {
                    leash.end();
                    answers[index] = Some(Err(Error::Io(io::Error::new(
                        io::ErrorKind::TimedOut,
                        format!("no answer after {} s", at_most.as_secs()),
                    ))));
                }
            }
        }
    }
    // Every host was asked, and each was answered or given up.
    answers.into_iter().flatten().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hosts(count: usize) -> Vec<Host> {
        (0..count)
            .map(|n| Host::named(&format!("h{n}"), false).unwrap())
            .collect()
    }

    #[test]
    fn answers_come_back_in_order_however_many_hosts_there_are() {
        let hosts = hosts(AT_ONCE * 2 + 3);
        let answers = each(&hosts, Duration::from_secs(20), |host, _| {
            // The first are the slowest.
            let n: u64 = host.name()[1..].parse().unwrap();
            thread::sleep(Duration::from_millis(20u64.saturating_sub(n)));
            Ok(host.name().to_owned())
        });
        let names: Vec<_> = answers.into_iter().map(Result::unwrap).collect();
        assert_eq!(names, hosts.iter().map(Host::name).collect::<Vec<_>>());
        assert!(each(&[], Duration::from_secs(1), |_, _| Ok(())).is_empty());
    }

    #[test]
    fn hosts_that_do_not_answer_are_ended_and_make_room_for_the_others() {
        let hosts = hosts(AT_ONCE + 2);
        let (sender, ended) = mpsc::channel();
        let sender = std::sync::Mutex::new(sender);
        let started = Instant::now();
        let answers = each(&hosts, Duration::from_secs(1), move |host, leash| {
            // As many as are asked at once hang, each on a program.
            if host.name()[1..].parse::<usize>().unwrap() < AT_ONCE {
                let sender = sender.lock().unwrap().clone();
                let mut sleep = std::process::Command::new("sleep");
                sleep.arg("60").stdout(std::process::Stdio::piped());
                let (_running, (_, output, _)) = leash.start(&mut sleep)?;
                let mut output = output.unwrap();
                io::Read::read_to_end(&mut output, &mut Vec::new())?;
                let _ = sender.send(());
            }
            Ok(())
        });
        assert!(started.elapsed() < Duration::from_secs(20));
        let error = answers[0].as_ref().unwrap_err().to_string();
        assert!(error.contains("no answer after 1 s"), "{error}");
        assert_eq!(answers.iter().filter(|answer| answer.is_ok()).count(), 2);
        // Their programs were ended, which ended their threads.
        for _ in 0..AT_ONCE {
            ended.recv_timeout(Duration::from_secs(20)).unwrap();
        }
    }

    #[test]
    fn without_a_recorder_or_a_tmcore_the_error_says_so() {
        let ways = Ways {
            socket: Some("/nonexistent/tmcore.sock".into()),
            tmcore: None,
            ssh: "ssh".into(),
        };
        let Err(error) = Session::open(&Host::Local, &ways, &Masking::default(), &Leash::default())
        else {
            panic!("nothing to reach");
        };
        assert!(error.to_string().contains("no tmcore to start"), "{error}");
    }

    #[test]
    fn a_tmcore_is_run_only_from_where_nobody_else_could_have_put_it() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::TempDir::new().unwrap();
        let (tmcore, ssh) = (dir.path().join("tmcore"), dir.path().join("ssh"));
        std::fs::write(&tmcore, "").unwrap();
        std::fs::write(&ssh, "").unwrap();
        let mode = |path: &Path, mode| {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        let ways = |path: String| Ways::find(|name| (name == "PATH").then(|| path.clone().into()));
        let here = || ways(format!("bin:.:{}", dir.path().display()));
        // Not a program.
        assert_eq!(here().tmcore, None);
        assert_eq!(here().ssh, Path::new("/usr/bin/ssh"));
        mode(&tmcore, 0o755);
        mode(&ssh, 0o755);
        assert_eq!(here().tmcore, Some(tmcore.clone()));
        assert_eq!(here().ssh, ssh);
        // For everybody to write to: the file, then its directory.
        mode(&tmcore, 0o757);
        assert_eq!(here().tmcore, None);
        mode(&tmcore, 0o755);
        mode(dir.path(), 0o1777);
        assert_eq!(here().tmcore, None);
        // Nor through a link in a directory of our own.
        let own = tempfile::TempDir::new().unwrap();
        std::os::unix::fs::symlink(&tmcore, own.path().join("tmcore")).unwrap();
        assert_eq!(ways(own.path().display().to_string()).tmcore, None);
        // Relative entries are passed over.
        let relative = ways("bin:.".into());
        assert_eq!(relative.tmcore, None);
        assert_eq!(relative.ssh, Path::new("/usr/bin/ssh"));
    }
}
