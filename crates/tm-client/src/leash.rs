// SPDX-License-Identifier: GPL-3.0-or-later
//! The programs a session runs (ssh, tmcore), so that whoever waits for
//! it can end them, which ends the session, from another thread.

use std::io;
use std::path::PathBuf;
use std::process::{Child, ExitStatus};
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
    children: Vec<Weak<Mutex<Child>>>,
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
            let _ = lock(&child).kill();
        }
    }

    /// Takes a program just started.
    pub(crate) fn hold(&self, child: Child) -> Running {
        let child = Arc::new(Mutex::new(child));
        let mut held = lock(&self.0);
        if held.ended {
            let _ = lock(&child).kill();
        }
        held.children.retain(|child| child.strong_count() > 0);
        held.children.push(Arc::downgrade(&child));
        Running(child)
    }
}

/// A program that is ended when this is dropped.
#[derive(Debug)]
pub(crate) struct Running(Arc<Mutex<Child>>);

impl Running {
    /// Ends it and returns how it ended. Killed before it is waited for:
    /// never a pid gone to another process.
    pub(crate) fn end(&self) -> io::Result<ExitStatus> {
        let mut child = lock(&self.0);
        let _ = child.kill();
        child.wait()
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.end();
    }
}
