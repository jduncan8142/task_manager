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
//! ```
//!
//! A line that is not understood is an error, and not passed over: a
//! secret would be shown for a slip of the pen.

use std::ffi::OsString;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::redact::{MASK, is_name, redact, secret_words};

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
    /// A program and an option of its.
    options: Vec<(String, String)>,
    hidden: Vec<String>,
}

impl Rules {
    /// Whether a name of these words is a secret's, if there is a rule for
    /// it. One that makes it a secret comes first.
    pub(crate) fn name(&self, words: &[String]) -> Option<bool> {
        let any = |rules: &[Vec<String>]| rules.iter().any(|rule| words.ends_with(rule));
        if any(&self.secret) {
            Some(true)
        } else if any(&self.kept) {
            Some(false)
        } else {
            None
        }
    }

    /// The program of that name, if there are rules for it.
    pub(crate) fn program(&self, name: &str) -> Option<&str> {
        let of_options = self.options.iter().map(|(program, _)| program);
        let mut known = of_options.chain(&self.hidden).map(String::as_str);
        known.find(|known| *known == name)
    }

    pub(crate) fn hides(&self, program: &str) -> bool {
        self.hidden.iter().any(|hidden| hidden == program)
    }

    /// What of `item` comes before the secret, if it is an option of
    /// `program` that takes one: all of it, if the secret comes next.
    pub(crate) fn option<'a>(&self, program: &str, item: &'a str) -> Option<&'a str> {
        let mut options = self.options.iter().filter(|(known, _)| known == program);
        options.find_map(|(_, option)| {
            let rest = item.strip_prefix(option.as_str())?;
            // `--seed=x`, but `-kx`.
            let separator = match option.starts_with("--") && !rest.is_empty() {
                true if rest.len() > 1 && rest.starts_with('=') => 1,
                true => return None,
                false => 0,
            };
            Some(&item[..option.len() + separator])
        })
    }

    /// Masks the rest of each word in `text` that starts as a secret does.
    pub(crate) fn mask_starts(&self, mut text: String) -> String {
        for start in &self.starts {
            // Made anew, not changed in place: a long line full of them
            // would be moved up at each.
            let mut masked = String::new();
            let mut done = 0;
            for (at, _) in text.match_indices(start.as_str()) {
                if at < done || text[..at].ends_with(char::is_alphanumeric) {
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
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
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
            let line = line.split('#').next().unwrap_or_default();
            let words: Vec<&str> = line.split_whitespace().collect();
            let bad = |why: &str| format!("line {}: {why}", index + 1);
            match words[..] {
                [] => continue,
                ["name", name] | ["keep", name] => {
                    let last = secret_words(name);
                    if !is_name(name) || last.is_empty() {
                        return Err(bad("a name is of letters, digits, -, _ and ."));
                    }
                    let of = match words[0] {
                        "name" => &mut rules.secret,
                        _ => &mut rules.kept,
                    };
                    of.push(last);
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
                    rules.options.push((program.to_owned(), option.to_owned()));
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
                        _ => return Err(bad("the outputs are history, terminal and mcp")),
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
        let settings = Settings::parse("starts ghp_\nname pin\nhide vault").unwrap();
        let mut args = vec!["ghp_a ".repeat(1 << 18), "ghp_".repeat(1 << 18)];
        let started = std::time::Instant::now();
        settings.terminal().mask(&mut args);
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
        assert!(!args[0].contains('a') && args[1] == "ghp_***");
    }

    #[test]
    fn options_and_programs_can_be_named() {
        let rules = "option backup -k\noption backup --seed\nhide vault";
        let masked = |args: &[&str]| masked(rules, args);
        assert_eq!(
            masked(&[
                "/usr/bin/backup",
                "-k",
                "a",
                "-v",
                "-kb",
                "--seed=c",
                "--seed",
                "d",
                "-s"
            ]),
            "/usr/bin/backup -k *** -v -k*** --seed=*** --seed *** -s"
        );
        assert_eq!(masked(&["other", "-k", "a"]), "other -k a");
        assert_eq!(masked(&["backup", "--seeds", "1"]), "backup --seeds 1");
        assert_eq!(
            masked(&["sh", "-c", "backup -k 'a b' && other -k c"]),
            "sh -c backup -k ***' && other -k c"
        );
        assert_eq!(
            masked(&["sudo", "/opt/vault", "open", "x"]),
            "sudo /opt/vault *** ***"
        );
        assert_eq!(
            masked(&["sh", "-c", "cd /; vault open x"]),
            "sh -c cd /; vault ***"
        );
        assert_eq!(masked(&["vault"]), "vault");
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
        assert_eq!(settings.terminal().level, Level::Masked);
        assert_eq!(settings.collected().level, Level::Masked);
        assert_eq!(settings.history(), None);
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
        let error = Settings::read(Some(Path::new("/"))).unwrap_err();
        assert!(error.to_string().starts_with("/: "), "{error}");
    }
}
