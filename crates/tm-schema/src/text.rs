// SPDX-License-Identifier: GPL-3.0-or-later
//! Escapes text that comes from a host before a person or a program sees
//! it in a terminal. Every program that prints does it with these, so that
//! they agree on what is escaped.

use std::io::{self, Write};

/// Whether a character can change what a reader sees beyond its own place,
/// or is not seen at all: DEL and the C1 controls, the characters that
/// reorder, join or hide text, blank fillers, variation selectors, the
/// invisible tag characters, private-use characters and noncharacters.
/// (serde_json already escapes the C0 controls.)
///
/// This is a list of ranges, not Unicode's full "format" category, which
/// would need a table of the whole character set.
pub fn steers_terminal(c: char) -> bool {
    matches!(
        c,
        '\u{7f}'..='\u{9f}'
            | '\u{ad}'
            | '\u{34f}'
            | '\u{61c}'
            | '\u{115f}'..='\u{1160}'
            | '\u{17b4}'..='\u{17b5}'
            | '\u{180b}'..='\u{180f}'
            | '\u{200b}'..='\u{200f}'
            | '\u{2028}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}'
            | '\u{2800}'
            | '\u{3164}'
            | '\u{e000}'..='\u{f8ff}'
            | '\u{fdd0}'..='\u{fdef}'
            | '\u{fe00}'..='\u{fe0f}'
            | '\u{feff}'
            | '\u{ffa0}'
            | '\u{fff9}'..='\u{fffb}'
            | '\u{13430}'..='\u{1345f}'
            | '\u{1bca0}'..='\u{1bca3}'
            | '\u{1d173}'..='\u{1d17a}'
            | '\u{e0000}'..='\u{e0fff}'
            | '\u{f0000}'..='\u{10ffff}'
    ) || u32::from(c) & 0xfffe == 0xfffe
}

/// Rewrites such characters in serialized JSON as `\uXXXX` escapes. Process
/// names and command lines are chosen by whoever runs the process, and the
/// output is often read in a terminal. The JSON means the same: outside
/// strings it is ASCII, so these only occur inside them, where the escape
/// is the same character.
pub fn terminal_safe(json: String) -> String {
    if !json.contains(steers_terminal) {
        return json;
    }
    let mut safe = String::with_capacity(json.len() + 16);
    for c in json.chars() {
        if steers_terminal(c) {
            // JSON escapes are UTF-16: two of them beyond the basic plane.
            for unit in c.encode_utf16(&mut [0; 2]) {
                safe.push_str(&format!("\\u{unit:04x}"));
            }
        } else {
            safe.push(c);
        }
    }
    safe
}

/// Passes JSON on with what [`terminal_safe`] escapes escaped, as it is
/// written. A character that a write leaves unfinished waits for the
/// rest of it.
pub struct TerminalSafe<W: Write> {
    inner: W,
    pending: Vec<u8>,
}

impl<W: Write> TerminalSafe<W> {
    pub fn new(inner: W) -> Self {
        Self {
            inner,
            pending: Vec::new(),
        }
    }

    fn pass(&mut self, text: &str) -> io::Result<()> {
        if text.contains(steers_terminal) {
            self.inner
                .write_all(terminal_safe(text.to_owned()).as_bytes())
        } else {
            self.inner.write_all(text.as_bytes())
        }
    }
}

impl<W: Write> Write for TerminalSafe<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.pending.extend_from_slice(buf);
        let mut pending = std::mem::take(&mut self.pending);
        let mut from = 0;
        loop {
            match std::str::from_utf8(&pending[from..]) {
                Ok(text) => {
                    self.pass(text)?;
                    from = pending.len();
                    break;
                }
                Err(error) => {
                    let valid = from + error.valid_up_to();
                    // Checked as valid just now.
                    self.pass(std::str::from_utf8(&pending[from..valid]).unwrap_or_default())?;
                    match error.error_len() {
                        // Not text: serde_json writes none, so this is not
                        // a character to steer anything; passed as it is.
                        Some(bad) => {
                            self.inner.write_all(&pending[valid..valid + bad])?;
                            from = valid + bad;
                        }
                        // Unfinished: kept for the next write.
                        None => {
                            from = valid;
                            break;
                        }
                    }
                }
            }
        }
        pending.drain(..from);
        self.pending = pending;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        let pending = std::mem::take(&mut self.pending);
        self.inner.write_all(&pending)?;
        self.inner.flush()
    }
}

/// Escapes control and invisible characters, so that text echoed from the
/// command line or the system cannot drive the terminal or hide in it.
pub fn printable(text: &str) -> String {
    text.chars()
        .flat_map(|c| {
            let unsafe_here = c.is_control() || steers_terminal(c);
            let escaped = unsafe_here.then(|| c.escape_default());
            escaped
                .into_iter()
                .flatten()
                .chain((!unsafe_here).then_some(c))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_steering_characters_are_escaped_in_json() {
        let name = "a\u{9b}31mb\u{202e}c\u{7f}d\u{2066}e\u{feff}f\u{e0041}g\u{206a}h\u{ffff}\u{3164}\u{fe0f} é 名 😀";
        let json = serde_json::to_string(name).unwrap();

        let safe = terminal_safe(json);

        assert_eq!(
            safe,
            r#""a\u009b31mb\u202ec\u007fd\u2066e\ufefff\udb40\udc41g\u206ah\uffff\u3164\ufe0f é 名 😀""#
        );
        // It is the same string to a JSON reader.
        assert_eq!(serde_json::from_str::<String>(&safe).unwrap(), name);
    }

    #[test]
    fn invisible_characters_in_messages_are_escaped() {
        assert_eq!(
            printable("a\u{1b}[31m\u{202e}b\u{e0041}é"),
            "a\\u{1b}[31m\\u{202e}b\\u{e0041}é"
        );
    }

    #[test]
    fn json_written_in_pieces_is_escaped_as_a_whole_would_be() {
        let name = "a\u{9b}b\u{202e}c é 名 😀\u{e0041}";
        let json = serde_json::to_string(&name).unwrap();
        let whole = terminal_safe(json.clone());
        // Every way of cutting it in two, through characters too.
        for cut in 0..=json.len() {
            let mut out = TerminalSafe::new(Vec::new());
            out.write_all(&json.as_bytes()[..cut]).unwrap();
            out.write_all(&json.as_bytes()[cut..]).unwrap();
            out.flush().unwrap();
            assert_eq!(String::from_utf8(out.inner).unwrap(), whole, "cut at {cut}");
        }
        // A byte at a time.
        let mut out = TerminalSafe::new(Vec::new());
        for byte in json.as_bytes() {
            out.write_all(std::slice::from_ref(byte)).unwrap();
        }
        out.flush().unwrap();
        assert_eq!(String::from_utf8(out.inner).unwrap(), whole);
    }

    #[test]
    fn ordinary_json_is_left_alone() {
        let json = r#"{"name":"bash","cmdline":["bash","-c","echo \u001b[31m é"]}"#;

        assert_eq!(terminal_safe(json.to_owned()), json);
    }
}
