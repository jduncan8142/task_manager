// SPDX-License-Identifier: GPL-3.0-or-later
//! The live view: a terminal's whole screen, until it is quit.

mod app;
mod draw;
pub mod worker;

use std::io;
use std::sync::{Arc, mpsc};
use std::time::Duration;

use ratatui::crossterm::event::{self, Event, KeyEventKind};
use tm_client::hosts::Host;
use tm_client::leash::Leash;

use crate::Setup;
use crate::users::Users;
use app::{App, Ask};
use draw::Paint;
use worker::{Desk, Worker};

/// How long news can wait for the screen. Keys do not wait.
const LOOK_EVERY: Duration = Duration::from_millis(100);
/// Redrawn at least so often, for what counts down.
const DRAW_EVERY: u32 = 10;
/// Most news waiting for the screen; a worker with more to say waits.
const MAX_NEWS: usize = 64;

/// What is shown first.
#[derive(Debug)]
pub struct Start {
    /// The hosts to switch between, the first shown first.
    pub hosts: Vec<Host>,
    /// How many of them, from the first, are reached at once; the others
    /// when they are shown.
    pub open: usize,
    pub at_ms: Option<u64>,
    pub redact: bool,
}

/// Runs the live view on this process's terminal.
pub fn run(start: Start, setup: &Setup, color: bool) -> io::Result<()> {
    let leash = Leash::default();
    let (sender, news) = mpsc::sync_channel(MAX_NEWS);
    let mut desks = Vec::new();
    for (index, host) in start.hosts.iter().enumerate() {
        let desk = Arc::new(Desk::default());
        desks.push(Arc::clone(&desk));
        Worker {
            index,
            host: host.clone(),
            ways: setup.ways.clone(),
            redact: start.redact,
            leash: leash.clone(),
            desk,
            news: sender.clone(),
        }
        .start()?;
    }
    drop(sender);
    let mut app = App::new(setup.clock.clone(), start.hosts, start.open, start.at_ms);
    let paint = Paint {
        color,
        users: Users::of_this_machine(),
    };
    // Also puts the terminal back if this panics.
    let shown = ratatui::try_init().and_then(|mut terminal| {
        let mut looks = 0;
        while !app.quit {
            app.tick();
            for ask in app.asks() {
                match ask {
                    Ask::Watch(host, watch) => desks[host].watch(watch),
                    Ask::At(host, at_ms) => desks[host].at(at_ms),
                    Ask::Period(host, period) => desks[host].period(period),
                    Ask::Retry(host) => desks[host].retry(),
                }
            }
            if looks % DRAW_EVERY == 0 {
                terminal.draw(|frame| draw::draw(frame, &mut app, &paint))?;
            }
            looks += 1;
            if event::poll(LOOK_EVERY)? {
                // All that were typed meanwhile, before anything is drawn.
                loop {
                    match event::read()? {
                        Event::Key(key) if key.kind != KeyEventKind::Release => app.key(key),
                        _ => {}
                    }
                    if app.quit || !event::poll(Duration::ZERO)? {
                        break;
                    }
                }
                looks = 0;
            }
            for (index, news) in news.try_iter().take(MAX_NEWS) {
                app.news(index, news);
                looks = 0;
            }
        }
        Ok(())
    });
    let restored = ratatui::try_restore();
    for desk in &desks {
        desk.quit();
    }
    leash.end();
    shown.and(restored)
}
