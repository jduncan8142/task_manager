// SPDX-License-Identifier: GPL-3.0-or-later
//! The recorder's Unix socket: the protocol (docs/protocol.md) for local
//! clients, and for `tmcore stdio` to pass a session on to.
//!
//! The socket is in a directory only its owner may enter, and is itself
//! the owner's only; each client's credentials are checked as well, so
//! that only the recorder's own user (or root) is served. In system
//! mode, where the recorder sees every user's processes, that means
//! root alone until answers are filtered for each caller (PLAN.md,
//! section 8; phase 6).

use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

use tm_schema::protocol::code;

use crate::server::{self, Context};

/// Most clients served at once. Each costs two threads, and one reader
/// process while it asks about history.
pub const MAX_CLIENTS: usize = 16;
/// How long a write to a client may wait for the client to read before
/// the client is let go: a client that stops reading must not hold the
/// snapshots it was being sent, or its thread, for ever.
pub const WRITE_TIMEOUT: Duration = Duration::from_secs(10);

/// A socket being listened on, removed when dropped.
pub struct Listening {
    path: PathBuf,
}

impl Drop for Listening {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Makes the socket at `path` and serves it from a thread of its own.
/// Refuses a directory that others may enter or that is not the
/// owner's, and a socket that another process is listening on.
pub fn listen(path: &Path, context: Arc<Context>) -> io::Result<Listening> {
    let dir = path
        .parent()
        .ok_or_else(|| io::Error::other("the socket's path has no directory"))?;
    private_dir(dir)?;
    match fs::symlink_metadata(path) {
        Ok(found) if found.file_type().is_socket() => {
            // One that answers belongs to a recorder that is running.
            if UnixStream::connect(path).is_ok() {
                return Err(io::Error::new(
                    io::ErrorKind::AddrInUse,
                    format!("another recorder listens on {}", path.display()),
                ));
            }
            fs::remove_file(path)?;
        }
        Ok(_) => {
            return Err(io::Error::other(format!(
                "{} is there and is not a socket; it is left as it is",
                path.display()
            )));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let listener = UnixListener::bind(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    let listening = Listening {
        path: path.to_owned(),
    };
    thread::spawn(move || accept(&listener, &context));
    Ok(listening)
}

/// Makes `dir` if it is not there, the owner's only, and refuses one
/// that is a link, not the owner's, or open to others.
fn private_dir(dir: &Path) -> io::Result<()> {
    match fs::DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    let found = fs::symlink_metadata(dir)?;
    let euid = rustix::process::geteuid().as_raw();
    if !found.is_dir() || found.uid() != euid || found.mode() & 0o077 != 0 {
        return Err(io::Error::other(format!(
            "{} must be a directory of this user's that nobody else may enter",
            dir.display()
        )));
    }
    Ok(())
}

fn accept(listener: &UnixListener, context: &Arc<Context>) {
    let clients = Arc::new(AtomicUsize::new(0));
    for stream in listener.incoming() {
        let Ok(stream) = stream else {
            // Out of descriptors, say: wait a little rather than spin.
            thread::sleep(Duration::from_millis(100));
            continue;
        };
        if !allowed(&stream) {
            continue;
        }
        let Some(counted) = Counted::new(&clients) else {
            refuse(stream, "too many clients at once");
            continue;
        };
        let context = Arc::clone(context);
        // Should the thread not start, the closure, and with it the
        // count, is dropped.
        let _ = thread::Builder::new().spawn(move || {
            let _counted = counted;
            let _ = serve(&context, stream);
        });
    }
}

/// One client counted toward [`MAX_CLIENTS`] until dropped.
struct Counted(Arc<AtomicUsize>);

impl Counted {
    fn new(clients: &Arc<AtomicUsize>) -> Option<Self> {
        clients
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |now| {
                (now < MAX_CLIENTS).then_some(now + 1)
            })
            .ok()
            .map(|_| Self(Arc::clone(clients)))
    }
}

impl Drop for Counted {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Whether the other end is this process's own user, or root.
fn allowed(stream: &UnixStream) -> bool {
    let euid = rustix::process::geteuid();
    rustix::net::sockopt::socket_peercred(stream)
        .is_ok_and(|peer| peer.uid == euid || peer.uid.is_root())
}

/// Tells a client it will not be served, without waiting on it.
fn refuse(mut stream: UnixStream, why: &str) {
    let _ = stream.set_write_timeout(Some(Duration::from_millis(100)));
    let message = serde_json::json!({
        "jsonrpc": "2.0", "id": null, "error": {"code": code::FAILED, "message": why}
    });
    let _ = writeln!(stream, "{message}");
}

fn serve(context: &Context, stream: UnixStream) -> io::Result<()> {
    stream.set_write_timeout(Some(WRITE_TIMEOUT))?;
    let input = stream.try_clone()?;
    let closer = stream.try_clone()?;
    server::serve(context, input, stream, move || {
        // Wakes a notice blocked on a client that went away.
        let _ = closer.shutdown(std::net::Shutdown::Both);
    })
}

/// Passes a session between standard input and output and the socket at
/// `path`, until either end closes. `None` if there is no recorder there
/// to pass it to.
///
/// A socket served by another user (other than root) is not trusted
/// with the session: answering is refused rather than falling back, so
/// that the mistake is seen.
pub fn relay(path: &Path) -> Option<io::Result<()>> {
    let stream = UnixStream::connect(path).ok()?;
    if !allowed(&stream) {
        return Some(Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{} is served by another user", path.display()),
        )));
    }
    Some(relay_on(stream))
}

fn relay_on(stream: UnixStream) -> io::Result<()> {
    let mut to_socket = stream.try_clone()?;
    let mut from_socket = stream;
    let writer = thread::spawn(move || {
        let copied = io::copy(&mut io::stdin().lock(), &mut to_socket);
        // The client is done asking; the recorder ends the session once
        // it has answered.
        let _ = to_socket.shutdown(std::net::Shutdown::Write);
        copied
    });
    let mut stdout = io::stdout().lock();
    let mut buffer = vec![0; 64 << 10];
    loop {
        let read = match from_socket.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        stdout.write_all(&buffer[..read])?;
        stdout.flush()?;
    }
    // The recorder ended the session: whatever stdin still holds is not
    // waited for.
    drop(writer);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_directory_must_be_the_owners_alone() {
        let root = tempfile::TempDir::new().unwrap();
        let made = root.path().join("made");
        private_dir(&made).unwrap();
        assert_eq!(fs::metadata(&made).unwrap().mode() & 0o777, 0o700);
        let open = root.path().join("open");
        fs::create_dir(&open).unwrap();
        fs::set_permissions(&open, fs::Permissions::from_mode(0o750)).unwrap();
        assert!(private_dir(&open).is_err());
        let link = root.path().join("link");
        std::os::unix::fs::symlink(&made, &link).unwrap();
        assert!(private_dir(&link).is_err());
    }

    #[test]
    fn clients_are_counted_until_they_go() {
        let clients = Arc::new(AtomicUsize::new(0));
        let mut counted: Vec<_> = (0..MAX_CLIENTS)
            .map(|_| Counted::new(&clients).unwrap())
            .collect();
        assert!(Counted::new(&clients).is_none());
        assert_eq!(clients.load(Ordering::Acquire), MAX_CLIENTS);
        counted.pop();
        assert!(Counted::new(&clients).is_some());
        drop(counted);
        assert_eq!(clients.load(Ordering::Acquire), 0);
    }
}
