// SPDX-License-Identifier: GPL-3.0-or-later
//! The agentless probe: a snapshot of a host with nothing installed.
//! A fixed shell script ([`SCRIPT`], `probe.sh`) is given to `sh -s`
//! over ssh; it reads the files tm samples from, twice a second apart,
//! and writes them out as hex, and nothing to the host. The files are
//! read here into [`MemSource`]s and sampled with the collectors of
//! `tm-collect`, as the files of this machine are.
//!
//! What the script sends is not trusted: the whole is read up to
//! [`MAX_PROBE_BYTES`], each file up to what `tm-collect` reads of one,
//! paths are checked, and a file whose text is not what `od` writes is
//! passed over.

use std::io::{self, Read, Write};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use tm_collect::rules::Masking;
use tm_collect::{HostFacts, MAX_FILE_BYTES, MemSource, Options, Sampler};
use tm_schema::{Mode, Snapshot};

use crate::leash::Reach;
use crate::{Error, SSH_OPTIONS, Target, check, keep_the_end, quoted_end, wait_a_little};

/// The script, as `sh -s` on the host reads it.
pub const SCRIPT: &str = include_str!("probe.sh");
/// Most the script's output may be: about three bytes of hex for one of
/// a file, for two captures of up to 4,000 processes and 2,000 cgroups.
pub const MAX_PROBE_BYTES: usize = 64 << 20;
/// Most files in one capture.
pub const MAX_FILES: usize = 50_000;
/// Longest path taken.
const MAX_PATH_BYTES: usize = 4096;
/// How long a probe may take, from starting ssh to its last byte.
pub const PROBE_TIME: Duration = Duration::from_secs(120);
/// The first word after `H`: this form of the probe's output.
const FORM: &str = "tmprobe1";

/// What the script sent, read.
#[derive(Debug)]
pub struct Probed {
    pub facts: HostFacts,
    /// Each capture's time, in Unix milliseconds, and its files.
    pub captures: Vec<(u64, MemSource)>,
    /// The script stopped reading processes at its limit.
    pub processes_cut: bool,
    /// The script stopped reading cgroups at its limit.
    pub cgroups_cut: bool,
}

/// A live snapshot of `host`, reached as
/// [`crate::Client::connect_via`] does: from `tmcore stdio`
/// if the host has tmcore, otherwise by the probe. Only a host where
/// tmcore is not found is probed; any other failure is the answer.
pub fn live_snapshot(host: &str, reach: &Reach) -> Result<Snapshot, Error> {
    let target = Target::ssh(host)?;
    let from_tmcore = crate::Client::connect_via(&target, reach).and_then(|mut client| {
        let wait = client.hello().limits.max_wait_ms.min(10_000);
        client
            .live_snapshot(0, wait)?
            .map(|numbered| numbered.snapshot)
            .ok_or_else(|| Error::Invalid("no snapshot yet".into()))
    });
    match from_tmcore {
        Err(Error::NoTmcore(_)) => snapshot(host, reach),
        answered => answered,
    }
}

/// Whether the shell on the host said, in a line of what ssh wrote on its
/// standard error, that it has no `tmcore`.
pub(crate) fn tmcore_missing(said: &str) -> bool {
    said.lines().any(|line| {
        line.contains("tmcore") && (line.contains("not found") || line.contains("No such file"))
    })
}

/// A snapshot of `host`, through ssh, by the probe. Given up after [`PROBE_TIME`].
pub fn snapshot(host: &str, reach: &Reach) -> Result<Snapshot, Error> {
    let Target::Ssh(host) = Target::ssh(host)? else {
        return Err(Error::Invalid("not a host".into()));
    };
    let mut command = Command::new(&reach.ssh);
    command
        .args(SSH_OPTIONS)
        .arg("--")
        .arg(&host)
        .args(["sh", "-s"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let (child, pipes) = reach.leash.start(&mut command)?;
    let (Some(mut stdin), Some(stdout), Some(stderr)) = pipes else {
        return Err(Error::Io(io::Error::other("ssh started without pipes")));
    };
    let (said, saying) = keep_the_end(stderr);
    // Small enough for the pipe's buffer, so it is written whole before
    // anything is read.
    let written = stdin.write_all(SCRIPT.as_bytes());
    drop(stdin);
    let (sender, receiver) = mpsc::channel();
    let reading = thread::Builder::new().spawn(move || {
        let mut output = Vec::new();
        let read = stdout
            .take(MAX_PROBE_BYTES as u64 + 1)
            .read_to_end(&mut output)
            .map(|_| output);
        let _ = sender.send(read);
    });
    let read = match reading {
        Ok(_) => receiver.recv_timeout(PROBE_TIME).ok(),
        Err(error) => Some(Err(error)),
    };
    // Ends the reading thread too, if it still reads.
    let status = child.end()?;
    if let Some(saying) = saying {
        wait_a_little(saying);
    }
    let said = {
        let kept = said.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        quoted_end(String::from_utf8_lossy(&kept).trim())
    };
    let Some(read) = read else {
        return Err(Error::Io(io::Error::new(
            io::ErrorKind::TimedOut,
            format!("the probe took longer than {} s", PROBE_TIME.as_secs()),
        )));
    };
    let output = written.and(read).map_err(|error| {
        Error::Io(io::Error::new(
            error.kind(),
            format!("{error}; ssh said: {said}"),
        ))
    })?;
    if output.len() > MAX_PROBE_BYTES {
        return Err(Error::Protocol(format!(
            "the probe wrote more than {MAX_PROBE_BYTES} bytes"
        )));
    }
    if !output.ends_with(b"X\n") {
        return Err(Error::Protocol(format!(
            "the probe did not finish ({status}); ssh said: {said}"
        )));
    }
    snapshot_from(&output, &reach.masking)
}

/// A snapshot from what the script wrote.
pub fn snapshot_from(output: &[u8], masking: &Masking) -> Result<Snapshot, Error> {
    let Probed {
        facts,
        captures,
        processes_cut,
        cgroups_cut,
    } = parse(output)?;
    let [(first_ms, first), (second_ms, second)] = <[_; 2]>::try_from(captures)
        .map_err(|_| Error::Protocol("the probe did not send two captures".into()))?;
    let uptime = |source: &MemSource| {
        use tm_collect::Source;
        let text = source.read_text("proc/uptime").ok()?;
        let seconds: f64 = text.split_whitespace().next()?.parse().ok()?;
        Duration::try_from_secs_f64(seconds).ok()
    };
    let (Some(before), Some(after)) = (uptime(&first), uptime(&second)) else {
        return Err(Error::Protocol("the probe sent no uptime".into()));
    };
    let options = Options {
        // Two readings: each process's owner and command line at both.
        identity_refresh: 1,
        masking: masking.clone(),
        ..Options::default()
    };
    let mut sampler = Sampler::new(facts, options);
    let sampled = |error: tm_collect::Error| Error::Invalid(format!("the probe: {error}"));
    sampler.sample(&first, first_ms, before).map_err(sampled)?;
    let mut snapshot = sampler
        .sample(&second, second_ms, after)
        .map_err(sampled)?
        .ok_or_else(|| Error::Invalid("the probe: no snapshot from two readings".into()))?;
    // What the script left out, said as the collectors say what they cut.
    for (cut, name, what) in [
        (processes_cut, "proc", "processes"),
        (cgroups_cut, "cgroup", "cgroups"),
    ] {
        if !cut {
            continue;
        }
        let note = format!("the agentless probe read only its limit of {what}");
        if let Some(collector) = snapshot
            .capabilities
            .collectors
            .iter_mut()
            .find(|collector| collector.name == name)
        {
            collector.reason = Some(match collector.reason.take() {
                Some(reason) => format!("{reason}; {note}"),
                None => note,
            });
        }
    }
    check::snapshot(&snapshot)?;
    Ok(snapshot)
}

/// Reads what the script wrote (see `probe.sh` for its form).
pub fn parse(output: &[u8]) -> Result<Probed, Error> {
    let bad = |why: &str| Error::Protocol(format!("the probe: {why}"));
    let mut lines = output.split(|&byte| byte == b'\n');
    // What a login script printed before the probe began is passed over.
    let header = lines
        .by_ref()
        .find(|line| line.starts_with(format!("H {FORM} ").as_bytes()))
        .ok_or_else(|| bad("no header"))?;
    let header = std::str::from_utf8(header).map_err(|_| bad("a header that is not text"))?;
    let mut fields = header.split(' ');
    let (Some("H"), Some(FORM), Some(ticks), Some(page), Some(arch), Some(uid), None) = (
        fields.next(),
        fields.next(),
        fields.next(),
        fields.next(),
        fields.next(),
        fields.next(),
        fields.next(),
    ) else {
        return Err(bad("no header"));
    };
    let number = |text: &str| text.parse::<u64>().ok().filter(|n| *n > 0);
    let (Some(clock_ticks_per_s), Some(page_size)) = (number(ticks), number(page)) else {
        return Err(bad("clock ticks or page size that are not numbers"));
    };
    let arch = arch.trim();
    if arch.is_empty() || arch.len() > 64 || !arch.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(bad("an architecture that is not a name"));
    }
    let facts = HostFacts {
        clock_ticks_per_s,
        page_size,
        arch: arch.to_owned(),
        mode: if uid == "0" { Mode::System } else { Mode::User },
    };

    let mut captures: Vec<(u64, MemSource)> = Vec::new();
    // The file being read, if it is still whole: its path and bytes.
    let mut file: Option<(String, Vec<u8>)> = None;
    let mut files = 0;
    let mut ended = false;
    let (mut processes_cut, mut cgroups_cut) = (false, false);
    for line in lines {
        let kept = |file: &mut Option<(String, Vec<u8>)>, captures: &mut Vec<(u64, MemSource)>| {
            if let (Some((path, bytes)), Some((_, source))) = (file.take(), captures.last_mut()) {
                source.insert(&path, bytes);
            }
        };
        if let Some(rest) = line.strip_prefix(b"F ") {
            kept(&mut file, &mut captures);
            files += 1;
            if files > MAX_FILES {
                return Err(bad("too many files"));
            }
            file = std::str::from_utf8(rest)
                .ok()
                .filter(|path| path_taken(path))
                .map(|path| (path.to_owned(), Vec::new()));
        } else if let Some(rest) = line.strip_prefix(b"C ") {
            kept(&mut file, &mut captures);
            if captures.len() == 2 {
                return Err(bad("more than two captures"));
            }
            let seconds = std::str::from_utf8(rest)
                .ok()
                .and_then(|text| text.trim().parse::<u64>().ok())
                .ok_or_else(|| bad("a capture without its time"))?;
            captures.push((seconds.saturating_mul(1000), MemSource::new()));
            files = 0;
        } else if line == b"T processes" {
            kept(&mut file, &mut captures);
            processes_cut = true;
        } else if line == b"T cgroups" {
            kept(&mut file, &mut captures);
            cgroups_cut = true;
        } else if line == b"X" {
            kept(&mut file, &mut captures);
            ended = true;
            break;
        } else if let Some((_, bytes)) = &mut file
            && !hex_line(line, bytes)
        {
            // Not what od writes: a path with a line break in it, or
            // worse. The file is passed over.
            file = None;
        }
    }
    if !ended {
        return Err(bad("no end"));
    }
    Ok(Probed {
        facts,
        captures,
        processes_cut,
        cgroups_cut,
    })
}

/// A path the collectors may read: relative, without `.` or `..` or
/// empty parts, and no control characters.
fn path_taken(path: &str) -> bool {
    path.len() <= MAX_PATH_BYTES
        && !path.chars().any(char::is_control)
        && path
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
}

/// Adds the bytes of one line of `od -An -v -tx1` to `bytes`, up to what
/// a collector reads of a file. False if it is not such a line.
fn hex_line(line: &[u8], bytes: &mut Vec<u8>) -> bool {
    let digit = |byte: u8| (byte as char).to_digit(16);
    for word in line
        .split(|&byte| byte == b' ')
        .filter(|word| !word.is_empty())
    {
        let [high, low] = word else {
            return false;
        };
        let (Some(high), Some(low)) = (digit(*high), digit(*low)) else {
            return false;
        };
        if bytes.len() < MAX_FILE_BYTES {
            bytes.push((high * 16 + low) as u8);
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use tm_collect::Source;

    use super::*;

    fn hex(bytes: &[u8]) -> String {
        bytes
            .chunks(16)
            .map(|chunk| {
                let words: String = chunk.iter().map(|byte| format!(" {byte:02x}")).collect();
                format!("{words}\n")
            })
            .collect()
    }

    #[test]
    fn files_are_read_back_from_hex() {
        let output = format!(
            "Welcome!\nH tmprobe1 100 4096 x86_64 1000\nC 1700000000\nF proc/1/cmdline\n{}F proc/../etc/shadow\n{}F /etc/shadow\n{}F a\x1bb\n{}F a\nnot hex\nT cgroups\nX\n",
            hex(b"sh\0-c\0echo hi\0"),
            hex(b"secret"),
            hex(b"secret"),
            hex(b"x"),
        );
        let probed = parse(output.as_bytes()).unwrap();
        assert_eq!(probed.facts.clock_ticks_per_s, 100);
        assert_eq!(probed.facts.mode, Mode::User);
        let (wall_ms, source) = &probed.captures[0];
        assert_eq!(*wall_ms, 1_700_000_000_000);
        assert_eq!(source.read("proc/1/cmdline").unwrap(), b"sh\0-c\0echo hi\0");
        assert!(source.read("proc/../etc/shadow").is_err());
        assert!(source.read("a").is_err());
        assert!(source.read("/etc/shadow").is_err());
        assert!(source.read("a\x1bb").is_err());
        assert!(probed.cgroups_cut && !probed.processes_cut);
        // A file is read up to what a collector reads of one.
        let mut bytes = Vec::new();
        for _ in 0..(MAX_FILE_BYTES / 16 + 2) {
            assert!(hex_line(
                b" 00 01 02 03 04 05 06 07 08 09 0a 0b 0c 0d 0e 0f",
                &mut bytes
            ));
        }
        assert_eq!(bytes.len(), MAX_FILE_BYTES);
    }

    #[test]
    fn an_uptime_too_large_for_a_duration_is_refused() {
        let capture = |uptime: &str| format!("C 1\nF proc/uptime\n{}", hex(uptime.as_bytes()));
        let output = format!(
            "H tmprobe1 100 4096 x86_64 0\n{}{}X\n",
            capture("1e20 0\n"),
            capture("1e20 0\n")
        );
        assert!(matches!(
            snapshot_from(output.as_bytes(), &Masking::default()),
            Err(Error::Protocol(_))
        ));
    }

    #[test]
    fn only_a_missing_tmcore_sends_a_host_to_the_probe() {
        assert!(tmcore_missing(&format!(
            "{}\nbash: line 1: tmcore: command not found",
            "Welcome. ".repeat(200)
        )));
        assert!(tmcore_missing("sh: tmcore: not found"));
        assert!(!tmcore_missing(
            "tmcore hosts\nPermission denied (publickey); key not found."
        ));
    }

    #[test]
    fn what_is_not_the_probes_is_refused() {
        for output in [
            "",
            "H tmprobe1 0 4096 x86_64 0\nX\n",
            "H tmprobe1 100 4096 x86_64 0\nC 1\nC 2\nC 3\nX\n",
            "H tmprobe1 100 4096 x86_64 0\nC 1\n",
            "H tmprobe2 100 4096 x86_64 0\nX\n",
            "H 100 4096 x86_64 0\nX\n",
        ] {
            assert!(parse(output.as_bytes()).is_err(), "{output:?}");
        }
    }

    /// Mutations of what the script sent from this machine: whatever
    /// they make of it, reading never panics. A cheap stand-in for a
    /// fuzzer that runs with the tests on stable Rust; each case runs the
    /// collectors' parsers on altered kernel text. The mutations are the
    /// same every run; what they alter is this machine's /proc as it is.
    #[test]
    fn altered_output_is_refused_or_read_without_panicking() {
        let output = run_here();
        // xorshift: the same cases every run.
        let mut state = 0x2545_f491_4f6c_dd1d_u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for _ in 0..100 {
            let mut altered = output.clone();
            for _ in 0..(next() % 64 + 1) {
                let at = (next() % altered.len() as u64) as usize;
                match next() % 4 {
                    0 => altered[at] = next() as u8,
                    1 => altered[at] = b"0123456789abcdef \n"[(next() % 18) as usize],
                    2 => {
                        altered.remove(at);
                    }
                    _ => altered.insert(at, b"F proc/1/stat\n"[(next() % 14) as usize]),
                }
            }
            let _ = snapshot_from(&altered, &Masking::default());
        }
    }

    fn run_here() -> Vec<u8> {
        let mut child = Command::new("sh")
            .arg("-s")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(SCRIPT.as_bytes())
            .unwrap();
        child.wait_with_output().unwrap().stdout
    }

    /// The script, run here: what it sends makes a snapshot of this
    /// machine.
    #[test]
    fn the_script_makes_a_snapshot_of_this_machine() {
        let snapshot = snapshot_from(&run_here(), &Masking::default()).unwrap();
        assert!(!snapshot.processes.is_empty());
        let me = std::process::id();
        assert!(snapshot.processes.iter().any(|process| process.pid == me));
        assert!(snapshot.interval_ms >= 900, "{}", snapshot.interval_ms);
    }

    /// Makes a program of `text`. It is written by another process: a file that
    /// this one has open for writing may be open in a child of another test's
    /// too, for a moment, and cannot be run then.
    fn program(path: &std::path::Path, text: &str) {
        let write = r#"printf %s "$2" > "$1" && chmod 700 "$1""#;
        let mut sh = std::process::Command::new("sh");
        sh.args(["-c", write, "sh"]).arg(path).arg(text);
        assert!(sh.status().unwrap().success());
    }

    #[test]
    fn a_program_that_keeps_ssh_s_standard_error_does_not_hold_up_the_answer() {
        let dir = tempfile::TempDir::new().unwrap();
        let ssh = dir.path().join("ssh");
        // In a session of its own, as a connection shared by several is.
        let script = "#!/bin/sh\nsetsid sleep 15 >/dev/null &\necho no route >&2\n";
        program(&ssh, script);
        let started = std::time::Instant::now();
        let error = snapshot("web", &Reach::by(&ssh)).unwrap_err().to_string();
        assert!(error.contains("no route"), "{error}");
        assert!(started.elapsed().as_secs() < 12);
    }
}
