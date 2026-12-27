// SPDX-License-Identifier: GPL-3.0-or-later
//! Asks a host for what [`tm_analyze`] needs to say why it is slow, or
//! was. It is worked out here and not by the host, so that every host is
//! judged by the same rules, whichever way it is reached and however old
//! its tmcore is.

use tm_analyze::moment::{Beside, Machine, Moment};
use tm_analyze::status::Status;
use tm_analyze::{Around, Diagnosis, diagnose};
use tm_schema::{Event, EventKind, HistoryPoint};

use crate::Error;
use crate::session::Session;

const MINUTE_MS: u64 = 60_000;
/// How far from the time asked about something wrong is looked for, if
/// nothing was then: "at 14:05" is what a person remembers of 14:07.
const NEAR_MS: u64 = 5 * MINUTE_MS;
/// How far to each side it is looked at how long something lasted.
const AROUND_MS: u64 = 30 * MINUTE_MS;
/// Most minutes looked into for what was wrong in them.
const MINUTES: usize = 3;
/// Enough for each of those minutes to be a step of its own.
const POINTS: u32 = 64;

impl Session {
    /// The host as it was at `at_ms`, with what a summary leaves out: the
    /// kills of its minute, and the machine unless it is `known`. What of
    /// that cannot be had is left out, rather than the summary with it.
    pub fn moment_at(&mut self, at_ms: u64, known: Option<Machine>) -> Result<Moment, Error> {
        let point = self.at(at_ms)?;
        let beside = self.beside(&point, known);
        moment_of(point, beside)
    }

    /// What goes beside `point`: nothing for a snapshot.
    pub fn beside(&mut self, point: &HistoryPoint, known: Option<Machine>) -> Beside {
        let Some(rollup) = point.rollup.as_ref().filter(|_| point.snapshot.is_none()) else {
            return Beside::default();
        };
        let machine = known.or_else(|| Moment::of_snapshot(self.snapshot().ok()?).machine);
        let events = self.events(Some(rollup.start_ms), Some(rollup.end_ms));
        Beside::new(machine, events.unwrap_or_default(), rollup)
    }

    /// Why the host is as it is now, or as it was at `at_ms`. If nothing
    /// was wrong or recorded then, but was within five minutes of it, that
    /// is explained, and [`Diagnosis::asked_ms`] says so.
    pub fn why(&mut self, at_ms: Option<u64>) -> Result<Diagnosis, Error> {
        let Some(at_ms) = at_ms else {
            let moment = Moment::of_snapshot(self.snapshot()?);
            let samples = self.host_samples(0, 0)?.map(|kept| kept.samples);
            let samples = samples.iter().flatten().map(|kept| &kept.sample);
            let around =
                Around::of_samples(samples.map(|sample| (sample.taken_at_ms, sample.into())));
            return Ok(diagnose(&moment, &around));
        };
        // Nothing may have been recorded just then, after a crash say.
        let moment = refused(self.moment_at(at_ms, None))?;
        let (since, until) = around(at_ms, AROUND_MS);
        // How long it lasted is worth less than what it was.
        let around = match refused(self.series(since, until, POINTS))? {
            Ok(series) => Around::of_series(&series),
            Err(_) => Around::default(),
        };
        let machine = match &moment {
            Ok(moment) => moment.machine.clone(),
            Err(_) => {
                refused(self.snapshot())?.map_or(None, |now| Moment::of_snapshot(now).machine)
            }
        };
        let found = moment.map(|moment| diagnose(&moment, &around));
        // What was wrong then is the answer, even if who did it is not
        // known; only another look at the same trouble can be better.
        let mut wanted = None;
        if let Ok(found) = &found
            && found.status != Status::Ok
        {
            if found.explains() || found.summary {
                return Ok(found.clone());
            }
            wanted = found.findings.first().cloned();
        }
        for near_ms in self.trouble_near(at_ms, &around, &machine)? {
            // The machine has not changed since.
            let Ok(moment) = refused(self.moment_at(near_ms, machine.clone()))? else {
                continue;
            };
            let mut near = diagnose(&moment, &around);
            let better = match &wanted {
                None => near.status != Status::Ok,
                Some(wanted) => {
                    let lasted = wanted.lasted.as_ref();
                    lasted.is_some_and(|it| (it.from_ms..=it.to_ms).contains(&moment.at_ms))
                        && (near.findings.iter())
                            .any(|finding| finding.kind == wanted.kind && finding.explained())
                }
            };
            if better {
                near.asked_ms = Some(at_ms);
                return Ok(near);
            }
        }
        found
    }

    /// Times near `at_ms` at which something may have been wrong, the
    /// nearest first.
    fn trouble_near(
        &mut self,
        at_ms: u64,
        around: &Around,
        machine: &Option<Machine>,
    ) -> Result<Vec<u64>, Error> {
        let (since, until) = self::around(at_ms, NEAR_MS);
        let near = |found_ms: u64| found_ms.abs_diff(at_ms) <= NEAR_MS;
        let events = refused(self.events(since, until))?.unwrap_or_default();
        let nearest = |wanted: &dyn Fn(&Event) -> bool| {
            (events.iter())
                .filter(|event| near(event.at_ms) && wanted(event))
                .map(|event| event.at_ms)
                .min_by_key(|event_ms| event_ms.abs_diff(at_ms))
        };
        let total = machine.as_ref().map(|machine| machine.memory_total);
        // Each with how far off it is.
        let mut times: Vec<(u64, u64)> = Vec::new();
        let minutes = around.troubles(at_ms, total).into_iter();
        let minutes = minutes.filter(|(from_ms, to_ms)| near(*from_ms) || near(*to_ms));
        for (from_ms, to_ms) in minutes.take(MINUTES) {
            let far = (from_ms.saturating_sub(at_ms)).max(at_ms.saturating_sub(to_ms));
            // When it began, if it did in that minute, is known best.
            let began = nearest(&|event| {
                let of_host = matches!(event.kind, EventKind::PressureHigh { cgroup: None, .. });
                of_host && (from_ms..=to_ms).contains(&event.at_ms)
            });
            let tried = began.into_iter().chain([from_ms.midpoint(to_ms), to_ms]);
            times.extend(tried.map(|time| (far, time)));
        }
        let kill = nearest(&|event| matches!(event.kind, EventKind::OomKill { .. }));
        times.extend(kill.map(|kill_ms| (kill_ms.abs_diff(at_ms), kill_ms)));
        // Stable: in the order above for one minute.
        times.sort_by_key(|(far, _)| *far);
        // An older tmcore answers to the second: with the last snapshot
        // before the one an event came with, if it is not asked for the
        // next.
        let times = times.into_iter();
        let mut times: Vec<u64> = times
            .map(|(_, time)| time.div_ceil(1000).saturating_mul(1000))
            .collect();
        times.dedup();
        Ok(times)
    }
}

/// An answer from history, as a moment.
pub fn moment_of(point: HistoryPoint, beside: Beside) -> Result<Moment, Error> {
    Moment::from_history(point, beside)
        .ok_or_else(|| Error::Invalid("history answered with nothing".into()))
}

fn around(at_ms: u64, by_ms: u64) -> (Option<u64>, Option<u64>) {
    let since = at_ms.saturating_sub(by_ms);
    (Some(since), Some(at_ms.saturating_add(by_ms)))
}

/// What the host refuses or does not know is an answer; a session that is
/// of no more use is an error.
fn refused<T>(answer: Result<T, Error>) -> Result<Result<T, Error>, Error> {
    match answer {
        Err(error) if !matches!(error, Error::Remote { .. }) => Err(error),
        answer => Ok(answer),
    }
}
