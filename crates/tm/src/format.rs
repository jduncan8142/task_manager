// SPDX-License-Identifier: GPL-3.0-or-later
//! Numbers and text as they are shown.

use tm_analyze::figures::{MAXED, MORE_THAN_ONE};
pub use tm_analyze::figures::{bytes, number, percent, share};
use tm_schema::text::printable;
use unicode_width::UnicodeWidthChar;

/// `5 s`, `1.5 s`, `3 min`, `2 h 5 min`, `6 d 4 h`.
pub fn duration(ms: u64) -> String {
    let (seconds, minutes) = (ms / 1000, ms / 60_000);
    match minutes {
        0 if ms < 10_000 && ms % 1000 >= 50 => format!("{:.1} s", ms as f64 / 1000.0),
        0..2 => format!("{seconds} s"),
        2..60 => format!("{minutes} min"),
        60..1440 => format!("{} h {} min", minutes / 60, minutes % 60),
        _ => format!("{} d {} h", minutes / 1440, minutes % 1440 / 60),
    }
}

/// Most characters in a row that take no column: more marks than any
/// script puts on one letter. A terminal may stack them over its other
/// lines.
const MAX_MARKS: usize = 4;

/// Text of a host with everything escaped that is not simply seen.
pub fn clean(text: &str) -> String {
    let text = printable(text);
    if text.is_ascii() {
        return text;
    }
    let mut clean = String::with_capacity(text.len());
    let mut marks = 0;
    for c in text.chars() {
        marks = if c.width() == Some(0) { marks + 1 } else { 0 };
        if marks > MAX_MARKS || (marks > 0 && clean.is_empty()) {
            clean.extend(c.escape_unicode());
        } else {
            clean.push(c);
        }
    }
    clean
}

/// Columns `text` takes at most: its characters one by one, as a terminal
/// need not draw those that belong together in fewer.
pub fn width(text: &str) -> usize {
    text.chars().map(|c| c.width().unwrap_or(0)).sum()
}

/// `text` cut to `most` columns, with an ellipsis if it was longer.
pub fn clip(text: &str, most: usize) -> String {
    if width(text) <= most {
        return text.to_owned();
    }
    let mut cut = String::new();
    let mut used = 0;
    for c in text.chars() {
        let wide = c.width().unwrap_or(0);
        // One column is the ellipsis'.
        if used + wide + 1 > most {
            break;
        }
        used += wide;
        cut.push(c);
    }
    if most > 0 {
        cut.push('…');
    }
    cut
}

/// `text` cut to `most` columns in its middle, for a path: its end says
/// the most.
pub fn clip_middle(text: &str, most: usize) -> String {
    if width(text) <= most {
        return text.to_owned();
    }
    let start = clip(text, most / 3);
    let mut room = most.saturating_sub(width(&start));
    let mut from = text.len();
    for (at, c) in text.char_indices().rev() {
        let wide = c.width().unwrap_or(0);
        if wide > room {
            break;
        }
        room -= wide;
        from = at;
    }
    start + &text[from..]
}

/// A process's or cgroup's CPU use, given as a fraction of one CPU, for a
/// machine of `cpus`: the share of the whole machine, and beside it the
/// CPUs' worth where that is more than one, or `!` where one CPU is all
/// it is using (a thread that cannot go faster).
pub fn cpu(of_one: Option<f64>, cpus: Option<u32>) -> (String, String) {
    let Some(of_one) = of_one else {
        return ("-".into(), String::new());
    };
    let worth = number(of_one, 1);
    match cpus.filter(|cpus| *cpus > 0) {
        None => ("-".into(), worth),
        Some(cpus) => {
            let beside = if of_one >= MORE_THAN_ONE {
                worth
            } else if of_one >= MAXED && cpus > 1 {
                "!".into()
            } else {
                String::new()
            };
            (percent(of_one / f64::from(cpus)), beside)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marks_are_not_heaped_on_a_letter() {
        assert_eq!(clean("Tie\u{302}\u{301}ng"), "Tie\u{302}\u{301}ng");
        let heap = clean(&format!("a{}", "\u{301}".repeat(500)));
        assert_eq!(heap.matches('\u{301}').count(), MAX_MARKS);
        // Nor on what stands before the text.
        assert!(clean("\u{301}a").is_ascii());
        assert!(!clean("a\u{34f}\u{2800}").contains(['\u{34f}', '\u{2800}']));
    }

    #[test]
    fn numbers_that_cannot_be_take_no_more_room_than_others() {
        assert_eq!(percent(1e300), ">999%");
        assert_eq!(percent(-1e300), "0.0%");
        assert_eq!(number(1e300, 2), ">999999");
        assert_eq!(number(1.25, 2), "1.25");
        assert_eq!(cpu(Some(1e300), Some(4)).1, ">999999");
    }

    #[test]
    fn durations_are_in_the_units_that_matter() {
        assert_eq!(duration(5000), "5 s");
        assert_eq!(duration(1480), "1.5 s");
        assert_eq!(duration(90_000), "90 s");
        assert_eq!(duration(180_000), "3 min");
        assert_eq!(duration(7_500_000), "2 h 5 min");
        assert_eq!(duration(532_800_000), "6 d 4 h");
    }

    #[test]
    fn text_is_cut_by_columns_not_by_characters() {
        assert_eq!(clip("abcdef", 6), "abcdef");
        assert_eq!(clip("abcdef", 4), "abc…");
        // Each of these takes two columns.
        assert_eq!(clip("名名名", 4), "名…");
        assert_eq!(clip("abc", 0), "");
        // Lam and alef, which may be drawn as one.
        assert_eq!(width("\u{644}\u{627}"), 2);
        assert_eq!(clip_middle("/a/long/path/leaf", 9), "/a…h/leaf");
        assert_eq!(clip_middle("名名名名名名", 7), "…名名名");
        assert_eq!(clip_middle("abc", 0), "");
    }

    #[test]
    fn cpu_is_of_the_whole_machine_with_the_cpus_beside_it() {
        let shown = |of_one, cpus| {
            let (share, beside) = cpu(Some(of_one), cpus);
            format!("{share}|{beside}")
        };
        assert_eq!(shown(0.5, Some(4)), "12.5%|");
        assert_eq!(shown(1.0, Some(4)), "25.0%|!");
        assert_eq!(shown(2.0, Some(4)), "50.0%|2.0");
        // The one CPU of a machine is the machine.
        assert_eq!(shown(1.0, Some(1)), "100.0%|");
        assert_eq!(shown(0.5, None), "-|0.5");
        assert_eq!(cpu(None, Some(4)).0, "-");
    }
}
