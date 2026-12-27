// SPDX-License-Identifier: GPL-3.0-or-later
//! The live view: a terminal's whole screen, until it is quit.

mod app;
mod draw;
pub mod worker;

use std::io;
use std::panic;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::Duration;

use ratatui::crossterm::event::{self, Event, KeyEventKind};
use rustix::event::{PollFd, PollFlags, Timespec};
use rustix::io::Errno;
use signal_hook::consts::{SIGHUP, SIGTERM};
use signal_hook::iterator::Signals;
use tm_client::hosts::Host;
use tm_client::rules::Masking;

use crate::Setup;
use crate::users::Users;
use app::{App, Ask};
use draw::Paint;
use worker::{Desk, Worker};

/// How long news can wait for the screen. Keys do not wait.
const LOOK_EVERY: Duration = Duration::from_millis(100);
/// Redrawn at least so often, for what counts down.
const DRAW_EVERY: u32 = 10;
/// Most news waiting for the screen; a worker with more to say waits. Few,
/// as one can be a snapshot of many megabytes.
const MAX_NEWS: usize = 8;
/// Most news taken before the keys are looked at again.
const NEWS_AT_ONCE: usize = 64;

/// How long the screen has to put the terminal back once tm is to end.
const END_WITHIN: Duration = Duration::from_secs(2);

/// What is shown first.
#[derive(Debug)]
pub struct Start {
    /// The hosts to switch between, the first shown first.
    pub hosts: Vec<Host>,
    /// How many of them, from the first, are reached at once; the others
    /// when they are shown.
    pub open: usize,
    pub at_ms: Option<u64>,
    pub masking: Masking,
    /// What was wrong with tm's own list of hosts, if it could not be read.
    pub list_error: Option<String>,
}

/// The workers' desks. The workers end with it, however that is left, and
/// what they talk through.
struct Desks(Vec<Arc<Desk>>);

impl Drop for Desks {
    fn drop(&mut self) {
        for desk in &self.0 {
            desk.quit();
        }
    }
}

/// Takes the terminal. A panic on this thread puts it back; one on a
/// worker's is not to touch it.
fn take_terminal() -> io::Result<ratatui::DefaultTerminal> {
    let terminal = ratatui::try_init()?;
    let screen = thread::current().id();
    let hook = panic::take_hook();
    panic::set_hook(Box::new(move |info| {
        if thread::current().id() == screen {
            hook(info);
        }
    }));
    Ok(terminal)
}

/// Ends the live view when its window is closed or tm is told to end: the
/// sessions at once, and the screen when it next looks.
fn end_on_signal(desks: Vec<Arc<Desk>>, ended: Arc<AtomicBool>) -> io::Result<()> {
    let mut signals = Signals::new([SIGHUP, SIGTERM])?;
    thread::Builder::new()
        .name("signals".into())
        .spawn(move || {
            if signals.forever().next().is_some() {
                ended.store(true, Ordering::Relaxed);
                drop(Desks(desks));
                // It may never look, if what it waits for is gone.
                thread::sleep(END_WITHIN);
                std::process::exit(1);
            }
        })
        .map(|_| ())
}

/// Waits a moment for something typed. False if the terminal is gone:
/// `event::poll` would then not return.
fn wait_for_keys() -> io::Result<bool> {
    let input = io::stdin();
    let mut input = [PollFd::new(&input, PollFlags::IN)];
    let most = Timespec::try_from(LOOK_EVERY).map_err(io::Error::other)?;
    match rustix::event::poll(&mut input, Some(&most)) {
        // A signal, such as that the terminal has another size.
        Ok(_) | Err(Errno::INTR) => {}
        Err(error) => return Err(error.into()),
    }
    let gone = PollFlags::HUP | PollFlags::ERR | PollFlags::NVAL;
    Ok(!input[0].revents().intersects(gone))
}

/// Runs the live view on this process's terminal.
pub fn run(start: Start, setup: &Setup, color: bool) -> io::Result<()> {
    let (sender, news) = mpsc::sync_channel(MAX_NEWS);
    let mut desks = Desks(Vec::new());
    for (index, host) in start.hosts.iter().enumerate() {
        let desk = Arc::new(Desk::default());
        desks.0.push(Arc::clone(&desk));
        Worker {
            index,
            host: host.clone(),
            ways: setup.ways.clone(),
            masking: start.masking.clone(),
            desk,
            news: sender.clone(),
        }
        .start()?;
    }
    drop(sender);
    let ended = Arc::new(AtomicBool::new(false));
    end_on_signal(desks.0.clone(), Arc::clone(&ended))?;
    let mut app = App::new(setup.clock.clone(), start.hosts, start.open, start.at_ms);
    app.list_error = start.list_error;
    let paint = Paint {
        color,
        users: Users::of_this_machine(),
    };
    let mut terminal = take_terminal()?;
    let mut show = || -> io::Result<()> {
        let mut looks = 0;
        while !app.quit && !ended.load(Ordering::Relaxed) {
            app.tick();
            for ask in app.asks() {
                match ask {
                    Ask::Watch(host, watch) => desks.0[host].watch(watch),
                    Ask::At(host, at_ms) => desks.0[host].at(at_ms),
                    Ask::Period(host, period) => desks.0[host].period(period),
                    Ask::Retry(host) => desks.0[host].retry(),
                }
            }
            if looks % DRAW_EVERY == 0 {
                terminal.draw(|frame| draw::draw(frame, &mut app, &paint))?;
            }
            looks += 1;
            if !wait_for_keys()? {
                break;
            }
            // All that were typed meanwhile, before anything is drawn.
            while !app.quit && event::poll(Duration::ZERO)? {
                match event::read()? {
                    Event::Key(key) if key.kind != KeyEventKind::Release => app.key(key),
                    _ => {}
                }
                looks = 0;
            }
            for (index, news) in news.try_iter().take(NEWS_AT_ONCE) {
                app.news(index, news);
                looks = 0;
            }
        }
        Ok(())
    };
    let shown = show();
    let restored = ratatui::try_restore();
    if terminal.show_cursor().is_err() {
        // It is gone, and dropped would say so there, which is a panic.
        std::mem::forget(terminal);
    }
    drop(desks);
    shown.and(restored)
}
