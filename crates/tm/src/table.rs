// SPDX-License-Identifier: GPL-3.0-or-later
//! Lines of a table with their columns under each other.

use std::io::{self, Write};

use crate::format::{clip, width};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Align {
    Left,
    Right,
}

pub struct Table {
    columns: Vec<(&'static str, Align)>,
    rows: Vec<Vec<String>>,
}

impl Table {
    pub fn new(columns: &[(&'static str, Align)]) -> Self {
        Self {
            columns: columns.to_vec(),
            rows: Vec::new(),
        }
    }

    /// Adds a row; its cells hold no text that was not cleaned.
    pub fn row(&mut self, cells: Vec<String>) {
        debug_assert_eq!(cells.len(), self.columns.len());
        self.rows.push(cells);
    }

    /// Writes the headings and the rows, each line cut to `most` columns
    /// if that is given.
    pub fn write(&self, out: &mut dyn Write, most: Option<usize>) -> io::Result<()> {
        let widths: Vec<usize> = self
            .columns
            .iter()
            .enumerate()
            .map(|(index, (heading, _))| {
                self.rows
                    .iter()
                    .map(|row| width(&row[index]))
                    .fold(width(heading), usize::max)
            })
            .collect();
        let headings: Vec<String> = self
            .columns
            .iter()
            .map(|(heading, _)| (*heading).to_owned())
            .collect();
        for row in std::iter::once(&headings).chain(&self.rows) {
            let mut line = String::new();
            for (index, (cell, (_, align))) in row.iter().zip(&self.columns).enumerate() {
                if index > 0 {
                    line.push_str("  ");
                }
                let room = match align {
                    // Nothing comes after it: one long cell must not make
                    // every line as long.
                    Align::Left if index + 1 == row.len() => String::new(),
                    _ => " ".repeat(widths[index] - width(cell)),
                };
                match align {
                    Align::Left => line.extend([cell.as_str(), &room]),
                    Align::Right => line.extend([&room, cell.as_str()]),
                }
            }
            let line = line.trim_end();
            match most {
                Some(most) => writeln!(out, "{}", clip(line, most))?,
                None => writeln!(out, "{line}")?,
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn columns_line_up_whatever_the_width_of_their_text() {
        let mut table = Table::new(&[
            ("N", Align::Right),
            ("NAME", Align::Left),
            ("X", Align::Left),
        ]);
        table.row(vec!["1".into(), "名".into(), "a".into()]);
        table.row(vec!["100".into(), "plain".into(), "long text".into()]);
        let shown = |most| {
            let mut out = Vec::new();
            table.write(&mut out, most).unwrap();
            String::from_utf8(out).unwrap()
        };
        assert_eq!(
            shown(None),
            "  N  NAME   X\n  1  名     a\n100  plain  long text\n"
        );
        assert_eq!(
            shown(Some(16)),
            "  N  NAME   X\n  1  名     a\n100  plain  lon…\n"
        );
    }
}
