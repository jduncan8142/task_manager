// SPDX-License-Identifier: GPL-3.0-or-later
//! The programs a session runs (ssh, tmcore), so that whoever waits for
//! it can end them, which ends the session, from another thread.

use std::io;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, ExitStatus};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

/// How a host is reached.
#[derive(Debug, Clone)]
pub struct Reach {
    /// The program run as `ssh`.
    pub ssh: PathBuf,
    /// Have the other end mask command lines.
    pub redact: bool,
    pub leash: Leash,
}

impl Reach {
    /// With `ssh`, command lines masked.
    pub fn by(ssh: impl Into<PathBuf>) -> Self {
        Self {
            ssh: ssh.into(),
            redact: true,
            leash: Leash::default(),
        }
    }
}

/// Holds the programs started with it, for as long as they run.
#[derive(Debug, Clone, Default)]
pub struct Leash(Arc<Mutex<Held>>);

#[derive(Debug, Default)]
struct Held {
    ended: bool,
    children: Vec<Weak<Mutex<Program>>>,
}

/// A program, started as the leader of a process group of its own, so
/// that what it started (the `ProxyCommand` of an ssh) ends with it. The
/// group is not the terminal's: a Ctrl-C there is not for it.
#[derive(Debug)]
struct Program {
    child: Child,
    /// It was waited for: its pid may be another's by now.
    gone: bool,
}

impl Program {
    fn kill(&mut self) {
        if self.gone {
            return;
        }
        if let Some(group) = rustix::process::Pid::from_raw(self.child.id() as i32) {
            let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
        }
        let _ = self.child.kill();
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Leash {
    /// Ends every program held, and any that is started with it after.
    pub fn end(&self) {
        let mut held = lock(&self.0);
        held.ended = true;
        for child in held.children.drain(..).filter_map(|child| child.upgrade()) {
            lock(&child).kill();
        }
    }

    /// Starts a program, and returns it with its pipes beside it.
    pub(crate) fn start(&self, command: &mut Command) -> io::Result<(Running, Pipes)> {
        let mut child = command.process_group(0).spawn()?;
        let pipes = (child.stdin.take(), child.stdout.take(), child.stderr.take());
        Ok((self.hold(child), pipes))
    }

    fn hold(&self, child: Child) -> Running {
        let child = Arc::new(Mutex::new(Program { child, gone: false }));
        let mut held = lock(&self.0);
        if held.ended {
            lock(&child).kill();
        }
        held.children.retain(|child| child.strong_count() > 0);
        held.children.push(Arc::downgrade(&child));
        Running(child)
    }
}

pub(crate) type Pipes = (Option<ChildStdin>, Option<ChildStdout>, Option<ChildStderr>);

/// A program that is ended when this is dropped.
#[derive(Debug)]
pub(crate) struct Running(Arc<Mutex<Program>>);

impl Running {
    /// Ends it and returns how it ended. Killed before it is waited for:
    /// never a pid gone to another process.
    pub(crate) fn end(&self) -> io::Result<ExitStatus> {
        let mut program = lock(&self.0);
        program.kill();
        let status = program.child.wait();
        program.gone = true;
        status
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.end();
    }
}

#[cfg(test)]
mod tests {
    use std::io::Read;
    use std::process::Stdio;

    use super::*;

    #[test]
    fn what_a_program_started_ends_with_it() {
        // The inner sleep holds the output open for as long as it runs.
        let leash = Leash::default();
        let mut command = Command::new("sh");
        command
            .args(["-c", "sleep 60 & echo started; wait"])
            .stdout(Stdio::piped());
        let (running, (_, output, _)) = leash.start(&mut command).unwrap();
        let mut output = output.unwrap();
        let mut said = [0; 8];
        output.read_exact(&mut said).unwrap();
        let started = std::time::Instant::now();
        leash.end();
        assert_eq!(output.read(&mut said).unwrap(), 0);
        assert!(started.elapsed().as_secs() < 20);
        // Ended again, and once more when dropped, without harm.
        assert!(!running.end().unwrap().success());
        // What is started with it from now on is ended at once.
        let (late, _) = leash.start(Command::new("sleep").arg("60")).unwrap();
        assert!(!late.end().unwrap().success());
    }
}
