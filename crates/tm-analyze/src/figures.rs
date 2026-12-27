// SPDX-License-Identifier: GPL-3.0-or-later
//! Numbers as people read them.

/// From this share of one CPU on, a process is taken to use all of it...
pub const MAXED: f64 = 0.95;
/// ...and from this many CPUs' worth on, more than one.
pub const MORE_THAN_ONE: f64 = 1.05;

/// `0 B`, `12 KiB`, `1.5 GiB`.
pub fn bytes(bytes: u64) -> String {
    const UNITS: [&str; 6] = ["KiB", "MiB", "GiB", "TiB", "PiB", "EiB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64 / 1024.0;
    let mut unit = 0;
    // 1023.95 and up would be shown as 1024.0.
    while value >= 1023.95 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{value:.0} {}", UNITS[unit])
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// A fraction as `12.3%`.
pub fn percent(fraction: f64) -> String {
    // No share here is of more than its whole. What another host says
    // may be, and must not take the room of what stands beside it.
    if fraction >= 10.0 {
        return ">999%".into();
    }
    format!("{:.1}%", fraction.max(0.0) * 100.0)
}

/// A number that has no unit (load, CPUs' worth), in few columns whatever
/// it is.
pub fn number(value: f64, decimals: usize) -> String {
    if value >= 1e6 {
        return ">999999".into();
    }
    format!("{:.decimals$}", value.max(0.0))
}

/// The part of `part` in `whole`; 0 of nothing.
pub fn share(part: u64, whole: u64) -> f64 {
    if whole == 0 {
        0.0
    } else {
        part as f64 / whole as f64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_have_a_unit_and_one_decimal() {
        assert_eq!(bytes(0), "0 B");
        assert_eq!(bytes(1023), "1023 B");
        assert_eq!(bytes(4096), "4 KiB");
        assert_eq!(bytes(1 << 20), "1.0 MiB");
        assert_eq!(bytes((1 << 20) - 1), "1.0 MiB");
        assert_eq!(bytes(3 << 29), "1.5 GiB");
        assert_eq!(bytes(u64::MAX), "16.0 EiB");
    }
}
