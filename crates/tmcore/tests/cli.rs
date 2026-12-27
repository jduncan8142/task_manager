// SPDX-License-Identifier: GPL-3.0-or-later
//! Runs the built `tmcore` binary and checks its command-line contract.

use std::ffi::OsStr;
use std::io::{BufRead, BufReader, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::time::Duration;

use tempfile::TempDir;
use tm_schema::{CollectorStatus, HistoryPoint, Resolution, Snapshot};
use tm_store::{Config, Store};

/// tmcore, with no runtime directory: a recorder a test starts is not to
/// make its socket outside the test's own directories.
fn command() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_tmcore"));
    command
        .env_remove("RUNTIME_DIRECTORY")
        .env_remove("XDG_RUNTIME_DIR");
    command
}

fn tmcore<S: AsRef<OsStr>>(args: &[S]) -> Output {
    command().args(args).output().expect("tmcore runs")
}

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).unwrap()
}

fn stderr(output: &Output) -> String {
    String::from_utf8(output.stderr.clone()).unwrap()
}

/// A usage error: exit status 2, nothing on stdout, usage on stderr.
fn assert_usage_error(output: &Output, message: &str) {
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    let stderr = stderr(output);
    assert!(stderr.contains(message), "{stderr}");
    assert!(stderr.contains("Usage: tmcore"), "{stderr}");
}

#[test]
fn schema_prints_the_snapshot_json_schema() {
    let output = tmcore(&["schema"]);

    assert!(output.status.success());
    let schema: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(schema["title"], "Snapshot");
    assert!(schema["properties"]["processes"].is_object());

    let output = tmcore(&["schema", "--history"]);
    assert!(output.status.success());
    let schema: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(schema["title"], "HistoryPoint");
    assert!(schema["$defs"]["Rollup"].is_object());
    assert!(schema["$defs"]["Snapshot"].is_object());
}

#[test]
fn version_reports_binary_and_schema_version() {
    let output = tmcore(&["--version"]);

    assert!(output.status.success());
    let expected = format!(
        "tmcore {} (schema v{})\n",
        env!("CARGO_PKG_VERSION"),
        tm_schema::SCHEMA_VERSION
    );
    assert_eq!(stdout(&output), expected);
}

#[test]
fn help_prints_usage_on_stdout() {
    let output = tmcore(&["--help"]);

    assert!(output.status.success());
    assert!(stdout(&output).starts_with("Usage: tmcore"));
    assert!(output.stderr.is_empty());
}

#[test]
fn command_line_mistakes_are_usage_errors() {
    assert_usage_error(&tmcore::<&str>(&[]), "missing command");
    assert_usage_error(&tmcore(&["frobnicate"]), "unknown command \"frobnicate\"");
    assert_usage_error(&tmcore(&["schema", "extra"]), "unexpected argument");
    assert_usage_error(&tmcore(&["query", "--bogus"]), "invalid option '--bogus'");
    assert_usage_error(
        &tmcore(&["query", "--interval-ms", "1"]),
        "between 50 and 60000",
    );
    assert_usage_error(&tmcore(&["run", "--no-store"]), "--jsonl");
    assert_usage_error(&tmcore(&["query", "--at", "last tuesday"]), "cannot read");
}

#[test]
fn non_utf8_arguments_are_a_usage_error_not_a_panic() {
    let output = tmcore(&[OsStr::from_bytes(b"\xff\xfe")]);

    assert_usage_error(&output, "unknown command");
}

#[test]
fn control_characters_in_echoed_input_are_escaped() {
    for args in [&["\u{1b}[31mred"][..], &["query", "--\u{1b}[31mred"]] {
        let output = tmcore(args);

        assert_eq!(output.status.code(), Some(2));
        assert!(!stderr(&output).contains('\u{1b}'), "{}", stderr(&output));
    }
}

#[test]
fn query_prints_a_snapshot_that_includes_itself() {
    let child = command()
        .args(["query", "--interval-ms", "100"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let pid = child.id();
    let output = child.wait_with_output().unwrap();

    assert!(output.status.success());
    let text = stdout(&output);
    assert_eq!(text.lines().count(), 1, "compact output is one line");
    let snapshot: Snapshot = serde_json::from_str(&text).unwrap();
    assert_eq!(snapshot.schema_version, tm_schema::SCHEMA_VERSION);
    assert!(snapshot.interval_ms >= 100);
    let me = snapshot
        .processes
        .iter()
        .find(|process| process.pid == pid)
        .expect("tmcore sees itself");
    assert_eq!(me.name, "tmcore");
    assert_eq!(me.cmdline[1..], ["query", "--interval-ms", "100"]);
    assert!(me.cmdline_redacted);
}

#[test]
fn query_pretty_prints_on_request() {
    let output = tmcore(&["query", "--pretty", "--interval-ms", "50"]);

    assert!(output.status.success());
    let text = stdout(&output);
    assert!(text.lines().count() > 20);
    serde_json::from_str::<Snapshot>(&text).unwrap();
}

#[test]
fn run_streams_one_snapshot_per_line_until_the_reader_leaves() {
    let mut child = command()
        .args(["run", "--jsonl", "--no-store", "--interval", "1"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();

    let first: Snapshot = serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap();
    let second: Snapshot = serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap();
    // Dropping the pipe is how a reader stops the stream.
    drop(lines);
    let status = child.wait().unwrap();

    assert!(second.taken_at_ms > first.taken_at_ms);
    assert!(
        (900..=1500).contains(&second.interval_ms),
        "{}",
        second.interval_ms
    );
    assert!(status.success(), "a closed pipe is a clean exit: {status}");
}

/// A recorder writing below `state`, sampling every second, not started.
fn recorder_command(state: &Path) -> Command {
    let mut recorder = command();
    recorder
        .args(["run", "--interval", "1", "--state-dir"])
        .arg(state)
        .stderr(Stdio::piped());
    recorder
}

/// Starts a recorder writing below `state`, sampling every second, and
/// waits until it is ready (see [`ready`]).
fn recorder(state: &Path) -> Child {
    ready(recorder_command(state))
}

/// How long a recorder may take to be ready before the test fails.
const READY_WITHIN: Duration = Duration::from_secs(30);

/// Starts `recorder`, printing its snapshots as well, and returns once
/// it has printed two: its stop signals are set up by the first, and the
/// first snapshot has been taken in by its history before the second is
/// printed. A machine of any speed is ready by then, where a fixed wait
/// guessed at it. What it prints after that is read and passed over, so
/// that a full pipe never holds it up.
fn ready(mut recorder: Command) -> Child {
    let mut child = recorder
        .arg("--jsonl")
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let printed = BufReader::new(child.stdout.take().unwrap());
    let (lines, seen) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in printed.split(b'\n') {
            if line.is_err() {
                return;
            }
            // Nobody listens once it is ready: reading goes on all the same.
            let _ = lines.send(());
        }
    });
    let began = std::time::Instant::now();
    for _ in 0..2 {
        let left = READY_WITHIN.saturating_sub(began.elapsed());
        if seen.recv_timeout(left).is_err() {
            let _ = child.kill();
            let status = child.wait().unwrap();
            let mut said = String::new();
            if let Some(mut stderr) = child.stderr.take() {
                let _ = stderr.read_to_string(&mut said);
            }
            panic!("the recorder was not ready within {READY_WITHIN:?} ({status}): {said}");
        }
    }
    child
}

/// Asks a running tmcore to stop, as `systemctl stop` or Ctrl-C would.
fn terminate(child: &Child) {
    let status = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(status.success());
}

fn with_state<S: AsRef<OsStr>>(args: &[S], state: &Path) -> Output {
    command()
        .args(args)
        .arg("--state-dir")
        .arg(state)
        .output()
        .unwrap()
}

/// What the user's file says is for the history alone, if that is all it
/// is for: what is printed live stays as asked for on the command line.
#[test]
fn the_history_can_hold_less_of_command_lines_than_is_shown_live() {
    let dir = TempDir::new().unwrap();
    std::fs::create_dir(dir.path().join("tm")).unwrap();
    let rules = dir.path().join("tm/redact");
    std::fs::write(&rules, "output history hidden\n").unwrap();
    let run = |more: &[&str]| {
        let mut run = command();
        run.env("XDG_CONFIG_HOME", dir.path());
        run.args(["run", "--interval", "1", "--jsonl"]).args(more);
        run.arg("--state-dir").arg(dir.path());
        run.stdout(Stdio::piped()).stderr(Stdio::piped());
        run.spawn().unwrap()
    };
    let line_of = |snapshot: &Snapshot, pid: u32| {
        let mut found = snapshot.processes.iter().filter(|p| p.pid == pid);
        found.next().unwrap().cmdline.clone()
    };

    let mut recording = run(&["--no-redact"]);
    let mut lines = BufReader::new(recording.stdout.take().unwrap()).lines();
    let live: Snapshot = serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap();
    let shown = line_of(&live, recording.id());
    assert!(shown.contains(&"--no-redact".to_owned()), "{shown:?}");
    // Once the second is out, the first is in the history.
    lines.next().unwrap().unwrap();
    terminate(&recording);
    assert!(recording.wait().unwrap().success());
    let answer = with_state(&["query", "--at", "now"], dir.path());
    let point: HistoryPoint = serde_json::from_str(&stdout(&answer)).unwrap();
    let kept = point.snapshot.unwrap();
    assert_eq!(line_of(&kept, recording.id()), [&shown[0], "***"]);
    assert!(
        kept.processes
            .iter()
            .all(|process| process.cmdline_redacted)
    );

    std::fs::write(&rules, "output history hiden\n").unwrap();
    let refused = run(&[]).wait_with_output().unwrap();
    assert_eq!(refused.status.code(), Some(3));
    assert!(refused.stdout.is_empty());
    assert!(stderr(&refused).contains("tm/redact: line 1: "));
}

#[test]
fn run_records_history_that_survives_a_stop_and_can_be_queried() {
    let state = TempDir::new().unwrap();
    let mut recording = recorder(state.path());
    terminate(&recording);
    let status = recording.wait().unwrap();
    assert!(status.success(), "a stop signal is a clean exit: {status}");

    // The snapshots of the unfinished minute were written out on the way.
    let report = with_state(&["history"], state.path());
    assert!(report.status.success(), "{}", stderr(&report));
    let report: serde_json::Value = serde_json::from_str(&stdout(&report)).unwrap();
    assert!(report["dir"].as_str().unwrap().ends_with("/history"));
    assert!(report["full"]["records"].as_u64().unwrap() >= 1);
    assert_eq!(report["full"]["records"], report["rollup"]["records"]);
    assert!(report["disk_bytes"].as_u64().unwrap() > 0);

    let answer = with_state(&["query", "--at", "now"], state.path());
    assert!(answer.status.success(), "{}", stderr(&answer));
    let point: HistoryPoint = serde_json::from_str(&stdout(&answer)).unwrap();
    assert_eq!(point.resolution, Resolution::Full);
    let snapshot = point.snapshot.unwrap();
    assert!(snapshot.taken_at_ms <= point.requested_ms);
    assert!(
        snapshot
            .processes
            .iter()
            .any(|process| process.name == "tmcore")
    );

    // An idle test machine has no OOM kills or pressure spikes to show, but
    // the question is answered.
    let events = with_state(&["events", "--since", "1h ago"], state.path());
    assert!(events.status.success(), "{}", stderr(&events));
    let events: Vec<tm_schema::Event> = serde_json::from_str(&stdout(&events)).unwrap();
    assert!(events.iter().all(|event| event.at_ms > 0));
    let mistyped = with_state(&["events", "--since", "yesterday-ish"], state.path());
    assert_eq!(mistyped.status.code(), Some(2));

    let too_early = with_state(&["query", "--at", "2h ago"], state.path());
    assert_eq!(too_early.status.code(), Some(1));
    assert!(too_early.stdout.is_empty());
    assert!(stderr(&too_early).contains("nothing was recorded around that time"));
}

#[test]
fn a_recorder_says_when_its_size_limit_removes_history() {
    // On disk beside the build, not in the system's temporary directory:
    // it is 70 MiB of a real snapshot of this machine. A run of this test
    // that is killed leaves it behind, and its recorder running if that
    // had started; a later run removes what an earlier one left. Not what
    // is younger than ten minutes, though: that may be another run of
    // this test, at work beside the same build.
    let beside_build = Path::new(env!("CARGO_TARGET_TMPDIR"));
    let ours = "removal-report-";
    for left in std::fs::read_dir(beside_build).unwrap().flatten() {
        let stale = left
            .metadata()
            .and_then(|made| made.modified())
            .is_ok_and(|at| at.elapsed().is_ok_and(|age| age > Duration::from_secs(600)));
        if stale && left.file_name().to_string_lossy().starts_with(ours) {
            let _ = std::fs::remove_dir_all(left.path());
        }
    }
    let state = tempfile::Builder::new()
        .prefix(ours)
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir_in(beside_build)
        .unwrap();
    // History from earlier today that takes more than the limit the
    // recorder is about to be given: five hours of about 14 MiB each, in
    // text that does not compress away.
    let mut snapshot: Snapshot = serde_json::from_str(&stdout(&tmcore(&["query"]))).unwrap();
    let now_ms = snapshot.taken_at_ms;
    let mut state_of = 0x9E37_79B9_7F4A_7C15_u64;
    let bulk: String = (0..24 << 20)
        .map(|_| {
            state_of ^= state_of << 13;
            state_of ^= state_of >> 7;
            state_of ^= state_of << 17;
            char::from(b'a' + (state_of % 26) as u8)
        })
        .collect();
    snapshot.capabilities.collectors.push(CollectorStatus {
        name: "bulk".into(),
        available: true,
        reason: Some(bulk),
    });
    {
        let mut store = Store::open(Config::new(state.path().join("history"))).unwrap();
        for hours_ago in (2..=6).rev() {
            snapshot.taken_at_ms = now_ms - hours_ago * 3_600_000;
            store.record(&mut snapshot.clone()).unwrap();
        }
        store.flush().unwrap();
        assert_eq!(store.removed_for_size(), tm_store::Removed::default());
    }

    let mut recording = command();
    recording
        .args(["run", "--interval", "1", "--max-mb", "64", "--state-dir"])
        .arg(state.path())
        .stderr(Stdio::piped());
    let recording = ready(recording);
    terminate(&recording);
    let output = recording.wait_with_output().unwrap();

    assert!(output.status.success(), "{}", stderr(&output));
    let said = stderr(&output);
    assert!(said.contains("history removed for its size"), "{said}");
    assert!(said.contains("none of summaries, none of events"), "{said}");
    assert!(said.contains("MiB of full snapshots"), "{said}");
    // And it was: the oldest hours are gone, the newest is not.
    let report = with_state(&["history"], state.path());
    let report: serde_json::Value = serde_json::from_str(&stdout(&report)).unwrap();
    assert!(
        report["disk_bytes"].as_u64().unwrap() <= 64 << 20,
        "{report}"
    );
    // Not by their number: the recorder adds as many as it has time for.
    let oldest_ms = report["full"]["oldest_ms"].as_u64().unwrap();
    assert!(oldest_ms > now_ms - 6 * 3_600_000, "{report}");
}

#[test]
fn a_killed_recorder_keeps_what_it_had_written() {
    let clock = || {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
        now.unwrap().as_secs()
    };
    // Kills the recorder when it goes out of scope, so that a failure on
    // the way does not leave one running.
    struct Recording(std::process::Child);
    impl Drop for Recording {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    // A minute that ends while this runs spoils it: the end of a minute
    // writes at any setting, and what is to be seen is a write that only
    // the setting explains. So it starts where the minute has room, and
    // tries once more if a slow machine ran it over the end all the same.
    // The write comes at most ten seconds after the recorder's first
    // sample; the wait of 23 leaves about twelve for a slow start.
    for attempt in 1..=2 {
        while clock() % 60 > 35 {
            std::thread::sleep(Duration::from_millis(250));
        }
        let state = TempDir::new().unwrap();
        let began_in = clock() / 60;
        let recording = command()
            .args(["run", "--interval", "1", "--write-every", "10"])
            .arg("--state-dir")
            .arg(state.path())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let recording = Recording(recording);
        // How many records of snapshots and of summaries the history holds.
        let records = || {
            let report = with_state(&["history"], state.path());
            let report = serde_json::from_str::<serde_json::Value>(&stdout(&report)).ok();
            let of = |tier: &str| {
                report
                    .as_ref()
                    .and_then(|all| all[tier]["records"].as_u64())
            };
            (of("full").unwrap_or(0), of("rollup").unwrap_or(0))
        };
        // A stretch of ten seconds on the clock ends within ten seconds,
        // and is written with the first sample after it.
        let began = std::time::Instant::now();
        while records().0 == 0 && began.elapsed() < Duration::from_secs(23) {
            std::thread::sleep(Duration::from_millis(200));
        }
        let (written, summaries) = records();
        let same_minute = clock() / 60 == began_in;
        // No signal it can answer: nothing more is written out.
        drop(recording);
        if !same_minute {
            assert!(attempt < 2, "the minute ended during both tries");
            continue;
        }

        assert!(written >= 1, "nothing was written within 23 seconds");
        // Written because the stretch ended: the minute has not.
        assert_eq!(summaries, 0);
        assert!(records().0 >= written);
        let answer = with_state(&["query", "--at", "now"], state.path());
        assert!(answer.status.success(), "{}", stderr(&answer));
        let point: HistoryPoint = serde_json::from_str(&stdout(&answer)).unwrap();
        assert_eq!(point.resolution, Resolution::Full);
        // What was lost is the stretch in progress, not the minute.
        let lost_ms = point.requested_ms - point.snapshot.unwrap().taken_at_ms;
        assert!(lost_ms < 15_000, "{lost_ms} ms");

        // The next recorder makes the summary of what the killed one had
        // written, and says that it did.
        let mut next = recorder(state.path());
        terminate(&next);
        let mut said = String::new();
        next.stderr
            .take()
            .unwrap()
            .read_to_string(&mut said)
            .unwrap();
        assert!(next.wait().unwrap().success());
        assert!(said.contains("stopped without writing out"), "{said}");
        assert!(said.contains("one-minute summaries: 1,"), "{said}");
        return;
    }
}

#[test]
fn a_closed_terminal_or_a_quit_also_writes_out_the_unfinished_minute() {
    for signal in ["-HUP", "-QUIT"] {
        let state = TempDir::new().unwrap();
        let mut recording = recorder(state.path());
        let sent = Command::new("kill")
            .args([signal, &recording.id().to_string()])
            .status()
            .unwrap();
        assert!(sent.success());
        let status = recording.wait().unwrap();
        assert!(status.success(), "{signal}: {status}");

        let report = with_state(&["history"], state.path());
        assert!(report.status.success(), "{signal}: {}", stderr(&report));
        let report: serde_json::Value = serde_json::from_str(&stdout(&report)).unwrap();
        assert!(report["full"]["records"].as_u64().unwrap() >= 1, "{signal}");
    }
}

#[test]
fn a_recorder_that_cannot_write_out_its_last_minute_does_not_exit_cleanly() {
    let state = TempDir::new().unwrap();
    let mut recording = recorder(state.path());
    // Snapshots can no longer be written. As root that stops nothing, and
    // if a minute happened to end in the meantime the file is open
    // already: in both cases there is nothing to see.
    let full = state.path().join("history/full");
    let untouched = std::fs::read_dir(&full).unwrap().count() == 0;
    let read_only = std::fs::Permissions::from_mode(0o500);
    std::fs::set_permissions(&full, read_only).unwrap();
    let blocked = std::fs::File::create(full.join("probe")).is_err();

    terminate(&recording);
    let status = recording.wait().unwrap();
    let mut said = String::new();
    recording
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut said)
        .unwrap();

    let writable = std::fs::Permissions::from_mode(0o700);
    std::fs::set_permissions(&full, writable).unwrap();
    if blocked && untouched {
        assert!(!status.success(), "{status}");
        assert!(said.contains("denied"), "{said}");
    }
}

#[test]
fn damaged_event_records_are_reported_after_the_readable_ones() {
    let state = TempDir::new().unwrap();
    let mut recording = recorder(state.path());
    terminate(&recording);
    assert!(recording.wait().unwrap().success());
    // A record that is no record at all: a valid frame around garbage.
    let events = state.path().join("history/events");
    let mut frame = Vec::new();
    frame.extend_from_slice(b"TMS1");
    frame.extend_from_slice(&1_000u64.to_le_bytes());
    frame.extend_from_slice(&2_000u64.to_le_bytes());
    frame.extend_from_slice(&7u32.to_le_bytes());
    frame.extend_from_slice(b"garbage");
    std::fs::write(events.join("0000000000000000.seg"), frame).unwrap();

    let output = with_state(&["events"], state.path());

    assert_eq!(output.status.code(), Some(1));
    let listed: Vec<tm_schema::Event> = serde_json::from_str(&stdout(&output)).unwrap();
    assert!(listed.is_empty());
    assert!(
        stderr(&output).contains("1 damaged event record"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn only_one_recorder_may_use_a_state_directory() {
    let state = TempDir::new().unwrap();
    let mut first = recorder(state.path());

    let second = recorder_command(state.path()).output().unwrap();

    // A status of its own, which the shipped unit does not restart on.
    assert_eq!(second.status.code(), Some(3));
    assert!(
        stderr(&second).contains("another recorder"),
        "{}",
        stderr(&second)
    );
    terminate(&first);
    assert!(first.wait().unwrap().success());
}

#[test]
fn asking_about_history_that_does_not_exist_fails_plainly() {
    let state = TempDir::new().unwrap();

    for args in [&["history"][..], &["query", "--at", "now"]] {
        let output = with_state(args, state.path());

        assert_eq!(output.status.code(), Some(1));
        assert!(output.stdout.is_empty());
        assert!(
            stderr(&output).contains("no history in"),
            "{}",
            stderr(&output)
        );
    }
}

/// Starts a recorder like [`recorder`], writing every ten seconds.
fn recorder_writing_every_10(state: &Path) -> Child {
    let mut recorder = recorder_command(state);
    recorder.args(["--write-every", "10"]);
    ready(recorder)
}

fn said(child: &mut Child) -> String {
    let mut said = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut said)
        .unwrap();
    said
}

#[test]
fn a_recorder_that_cannot_write_carries_on_and_writes_again_once_it_can() {
    let state = TempDir::new().unwrap();
    let mut recording = recorder_writing_every_10(state.path());
    // As in the test of the last minute above: as root, or with a file
    // open already, there is nothing to see.
    let full = state.path().join("history/full");
    let untouched = std::fs::read_dir(&full).unwrap().count() == 0;
    std::fs::set_permissions(&full, std::fs::Permissions::from_mode(0o500)).unwrap();
    let blocked = std::fs::File::create(full.join("probe")).is_err();
    // At least two stretches end while it cannot be written: the
    // snapshots held between them must not pass for writing that works.
    std::thread::sleep(Duration::from_secs(25));
    let running_while_blocked = recording.try_wait().unwrap().is_none();
    std::fs::set_permissions(&full, std::fs::Permissions::from_mode(0o700)).unwrap();
    // And at least one after.
    std::thread::sleep(Duration::from_secs(12));

    terminate(&recording);
    let status = recording.wait().unwrap();
    let said = said(&mut recording);

    assert!(running_while_blocked, "{said}");
    assert!(status.success(), "{status}: {said}");
    if blocked && untouched {
        assert!(said.contains("writing history failed"), "{said}");
        assert!(said.contains("recording goes on"), "{said}");
        // Mended once, when a write went through after it was unblocked,
        // and not after each snapshot that was only held.
        assert_eq!(said.matches("works again").count(), 1, "{said}");
        // Of the two or three stretches that failed in a row.
        assert!(
            ["after 2 failure(s)", "after 3 failure(s)"]
                .iter()
                .any(|count| said.contains(count)),
            "{said}"
        );
        let mended = said.find("works again").unwrap();
        assert!(
            said.rfind("writing history failed").unwrap() < mended,
            "{said}"
        );
        let report = with_state(&["history"], state.path());
        let report: serde_json::Value = serde_json::from_str(&stdout(&report)).unwrap();
        assert!(report["full"]["records"].as_u64().unwrap() >= 1, "{said}");
    }
}

#[test]
fn a_recorder_whose_history_directory_goes_stops() {
    let state = TempDir::new().unwrap();
    let mut recording = recorder_writing_every_10(state.path());
    let history = state.path().join("history");
    let untouched = std::fs::read_dir(history.join("full")).unwrap().count() == 0;
    std::fs::remove_dir_all(&history).unwrap();

    // A stretch ends within ten seconds; its write finds nothing there.
    let status = exit_within(&mut recording, Duration::from_secs(15));
    let said = said(&mut recording);

    if untouched {
        // On its own, and not refused: a unit starts it again, to make
        // the directory anew.
        let status = status.expect("it stops on its own");
        assert_eq!(status.code(), Some(1), "{said}");
        assert!(!history.exists(), "it is not made again by this recorder");
    }
}

/// Waits for a child to exit on its own, for `limit` at most; stops it
/// if it has not, and says `None`.
fn exit_within(child: &mut Child, limit: Duration) -> Option<std::process::ExitStatus> {
    let started = std::time::Instant::now();
    while started.elapsed() < limit {
        if let Some(status) = child.try_wait().unwrap() {
            return Some(status);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    terminate(child);
    child.wait().unwrap();
    None
}

#[test]
fn a_recorder_whose_lock_is_removed_stops() {
    let state = TempDir::new().unwrap();
    let mut recording = recorder_writing_every_10(state.path());
    std::fs::remove_file(state.path().join("history/lock")).unwrap();

    // Seen at the next write, within ten seconds.
    let status = exit_within(&mut recording, Duration::from_secs(15));
    let said = said(&mut recording);

    let status = status.expect("it stops on its own");
    assert_eq!(status.code(), Some(1), "{said}");
    assert!(said.contains("lock file was removed or replaced"), "{said}");
}

#[test]
fn a_history_that_is_a_file_is_refused_with_a_status_of_its_own() {
    let state = TempDir::new().unwrap();
    let history = state.path().join("history");
    std::fs::write(&history, b"mine").unwrap();

    let output = with_state(&["run", "--interval", "1"], state.path());

    assert_eq!(output.status.code(), Some(3));
    assert!(
        stderr(&output).contains("is not a directory"),
        "{}",
        stderr(&output)
    );
    assert!(!stderr(&output).contains("Usage:"), "{}", stderr(&output));
}
