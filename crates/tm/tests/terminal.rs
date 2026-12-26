// SPDX-License-Identifier: GPL-3.0-or-later
//! The live view on a terminal.

use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::process::ExitStatusExt;
use std::process::{Child, Command, ExitStatus};
use std::time::{Duration, Instant};

use rustix::fs::{OFlags, fcntl_setfl};
use rustix::process::{Pid, Signal, kill_process};
use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};
use rustix::termios::{LocalModes, Winsize, tcgetattr, tcsetwinsize};
use tempfile::TempDir;

/// `tm` on a terminal of its own, which this holds the other end of.
struct Shown {
    tm: Child,
    terminal: File,
    said: String,
    _home: TempDir,
}

impl Shown {
    fn start() -> Self {
        let home = TempDir::new().unwrap();
        let terminal =
            openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY | OpenptFlags::CLOEXEC).unwrap();
        grantpt(&terminal).unwrap();
        unlockpt(&terminal).unwrap();
        let size = Winsize {
            ws_row: 24,
            ws_col: 80,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        tcsetwinsize(&terminal, size).unwrap();
        fcntl_setfl(&terminal, OFlags::NONBLOCK).unwrap();
        let name = ptsname(&terminal, Vec::new()).unwrap();
        let screen = || {
            let mut both = OpenOptions::new();
            both.read(true).write(true);
            both.open(name.to_str().unwrap()).unwrap()
        };
        // No recorder of this home; a tmcore is started if one is built.
        let tm = Command::new(env!("CARGO_BIN_EXE_tm"))
            .env_clear()
            .env("HOME", home.path())
            .env("XDG_RUNTIME_DIR", home.path())
            .env("TERM", "xterm")
            .stdin(screen())
            .stdout(screen())
            .stderr(screen())
            .spawn()
            .unwrap();
        let mut shown = Self {
            tm,
            terminal: terminal.into(),
            said: String::new(),
            _home: home,
        };
        shown.until("Help");
        shown
    }

    fn read(&mut self) {
        let mut bytes = [0; 4096];
        while let Ok(count @ 1..) = self.terminal.read(&mut bytes) {
            self.said += &String::from_utf8_lossy(&bytes[..count]);
        }
    }

    fn until(&mut self, text: &str) {
        let started = Instant::now();
        while !self.said.contains(text) {
            assert!(started.elapsed() < Duration::from_secs(20), "{}", self.said);
            std::thread::sleep(Duration::from_millis(20));
            self.read();
        }
    }

    fn ended(&mut self) -> ExitStatus {
        let started = Instant::now();
        loop {
            if let Some(status) = self.tm.try_wait().unwrap() {
                return status;
            }
            assert!(started.elapsed() < Duration::from_secs(20), "still there");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// The terminal is as it was before.
    fn is_restored(&mut self) {
        self.until("\u{1b}[?1049l");
        let modes = tcgetattr(&self.terminal).unwrap().local_modes;
        assert!(modes.contains(LocalModes::ICANON | LocalModes::ECHO));
    }
}

impl Drop for Shown {
    fn drop(&mut self) {
        let _ = self.tm.kill();
        let _ = self.tm.wait();
    }
}

#[test]
fn a_key_quits_and_the_terminal_is_as_before() {
    let mut shown = Shown::start();
    shown.terminal.write_all(b"q").unwrap();
    assert!(shown.ended().success());
    shown.is_restored();
}

#[test]
fn told_to_end_it_puts_the_terminal_back() {
    let mut shown = Shown::start();
    let pid = Pid::from_child(&shown.tm);
    kill_process(pid, Signal::TERM).unwrap();
    assert_eq!(shown.ended().signal(), None);
    shown.is_restored();
}

#[test]
fn it_ends_when_the_window_is_closed() {
    let mut shown = Shown::start();
    shown.terminal = File::open("/dev/null").unwrap();
    // Not by a panic on the way out.
    assert_eq!(shown.ended().code(), Some(1));
}
