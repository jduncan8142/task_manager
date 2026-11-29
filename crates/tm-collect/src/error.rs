// SPDX-License-Identifier: GPL-3.0-or-later
use std::fmt;
use std::io;

/// Why a sample could not be taken. Only host-level files are fatal; a
/// process or cgroup that vanishes mid-read is skipped instead.
#[derive(Debug)]
pub enum Error {
    Read { path: String, source: io::Error },
    Parse { path: String },
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Read { path, source } => write!(f, "cannot read /{path}: {source}"),
            Error::Parse { path } => write!(f, "unexpected content in /{path}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Read { source, .. } => Some(source),
            Error::Parse { .. } => None,
        }
    }
}
