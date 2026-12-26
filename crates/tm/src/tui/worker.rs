// SPDX-License-Identifier: GPL-3.0-or-later
//! Asks one host, on a thread of its own, for what the screen wants of
//! it, and reaches it again when it is lost.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::mpsc::SyncSender;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use tm_client::Error;
use tm_client::hosts::Host;
use tm_client::leash::Leash;
use tm_client::session::{Session, Via, Ways};
use tm_schema::{Event, HostSample, Series};

use crate::view::{Beside, Machine, Moment};

/// How long a question for something newer waits: how late the answer to
/// a key can be while the host is watched live.
const LIVE_WAIT_MS: u64 = 500;
/// Least time between two rounds of questions of a host watched live,
/// and between two snapshots of it: a host that has something new at once
/// each time does not set the pace.
const ROUND_EVERY: Duration = Duration::from_millis(400);
const SNAPSHOT_EVERY: Duration = Duration::from_millis(900);
/// Between two readings by the probe, each of which takes a second or
/// more and starts some hundred programs there.
const PROBE_EVERY: Duration = Duration::from_secs(3);
/// Between two looks at a host that is not the one shown.
pub(super) const GLANCE_EVERY: Duration = Duration::from_secs(15);
pub(super) const PROBE_GLANCE_EVERY: Duration = Duration::from_secs(60);
/// Pauses before a lost host is reached again; the last from then on.
const PAUSES: [Duration; 5] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(5),
    Duration::from_secs(10),
    Duration::from_secs(30),
];
/// How long a session lasts before the pauses start over. One answer is
/// not enough: a host could give that each time.
const SETTLED: Duration = Duration::from_secs(60);
/// Most points of a timeline: more than a terminal has columns for.
const POINTS: u32 = 240;
/// Most events of a period kept to be shown, the newest.
const MAX_EVENTS: usize = 2000;

/// How closely a host is watched.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Watch {
    /// It is not reached until it is wanted.
    #[default]
    Not,
    /// Now and then, for the list of hosts.
    Glance,
    /// Everything as it comes.
    Live,
    /// Not live: only questions about the past are asked.
    Past,
}

/// A period of the past, in milliseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Period {
    pub since_ms: u64,
    pub until_ms: u64,
}

/// What a history holds of a period.
#[derive(Debug, Clone, PartialEq)]
pub struct Timeline {
    pub series: Series,
    /// Oldest first, or why they are not known.
    pub events: Result<Vec<Event>, String>,
}

/// What a host had to say.
#[derive(Debug)]
pub enum News {
    Reaching,
    Reached {
        via: Via,
        history: bool,
    },
    /// Lost, or not reached; it is tried again after `retry`.
    Down {
        why: String,
        retry: Duration,
    },
    Now(Box<Moment>),
    /// The host's own figures of the last seconds, oldest first.
    Samples(Vec<HostSample>),
    Then {
        at_ms: u64,
        found: Result<Box<Moment>, String>,
    },
    Past {
        period: Period,
        found: Result<Box<Timeline>, String>,
    },
}

/// What is wanted of the host. Only the last wish of a kind counts: keys
/// come faster than answers.
#[derive(Debug, Clone, Default)]
struct Wish {
    watch: Watch,
    at_ms: Option<u64>,
    period: Option<Period>,
    /// Something was wished since the worker last looked.
    fresh: bool,
    /// The host is to be reached again without waiting out the pause.
    retry: bool,
    quit: bool,
    /// Holds what the session talks through.
    leash: Leash,
}

/// Where the screen leaves its wishes for a worker.
#[derive(Debug, Default)]
pub struct Desk {
    wish: Mutex<Wish>,
    changed: Condvar,
}

impl Desk {
    fn lock(&self) -> MutexGuard<'_, Wish> {
        self.wish.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn change(&self, change: impl FnOnce(&mut Wish)) {
        let mut wish = self.lock();
        change(&mut wish);
        wish.fresh = true;
        self.changed.notify_all();
    }

    pub fn watch(&self, watch: Watch) {
        self.change(|wish| {
            wish.watch = watch;
            // Nobody waits for the answer any more.
            if watch != Watch::Past {
                wish.at_ms = None;
            }
        });
    }

    pub fn at(&self, at_ms: u64) {
        self.change(|wish| wish.at_ms = Some(at_ms));
    }

    pub fn period(&self, period: Period) {
        self.change(|wish| wish.period = Some(period));
    }

    /// Reaches the host again: at once if it is lost, and if it is not,
    /// by ending the session, which may be waiting for an answer that does
    /// not come.
    pub fn retry(&self) {
        self.end(|wish| wish.retry = true);
    }

    pub fn quit(&self) {
        self.end(|wish| wish.quit = true);
    }

    fn end(&self, why: impl FnOnce(&mut Wish)) {
        let mut leash = Leash::default();
        self.change(|wish| {
            why(wish);
            leash = wish.leash.clone();
        });
        leash.end();
    }

    /// What the next session is to be held by; `None` if there is to be
    /// none.
    fn begin(&self) -> Option<Leash> {
        let mut wish = self.lock();
        wish.retry = false;
        wish.leash = Leash::default();
        (!wish.quit).then(|| wish.leash.clone())
    }

    /// Waits until a lost host is to be reached again: after `pause`, or
    /// when that is asked for. No other wish cuts it short, as a host that
    /// takes sessions and drops them would then be reached without end.
    fn pause(&self, pause: Duration) {
        let wish = self.lock();
        drop(
            self.changed
                .wait_timeout_while(wish, pause, |wish| !wish.retry && !wish.quit)
                .unwrap_or_else(PoisonError::into_inner),
        );
    }

    /// Takes the wishes, waiting up to `most` for a new one.
    fn take(&self, most: Duration) -> Wish {
        let until = Instant::now() + most;
        let mut wish = self.lock();
        while !wish.fresh {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            wish = self
                .changed
                .wait_timeout(wish, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        wish.fresh = false;
        Wish {
            at_ms: wish.at_ms.take(),
            period: wish.period.take(),
            ..wish.clone()
        }
    }

    /// Waits until the host is wanted; false if that is over.
    fn wanted(&self) -> bool {
        let mut wish = self.lock();
        while !wish.quit && wish.watch == Watch::Not {
            wish = self
                .changed
                .wait(wish)
                .unwrap_or_else(PoisonError::into_inner);
        }
        !wish.quit
    }

    /// Puts back a question that a lost host did not answer, unless
    /// another was asked since.
    fn put_back(&self, taken: &Wish) {
        let mut wish = self.lock();
        if wish.watch == Watch::Past {
            wish.at_ms = wish.at_ms.or(taken.at_ms);
        }
        wish.period = wish.period.or(taken.period);
    }
}

pub struct Worker {
    pub index: usize,
    pub host: Host,
    pub ways: Ways,
    pub redact: bool,
    pub desk: Arc<Desk>,
    pub news: SyncSender<(usize, News)>,
}

/// The screen is gone, or has asked for the end.
struct Over;

impl Worker {
    pub fn start(self) -> std::io::Result<()> {
        thread::Builder::new()
            .name(format!("host {}", self.index))
            .spawn(move || {
                // One host's trouble is not the others'.
                while catch_unwind(AssertUnwindSafe(|| self.run())).is_err() {
                    let retry = PAUSES[PAUSES.len() - 1];
                    let why = "tm failed on what this host said".into();
                    if self.say(News::Down { why, retry }).is_err() {
                        break;
                    }
                    self.desk.pause(retry);
                }
            })
            .map(|_| ())
    }

    fn say(&self, news: News) -> Result<(), Over> {
        self.news.send((self.index, news)).map_err(|_| Over)
    }

    fn run(&self) -> Result<(), Over> {
        let mut failed = 0;
        loop {
            if !self.desk.wanted() {
                return Err(Over);
            }
            let leash = self.desk.begin().ok_or(Over)?;
            self.say(News::Reaching)?;
            let started = Instant::now();
            let served = Session::open(&self.host, &self.ways, self.redact, &leash)
                .and_then(|session| self.serve(session));
            // It ends without an error only when the screen does.
            let Err(error) = served else {
                return Err(Over);
            };
            if started.elapsed() >= SETTLED {
                failed = 0;
            }
            let retry = PAUSES[failed.min(PAUSES.len() - 1)];
            failed += 1;
            self.say(News::Down {
                why: error.to_string(),
                retry,
            })?;
            self.desk.pause(retry);
        }
    }

    /// Answers wishes for as long as the host does.
    fn serve(&self, mut session: Session) -> Result<(), Error> {
        let (via, history) = (session.via(), session.has_history());
        if self.say(News::Reached { via, history }).is_err() {
            return Ok(());
        }
        let probed = via == Via::Agentless;
        let (mut last_snapshot, mut last_sample) = (0, 0);
        let mut machine: Option<Machine> = None;
        // When the host is next asked how it is, and for a snapshot.
        let (mut next, mut next_snapshot) = (Instant::now(), Instant::now());
        let mut watched = Watch::Not;
        loop {
            let wish = self
                .desk
                .take(next.saturating_duration_since(Instant::now()));
            if wish.quit {
                return Ok(());
            }
            if let Err(error) = self.questions(&mut session, &wish, &machine) {
                // What broke the protocol would break it again.
                if matches!(error, Error::Io(_)) {
                    self.desk.put_back(&wish);
                }
                return Err(error);
            }
            let now = Instant::now();
            let every = match (wish.watch, probed) {
                (Watch::Not | Watch::Past, _) => {
                    (next, watched) = (now + GLANCE_EVERY, wish.watch);
                    continue;
                }
                (Watch::Glance, false) => GLANCE_EVERY,
                (Watch::Glance, true) => PROBE_GLANCE_EVERY,
                (Watch::Live, false) => ROUND_EVERY,
                (Watch::Live, true) => PROBE_EVERY,
            };
            // A question of the past is not a reason to ask this sooner.
            if wish.watch == watched && now < next {
                continue;
            }
            watched = wish.watch;
            next = now + every;
            // The figures come every second, and set the pace.
            if wish.watch == Watch::Live
                && let Some(new) = session.host_samples(last_sample, LIVE_WAIT_MS)?
                && let Some(newest) = new.samples.last()
            {
                last_sample = newest.number;
                let samples = new.samples.into_iter().map(|new| new.sample);
                if self.say(News::Samples(samples.collect())).is_err() {
                    return Ok(());
                }
            }
            if Instant::now() < next_snapshot {
                continue;
            }
            if let Some(new) = session.snapshot_after(last_snapshot, 0)? {
                next_snapshot = Instant::now() + SNAPSHOT_EVERY;
                last_snapshot = new.number;
                let moment = Moment::of_snapshot(new.snapshot);
                machine.clone_from(&moment.machine);
                if self.say(News::Now(Box::new(moment))).is_err() {
                    return Ok(());
                }
            }
            if probed {
                // From its end: a reading takes a while itself.
                next = Instant::now() + every;
            }
        }
    }

    /// Answers the questions about the past. An error ends the session;
    /// what the host refuses, or cannot be made anything of, does not, and
    /// is said.
    fn questions(
        &self,
        session: &mut Session,
        wish: &Wish,
        machine: &Option<Machine>,
    ) -> Result<(), Error> {
        if let Some(at_ms) = wish.at_ms {
            let found = refused(moment_at(session, at_ms, machine))?.map(Box::new);
            // Nobody left to hear it: the next wish is to quit.
            let _ = self.say(News::Then { at_ms, found });
        }
        if let Some(period) = wish.period {
            let found = refused(timeline(session, period))?.map(Box::new);
            let _ = self.say(News::Past { period, found });
        }
        Ok(())
    }
}

/// What the host refuses is an answer, and so is one that breaks the
/// limits; anything else is an error.
fn refused<T>(result: Result<T, Error>) -> Result<Result<T, String>, Error> {
    match result {
        Ok(found) => Ok(Ok(found)),
        Err(Error::Remote { message, .. }) => Ok(Err(message)),
        Err(Error::Invalid(why)) => Ok(Err(why)),
        Err(error) => Err(error),
    }
}

fn moment_at(
    session: &mut Session,
    at_ms: u64,
    machine: &Option<Machine>,
) -> Result<Moment, Error> {
    let point = session.at(at_ms)?;
    let beside = Beside::of(&point, machine.clone(), session);
    Moment::from_history(point, beside)
}

fn timeline(session: &mut Session, period: Period) -> Result<Timeline, Error> {
    let Period { since_ms, until_ms } = period;
    let series = session.series(Some(since_ms), Some(until_ms), POINTS)?;
    // The figures are worth showing without them.
    let mut events = refused(session.events(Some(since_ms), Some(until_ms)))?;
    if let Ok(events) = &mut events {
        events.retain(|event| (since_ms..=until_ms).contains(&event.at_ms));
        events.drain(..events.len().saturating_sub(MAX_EVENTS));
    }
    Ok(Timeline { series, events })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_last_wish_of_a_kind_counts_and_is_taken_once() {
        let desk = Desk::default();
        desk.watch(Watch::Past);
        desk.at(1);
        desk.at(2);
        let taken = desk.take(Duration::ZERO);
        assert_eq!((taken.watch, taken.at_ms), (Watch::Past, Some(2)));
        assert_eq!(desk.take(Duration::ZERO).at_ms, None);
        // Not answered: asked again, unless there is a newer question.
        desk.put_back(&taken);
        assert_eq!(desk.take(Duration::ZERO).at_ms, Some(2));
        desk.at(3);
        desk.put_back(&taken);
        assert_eq!(desk.take(Duration::ZERO).at_ms, Some(3));
        // Nor once nobody looks at the past any more.
        desk.at(4);
        desk.watch(Watch::Live);
        desk.put_back(&taken);
        assert_eq!(desk.take(Duration::ZERO).at_ms, None);
    }

    #[test]
    fn only_a_retry_cuts_a_pause_short() {
        let desk = Desk::default();
        desk.watch(Watch::Live);
        desk.at(1);
        let started = Instant::now();
        desk.pause(Duration::from_millis(50));
        assert!(started.elapsed() >= Duration::from_millis(50));
        desk.retry();
        desk.pause(Duration::from_secs(60));
        assert!(started.elapsed() < Duration::from_secs(30));
        // Once for each session.
        assert!(desk.begin().is_some());
        let started = Instant::now();
        desk.pause(Duration::from_millis(50));
        assert!(started.elapsed() >= Duration::from_millis(50));
        desk.quit();
        assert!(desk.begin().is_none());
    }

    #[test]
    fn a_wish_ends_the_wait_for_one() {
        let desk = Arc::new(Desk::default());
        let other = Arc::clone(&desk);
        let started = Instant::now();
        let waiting = thread::spawn(move || other.take(Duration::from_secs(60)).quit);
        desk.quit();
        assert!(waiting.join().unwrap());
        assert!(started.elapsed() < Duration::from_secs(30));
    }
}
