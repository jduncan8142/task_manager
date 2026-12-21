// SPDX-License-Identifier: GPL-3.0-or-later
//! The recorder's own footprint budget: when it spends more of a CPU than
//! it is allowed, it samples less often until it fits again.
//!
//! A monitor that costs a crowded machine more than it is worth is a
//! problem of its own. The cost of a sample grows with the number of
//! processes and cgroups, which whoever runs them decides, so a budget is
//! the only bound that holds whatever the machine looks like. What it
//! changes is how often the tiers come round, never what a sample holds:
//! each snapshot and host sample says the window it covers
//! (`interval_ms`), so a reader sees a stretched interval as one.
//!
//! Only snapshots are stretched. What a host sample costs does not grow
//! with what others run, so stretching it would give up the second-by-
//! second figures for almost nothing.

use std::time::Duration;

/// The longest a stretched snapshot interval gets: a minute, so that every
/// minute of history still has a snapshot and a summary.
pub const SNAPSHOT_CEILING: Duration = Duration::from_secs(60);

/// How long the recorder's processor time is averaged over before the
/// budget is checked: long enough that one slow sample (a burst of new
/// processes, a cold cache) does not count as a habit.
pub const WINDOW: Duration = Duration::from_secs(60);
/// The highest level of back-off: snapshots eight times as far apart
/// (twice at level 1, four times at 2).
pub const MAX_LEVEL: u32 = 3;

/// Whether the recorder is within its budget, and how far it has backed
/// off.
#[derive(Debug)]
pub struct Budget {
    /// Share of one CPU allowed, averaged over [`WINDOW`]. Zero is no
    /// budget.
    share: f64,
    /// The start of the window: its time and the processor time then.
    start: Option<(Duration, Duration)>,
    /// How far it has backed off: intervals are `2^level` times as long.
    level: u32,
    /// The highest level that still changes anything.
    max_level: u32,
}

/// What a check found.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Check {
    /// The share of one CPU used over the window just ended.
    pub used: f64,
    /// The level before and after.
    pub was: u32,
    pub now: u32,
}

impl Budget {
    /// A budget of `share` of one CPU (0.01 is 1%; 0 for none) for a
    /// recorder that takes a snapshot every `interval`. It backs off only
    /// as far as stretching still lengthens the interval: not at all for
    /// one of [`SNAPSHOT_CEILING`] or more.
    pub fn new(share: f64, interval: Duration) -> Self {
        let max_level = (0..MAX_LEVEL)
            .find(|level| interval * (1 << level) >= SNAPSHOT_CEILING)
            .unwrap_or(MAX_LEVEL);
        Self {
            share,
            start: None,
            level: 0,
            max_level,
        }
    }

    /// By how much the intervals are stretched now.
    pub fn factor(&self) -> u32 {
        1 << self.level
    }

    /// Notes the time (on a monotonic clock) and the processor time the
    /// recorder has used so far. At the first call a [`WINDOW`] or more
    /// after the last check, checks the time since then: one level more back-off if it used
    /// more than its share, one less if it used under half of it (so that
    /// it does not swing between two levels whose costs straddle the
    /// share). Returns what the check found, if it was made.
    pub fn observe(&mut self, now: Duration, cpu: Duration) -> Option<Check> {
        let Some((started, cpu_then)) = self.start else {
            self.start = Some((now, cpu));
            return None;
        };
        let elapsed = now.saturating_sub(started);
        if elapsed < WINDOW {
            return None;
        }
        self.start = Some((now, cpu));
        let used = cpu.saturating_sub(cpu_then).as_secs_f64() / elapsed.as_secs_f64();
        let was = self.level;
        if self.share > 0.0 {
            if used > self.share {
                self.level = (self.level + 1).min(self.max_level);
            } else if used < self.share / 2.0 {
                self.level = self.level.saturating_sub(1);
            }
        }
        Some(Check {
            used,
            was,
            now: self.level,
        })
    }
}

/// The snapshot interval at a factor of back-off: stretched by it, to at
/// most [`SNAPSHOT_CEILING`] unless it was already longer.
pub fn stretched(interval: Duration, factor: u32) -> Duration {
    (interval * factor).min(SNAPSHOT_CEILING.max(interval))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECOND: Duration = Duration::from_secs(1);

    /// Runs `windows` windows at `used` of a CPU each, from `budget`'s
    /// clock `at`, and returns the levels after each.
    fn run(
        budget: &mut Budget,
        at: &mut (Duration, Duration),
        used: f64,
        windows: u32,
    ) -> Vec<u32> {
        (0..windows)
            .map(|_| {
                at.0 += WINDOW;
                at.1 += WINDOW.mul_f64(used);
                budget.observe(at.0, at.1).unwrap().now
            })
            .collect()
    }

    #[test]
    fn over_budget_backs_off_a_level_a_window_up_to_the_most() {
        let mut budget = Budget::new(0.01, 5 * SECOND);
        let mut at = (Duration::ZERO, Duration::ZERO);
        assert_eq!(budget.observe(at.0, at.1), None);
        assert_eq!(run(&mut budget, &mut at, 0.05, 5), [1, 2, 3, 3, 3]);
        assert_eq!(budget.factor(), 8);
    }

    #[test]
    fn under_half_the_budget_comes_back_a_level_a_window() {
        let mut budget = Budget::new(0.01, 5 * SECOND);
        let mut at = (Duration::ZERO, Duration::ZERO);
        budget.observe(at.0, at.1);
        run(&mut budget, &mut at, 0.05, 2);
        // Between half and the whole: stays.
        assert_eq!(run(&mut budget, &mut at, 0.007, 2), [2, 2]);
        assert_eq!(run(&mut budget, &mut at, 0.004, 3), [1, 0, 0]);
    }

    #[test]
    fn nothing_is_checked_before_a_window_has_passed() {
        let mut budget = Budget::new(0.01, 5 * SECOND);
        budget.observe(Duration::ZERO, Duration::ZERO);
        assert_eq!(budget.observe(59 * SECOND, 59 * SECOND), None);
        let check = budget.observe(60 * SECOND, 60 * SECOND).unwrap();
        assert_eq!(check.used, 1.0);
        assert_eq!((check.was, check.now), (0, 1));
        // The window starts again at the check.
        assert_eq!(budget.observe(100 * SECOND, 60 * SECOND), None);
    }

    #[test]
    fn no_budget_never_backs_off() {
        let mut budget = Budget::new(0.0, 5 * SECOND);
        let mut at = (Duration::ZERO, Duration::ZERO);
        budget.observe(at.0, at.1);
        assert_eq!(run(&mut budget, &mut at, 1.0, 3), [0, 0, 0]);
    }

    #[test]
    fn a_clock_that_goes_back_is_no_use_and_no_panic() {
        let mut budget = Budget::new(0.01, 5 * SECOND);
        budget.observe(100 * SECOND, 10 * SECOND);
        assert_eq!(budget.observe(50 * SECOND, 5 * SECOND), None);
    }

    #[test]
    fn stretched_snapshots_stop_at_a_minute_unless_asked_for_longer() {
        let s = |n| n * SECOND;
        assert_eq!(stretched(s(5), 1), s(5));
        assert_eq!(stretched(s(5), 8), s(40));
        assert_eq!(stretched(s(30), 8), s(60));
        assert_eq!(stretched(s(120), 8), s(120));
    }

    #[test]
    fn it_backs_off_only_as_far_as_that_changes_anything() {
        let at = (Duration::ZERO, Duration::ZERO);
        let levels = |interval| {
            let mut budget = Budget::new(0.01, interval);
            let mut at = at;
            budget.observe(at.0, at.1);
            run(&mut budget, &mut at, 1.0, 4)
        };
        assert_eq!(levels(5 * SECOND), [1, 2, 3, 3]);
        // 20, 40, 60: the third doubling would change nothing.
        assert_eq!(levels(20 * SECOND), [1, 2, 2, 2]);
        assert_eq!(levels(30 * SECOND), [1, 1, 1, 1]);
        assert_eq!(levels(60 * SECOND), [0, 0, 0, 0]);
        assert_eq!(levels(300 * SECOND), [0, 0, 0, 0]);
    }
}
