// SPDX-License-Identifier: GPL-3.0-or-later
//! Masks secret-looking command-line arguments.
//!
//! This is a heuristic, not a guarantee. It recognises a secret by the name
//! it is passed under, wherever that name appears:
//!
//! - an option and its value: `--password x`, `--password=x`
//! - an assignment, also nested in another option's value: `TOKEN=x`,
//!   `--env=DB_PASSWORD=x`, `--set=db.password=x`
//! - a header: `Authorization: Bearer x`, `--header=X-Api-Key: x`
//! - form, query or connection-string data: `user=bob&password=x`,
//!   `https://host/?token=x`, `Server=db;Pwd=x`
//! - a quoted name and its value, as in JSON: `{"password": "x"}`
//! - the user part of a URL: `scheme://user:x@host`, `scheme://x@host`
//!   (the user too when the password is empty or a placeholder, as with
//!   `https://TOKEN:x-oauth-basic@host`)
//! - `user:password` after `-u`, `--user` or `--proxy-user` (two numbers
//!   are taken to be a user and group id and left alone)
//! - all of the above inside a command line passed as one argument, as to
//!   `sh -c`
//!
//! An argument that as a whole is a secret assignment or header is masked
//! to its end, spaces included (`--password=correct horse`,
//! `Authorization:Bearer x`).
//!
//! A few programs take a secret under an option whose name says nothing.
//! Those it knows by name, wherever the bare name appears as a word of the
//! command line, also behind `$(`, a backtick, `(`, `;`, `|` or `&`:
//! `sshpass -p`, `docker login -p` (and `podman`, `nerdctl`),
//! `redis-cli -a`, and `-pSECRET` for the `mysql` and `mariadb` clients.
//!
//! The user can add to these rules ([`crate::rules`]).
//!
//! What it cannot recognise by itself:
//!
//! - a secret passed as a bare positional argument (`login hunter2`)
//! - a secret glued to a short option, or under an uninformative option,
//!   of any program not listed above, or of a listed one that is named by
//!   its path anywhere but at the start (`sudo /usr/bin/mysql -pSECRET`)
//! - a secret under a name that does not say so (`--pin`, `--otp`, `-k`),
//!   or a plural other than `passwords` and `credentials` (`--tokens`)
//! - the rest of a value that contains a separator followed by something
//!   that looks like another pair (`user=x&password=a&b=c` keeps `b=c`)
//! - inside a command line passed as one argument: a value quoted or
//!   escaped in a way a shell would understand and this does not (`$'..'`,
//!   nested command substitution), and a value with spaces in unquoted
//!   pair data (`curl -d user=x&password=two words` as part of `sh -c`)
//! - a value that looks like an option itself: one starting with `--`, or
//!   a dash and one letter
//! - a URL user part with no colon that contains a `/`
//! - a secret in a file, in the environment or on standard input, which
//!   never appears on a command line at all (and is the better place)
//!
//! It errs towards masking too much, so a harmless value under a
//! secret-sounding name is hidden too. Other places where it masks more
//! than it needs to: a known program's bare name anywhere arms its rule
//! (`find / -name mysql -print` loses `-print`); a secret-sounding word
//! before a colon hides the rest of the argument (`-m "auth: fix login"`);
//! `-u a:b` is read as a user and password whatever the program.

use std::borrow::Cow;

use crate::rules::Rules;

/// What a masked value is replaced with.
pub const MASK: &str = "***";

/// A name marks its value as secret if any of its words ends with one of
/// these. Words are split at punctuation and at camelCase boundaries, and
/// digits at the end of a word are ignored, so `PGPASSWORD`, `db.password`,
/// `accessToken` and `--password2` match but `--max-tokens` and
/// `--tokenizer` do not.
const SECRET_WORDS: &[&str] = &[
    "password",
    "passwords",
    "passwd",
    "passphrase",
    "secret",
    "token",
    "apikey",
    "authkey",
    "accesskey",
    "secretkey",
    "privatekey",
    "credential",
    "credentials",
    "authorization",
    "bearer",
    "cookie",
    "signature",
];

/// Short words that mark a secret only as the last word of a name:
/// `--api-key`, `GH_PAT`, but not `--key-file`.
const SECRET_LAST_WORDS: &[&str] = &["pw", "key", "auth", "sig", "pat"];

/// Endings that mark a secret on the last word of a name: `--db-pass`,
/// `--dbpass`, `MYSQL_PWD`, but not `--pass-through`.
const SECRET_LAST_ENDINGS: &[&str] = &["pass", "pwd"];

/// Words with one of those endings that are not secrets.
const NOT_SECRET_WORDS: &[&str] = &["bypass", "compass"];

/// Options whose value has the form `user:password`.
const USER_OPTIONS: &[&str] = &["-u", "--user", "--proxy-user"];

/// How deep `--a=b=c=...` is followed before the rest is left alone.
const MAX_NESTING: usize = 4;

/// The longest quoted name looked for, in bytes. It bounds the work done at
/// each quote character, which keeps the whole pass linear.
const MAX_QUOTED_NAME: usize = 128;

/// Words that end one command of a shell command line and start the next.
const COMMAND_SEPARATORS: &[&str] = &[";", "&&", "||", "|", "&"];

/// Characters after which a new command starts inside a word: `a;b`,
/// `$(b`, `` `b ``, `(b`, `a|b`.
const COMMAND_STARTS: [char; 5] = [';', '|', '&', '(', '`'];

/// Passwords that stand in for "none", used when the secret is the user:
/// `https://TOKEN:x-oauth-basic@host`.
const PLACEHOLDER_PASSWORDS: &[&str] = &["", "x", "x-oauth-basic"];

/// A program that takes a secret under an option whose name says nothing.
struct Program {
    names: &'static [&'static str],
    /// The option counts only after this argument (a subcommand).
    after: Option<&'static str>,
    option: &'static str,
    /// The secret may be the argument after the option.
    separate: bool,
    /// The secret may be glued to the option.
    glued: bool,
    /// Set for a program that runs another: its own options end at the
    /// first argument that is not one, and what follows is the other
    /// program's command line. Lists its options that take a value.
    wraps: Option<&'static [&'static str]>,
}

const PROGRAMS: &[Program] = &[
    Program {
        names: &["sshpass"],
        after: None,
        option: "-p",
        separate: true,
        glued: true,
        wraps: Some(&["-f", "-d", "-P"]),
    },
    Program {
        names: &["docker", "podman", "nerdctl"],
        after: Some("login"),
        option: "-p",
        separate: true,
        glued: true,
        wraps: None,
    },
    Program {
        names: &["redis-cli", "valkey-cli"],
        after: None,
        option: "-a",
        separate: true,
        glued: false,
        wraps: None,
    },
    // `-p` on its own asks for the password; what follows is not it.
    Program {
        names: &[
            "mysql",
            "mysqldump",
            "mysqladmin",
            "mariadb",
            "mariadb-dump",
            "mariadb-admin",
        ],
        after: None,
        option: "-p",
        separate: false,
        glued: true,
        wraps: None,
    },
];

/// Masks secret-looking values in place, by the rules here and `rules`.
/// The number and order of arguments never change. The time taken is
/// linear in the length of the arguments, for each of `rules`.
pub fn redact(args: &mut [String], rules: &Rules) {
    let redacted = redact_sequence(args.iter().map(String::as_str), false, rules);
    for (arg, redacted) in args.iter_mut().zip(redacted) {
        *arg = rules.mask_starts(redacted);
    }
}

/// What the previous item said about the one that follows it.
#[derive(Clone, Copy, PartialEq)]
enum Next {
    Ordinary,
    /// The value of an option with a secret name.
    Secret,
    /// The value of an option that takes `user:password`.
    UserPassword,
}

/// Where a masked value that spans several words ends.
#[derive(Clone, Copy, PartialEq)]
enum Until {
    /// At the word that closes this quote.
    Quote(char),
    /// After the next word, and so on while a word ends in a backslash
    /// (an escaped space).
    Escaped,
    /// At the end of the text.
    End,
}

/// Redacts a list of arguments, or (`words`) the whitespace-separated words
/// of a command line that was passed as a single argument. One output per
/// input, except that words swallowed by a masked value come out empty.
fn redact_sequence<'a>(
    items: impl Iterator<Item = &'a str>,
    words: bool,
    rules: &Rules,
) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut next = Next::Ordinary;
    let mut swallowing: Option<Until> = None;
    // The known program whose options are being read, and whether its
    // subcommand, if it needs one, has been seen.
    let mut program: Option<(&Program, bool)> = None;
    // Whether this item is the value of one of that program's own options.
    let mut option_value = false;
    // Whether a command starts here: at the beginning, and after a
    // separator such as `&&`.
    let mut command_start = true;
    // Whether the previous argument was a shell's `-c`, which makes this
    // one a command line rather than a value.
    let mut after_dash_c = false;
    // The program that the user's own rules are for, by its name, and
    // whether all that follows it is to be masked.
    let mut own: Option<&str> = None;
    let mut hiding = false;
    for item in items {
        // A quoted name and value can contain spaces, so this has to see
        // the argument whole. The words of a command line already were.
        let unquoted;
        let item = if words {
            item
        } else {
            unquoted = mask_quoted_pairs(item, rules);
            unquoted.as_ref()
        };
        if let Some(until) = swallowing {
            // Still inside a value that has already been replaced by a mask.
            match until {
                Until::Quote(quote) => {
                    if quote_after(item, Some(quote)) != Some(quote) {
                        swallowing = None;
                        if let Some(masked) = out.iter_mut().rev().find(|word| !word.is_empty()) {
                            masked.push(quote);
                        }
                    }
                }
                Until::Escaped => {
                    if !ends_escaped(item) {
                        swallowing = None;
                    }
                }
                Until::End => {}
            }
            out.push(String::new());
            continue;
        }
        if words && (item.is_empty() || item == "\\") {
            // A run of whitespace or a line continuation. Whatever is
            // expected next is still expected.
            out.push(item.to_owned());
            continue;
        }
        if hiding {
            out.push(MASK.to_owned());
            swallowing = words.then_some(Until::End);
            continue;
        }
        let starts_command = std::mem::replace(&mut command_start, false);
        let is_command_line = std::mem::replace(&mut after_dash_c, is_dash_c(item));
        // Set when this item turns out to be an option's plain value, which
        // is not the place to look for a program's name.
        let mut plain_value = false;
        match std::mem::replace(&mut next, Next::Ordinary) {
            Next::Secret if !is_option(item) => {
                if words {
                    swallowing = continues(item);
                }
                out.push(MASK.to_owned());
                continue;
            }
            Next::UserPassword => {
                if let Some(masked) = mask_user_password(item) {
                    if words {
                        swallowing = continues(item);
                    }
                    out.push(masked);
                    continue;
                }
                plain_value = !item.starts_with('-');
            }
            _ => {}
        }
        if words && COMMAND_SEPARATORS.contains(&item) {
            program = None;
            own = None;
            command_start = true;
            out.push(item.to_owned());
            continue;
        }

        // The part of the word where a command could start: all of it, or
        // what follows the last `;`, `|`, `&`, `(` or backtick inside it.
        let (candidate, fresh) = match item.rfind(COMMAND_STARTS) {
            Some(at) if words => (&item[at + 1..], true),
            _ => (item, false),
        };
        if fresh {
            program = None;
            own = None;
            // `cd /srv;` ends a command; the next word starts one.
            command_start = candidate.is_empty();
        }
        let candidate = candidate.trim_matches(['"', '\'', '$', ')']);
        if !plain_value {
            // By its name wherever it is, also behind a path.
            let named = candidate.rsplit('/').next().unwrap_or_default();
            if let Some(known) = rules.program(named) {
                own = Some(known);
                hiding = rules.hides(known);
            } else if let Some(option) = own.and_then(|own| rules.option(own, item)) {
                if item.len() == option.len() {
                    next = Next::Secret;
                    out.push(item.to_owned());
                } else {
                    if words {
                        swallowing = continues(&item[option.len()..]);
                    }
                    out.push(format!("{option}{MASK}"));
                }
                continue;
            }
        }
        // A bare name is taken for the program wherever it appears, so that
        // `docker exec db mysql -pSECRET` is caught. A path is taken for
        // one only where a command starts; elsewhere it is more likely a
        // file or directory of that name (`find /var/lib/mysql -print`).
        let name = match candidate.rsplit_once('/') {
            Some((_, name)) => (starts_command || fresh).then_some(name),
            None => Some(candidate),
        };
        let named = name
            .filter(|_| !plain_value)
            .and_then(|name| PROGRAMS.iter().find(|known| known.names.contains(&name)));
        if let Some(known) = named {
            program = Some((known, known.after.is_none()));
            option_value = false;
        } else if let Some((known, armed)) = program {
            if !armed {
                if known.after == Some(item) {
                    program = Some((known, true));
                }
            } else if known.separate && item == known.option {
                next = Next::Secret;
                program = None;
                out.push(item.to_owned());
                continue;
            } else if known.glued
                && item.len() > known.option.len()
                && item.starts_with(known.option)
            {
                program = None;
                if words {
                    swallowing = continues(&item[known.option.len()..]);
                }
                out.push(format!("{}{MASK}", known.option));
                continue;
            } else if let Some(value_options) = known.wraps {
                let is_value = std::mem::replace(&mut option_value, value_options.contains(&item));
                if !is_value && !item.starts_with('-') {
                    // The wrapped command starts here.
                    program = None;
                }
            }
        }

        if !words && item.contains(char::is_whitespace) {
            if let Some(masked) = mask_whole_value(item, is_command_line, rules) {
                out.push(masked);
                continue;
            }
            // Pair data, as given to `curl -d` or as a connection string:
            // a value runs to the next pair, spaces included. Taken for
            // that if it starts with a pair, or has nothing in it that
            // looks like an option of a command.
            let mut text = item.to_owned();
            let pair_data = pair_name(item).is_some()
                || !item.split_whitespace().any(|word| word.starts_with('-'));
            if !is_command_line && pair_data {
                mask_pairs(&mut text, rules);
            }
            // A whole command line in one argument, as given to `sh -c`.
            out.push(redact_command_line(&text, rules));
            continue;
        }
        let (text, more) = redact_word(item, &mut next, MAX_NESTING, rules);
        if words {
            swallowing = more;
        }
        out.push(text);
    }
    out
}

/// Whether an argument is the option that makes the next one a command
/// line: `-c`, or a group of short options ending in it (`-lc`).
fn is_dash_c(item: &str) -> bool {
    item.len() >= 2
        && item.ends_with('c')
        && item.starts_with('-')
        && item[1..].bytes().all(|byte| byte.is_ascii_lowercase())
}

/// Redacts the words of a command line, keeping the whitespace between
/// them. Words that a masked value swallowed go, with the whitespace in
/// front of them.
fn redact_command_line(line: &str, rules: &Rules) -> String {
    let words: Vec<&str> = line.split(char::is_whitespace).collect();
    let mut spaces = line.chars().filter(|c| c.is_whitespace());
    let redacted = redact_sequence(words.iter().copied(), true, rules);
    let mut text = String::with_capacity(line.len());
    for (index, (word, original)) in redacted.iter().zip(&words).enumerate() {
        let space = if index > 0 { spaces.next() } else { None };
        let swallowed = word.is_empty() && !original.is_empty();
        if !swallowed {
            text.extend(space);
            text.push_str(word);
        }
    }
    text
}

/// An argument with whitespace in it that is, as a whole, one secret
/// assignment or header, perhaps behind other options' names:
/// `--password=correct horse`, `Cookie:a=b; c=d`,
/// `--header=Authorization:Bearer x`,
/// `http.https://host/.extraheader=Authorization: Basic x`. Its value runs
/// to the end of the argument, whatever it contains.
///
/// `command_line`: the argument is a shell command line, where a leading
/// `NAME=value` is followed by the command it applies to, not by more of
/// the value.
fn mask_whole_value(item: &str, command_line: bool, rules: &Rules) -> Option<String> {
    let mut start = 0;
    for _ in 0..=MAX_NESTING {
        let rest = &item[start..];
        let at = rest.find(['=', ':'])?;
        let (name, value) = (&rest[..at], &rest[at + 1..]);
        let assignment = rest[at..].starts_with('=');
        let before = &item[..start];
        if is_name(name) && is_secret_name(name, rules) {
            if value.trim().is_empty() || (command_line && assignment && start == 0) {
                return None;
            }
            let separator = if assignment { "=" } else { ": " };
            return Some(format!("{before}{name}{separator}{MASK}"));
        }
        if is_name(name) && assignment && USER_OPTIONS.contains(&name) {
            return mask_user_password(value).map(|masked| format!("{before}{name}={masked}"));
        }
        // Not a secret's name. If it is one word, whatever it is, a secret
        // may be named after its `=`.
        let skip = rest.find('=')?;
        if rest[..skip].contains(char::is_whitespace) {
            return None;
        }
        start += skip + 1;
    }
    None
}

/// Redacts one word. Sets `next` when the word is an option whose value
/// follows, and returns how far a masked value continues past this word
/// (only meaningful between the words of one command line).
fn redact_word(
    word: &str,
    next: &mut Next,
    nesting: usize,
    rules: &Rules,
) -> (String, Option<Until>) {
    let Some(quote) = leading_quote(word) else {
        return redact_bare(word, next, nesting, rules);
    };
    // Quoted, as inside a command line: "DB_PASSWORD=x", 'user:password'.
    let body = &word[quote.len_utf8()..];
    let closed = quote_after(word, None).is_none();
    let inner = match body.strip_suffix(quote) {
        Some(inner) if closed => inner,
        _ => body,
    };
    let (text, more) = redact_bare(inner, next, nesting, rules);
    if closed && inner.len() < body.len() {
        return (format!("{quote}{text}{quote}"), None);
    }
    // The quoted text goes on in the words that follow. If a mask is what
    // this word now ends with, they are the rest of the same value.
    let more = if !closed && text != inner && text.ends_with(MASK) {
        Some(Until::Quote(quote))
    } else {
        more.filter(|until| !matches!(until, Until::End))
    };
    (format!("{quote}{text}"), more)
}

/// Redacts a word that does not start with a quote.
fn redact_bare(
    word: &str,
    next: &mut Next,
    nesting: usize,
    rules: &Rules,
) -> (String, Option<Until>) {
    // The whole word is a secret's value: nothing in it is looked at, so
    // that no part of it survives.
    if let Some((name, value)) = word.split_once('=')
        && is_name(name)
        && is_secret_name(name, rules)
    {
        if value.is_empty() {
            return (word.to_owned(), None);
        }
        return (format!("{name}={MASK}"), continues(value));
    }

    let mut text = word.to_owned();
    mask_url_userinfo(&mut text);
    // If the last pair was masked, its value may go on in the next word.
    let tail = mask_pairs(&mut text, rules);

    if let Some((name, value)) = text.split_once('=')
        && is_name(name)
    {
        if USER_OPTIONS.contains(&name)
            && let Some(masked) = mask_user_password(value)
        {
            return (format!("{name}={masked}"), continues(value));
        }
        if nesting > 0 {
            // The value may itself name a secret: --env=DB_PASSWORD=x,
            // --header=Authorization: x.
            let (value, more) = redact_word(value, &mut Next::Ordinary, nesting - 1, rules);
            return (format!("{name}={value}"), more.or(tail));
        }
        return (text, tail);
    }

    if let Some((name, value)) = text.split_once(':')
        && is_name(name)
        && is_secret_name(name, rules)
    {
        // A header. With nothing after the colon, its value is the words
        // that follow, to the end of the text.
        let more = if value.trim().is_empty() {
            Some(Until::End)
        } else {
            continues(value)
        };
        return (format!("{name}: {MASK}"), more);
    }

    if text.starts_with('-') {
        // `--password-stdin` says where the secret comes from and takes no
        // value.
        if is_secret_name(&text, rules) && !text.ends_with("-stdin") {
            *next = Next::Secret;
        } else if USER_OPTIONS.contains(&text.as_str()) {
            *next = Next::UserPassword;
        }
    }
    (text, tail)
}

/// Whether a secret option's "value" is really the next option: `--name`,
/// or a dash and one letter. Anything else after a secret option is taken
/// as its value, including a value that starts with a dash.
fn is_option(item: &str) -> bool {
    let bytes = item.as_bytes();
    item.starts_with("--")
        || (bytes.len() == 2 && bytes[0] == b'-' && bytes[1].is_ascii_alphabetic())
}

/// The quote character `text` starts with.
fn leading_quote(text: &str) -> Option<char> {
    text.chars().next().filter(|c| matches!(c, '\'' | '"'))
}

/// The quote that is open at the end of `text`, given the one open at its
/// start. As in a shell: a backslash takes the next character literally,
/// except inside single quotes.
fn quote_after(text: &str, mut open: Option<char>) -> Option<char> {
    let mut escaped = false;
    for c in text.chars() {
        if escaped {
            escaped = false;
            continue;
        }
        match (open, c) {
            (Some('\''), '\'') => open = None,
            (Some('\''), _) => {}
            (_, '\\') => escaped = true,
            (Some(quote), c) if c == quote => open = None,
            (None, '\'' | '"') => open = Some(c),
            _ => {}
        }
    }
    open
}

/// Whether `text` ends in a backslash that escapes what follows it (the
/// whitespace that would otherwise end the word).
fn ends_escaped(text: &str) -> bool {
    text.bytes().rev().take_while(|byte| *byte == b'\\').count() % 2 == 1
}

/// How far a value that starts with `text` goes on past this word.
fn continues(text: &str) -> Option<Until> {
    match quote_after(text, None) {
        Some(quote) => Some(Until::Quote(quote)),
        None => ends_escaped(text).then_some(Until::Escaped),
    }
}

/// Whether `text` looks like an option, variable or header name. Anything
/// else in front of a separator may itself be part of a secret, and must not
/// be echoed back as a "name".
pub(crate) fn is_name(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(is_name_byte)
}

fn is_name_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.')
}

fn is_secret_name(name: &str, rules: &Rules) -> bool {
    let words = secret_words(name);
    // What the user says of a name comes before what is guessed.
    if let Some(secret) = rules.name(&words) {
        return secret;
    }
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    words
        .iter()
        .any(|word| SECRET_WORDS.iter().any(|secret| word.ends_with(secret)))
        || words.last().is_some_and(|last| {
            // A public key is the one kind that is not a secret.
            let public_key = *last == "key"
                && words
                    .iter()
                    .rev()
                    .nth(1)
                    .is_some_and(|before| *before == "public");
            (SECRET_LAST_WORDS.contains(last) && !public_key)
                || (SECRET_LAST_ENDINGS.iter().any(|end| last.ends_with(end))
                    && !NOT_SECRET_WORDS.contains(last))
        })
}

/// The words of a name that say whether it is a secret's: without the
/// digits they end in, as `password2` is as secret as `password`.
pub(crate) fn secret_words(name: &str) -> Vec<String> {
    let mut words = words(name);
    for word in &mut words {
        let kept = word.trim_end_matches(|c: char| c.is_ascii_digit()).len();
        word.truncate(kept);
    }
    words.retain(|word| !word.is_empty());
    words
}

/// The lowercase words of a name, split at anything that is not a letter or
/// digit and at camelCase boundaries.
fn words(name: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut after_lower = false;
    for c in name.chars() {
        let boundary = !c.is_ascii_alphanumeric() || (c.is_ascii_uppercase() && after_lower);
        if boundary && !word.is_empty() {
            words.push(std::mem::take(&mut word));
        }
        if c.is_ascii_alphanumeric() {
            word.push(c.to_ascii_lowercase());
        }
        after_lower = c.is_ascii_lowercase() || c.is_ascii_digit();
    }
    if !word.is_empty() {
        words.push(word);
    }
    words
}

/// `user:password` as given to `curl -u`: everything after the first colon
/// is the password. The user may be an e-mail address or `DOMAIN\name`, or
/// empty, and the whole may be quoted. When the password is empty or a
/// placeholder, the user is the secret (a token). Two numbers are a user
/// and group id, as given to `docker run -u`, and a `//` after the colon
/// makes it a URL.
fn mask_user_password(arg: &str) -> Option<String> {
    let quote = leading_quote(arg);
    let closed = quote.filter(|quote| arg.len() > 1 && arg.ends_with(*quote));
    let (user, password) = arg.split_once(':')?;
    let password = match closed {
        Some(quote) => password.strip_suffix(quote)?,
        None => password,
    };
    let open = &user[..quote.map_or(0, char::len_utf8)];
    let name = &user[open.len()..];
    let number = |text: &str| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
    if (name.is_empty() && password.is_empty())
        || password.starts_with("//")
        || (number(name) && number(password))
    {
        return None;
    }
    let close = closed.map(String::from).unwrap_or_default();
    Some(
        if !name.is_empty() && PLACEHOLDER_PASSWORDS.contains(&password) {
            format!("{open}{MASK}:{password}{close}")
        } else {
            format!("{user}:{MASK}{close}")
        },
    )
}

/// `"name": "value"` where the name is secret, as in JSON given to
/// `curl -d`. The quotes may be single, or escaped (`\"`); the value may
/// also be a number, a bare word, or a list of those.
fn mask_quoted_pairs<'a>(text: &'a str, rules: &Rules) -> Cow<'a, str> {
    if !text.contains(['"', '\'']) {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(['"', '\'']) {
        // An escaped double quote is a kind of its own: it is closed by
        // another escaped one.
        let (at, quote) = if rest[at..].starts_with('"') && rest[..at].ends_with('\\') {
            (at - 1, "\\\"")
        } else {
            (at, &rest[at..at + 1])
        };
        let name_start = at + quote.len();
        // Look no further for the end of the name than a name can be long.
        // Name characters and quotes are ASCII, so searching bytes is safe.
        let bytes = rest.as_bytes();
        let limit = bytes.len().min(name_start + MAX_QUOTED_NAME + quote.len());
        let name_end = bytes[name_start..limit]
            .windows(quote.len())
            .position(|window| window == quote.as_bytes())
            .map(|len| name_start + len)
            .filter(|end| is_name(&rest[name_start..*end]));
        let Some(name_end) = name_end else {
            // Not the start of a quoted name. Look again after this quote.
            out.push_str(&rest[..name_start]);
            rest = &rest[name_start..];
            continue;
        };
        let after_name = name_end + quote.len();
        let value = rest[after_name..]
            .trim_start()
            .strip_prefix(':')
            .map(str::trim_start)
            .filter(|_| is_secret_name(&rest[name_start..name_end], rules));
        let Some(value) = value else {
            out.push_str(&rest[..after_name]);
            rest = &rest[after_name..];
            continue;
        };
        out.push_str(&rest[..rest.len() - value.len()]);
        rest = value;
        if value.is_empty() || value.starts_with('{') {
            // Nothing to mask, or names of its own inside.
            continue;
        }
        if let Some(list) = value.strip_prefix('[') {
            if list.trim_start().starts_with(['{', '[']) {
                // A list of objects: names of their own inside.
                continue;
            }
            // A list of secrets, masked as one. If it never closes, the
            // list is everything that is left.
            out.push('[');
            out.push_str(MASK);
            rest = list.find(']').map_or("", |end| &list[end..]);
            continue;
        }
        let opening = ["\\\"", "\"", "'"]
            .into_iter()
            .find(|quote| value.starts_with(quote));
        match opening {
            Some(quote) => {
                let inside = &value[quote.len()..];
                let end = closing_quote(inside, quote);
                out.push_str(quote);
                // An empty string is left to say that it is empty.
                if end != Some(0) {
                    out.push_str(MASK);
                }
                // Never closed: the value is everything that is left.
                rest = end.map_or("", |end| &inside[end..]);
            }
            None => {
                out.push_str(MASK);
                let end = value
                    .find(|c: char| c.is_whitespace() || matches!(c, ',' | '}' | ']'))
                    .unwrap_or(value.len());
                rest = &value[end..];
            }
        }
    }
    out.push_str(rest);
    Cow::Owned(out)
}

/// Where the quote that closes a string is, given the text after the one
/// that opened it.
fn closing_quote(inside: &str, quote: &str) -> Option<usize> {
    if quote != "\"" {
        return inside.find(quote);
    }
    // In a plain double-quoted string, a backslash escapes what follows.
    let mut escaped = false;
    inside.char_indices().find_map(|(at, c)| {
        let closes = c == '"' && !escaped;
        escaped = c == '\\' && !escaped;
        closes.then_some(at)
    })
}

/// The name of the `name=value` pair that `text` starts with. Form field
/// names may carry brackets, plain or percent-encoded: `user[password]`.
fn pair_name(text: &str) -> Option<&str> {
    let is_pair_name_byte = |byte: u8| is_name_byte(byte) || matches!(byte, b'[' | b']' | b'%');
    let end = text.bytes().position(|byte| !is_pair_name_byte(byte))?;
    (end > 0 && text.as_bytes()[end] == b'=').then(|| &text[..end])
}

/// `name=value` pairs where a name is secret, as in form data, a URL query
/// string or fragment, or a connection string: `user=bob&password=x`,
/// `?token=x`, `Server=db;Pwd=x`, `a=1,auth.password=x`.
///
/// A pair starts at the beginning of the text and after a separator that
/// another `name=` follows; a separator followed by anything else is part
/// of the value before it.
///
/// Returns how far the value of the last pair goes on past the text, if
/// that pair was masked.
fn mask_pairs(text: &mut String, rules: &Rules) -> Option<Until> {
    const SEPARATORS: [char; 5] = ['&', ',', ';', '?', '#'];
    if !text.contains('=') || !text.contains(SEPARATORS) {
        return None;
    }
    let mut starts = vec![0];
    starts.extend(
        text.match_indices(SEPARATORS)
            .map(|(at, _)| at + 1)
            .filter(|start| pair_name(&text[*start..]).is_some()),
    );
    let mut out = String::with_capacity(text.len());
    let mut changed = false;
    let mut tail = None;
    for (index, start) in starts.iter().enumerate() {
        // The separator before the next pair is not part of this one.
        let end = starts.get(index + 1).map_or(text.len(), |next| next - 1);
        let piece = &text[*start..end];
        match pair_name(piece) {
            Some(name) if is_secret_name(name, rules) && piece.len() > name.len() + 1 => {
                changed = true;
                out.push_str(name);
                out.push('=');
                out.push_str(MASK);
                if end == text.len() {
                    tail = continues(&piece[name.len() + 1..]);
                }
            }
            _ => out.push_str(piece),
        }
        out.push_str(&text[end..(end + 1).min(text.len())]);
    }
    if changed {
        *text = out;
    }
    tail
}

/// The user part of every `scheme://user:password@host` or
/// `scheme://token@host` in the text. A password is masked and the user
/// kept, unless the password is empty or a placeholder, which makes the
/// user the secret. A user part without a colon may be a token, so it is
/// masked whole.
fn mask_url_userinfo(text: &mut String) {
    if !text.contains("://") {
        return;
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text.as_str();
    let mut changed = false;
    while let Some(found) = rest.find("://") {
        let (before, after) = rest.split_at(found + 3);
        out.push_str(before);
        rest = after;
        let end = rest.find(|c: char| c.is_whitespace() || matches!(c, '/' | '?' | '#'));
        let authority = &rest[..end.unwrap_or(rest.len())];
        let secret = match authority.rfind('@') {
            Some(at) => match authority[..at].split_once(':') {
                Some((_, password)) if PLACEHOLDER_PASSWORDS.contains(&password) => Some(0..at),
                Some((user, _)) => Some(user.len() + 1..at),
                None => Some(0..at),
            },
            None => unescaped_password(rest, authority),
        };
        if let Some(secret) = secret {
            changed = true;
            out.push_str(&rest[..secret.start]);
            out.push_str(MASK);
            rest = &rest[secret.end..];
        }
    }
    if changed {
        out.push_str(rest);
        *text = out;
    }
}

/// A password that contains `/`, `?` or `#` without escaping them, which
/// cuts the authority short: `scheme://user:pa/ss@host`. Taken to be one
/// when what follows the colon is not a port and an `@` comes later.
fn unescaped_password(rest: &str, authority: &str) -> Option<std::ops::Range<usize>> {
    let colon = authority.find(':')?;
    let port = &authority[colon + 1..];
    if authority.starts_with('[') || port.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    // This URL ends where another one starts, or at whitespace.
    let url = &rest[..rest.find("://").unwrap_or(rest.len())];
    let url = &url[..url.find(char::is_whitespace).unwrap_or(url.len())];
    let at = url.rfind('@')?;
    Some(colon + 1..at)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn redacted(args: &[&str]) -> Vec<String> {
        let mut args: Vec<String> = args.iter().map(|arg| arg.to_string()).collect();
        redact(&mut args, &Rules::default());
        args
    }

    /// Redacts a single argument.
    fn one(arg: &str) -> String {
        redacted(&[arg]).remove(0)
    }

    #[test]
    fn masks_values_assigned_to_secret_names() {
        assert_eq!(
            redacted(&["app", "--password=hunter2", "--api-key=abc", "DB_TOKEN=xyz"]),
            ["app", "--password=***", "--api-key=***", "DB_TOKEN=***"]
        );
    }

    #[test]
    fn masks_the_argument_after_a_secret_option() {
        assert_eq!(
            redacted(&["app", "--token", "abc", "--user-name", "alice", "-pw", "x"]),
            [
                "app",
                "--token",
                "***",
                "--user-name",
                "alice",
                "-pw",
                "***"
            ]
        );
    }

    #[test]
    fn a_following_option_is_not_mistaken_for_a_value() {
        assert_eq!(
            redacted(&["app", "--password", "--verbose", "file"]),
            ["app", "--password", "--verbose", "file"]
        );
        assert_eq!(
            redacted(&["app", "--password", "-v", "file"]),
            ["app", "--password", "-v", "file"]
        );
    }

    #[test]
    fn a_value_may_start_with_a_dash() {
        assert_eq!(
            redacted(&["app", "--password", "-hunter2", "--token", "-1", "x"]),
            ["app", "--password", "***", "--token", "***", "x"]
        );
    }

    #[test]
    fn recognises_secret_names_by_their_words() {
        for name in [
            "--password",
            "PGPASSWORD",
            "MYSQL_PWD",
            "--db-pass",
            "db.password",
            "accessToken",
            "API_KEY",
            "apiKey",
            "client_secret",
            "X-Amz-Signature",
            "GITHUB_TOKEN",
            "--auth",
            "aws_secret_access_key",
            "oauth2Token",
            "--dbpass",
            "DBPWD",
            "GH_PAT",
            "--pat",
            "--password2",
            "--token1",
            "pass1",
            "API_KEY_2",
            "passwords",
        ] {
            assert_eq!(
                one(&format!("{name}=value")),
                format!("{name}=***"),
                "{name}"
            );
        }
        for name in [
            "--max-tokens",
            "--tokenizer",
            "--cookies-from-browser",
            "--key-file",
            "--keyboard-layout",
            "--author",
            "--pass-through",
            "--auth-url",
            "--secrets-dir",
            "--signal",
            "monkey_count",
            "--bypass",
            "--compass",
            "--trial-public-key",
            "publicKey",
            "--pattern",
            "--path",
        ] {
            assert_eq!(
                one(&format!("{name}=value")),
                format!("{name}=value"),
                "{name}"
            );
        }
    }

    #[test]
    fn only_a_bare_option_makes_the_next_argument_its_value() {
        // The word "token" is in a value here, not in the option's name.
        assert_eq!(
            redacted(&["app", "--log=/var/log/token-service.log", "input.txt"]),
            ["app", "--log=/var/log/token-service.log", "input.txt"]
        );
        assert_eq!(
            redacted(&["app", "--max-tokens", "4096", "--tokenizer", "bert"]),
            ["app", "--max-tokens", "4096", "--tokenizer", "bert"]
        );
    }

    #[test]
    fn masks_secrets_named_inside_another_options_value() {
        assert_eq!(
            redacted(&[
                "docker",
                "run",
                "--env=POSTGRES_PASSWORD=hunter2",
                "postgres:16"
            ]),
            [
                "docker",
                "run",
                "--env=POSTGRES_PASSWORD=***",
                "postgres:16"
            ]
        );
        assert_eq!(one("--set=db.password=hunter2"), "--set=db.password=***");
        assert_eq!(one("-e=A=B=C=TOKEN=x"), "-e=A=B=C=TOKEN=***");
    }

    #[test]
    fn masks_secret_headers() {
        assert_eq!(
            redacted(&[
                "curl",
                "-H",
                "Authorization: Bearer abc.def",
                "-H",
                "Accept: */*"
            ]),
            ["curl", "-H", "Authorization: ***", "-H", "Accept: */*"]
        );
        assert_eq!(one("X-Api-Key:abc"), "X-Api-Key: ***");
        assert_eq!(
            redacted(&[
                "wget",
                "--header=Authorization: Bearer abc.def",
                "https://example.com/x"
            ]),
            [
                "wget",
                "--header=Authorization: ***",
                "https://example.com/x"
            ]
        );
    }

    #[test]
    fn masks_secrets_in_a_command_line_passed_as_one_argument() {
        assert_eq!(
            redacted(&["sh", "-c", "mysql --password=hunter2 -h db  --batch"]),
            ["sh", "-c", "mysql --password=*** -h db  --batch"]
        );
        assert_eq!(
            redacted(&["sh", "-c", "mysql --password hunter2 -h db"]),
            ["sh", "-c", "mysql --password *** -h db"]
        );
        assert_eq!(
            one("curl -H 'Authorization: Bearer abc.def' https://example.com/x"),
            "curl -H 'Authorization: ***' https://example.com/x"
        );
        assert_eq!(
            one("app --password='correct horse battery' --verbose"),
            "app --password=***' --verbose"
        );
        assert_eq!(
            one("app --token \"two words\" next"),
            "app --token ***\" next"
        );
        assert_eq!(
            one("env DB_PASSWORD=x psql postgres://bob:pw@db/app"),
            "env DB_PASSWORD=*** psql postgres://bob:***@db/app"
        );
        // A connection string is a command line of assignments.
        assert_eq!(
            redacted(&["psql", "host=db user=bob password=hunter2"]),
            ["psql", "host=db user=bob password=***"]
        );
        // Extra spaces do not push the value out from under its option.
        assert_eq!(
            one("mysql --password  hunter2  -h db"),
            "mysql --password  ***  -h db"
        );
    }

    #[test]
    fn a_secret_argument_is_masked_to_its_end_whatever_it_contains() {
        assert_eq!(
            redacted(&["app", "--password=correct horse battery"]),
            ["app", "--password=***"]
        );
        assert_eq!(
            redacted(&["env", "DB_PASSWORD=my pass", "-Dpassword=a b"]),
            ["env", "DB_PASSWORD=***", "-Dpassword=***"]
        );
        assert_eq!(
            redacted(&["curl", "-H", "Authorization:Bearer abc.def"]),
            ["curl", "-H", "Authorization: ***"]
        );
        assert_eq!(
            redacted(&["curl", "-H", "Cookie:a=b; session=secret"]),
            ["curl", "-H", "Cookie: ***"]
        );
        // Behind another option's name, too.
        assert_eq!(
            one("--header=Authorization:Bearer abc.def"),
            "--header=Authorization: ***"
        );
        assert_eq!(one("--env=DB_PASSWORD=two words"), "--env=DB_PASSWORD=***");
        assert_eq!(one("--user=bob:two words"), "--user=bob:***");
        // Behind a name that is not a plain option name.
        assert_eq!(
            redacted(&[
                "git",
                "-c",
                "http.https://example.com/.extraheader=AUTHORIZATION: basic abc"
            ]),
            [
                "git",
                "-c",
                "http.https://example.com/.extraheader=AUTHORIZATION: ***"
            ]
        );
    }

    #[test]
    fn after_a_shells_dash_c_a_leading_assignment_is_followed_by_its_command() {
        assert_eq!(
            redacted(&["sh", "-c", "PGPASSWORD=hunter2 pg_dump -h db app"]),
            ["sh", "-c", "PGPASSWORD=*** pg_dump -h db app"]
        );
        assert_eq!(
            redacted(&["bash", "-lc", "GITHUB_TOKEN=abc gh pr list"]),
            ["bash", "-lc", "GITHUB_TOKEN=*** gh pr list"]
        );
        // Anywhere else it is a value, and runs to the end.
        assert_eq!(
            redacted(&["env", "PGPASSWORD=two words", "pg_dump"]),
            ["env", "PGPASSWORD=***", "pg_dump"]
        );
    }

    #[test]
    fn a_value_ends_where_a_shell_would_end_it() {
        // A quote that opens inside the value.
        assert_eq!(
            one("curl -u bob:'two words' https://example.com/x"),
            "curl -u bob:***' https://example.com/x"
        );
        assert_eq!(
            one("app --password='correct,horse battery' --verbose"),
            "app --password=***' --verbose"
        );
        assert_eq!(
            one("app --password=\"hunter2, the second\" next"),
            "app --password=***\" next"
        );
        assert_eq!(
            one("export API_KEY='a&b c' next"),
            "export API_KEY=***' next"
        );
        assert_eq!(
            one("curl -d user=bob&password='two words' https://example.com/x"),
            "curl -d user=bob&password=***' https://example.com/x"
        );
        // An escaped quote does not close it.
        assert_eq!(
            one("app --password \"a\\\" b c\" next"),
            "app --password ***\" next"
        );
        assert_eq!(
            one("app --token \"a\\\" b\" next"),
            "app --token ***\" next"
        );
        // An escaped space does not end it.
        assert_eq!(
            one("app --password=two\\ words\\ more next"),
            "app --password=*** next"
        );
        assert_eq!(
            one("app --password two\\ words next"),
            "app --password *** next"
        );
        assert_eq!(
            one("curl -H Authorization:\\ Bearer\\ abc https://example.com/x"),
            "curl -H Authorization: *** https://example.com/x"
        );
    }

    #[test]
    fn pair_data_with_spaces_is_masked_to_the_next_pair() {
        assert_eq!(
            redacted(&["curl", "-d", "user=bob&password=correct horse"]),
            ["curl", "-d", "user=bob&password=***"]
        );
        assert_eq!(
            one("Server=db;Uid=sa;Pwd=my pass;Encrypt=yes"),
            "Server=db;Uid=sa;Pwd=***;Encrypt=yes"
        );
        // Other names in it may have spaces of their own.
        assert_eq!(
            one("Data Source=db;User Id=sa;Password=S3 S3CRET;Encrypt=yes"),
            "Data Source=db;User Id=sa;Password=***;Encrypt=yes"
        );
        // Bracketed field names, plain or percent-encoded.
        assert_eq!(
            one("user[email]=a@b.example&user[password]=hunter2&x=1"),
            "user[email]=a@b.example&user[password]=***&x=1"
        );
        assert_eq!(
            one("user%5Bpassword%5D=hunter2&x=1"),
            "user%5Bpassword%5D=***&x=1"
        );
    }

    #[test]
    fn words_of_a_command_line_are_separated_by_any_whitespace() {
        assert_eq!(
            redacted(&["sh", "-c", "cd /app\nDB_PASSWORD=hunter2 ./run"]),
            ["sh", "-c", "cd /app\nDB_PASSWORD=*** ./run"]
        );
        assert_eq!(
            one("curl \\\n\t--password=hunter2 \\\n\thttps://example.com/x"),
            "curl \\\n\t--password=*** \\\n\thttps://example.com/x"
        );
        assert_eq!(
            one("mysql --password\thunter2 -h db"),
            "mysql --password\t*** -h db"
        );
        assert_eq!(one("app --token\nabc"), "app --token\n***");
        // A line continuation between an option and its value.
        assert_eq!(
            one("curl --password \\\n  hunter2 https://example.com/x"),
            "curl --password \\\n  *** https://example.com/x"
        );
    }

    #[test]
    fn quoted_words_inside_a_command_line_are_understood() {
        assert_eq!(
            redacted(&["sh", "-c", "docker run -e \"DB_PASSWORD=hunter2\" img"]),
            ["sh", "-c", "docker run -e \"DB_PASSWORD=***\" img"]
        );
        assert_eq!(
            one("docker run -e \"DB_PASSWORD=two words\" img"),
            "docker run -e \"DB_PASSWORD=***\" img"
        );
        assert_eq!(
            one("curl -u 'bob:hunter2' https://example.com/x"),
            "curl -u 'bob:***' https://example.com/x"
        );
        assert_eq!(
            one("curl -u 'bob:two words' https://example.com/x"),
            "curl -u 'bob:***' https://example.com/x"
        );
        assert_eq!(
            one("run '--env=DB_PASSWORD=two words' next"),
            "run '--env=DB_PASSWORD=***' next"
        );
        assert_eq!(
            one("psql 'postgres://bob:pw@db/app' -c 'select 1'"),
            "psql 'postgres://bob:***@db/app' -c 'select 1'"
        );
        // A quoted sentence that merely contains a URL keeps its other words.
        assert_eq!(
            one("git commit -m 'see https://u:p@h.example/x for details'"),
            "git commit -m 'see https://u:***@h.example/x for details'"
        );
    }

    #[test]
    fn masks_secret_values_in_json() {
        assert_eq!(
            redacted(&["curl", "-d", r#"{"user":"bob","password":"hunter2"}"#]),
            ["curl", "-d", r#"{"user":"bob","password":"***"}"#]
        );
        assert_eq!(
            one(r#"{"password": "two words, a } and \" too", "n": 1}"#),
            r#"{"password": "***", "n": 1}"#
        );
        assert_eq!(
            one(r#"{"auth": {"token": "abc", "ttl": 60}, "pin_key": 1234}"#),
            r#"{"auth": {"token": "***", "ttl": 60}, "pin_key": ***}"#
        );
        assert_eq!(one("{'api_key': 'abc'}"), "{'api_key': '***'}");
        // A list of secrets is masked as one; a list of objects is read.
        assert_eq!(
            one(r#"{"passwords": ["hunter2", "b"], "n": [1]}"#),
            r#"{"passwords": [***], "n": [1]}"#
        );
        assert_eq!(one(r#"{"tokens_key":[1,2"#), r#"{"tokens_key":[***"#);
        assert_eq!(
            one(r#"{"credentials": [{"user": "bob", "password": "x"}]}"#),
            r#"{"credentials": [{"user": "bob", "password": "***"}]}"#
        );
        // Inside a command line passed as one argument, escaped or not.
        assert_eq!(
            one(r#"curl -d '{"token":"a b"}' https://example.com/x"#),
            r#"curl -d '{"token":"***"}' https://example.com/x"#
        );
        assert_eq!(
            one(r#"curl -d "{\"token\":\"abc\"}" https://example.com/x"#),
            r#"curl -d "{\"token\":\"***\"}" https://example.com/x"#
        );
        // A value that never closes is masked to the end.
        assert_eq!(one(r#"{"password":"hunter2"#), r#"{"password":"***"#);
        // Stray quotes before the pair do not hide it.
        assert_eq!(
            one(r#"it's {"password":"x"} isn't it"#),
            r#"it's {"password":"***"} isn't it"#
        );
        // A secret word as a value, or with no value, changes nothing.
        let plain = r#"{"kind":"password","token":"","note":"the token is elsewhere"}"#;
        assert_eq!(one(plain), plain);
    }

    #[test]
    fn masks_secrets_under_options_of_known_programs() {
        assert_eq!(
            redacted(&["sshpass", "-p", "hunter2", "ssh", "-p", "2222", "host"]),
            ["sshpass", "-p", "***", "ssh", "-p", "2222", "host"]
        );
        assert_eq!(
            redacted(&["/usr/bin/sshpass", "-phunter2", "ssh", "host"]),
            ["/usr/bin/sshpass", "-p***", "ssh", "host"]
        );
        // -f names a file; the -p after the wrapped command is ssh's port.
        assert_eq!(
            redacted(&["sshpass", "-f", "file", "ssh", "-p", "2222", "host"]),
            ["sshpass", "-f", "file", "ssh", "-p", "2222", "host"]
        );
        assert_eq!(
            redacted(&["docker", "login", "-u", "bob", "-p", "hunter2", "ghcr.io"]),
            ["docker", "login", "-u", "bob", "-p", "***", "ghcr.io"]
        );
        // Without the subcommand, -p is a port mapping.
        assert_eq!(
            redacted(&["docker", "run", "-p", "8080:80", "nginx"]),
            ["docker", "run", "-p", "8080:80", "nginx"]
        );
        assert_eq!(
            redacted(&["redis-cli", "-h", "db", "-a", "hunter2", "-p", "6379"]),
            ["redis-cli", "-h", "db", "-a", "***", "-p", "6379"]
        );
        assert_eq!(
            redacted(&["mysql", "-uroot", "-phunter2", "-P", "3306", "app"]),
            ["mysql", "-uroot", "-p***", "-P", "3306", "app"]
        );
        // -p alone prompts; the next argument is the database.
        assert_eq!(
            redacted(&["mysqldump", "-p", "app"]),
            ["mysqldump", "-p", "app"]
        );
        // Behind another program, and inside a command line.
        assert_eq!(
            redacted(&[
                "sudo", "-u", "deploy", "sshpass", "-p", "hunter2", "ssh", "host"
            ]),
            [
                "sudo", "-u", "deploy", "sshpass", "-p", "***", "ssh", "host"
            ]
        );
        assert_eq!(
            redacted(&[
                "sh",
                "-c",
                "sshpass -p 'two words' ssh host && mysql -phunter2"
            ]),
            ["sh", "-c", "sshpass -p ***' ssh host && mysql -p***"]
        );
        assert_eq!(
            one("mysql -uroot -p'two words' app"),
            "mysql -uroot -p***' app"
        );
    }

    #[test]
    fn a_known_program_is_recognised_behind_another() {
        assert_eq!(
            redacted(&[
                "docker",
                "exec",
                "-it",
                "db",
                "mysql",
                "-uroot",
                "-phunter2"
            ]),
            ["docker", "exec", "-it", "db", "mysql", "-uroot", "-p***"]
        );
        assert_eq!(
            redacted(&[
                "docker",
                "compose",
                "exec",
                "db",
                "mysqldump",
                "-phunter2",
                "app"
            ]),
            [
                "docker",
                "compose",
                "exec",
                "db",
                "mysqldump",
                "-p***",
                "app"
            ]
        );
        assert_eq!(
            redacted(&[
                "docker", "run", "--rm", "img", "sshpass", "-p", "hunter2", "ssh", "h"
            ]),
            [
                "docker", "run", "--rm", "img", "sshpass", "-p", "***", "ssh", "h"
            ]
        );
        assert_eq!(
            redacted(&[
                "podman",
                "exec",
                "cache",
                "redis-cli",
                "-a",
                "hunter2",
                "ping"
            ]),
            ["podman", "exec", "cache", "redis-cli", "-a", "***", "ping"]
        );
        assert_eq!(
            one("docker ps -q && mysql -uroot -phunter2 app"),
            "docker ps -q && mysql -uroot -p*** app"
        );
        assert_eq!(
            one("redis-cli ping; mysql -uroot -phunter2"),
            "redis-cli ping; mysql -uroot -p***"
        );
        assert_eq!(
            one("cd /srv && /usr/bin/mysql -phunter2 app"),
            "cd /srv && /usr/bin/mysql -p*** app"
        );
        // sshpass's own options that take a value do not start the wrapped
        // command.
        assert_eq!(
            redacted(&["sshpass", "-P", "assphrase", "-p", "hunter2", "ssh", "h"]),
            ["sshpass", "-P", "assphrase", "-p", "***", "ssh", "h"]
        );
        // After a separator, another command's -p is its own.
        assert_eq!(
            one("docker login -u bob --password-stdin ghcr.io | nc -p 2222 h"),
            "docker login -u bob --password-stdin ghcr.io | nc -p 2222 h"
        );
        // A path is a program only where a command starts.
        let find = ["find", "/var/lib/mysql", "-print"];
        assert_eq!(redacted(&find), find);
        // A user who happens to be called like a program is a user.
        assert_eq!(
            redacted(&["docker", "login", "-u", "mysql", "-p", "hunter2", "ghcr.io"]),
            ["docker", "login", "-u", "mysql", "-p", "***", "ghcr.io"]
        );
    }

    #[test]
    fn a_known_program_is_recognised_inside_shell_punctuation() {
        for (line, redacted) in [
            (
                "n=$(mysql -uroot -phunter2 -e q)",
                "n=$(mysql -uroot -p*** -e q)",
            ),
            (
                "(mysqldump -uroot -phunter2 db)",
                "(mysqldump -uroot -p*** db)",
            ),
            ("echo `mysql -phunter2 -e q`", "echo `mysql -p*** -e q`"),
            (
                "zcat d.gz |mysql -phunter2 app",
                "zcat d.gz |mysql -p*** app",
            ),
            ("cd /srv;mysql -phunter2 app", "cd /srv;mysql -p*** app"),
            (
                "cd /srv; /usr/bin/mysqldump -phunter2 db",
                "cd /srv; /usr/bin/mysqldump -p*** db",
            ),
            ("\"mysql\" -phunter2 app", "\"mysql\" -p*** app"),
            (
                "true && $(sshpass -p hunter2 ssh h)",
                "true && $(sshpass -p *** ssh h)",
            ),
        ] {
            assert_eq!(one(line), redacted, "{line}");
        }
    }

    #[test]
    fn masks_the_user_part_of_urls() {
        assert_eq!(
            redacted(&["psql", "postgres://alice:s3cret@db.example:5432/app"]),
            ["psql", "postgres://alice:***@db.example:5432/app"]
        );
        assert_eq!(
            one("--url=https://u:p@a.example/x?y=http://v:w@b.example"),
            "--url=https://u:***@a.example/x?y=http://v:***@b.example"
        );
        // With an empty or placeholder password, the user is the token.
        assert_eq!(
            one("https://ghp_abcdef:x-oauth-basic@github.com/owner/repo.git"),
            "https://***@github.com/owner/repo.git"
        );
        assert_eq!(
            one("https://ghp_abcdef:@github.com/owner/repo.git"),
            "https://***@github.com/owner/repo.git"
        );
        // Without a colon the user part may be a token.
        assert_eq!(
            one("https://ghp_abcdef@github.com/owner/repo.git"),
            "https://***@github.com/owner/repo.git"
        );
        assert_eq!(
            one("https://example.com/users/@bob"),
            "https://example.com/users/@bob"
        );
    }

    #[test]
    fn masks_url_passwords_that_contain_separators() {
        assert_eq!(
            redacted(&["psql", "postgres://bob:p/ss@db/app"]),
            ["psql", "postgres://bob:***@db/app"]
        );
        assert_eq!(
            one("https://bob:a?b#c/d@host.example/path"),
            "https://bob:***@host.example/path"
        );
        assert_eq!(
            one("x://bob:p/ss@db/app?next=http://v:w@b.example/"),
            "x://bob:***@db/app?next=http://v:***@b.example/"
        );
        // A port, an IPv6 address, and an '@' further along are not that.
        for url in [
            "http://example.com:8080/users/@bob",
            "http://[::1]:8080/users/@bob",
            "http://example.com:/users/@bob",
            "http://example.com:x/users",
        ] {
            assert_eq!(one(url), url);
        }
    }

    #[test]
    fn masks_secret_form_and_query_values() {
        assert_eq!(
            redacted(&["curl", "https://api.example/v1?user=bob&token=abc&page=2"]),
            ["curl", "https://api.example/v1?user=bob&token=***&page=2"]
        );
        assert_eq!(
            redacted(&["curl", "-d", "user=bob&password=x&remember=1"]),
            ["curl", "-d", "user=bob&password=***&remember=1"]
        );
        assert_eq!(
            one("https://s3.example/o?X-Amz-Signature=abcdef&X-Amz-Date=1"),
            "https://s3.example/o?X-Amz-Signature=***&X-Amz-Date=1"
        );
        assert_eq!(
            one("https://app.example/cb#access_token=abc&state=1"),
            "https://app.example/cb#access_token=***&state=1"
        );
        assert_eq!(
            one("https://h.example/p?x=1#token=abc"),
            "https://h.example/p?x=1#token=***"
        );
        // What follows a value is part of it unless it starts a new pair.
        assert_eq!(
            one("https://h.example/?token=abc#frag"),
            "https://h.example/?token=***"
        );
        assert_eq!(
            one("https://h.example/cb?code=1&token=abc#/route"),
            "https://h.example/cb?code=1&token=***"
        );
        assert_eq!(
            redacted(&["curl", "-d", "user=bob&password=hunt#er2"]),
            ["curl", "-d", "user=bob&password=***"]
        );
        assert_eq!(
            one("user=bob&password=hunt?er2&x=1"),
            "user=bob&password=***&x=1"
        );
    }

    #[test]
    fn masks_secret_values_in_lists_and_connection_strings() {
        assert_eq!(
            redacted(&["helm", "upgrade", "--set", "a=1,auth.password=hunter2,b=2"]),
            ["helm", "upgrade", "--set", "a=1,auth.password=***,b=2"]
        );
        assert_eq!(
            one("--set=a=1,auth.password=hunter2"),
            "--set=a=1,auth.password=***"
        );
        assert_eq!(
            one("Server=db;Database=app;Uid=sa;Pwd=hunter2;"),
            "Server=db;Database=app;Uid=sa;Pwd=***"
        );
        assert_eq!(
            one("jdbc:sqlserver://db;user=sa;password=hunter2"),
            "jdbc:sqlserver://db;user=sa;password=***"
        );
        let plain = "a=1,b=2;c=3&d=4,5;6";
        assert_eq!(one(plain), plain);
    }

    #[test]
    fn masks_the_password_given_with_a_user() {
        assert_eq!(
            redacted(&["curl", "-u", "bob:hunter2", "--proxy-user", "p:q", "x"]),
            ["curl", "-u", "bob:***", "--proxy-user", "p:***", "x"]
        );
        // The user may be an e-mail address or a domain account.
        assert_eq!(
            redacted(&[
                "curl",
                "-u",
                "bob@example.com:hunter2",
                "https://x.example/"
            ]),
            ["curl", "-u", "bob@example.com:***", "https://x.example/"]
        );
        assert_eq!(
            redacted(&["curl", "--user", "CORP\\bob:a:b", "-u", "bob:two words"]),
            ["curl", "--user", "CORP\\bob:***", "-u", "bob:***"]
        );
        assert_eq!(
            redacted(&["curl", "--user=bob:hunter2", "--proxy-user=p:q"]),
            ["curl", "--user=bob:***", "--proxy-user=p:***"]
        );
        // Without a user, or with the token in the user's place.
        assert_eq!(
            redacted(&[
                "curl",
                "-u",
                ":ghp_abcdef",
                "--user=:x",
                "-u",
                "sk_live_abc:"
            ]),
            ["curl", "-u", ":***", "--user=:***", "-u", "***:"]
        );
        // A user and group id are not a user and password.
        let ids = ["docker", "run", "-u", "1000:1000", "--user=0:0", "img"];
        assert_eq!(redacted(&ids), ids);
        // A user without a password, and an unrelated use of -u, stay.
        assert_eq!(redacted(&["ps", "-u", "bob"]), ["ps", "-u", "bob"]);
        assert_eq!(
            redacted(&["app", "-u", "https://x"]),
            ["app", "-u", "https://x"]
        );
    }

    /// What sits in front of a separator is only echoed when it is a plain
    /// name; otherwise part of the secret would survive as the "name".
    #[test]
    fn never_echoes_secret_material_as_a_name() {
        assert_eq!(
            one("Authorization: Basic dXNlcjpwYXNz=="),
            "Authorization: ***"
        );
        assert_eq!(one("--password=a:b=c"), "--password=***");
        assert_eq!(one("password:a=b"), "password: ***");
    }

    #[test]
    fn leaves_ordinary_arguments_alone() {
        let args = [
            "git",
            "commit",
            "--author=Someone <someone@example.com>",
            "-m",
            "fix: keyboard handling in the token bucket",
            "https://example.com/path:with/colons",
            "--keyboard-layout=us",
            "10:30",
            "postgres:16",
            "a=b",
            "--color=auto",
        ];

        assert_eq!(redacted(&args), args);
    }

    /// The limits the module documentation admits to. If one of these
    /// starts passing, update the documentation.
    #[test]
    fn known_limits() {
        for args in [
            // A positional argument.
            vec!["login", "hunter2"],
            // Glued to, or after, an option of a program with no rule.
            vec!["someclient", "-phunter2"],
            vec!["someclient", "-p", "hunter2"],
            // A known program named by its path, not at the start.
            vec!["sudo", "/usr/bin/mysql", "-phunter2"],
            // A name that does not say so, or an unlisted plural.
            vec!["app", "--pin", "1234"],
            vec!["app", "--tokens=abc"],
            // A value that looks like an option.
            vec!["app", "--password", "--hunter2"],
            vec!["app", "--password", "-h"],
            // A token with a slash in it and no colon before it.
            vec!["git", "clone", "https://to/ken@example.com/repo.git"],
        ] {
            assert_eq!(redacted(&args), args);
        }
        // A value containing a separator and then something pair-shaped.
        assert_eq!(one("user=bob&password=a&b=c"), "user=bob&password=***&b=c");
    }

    /// Command lines are written by whoever starts the process, and can be
    /// long. None of these may take time that grows with the square of the
    /// length; before the passes were made linear, the first took minutes.
    #[test]
    fn hostile_arguments_are_redacted_in_linear_time() {
        const LENGTH: usize = 200_000;
        let started = std::time::Instant::now();
        for unit in [
            "\"",
            "'",
            "\\\"",
            "\"a\":",
            "\"a\" ",
            "x://a:b",
            "x://a:b@h ",
            "://",
            "a=b&",
            ",a=",
            "?#&;,",
            "--a=",
            "password=",
            "password: ",
            " ",
            "\n\\\n",
            "' ",
            "-u a:'b ",
            "mysql -p'x ",
            "a=b\\ ",
            "password=a\\ ",
            "x;mysql -pa ",
            "$(`(",
            "\"password\":[",
            "[a]=b&",
            "a=\"b ",
            "@",
            ":",
        ] {
            let arg = unit.repeat(LENGTH / unit.len());
            let before = [arg.as_str(), arg.as_str()];
            assert_eq!(redacted(&before).len(), 2, "{unit:?}");
        }
        let elapsed = started.elapsed();
        // A few seconds unoptimized on a slow machine; minutes if quadratic.
        assert!(elapsed.as_secs() < 30, "took {elapsed:?}");
    }

    #[test]
    fn handles_edge_shapes_without_panicking() {
        for args in [
            vec![],
            vec![""],
            vec![
                "=",
                ":",
                "://",
                "a://",
                "://@",
                "x://:@",
                "--password=",
                "&",
                "?",
                "?=&=",
                "'",
            ],
            vec!["--token"],
            vec!["-u"],
            vec![" ", "  ", " = : ", "' ' '"],
            vec!["é://ü:ß@ö/", "名前=値", "--пароль=x"],
            vec!["--a=--b=--c=--d=--e=--f=--g=--password=x"],
            vec![
                "\"",
                "'",
                "\\\"",
                "\"\":",
                "\"password\"",
                "\"password\":",
                "\"password\": ",
            ],
            vec![
                "\"password\":\"",
                "\"password\":\"\\",
                "'key':'",
                "\"é\":\"ü\"",
                "\"token\":é",
            ],
            vec!["mysql", "-p", "", "-p"],
            vec!["sshpass", "-p"],
            vec!["docker", "login", "-p"],
            vec!["x://a:b", "x://a:b/@", "x://:/@", "x://[:b/@", "://:é/ü@ö"],
            vec![
                "-u", ":", "-u", "':'", "-u", "'a:'", "-u", "'", "--user=:", "--user='",
            ],
            vec![
                "'",
                "''",
                "'=",
                "'a='",
                "\"password=",
                "\"password=\"",
                "'é=ü'",
            ],
            vec![
                " =",
                "= ",
                "password= ",
                "password=\t",
                "é: ü",
                "--a=--b= c",
            ],
            vec![
                "&=",
                ";a=",
                ",é=1",
                "a=1;é",
                "password=é;ü=1",
                "#",
                "?a=#b=?c=",
            ],
            vec!["a\nb", "\\", "a \\ b", "\u{a0}", "x\u{2003}password=é"],
        ] {
            let before = args.len();
            assert_eq!(redacted(&args).len(), before, "{args:?}");
        }
        assert_eq!(one("é://ü:ß@ö/"), "é://ü:***@ö/");
    }
}
