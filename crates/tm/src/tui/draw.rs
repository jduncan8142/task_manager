// SPDX-License-Identifier: GPL-3.0-or-later
//! The screen, from an [`App`].
//!
//! Text of a host is escaped here where it is put on the screen
//! ([`clean`]). Nothing on the screen says how it is meant to be used or
//! read but the panel that `?` opens.

use std::time::Instant;

use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::symbols::Marker;
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{
    Axis, Block, Cell, Chart, Clear, Dataset, GraphType, Paragraph, Row, Table, Wrap,
};
use tm_analyze::status::{self, Status};
use tm_client::hosts::Host;
use tm_client::session::Via;
use tm_schema::EventKind;

use super::app::{App, Graph, Key, Link, List, Over, Seat, Standing};
use super::worker::Period;
use crate::diagnosis;
use crate::format::{bytes, clean, cpu, duration, number, percent, share, width};
use crate::users::Users;
use crate::view::{self, By, Group, Moment, Proc, Waiting};

/// Lines above the graph.
const HEADER: u16 = 4;
/// Longest gap between two samples that a line is drawn over: the probe
/// takes a few seconds for each.
const SAMPLE_GAP_MS: u64 = 12_000;
/// Where the scale of a graph of pressure may end: the least that is not
/// passed, or else at all of the time.
const PRESSURE_TOPS: [f64; 4] = [0.05, 0.10, 0.25, 0.50];

/// What drawing needs beside the state.
pub struct Paint {
    pub color: bool,
    /// Names for the users of this machine.
    pub users: Users,
}

impl Paint {
    fn fg(&self, color: Color) -> Style {
        match self.color {
            true => Style::new().fg(color),
            false => Style::new(),
        }
    }

    fn dim(&self) -> Style {
        Style::new().add_modifier(Modifier::DIM)
    }

    fn status(&self, status: Status) -> Style {
        self.fg(match status {
            Status::Ok => Color::Green,
            Status::Busy => Color::Yellow,
            Status::Degraded => Color::Red,
        })
    }
}

const BOLD: Style = Style::new().add_modifier(Modifier::BOLD);
const PICKED: Style = Style::new().add_modifier(Modifier::REVERSED);

pub fn draw(frame: &mut Frame, app: &mut App, paint: &Paint) {
    let area = frame.area();
    let graph = (area.height / 3).clamp(5, 14);
    let [header, graph, tabs, list] = Layout::vertical([
        Constraint::Length(HEADER),
        Constraint::Length(graph),
        Constraint::Length(1),
        Constraint::Fill(1),
    ])
    .areas(area);
    // One line of the list is its headings.
    app.fit(usize::from(list.height.saturating_sub(1)));
    let app = &*app;
    self::header(frame, app, paint, header);
    self::graph(frame, app, paint, graph);
    self::tabs(frame, app, paint, tabs);
    match app.list {
        List::Processes => processes(frame, app, paint, list),
        List::Cgroups => cgroups(frame, app, paint, list),
        List::Events => events(frame, app, paint, list),
    }
    over(frame, app, paint);
}

fn header(frame: &mut Frame, app: &App, paint: &Paint, area: Rect) {
    let seat = app.seat();
    let moment = app.moment().ok().flatten();
    let mut first = Vec::new();
    match status_now(app) {
        Some((status, _)) => {
            let style = paint.status(status);
            first.push(Span::styled(" ● ", style));
            first.push(Span::styled(
                format!("{:<9}", status.word()),
                style.patch(BOLD),
            ));
        }
        _ => first.push(Span::styled(" ○ -        ", paint.dim())),
    }
    first.push(Span::styled(clean(seat.host.name()), BOLD));
    let machine = machine(seat, moment);
    if let Some(machine) = machine
        && machine.hostname != seat.host.name()
    {
        first.push(Span::raw(format!(" ({})", clean(&machine.hostname))));
    }
    if app.seats.len() > 1 {
        first.push(Span::styled(
            format!("  {}/{}", app.current + 1, app.seats.len()),
            paint.dim(),
        ));
    }

    let mut second = Vec::new();
    if let Some(machine) = machine {
        let os = machine.os.as_deref().unwrap_or("Linux");
        second.push(format!("{} {}", clean(os), clean(&machine.kernel)));
        second.push(clean(&machine.arch));
        second.push(match machine.cpus {
            1 => "1 CPU".into(),
            cpus => format!("{cpus} CPUs"),
        });
        if let Some(moment) = moment.filter(|moment| moment.at_ms >= machine.boot_ms) {
            second.push(format!("up {}", duration(moment.at_ms - machine.boot_ms)));
        }
    }

    let (mut third, mut fourth) = (Vec::new(), Vec::new());
    if let Some(moment) = moment {
        let load = [Some(moment.load1), moment.load5, moment.load15];
        let load: Vec<_> = load.into_iter().flatten().map(|l| number(l, 2)).collect();
        third = vec![
            Span::raw("CPU "),
            Span::styled(percent(moment.cpu), BOLD),
            Span::raw(worth(moment)),
            Span::raw(format!("   Load {}   Memory ", load.join(" "))),
        ];
        match machine.filter(|machine| machine.memory_total > 0) {
            Some(machine) => {
                let total = machine.memory_total;
                let used = total.saturating_sub(moment.memory_available);
                third.push(Span::styled(percent(share(used, total)), BOLD));
                third.push(Span::raw(format!(" {} of {}", bytes(used), bytes(total))));
                if machine.swap_total > 0 {
                    let (used, total) = (bytes(moment.swap_used), bytes(machine.swap_total));
                    third.push(Span::raw(format!("   Swap {used} of {total}")));
                }
            }
            None => third.push(Span::raw(format!(
                "{} free",
                bytes(moment.memory_available)
            ))),
        }
        let Waiting { cpu, memory, io } = &moment.pressure;
        let known = [("CPU", cpu), ("memory", memory), ("I/O", io)]
            .into_iter()
            .filter_map(|(what, share)| Some(format!("{what} {}", percent((*share)?))));
        let known: Vec<_> = known.collect();
        let known = match known.is_empty() {
            true => "-".into(),
            false => known.join("  "),
        };
        fourth.push(Span::raw(format!("Pressure {known}")));
    }
    let indent = |mut spans: Vec<Span<'static>>| {
        spans.insert(0, Span::raw(" "));
        Line::from(spans)
    };
    let lines = vec![
        Line::from(first),
        indent(vec![Span::raw(second.join(", "))]),
        indent(third),
        indent(fourth),
    ];
    frame.render_widget(Paragraph::new(lines), area);
    // Over the end of the first line, whatever is under it.
    let time = time(app, paint);
    let width = u16::try_from(time.width()).unwrap_or(u16::MAX);
    let right = Rect {
        x: area.right().saturating_sub(width.min(area.width)),
        width: width.min(area.width),
        height: 1.min(area.height),
        ..area
    };
    frame.render_widget(Clear, right);
    frame.render_widget(Paragraph::new(time), right);
}

/// The status of the time shown and why, if that is known: what a host
/// that does not answer was like is not how it is.
fn status_now(app: &App) -> Option<(Status, Vec<String>)> {
    if app.at_ms.is_none() && app.standing(app.current) != Standing::Live {
        return None;
    }
    app.moment().ok().flatten().map(status::of)
}

/// How many CPUs' worth the host's use of them is, where that is more
/// than one.
fn worth(moment: &Moment) -> String {
    let worth = moment.cpu * f64::from(moment.cpus().unwrap_or(0));
    match worth > 1.0 {
        true => format!(" ({} CPUs)", number(worth, 1)),
        false => String::new(),
    }
}

/// What does not change about the host, from the moment shown or else the
/// newest.
fn machine<'a>(seat: &'a Seat, moment: Option<&'a Moment>) -> Option<&'a view::Machine> {
    moment
        .and_then(|moment| moment.machine.as_ref())
        .or_else(|| seat.now.as_ref()?.machine.as_ref())
}

/// The time shown, and whether that is now.
fn time(app: &App, paint: &Paint) -> Line<'static> {
    let seat = app.seat();
    let mut spans = vec![Span::raw(" ")];
    if let Some(at_ms) = app.at_ms {
        spans.push(Span::styled(" PAST ", PICKED));
        spans.push(Span::styled(format!(" {}", app.clock.show(at_ms)), BOLD));
        if app.waiting() {
            spans.push(Span::raw(" …"));
        } else if let Ok(Some(moment)) = app.moment()
            && moment.summary
        {
            let window = duration(moment.window_ms.div_ceil(1000).saturating_mul(1000));
            spans.push(Span::raw(format!(" (mean of {window})")));
        }
    } else {
        let standing = app.standing(app.current);
        spans.push(match standing {
            Standing::Reaching => Span::styled("REACHING", BOLD),
            Standing::Live => Span::styled("LIVE", paint.fg(Color::Green).patch(BOLD)),
            Standing::Lost => Span::styled("NO ANSWER", paint.fg(Color::Red).patch(BOLD)),
        });
        if let Some(now) = &seat.now {
            let since = match standing {
                Standing::Live => "",
                _ => " since",
            };
            spans.push(Span::raw(format!("{since} {}", app.clock.show(now.at_ms))));
        }
    }
    spans.push(Span::raw(" "));
    Line::from(spans)
}

/// Why there is nothing, or nothing new, to show.
fn trouble(app: &App) -> Option<String> {
    if let Link::Down { why, again } = &app.seat().link {
        let left = again.saturating_duration_since(Instant::now()).as_secs();
        let why = why.trim_end_matches('.');
        return Some(format!("{why}. Next try in {left} s"));
    }
    if app.lost() {
        return Some("The host has stopped answering".into());
    }
    app.moment().err().map(clean)
}

/// One line of the graph.
struct Curve {
    name: &'static str,
    /// What it is drawn with where there is no color to tell it by.
    mark: Marker,
    color: Color,
    dim: bool,
    points: Vec<(u64, f64)>,
}

fn graph(frame: &mut Frame, app: &App, paint: &Paint, area: Rect) {
    if app.graph == Graph::Cpus {
        return cpus(frame, app, area);
    }
    let seat = app.seat();
    let period = app.period();
    let total = machine(seat, app.moment().ok().flatten()).map(|machine| machine.memory_total);
    let (curves, gap_ms) = curves(app, &period, total.unwrap_or(0));
    let (what, top, labels) = match app.graph {
        Graph::Memory => {
            let total = total.unwrap_or(0);
            let labels = match total {
                0 => [String::new(), String::new(), String::new()],
                _ => [0, total / 2, total].map(bytes),
            };
            ("Memory", (total as f64).max(1.0), labels)
        }
        Graph::Pressure => {
            let most = (curves.iter().flat_map(|curve| &curve.points))
                .map(|(_, share)| *share)
                .fold(0.0, f64::max);
            let top = PRESSURE_TOPS.into_iter().find(|top| most <= *top);
            let top = top.unwrap_or(1.0);
            ("Pressure", top, [0.0, top / 2.0, top].map(percent))
        }
        _ => ("CPU", 1.0, [0.0, 0.5, 1.0].map(percent)),
    };

    let mut title = vec![Span::styled(format!(" {what} "), BOLD)];
    let known = curves.iter().any(|curve| !curve.points.is_empty());
    if known && curves.len() > 1 {
        for curve in &curves {
            let style = curve_style(paint, curve);
            let mark = match (paint.color, curve.mark) {
                (false, Marker::Custom(mark)) => mark,
                _ => '─',
            };
            title.push(Span::styled(format!("{mark} {} ", curve.name), style));
        }
    }
    let span = Line::from(format!(" {} ", app.span().name)).alignment(Alignment::Right);
    let block = Block::bordered().title(Line::from(title)).title(span);

    let x_of = |at_ms: u64| (at_ms as f64 - period.since_ms as f64) / 1000.0;
    let mut pieces: Vec<(Style, Marker, Vec<_>)> = Vec::new();
    for curve in &curves {
        let style = curve_style(paint, curve);
        let mark = match paint.color {
            true => Marker::Braille,
            false => curve.mark,
        };
        // What was not recorded is a gap, not a line across it.
        for piece in curve.points.chunk_by(|a, b| b.0 - a.0 <= gap_ms) {
            let piece = piece.iter().map(|(at_ms, y)| (x_of(*at_ms), y.min(top)));
            pieces.push((style, mark, piece.collect()));
        }
    }
    let cursor = app
        .at_ms
        .map(|at_ms| [(x_of(at_ms), 0.0), (x_of(at_ms), top)]);
    let kills: Vec<_> = match &seat.past {
        Some((_, Ok(past))) => (past.events.iter().flatten())
            .filter(|event| matches!(event.kind, EventKind::OomKill { .. }))
            .map(|event| (x_of(event.at_ms), top))
            .collect(),
        _ => Vec::new(),
    };
    let mut datasets: Vec<Dataset> = pieces
        .iter()
        .map(|(style, mark, data)| {
            Dataset::default()
                .marker(*mark)
                .graph_type(GraphType::Line)
                .style(*style)
                .data(data)
        })
        .collect();
    datasets.extend(cursor.iter().map(|data| {
        Dataset::default()
            .marker(Marker::Braille)
            .graph_type(GraphType::Line)
            .data(data)
    }));
    datasets.push(
        Dataset::default()
            .marker(Marker::Dot)
            .style(paint.fg(Color::Red))
            .data(&kills),
    );
    let long = app.span().ms >= 86_400_000;
    let label = |at_ms| match long {
        true => app.clock.day_and_minute(at_ms),
        false => app.clock.minute(at_ms),
    };
    let Period { since_ms, until_ms } = period;
    let times = [since_ms, since_ms + (until_ms - since_ms) / 2, until_ms].map(label);
    let chart = Chart::new(datasets)
        .block(block)
        .legend_position(None)
        .x_axis(Axis::default().bounds([0.0, x_of(until_ms)]).labels(times))
        .y_axis(Axis::default().bounds([0.0, top]).labels(labels));
    frame.render_widget(chart, area);
    if !known {
        let why = trouble(app).or_else(|| match (&seat.link, &seat.past) {
            (_, Some((_, Err(why)))) => Some(clean(why)),
            (Link::Up { history: false, .. }, _) => Some("No history is recorded there".into()),
            (_, Some(_)) => Some("Nothing was recorded then".into()),
            _ => None,
        });
        if let (Some(why), Some(middle)) = (why, middle(area)) {
            frame.render_widget(Paragraph::new(why).alignment(Alignment::Center), middle);
        }
    }
}

fn curve_style(paint: &Paint, curve: &Curve) -> Style {
    let style = paint.fg(curve.color);
    match curve.dim {
        true => style.patch(paint.dim()),
        false => style,
    }
}

/// The line in the middle of a frame.
fn middle(area: Rect) -> Option<Rect> {
    (area.height > 2 && area.width > 2).then(|| Rect {
        x: area.x + 1,
        y: area.y + (area.height - 1) / 2,
        width: area.width - 2,
        height: 1,
    })
}

/// What the graph shows of the period, and the longest step between two
/// points that are next to each other.
fn curves(app: &App, period: &Period, total: u64) -> (Vec<Curve>, u64) {
    let seat = app.seat();
    let curve = |name, mark, color, dim| Curve {
        name,
        mark,
        color,
        dim,
        points: Vec::new(),
    };
    let used = |available: u64| total.saturating_sub(available) as f64;
    let mut pressure = [
        curve("CPU", Marker::Braille, Color::Cyan, false),
        curve("memory", Marker::Custom('+'), Color::Magenta, false),
        curve("I/O", Marker::Custom('o'), Color::Yellow, false),
    ];
    // Every second, where the samples reach back that far, or nearly.
    let oldest = seat.samples.front().map(|sample| sample.at_ms);
    let recent = app.span() == super::app::SPANS[0];
    let reached = period.since_ms.saturating_add(SAMPLE_GAP_MS);
    if recent && oldest.is_some_and(|oldest| app.at_ms.is_none() || oldest <= reached) {
        let mut line = curve("", Marker::Braille, Color::Cyan, false);
        for sample in &seat.samples {
            let at_ms = sample.at_ms;
            if !(period.since_ms..=period.until_ms).contains(&at_ms) {
                continue;
            }
            match app.graph {
                Graph::Pressure => {
                    let Waiting { cpu, memory, io } = &sample.pressure;
                    for (curve, share) in pressure.iter_mut().zip([cpu, memory, io]) {
                        curve.points.extend(share.map(|share| (at_ms, share)));
                    }
                }
                Graph::Memory if total == 0 => {}
                Graph::Memory => line.points.push((at_ms, used(sample.memory_available))),
                _ => line.points.push((at_ms, sample.cpu)),
            }
        }
        let curves = match app.graph {
            Graph::Pressure => pressure.into(),
            _ => vec![line],
        };
        return (curves, SAMPLE_GAP_MS);
    }
    let Some((_, Ok(past))) = &seat.past else {
        return (Vec::new(), 0);
    };
    let step_ms = past.series.step_ms;
    let mut highest = curve("highest", Marker::Custom('·'), Color::Cyan, true);
    let mut mean = curve("mean", Marker::Braille, Color::Cyan, false);
    for point in &past.series.points {
        // In the middle of what it covers.
        let at_ms = point.at_ms.saturating_add(step_ms / 2);
        if !(period.since_ms..=period.until_ms).contains(&at_ms) {
            continue;
        }
        match app.graph {
            Graph::Pressure => {
                let stats = [
                    &point.pressure.cpu,
                    &point.pressure.memory,
                    &point.pressure.io,
                ];
                for (curve, stat) in pressure.iter_mut().zip(stats) {
                    curve
                        .points
                        .extend(stat.as_ref().map(|stat| (at_ms, stat.avg)));
                }
            }
            Graph::Memory if total == 0 => {}
            Graph::Memory => {
                let available = &point.memory_available;
                highest.points.push((at_ms, used(available.min)));
                mean.points.push((at_ms, used(available.avg)));
            }
            _ => {
                highest.points.push((at_ms, point.cpu_usage.max));
                mean.points.push((at_ms, point.cpu_usage.avg));
            }
        }
    }
    let curves = match app.graph {
        Graph::Pressure => pressure.into(),
        // The mean last, over the other.
        _ => vec![highest, mean],
    };
    (curves, step_ms.saturating_mul(3) / 2)
}

/// Each CPU's own use, as many columns of them as fit.
fn cpus(frame: &mut Frame, app: &App, area: Rect) {
    let block = Block::bordered().title(Span::styled(" CPUs ", BOLD));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let moment = app.moment().ok().flatten();
    let cpus = moment.map_or(&[][..], |moment| &moment.per_cpu);
    let rows = usize::from(inner.height).max(1);
    if cpus.is_empty() {
        let why = trouble(app).or_else(|| {
            let summary = moment.is_some_and(|moment| moment.summary);
            summary.then(|| "Not kept for this time".to_owned())
        });
        if let (Some(why), Some(middle)) = (why, middle(area)) {
            frame.render_widget(Paragraph::new(why).alignment(Alignment::Center), middle);
        }
        return;
    }
    let columns = cpus.len().div_ceil(rows);
    // ` 12 ` and ` 100.0% `, and at least two of a bar.
    let width = (usize::from(inner.width) / columns).clamp(14, 50);
    let mut lines = vec![String::new(); rows];
    for (index, core) in cpus.iter().enumerate() {
        let room = width - 13;
        let full = (core.usage.clamp(0.0, 1.0) * room as f64).round() as usize;
        let bar = format!("{}{}", "█".repeat(full), "·".repeat(room - full));
        lines[index % rows] += &format!(" {:>3} {bar} {:>6} ", core.id, percent(core.usage));
    }
    frame.render_widget(
        Paragraph::new(lines.into_iter().map(Line::from).collect::<Vec<_>>()),
        inner,
    );
}

fn tabs(frame: &mut Frame, app: &App, paint: &Paint, area: Rect) {
    let mut spans = Vec::new();
    for (list, name) in [
        (List::Processes, " Processes "),
        (List::Cgroups, " Cgroups "),
        (List::Events, " Events "),
    ] {
        let style = match app.list == list {
            true => PICKED,
            false => Style::new(),
        };
        spans.extend([Span::styled(name, style), Span::raw(" ")]);
    }
    match &app.over {
        Over::Filter(typed) => spans.push(Span::raw(format!("  Filter: {}▏", clean(typed)))),
        Over::Time(typed, wrong) => {
            spans.push(Span::raw(format!("  Time: {}▏", clean(typed))));
            if let Some(wrong) = wrong {
                spans.push(Span::styled(format!(" {wrong}"), paint.fg(Color::Red)));
            }
        }
        _ => {
            if app.list != List::Events {
                let by = match app.by {
                    By::Cpu => "CPU",
                    By::Memory => "memory",
                    By::Read => "read",
                    By::Write => "write",
                    By::Id if app.list == List::Cgroups => "path",
                    By::Id => "PID",
                    By::Name => "name",
                };
                // A summary has no others.
                let summary = matches!(app.moment(), Ok(Some(moment)) if moment.summary);
                let which = if summary { "busiest, " } else { "" };
                spans.push(Span::raw(format!("  {which}by {by}")));
            }
            if !app.filter.is_empty() {
                let filter = format!("   Filter: {}", clean(&app.filter));
                spans.push(Span::styled(filter, paint.fg(Color::Yellow)));
            }
            if let Some(trouble) = trouble(app) {
                spans.push(Span::styled(format!("   {trouble}"), paint.fg(Color::Red)));
            }
        }
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
    let help = Rect {
        x: area.right().saturating_sub(8.min(area.width)),
        width: 8.min(area.width),
        ..area
    };
    if matches!(app.over, Over::Nothing) {
        frame.render_widget(Clear, help);
        frame.render_widget(Paragraph::new(Span::styled(" ? Help ", paint.dim())), help);
    }
}

/// The part of a list that is on the screen.
fn shown<'a, T>(app: &App, all: &'a [T]) -> &'a [T] {
    let from = app.top.min(all.len());
    &all[from..all.len().min(from + app.room)]
}

fn right(text: String) -> Cell<'static> {
    Cell::from(Text::from(text).alignment(Alignment::Right))
}

fn or_dash(value: Option<String>) -> String {
    value.unwrap_or_else(|| "-".into())
}

/// Headings, each over the side its column leans to.
fn headings(columns: &[(&'static str, bool)]) -> Row<'static> {
    let cells = columns.iter().map(|(name, leans_right)| match leans_right {
        true => right((*name).to_owned()),
        false => Cell::from(*name),
    });
    Row::new(cells).style(BOLD)
}

fn processes(frame: &mut Frame, app: &App, paint: &Paint, area: Rect) {
    let moment = app.moment().ok().flatten();
    // What reads and writes gives way to the command.
    let wide = area.width >= 90;
    let rows = app.processes().into_iter().map(|process| {
        let (share, beside) = cpu(process.cpu, moment.and_then(Moment::cpus));
        let mut cells = vec![
            right(process.pid.to_string()),
            Cell::from(user(app, paint, process)),
            right(share),
            right(beside),
            right(bytes(process.memory)),
        ];
        if wide {
            cells.push(right(or_dash(process.read.map(bytes))));
            cells.push(right(or_dash(process.write.map(bytes))));
        }
        cells.push(Cell::from(clean(&process.command())));
        let picked = app.picked == Some(Key::Process(process.pid, process.start_ticks));
        Row::new(cells).style(if picked { PICKED } else { Style::new() })
    });
    let mut names = vec![
        ("PID", true),
        ("USER", false),
        ("CPU%", true),
        ("CPUS", true),
        ("MEMORY", true),
    ];
    let mut widths = vec![
        Constraint::Length(7),
        Constraint::Length(10),
        Constraint::Length(6),
        Constraint::Length(5),
        Constraint::Length(10),
    ];
    if wide {
        names.extend([("READ/s", true), ("WRITE/s", true)]);
        widths.extend([Constraint::Length(10); 2]);
    }
    names.push(("COMMAND", false));
    widths.push(Constraint::Fill(1));
    let table = Table::new(rows, widths).header(headings(&names));
    frame.render_widget(table, area);
}

fn user(app: &App, paint: &Paint, process: &Proc) -> String {
    match app.seat().host {
        Host::Local => clean(&paint.users.name(process.uid)),
        // The same number is someone else there.
        Host::Ssh { .. } => process.uid.to_string(),
    }
}

/// A cgroup's CPU: `!` is of one process, and a cgroup at one CPU's worth
/// is not held up by that.
fn group_cpu(group: &Group, cpus: Option<u32>) -> (String, String) {
    let (share, beside) = cpu(group.cpu, cpus);
    let beside = if beside == "!" { "1.0".into() } else { beside };
    (share, beside)
}

fn cgroups(frame: &mut Frame, app: &App, _: &Paint, area: Rect) {
    let moment = app.moment().ok().flatten();
    let rows = app.cgroups().into_iter().map(|group| {
        let (share, beside) = group_cpu(group, moment.and_then(Moment::cpus));
        let Waiting { cpu, memory, io } = &group.pressure;
        let pressure = [cpu, memory, io].into_iter().flatten().copied();
        let cells = vec![
            right(share),
            right(beside),
            right(or_dash(group.memory.map(bytes))),
            right(or_dash(group.limit.map(bytes))),
            right(or_dash(group.tasks.map(|tasks| tasks.to_string()))),
            right(or_dash(pressure.reduce(f64::max).map(percent))),
            Cell::from(clean(&group.path)),
        ];
        let picked = matches!(&app.picked, Some(Key::Cgroup(path)) if *path == group.path);
        Row::new(cells).style(if picked { PICKED } else { Style::new() })
    });
    let widths = [6, 5, 10, 10, 6, 8].map(Constraint::Length);
    let widths = widths.into_iter().chain([Constraint::Fill(1)]);
    let table = Table::new(rows, widths).header(headings(&[
        ("CPU%", true),
        ("CPUS", true),
        ("MEMORY", true),
        ("LIMIT", true),
        ("TASKS", true),
        ("PRESSURE", true),
        ("CGROUP", false),
    ]));
    frame.render_widget(table, area);
}

fn events(frame: &mut Frame, app: &App, _: &Paint, area: Rect) {
    let all = app.events();
    if all.is_empty() {
        let why = match (&app.seat().past, &app.seat().link) {
            (Some((_, Err(why))), _) => clean(why),
            (_, Link::Up { history: false, .. }) => "No history is recorded there".into(),
            (Some((_, Ok(past))), _) => match &past.events {
                Err(why) => clean(why),
                Ok(events) if !events.is_empty() && !app.filter.is_empty() => String::new(),
                Ok(_) => "None were recorded in the time of the graph".into(),
            },
            (None, _) => "…".into(),
        };
        let below = Rect {
            y: area.y + 1.min(area.height),
            height: area.height.saturating_sub(1),
            ..area
        };
        frame.render_widget(Paragraph::new(format!(" {why}")), below);
    }
    let rows = shown(app, &all).iter().map(|event| {
        let (kind, place) = view::event_words(event);
        Row::new([app.clock.show(event.at_ms), kind.to_owned(), clean(&place)])
    });
    let widths = [
        Constraint::Length(19),
        Constraint::Length(18),
        Constraint::Fill(1),
    ];
    let columns = [("TIME", false), ("EVENT", false), ("WHERE", false)];
    let table = Table::new(rows, widths).header(headings(&columns));
    frame.render_widget(table, area);
}

fn over(frame: &mut Frame, app: &App, paint: &Paint) {
    match &app.over {
        Over::Nothing | Over::Filter(_) | Over::Time(..) => {}
        Over::Help => panel(frame, " Help ", help()),
        Over::Reasons => {
            let known = status_now(app).and(app.diagnosis.as_ref());
            let mut lines = match known {
                Some(diagnosis) => {
                    let status = diagnosis.status;
                    let word = Span::styled(status.word(), paint.status(status).patch(BOLD));
                    let of = match diagnosis.summary {
                        true => "  at the worst of the minute",
                        false => "",
                    };
                    let (live, width) = (app.at_ms.is_none(), inside(frame.area()));
                    let said = diagnosis::lines(diagnosis, &app.clock, live, 1, Some(width));
                    let said = said.into_iter().map(|said| match said.heading {
                        true => Line::styled(said.text, BOLD),
                        false => Line::from(said.text),
                    });
                    let first = Line::from(vec![word, Span::raw(of)]);
                    [first].into_iter().chain(said).collect()
                }
                _ => vec![Line::from("Not known")],
            };
            lines.extend(trouble(app).map(Line::from));
            if let Link::Up { via, .. } = app.seat().link {
                lines.push(Line::from(match via {
                    Via::Recorder => "Read from its recorder",
                    Via::Started => "Read by a tmcore started for this, as no recorder answers",
                    Via::Ssh => "Read over ssh, by tmcore there",
                    Via::Agentless => "Read over ssh, without tmcore: no history",
                }));
            }
            panel(frame, " Diagnosis ", lines);
        }
        Over::Details => {
            let lines = details(app, paint).unwrap_or_else(|| vec!["No longer there".into()]);
            panel(frame, " Details ", lines);
        }
        Over::Hosts(at) => hosts(frame, app, paint, *at),
    }
}

fn panel_width(screen: Rect) -> u16 {
    screen.width.saturating_sub(4).min(100)
}

/// Columns of text in a panel.
fn inside(screen: Rect) -> usize {
    usize::from(panel_width(screen).saturating_sub(4)).max(1)
}

/// `lines` in a frame over the middle of the screen.
fn panel(frame: &mut Frame, title: &'static str, lines: Vec<Line<'static>>) {
    let area = frame.area();
    let width = panel_width(area);
    let inside = inside(area);
    // As many as they take once they are folded.
    let height: usize = lines
        .iter()
        .map(|line| folded(&line.to_string(), inside))
        .sum();
    let height = u16::try_from(height + 2).unwrap_or(u16::MAX);
    let area = area.centered(
        Constraint::Length(width),
        Constraint::Length(height.min(area.height)),
    );
    let mut block = Block::bordered()
        .title(Span::styled(title, BOLD))
        .padding(ratatui::widgets::Padding::horizontal(1));
    if height > area.height {
        // There is more than fits.
        block = block.title_bottom(Line::from(" … ").alignment(Alignment::Right));
    }
    frame.render_widget(Clear, area);
    let text = Paragraph::new(lines)
        .block(block)
        .wrap(Wrap { trim: false });
    frame.render_widget(text, area);
}

/// Lines that `text` takes when it is folded between words, and within
/// those that are longer than a line.
fn folded(text: &str, inside: usize) -> usize {
    let (mut lines, mut used) = (1, 0);
    for word in text.split_inclusive(' ') {
        let (long, whole) = (width(word.trim_end()), width(word));
        if used > 0 && used + long > inside {
            lines += 1;
            used = 0;
        }
        lines += long.saturating_sub(1) / inside;
        used = match long > inside {
            true => long % inside + (whole - long),
            false => used + whole,
        };
    }
    lines
}

fn help() -> Vec<Line<'static>> {
    const KEYS: [(&str, &str); 14] = [
        ("← →", "one step back or forward in time; [ ] for ten"),
        ("t", "go to a time: 14:05, 2026-11-28 14:05, 10m ago"),
        ("l, End", "back to now"),
        ("+ -", "a shorter or longer time in the graph"),
        ("g", "next graph: CPU, memory, pressure, each CPU"),
        ("h", "hosts; n and p for the next and the one before"),
        ("r", "try a host that does not answer again now"),
        (
            "i",
            "diagnosis: what is behind the status, or why there is none",
        ),
        ("Tab, 1 2 3", "processes, cgroups, events"),
        ("s", "next order of the list"),
        ("/", "show only what has this in it; Enter on none for all"),
        ("↑ ↓ PgUp PgDn", "pick a line; Home for the first"),
        (
            "Enter",
            "all there is about it; Esc to let go, then of the filter",
        ),
        ("q, Ctrl-C", "quit"),
    ];
    let mut lines: Vec<Line> = KEYS
        .iter()
        .map(|(key, what)| {
            Line::from(vec![
                Span::styled(format!("{key:<15}"), BOLD),
                (*what).into(),
            ])
        })
        .collect();
    lines.push(Line::default());
    lines.extend(
        [
            "CPU% is of the whole machine. CPUS is how many CPUs' worth that is, where it is \
             more than one; ! marks a process that uses all of one CPU.",
            "Pressure is the share of the last ten seconds in which something waited for it.",
            "A dot at the top of the graph is an OOM kill.",
        ]
        .map(Line::from),
    );
    lines
}

/// The line picked, in full; `None` if the moment does not have it.
fn details(app: &App, paint: &Paint) -> Option<Vec<Line<'static>>> {
    let moment = app.moment().ok().flatten()?;
    let mut lines = Vec::new();
    let mut say = |name: &str, value: String| {
        let name = Span::styled(format!("{name:<10}"), BOLD);
        lines.push(Line::from(vec![name, Span::raw(value)]));
    };
    let worth = |(share, beside): (String, String)| match beside.as_str() {
        "" => share,
        "!" => format!("{share}, all of one CPU"),
        _ => format!("{share}, {beside} CPUs' worth"),
    };
    let a_second = |rate: Option<u64>| or_dash(rate.map(|rate| format!("{}/s", bytes(rate))));
    match app.picked.as_ref()? {
        Key::Process(pid, start_ticks) => {
            let process = (moment.processes.iter())
                .find(|process| (process.pid, process.start_ticks) == (*pid, *start_ticks))?;
            say("Name", clean(&process.name));
            say("PID", pid.to_string());
            if process.ppid > 0 {
                let parent = moment.processes.iter().find(|p| p.pid == process.ppid);
                let name = parent.map_or(String::new(), |p| format!(" {}", clean(&p.name)));
                say("Parent", format!("{}{name}", process.ppid));
            }
            say("User", user(app, paint, process));
            say("CPU", worth(cpu(process.cpu, moment.cpus())));
            say("Memory", bytes(process.memory));
            say("Reads", a_second(process.read));
            say("Writes", a_second(process.write));
            if process.state.is_some() {
                say("State", crate::commands::state(process).to_owned());
            }
            say("Threads", or_dash(process.threads.map(|n| n.to_string())));
            say("Cgroup", or_dash(process.cgroup.as_deref().map(clean)));
            // The last, as it may be longer than there is room.
            say("Command", clean(&process.command()));
        }
        Key::Cgroup(path) => {
            let group = moment.cgroups.iter().find(|group| group.path == *path)?;
            say("Cgroup", clean(path));
            say("CPU", worth(group_cpu(group, moment.cpus())));
            say("Memory", or_dash(group.memory.map(bytes)));
            say("Limit", or_dash(group.limit.map(bytes)));
            say("Tasks", or_dash(group.tasks.map(|tasks| tasks.to_string())));
            let Waiting { cpu, memory, io } = &group.pressure;
            for (name, share) in [("CPU", cpu), ("Memory", memory), ("I/O", io)] {
                if let Some(share) = share {
                    say("Pressure", format!("{name} {}", percent(*share)));
                }
            }
        }
    }
    Some(lines)
}

fn hosts(frame: &mut Frame, app: &App, paint: &Paint, at: usize) {
    let area = frame.area();
    let height = u16::try_from(app.seats.len() + 3).unwrap_or(u16::MAX);
    let area = area.centered(
        Constraint::Length(area.width.saturating_sub(4).min(90)),
        Constraint::Length(height.min(area.height)),
    );
    let room = usize::from(area.height.saturating_sub(3)).max(1);
    let from = (at + 1).saturating_sub(room);
    let seats = app.seats.iter().enumerate().skip(from).take(room);
    let rows = seats.map(|(index, seat)| {
        let standing = app.standing(index);
        let now = (seat.now.as_deref()).filter(|_| standing == Standing::Live);
        let word = match now.map(status::of) {
            Some((status, _)) => Span::styled(format!("● {}", status.word()), paint.status(status)),
            None => Span::raw("○ -"),
        };
        let memory = now
            .and_then(Moment::memory_available_share)
            .map(|free| percent(1.0 - free));
        let link = match &seat.link {
            Link::Idle => String::new(),
            Link::Reaching => "reaching".into(),
            Link::Up { .. } if standing == Standing::Reaching => "reaching".into(),
            Link::Up { .. } => {
                (seat.now.as_ref()).map_or_else(String::new, |now| app.clock.show(now.at_ms))
            }
            Link::Down { why, .. } => why.clone(),
        };
        Row::new([
            Cell::from(word),
            Cell::from(clean(seat.host.name())),
            right(or_dash(now.map(|now| percent(now.cpu)))),
            right(or_dash(memory)),
            Cell::from(link),
        ])
        .style(if index == at { PICKED } else { Style::new() })
    });
    let widths = [
        Constraint::Length(10),
        Constraint::Fill(1),
        Constraint::Length(6),
        Constraint::Length(6),
        Constraint::Fill(2),
    ];
    let columns = [
        ("STATUS", false),
        ("HOST", false),
        ("CPU%", true),
        ("MEM%", true),
        ("SEEN", false),
    ];
    let mut block = Block::bordered().title(Span::styled(" Hosts ", BOLD));
    if let Some(error) = &app.list_error {
        let error = format!(" {} ", clean(error));
        block = block.title_bottom(Span::styled(error, paint.fg(Color::Red)));
    }
    let table = Table::new(rows, widths)
        .header(headings(&columns))
        .block(block);
    frame.render_widget(Clear, area);
    frame.render_widget(table, area);
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::KeyCode;

    use super::super::app::tests::{NOW, app, busy, press, sampled, ssh, timeline, up};
    use super::super::worker::News;
    use super::*;

    fn paint(color: bool) -> Paint {
        Paint {
            color,
            users: Users::default(),
        }
    }

    /// The screen as lines of text.
    fn screen(app: &mut App, width: u16, height: u16) -> Vec<String> {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| draw(frame, app, &paint(false)))
            .unwrap();
        let buffer = terminal.backend().buffer();
        assert!(buffer.content.iter().all(|cell| cell.fg == Color::Reset));
        buffer
            .content
            .chunks(usize::from(width))
            .map(|line| line.iter().map(|cell| cell.symbol()).collect())
            .collect()
    }

    fn has(screen: &[String], text: &str) {
        let shown = screen.join("\n");
        assert!(shown.contains(text), "no {text:?} in\n{shown}");
    }

    #[test]
    fn the_screen_has_the_host_the_graph_and_the_processes() {
        let mut app = app(vec![Host::Local]);
        app.news(0, News::Now(Box::new(busy())));
        let live = screen(&mut app, 100, 24);
        assert!(live[0].starts_with(" ● OK"), "{live:?}");
        assert!(live[0].trim_end().ends_with("LIVE 22:13:19"), "{live:?}");
        has(&live, "7.0, x86_64, 4 CPUs");
        has(
            &live,
            "CPU 10.0%   Load 0.50 0.40 0.30   Memory 25.0% 2.0 GiB of 8.0 GiB",
        );
        // Units on both axes.
        for text in ["100.0%", "0.0%", "22:08", "22:13"] {
            has(&live, text);
        }
        // One CPU of four, all of it.
        let spin = live.iter().find(|line| line.contains("[spin]")).unwrap();
        assert!(spin.contains("25.0%") && spin.contains('!'), "{spin}");
    }

    #[test]
    fn the_past_has_the_same_places_as_now() {
        let mut app = app(vec![Host::Local]);
        app.news(0, News::Now(Box::new(busy())));
        press(&mut app, &[KeyCode::Char('-')]);
        let live = screen(&mut app, 100, 24);
        press(&mut app, &[KeyCode::Left]);
        let (at_ms, period) = (app.at_ms.unwrap(), app.period());
        has(&screen(&mut app, 100, 24), "…");
        let mut then = busy();
        (then.at_ms, then.summary, then.window_ms) = (at_ms, true, 60_000);
        let found = Ok(Box::new(then));
        app.news(0, News::Then { at_ms, found });
        let found = Ok(Box::new(timeline(period, 60_000)));
        app.news(0, News::Past { period, found });
        let past = screen(&mut app, 100, 24);
        has(&past, "PAST  22:13:00 (mean of 60 s)");
        has(&past, "· highest ─ mean");
        has(&past, "•");
        // All but the time, the graph, what is up, and that these are the busiest.
        for line in (2..4).chain(13..24) {
            assert_eq!(live[line], past[line]);
        }
        app.news(
            0,
            News::Then {
                at_ms,
                found: Err("nothing was recorded".into()),
            },
        );
        has(&screen(&mut app, 100, 24), "nothing was recorded");
    }

    #[test]
    fn the_diagnosis_is_of_the_moment_shown_and_a_summary_goes_by_its_worst() {
        let mut app = app(vec![Host::Local]);
        let mut now = busy();
        now.pressure.memory = Some(0.3);
        app.news(0, News::Now(Box::new(now)));
        press(&mut app, &[KeyCode::Char('i')]);
        let shown = screen(&mut app, 100, 30);
        for text in [
            "Diagnosis",
            "Degraded",
            "Tasks waited for memory 30.0%",
            "large",
        ] {
            has(&shown, text);
        }
        // The next snapshot is of a quiet host.
        app.news(0, News::Now(Box::new(busy())));
        assert!(!screen(&mut app, 100, 30).concat().contains("Tasks waited"));

        // Keys that come together leave no drawing between them.
        assert!(app.diagnosis.is_some());
        for key in [KeyCode::Esc, KeyCode::Left, KeyCode::Char('i')] {
            app.key(key.into());
        }
        assert!(app.diagnosis.is_none());
        press(&mut app, &[KeyCode::Esc]);
        let at_ms = app.at_ms.unwrap();
        let mut then = busy();
        (then.at_ms, then.summary, then.window_ms) = (at_ms, true, 60_000);
        then.peak = Some(tm_analyze::moment::Peak {
            memory_available: then.memory_available,
            pressure: Waiting {
                io: Some(0.7),
                ..Waiting::default()
            },
            ..Default::default()
        });
        let found = Ok(Box::new(then));
        app.news(0, News::Then { at_ms, found });
        press(&mut app, &[KeyCode::Char('i')]);
        let shown = screen(&mut app, 100, 30);
        has(&shown, "Busy  at the worst of the minute");
        has(&shown, "Tasks waited for storage up to 70.0% of the time");
    }

    #[test]
    fn a_host_that_is_lost_says_why_and_since_when_and_has_no_status() {
        let mut app = app(vec![Host::Local, ssh("web")]);
        app.news(0, News::Now(Box::new(busy())));
        let why = "ssh said: \u{1b}[31mno route".to_owned();
        let retry = Duration::from_secs(30);
        app.news(0, News::Down { why, retry });
        let lost = screen(&mut app, 100, 24);
        assert!(lost[0].starts_with(" ○ -"), "{lost:?}");
        has(&lost, "NO ANSWER since 22:13:19");
        has(&lost, "no route. Next try in");
        assert!(!lost.concat().contains('\u{1b}'));
        press(&mut app, &[KeyCode::Char('h')]);
        has(&screen(&mut app, 100, 24), "web");
    }

    #[test]
    fn a_host_that_is_reached_again_has_no_status_before_it_says_so() {
        let mut app = app(vec![Host::Local]);
        app.news(0, News::Now(Box::new(busy())));
        app.news(0, News::Reaching);
        let shown = screen(&mut app, 100, 24);
        assert!(shown[0].starts_with(" ○ -"), "{shown:?}");
        has(&shown, "REACHING since 22:13:19");
        up(&mut app, 0);
        let shown = screen(&mut app, 100, 24);
        assert!(shown[0].starts_with(" ○ -"), "{shown:?}");
        press(&mut app, &[KeyCode::Char('i')]);
        has(&screen(&mut app, 100, 24), "Not known");
        press(&mut app, &[KeyCode::Esc, KeyCode::Char('h')]);
        has(&screen(&mut app, 100, 24), "○ -");
    }

    #[test]
    fn a_few_seconds_back_the_graph_is_as_fine_as_live() {
        let mut app = app(vec![Host::Local]);
        sampled(
            &mut app,
            (0..300).map(|second| NOW - 299_900 + second * 1000),
        );
        let points = |app: &App| curves(app, &app.period(), 0).0[0].points.len();
        assert_eq!(points(&app), 300);
        press(&mut app, &[KeyCode::Left]);
        assert_eq!(points(&app), 300);
    }

    #[test]
    fn help_fits_a_terminal_of_the_usual_size() {
        let mut app = app(vec![Host::Local]);
        press(&mut app, &[KeyCode::Char('?')]);
        let help = screen(&mut app, 80, 24);
        has(&help, "is an OOM kill.");
        assert!(!help.concat().contains("… ┘"));
        assert_eq!(folded("a bc d", 4), 2);
        assert_eq!(folded(&"x".repeat(9), 4), 3);
    }

    #[test]
    fn a_long_command_line_hides_nothing_else() {
        let mut app = app(vec![Host::Local]);
        let mut moment = busy();
        moment.processes[1].cmdline = vec!["x".repeat(4096)];
        app.news(0, News::Now(Box::new(moment)));
        press(&mut app, &[KeyCode::Down, KeyCode::Enter]);
        let shown = screen(&mut app, 80, 24);
        has(&shown, "Cgroup");
        has(&shown, "all of one CPU");
    }

    #[test]
    fn a_summary_of_all_time_is_drawn() {
        let mut app = app(vec![Host::Local]);
        press(&mut app, &[KeyCode::Left]);
        let at_ms = app.at_ms.unwrap();
        let mut then = busy();
        (then.at_ms, then.summary, then.window_ms) = (u64::MAX, true, u64::MAX);
        let found = Ok(Box::new(then));
        app.news(0, News::Then { at_ms, found });
        has(&screen(&mut app, 100, 24), "(mean of ");
        has(&screen(&mut app, 100, 24), "busiest, by CPU");
    }

    #[test]
    fn text_of_the_host_cannot_steer_the_terminal() {
        let mut app = app(vec![Host::Local]);
        let mut moment = busy();
        let bad = "a\u{1b}]0;x\u{7}\u{202e}\n";
        moment.processes[1].name = bad.into();
        moment.processes[1].cmdline = vec![bad.into()];
        moment.processes[1].cgroup = Some(bad.into());
        moment.machine.as_mut().unwrap().hostname = bad.into();
        moment.machine.as_mut().unwrap().kernel = bad.into();
        app.news(0, News::Now(Box::new(moment)));
        press(&mut app, &[KeyCode::Down, KeyCode::Enter]);
        let shown = screen(&mut app, 120, 40).concat();
        assert!(!shown.contains(['\u{1b}', '\u{7}', '\u{202e}', '\n']));
        assert!(shown.contains("Command"));
    }

    #[test]
    fn every_panel_and_graph_fits_any_terminal() {
        let keys = [
            &[][..],
            &[KeyCode::Char('?')],
            &[KeyCode::Char('i')],
            &[KeyCode::Char('h')],
            &[KeyCode::Down, KeyCode::Enter],
            &[KeyCode::Char('t'), KeyCode::Char('x'), KeyCode::Enter],
            &[KeyCode::Char('/'), KeyCode::Char('x')],
            &[KeyCode::Char('2')],
            &[KeyCode::Char('3')],
            &[KeyCode::Char('g')],
            &[KeyCode::Char('g'), KeyCode::Char('g')],
            &[KeyCode::Char('g'), KeyCode::Char('g'), KeyCode::Char('g')],
            &[KeyCode::Char('-'), KeyCode::Left],
        ];
        for (width, height) in [(1, 1), (3, 2), (20, 5), (40, 9), (80, 24), (300, 90)] {
            for keys in keys {
                let mut app = app(vec![Host::Local, ssh("web")]);
                let mut moment = busy();
                moment.per_cpu = (0..200)
                    .map(|id| tm_schema::CpuCore { id, usage: 0.5 })
                    .collect();
                app.news(0, News::Now(Box::new(moment)));
                let period = app.period();
                let found = Ok(Box::new(timeline(period, 60_000)));
                app.news(0, News::Past { period, found });
                press(&mut app, keys);
                screen(&mut app, width, height);
            }
        }
        // And before anything is known.
        let mut app = app(vec![Host::Local]);
        press(&mut app, &[KeyCode::Char('i')]);
        has(&screen(&mut app, 80, 24), "Not known");
        assert_eq!(app.period().until_ms, NOW);
    }
}
