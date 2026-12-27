// SPDX-License-Identifier: GPL-3.0-or-later
//! What the user says of masking: rules of their own beside those of
//! [`crate::redact`], and how much of a command line each output shows.
//!
//! Both are in one text file, `$XDG_CONFIG_HOME/tm/redact` or
//! `~/.config/tm/redact`, a rule a line. `#` starts a comment.
//!
//! ```text
//! name pin               # the value of --pin, --db-pin, DB_PIN=, "pin":
//! keep max-key           # not a secret, though its name sounds like one
//! starts ghp_            # any word that starts so
//! option backup -k       # the value of this option of this program
//! hide vault             # everything after this program's name
//!
//! output history hidden  # of a command line, only the program
//! output terminal plain  # as `tm --no-redact`
//! output mcp masked      # as it is without a line for it
//! output mcp-http hidden # the same over HTTP, which `mcp` does not set
//! ```
//!
//! A line that is not understood is an error, and not passed over: a
//! secret would be shown for a slip of the pen.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::redact::{MASK, is_name, redact, without_digits, words};

/// Largest file read, and most rules in it: each is looked for in every
/// command line.
const MAX_BYTES: u64 = 64 << 10;
const MAX_RULES: usize = 256;
/// Fewest characters that `starts` takes: fewer would mask words at random.
const MIN_START: usize = 3;

/// The user's own rules.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Rules {
    /// The last words of names whose value is a secret, and of those whose
    /// value is not.
    secret: Vec<Vec<String>>,
    kept: Vec<Vec<String>>,
    starts: Vec<String>,
    /// The options of each program whose value is a secret.
    options: BTreeMap<String, Vec<String>>,
    hidden: Vec<String>,
}

impl Rules {
    /// Whether a name is a secret's, if there is a rule for it: of these
    /// words as `written`, and without the digits they end in. One that
    /// makes it a secret comes first, and is the wider of the two.
    pub(crate) fn name(&self, written: &[String], words: &[String]) -> Option<bool> {
        if self.secret.iter().any(|rule| words.ends_with(rule)) {
            Some(true)
        } else if self.kept.iter().any(|rule| written.ends_with(rule)) {
            Some(false)
        } else {
            None
        }
    }

    /// Applies the rules for programs to `masked`, which is `args` after
    /// the other rules: from where a program is first named, wherever that
    /// is. What comes after may be another command's, and is masked if it
    /// looks the same: where one ends is a guess, and a wrong one would
    /// show the secret.
    pub(crate) fn mask_programs(&self, args: &[String], masked: &mut [String]) {
        for program in &self.hidden {
            let Some((index, from)) = named(program, args, masked) else {
                continue;
            };
            let arg = &mut masked[index];
            if from < arg.len() {
                let space = arg[from..].starts_with(char::is_whitespace);
                arg.truncate(from);
                arg.push_str(if space { " " } else { "" });
                arg.push_str(MASK);
            }
            masked[index + 1..].fill(MASK.to_owned());
        }
        for (program, options) in &self.options {
            let Some((index, from)) = named(program, args, masked) else {
                continue;
            };
            let all = |text: &str| {
                let next = |at| next_option(text, at, options).map(|(_, end, _)| end);
                std::iter::successors(next(0), |end| next(*end)).count()
            };
            // Another rule took one of the options for a value, so what
            // comes after it is not known to be one.
            let lost = |arg: &str, masked: &str| all(arg) > all(masked);
            if lost(&args[index], &masked[index]) {
                masked[index].truncate(from);
                masked[index].push_str(MASK);
            }
            mask_in_text(&mut masked[index], from, options);
            let mut value = false;
            for (arg, written) in masked[index + 1..].iter_mut().zip(&args[index + 1..]) {
                if std::mem::take(&mut value) {
                    *arg = MASK.to_owned();
                    continue;
                }
                if lost(written, arg) {
                    value = options.contains(written);
                    *arg = MASK.to_owned();
                    continue;
                }
                match option_at(arg, options, |rest| rest.is_empty()) {
                    Some((_, true)) => value = true,
                    // The rest of the argument, whatever it is.
                    Some((end, false)) if end < arg.len() => {
                        arg.truncate(end);
                        arg.push_str(MASK);
                    }
                    Some(_) => {}
                    None => mask_in_text(arg, 0, options),
                }
            }
        }
    }

    /// Masks the rest of each word in `text` that starts as a secret does.
    pub(crate) fn mask_starts(&self, mut text: String) -> String {
        for start in &self.starts {
            // Made anew, not changed in place: a long line full of them
            // would be moved up at each.
            let mut masked = String::new();
            let mut done = 0;
            for (at, _) in text.match_indices(start.as_str()) {
                if at < done || !starts_word(&text[..at]) {
                    continue;
                }
                let rest = at + start.len();
                let length = text[rest..].find(|c| !of_token(c));
                let end = length.map_or(text.len(), |length| rest + length);
                if end > rest {
                    masked.push_str(&text[done..rest]);
                    masked.push_str(MASK);
                    done = end;
                }
            }
            if done > 0 {
                masked.push_str(&text[done..]);
                text = masked;
            }
        }
        text
    }
}

/// Whether a token can start after `before`: not inside a word, but after
/// a short option it is glued to (`-tghp_x`), and after an escape in a URL
/// (`%3Dghp_x`).
fn starts_word(before: &str) -> bool {
    let mut last = before.chars().rev();
    let (one, two, three) = (last.next(), last.next(), last.next());
    let alphanumeric = |c: Option<char>| c.is_some_and(char::is_alphanumeric);
    let hex = |c: Option<char>| c.is_some_and(|c| c.is_ascii_hexdigit());
    !alphanumeric(one)
        || (two == Some('-') && !alphanumeric(three))
        || (three == Some('%') && hex(two) && hex(one))
}

/// Where in `masked` a program is first named in `args`: which argument,
/// and the end of its name there. That is the argument's start, if part of
/// it was masked so that the place cannot be told.
fn named(program: &str, args: &[String], masked: &[String]) -> Option<(usize, usize)> {
    let mut named = args.iter().enumerate();
    let index = named.find_map(|(index, arg)| {
        let named = mentions(program, arg, index == 0).next().is_some();
        named.then_some(index)
    })?;
    let count = |text: &str| mentions(program, text, index == 0).count();
    let whole = count(&args[index]) == count(&masked[index]);
    let end = mentions(program, &masked[index], index == 0).next();
    Some((index, end.filter(|_| whole).unwrap_or(0)))
}

/// The ends of the places in `text` where a program is named: by its name
/// or a path to it, at the start of what a process calls itself
/// (`vault: open`) and next to what a shell knows (`(vault<f`), but not in
/// a longer name. `first`: in the first argument, which a login shell
/// starts with `-`.
fn mentions<'a>(program: &'a str, text: &'a str, first: bool) -> impl Iterator<Item = usize> + 'a {
    let in_name = |c: char| c.is_alphanumeric() || matches!(c, '_' | '-' | '.');
    text.match_indices(program).filter_map(move |(at, _)| {
        let end = at + program.len();
        let starts = !text[..at].ends_with(in_name) || (first && &text[..at] == "-");
        let ends = !text[end..].starts_with(|c| in_name(c) || c == '/');
        (starts && ends).then_some(end)
    })
}

/// The option that `text` starts with: where the secret after it starts,
/// and whether that is the next word (`-k x`) and not the rest of this one
/// (`-kx`, `--seed=x`). `over` tells whether the word is over before what
/// it is given. A whole option comes before the start of a longer one.
fn option_at(text: &str, options: &[String], over: impl Fn(&str) -> bool) -> Option<(usize, bool)> {
    let mut glued = None;
    for option in options {
        let Some(rest) = text.strip_prefix(option.as_str()) else {
            continue;
        };
        if over(rest) {
            return Some((option.len(), true));
        }
        if !option.starts_with("--") {
            glued = glued.max(Some(option.len()));
        } else if rest.starts_with('=') {
            glued = glued.max(Some(option.len() + 1));
        }
    }
    glued.map(|end| (end, false))
}

/// The next option in `text` from `at` on, as [`option_at`] has it, with
/// where it starts.
fn next_option(text: &str, mut at: usize, options: &[String]) -> Option<(usize, usize, bool)> {
    let boundary = |c: char| c.is_whitespace() || "\"';&|()`<>".contains(c);
    let over = |rest: &str| rest.is_empty() || rest.starts_with(|c| boundary(c) || c == '\\');
    while let Some(dash) = text[at..].find('-') {
        let start = at + dash;
        at = start + 1;
        if start > 0 && !text[..start].ends_with(boundary) {
            continue;
        }
        if let Some((length, separate)) = option_at(&text[start..], options, over) {
            return Some((start, start + length, separate));
        }
    }
    None
}

/// Masks the values of the options in a command line that is one argument,
/// as given to `sh -c`, from `from` on. A value ends at a blank, but if
/// there is a quote or a backslash about, all that follows is masked:
/// quotes nest in too many ways to tell which one closes.
fn mask_in_text(text: &mut String, from: usize, options: &[String]) {
    let quoting = |c: char| matches!(c, '"' | '\'' | '\\');
    let mut out = String::new();
    let (mut done, mut at) = (0, from);
    while let Some((start, end, separate)) = next_option(text, at, options) {
        let rest = &text[end..];
        let blanks = match separate {
            true => rest.len() - rest.trim_start().len(),
            false => 0,
        };
        let value = &rest[blanks..];
        let word = value.find(char::is_whitespace).unwrap_or(value.len());
        let quoted = text[..start].ends_with(quoting) || value[..word].contains(quoting);
        let length = if quoted { value.len() } else { word };
        at = end + blanks + length;
        if length > 0 {
            out.push_str(&text[done..end + blanks]);
            out.push_str(MASK);
            done = at;
        }
    }
    if done > 0 {
        out.push_str(&text[done..]);
        *text = out;
    }
}

/// Whether a token goes on with `c`.
fn of_token(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | '+' | '/' | '=' | '~')
}

/// How much of a command line an output shows.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    /// All of it.
    Plain,
    /// All but what looks like a secret.
    #[default]
    Masked,
    /// The program alone.
    Hidden,
}

/// How command lines are masked for one output.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Masking {
    level: Level,
    rules: Arc<Rules>,
}

impl Masking {
    pub fn new(level: Level, rules: Arc<Rules>) -> Self {
        Self { level, rules }
    }

    /// None at all.
    pub fn plain() -> Self {
        Self::new(Level::Plain, Arc::default())
    }

    pub fn is_plain(&self) -> bool {
        self.level == Level::Plain
    }

    pub fn mask(&self, cmdline: &mut Vec<String>) {
        if self.is_plain() {
            return;
        }
        redact(cmdline, &self.rules);
        if self.level == Level::Hidden
            && let Some(program) = cmdline.first_mut()
        {
            // Some programs write a line of their own over it all.
            let end = program.find(char::is_whitespace);
            let more = end.is_some_and(|end| end < program.len());
            program.truncate(end.unwrap_or(program.len()));
            if more || cmdline.len() > 1 {
                cmdline.truncate(1);
                cmdline.push(MASK.to_owned());
            }
        }
    }
}

/// What the file says.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Settings {
    rules: Arc<Rules>,
    history: Option<Level>,
    terminal: Level,
    mcp: Level,
    mcp_http: Level,
}

impl Settings {
    /// Where the file is, whether or not there is one.
    pub fn path(env: impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
        Some(config_dir(env)?.join("redact"))
    }

    /// The file's settings; the usual ones if there is no file.
    pub fn read(path: Option<&Path>) -> io::Result<Self> {
        let Some(path) = path else {
            return Ok(Self::default());
        };
        let named =
            |error: io::Error| io::Error::new(error.kind(), format!("{}: {error}", path.display()));
        let invalid = |why: &str| named(io::Error::new(io::ErrorKind::InvalidData, why));
        let mut text = String::new();
        match std::fs::File::open(path) {
            Ok(file) => file
                .take(MAX_BYTES + 1)
                .read_to_string(&mut text)
                .map_err(named)?,
            // A link to nowhere is a file that should be there.
            Err(error)
                if error.kind() == io::ErrorKind::NotFound && path.symlink_metadata().is_err() =>
            {
                return Ok(Self::default());
            }
            Err(error) => return Err(named(error)),
        };
        if text.len() as u64 > MAX_BYTES {
            return Err(invalid(&format!("more than {MAX_BYTES} bytes")));
        }
        Self::parse(&text).map_err(|why| invalid(&why))
    }

    fn parse(text: &str) -> Result<Self, String> {
        let mut rules = Rules::default();
        let mut found = Self::default();
        let mut count = 0;
        for (index, line) in text.lines().enumerate() {
            // A comment starts at a word: `a#b` is one.
            let split = line.split_whitespace();
            let line: Vec<&str> = split.take_while(|word| !word.starts_with('#')).collect();
            let bad = |why: &str| format!("line {}: {why}", index + 1);
            match line[..] {
                [] => continue,
                _ if line.iter().any(|word| word.contains(['"', '\'', '#'])) => {
                    return Err(bad(
                        "words are written without quotes, and a comment after a blank",
                    ));
                }
                ["name" | "keep", name] => {
                    let written = words(name);
                    let last = without_digits(written.clone());
                    if !is_name(name) || last.is_empty() {
                        return Err(bad("a name is of letters, digits, -, _ and ."));
                    }
                    match line[0] {
                        "name" => rules.secret.push(last),
                        _ => rules.kept.push(written),
                    }
                }
                ["starts", start] if start.chars().count() < MIN_START => {
                    return Err(bad(&format!(
                        "`starts` takes {MIN_START} characters or more"
                    )));
                }
                ["starts", start] => rules.starts.push(start.to_owned()),
                ["option", program, option] => {
                    let option_like = option.len() > 1 && option.starts_with('-') && option != "--";
                    if program.contains('/') || !option_like || option.contains('=') {
                        return Err(bad("write a program's name and its option: backup -k"));
                    }
                    let of = rules.options.entry(program.to_owned()).or_default();
                    of.push(option.to_owned());
                }
                ["hide", program] if program.contains('/') => {
                    return Err(bad("write the program's name, without its path"));
                }
                ["hide", program] => rules.hidden.push(program.to_owned()),
                ["output", output, level] => {
                    let level = match level {
                        "plain" => Level::Plain,
                        "masked" => Level::Masked,
                        "hidden" => Level::Hidden,
                        _ => return Err(bad("an output is plain, masked or hidden")),
                    };
                    match output {
                        // What the recorder collects masked cannot be
                        // written plain.
                        "history" if level == Level::Plain => {
                            return Err(bad("history is masked or hidden; for a recorder that \
                                            masks nothing, start it with --no-redact"));
                        }
                        "history" => found.history = Some(level),
                        "terminal" => found.terminal = level,
                        "mcp" => found.mcp = level,
                        "mcp-http" => found.mcp_http = level,
                        _ => {
                            return Err(bad("the outputs are history, terminal, mcp and mcp-http"));
                        }
                    }
                }
                _ => {
                    return Err(bad("a line is: name NAME, keep NAME, starts TEXT, \
                                    option PROGRAM OPTION, hide PROGRAM or output OUTPUT LEVEL"));
                }
            }
            count += 1;
            if count > MAX_RULES {
                return Err(bad(&format!("more than {MAX_RULES} rules")));
            }
        }
        found.rules = Arc::new(rules);
        Ok(found)
    }

    /// For what the recorder collects, unless it is told not to mask.
    pub fn collected(&self) -> Masking {
        self.at(Level::Masked)
    }

    /// For what it writes to its history, if that is not as collected.
    pub fn history(&self) -> Option<Masking> {
        self.history.map(|level| self.at(level))
    }

    /// For what `tm` shows.
    pub fn terminal(&self) -> Masking {
        self.at(self.terminal)
    }

    /// For what an MCP client on this machine is given.
    pub fn mcp(&self) -> Masking {
        self.at(self.mcp)
    }

    /// For what one is given over HTTP, from wherever it may be.
    pub fn mcp_http(&self) -> Masking {
        self.at(self.mcp_http)
    }

    fn at(&self, level: Level) -> Masking {
        Masking::new(level, Arc::clone(&self.rules))
    }
}

/// `$XDG_CONFIG_HOME/tm`, or `~/.config/tm`.
pub fn config_dir(env: impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    let absolute = |name: &str| {
        let value = PathBuf::from(env(name)?);
        value.is_absolute().then_some(value)
    };
    let config = absolute("XDG_CONFIG_HOME").or_else(|| Some(absolute("HOME")?.join(".config")))?;
    Some(config.join("tm"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `args` as the terminal shows them.
    fn masked(settings: &str, args: &[&str]) -> String {
        let settings = Settings::parse(settings).unwrap();
        let mut args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
        settings.terminal().mask(&mut args);
        args.join(" ")
    }

    #[test]
    fn a_name_is_a_secrets_in_every_form_that_the_built_in_ones_are() {
        let rules = "name pin\nkeep max-key # not one\n";
        for (args, expected) in [
            (&["a", "--pin", "1234"][..], "a --pin ***"),
            (&["a", "--db-pin=1234"], "a --db-pin=***"),
            (&["a", "-e", "DB_PIN2=1234"], "a -e DB_PIN2=***"),
            (&["a", r#"{"pin": "1234"}"#], r#"a {"pin": "***"}"#),
            (&["sh", "-c", "a --pin 1234 b"], "sh -c a --pin *** b"),
            // Not those it is only a part of.
            (&["a", "--pinned", "1234"], "a --pinned 1234"),
            (&["a", "--pin-file", "f"], "a --pin-file f"),
            (&["a", "--max-key", "7"], "a --max-key 7"),
            (&["a", "--key", "7"], "a --key ***"),
        ] {
            assert_eq!(masked(rules, args), expected);
        }
        assert_eq!(
            masked("keep key2", &["a", "--key", "1", "--key2", "2"]),
            "a --key *** --key2 2"
        );
        // What makes a secret comes first.
        assert_eq!(
            masked("keep pin\nname pin", &["a", "--pin", "1"]),
            "a --pin ***"
        );
    }

    #[test]
    fn a_word_that_starts_as_a_token_does_is_masked_wherever_it_is() {
        let masked = |args: &[&str]| masked("starts ghp_\nstarts sk-", args);
        assert_eq!(masked(&["login", "ghp_a1B2"]), "login ghp_***");
        assert_eq!(
            masked(&["sh", "-c", "x 'ghp_a1' https://h/ghp_b2?c sk-d.e/f=;y"]),
            "sh -c x 'ghp_***' https://h/ghp_***?c sk-***;y"
        );
        assert_eq!(
            masked(&["a", "xghp_a", "ghp_", "task-1"]),
            "a xghp_a ghp_ task-1"
        );
    }

    #[test]
    fn a_line_full_of_tokens_is_masked_in_linear_time() {
        let settings = Settings::parse("starts ghp_\nname pin\noption a -k\nhide vault").unwrap();
        let mut args = vec!["a".into(), "ghp_a ".repeat(1 << 18), "ghp_".repeat(1 << 18)];
        args.extend(["-k \\\"".repeat(1 << 17), "\"-".repeat(1 << 18)]);
        let started = std::time::Instant::now();
        settings.terminal().mask(&mut args);
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
        assert!(!args[1].contains('a') && args[2] == "ghp_***");
    }

    #[test]
    fn an_option_is_masked_in_every_form_a_shell_takes_it() {
        let rules = "option backup -k\noption backup -key\noption backup --seed\noption other -p";
        for (args, expected) in [
            (
                &[
                    "/usr/bin/backup",
                    "-k",
                    "S",
                    "-v",
                    "-kS",
                    "--seed=S;a",
                    "--seed",
                    "-S",
                ][..],
                "/usr/bin/backup -k *** -v -k*** --seed=*** --seed ***",
            ),
            (&["backup", "-key", "S", "-keS"], "backup -key *** -k***"),
            (&["tool", "-k", "a"], "tool -k a"),
            (
                &["backup", "--seeds", "1", "--seed="],
                "backup --seeds 1 --seed=",
            ),
            // What the built-in rules find stays masked.
            (&["other", "-password", "S"], "other -p*** ***"),
            // Another program's name does not end it, nor does what comes
            // before the program or what a shell ends commands with.
            (
                &["backup", "-r", "/srv/other", "-k", "S"],
                "backup -r /srv/other -k ***",
            ),
            (
                &["python3", "-u", "/opt/backup", "-k", "S"],
                "python3 -u /opt/backup -k ***",
            ),
            (
                &["sh", "-c", "backup --seed=S; ls"],
                "sh -c backup --seed=*** ls",
            ),
            (&["sh", "-c", "backup -kS;S&S x"], "sh -c backup -k*** x"),
            (
                &["sh", "-c", "backup $(date) 2>&1 -k S x"],
                "sh -c backup $(date) 2>&1 -k *** x",
            ),
            (&["sh", "-c", "backup '-kS S' x"], "sh -c backup '-k***"),
            (&["sh", "-c", "backup \"-k\" S x"], "sh -c backup \"-k***"),
            (
                &["sh", "-c", "backup \"--seed=S\" x"],
                "sh -c backup \"--seed=***",
            ),
            (
                &["sh", "-c", "backup -k 'S S'\"S S\"S x"],
                "sh -c backup -k ***",
            ),
            (&["sh", "-c", "backup -k S\\ S x"], "sh -c backup -k ***"),
            (
                &["sh", "-c", "sh -c \"backup -k \\\"S S\\\" x\""],
                "sh -c sh -c \"backup -k ***",
            ),
            (
                &["sh", "-c", "backup -k S x -kS y"],
                "sh -c backup -k *** x -k*** y",
            ),
            (&["sh", "-c", "backup -k\"S S\" x"], "sh -c backup -k***"),
            (
                &["sh", "-c", "a 'backup -k '\\''S S'\\'' x'"],
                "sh -c a 'backup -k ***",
            ),
            (
                &["sh", "-c", "backup -k a\\$\"S S\" x"],
                "sh -c backup -k ***",
            ),
            (&["sh", "-c", "backup -k S\\\\ S x"], "sh -c backup -k ***"),
            (
                &["python3", "-c", "x(['backup', '-k', 'S'])"],
                "python3 -c x(['backup', '-k***",
            ),
            // A built-in rule takes `-key` for the value of `--auth`.
            (&["backup", "--auth", "-key", "S"], "backup --auth *** ***"),
            (&["sh", "-c", "backup --auth -key S"], "sh -c backup***"),
            (&["sh", "-c", "backup -k 'S S"], "sh -c backup -k ***"),
            (
                &["sh", "-c", "backup \"$@\"", "_", "-k", "S"],
                "sh -c backup \"$@\" _ -k ***",
            ),
            (
                &["sh", "-c", "a --token x;backup -k S"],
                "sh -c a --token *** -k ***",
            ),
        ] {
            assert_eq!(masked(rules, args), expected, "{args:?}");
        }
    }

    #[test]
    fn nothing_after_a_hidden_programs_name_is_shown() {
        for (args, expected) in [
            (
                &["sudo", "-u", "/opt/vault", "open", "S"][..],
                "sudo -u /opt/vault *** ***",
            ),
            (&["sh", "-c", "cd /; vault open S"], "sh -c cd /; vault ***"),
            (
                &["sh", "-c", "vault \"$@\"", "_", "S"],
                "sh -c vault *** *** ***",
            ),
            (&["sh", "-c", "a --token x;vault open S"], "sh -c ***"),
            (
                &["sudo", "--ask-password", "vault", "open", "S"],
                "sudo --ask-password *** *** ***",
            ),
            (&["vault<f S"], "vault***"),
            (&["vault: open S"], "vault***"),
            (&["-vault", "S"], "-vault ***"),
            (&["vault"], "vault"),
            (
                &["vaults", "a", "my-vault", "/vault/b", "vault.txt"],
                "vaults a my-vault /vault/b vault.txt",
            ),
        ] {
            assert_eq!(masked("hide vault", args), expected, "{args:?}");
        }
    }

    #[test]
    fn each_output_has_its_level() {
        let secret = ["a", "--password", "x"];
        assert_eq!(masked("", &secret), "a --password ***");
        assert_eq!(masked("output terminal plain", &secret), "a --password x");
        assert_eq!(masked("output terminal hidden", &secret), "a ***");
        // A title over the arguments, and one alone.
        assert_eq!(masked("output terminal hidden", &["db: bob x"]), "db: ***");
        assert_eq!(masked("output terminal hidden", &["a"]), "a");

        let settings = Settings::parse("output mcp hidden").unwrap();
        assert_eq!(settings.mcp().level, Level::Hidden);
        assert_eq!(settings.mcp_http().level, Level::Masked);
        assert_eq!(settings.terminal().level, Level::Masked);
        assert_eq!(settings.collected().level, Level::Masked);
        assert_eq!(settings.history(), None);
    }

    /// What a program on this machine may see is no word on what leaves it.
    #[test]
    fn plain_over_http_has_to_be_said_for_http() {
        let settings = Settings::parse("output mcp plain").unwrap();
        assert!(settings.mcp().is_plain() && !settings.mcp_http().is_plain());
        let settings = Settings::parse("output mcp-http plain").unwrap();
        assert!(!settings.mcp().is_plain() && settings.mcp_http().is_plain());
    }

    #[test]
    fn a_line_that_is_not_understood_is_an_error_with_its_number() {
        for bad in [
            "nam pin",
            "name",
            "name a b",
            "name p*n",
            "name -",
            "starts gh",
            "option backup k",
            "option /bin/backup -k",
            "option backup --k=",
            "hide /opt/vault",
            "output history plain",
            "output mcp none",
            "output web masked",
            "starts 'ghp_'",
            "hide vault#x",
        ] {
            let error = Settings::parse(&format!("# mine\n{bad}")).unwrap_err();
            assert!(error.starts_with("line 2: "), "{bad:?} gave {error}");
        }
        assert!(Settings::parse(&"name pin\n".repeat(MAX_RULES + 1)).is_err());
    }

    #[test]
    fn the_file_is_beside_the_list_of_hosts_and_need_not_be_there() {
        let path = |name: &str| (name == "HOME").then(|| OsString::from("/h"));
        assert_eq!(Settings::path(path), Some("/h/.config/tm/redact".into()));
        let none = Path::new("/nonexistent/redact");
        assert_eq!(Settings::read(Some(none)).unwrap(), Settings::default());
        let dir = tempfile::TempDir::new().unwrap();
        let link = dir.path().join("redact");
        std::os::unix::fs::symlink("nowhere", &link).unwrap();
        assert!(Settings::read(Some(&link)).is_err());
        let error = Settings::read(Some(Path::new("/"))).unwrap_err();
        assert!(error.to_string().starts_with("/: "), "{error}");
    }
}
