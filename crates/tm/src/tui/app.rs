// SPDX-License-Identifier: GPL-3.0-or-later
//! What the screen shows and what keys do to it, without a terminal or a
//! host: keys and news come in, and what is wanted of the hosts goes out.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use tm_analyze::diagnose::Figures;
use tm_analyze::{Around, Diagnosis, diagnose};
use tm_client::hosts::Host;
use tm_client::session::Via;
use tm_schema::{Event, HostSample};

use super::worker::{GLANCE_EVERY, News, PROBE_GLANCE_EVERY, Period, Timeline, Watch};
use crate::clock::Clock;
use crate::format::clean;
use crate::view::{self, By, Group, Moment, Proc, Waiting};

/// Host samples kept, at one a second: twice those of the shortest span,
/// so that a graph of it that ends a little ago is as fine.
const SAMPLES: usize = 600;
/// A host watched live that says nothing for so long does not answer. One
/// read by the probe takes a while for each reading, and to be reached.
const SILENCE: Duration = Duration::from_secs(10);
const PROBE_SILENCE: Duration = Duration::from_secs(45);
/// A question about the past that takes longer is no longer covered up
/// with the answer before.
const PATIENCE: Duration = Duration::from_secs(5);
/// A session that has not answered for so long is given up. The history's
/// reader has a minute for a question.
const GIVE_UP: Duration = Duration::from_secs(90);
/// The least that the clocks of a host and of this machine differ by for
/// that to be minded: less is the age of what the host said. And the most:
/// more is not a clock.
const CLOCKS_DIFFER_MS: u64 = 10_000;
const CLOCKS_AT_MOST_MS: u64 = 10 * 365 * 86_400_000;
/// How often a timeline is asked for again while the host is live: a
/// minute's summary is written once a minute.
const REFRESH: Duration = Duration::from_secs(60);
const MINUTE_MS: u64 = 60_000;
/// Longest line typed.
const MAX_TYPED: usize = 200;

/// How much time the graph covers, and how far a key moves in it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Span {
    pub name: &'static str,
    pub ms: u64,
    pub step_ms: u64,
}

pub const SPANS: [Span; 5] = [
    Span {
        name: "5 min",
        ms: 5 * MINUTE_MS,
        step_ms: 5000,
    },
    Span {
        name: "1 h",
        ms: 60 * MINUTE_MS,
        step_ms: MINUTE_MS,
    },
    Span {
        name: "6 h",
        ms: 360 * MINUTE_MS,
        step_ms: 5 * MINUTE_MS,
    },
    Span {
        name: "24 h",
        ms: 1440 * MINUTE_MS,
        step_ms: 15 * MINUTE_MS,
    },
    Span {
        name: "7 d",
        ms: 7 * 1440 * MINUTE_MS,
        step_ms: 120 * MINUTE_MS,
    },
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Graph {
    Cpu,
    Memory,
    Pressure,
    /// Each CPU's own use, at the moment shown.
    Cpus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum List {
    Processes,
    Cgroups,
    Events,
}

/// What lies over the screen, and takes the keys.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Over {
    Nothing,
    Help,
    /// The diagnosis: why the host has the status it has.
    Reasons,
    /// The line picked, in full.
    Details,
    /// The hosts, one of them under the cursor.
    Hosts(usize),
    /// A filter being typed.
    Filter(String),
    /// A time being typed, and what was wrong with it.
    Time(String, Option<String>),
}

/// How a host is doing as something to talk to.
#[derive(Debug, Clone, PartialEq)]
pub enum Link {
    Idle,
    Reaching,
    Up { via: Via, history: bool },
    Down { why: String, again: Instant },
}

/// Whether what a host last said is how it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Standing {
    /// It has not said anything yet since it was last reached.
    Reaching,
    Live,
    /// It cannot be reached, or has stopped answering.
    Lost,
}

/// An answer to a question, or why there is none.
type Found<T> = Result<Box<T>, String>;

/// A host and what is known of it.
#[derive(Debug)]
pub struct Seat {
    pub host: Host,
    /// Whether it has been wanted: only then is it reached.
    pub open: bool,
    pub link: Link,
    pub now: Option<Box<Moment>>,
    /// When this session last said how the host is; `None` before it has.
    heard: Option<Instant>,
    /// When the question about the time shown was asked, or the session
    /// last given up.
    since: Instant,
    /// How far the host's clock is ahead of the one here.
    ahead_ms: i64,
    /// How far apart its own figures are.
    host_ms: u64,
    pub samples: VecDeque<Sample>,
    /// The time asked about last that was answered.
    pub then: Option<(u64, Found<Moment>)>,
    pub past: Option<(Period, Found<Timeline>)>,
    /// The timeline asked for last, and when.
    asked: Option<(Period, Instant)>,
}

/// How far a clock that shows `there_ms` is ahead of one that shows
/// `here_ms`; 0 if that is not to be minded, as what it said may be up to
/// `age_ms` old, or cannot be.
fn ahead(there_ms: u64, here_ms: u64, age_ms: u64) -> i64 {
    let differ = there_ms.abs_diff(here_ms);
    let least = CLOCKS_DIFFER_MS.saturating_add(age_ms);
    if !(least..CLOCKS_AT_MOST_MS).contains(&differ) {
        return 0;
    }
    let differ = i64::try_from(differ).unwrap_or(0);
    if there_ms > here_ms { differ } else { -differ }
}

/// The host's own figures at one moment, for the graph.
#[derive(Debug, Clone, PartialEq)]
pub struct Sample {
    pub at_ms: u64,
    pub cpu: f64,
    pub memory_available: u64,
    pub pressure: Waiting,
}

impl From<&Sample> for Figures {
    fn from(sample: &Sample) -> Self {
        Self {
            cpu: sample.cpu,
            memory_available: sample.memory_available,
            pressure: sample.pressure.clone(),
        }
    }
}

impl From<&HostSample> for Sample {
    fn from(sample: &HostSample) -> Self {
        Self {
            at_ms: sample.taken_at_ms,
            cpu: sample.cpu.usage,
            memory_available: sample.memory.available,
            pressure: Waiting::of(&sample.pressure),
        }
    }
}

impl From<&Moment> for Sample {
    fn from(moment: &Moment) -> Self {
        Self {
            at_ms: moment.at_ms,
            cpu: moment.cpu,
            memory_available: moment.memory_available,
            pressure: moment.pressure.clone(),
        }
    }
}

impl Seat {
    /// How long it may say nothing while it is looked at each `every`.
    fn silence(&self, every: Option<Duration>) -> Duration {
        let probed = matches!(self.link, Link::Up { via, .. } if via == Via::Agentless);
        match (every, probed) {
            (None, false) => SILENCE,
            (None, true) => PROBE_SILENCE,
            (Some(every), false) => every + SILENCE,
            (Some(_), true) => PROBE_GLANCE_EVERY + PROBE_SILENCE,
        }
    }

    fn sampled(&mut self, now_ms: u64, new: impl IntoIterator<Item = Sample>) {
        for sample in new {
            self.ahead_ms = ahead(sample.at_ms, now_ms, self.host_ms);
            // The clock there may have been set back.
            if (self.samples.back()).is_some_and(|last| sample.at_ms <= last.at_ms) {
                self.samples.clear();
            }
            if self.samples.len() == SAMPLES {
                self.samples.pop_front();
            }
            self.samples.push_back(sample);
        }
    }
}

/// Something wanted of the host with this index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ask {
    Watch(usize, Watch),
    At(usize, u64),
    Period(usize, Period),
    Retry(usize),
}

/// What a line of a list stands for, so that it stays picked wherever the
/// next snapshot puts it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Key {
    Process(u32, u64),
    Cgroup(String),
}

pub struct App {
    pub clock: Clock,
    pub seats: Vec<Seat>,
    pub current: usize,
    /// The time shown; `None` for now.
    pub at_ms: Option<u64>,
    /// Where the graph ends while it shows the past.
    end_ms: u64,
    span: usize,
    pub graph: Graph,
    pub list: List,
    pub by: By,
    pub filter: String,
    pub picked: Option<Key>,
    /// The first line of the list on the screen.
    pub top: usize,
    /// Lines the list had on the screen last.
    pub room: usize,
    /// The places in the moment of what the list shows, in its order: kept
    /// from one drawing to the next, as a moment may have many.
    order: Option<Vec<usize>>,
    /// Of the moment shown, while its panel is open: kept from one drawing
    /// to the next for the same reason.
    pub diagnosis: Option<Diagnosis>,
    /// What was wrong with tm's own list of hosts.
    pub list_error: Option<String>,
    pub over: Over,
    pub quit: bool,
    asks: Vec<Ask>,
}

impl App {
    /// Of `hosts`, the first `open` are reached at once and the first is
    /// shown, now or as it was at `at_ms`.
    pub fn new(clock: Clock, hosts: Vec<Host>, open: usize, at_ms: Option<u64>) -> Self {
        let seats: Vec<Seat> = hosts
            .into_iter()
            .enumerate()
            .map(|(index, host)| Seat {
                host,
                open: index < open.max(1),
                link: Link::Idle,
                now: None,
                heard: None,
                since: Instant::now(),
                ahead_ms: 0,
                host_ms: 0,
                samples: VecDeque::new(),
                then: None,
                past: None,
                asked: None,
            })
            .collect();
        let mut app = Self {
            end_ms: clock.now_ms(),
            clock,
            seats,
            current: 0,
            at_ms: None,
            span: 0,
            graph: Graph::Cpu,
            list: List::Processes,
            by: By::Cpu,
            filter: String::new(),
            picked: None,
            top: 0,
            room: 10,
            order: None,
            diagnosis: None,
            list_error: None,
            over: Over::Nothing,
            quit: false,
            asks: Vec::new(),
        };
        for index in 1..app.seats.len() {
            if app.seats[index].open {
                app.asks.push(Ask::Watch(index, Watch::Glance));
            }
        }
        match at_ms {
            Some(at_ms) => {
                app.span = 1;
                app.go_to(at_ms);
            }
            None => app.watch(),
        }
        app
    }

    /// What is wanted since this was last called.
    pub fn asks(&mut self) -> Vec<Ask> {
        std::mem::take(&mut self.asks)
    }

    pub fn seat(&self) -> &Seat {
        &self.seats[self.current]
    }

    pub fn span(&self) -> Span {
        SPANS[self.span]
    }

    /// The time it is on the host shown.
    fn now_ms(&self) -> u64 {
        self.clock
            .now_ms()
            .saturating_add_signed(self.seat().ahead_ms)
    }

    /// Whether the host shown does not answer, now or about the past.
    pub fn lost(&self) -> bool {
        let slow = self.waiting() && self.seat().since.elapsed() >= PATIENCE;
        self.at_ms.is_none() && self.standing(self.current) == Standing::Lost
            || matches!(self.seat().link, Link::Down { .. })
            || matches!(self.seat().link, Link::Up { .. }) && slow
    }

    pub fn standing(&self, index: usize) -> Standing {
        let seat = &self.seats[index];
        let every = match index == self.current && self.at_ms.is_none() {
            true => None,
            false => Some(GLANCE_EVERY),
        };
        match (&seat.link, seat.heard) {
            (Link::Down { .. }, _) => Standing::Lost,
            (Link::Up { .. }, Some(heard)) if heard.elapsed() < seat.silence(every) => {
                Standing::Live
            }
            (Link::Up { .. }, Some(_)) => Standing::Lost,
            _ => Standing::Reaching,
        }
    }

    /// The moment shown: the newest, or that of the time asked for. While
    /// the answer is on its way, and not for long, the one before it.
    pub fn moment(&self) -> Result<Option<&Moment>, &str> {
        let seat = self.seat();
        if self.at_ms.is_none() {
            return Ok(seat.now.as_deref());
        }
        let soon = matches!(seat.link, Link::Up { .. }) && seat.since.elapsed() < PATIENCE;
        match &seat.then {
            _ if self.waiting() && !soon => Ok(None),
            Some((_, Ok(moment))) => Ok(Some(moment)),
            Some((_, Err(why))) => Err(why),
            None => Ok(seat.now.as_deref()),
        }
    }

    /// What is behind the status of the moment shown.
    fn diagnosed(&self) -> Option<Diagnosis> {
        let moment = self.moment().ok()??;
        let around = match (self.at_ms, &self.seat().past) {
            (None, _) => {
                let samples = self.seat().samples.iter();
                Around::of_samples(samples.map(|sample| (sample.at_ms, sample.into())))
            }
            // The worst of a longer step says little of how long it was.
            (Some(_), Some((_, Ok(past)))) if past.series.step_ms <= MINUTE_MS => {
                Around::of_series(&past.series)
            }
            _ => Around::default(),
        };
        Some(diagnose(moment, &around))
    }

    /// Whether the time shown is still being asked about.
    pub fn waiting(&self) -> bool {
        self.at_ms
            .is_some_and(|at_ms| self.seat().then.as_ref().is_none_or(|(of, _)| *of != at_ms))
    }

    /// The period the graph covers.
    pub fn period(&self) -> Period {
        let until_ms = match self.at_ms {
            Some(_) => self.end_ms,
            None => self.now_ms(),
        };
        Period {
            since_ms: until_ms.saturating_sub(self.span().ms),
            until_ms,
        }
    }

    /// The events of the timeline, newest first, that pass the filter.
    pub fn events(&self) -> Vec<&Event> {
        let Some((_, Ok(past))) = &self.seat().past else {
            return Vec::new();
        };
        let Ok(events) = &past.events else {
            return Vec::new();
        };
        let Period { since_ms, until_ms } = self.period();
        let filter = self.filter.to_lowercase();
        events
            .iter()
            .rev()
            .filter(|event| (since_ms..=until_ms).contains(&event.at_ms))
            .filter(|event| {
                let (kind, place) = view::event_words(event);
                kind.to_lowercase().contains(&filter) || place.to_lowercase().contains(&filter)
            })
            .collect()
    }

    /// The processes on the screen: sorted, those that pass the filter.
    pub fn processes(&self) -> Vec<&Proc> {
        match self.moment() {
            Ok(Some(moment)) => self.on_screen(&moment.processes),
            _ => Vec::new(),
        }
    }

    /// The cgroups on the screen, the same.
    pub fn cgroups(&self) -> Vec<&Group> {
        match self.moment() {
            Ok(Some(moment)) => self.on_screen(&moment.cgroups),
            _ => Vec::new(),
        }
    }

    fn on_screen<'a, T>(&self, all: &'a [T]) -> Vec<&'a T> {
        let order = self.order.as_deref().unwrap_or_default();
        (order.iter().skip(self.top).take(self.room))
            .filter_map(|at| all.get(*at))
            .collect()
    }

    /// The order of the list.
    fn arranged(&self) -> Vec<usize> {
        let Ok(Some(moment)) = self.moment() else {
            return Vec::new();
        };
        let filter = self.filter.to_lowercase();
        let (processes, cgroups) = (&moment.processes, &moment.cgroups);
        match self.list {
            List::Processes => {
                let mut order: Vec<usize> = (0..processes.len())
                    .filter(|at| filter.is_empty() || processes[*at].matches(&filter))
                    .collect();
                order.sort_by(|a, b| {
                    view::order_of_processes(&processes[*a], &processes[*b], self.by)
                });
                order
            }
            List::Cgroups => {
                let mut order: Vec<usize> = (0..cgroups.len())
                    .filter(|at| {
                        filter.is_empty() || cgroups[*at].path.to_lowercase().contains(&filter)
                    })
                    .collect();
                order.sort_by(|a, b| view::order_of_cgroups(&cgroups[*a], &cgroups[*b], self.by));
                order
            }
            List::Events => Vec::new(),
        }
    }

    /// What the line at `place` of the list stands for. Events stand for
    /// nothing that could be picked.
    fn key_of(&self, place: usize) -> Option<Key> {
        let at = *self.order.as_ref()?.get(place)?;
        let moment = self.moment().ok()??;
        match self.list {
            List::Processes => {
                let process = moment.processes.get(at)?;
                Some(Key::Process(process.pid, process.start_ticks))
            }
            List::Cgroups => Some(Key::Cgroup(moment.cgroups.get(at)?.path.clone())),
            List::Events => None,
        }
    }

    /// Where the line picked is in the list.
    fn place(&self) -> Option<usize> {
        let picked = self.picked.as_ref()?;
        let moment = self.moment().ok()??;
        self.order.as_ref()?.iter().position(|at| match picked {
            Key::Process(pid, start_ticks) => (moment.processes.get(*at))
                .is_some_and(|found| (found.pid, found.start_ticks) == (*pid, *start_ticks)),
            Key::Cgroup(path) => (moment.cgroups.get(*at)).is_some_and(|found| found.path == *path),
        })
    }

    /// Puts the list in order, if anything has changed, and returns how
    /// long it is.
    fn arrange(&mut self) -> usize {
        if self.order.is_none() {
            self.order = Some(self.arranged());
        }
        self.order.as_ref().map_or(0, Vec::len)
    }

    /// Takes news of a host.
    pub fn news(&mut self, index: usize, news: News) {
        let now_ms = self.clock.now_ms();
        let Some(seat) = self.seats.get_mut(index) else {
            return;
        };
        if index == self.current && !matches!(news, News::Samples(_) | News::Same) {
            self.diagnosis = None;
        }
        if index == self.current
            && !matches!(news, News::Samples(_) | News::Same | News::Past { .. })
        {
            self.order = None;
        }
        match news {
            News::Reaching => {
                seat.link = Link::Reaching;
                seat.heard = None;
                seat.since = Instant::now();
            }
            News::Reached {
                via,
                history,
                host_ms,
            } => {
                seat.link = Link::Up { via, history };
                seat.since = Instant::now();
                seat.host_ms = host_ms;
                // What the session before left unanswered is asked again.
                // Not what it did answer: that may be what ended it.
                let answered = seat.past.as_ref().map(|(period, _)| *period);
                if seat.asked.map(|(period, _)| period) != answered {
                    seat.asked = None;
                }
                let then = seat.then.as_ref().map(|(of, _)| *of);
                if index == self.current
                    && let Some(at_ms) = self.at_ms
                    && then != Some(at_ms)
                {
                    self.asks.push(Ask::At(index, at_ms));
                }
            }
            News::Same => seat.heard = seat.heard.map(|_| Instant::now()),
            News::Down { why, retry } => {
                seat.link = Link::Down {
                    why: clean(&why),
                    again: Instant::now() + retry,
                };
            }
            News::Now(moment) => {
                // The probe has no figures between its snapshots.
                if matches!(
                    seat.link,
                    Link::Up {
                        via: Via::Agentless,
                        ..
                    }
                ) {
                    seat.sampled(now_ms, [Sample::from(&*moment)]);
                }
                seat.now = Some(moment);
                seat.heard = Some(Instant::now());
            }
            News::Samples(samples) => {
                seat.sampled(now_ms, samples.iter().map(Sample::from));
                // The status is of a snapshot: without one it is not known.
                seat.heard = seat.heard.map(|_| Instant::now());
            }
            News::Then { at_ms, found } => seat.then = Some((at_ms, found)),
            News::Past { period, found } => seat.past = Some((period, found)),
        }
    }

    /// Asks for the timeline again when it is old or of another period.
    /// Called now and then.
    pub fn tick(&mut self) {
        self.give_up();
        let mut period = self.period();
        // Live, the same steps each time: to the minute.
        if self.at_ms.is_none() {
            period.until_ms = period.until_ms.next_multiple_of(MINUTE_MS);
            period.since_ms = period.until_ms.saturating_sub(self.span().ms);
        }
        let live = self.at_ms.is_none();
        let seat = &mut self.seats[self.current];
        if !matches!(seat.link, Link::Up { history: true, .. }) {
            return;
        }
        let old = seat.asked.is_none_or(|(asked, at)| {
            let same_length = asked.until_ms - asked.since_ms == period.until_ms - period.since_ms;
            if live && same_length && asked.until_ms <= period.until_ms {
                at.elapsed() >= REFRESH
            } else {
                asked != period
            }
        });
        if old {
            seat.asked = Some((period, Instant::now()));
            self.asks.push(Ask::Period(self.current, period));
        }
    }

    /// Ends a session that has stopped answering, or does not begin to, to
    /// begin another.
    fn give_up(&mut self) {
        let waiting = self.waiting();
        for (index, seat) in self.seats.iter_mut().enumerate() {
            if !matches!(seat.link, Link::Up { .. } | Link::Reaching) {
                continue;
            }
            let reaching = seat.link == Link::Reaching;
            let shown = index == self.current;
            let silent = match (shown, self.at_ms) {
                _ if reaching => seat.since,
                (true, Some(_)) if !waiting => continue,
                (true, Some(_)) => seat.since,
                _ => seat.heard.unwrap_or(seat.since).max(seat.since),
            };
            let every = if shown {
                Duration::ZERO
            } else {
                PROBE_GLANCE_EVERY
            };
            if silent.elapsed() >= GIVE_UP + every {
                seat.since = Instant::now();
                self.asks.push(Ask::Retry(index));
            }
        }
    }

    /// Watches the current host as the time shown wants it.
    fn watch(&mut self) {
        let index = self.current;
        self.order = None;
        self.diagnosis = None;
        let at_ms = self.at_ms;
        let seat = &mut self.seats[index];
        seat.open = true;
        seat.since = Instant::now();
        match at_ms {
            // What it was like when it was last watched is not how it is.
            None if seat.heard.is_some_and(|heard| heard.elapsed() >= SILENCE) => seat.heard = None,
            _ => {}
        }
        match self.at_ms {
            None => self.asks.push(Ask::Watch(index, Watch::Live)),
            Some(at_ms) => {
                self.asks.push(Ask::Watch(index, Watch::Past));
                self.asks.push(Ask::At(index, at_ms));
            }
        }
    }

    fn show_host(&mut self, index: usize) {
        if index == self.current || index >= self.seats.len() {
            return;
        }
        self.asks.push(Ask::Watch(self.current, Watch::Glance));
        // In the past it was not asked how it is.
        self.seats[self.current].since = Instant::now();
        self.current = index;
        self.picked = None;
        self.top = 0;
        // Of another visit to the past.
        let at_ms = self.at_ms;
        self.seats[index].then.take_if(|(of, _)| Some(*of) != at_ms);
        self.watch();
        self.tick();
    }

    /// Shows the past at `at_ms`, moving the graph if it is not on it.
    fn go_to(&mut self, at_ms: u64) {
        let now_ms = self.now_ms();
        let at_ms = at_ms.min(now_ms);
        if self.at_ms.is_none() {
            self.end_ms = now_ms;
        }
        let span_ms = self.span().ms;
        let since_ms = self.end_ms.saturating_sub(span_ms);
        if at_ms < since_ms || at_ms > self.end_ms {
            // A quarter of it on the side it came from.
            let ahead = if at_ms < since_ms {
                span_ms / 4 * 3
            } else {
                span_ms / 4
            };
            self.end_ms = at_ms.saturating_add(ahead).min(now_ms);
        }
        self.at_ms = Some(at_ms);
        self.watch();
        self.tick();
    }

    fn go_live(&mut self) {
        if self.at_ms.take().is_some() {
            // What was asked for was of the past.
            for seat in &mut self.seats {
                (seat.asked, seat.then) = (None, None);
            }
            self.watch();
            self.tick();
        }
    }

    /// Moves in time by `steps` of the span.
    fn move_by(&mut self, steps: i64) {
        let step_ms = self.span().step_ms;
        let from_ms = self.at_ms.unwrap_or_else(|| self.now_ms());
        let by_ms = step_ms.saturating_mul(steps.unsigned_abs());
        if steps < 0 {
            // To whole steps, so that keys come back to where they were.
            self.go_to(from_ms.saturating_sub(by_ms).next_multiple_of(step_ms));
        } else if self.at_ms.is_some() {
            let to_ms = from_ms.saturating_add(by_ms) / step_ms * step_ms;
            if to_ms >= self.now_ms() {
                self.go_live();
            } else {
                self.go_to(to_ms);
            }
        }
    }

    fn set_span(&mut self, span: usize) {
        if span < SPANS.len() && span != self.span {
            self.span = span;
            if let Some(at_ms) = self.at_ms {
                // Around the time shown, as far as there is time.
                let half = self.span().ms / 2;
                self.end_ms = at_ms.saturating_add(half).min(self.now_ms());
            }
            self.tick();
        }
    }

    fn show_list(&mut self, list: List) {
        if self.list != list {
            self.order = None;
            self.list = list;
            self.picked = None;
            self.top = 0;
            if list == List::Cgroups && !matches!(self.by, By::Cpu | By::Memory | By::Id) {
                self.by = By::Cpu;
            }
        }
    }

    /// Moves the pick by so many lines.
    fn pick(&mut self, by: isize) {
        if self.list == List::Events {
            let most = self.events().len().saturating_sub(self.room);
            self.top = self.top.saturating_add_signed(by).min(most);
            return;
        }
        let length = self.arrange();
        let to = match self.place() {
            Some(at) => at.saturating_add_signed(by),
            None => self.top,
        };
        self.picked = self.key_of(to.min(length.saturating_sub(1)));
        self.follow(length);
    }

    /// Keeps the line picked on the screen, and the screen within the list.
    fn follow(&mut self, length: usize) {
        let room = self.room.max(1);
        if let Some(at) = self.place() {
            self.top = self.top.clamp((at + 1).saturating_sub(room), at);
        }
        self.top = self.top.min(length.saturating_sub(room));
    }

    /// Before each drawing: `room` is how many lines of the list fit.
    pub fn fit(&mut self, room: usize) {
        if self.over != Over::Reasons {
            self.diagnosis = None;
        } else if self.diagnosis.is_none() {
            self.diagnosis = self.diagnosed();
        }
        self.room = room;
        if self.list == List::Events {
            self.top = self.top.min(self.events().len().saturating_sub(room));
        } else {
            let length = self.arrange();
            self.follow(length);
        }
    }

    fn sort_next(&mut self) {
        let orders: &[By] = match self.list {
            List::Processes => &[By::Cpu, By::Memory, By::Read, By::Write, By::Id, By::Name],
            List::Cgroups => &[By::Cpu, By::Memory, By::Id],
            List::Events => return,
        };
        let at = orders.iter().position(|by| *by == self.by).unwrap_or(0);
        self.by = orders[(at + 1) % orders.len()];
        self.order = None;
        self.top = 0;
    }

    pub fn key(&mut self, key: KeyEvent) {
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            if key.code == KeyCode::Char('c') {
                self.quit = true;
            }
            return;
        }
        match std::mem::replace(&mut self.over, Over::Nothing) {
            Over::Nothing => self.key_on_screen(key.code),
            Over::Hosts(at) => self.key_on_hosts(key.code, at),
            Over::Filter(typed) => self.key_on_filter(key.code, typed),
            Over::Time(typed, _) => self.key_on_time(key.code, typed),
            // Any key puts these away, and those that also do something
            // while they are up do that.
            over @ Over::Details => match key.code {
                KeyCode::Up | KeyCode::Down | KeyCode::Left | KeyCode::Right => {
                    self.over = over;
                    self.key_on_screen(key.code);
                }
                _ => {}
            },
            Over::Help | Over::Reasons => {}
        }
    }

    fn key_on_screen(&mut self, code: KeyCode) {
        let page = isize::try_from(self.room.max(2) - 1).unwrap_or(1);
        match code {
            KeyCode::Char('q') => self.quit = true,
            KeyCode::Char('?') | KeyCode::F(1) => self.over = Over::Help,
            KeyCode::Char('i') => self.over = Over::Reasons,
            KeyCode::Char('h') => self.over = Over::Hosts(self.current),
            KeyCode::Char('n') => self.show_host((self.current + 1) % self.seats.len()),
            KeyCode::Char('p') => {
                self.show_host((self.current + self.seats.len() - 1) % self.seats.len());
            }
            KeyCode::Char('r') if self.lost() || self.seat().link == Link::Reaching => {
                self.seats[self.current].since = Instant::now();
                self.asks.push(Ask::Retry(self.current));
            }
            KeyCode::Char('t') => self.over = Over::Time(String::new(), None),
            KeyCode::Char('l') | KeyCode::End => self.go_live(),
            KeyCode::Left => self.move_by(-1),
            KeyCode::Right => self.move_by(1),
            KeyCode::Char('[') => self.move_by(-10),
            KeyCode::Char(']') => self.move_by(10),
            KeyCode::Char('+' | '=') => self.set_span(self.span.wrapping_sub(1)),
            KeyCode::Char('-') => self.set_span(self.span + 1),
            KeyCode::Char('g') => {
                self.graph = match self.graph {
                    Graph::Cpu => Graph::Memory,
                    Graph::Memory => Graph::Pressure,
                    Graph::Pressure => Graph::Cpus,
                    Graph::Cpus => Graph::Cpu,
                }
            }
            KeyCode::Char('1') => self.show_list(List::Processes),
            KeyCode::Char('2') => self.show_list(List::Cgroups),
            KeyCode::Char('3') => self.show_list(List::Events),
            KeyCode::Tab => self.show_list(match self.list {
                List::Processes => List::Cgroups,
                List::Cgroups => List::Events,
                List::Events => List::Processes,
            }),
            KeyCode::Char('s') => self.sort_next(),
            KeyCode::Char('/') => self.over = Over::Filter(self.filter.clone()),
            KeyCode::Esc => {
                if self.picked.take().is_none() {
                    self.filter.clear();
                    self.order = None;
                }
            }
            KeyCode::Up => self.pick(-1),
            KeyCode::Down => self.pick(1),
            KeyCode::PageUp => self.pick(-page),
            KeyCode::PageDown => self.pick(page),
            KeyCode::Home => self.pick(isize::MIN),
            KeyCode::Enter if self.picked.is_some() => self.over = Over::Details,
            _ => {}
        }
    }

    fn key_on_hosts(&mut self, code: KeyCode, at: usize) {
        let last = self.seats.len() - 1;
        self.over = match code {
            KeyCode::Up => Over::Hosts(at.saturating_sub(1)),
            KeyCode::Down => Over::Hosts((at + 1).min(last)),
            KeyCode::Home => Over::Hosts(0),
            KeyCode::End => Over::Hosts(last),
            KeyCode::Enter => {
                self.show_host(at);
                Over::Nothing
            }
            _ => Over::Nothing,
        };
    }

    fn key_on_filter(&mut self, code: KeyCode, mut typed: String) {
        match code {
            KeyCode::Esc => {}
            KeyCode::Enter => {
                self.filter = typed;
                self.order = None;
                self.top = 0;
            }
            _ => {
                edit(&mut typed, code);
                self.over = Over::Filter(typed);
            }
        }
    }

    fn key_on_time(&mut self, code: KeyCode, mut typed: String) {
        match code {
            KeyCode::Esc => {}
            KeyCode::Enter if typed.trim().is_empty() => {}
            KeyCode::Enter => match self.clock.parse_at(&typed, self.now_ms()) {
                Ok(at_ms) if at_ms >= self.now_ms() => self.go_live(),
                Ok(at_ms) => self.go_to(at_ms),
                Err(wrong) => self.over = Over::Time(typed, Some(clean(&wrong))),
            },
            _ => {
                edit(&mut typed, code);
                self.over = Over::Time(typed, None);
            }
        }
    }
}

fn edit(typed: &mut String, code: KeyCode) {
    match code {
        KeyCode::Char(c) if typed.chars().count() < MAX_TYPED => typed.push(c),
        KeyCode::Backspace => {
            typed.pop();
        }
        _ => {}
    }
}

#[cfg(test)]
pub(super) mod tests {
    use jiff::tz::TimeZone;
    use ratatui::crossterm::event::KeyModifiers;
    use tm_schema::{ByteStat, EventKind, RollupPressure, Series, SeriesPoint, Stat};

    use super::*;
    use crate::view::tests::{moment, proc};

    /// 2023-11-14 22:13:20 UTC.
    pub(crate) const NOW: u64 = 1_700_000_000_000;

    pub(crate) fn ssh(name: &str) -> Host {
        Host::named(name, false).unwrap()
    }

    pub(crate) fn app(hosts: Vec<Host>) -> App {
        let mut app = App::new(Clock::standing(NOW, TimeZone::UTC), hosts, 1, None);
        for index in 0..app.seats.len() {
            app.seats[index].link = Link::Idle;
        }
        up(&mut app, 0);
        app
    }

    pub(crate) fn up(app: &mut App, index: usize) {
        let (via, history) = (Via::Recorder, true);
        let reached = News::Reached {
            via,
            history,
            host_ms: 1000,
        };
        app.news(index, reached);
    }

    /// The host's own figures at these times.
    pub(crate) fn sampled(app: &mut App, times: impl Iterator<Item = u64>) {
        let samples = times.map(|at_ms| Sample {
            at_ms,
            cpu: 0.1,
            memory_available: 0,
            pressure: Waiting::default(),
        });
        app.seats[0].sampled(NOW, samples);
    }

    /// Four CPUs, and three processes of which one uses all of one.
    pub(crate) fn busy() -> Moment {
        let mut moment = moment();
        moment.at_ms = NOW - 1000;
        moment.processes = vec![
            proc(10, "idle", Some(0.0), 1 << 20),
            proc(20, "spin", Some(1.0), 2 << 20),
            proc(30, "large", Some(0.2), 3 << 30),
        ];
        moment
    }

    pub(crate) fn press(app: &mut App, keys: &[KeyCode]) {
        for key in keys {
            app.key(KeyEvent::new(*key, KeyModifiers::NONE));
            app.fit(app.room);
        }
    }

    pub(crate) fn timeline(period: Period, step_ms: u64) -> Timeline {
        let stat = |avg: f64| Stat {
            min: 0.0,
            avg,
            max: avg * 2.0,
        };
        let bytes = |avg: u64| ByteStat {
            min: avg / 2,
            avg,
            max: avg,
        };
        let first = period.since_ms / step_ms * step_ms;
        Timeline {
            series: Series {
                schema_version: 0,
                since_ms: period.since_ms,
                until_ms: period.until_ms,
                step_ms,
                points: (first..period.until_ms)
                    .step_by(step_ms as usize)
                    .map(|at_ms| SeriesPoint {
                        at_ms,
                        samples: 12,
                        cpu_usage: stat(0.25),
                        load1: stat(1.0),
                        memory_available: bytes(4 << 30),
                        swap_used: bytes(0),
                        pressure: RollupPressure::default(),
                    })
                    .collect(),
                damaged_records: 0,
            },
            events: Ok(vec![Event {
                at_ms: period.until_ms - 60_000,
                kind: EventKind::OomKill {
                    cgroup: "/db.service".into(),
                },
            }]),
        }
    }

    #[test]
    fn left_goes_back_in_time_and_right_comes_back_to_now() {
        let mut app = app(vec![Host::Local]);
        assert_eq!(app.asks(), [Ask::Watch(0, Watch::Live)]);
        press(&mut app, &[KeyCode::Left]);
        // To whole steps of five seconds.
        assert_eq!(app.at_ms, Some(NOW - 5000));
        assert!(app.waiting());
        let asks = app.asks();
        assert_eq!(
            asks[..2],
            [Ask::Watch(0, Watch::Past), Ask::At(0, NOW - 5000)]
        );
        assert!(matches!(asks[2], Ask::Period(0, period) if period.until_ms == NOW));
        press(&mut app, &[KeyCode::Char('['), KeyCode::Right]);
        assert_eq!(app.at_ms, Some(NOW - 50_000));
        // What the past was like, once that has come.
        let mut then = busy();
        then.at_ms = NOW - 51_000;
        let found = Ok(Box::new(then));
        app.news(
            0,
            News::Then {
                at_ms: NOW - 50_000,
                found,
            },
        );
        assert!(!app.waiting());
        assert_eq!(app.moment().unwrap().unwrap().at_ms, NOW - 51_000);
        app.asks();
        press(&mut app, &[KeyCode::Char(']')]);
        assert_eq!(app.at_ms, None);
        // The graph of now is another.
        let asks = app.asks();
        assert_eq!(asks[0], Ask::Watch(0, Watch::Live));
        assert!(matches!(asks[1..], [Ask::Period(0, _)]));
        // Nothing comes after now.
        press(&mut app, &[KeyCode::Right]);
        assert_eq!((app.at_ms, app.asks()), (None, vec![]));
    }

    #[test]
    fn the_graph_moves_only_when_the_time_leaves_it() {
        let mut app = app(vec![Host::Local]);
        press(&mut app, &[KeyCode::Char('-'), KeyCode::Char('[')]);
        assert_eq!(app.period().until_ms, NOW);
        for _ in 0..6 {
            press(&mut app, &[KeyCode::Char('[')]);
        }
        let (at_ms, period) = (app.at_ms.unwrap(), app.period());
        assert!(NOW - at_ms > app.span().ms);
        assert!(period.until_ms < NOW);
        assert!((period.since_ms..period.until_ms).contains(&at_ms));
    }

    fn ago(seconds: u64) -> Instant {
        Instant::now()
            .checked_sub(Duration::from_secs(seconds))
            .unwrap()
    }

    #[test]
    fn a_host_is_live_only_while_it_says_how_it_is() {
        let mut app = app(vec![Host::Local, ssh("web")]);
        // Reached, which is not yet an answer.
        assert_eq!(app.standing(0), Standing::Reaching);
        app.news(0, News::Now(Box::new(busy())));
        assert_eq!(app.standing(0), Standing::Live);
        app.seats[0].heard = Some(ago(20));
        assert_eq!(app.standing(0), Standing::Lost);
        assert!(app.lost());
        app.asks();
        app.tick();
        assert!(!app.asks().contains(&Ask::Retry(0)));
        // Given up once, not at each look.
        (app.seats[0].heard, app.seats[0].since) = (Some(ago(100)), ago(100));
        app.tick();
        assert!(app.asks().contains(&Ask::Retry(0)));
        app.tick();
        assert_eq!(app.asks(), []);
        // By hand, only where there is something to try again.
        press(&mut app, &[KeyCode::Char('r')]);
        assert_eq!(app.asks(), [Ask::Retry(0)]);
        app.news(0, News::Now(Box::new(busy())));
        press(&mut app, &[KeyCode::Char('r')]);
        assert_eq!(app.asks(), []);
        // What it said before does not count once it is reached anew.
        app.news(0, News::Reaching);
        up(&mut app, 0);
        assert_eq!(app.standing(0), Standing::Reaching);
        // One that is only glanced at may be silent for longer.
        up(&mut app, 1);
        app.news(1, News::Now(Box::new(busy())));
        app.seats[1].heard = Some(ago(20));
        assert_eq!(app.standing(1), Standing::Live);
    }

    #[test]
    fn a_host_that_does_not_begin_to_answer_is_tried_again() {
        let mut app = app(vec![Host::Local, ssh("web")]);
        app.news(0, News::Reaching);
        app.asks();
        press(&mut app, &[KeyCode::Char('r')]);
        assert_eq!(app.asks(), [Ask::Retry(0)]);
        app.seats[0].since = ago(100);
        app.tick();
        assert_eq!(app.asks(), [Ask::Retry(0)]);
    }

    #[test]
    fn a_host_left_in_the_past_keeps_its_session() {
        let mut app = app(vec![Host::Local, ssh("web")]);
        up(&mut app, 1);
        app.news(0, News::Now(Box::new(busy())));
        press(&mut app, &[KeyCode::Left]);
        let at_ms = app.at_ms.unwrap();
        let found = Ok(Box::new(busy()));
        app.news(0, News::Then { at_ms, found });
        (app.seats[0].heard, app.seats[0].since) = (Some(ago(200)), ago(200));
        app.tick();
        press(&mut app, &[KeyCode::Char('n')]);
        assert!(!app.asks().contains(&Ask::Retry(0)));
    }

    #[test]
    fn what_a_lost_session_left_is_asked_again_and_what_it_answered_is_not() {
        let mut app = app(vec![Host::Local]);
        press(&mut app, &[KeyCode::Left]);
        let (at_ms, period) = (app.at_ms.unwrap(), app.period());
        app.asks();
        up(&mut app, 0);
        app.tick();
        assert_eq!(app.asks(), [Ask::At(0, at_ms), Ask::Period(0, period)]);
        let bad = || "not to be made sense of".to_owned();
        app.news(
            0,
            News::Then {
                at_ms,
                found: Err(bad()),
            },
        );
        app.news(
            0,
            News::Past {
                period,
                found: Err(bad()),
            },
        );
        up(&mut app, 0);
        app.tick();
        assert_eq!(app.asks(), []);
    }

    #[test]
    fn what_another_visit_to_the_past_found_is_not_shown_again() {
        let mut app = app(vec![Host::Local]);
        app.news(0, News::Now(Box::new(busy())));
        press(&mut app, &[KeyCode::Left]);
        let at_ms = app.at_ms.unwrap();
        let mut then = busy();
        then.at_ms = at_ms;
        let found = Ok(Box::new(then));
        app.news(0, News::Then { at_ms, found });
        press(&mut app, &[KeyCode::Char('l')]);
        let why = "gone".into();
        let retry = Duration::from_secs(1);
        app.news(0, News::Down { why, retry });
        press(&mut app, &[KeyCode::Char('[')]);
        assert_eq!(app.moment(), Ok(None));
        // While an answer may come, what was there covers for it; not long.
        up(&mut app, 0);
        assert!(app.moment().unwrap().is_some());
        app.seats[0].since = ago(20);
        assert_eq!(app.moment(), Ok(None));
        assert!(app.lost());
    }

    #[test]
    fn now_is_what_the_clock_of_the_host_says() {
        let mut app = app(vec![Host::Local]);
        let said = |app: &mut App, at_ms| {
            sampled(app, [at_ms].into_iter());
            let until_ms = app.period().until_ms;
            app.tick();
            until_ms
        };
        assert_eq!(said(&mut app, NOW - 3000), NOW);
        assert_eq!(said(&mut app, NOW - 360_000), NOW - 360_000);
        assert_eq!(said(&mut app, NOW + 360_000), NOW + 360_000);
        // Not a clock, but figures that are further apart.
        app.seats[0].host_ms = 60_000;
        sampled(&mut app, [NOW - 50_000].into_iter());
        assert_eq!(app.period().until_ms, NOW);
        // No clock at all.
        assert_eq!(said(&mut app, 0), NOW);
        assert_eq!(said(&mut app, u64::MAX), NOW);
    }

    #[test]
    fn a_time_typed_is_gone_to_and_a_wrong_one_is_said() {
        let mut app = app(vec![Host::Local]);
        let typed = |text: &str| -> Vec<KeyCode> {
            let keys = text.chars().map(KeyCode::Char);
            [KeyCode::Char('t')].into_iter().chain(keys).collect()
        };
        press(&mut app, &typed("noon"));
        press(&mut app, &[KeyCode::Enter]);
        assert!(matches!(&app.over, Over::Time(typed, Some(_)) if typed == "noon"));
        press(&mut app, &[KeyCode::Esc]);
        press(&mut app, &typed("22:000"));
        press(&mut app, &[KeyCode::Backspace, KeyCode::Enter]);
        assert_eq!(app.at_ms, Some(NOW - 800_000));
        assert_eq!(app.over, Over::Nothing);
        // Not taken for a key while it is typed.
        press(&mut app, &typed("q"));
        assert!(!app.quit);
    }

    #[test]
    fn a_host_is_reached_when_it_is_first_shown_at_the_time_shown() {
        let mut app = app(vec![Host::Local, ssh("web"), ssh("nas")]);
        app.asks();
        assert!(!app.seats[1].open);
        press(&mut app, &[KeyCode::Left]);
        app.asks();
        press(
            &mut app,
            &[KeyCode::Char('h'), KeyCode::Down, KeyCode::Enter],
        );
        assert_eq!(app.current, 1);
        assert_eq!(
            app.asks(),
            [
                Ask::Watch(0, Watch::Glance),
                Ask::Watch(1, Watch::Past),
                Ask::At(1, NOW - 5000)
            ]
        );
        // Its timeline is asked for once it has been reached.
        up(&mut app, 1);
        app.tick();
        assert!(matches!(app.asks()[..], [Ask::At(1, _), Ask::Period(1, _)]));
        app.tick();
        assert_eq!(app.asks(), []);
        press(&mut app, &[KeyCode::Char('n'), KeyCode::Char('n')]);
        assert_eq!(app.current, 0);
        press(&mut app, &[KeyCode::Char('p')]);
        assert_eq!(app.current, 2);
    }

    #[test]
    fn hosts_asked_for_are_all_reached_at_the_start() {
        let clock = Clock::standing(NOW, TimeZone::UTC);
        let hosts = vec![ssh("web"), ssh("nas"), Host::Local];
        let mut app = App::new(clock, hosts, 2, Some(NOW - 7_200_000));
        assert_eq!(
            app.asks(),
            [
                Ask::Watch(1, Watch::Glance),
                Ask::Watch(0, Watch::Past),
                Ask::At(0, NOW - 7_200_000)
            ]
        );
        assert!((app.period().since_ms..app.period().until_ms).contains(&(NOW - 7_200_000)));
    }

    #[test]
    fn a_line_stays_picked_wherever_the_next_snapshot_puts_it() {
        let mut app = app(vec![Host::Local]);
        app.news(0, News::Now(Box::new(busy())));
        app.fit(2);
        let order = |app: &mut App| {
            let (top, room) = (std::mem::take(&mut app.top), app.room);
            app.room = 9;
            let order: Vec<_> = app.processes().iter().map(|p| p.pid).collect();
            (app.top, app.room) = (top, room);
            order
        };
        assert_eq!(order(&mut app), [20, 30, 10]);
        press(&mut app, &[KeyCode::Down, KeyCode::Down]);
        assert_eq!(app.picked, Some(Key::Process(30, 1)));
        let mut next = busy();
        next.processes[2].cpu = Some(0.0);
        next.processes[2].memory = 0;
        app.news(0, News::Now(Box::new(next)));
        app.fit(2);
        assert_eq!(order(&mut app), [20, 10, 30]);
        assert_eq!(
            (app.picked.clone(), app.top),
            (Some(Key::Process(30, 1)), 1)
        );
        press(&mut app, &[KeyCode::Enter]);
        assert_eq!(app.over, Over::Details);
        // Gone: nothing is picked up in its place, and nothing breaks.
        app.news(0, News::Now(Box::new(moment())));
        app.fit(2);
        assert_eq!(app.top, 0);
        press(&mut app, &[KeyCode::Down, KeyCode::Esc]);
        assert_eq!(app.picked, None);
    }

    #[test]
    fn a_filter_is_for_every_list_and_goes_with_escape() {
        let mut app = app(vec![Host::Local]);
        app.news(0, News::Now(Box::new(busy())));
        press(
            &mut app,
            &[KeyCode::Char('/'), KeyCode::Char('S'), KeyCode::Char('p')],
        );
        // Not before it is all there.
        assert_eq!(app.processes().len(), 3);
        press(&mut app, &[KeyCode::Enter]);
        assert_eq!(app.processes().len(), 1);
        press(&mut app, &[KeyCode::Esc]);
        assert_eq!(app.processes().len(), 3);
        // Sorted by memory next.
        press(&mut app, &[KeyCode::Char('s')]);
        assert_eq!(app.processes()[0].pid, 30);
    }

    #[test]
    fn the_events_are_those_of_the_time_on_the_graph_newest_first() {
        let mut app = app(vec![Host::Local]);
        app.tick();
        let period = app.period();
        let mut past = timeline(period, 60_000);
        let events = past.events.as_mut().unwrap();
        let mut older = events[0].clone();
        older.at_ms -= 1000;
        events.insert(0, older);
        app.news(
            0,
            News::Past {
                period,
                found: Ok(Box::new(past)),
            },
        );
        press(&mut app, &[KeyCode::Char('3')]);
        let at: Vec<_> = app.events().iter().map(|event| event.at_ms).collect();
        assert_eq!(at, [NOW - 60_000, NOW - 61_000]);
        press(&mut app, &[KeyCode::PageDown, KeyCode::Down]);
        assert_eq!(app.top, 0);
        // Ten minutes before, neither had happened.
        press(
            &mut app,
            &[KeyCode::Char('['), KeyCode::Char('['), KeyCode::Char('[')],
        );
        press(
            &mut app,
            &[KeyCode::Char('['), KeyCode::Char('['), KeyCode::Char('[')],
        );
        press(
            &mut app,
            &[KeyCode::Char('['), KeyCode::Char('['), KeyCode::Char('[')],
        );
        press(
            &mut app,
            &[KeyCode::Char('['), KeyCode::Char('['), KeyCode::Char('[')],
        );
        assert_eq!(app.events().len(), 0);
    }

    #[test]
    fn samples_are_kept_for_ten_minutes_and_start_again_when_the_clock_steps_back() {
        let mut app = app(vec![Host::Local]);
        sampled(&mut app, (1..=700).map(|second| second * 1000));
        assert_eq!(app.seats[0].samples.len(), SAMPLES);
        assert_eq!(app.seats[0].samples[0].at_ms, 101_000);
        sampled(&mut app, [5000].into_iter());
        assert_eq!(app.seats[0].samples.len(), 1);
    }
}
