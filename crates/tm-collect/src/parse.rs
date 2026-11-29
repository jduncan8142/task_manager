// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure parsers for the kernel's text interfaces.
//!
//! Input is untrusted (it may have been captured on another host), so every
//! function returns `None` on anything unexpected instead of panicking,
//! arithmetic saturates, and strings are clipped.

use tm_schema::limits::{
    MAX_ARG_CHARS, MAX_ARGS, MAX_CMDLINE_BYTES, MAX_CPUS, MAX_HOST_TEXT_CHARS, MAX_NAME_CHARS,
    MAX_PATH_CHARS,
};
use tm_schema::{MemStat, ProcState, PsiLine, PsiResource};

/// Flag bit in `/proc/<pid>/stat` marking a kernel thread.
const PF_KTHREAD: u64 = 0x0020_0000;

/// Cumulative CPU time in clock ticks.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CpuTimes {
    /// Everything except idle and I/O wait.
    pub busy: u64,
    pub total: u64,
}

/// The parts of `/proc/stat` the collectors use.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StatFile {
    pub total: CpuTimes,
    /// The kernel's CPU number and times, for each online CPU.
    pub per_cpu: Vec<(u32, CpuTimes)>,
    /// Boot time in seconds since the Unix epoch.
    pub boot_time_s: u64,
}

pub fn stat(text: &str) -> Option<StatFile> {
    let mut out = StatFile::default();
    let (mut seen_total, mut seen_boot_time) = (false, false);
    for line in text.lines() {
        let mut fields = line.split_ascii_whitespace();
        let Some(key) = fields.next() else { continue };
        if key == "cpu" {
            out.total = cpu_times(fields)?;
            seen_total = true;
        } else if let Some(id) = key.strip_prefix("cpu") {
            let cpu = (id.parse().ok()?, cpu_times(fields)?);
            // No machine has more; a capture might claim to.
            if out.per_cpu.len() < MAX_CPUS {
                out.per_cpu.push(cpu);
            }
        } else if key == "btime" {
            out.boot_time_s = fields.next()?.parse().ok()?;
            seen_boot_time = true;
        }
    }
    // Without the boot time every process start time would be wrong, so a
    // file that lacks it (a partial capture, say) is not usable.
    (seen_total && seen_boot_time).then_some(out)
}

/// Fields: user nice system idle iowait irq softirq steal (guest time is
/// already counted in user, so the trailing guest fields are ignored).
fn cpu_times<'a>(fields: impl Iterator<Item = &'a str>) -> Option<CpuTimes> {
    let values: Vec<u64> = fields
        .take(8)
        .map(|field| field.parse().ok())
        .collect::<Option<_>>()?;
    if values.len() < 4 {
        return None;
    }
    let total = values.iter().fold(0u64, |sum, v| sum.saturating_add(*v));
    let idle = values[3].saturating_add(values.get(4).copied().unwrap_or(0));
    Some(CpuTimes {
        busy: total.saturating_sub(idle),
        total,
    })
}

pub fn meminfo(text: &str) -> Option<MemStat> {
    let (mut total, mut available, mut free) = (None, None, None);
    let (mut buffers, mut cached, mut swap_total, mut swap_free) = (None, None, None, None);
    for line in text.lines() {
        let Some((key, rest)) = line.split_once(':') else {
            continue;
        };
        let slot = match key {
            "MemTotal" => &mut total,
            "MemAvailable" => &mut available,
            "MemFree" => &mut free,
            "Buffers" => &mut buffers,
            "Cached" => &mut cached,
            "SwapTotal" => &mut swap_total,
            "SwapFree" => &mut swap_free,
            _ => continue,
        };
        // Values are in kibibytes.
        *slot = rest
            .split_ascii_whitespace()
            .next()
            .and_then(|value| value.parse::<u64>().ok())
            .map(|kib| kib.saturating_mul(1024));
    }
    Some(MemStat {
        total: total?,
        available: available?,
        free: free?,
        buffers: buffers.unwrap_or(0),
        cached: cached.unwrap_or(0),
        swap_total: swap_total.unwrap_or(0),
        swap_free: swap_free.unwrap_or(0),
    })
}

/// The 1, 5 and 15 minute load averages from `/proc/loadavg`.
pub fn loadavg(text: &str) -> Option<(f64, f64, f64)> {
    let mut fields = text.split_ascii_whitespace();
    Some((
        finite(fields.next()?)?,
        finite(fields.next()?)?,
        finite(fields.next()?)?,
    ))
}

/// A pressure file: `/proc/pressure/<resource>` or a cgroup's
/// `<resource>.pressure`. Interrupt pressure has only a `full` line.
pub fn pressure(text: &str) -> Option<PsiResource> {
    let (mut some, mut full) = (None, None);
    for line in text.lines() {
        let mut fields = line.split_ascii_whitespace();
        match fields.next() {
            Some("some") => some = psi_line(fields),
            Some("full") => full = psi_line(fields),
            _ => {}
        }
    }
    (some.is_some() || full.is_some()).then_some(PsiResource { some, full })
}

fn psi_line<'a>(fields: impl Iterator<Item = &'a str>) -> Option<PsiLine> {
    let (mut avg10, mut avg60, mut avg300, mut total_us) = (None, None, None, None);
    for field in fields {
        let (key, value) = field.split_once('=')?;
        match key {
            "avg10" => avg10 = Some(percent(value)?),
            "avg60" => avg60 = Some(percent(value)?),
            "avg300" => avg300 = Some(percent(value)?),
            "total" => total_us = Some(value.parse().ok()?),
            _ => {}
        }
    }
    Some(PsiLine {
        avg10: avg10?,
        avg60: avg60?,
        avg300: avg300?,
        total_us: total_us?,
    })
}

/// A kernel percentage as a fraction in `0.0..=1.0`.
fn percent(text: &str) -> Option<f64> {
    Some(ratio(finite(text)? / 100.0).clamp(0.0, 1.0))
}

/// Rounds a ratio to four decimal places (0.01%).
///
/// Finer digits are measurement noise. Dropping them keeps the JSON short
/// and makes every ratio survive a round trip through JSON text exactly.
pub fn ratio(value: f64) -> f64 {
    tm_schema::round_ratio(value)
}

/// Parses a float, rejecting NaN and infinities: JSON cannot carry them.
fn finite(text: &str) -> Option<f64> {
    text.parse::<f64>().ok().filter(|value| value.is_finite())
}

/// The parts of `/proc/<pid>/stat` the collectors use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PidStat {
    pub name: String,
    pub state: ProcState,
    pub ppid: u32,
    pub kernel_thread: bool,
    /// User plus system CPU time, in clock ticks.
    pub cpu_ticks: u64,
    pub threads: u32,
    /// Start time in clock ticks since boot.
    pub start_ticks: u64,
    pub rss_pages: u64,
}

pub fn pid_stat(text: &str) -> Option<PidStat> {
    // The name sits in parentheses and may itself contain spaces and
    // parentheses, so it ends at the last ')'.
    let open = text.find('(')?;
    let close = text.rfind(')')?;
    let name = text.get(open + 1..close)?;
    let rest: Vec<&str> = text.get(close + 1..)?.split_ascii_whitespace().collect();
    // proc(5) numbers fields from 1; `rest` starts at field 3 (state).
    let field = |number: usize| rest.get(number - 3).copied();
    let number = |n: usize| field(n)?.parse::<u64>().ok();

    let utime = number(14)?;
    let stime = number(15)?;
    Some(PidStat {
        name: clip(name, MAX_NAME_CHARS),
        state: proc_state(field(3)?),
        ppid: field(4)?.parse().ok()?,
        kernel_thread: number(9)? & PF_KTHREAD != 0,
        cpu_ticks: utime.saturating_add(stime),
        threads: field(20)?.parse().ok()?,
        start_ticks: number(22)?,
        // The kernel prints this as a signed long.
        rss_pages: field(24)?.parse::<i64>().ok()?.max(0) as u64,
    })
}

fn proc_state(code: &str) -> ProcState {
    match code {
        "R" => ProcState::Running,
        "S" => ProcState::Sleeping,
        "D" => ProcState::DiskSleep,
        "I" => ProcState::Idle,
        "T" => ProcState::Stopped,
        "t" => ProcState::TracingStop,
        "Z" => ProcState::Zombie,
        "X" | "x" => ProcState::Dead,
        _ => ProcState::Unknown,
    }
}

/// Effective user and group id from `/proc/<pid>/status`.
pub fn status_ids(text: &str) -> Option<(u32, u32)> {
    // Columns are: real, effective, saved, filesystem.
    let effective = |rest: &str| rest.split_ascii_whitespace().nth(1)?.parse::<u32>().ok();
    let (mut uid, mut gid) = (None, None);
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("Uid:") {
            uid = effective(rest);
        } else if let Some(rest) = line.strip_prefix("Gid:") {
            gid = effective(rest);
        }
    }
    Some((uid?, gid?))
}

/// `(read_bytes, write_bytes)` from `/proc/<pid>/io`: storage I/O only.
pub fn pid_io(text: &str) -> Option<(u64, u64)> {
    Some((
        keyed_u64(text, "read_bytes:")?,
        keyed_u64(text, "write_bytes:")?,
    ))
}

/// The cgroup v2 path from `/proc/<pid>/cgroup` (the `0::` line).
pub fn pid_cgroup(text: &str) -> Option<String> {
    text.lines()
        .find_map(|line| line.strip_prefix("0::"))
        .map(|path| clip(path, MAX_PATH_CHARS))
}

/// Splits `/proc/<pid>/cmdline` (NUL-separated) into at most [`MAX_ARGS`]
/// arguments, followed by an ellipsis if there were more.
///
/// Arguments keep their full length here: redaction has to see a whole
/// argument, or a secret cut in half would no longer look like one. Call
/// [`clip_args`] afterwards.
pub fn cmdline(bytes: &[u8]) -> Vec<String> {
    let bytes = bytes.strip_suffix(&[0]).unwrap_or(bytes);
    if bytes.is_empty() {
        return Vec::new();
    }
    let mut all = bytes.split(|byte| *byte == 0);
    let mut args: Vec<String> = all
        .by_ref()
        .take(MAX_ARGS)
        .map(|arg| String::from_utf8_lossy(arg).into_owned())
        .collect();
    if all.next().is_some() {
        args.push("\u{2026}".to_owned());
    }
    args
}

/// How many bytes `text` takes inside a JSON string as it is stored: a
/// quote, a backslash and the common control characters take two, other
/// control characters six. Limits on text are counted this way, so that
/// they bound what a snapshot takes in a record. Printed for a terminal,
/// more characters are escaped, and the same text can take more.
pub fn json_bytes(text: &str) -> usize {
    text.bytes()
        .map(|byte| match byte {
            b'"' | b'\\' | b'\n' | b'\t' | b'\r' | 0x08 | 0x0c => 2,
            0..=0x1f => 6,
            _ => 1,
        })
        .sum()
}

/// Clips each argument to [`MAX_ARG_CHARS`] and the command line as a whole
/// to [`MAX_CMDLINE_BYTES`], marking each cut with an ellipsis.
pub fn clip_args(args: &mut Vec<String>) {
    let mut total = 0;
    for index in 0..args.len() {
        let arg = &mut args[index];
        if arg.chars().nth(MAX_ARG_CHARS).is_some() {
            *arg = clip(arg, MAX_ARG_CHARS);
        }
        total += json_bytes(arg);
        if total > MAX_CMDLINE_BYTES {
            // This argument goes too; the first always stays.
            args.truncate(index.max(1));
            args.push("\u{2026}".to_owned());
            return;
        }
    }
}

/// The value on the line `<key> <value>`, as in `cpu.stat` or
/// `memory.events`.
pub fn keyed_u64(text: &str, key: &str) -> Option<u64> {
    text.lines().find_map(|line| {
        let mut fields = line.split_ascii_whitespace();
        (fields.next() == Some(key)).then(|| fields.next()?.parse().ok())?
    })
}

/// A file holding one number. `max` (no limit) yields `None`.
pub fn scalar_u64(text: &str) -> Option<u64> {
    text.trim().parse().ok()
}

/// `PRETTY_NAME` from `/etc/os-release`.
pub fn os_pretty_name(text: &str) -> Option<String> {
    let value = text
        .lines()
        .find_map(|line| line.strip_prefix("PRETTY_NAME="))?;
    let value = value.trim().trim_matches(['"', '\'']);
    (!value.is_empty()).then(|| host_text(value))
}

/// Clips a hostname, kernel release or similar one-line host fact.
pub fn host_text(text: &str) -> String {
    clip(text.trim(), MAX_HOST_TEXT_CHARS)
}

/// Clips a cgroup path.
pub fn cgroup_path(text: &str) -> String {
    clip(text, MAX_PATH_CHARS)
}

/// Keeps at most `max` characters, marking a cut with an ellipsis.
fn clip(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((end, _)) => format!("{}\u{2026}", &text[..end]),
        None => text.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stat_sums_cpu_time_and_separates_idle() {
        let text = "\
cpu  100 10 50 800 40 5 5 0 0 0
cpu0 60 5 25 400 10 0 0 0 0 0
cpu1 40 5 25 400 30 5 5 0 0 0
intr 12345 0 0
btime 1700000000
processes 4242
";
        let parsed = stat(text).unwrap();

        // total = 100+10+50+800+40+5+5+0, idle = 800 + 40 (iowait).
        assert_eq!(
            parsed.total,
            CpuTimes {
                busy: 170,
                total: 1010
            }
        );
        assert_eq!(parsed.per_cpu.len(), 2);
        assert_eq!(
            parsed.per_cpu[1],
            (
                1,
                CpuTimes {
                    busy: 80,
                    total: 510
                }
            )
        );
        assert_eq!(parsed.boot_time_s, 1_700_000_000);
    }

    #[test]
    fn stat_without_a_total_line_is_rejected() {
        assert_eq!(stat("cpu0 1 2 3 4\nbtime 5\n"), None);
        assert_eq!(stat("cpu 1 2 3 4\ncpu0 1 2 3 4\n"), None);
        assert!(stat("cpu 1 2 3 4\nbtime 5\n").is_some());
        assert_eq!(stat("cpu 1 2 3 4\ncpux 1 2 3 4\nbtime 5\n"), None);
        assert_eq!(stat("cpu 1 2 x 4\nbtime 5\n"), None);
        assert_eq!(stat("cpu 1 2\nbtime 5\n"), None);
        assert_eq!(stat("cpu 1 2 3 4\nbtime x\n"), None);
        assert_eq!(stat(""), None);
    }

    #[test]
    fn stat_saturates_instead_of_overflowing() {
        let max = u64::MAX;
        let parsed = stat(&format!("cpu {max} {max} {max} {max}\nbtime {max}\n")).unwrap();

        assert_eq!(parsed.total.total, u64::MAX);
    }

    #[test]
    fn meminfo_converts_kibibytes_to_bytes() {
        let text = "\
MemTotal:       16000000 kB
MemFree:         1000000 kB
MemAvailable:    8000000 kB
Buffers:          100000 kB
Cached:          4000000 kB
SwapCached:            0 kB
SwapTotal:       2000000 kB
SwapFree:        1500000 kB
";
        let parsed = meminfo(text).unwrap();

        assert_eq!(parsed.total, 16_000_000 * 1024);
        assert_eq!(parsed.available, 8_000_000 * 1024);
        assert_eq!(parsed.free, 1_000_000 * 1024);
        assert_eq!(parsed.cached, 4_000_000 * 1024);
        assert_eq!(parsed.swap_free, 1_500_000 * 1024);
    }

    #[test]
    fn meminfo_requires_the_core_fields_only() {
        let minimal = "MemTotal: 10 kB\nMemFree: 2 kB\nMemAvailable: 5 kB\n";

        assert_eq!(meminfo(minimal).unwrap().swap_total, 0);
        assert_eq!(meminfo("MemTotal: 10 kB\nMemFree: 2 kB\n"), None);
    }

    #[test]
    fn loadavg_reads_three_averages() {
        assert_eq!(
            loadavg("0.50 1.25 2.00 3/1234 5678\n"),
            Some((0.5, 1.25, 2.0))
        );
        assert_eq!(loadavg("0.50 1.25\n"), None);
    }

    #[test]
    fn non_finite_numbers_are_rejected() {
        assert_eq!(loadavg("nan 1.0 1.0"), None);
        assert_eq!(loadavg("inf 1.0 1.0"), None);
        assert_eq!(
            pressure("some avg10=NaN avg60=0.00 avg300=0.00 total=0\n"),
            None
        );
    }

    #[test]
    fn pressure_converts_percentages_to_fractions() {
        let text = "\
some avg10=25.00 avg60=12.50 avg300=0.00 total=123456
full avg10=5.00 avg60=0.00 avg300=0.00 total=789
";
        let parsed = pressure(text).unwrap();

        let some = parsed.some.unwrap();
        assert_eq!(some.avg10, 0.25);
        assert_eq!(some.avg60, 0.125);
        assert_eq!(some.total_us, 123_456);
        assert_eq!(parsed.full.unwrap().avg10, 0.05);
    }

    #[test]
    fn ratios_are_rounded_to_four_places() {
        assert_eq!(ratio(0.123_456_789), 0.1235);
        assert_eq!(ratio(2.0 / 3.0), 0.6667);
        assert_eq!(ratio(1.5), 1.5);
        // 2.55 / 100 is not exactly 0.0255 in binary floating point.
        let line = "some avg10=2.55 avg60=0.00 avg300=0.00 total=0\n";
        assert_eq!(pressure(line).unwrap().some.unwrap().avg10, 0.0255);
    }

    #[test]
    fn pressure_lines_are_independent() {
        let line = "avg10=0.00 avg60=0.00 avg300=0.00 total=0";

        let some_only = pressure(&format!("some {line}\n")).unwrap();
        assert!(some_only.some.is_some() && some_only.full.is_none());

        // Interrupt pressure is reported like this.
        let full_only = pressure(&format!("full {line}\n")).unwrap();
        assert!(full_only.some.is_none() && full_only.full.is_some());

        assert_eq!(pressure("some avg10=0.00 avg60=0.00 total=0\n"), None);
        assert_eq!(pressure(""), None);
    }

    /// Fields 1-24 of a stat line for the given name.
    fn stat_line(name: &str) -> String {
        format!(
            "4242 ({name}) S 1 4242 4242 0 -1 4194304 100 0 0 0 30 20 0 0 20 0 7 0 5000 1000000 250 18446744073709551615"
        )
    }

    #[test]
    fn pid_stat_reads_the_numbered_fields() {
        let parsed = pid_stat(&stat_line("example")).unwrap();

        assert_eq!(
            parsed,
            PidStat {
                name: "example".into(),
                state: ProcState::Sleeping,
                ppid: 1,
                kernel_thread: false,
                cpu_ticks: 50,
                threads: 7,
                start_ticks: 5000,
                rss_pages: 250,
            }
        );
    }

    #[test]
    fn pid_stat_handles_spaces_and_parentheses_in_the_name() {
        let parsed = pid_stat(&stat_line("a) R (b c")).unwrap();

        assert_eq!(parsed.name, "a) R (b c");
        assert_eq!(parsed.state, ProcState::Sleeping);
        assert_eq!(parsed.ppid, 1);
    }

    #[test]
    fn pid_stat_flags_kernel_threads() {
        let line = "2 (kthreadd) S 0 0 0 0 -1 2129984 0 0 0 0 0 5 0 0 20 0 1 0 1 0 0 0";

        assert!(pid_stat(line).unwrap().kernel_thread);
    }

    #[test]
    fn pid_stat_rejects_truncated_or_malformed_lines() {
        assert_eq!(pid_stat(""), None);
        assert_eq!(pid_stat("1 (x) S 1 2 3"), None);
        assert_eq!(pid_stat(") 1 (x S 1"), None);
        assert_eq!(
            pid_stat(&stat_line("x").replace(" 30 20 ", " 30 zz ")),
            None
        );
    }

    #[test]
    fn unknown_state_codes_map_to_unknown() {
        let line = stat_line("x").replace(") S ", ") P ");

        assert_eq!(pid_stat(&line).unwrap().state, ProcState::Unknown);
    }

    #[test]
    fn long_names_are_clipped_with_a_marker() {
        let parsed = pid_stat(&stat_line(&"n".repeat(200))).unwrap();

        assert_eq!(parsed.name.chars().count(), MAX_NAME_CHARS + 1);
        assert!(parsed.name.ends_with('\u{2026}'));
    }

    #[test]
    fn status_ids_take_the_effective_ids() {
        let text = "Name:\tx\nUid:\t1000\t0\t0\t0\nGid:\t1000\t27\t27\t27\nThreads:\t1\n";

        assert_eq!(status_ids(text), Some((0, 27)));
        assert_eq!(status_ids("Uid:\t1000\t1000\n"), None);
    }

    #[test]
    fn pid_io_reads_storage_bytes_not_syscall_bytes() {
        let text = "rchar: 999\nwchar: 888\nread_bytes: 4096\nwrite_bytes: 8192\n";

        assert_eq!(pid_io(text), Some((4096, 8192)));
        assert_eq!(pid_io("rchar: 1\n"), None);
    }

    #[test]
    fn pid_cgroup_takes_the_unified_hierarchy_line() {
        let text = "1:name=systemd:/legacy\n0::/user.slice/app.scope\n";

        assert_eq!(pid_cgroup(text).as_deref(), Some("/user.slice/app.scope"));
        assert_eq!(pid_cgroup("1:cpu:/x\n"), None);
    }

    #[test]
    fn cmdline_splits_on_nul_and_caps_size() {
        assert_eq!(
            cmdline(b"prog\0--flag\0value\0"),
            ["prog", "--flag", "value"]
        );
        assert_eq!(cmdline(b"a\0\0b\0"), ["a", "", "b"]);
        assert!(cmdline(b"").is_empty());

        let exactly = b"x\0".repeat(MAX_ARGS);
        assert_eq!(cmdline(&exactly).len(), MAX_ARGS);
        assert_eq!(cmdline(&exactly).last().unwrap(), "x");
        // Arguments beyond the cap are not silently lost.
        let many = b"x\0".repeat(MAX_ARGS + 50);
        assert_eq!(cmdline(&many).len(), MAX_ARGS + 1);
        assert_eq!(cmdline(&many).last().unwrap(), "\u{2026}");

        // Splitting leaves length alone; clipping is a separate step.
        let long = vec![b'y'; MAX_ARG_CHARS * 2];
        let mut args = cmdline(&long);
        assert_eq!(args[0].chars().count(), MAX_ARG_CHARS * 2);
        clip_args(&mut args);
        assert_eq!(args[0].chars().count(), MAX_ARG_CHARS + 1);
        assert!(args[0].ends_with('\u{2026}'));
    }

    #[test]
    fn text_is_measured_as_json_will_write_it() {
        for text in [
            "",
            "plain",
            "é 名",
            "a\"b\\c",
            "l1\nl2\tx\r",
            "\u{1}\u{1f}\u{7f}",
        ] {
            let written = serde_json::to_string(text).unwrap();
            assert_eq!(json_bytes(text), written.len() - 2, "{text:?}");
        }
    }

    #[test]
    fn control_characters_count_for_what_they_take_when_written() {
        // 700 control characters are 4,200 bytes of JSON: past the limit,
        // though only 700 bytes long.
        let mut args = vec!["x".to_owned(), "\u{1}".repeat(350), "\u{1}".repeat(350)];

        clip_args(&mut args);

        assert_eq!(args.len(), 3);
        assert_eq!(args[2], "\u{2026}");
    }

    #[test]
    fn a_command_line_is_clipped_as_a_whole_too() {
        // 256 two-byte characters to an argument: 512 bytes.
        let per_arg = MAX_ARG_CHARS / 2;
        let fit = MAX_CMDLINE_BYTES / (2 * per_arg);
        let mut args = vec!["é".repeat(per_arg); fit];
        let all = args.clone();

        clip_args(&mut args);
        assert_eq!(args, all, "exactly at the limit, nothing is cut");

        args.push("x".to_owned());
        clip_args(&mut args);
        assert_eq!(args.len(), fit + 1);
        assert_eq!(args[..fit], all[..]);
        assert_eq!(args[fit], "\u{2026}");

        // Clipping what was already clipped changes nothing more.
        let once = args.clone();
        clip_args(&mut args);
        assert_eq!(args, once);
    }

    #[test]
    fn keyed_and_scalar_values() {
        let cpu_stat = "usage_usec 1500000\nuser_usec 1000000\nsystem_usec 500000\n";

        assert_eq!(keyed_u64(cpu_stat, "usage_usec"), Some(1_500_000));
        assert_eq!(keyed_u64(cpu_stat, "usage"), None);
        assert_eq!(keyed_u64("oom_kill x\n", "oom_kill"), None);
        assert_eq!(scalar_u64("12345\n"), Some(12_345));
        assert_eq!(scalar_u64("max\n"), None);
    }

    #[test]
    fn os_pretty_name_strips_quotes() {
        let text = "NAME=\"Example\"\nPRETTY_NAME=\"Example Linux 1\"\nID=example\n";

        assert_eq!(os_pretty_name(text).as_deref(), Some("Example Linux 1"));
        assert_eq!(
            os_pretty_name("PRETTY_NAME=Plain\n").as_deref(),
            Some("Plain")
        );
        assert_eq!(os_pretty_name("NAME=x\nPRETTY_NAME=\"\"\n"), None);
    }
}
