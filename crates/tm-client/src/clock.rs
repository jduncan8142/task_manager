// SPDX-License-Identifier: GPL-3.0-or-later
//! Times as a person reads and types them, in the time zone of the
//! machine the front end runs on (also for what another host recorded).

use std::time::SystemTime;

use jiff::civil::{Date, Time};
use jiff::tz::{AmbiguousOffset, TimeZone};
use jiff::{Timestamp, ZonedDateTime};
use tm_schema::when;

const LOCAL_FORMS: &str = "or a local time such as 14:05 or \"2026-11-28 14:05\"";

#[derive(Debug, Clone)]
pub struct Clock {
    zone: TimeZone,
    /// The time it is, if it is not to be asked of the system.
    fixed_ms: Option<u64>,
}

impl Clock {
    /// The system's clock and time zone.
    pub fn local() -> Self {
        Self {
            zone: TimeZone::system(),
            fixed_ms: None,
        }
    }

    /// A clock that stands still, for tests.
    pub fn standing(now_ms: u64, zone: TimeZone) -> Self {
        Self {
            zone,
            fixed_ms: Some(now_ms),
        }
    }

    /// Milliseconds since the Unix epoch.
    pub fn now_ms(&self) -> u64 {
        self.fixed_ms.unwrap_or_else(|| {
            SystemTime::UNIX_EPOCH.elapsed().map_or(0, |since| {
                u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
            })
        })
    }

    fn zoned(&self, at_ms: u64) -> Option<ZonedDateTime> {
        let at = Timestamp::from_millisecond(i64::try_from(at_ms).ok()?).ok()?;
        Some(at.to_zoned_datetime(self.zone.clone()))
    }

    /// `14:05:03`, with the date before it if that is not today's.
    pub fn show(&self, at_ms: u64) -> String {
        let Some(at) = self.zoned(at_ms) else {
            return format!("@{}", at_ms / 1000);
        };
        let today = self.zoned(self.now_ms()).map(|now| now.date());
        if today == Some(at.date()) {
            at.strftime("%H:%M:%S").to_string()
        } else {
            at.strftime("%Y-%m-%d %H:%M:%S").to_string()
        }
    }

    /// `2023-11-14T16:13:20-06:00`: said in full, for a program or a
    /// language model, and read again by [`Clock::parse`]. With the
    /// milliseconds, if there are any: history answers with the last
    /// snapshot up to a time, so the time of one, cut, leads to another.
    pub fn stamp(&self, at_ms: u64) -> String {
        self.zoned(at_ms).map_or_else(
            || format!("@{}", at_ms / 1000),
            |at| at.strftime("%Y-%m-%dT%H:%M:%S%.f%:z").to_string(),
        )
    }

    /// `14:05`.
    pub fn minute(&self, at_ms: u64) -> String {
        self.zoned(at_ms)
            .map_or_else(String::new, |at| at.strftime("%H:%M").to_string())
    }

    /// `11-14 14:05`.
    pub fn day_and_minute(&self, at_ms: u64) -> String {
        self.zoned(at_ms)
            .map_or_else(String::new, |at| at.strftime("%m-%d %H:%M").to_string())
    }

    /// Reads a time: the forms `tmcore` takes, `HH:MM[:SS]` for the last
    /// time the clock here showed that, and `YYYY-MM-DD HH:MM[:SS]`.
    pub fn parse(&self, text: &str) -> Result<u64, String> {
        self.parse_at(text, self.now_ms())
    }

    /// As [`Clock::parse`], where it is `now_ms`.
    pub fn parse_at(&self, text: &str, now_ms: u64) -> Result<u64, String> {
        let text = text.trim();
        let refused = match when::parse(text, now_ms) {
            Ok(at_ms) => return Ok(at_ms),
            Err(refused) => refused,
        };
        self.local_time(text, now_ms)
            .ok_or_else(|| format!("{refused}, {LOCAL_FORMS}"))
    }

    fn local_time(&self, text: &str, now_ms: u64) -> Option<u64> {
        let at = |date: Date, time: Time| {
            let shown = date.to_datetime(time);
            let read = || self.zone.to_ambiguous_zoned_datetime(shown);
            let ms = |at: ZonedDateTime| u64::try_from(at.timestamp().as_millisecond()).ok();
            // Shown twice, as the clocks went back: the last that has
            // been. Never shown, as they went forward: the one after.
            if let AmbiguousOffset::Fold { .. } = read().offset()
                && let Some(later) = read().later().ok().and_then(ms)
                && later <= now_ms
            {
                return Some(later);
            }
            ms(read().compatible().ok()?)
        };
        if let Some((date, time)) = text.split_once([' ', 'T']) {
            return at(Date::strptime("%Y-%m-%d", date).ok()?, time_of_day(time)?);
        }
        let time = time_of_day(text)?;
        let today = self.zoned(now_ms)?.date();
        at(today, time)
            .filter(|at_ms| *at_ms <= now_ms)
            .or_else(|| at(today.yesterday().ok()?, time))
    }
}

fn time_of_day(text: &str) -> Option<Time> {
    Time::strptime("%H:%M:%S", text)
        .or_else(|_| Time::strptime("%H:%M", text))
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 2023-11-14 16:13:20 in a zone six hours behind UTC.
    const NOW: u64 = 1_700_000_000_000;

    fn clock() -> Clock {
        Clock::standing(NOW, TimeZone::fixed(jiff::tz::offset(-6)))
    }

    #[test]
    fn times_are_shown_in_the_zone_with_the_date_if_not_today() {
        assert_eq!(clock().show(NOW), "16:13:20");
        assert_eq!(clock().show(NOW - 86_400_000), "2023-11-13 16:13:20");
        assert_eq!(clock().minute(NOW), "16:13");
        assert_eq!(clock().stamp(NOW), "2023-11-14T16:13:20-06:00");
        assert_eq!(clock().parse(&clock().stamp(NOW)), Ok(NOW));
        assert_eq!(clock().stamp(NOW + 70), "2023-11-14T16:13:20.07-06:00");
        assert_eq!(clock().parse(&clock().stamp(NOW + 70)), Ok(NOW + 70));
        assert!(clock().stamp(u64::MAX).starts_with('@'));
        // Past what a date can be: still something, and no panic.
        assert!(clock().show(u64::MAX).starts_with('@'));
    }

    #[test]
    fn local_times_are_the_last_that_was() {
        let clock = clock();
        assert_eq!(clock.parse("16:13:20"), Ok(NOW));
        assert_eq!(clock.parse("16:13"), Ok(NOW - 20_000));
        // Not yet today: yesterday's.
        assert_eq!(clock.parse("16:14"), Ok(NOW + 40_000 - 86_400_000));
        assert_eq!(clock.parse("2023-11-14 16:13"), Ok(NOW - 20_000));
        assert_eq!(clock.parse("2023-11-13T16:13:20"), Ok(NOW - 86_400_000));
        // The forms with a zone, or none needed, are as in tmcore.
        assert_eq!(clock.parse("2023-11-14T22:13:20Z"), Ok(NOW));
        assert_eq!(clock.parse("5m ago"), Ok(NOW - 300_000));
    }

    #[test]
    fn a_time_the_clock_showed_twice_is_the_last_of_the_two_that_has_been() {
        // 2023-11-05: at 2:00 (07:00 UTC) the clocks went back to 1:00.
        const TURNED: u64 = 1_699_167_600_000;
        const MINUTE: u64 = 60_000;
        let parse = |now_ms| {
            let zone = TimeZone::posix("CST6CDT,M3.2.0,M11.1.0").unwrap();
            Clock::standing(now_ms, zone).parse("01:30").unwrap()
        };
        assert_eq!(parse(TURNED + 45 * MINUTE), TURNED + 30 * MINUTE);
        // Before it is 1:30 again, it is the first.
        assert_eq!(parse(TURNED + 15 * MINUTE), TURNED - 30 * MINUTE);
    }

    #[test]
    fn what_is_not_a_time_is_refused_with_every_form() {
        for bad in ["", "noon", "25:00", "2023-11-31 10:00", "14:05 ago", "1405"] {
            let error = clock().parse(bad).unwrap_err();
            assert!(error.contains("14:05"), "{bad:?} gave {error}");
            assert!(error.contains("5m ago"), "{bad:?} gave {error}");
        }
    }
}
