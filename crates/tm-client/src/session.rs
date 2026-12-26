// SPDX-License-Identifier: GPL-3.0-or-later
//! One way to ask any host, whichever way it is reached: this machine's
//! recorder, a tmcore started for the session, tmcore over ssh, or the
//! agentless probe. And [`each`], to ask many at once.
//!
//! Command lines are masked again here ([`tm_collect::redact`]) unless
//! the caller says not to: what another host sent is masked by its rules,
//! which may be weaker than these, or not at all.

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tm_collect::redact::redact;
use tm_schema::protocol::NumberedSnapshot;
use tm_schema::{Event, HistoryPoint, Snapshot};

use crate::hosts::Host;
use crate::{Client, Error, Target, probe};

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
        let tmcore = beside
            .into_iter()
            .chain(on_path)
            .filter(|dir| dir.is_absolute())
            .map(|dir| dir.join("tmcore"))
            .find(|path| path.is_file());
        Self {
            socket,
            tmcore,
            ssh: "ssh".into(),
        }
    }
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
    Agentless { host: String, ssh: PathBuf },
}

/// A host, reached.
pub struct Session {
    reached: Reached,
    via: Via,
    redact: bool,
    /// Snapshots the probe has taken.
    probed: u64,
}

impl Session {
    /// Reaches `host`. With `redact`, command lines are masked by this
    /// program's rules too.
    pub fn open(host: &Host, ways: &Ways, redact: bool) -> Result<Self, Error> {
        let (reached, via) = match host {
            Host::Local => local(ways)?,
            Host::Ssh { name, agentless } => {
                let probed = || Reached::Agentless {
                    host: name.clone(),
                    ssh: ways.ssh.clone(),
                };
                if *agentless {
                    (probed(), Via::Agentless)
                } else {
                    match Client::connect_via(&Target::ssh(name)?, &ways.ssh) {
                        Ok(client) => (Reached::Client(Box::new(client)), Via::Ssh),
                        Err(error) if probe::without_tmcore(&error) => (probed(), Via::Agentless),
                        Err(error) => return Err(error),
                    }
                }
            }
        };
        Ok(Self {
            reached,
            via,
            redact,
            probed: 0,
        })
    }

    pub fn via(&self) -> Via {
        self.via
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
            Reached::Agentless { host, ssh } => {
                let snapshot = probe::snapshot(host, ssh)?;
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
        if let Some(rollup) = point.rollup.as_mut().filter(|_| self.redact) {
            for process in &mut rollup.processes {
                redact(&mut process.cmdline);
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

    pub fn history_info(&mut self) -> Result<HistoryInfo, Error> {
        let info = self.with_history()?.history_info()?;
        serde_json::from_str(info.get())
            .map_err(|error| Error::Invalid(format!("history.info: {error}")))
    }

    fn with_history(&mut self) -> Result<&mut Client, Error> {
        let none = || Error::Invalid("no history is recorded there".into());
        match &mut self.reached {
            Reached::Client(client) if client.hello().features.history => Ok(client),
            _ => Err(none()),
        }
    }

    fn mask(&self, snapshot: &mut Snapshot) {
        if self.redact {
            for process in &mut snapshot.processes {
                redact(&mut process.cmdline);
                process.cmdline_redacted = true;
            }
        }
    }
}

/// This machine: its recorder, or a tmcore started for the session if
/// none answers, or the one that does has no room.
fn local(ways: &Ways) -> Result<(Reached, Via), Error> {
    let refused = match &ways.socket {
        Some(socket) => match Client::connect(&Target::Local(socket.clone())) {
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
    let client = Client::start(Path::new(tmcore))?;
    Ok((Reached::Client(Box::new(client)), Via::Started))
}

/// Asks each of `hosts` at the same time (at most [`AT_ONCE`]), and
/// returns the answers in their order. A host that has not answered after
/// `at_most` is given up: its answer is an error, and its thread is left
/// behind to end with the program.
pub fn each<T: Send + 'static>(
    hosts: &[Host],
    at_most: Duration,
    ask: impl Fn(&Host) -> Result<T, Error> + Send + Sync + 'static,
) -> Vec<Result<T, Error>> {
    let hosts: Arc<[Host]> = hosts.into();
    let ask = Arc::new(ask);
    let next = Arc::new(AtomicUsize::new(0));
    let (sender, receiver) = mpsc::channel();
    let workers = hosts.len().min(AT_ONCE);
    for _ in 0..workers {
        let (hosts, ask, next, sender) = (
            Arc::clone(&hosts),
            Arc::clone(&ask),
            Arc::clone(&next),
            sender.clone(),
        );
        // One that does not start leaves its share to the others.
        let _ = thread::Builder::new().spawn(move || {
            while let Some((index, host)) = {
                let index = next.fetch_add(1, Ordering::Relaxed);
                hosts.get(index).map(|host| (index, host))
            } {
                if sender.send((index, ask(host))).is_err() {
                    return;
                }
            }
        });
    }
    drop(sender);
    let mut answers: Vec<Option<Result<T, Error>>> = hosts.iter().map(|_| None).collect();
    let rounds = u32::try_from(hosts.len().div_ceil(AT_ONCE)).unwrap_or(u32::MAX);
    let deadline = Instant::now() + at_most.saturating_mul(rounds);
    // Ends when every worker is done, or at the deadline.
    while let Ok((index, answer)) =
        receiver.recv_timeout(deadline.saturating_duration_since(Instant::now()))
    {
        answers[index] = Some(answer);
    }
    answers
        .into_iter()
        .map(|answer| {
            answer.unwrap_or_else(|| {
                Err(Error::Io(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("no answer after {} s", at_most.as_secs()),
                )))
            })
        })
        .collect()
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
        let answers = each(&hosts, Duration::from_secs(20), |host| {
            // The first are the slowest.
            let n: u64 = host.name()[1..].parse().unwrap();
            thread::sleep(Duration::from_millis(20u64.saturating_sub(n)));
            Ok(host.name().to_owned())
        });
        let names: Vec<_> = answers.into_iter().map(Result::unwrap).collect();
        assert_eq!(names, hosts.iter().map(Host::name).collect::<Vec<_>>());
        assert!(each(&[], Duration::from_secs(1), |_| Ok(())).is_empty());
    }

    #[test]
    fn a_host_that_does_not_answer_does_not_hold_up_the_others() {
        let answers = each(&hosts(3), Duration::from_millis(300), |host| {
            if host.name() == "h1" {
                thread::sleep(Duration::from_secs(5));
            }
            Ok(())
        });
        assert!(answers[0].is_ok() && answers[2].is_ok());
        let error = answers[1].as_ref().unwrap_err().to_string();
        assert!(error.contains("no answer"), "{error}");
    }

    #[test]
    fn without_a_recorder_or_a_tmcore_the_error_says_so() {
        let ways = Ways {
            socket: Some("/nonexistent/tmcore.sock".into()),
            tmcore: None,
            ssh: "ssh".into(),
        };
        let Err(error) = Session::open(&Host::Local, &ways, true) else {
            panic!("nothing to reach");
        };
        assert!(error.to_string().contains("no tmcore to start"), "{error}");
    }

    #[test]
    fn a_tmcore_on_a_relative_path_is_not_run() {
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::write(dir.path().join("tmcore"), "").unwrap();
        let ways = |path: String| Ways::find(|name| (name == "PATH").then(|| path.clone().into()));
        let found = ways(format!("bin:.:{}", dir.path().display())).tmcore;
        assert_eq!(found, Some(dir.path().join("tmcore")));
        assert_eq!(ways("bin:.".into()).tmcore, None);
    }
}
