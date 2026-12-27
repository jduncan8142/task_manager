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
    /// was wrong then, or not much of it can be seen, but was within five
    /// minutes of it, that is explained, and [`Diagnosis::asked_ms`] says
    /// so.
    pub fn why(&mut self, at_ms: Option<u64>) -> Result<Diagnosis, Error> {
        let Some(at_ms) = at_ms else {
            let moment = Moment::of_snapshot(self.snapshot()?);
            let samples = self.host_samples(0, 0)?.map(|kept| kept.samples);
            let samples = samples.iter().flatten().map(|kept| &kept.sample);
            let around =
                Around::of_samples(samples.map(|sample| (sample.taken_at_ms, sample.into())));
            return Ok(diagnose(&moment, &around));
        };
        let moment = self.moment_at(at_ms, None)?;
        let (since, until) = around(at_ms, AROUND_MS);
        // How long it lasted is worth less than what it was.
        let around = match optional(self.series(since, until, POINTS))? {
            Some(series) => Around::of_series(&series),
            None => Around::default(),
        };
        let found = diagnose(&moment, &around);
        if found.explains() {
            return Ok(found);
        }
        for near_ms in self.trouble_near(at_ms, &around, &moment)? {
            // The machine has not changed since.
            let Some(moment) = optional(self.moment_at(near_ms, moment.machine.clone()))? else {
                continue;
            };
            let mut near = diagnose(&moment, &around);
            if near.explains() || (found.status == Status::Ok && near.status != Status::Ok) {
                near.asked_ms = Some(at_ms);
                return Ok(near);
            }
        }
        Ok(found)
    }

    /// Times near `at_ms` at which something may have been wrong, the
    /// likeliest and nearest first.
    fn trouble_near(
        &mut self,
        at_ms: u64,
        around: &Around,
        moment: &Moment,
    ) -> Result<Vec<u64>, Error> {
        let (since, until) = self::around(at_ms, NEAR_MS);
        let near = |found_ms: u64| found_ms.abs_diff(at_ms) <= NEAR_MS;
        let events = optional(self.events(since, until))?.unwrap_or_default();
        let nearest = |wanted: &dyn Fn(&Event) -> bool| {
            (events.iter())
                .filter(|event| near(event.at_ms) && wanted(event))
                .map(|event| event.at_ms)
                .min_by_key(|event_ms| event_ms.abs_diff(at_ms))
        };
        let total = moment.machine.as_ref().map(|machine| machine.memory_total);
        let minute = around
            .nearest_trouble(at_ms, total)
            .filter(|(from_ms, to_ms)| near(*from_ms) || near(*to_ms));
        let mut times = Vec::new();
        if let Some((from_ms, to_ms)) = minute {
            // When it began, if it did in that minute, is known best.
            times.extend(nearest(&|event| {
                let of_host = matches!(event.kind, EventKind::PressureHigh { cgroup: None, .. });
                of_host && (from_ms..=to_ms).contains(&event.at_ms)
            }));
            times.extend([from_ms.midpoint(to_ms), to_ms]);
        }
        if let Some(kill_ms) = nearest(&|event| matches!(event.kind, EventKind::OomKill { .. })) {
            let nearer = minute.is_none_or(|(from_ms, to_ms)| {
                let of_minute = from_ms.abs_diff(at_ms).min(to_ms.abs_diff(at_ms));
                kill_ms.abs_diff(at_ms) < of_minute
            });
            let place = if nearer { 0 } else { times.len() };
            times.insert(place, kill_ms);
        }
        // History answers to the second: with the last snapshot before the
        // one an event came with, if it is not asked for the next.
        for time in &mut times {
            *time = time.div_ceil(1000).saturating_mul(1000);
        }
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

/// `None` for what the host refuses or does not know.
fn optional<T>(answer: Result<T, Error>) -> Result<Option<T>, Error> {
    match answer {
        Ok(answer) => Ok(Some(answer)),
        Err(Error::Remote { .. }) => Ok(None),
        Err(error) => Err(error),
    }
}
