// SPDX-License-Identifier: GPL-3.0-or-later
//! Checks what another host sent against the limits a writer applies
//! (`tm_schema::limits`) and the schema version this client reads. The
//! lists are bounded already, as `tm-schema` reads them; the text in
//! them is not, beyond the length of the line it came in.

use tm_schema::limits::{
    MAX_ARG_CHARS, MAX_ARGS, MAX_HOST_TEXT_CHARS, MAX_NAME_CHARS, MAX_PATH_CHARS,
};
use tm_schema::{Event, EventKind, HistoryPoint, HostSample, SCHEMA_VERSION, Snapshot};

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
    for collector in &snapshot.capabilities.collectors {
        text("collector name", &collector.name, MAX_NAME_CHARS)?;
        if let Some(reason) = &collector.reason {
            text("collector reason", reason, MAX_REASON_CHARS)?;
        }
    }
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

pub fn host_sample(sample: &HostSample) -> Result<(), Error> {
    version("host sample", sample.schema_version)
}

pub fn history_point(point: &HistoryPoint) -> Result<(), Error> {
    if let Some(snapshot) = &point.snapshot {
        self::snapshot(snapshot)?;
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
        .try_for_each(|arg| text(&format!("{what} argument"), arg, MAX_ARG_CHARS))
}

/// Text of at most `most` characters, and the ellipsis a writer adds
/// where it cut.
fn text(what: &str, value: &str, most: usize) -> Result<(), Error> {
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
    fn a_cut_command_line_keeps_its_mark() {
        let args = vec!["a".to_owned(); MAX_ARGS + 1];
        assert!(command("process", "a", &args).is_ok());
        let args = vec!["a".to_owned(); MAX_ARGS + 2];
        assert!(command("process", "a", &args).is_err());
    }
}
