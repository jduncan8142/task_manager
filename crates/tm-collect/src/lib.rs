// SPDX-License-Identifier: GPL-3.0-or-later
//! Collectors: read kernel interfaces through a [`Source`] and turn them into
//! [`tm_schema`] snapshots.
//!
//! Reading is kept apart from parsing. A [`Source`] hands back raw file
//! contents, from the local filesystem ([`LocalFs`]) or from files captured
//! elsewhere ([`MemSource`]); the functions in [`parse`] are pure. Everything
//! read is treated as untrusted: parsers never panic, sizes are capped, and
//! values that would not survive JSON (NaN, infinities) are rejected.

mod error;
pub mod parse;
pub mod redact;
pub mod rules;
mod sampler;
mod source;

pub use error::Error;
pub use sampler::{HostFacts, Options, Sampler};
pub use source::{LocalFs, MAX_FILE_BYTES, MemSource, Source};
