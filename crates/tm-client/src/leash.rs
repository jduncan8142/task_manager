// SPDX-License-Identifier: GPL-3.0-or-later
//! What a session talks through (ssh, a tmcore, a recorder's socket), so
//! that whoever waits for it can end that, and with it the session, from
//! another thread.

use std::io::{self, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, ExitStatus};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

use tm_collect::rules::Masking;

/// How a host is reached.
#[derive(Debug, Clone)]
pub struct Reach {
    /// The program run as `ssh`.
    pub ssh: PathBuf,
    /// How command lines are masked. The other end is only told whether to.
    pub masking: Masking,
    pub leash: Leash,
}

impl Reach {
    /// With `ssh`, command lines masked.
    pub fn by(ssh: impl Into<PathBuf>) -> Self {
        Self {
            ssh: ssh.into(),
            masking: Masking::default(),
            leash: Leash::default(),
        }
    }
}

/// Holds the programs started with it, for as long as they run, and the
/// sockets, for as long as they are open.
#[derive(Debug, Clone, Default)]
pub struct Leash(Arc<Mutex<Held>>);

#[derive(Debug, Default)]
struct Held {
    ended: bool,
    children: Vec<Weak<Mutex<Program>>>,
    sockets: Vec<Weak<UnixStream>>,
}

/// The end of a socket that is written to.
pub(crate) struct Line(Arc<UnixStream>);

impl Write for Line {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        (&*self.0).write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        (&*self.0).flush()
    }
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
    /// Ends every program and socket held, and any that comes after.
    pub fn end(&self) {
        let mut held = lock(&self.0);
        held.ended = true;
        for child in held.children.drain(..).filter_map(|child| child.upgrade()) {
            lock(&child).kill();
        }
        for socket in held.sockets.drain(..).filter_map(|held| held.upgrade()) {
            let _ = socket.shutdown(Shutdown::Both);
        }
    }

    /// Holds a socket for as long as what this returns is there.
    pub(crate) fn hold_socket(&self, socket: UnixStream) -> Line {
        let socket = Arc::new(socket);
        let mut held = lock(&self.0);
        if held.ended {
            let _ = socket.shutdown(Shutdown::Both);
        }
        held.sockets.retain(|socket| socket.strong_count() > 0);
        held.sockets.push(Arc::downgrade(&socket));
        Line(socket)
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

    #[test]
    fn a_socket_that_is_waited_for_ends_too() {
        let leash = Leash::default();
        let (here, _there) = UnixStream::pair().unwrap();
        let mut output = here.try_clone().unwrap();
        let _line = leash.hold_socket(here);
        let waiting = std::thread::spawn(move || output.read(&mut [0; 8]).unwrap());
        leash.end();
        assert_eq!(waiting.join().unwrap(), 0);
        // And one that comes after.
        let (late, _there) = UnixStream::pair().unwrap();
        let mut output = late.try_clone().unwrap();
        let _line = leash.hold_socket(late);
        assert_eq!(output.read(&mut [0; 8]).unwrap(), 0);
    }
}
