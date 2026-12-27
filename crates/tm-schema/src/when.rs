// SPDX-License-Identifier: GPL-3.0-or-later
//! Parses the time given to `--at` and the like.

const FORMS: &str = "use \"now\", \"5m ago\" (s, m, h or d), \"@<unix seconds>\", \
or an RFC 3339 time with an offset such as 2026-11-28T21:05:00-06:00";

/// Turns `text` into milliseconds since the Unix epoch. `now_ms` anchors the
/// relative forms.
pub fn parse(text: &str, now_ms: u64) -> Result<u64, String> {
    let text = text.trim();
    let parsed = if text.eq_ignore_ascii_case("now") {
        Some(now_ms)
    } else if let Some(age) = text.strip_suffix("ago") {
        ago(age.trim()).map(|age_ms| now_ms.saturating_sub(age_ms))
    } else if let Some(seconds) = text.strip_prefix('@') {
        let (seconds, millis) = match seconds.split_once('.') {
            Some((seconds, fraction)) => (seconds, millis(fraction)),
            None => (seconds, Some(0)),
        };
        seconds
            .parse::<u64>()
            .ok()
            .and_then(|seconds| seconds.checked_mul(1000)?.checked_add(millis?))
    } else {
        rfc3339(text)
    };
    parsed.ok_or_else(|| format!("cannot read {text:?} as a time: {FORMS}"))
}

/// `5m`, `90 s`, `2h`, `1d` as milliseconds.
fn ago(text: &str) -> Option<u64> {
    let unit = text.chars().last()?;
    let count: u64 = text[..text.len() - unit.len_utf8()].trim().parse().ok()?;
    let unit_ms = match unit {
        's' => 1000,
        'm' => 60_000,
        'h' => 3_600_000,
        'd' => 86_400_000,
        _ => return None,
    };
    count.checked_mul(unit_ms)
}

/// `YYYY-MM-DDTHH:MM[:SS[.fraction]]` followed by `Z` or `+HH:MM`. A time
/// without an offset is refused instead of guessing a time zone.
fn rfc3339(text: &str) -> Option<u64> {
    let (date, rest) = text.split_once(['T', 't', ' '])?;
    let offset_at = rest.rfind(['Z', 'z', '+', '-'])?;
    let (time, offset) = rest.split_at(offset_at);

    let mut date = date.splitn(3, '-');
    let year = number(date.next()?, 4)?;
    let month = number(date.next()?, 2)?;
    let day = number(date.next()?, 2)?;

    let (time, millis) = match time.split_once('.') {
        Some((time, fraction)) => (time, millis(fraction)?),
        None => (time, 0),
    };
    let mut time = time.splitn(3, ':');
    let hour = number(time.next()?, 2)?;
    let minute = number(time.next()?, 2)?;
    let second = time.next().map_or(Some(0), |second| number(second, 2))?;

    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let days_in_month = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return None,
    };
    if year < 1970 || day == 0 || day > days_in_month || hour > 23 || minute > 59 || second > 59 {
        return None;
    }

    let offset_minutes = match offset {
        "Z" | "z" => 0,
        _ => {
            let (hours, minutes) = offset[1..].split_once(':')?;
            let (hours, minutes) = (number(hours, 2)?, number(minutes, 2)?);
            if hours > 23 || minutes > 59 {
                return None;
            }
            let magnitude = (hours * 60 + minutes) as i64;
            if offset.starts_with('-') {
                -magnitude
            } else {
                magnitude
            }
        }
    };

    let seconds = days_from_epoch(year as i64, month as i64, day as i64) * 86_400
        + (hour * 3600 + minute * 60 + second) as i64
        - offset_minutes * 60;
    u64::try_from(seconds)
        .ok()?
        .checked_mul(1000)?
        .checked_add(millis)
}

/// The digits after a point, as milliseconds: the first three count.
fn millis(fraction: &str) -> Option<u64> {
    if fraction.is_empty() || !fraction.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let padded: String = fraction.chars().chain("00".chars()).take(3).collect();
    padded.parse().ok()
}

/// An unsigned number of exactly `digits` ASCII digits.
fn number(text: &str, digits: usize) -> Option<u64> {
    (text.len() == digits && text.bytes().all(|byte| byte.is_ascii_digit()))
        .then(|| text.parse().ok())?
}

/// Days from 1970-01-01 to the given date in the proleptic Gregorian
/// calendar (Howard Hinnant's `days_from_civil`).
fn days_from_epoch(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year.rem_euclid(400);
    let month_from_march = (month + 9) % 12;
    let day_of_year = (153 * month_from_march + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_800_000_000_000;

    #[test]
    fn relative_times_count_back_from_now() {
        assert_eq!(parse("now", NOW), Ok(NOW));
        assert_eq!(parse("90s ago", NOW), Ok(NOW - 90_000));
        assert_eq!(parse("5m ago", NOW), Ok(NOW - 300_000));
        assert_eq!(parse(" 2 h ago ", NOW), Ok(NOW - 7_200_000));
        assert_eq!(parse("1d ago", NOW), Ok(NOW - 86_400_000));
        assert_eq!(parse("0s ago", NOW), Ok(NOW));
        // Further back than the epoch clamps to it.
        assert_eq!(parse("99999999d ago", NOW), Ok(0));
    }

    #[test]
    fn unix_seconds() {
        assert_eq!(parse("@1700000000", NOW), Ok(1_700_000_000_000));
        assert_eq!(parse("@0", NOW), Ok(0));
        assert_eq!(parse("@1700000000.07", NOW), Ok(1_700_000_000_070));
        for bad in ["@1.", "@.5", "@1.x", "@1.5.5"] {
            assert!(parse(bad, NOW).is_err(), "{bad}");
        }
    }

    #[test]
    fn rfc3339_times_with_an_offset() {
        // 2023-11-14T22:13:20Z is 1,700,000,000 seconds after the epoch.
        assert_eq!(parse("2023-11-14T22:13:20Z", NOW), Ok(1_700_000_000_000));
        assert_eq!(parse("2023-11-14t22:13:20z", NOW), Ok(1_700_000_000_000));
        assert_eq!(parse("2023-11-14 22:13:20Z", NOW), Ok(1_700_000_000_000));
        assert_eq!(
            parse("2023-11-14T16:13:20-06:00", NOW),
            Ok(1_700_000_000_000)
        );
        assert_eq!(
            parse("2023-11-15T03:43:20+05:30", NOW),
            Ok(1_700_000_000_000)
        );
        assert_eq!(
            parse("2023-11-14T22:13:20.250Z", NOW),
            Ok(1_700_000_000_250)
        );
        assert_eq!(parse("2023-11-14T22:13:20.5Z", NOW), Ok(1_700_000_000_500));
        assert_eq!(
            parse("2023-11-14T22:13:20.123456Z", NOW),
            Ok(1_700_000_000_123)
        );
        assert_eq!(parse("2023-11-14T22:13Z", NOW), Ok(1_699_999_980_000));
        assert_eq!(parse("1970-01-01T00:00:00Z", NOW), Ok(0));
        assert_eq!(parse("2024-02-29T00:00:00Z", NOW), Ok(1_709_164_800_000));
        assert_eq!(parse("2000-03-01T00:00:00Z", NOW), Ok(951_868_800_000));
    }

    #[test]
    fn anything_else_is_refused_with_the_accepted_forms() {
        for bad in [
            "",
            "yesterday",
            "5 minutes ago",
            "5x ago",
            "ago",
            "-5m ago",
            "@",
            "@-1",
            "@12.x",
            "@99999999999999999999",
            "2023-11-14",
            "2023-11-14T22:13:20",
            "22:13",
            "2023-13-14T22:13:20Z",
            "2023-02-29T00:00:00Z",
            "2023-11-31T00:00:00Z",
            "2023-11-00T00:00:00Z",
            "2023-11-14T24:00:00Z",
            "2023-11-14T22:60:00Z",
            "2023-11-14T22:13:60Z",
            "2023-11-14T22:13:20+25:00",
            "2023-11-14T22:13:20+0530",
            "2023-11-14T22:13:20.Z",
            "2023-11-14T22:13:20.x5Z",
            "1969-12-31T23:59:59Z",
            "1970-01-01T00:00:00+01:00",
            "23-11-14T22:13:20Z",
            "2023-1-14T22:13:20Z",
            "２０２３-11-14T22:13:20Z",
        ] {
            let error = parse(bad, NOW).unwrap_err();
            assert!(error.contains("5m ago"), "{bad:?} gave {error}");
        }
    }
}
