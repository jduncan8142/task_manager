// SPDX-License-Identifier: GPL-3.0-or-later
//! Checks what another host sent against the limits a writer applies
//! (`tm_schema::limits`) and the schema version this client reads. The
//! lists are bounded already, as `tm-schema` reads them; the text in
//! them is not, beyond the length of the line it came in.

use tm_schema::limits::{
    MAX_ARG_CHARS, MAX_ARGS, MAX_CMDLINE_BYTES, MAX_HOST_TEXT_CHARS, MAX_NAME_CHARS, MAX_PATH_CHARS,
};
use tm_schema::protocol::Hello;
use tm_schema::{
    Capabilities, Event, EventKind, HistoryPoint, HostSample, SCHEMA_VERSION, Series, Snapshot,
};

use crate::Error;

/// Collector names and reasons are the writer's own text, not the host's;
/// a reason can quote a path.
const MAX_REASON_CHARS: usize = MAX_PATH_CHARS;

pub fn snapshot(snapshot: &Snapshot) -> Result<(), Error> {
    version("snapshot", snapshot.schema_version)?;
    let host = &snapshot.host;
    text("hostname", &host.hostname, MAX_HOST_TEXT_CHARS)?;
    text("kernel", &host.kernel, MAX_HOST_TEXT_CHARS)?;
    text("arch", &host.arch, MAX_HOST_TEXT_CHARS)?;
    if let Some(os) = &host.os {
        text("os", os, MAX_HOST_TEXT_CHARS)?;
    }
    capabilities(&snapshot.capabilities)?;
    for process in &snapshot.processes {
        command("process", &process.name, &process.cmdline)?;
        if let Some(cgroup) = &process.cgroup {
            text("process cgroup", cgroup, MAX_PATH_CHARS)?;
        }
    }
    for cgroup in &snapshot.cgroups {
        text("cgroup path", &cgroup.path, MAX_PATH_CHARS)?;
    }
    snapshot.events.iter().try_for_each(event)
}

/// The server's own text, and the capabilities it reports.
pub fn hello(hello: &Hello) -> Result<(), Error> {
    text("server name", &hello.server.name, MAX_HOST_TEXT_CHARS)?;
    text("server version", &hello.server.version, MAX_HOST_TEXT_CHARS)?;
    match &hello.capabilities {
        Some(found) => capabilities(found),
        None => Ok(()),
    }
}

fn capabilities(capabilities: &Capabilities) -> Result<(), Error> {
    for collector in &capabilities.collectors {
        text("collector name", &collector.name, MAX_NAME_CHARS)?;
        if let Some(reason) = &collector.reason {
            text("collector reason", reason, MAX_REASON_CHARS)?;
        }
    }
    Ok(())
}

pub fn host_sample(sample: &HostSample) -> Result<(), Error> {
    version("host sample", sample.schema_version)
}

pub fn history_point(point: &HistoryPoint) -> Result<(), Error> {
    if let Some(snapshot) = &point.snapshot {
        self::snapshot(snapshot)?;
    }
    if point.snapshot.is_none() && point.rollup.is_none() {
        return Err(Error::Invalid(
            "an answer from history with nothing in it".into(),
        ));
    }
    if let Some(rollup) = &point.rollup {
        version("rollup", rollup.schema_version)?;
        for process in &rollup.processes {
            command("rollup process", &process.name, &process.cmdline)?;
            if let Some(cgroup) = &process.cgroup {
                text("rollup process cgroup", cgroup, MAX_PATH_CHARS)?;
            }
        }
        for cgroup in &rollup.cgroups {
            text("rollup cgroup path", &cgroup.path, MAX_PATH_CHARS)?;
        }
    }
    Ok(())
}

/// Its points are in order and none twice, so that whoever draws them
/// need not look.
pub fn series(series: &Series) -> Result<(), Error> {
    version("series", series.schema_version)?;
    let in_order = series
        .points
        .is_sorted_by(|before, after| before.at_ms < after.at_ms);
    if series.step_ms == 0 || !in_order {
        return Err(Error::Invalid("a series out of order".into()));
    }
    Ok(())
}

pub fn event(event: &Event) -> Result<(), Error> {
    match &event.kind {
        EventKind::OomKill { cgroup } => text("event cgroup", cgroup, MAX_PATH_CHARS),
        EventKind::PressureHigh {
            cgroup: Some(cgroup),
            ..
        } => text("event cgroup", cgroup, MAX_PATH_CHARS),
        _ => Ok(()),
    }
}

fn version(what: &str, found: u32) -> Result<(), Error> {
    if found == SCHEMA_VERSION {
        Ok(())
    } else {
        Err(Error::Invalid(format!(
            "a {what} of schema version {found}; this client reads {SCHEMA_VERSION}"
        )))
    }
}

fn command(what: &str, name: &str, cmdline: &[String]) -> Result<(), Error> {
    text(&format!("{what} name"), name, MAX_NAME_CHARS)?;
    // One more than is kept: the ellipsis that marks a cut.
    if cmdline.len() > MAX_ARGS + 1 {
        return Err(Error::Invalid(format!(
            "a {what} with {} arguments",
            cmdline.len()
        )));
    }
    cmdline
        .iter()
        .try_for_each(|arg| text(&format!("{what} argument"), arg, MAX_ARG_CHARS))?;
    // The writer stops adding arguments past MAX_CMDLINE_BYTES as JSON,
    // keeping the first however long it is, and marks the cut.
    let first = cmdline.first().map_or(0, |arg| json_bytes(arg));
    let total: usize = cmdline.iter().map(|arg| json_bytes(arg)).sum();
    if total > MAX_CMDLINE_BYTES.max(first) + json_bytes("\u{2026}") {
        return Err(Error::Invalid(format!(
            "a {what} command line of {total} bytes"
        )));
    }
    Ok(())
}

/// What `text` takes as a JSON string, without its quotes: as
/// `tm_collect::parse::json_bytes` counts it for the writer.
fn json_bytes(text: &str) -> usize {
    text.bytes()
        .map(|byte| match byte {
            b'"' | b'\\' | b'\n' | b'\t' | b'\r' | 0x08 | 0x0c => 2,
            0..=0x1f => 6,
            _ => 1,
        })
        .sum()
}

/// Text of at most `most` characters, and the ellipsis a writer adds
/// where it cut.
pub(crate) fn text(what: &str, value: &str, most: usize) -> Result<(), Error> {
    let most = most + 1;
    // Bytes first: no text of more bytes than four times the characters
    // allowed can be within them, and counting bytes is free.
    if value.len() <= most || (value.len() <= most * 4 && value.chars().count() <= most) {
        Ok(())
    } else {
        Err(Error::Invalid(format!(
            "a {what} longer than {most} characters"
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_is_counted_in_characters() {
        // 64, and the mark of a cut.
        assert!(text("x", &format!("{}\u{2026}", "é".repeat(64)), 64).is_ok());
        assert!(text("x", &"é".repeat(66), 64).is_err());
        assert!(text("x", &"a".repeat(65), 64).is_ok());
        assert!(text("x", &"a".repeat(66), 64).is_err());
    }

    #[test]
    fn the_points_of_a_series_are_in_order() {
        let read = |step: u64, points: [u64; 2]| {
            let stat = serde_json::json!({"min": 0, "avg": 0, "max": 0});
            let points = points.map(|at_ms| {
                serde_json::json!({"at_ms": at_ms, "samples": 1, "cpu_usage": stat,
                    "load1": stat, "memory_available": stat, "swap_used": stat,
                    "pressure": {}})
            });
            let series = serde_json::json!({"schema_version": SCHEMA_VERSION, "since_ms": 0,
                "until_ms": 9, "step_ms": step, "points": points, "damaged_records": 0});
            super::series(&serde_json::from_value(series).unwrap())
        };
        assert!(read(1, [1, 2]).is_ok());
        assert!(read(1, [2, 2]).is_err());
        assert!(read(1, [2, 1]).is_err());
        assert!(read(0, [1, 2]).is_err());
    }

    #[test]
    fn a_cut_command_line_keeps_its_mark() {
        let args = vec!["a".to_owned(); MAX_ARGS + 1];
        assert!(command("process", "a", &args).is_ok());
        let args = vec!["a".to_owned(); MAX_ARGS + 2];
        assert!(command("process", "a", &args).is_err());
        // Within the count, but more than the writer keeps of a line.
        let args = vec!["a".repeat(MAX_ARG_CHARS); 20];
        assert!(command("process", "a", &args).is_err());
        let mut args = vec!["a".repeat(MAX_ARG_CHARS); 8];
        args.push("\u{2026}".to_owned());
        assert!(command("process", "a", &args).is_ok());
    }
}
