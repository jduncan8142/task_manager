// SPDX-License-Identifier: GPL-3.0-or-later
//! `tm-mcp`: lets an AI client look at this machine and at the hosts of
//! tm's list over the Model Context Protocol. It only reads.
//!
//! What it passes on was chosen by whoever runs things on those hosts, and
//! goes to a language model, which may take text for instructions. So its
//! answers are fields and not prose, text of a host's is cut and escaped
//! ([`text::HostText`]), and the model can reach only the hosts that the
//! user named.

pub mod answer;
pub mod args;
pub mod http;
pub mod text;
pub mod tools;

use std::io::Write;
use std::path::PathBuf;

use rmcp::ServiceExt;
use rmcp::transport::async_rw::AsyncRwTransport;
use tm_client::clock::Clock;
use tm_client::hosts::Host;
use tm_client::rules::Masking;
use tm_client::session::Ways;
use tm_schema::text::printable;
use tokio::io::{AsyncRead, AsyncWrite};

/// Longest message read from the client. A call is a few hundred bytes. (What
/// is wrong in one may be told back to the client in full.)
const MAX_MESSAGE_BYTES: usize = 1 << 18;

/// What the server finds on the machine it runs on, and whom it is for.
#[derive(Debug, Clone)]
pub struct Setup {
    pub ways: Ways,
    pub hosts: Reachable,
    /// How command lines are masked.
    pub masking: Masking,
    pub clock: Clock,
}

/// The hosts that a client may ask about.
#[derive(Debug, Clone)]
pub enum Reachable {
    /// Those named on the command line.
    Only(Vec<Host>),
    /// This machine, and those of tm's list, whether or not the file is
    /// there.
    Listed(Option<PathBuf>),
}

/// Writes a line for whoever runs this: stdout may be the client's.
pub fn say(line: &str) {
    // There is nobody to tell if this fails.
    let _ = writeln!(std::io::stderr(), "tm-mcp: {}", printable(line));
}

/// Serves one client until it goes away.
pub async fn serve(
    setup: Setup,
    input: impl AsyncRead + Send + Unpin + 'static,
    output: impl AsyncWrite + Send + Unpin + 'static,
) -> Result<(), String> {
    let transport = AsyncRwTransport::new(input, output).with_max_line_length(MAX_MESSAGE_BYTES);
    let server = tools::Server::new(setup);
    let running = server
        .serve(transport)
        .await
        .map_err(|error| error.to_string())?;
    running.waiting().await.map_err(|error| error.to_string())?;
    Ok(())
}
