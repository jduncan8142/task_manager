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
//! - form or query data: `user=bob&password=x`, `https://host/?token=x`
//! - a quoted name and its value, as in JSON: `{"password": "x"}`
//! - the user part of a URL: `scheme://user:x@host`, `scheme://x@host`
//! - `user:password` after `-u`, `--user` or `--proxy-user`
//! - all of the above inside a command line passed as one argument, as to
//!   `sh -c`
//!
//! A few programs take a secret under an option whose name says nothing.
//! Those it knows by name: `sshpass -p`, `docker login -p` (and `podman`,
//! `nerdctl`), `redis-cli -a`, and `-pSECRET` for the `mysql` and `mariadb`
//! clients.
//!
//! What it cannot recognise:
//!
//! - a secret passed as a bare positional argument (`login hunter2`)
//! - a secret glued to a short option, or under an uninformative option,
//!   of any program not listed above
//! - a secret under a name that does not say so (`--pin`, `--otp`, `-k`)
//! - a value that looks like an option itself: one starting with `--`, or
//!   a dash and one letter
//! - a URL user part with no colon that contains a `/`
//! - a secret in a file, in the environment or on standard input, which
//!   never appears on a command line at all (and is the better place)
//!
//! It errs towards masking too much, so a harmless value under a
//! secret-sounding name is hidden too.

/// What a masked value is replaced with.
pub const MASK: &str = "***";

/// A name marks its value as secret if any of its words ends with one of
/// these. Words are split at punctuation and at camelCase boundaries, so
/// `PGPASSWORD`, `db.password` and `accessToken` match but `--max-tokens`
/// and `--tokenizer` do not.
const SECRET_WORDS: &[&str] = &[
    "password",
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
    /// The program's own options end at the first argument that is not
    /// one; the rest is another program's command line.
    wraps: bool,
}

const PROGRAMS: &[Program] = &[
    Program {
        names: &["sshpass"],
        after: None,
        option: "-p",
        separate: true,
        glued: true,
        wraps: true,
    },
    Program {
        names: &["docker", "podman", "nerdctl"],
        after: Some("login"),
        option: "-p",
        separate: true,
        glued: true,
        wraps: false,
    },
    Program {
        names: &["redis-cli", "valkey-cli"],
        after: None,
        option: "-a",
        separate: true,
        glued: false,
        wraps: false,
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
        wraps: false,
    },
];

/// Options whose value has the form `user:password`.
const USER_OPTIONS: &[&str] = &["-u", "--user", "--proxy-user"];

/// How deep `--a=b=c=...` is followed before the rest is left alone.
const MAX_NESTING: usize = 4;

/// Masks secret-looking values in place. The number and order of arguments
/// never change.
pub fn redact(args: &mut [String]) {
    let redacted = redact_sequence(args.iter().map(String::as_str), false);
    for (arg, redacted) in args.iter_mut().zip(redacted) {
        *arg = redacted;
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
    /// At the word that ends with this quote character.
    Quote(char),
    /// At the end of the text.
    End,
}

/// Redacts a list of arguments, or (`words`) the space-separated words of a
/// command line that was passed as a single argument. One output per input,
/// except that words swallowed by a masked value come out empty.
fn redact_sequence<'a>(items: impl Iterator<Item = &'a str>, words: bool) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut next = Next::Ordinary;
    let mut swallowing: Option<Until> = None;
    // The known program whose options are being read, and whether its
    // subcommand, if it needs one, has been seen.
    let mut program: Option<(&Program, bool)> = None;
    for item in items {
        // A quoted name and value can contain spaces, so this has to see
        // the argument whole. The words of a command line already were.
        let unquoted;
        let item = if words {
            item
        } else {
            unquoted = mask_quoted_pairs(item);
            unquoted.as_str()
        };
        if let Some(until) = swallowing {
            // Still inside a value that has already been replaced by a mask.
            if let Until::Quote(quote) = until
                && item.ends_with(quote)
            {
                swallowing = None;
                if let Some(masked) = out.iter_mut().rev().find(|word| !word.is_empty()) {
                    masked.push(quote);
                }
            }
            out.push(String::new());
            continue;
        }
        if words && item.is_empty() {
            // A run of spaces. Whatever is expected next is still expected.
            out.push(String::new());
            continue;
        }
        match std::mem::replace(&mut next, Next::Ordinary) {
            Next::Secret if !is_option(item) => {
                if words {
                    swallowing = open_quote(item).map(Until::Quote);
                }
                out.push(MASK.to_owned());
                continue;
            }
            Next::UserPassword => {
                if let Some(masked) = mask_user_password(item) {
                    out.push(masked);
                    continue;
                }
            }
            _ => {}
        }
        match program {
            None => {
                let name = item.rsplit('/').next().unwrap_or(item);
                program = PROGRAMS
                    .iter()
                    .find(|program| program.names.contains(&name))
                    .map(|program| (program, program.after.is_none()));
            }
            Some((known, false)) => {
                if known.after == Some(item) {
                    program = Some((known, true));
                }
            }
            Some((known, true)) => {
                if known.separate && item == known.option {
                    next = Next::Secret;
                    program = None;
                    out.push(item.to_owned());
                    continue;
                }
                if known.glued && item.len() > known.option.len() && item.starts_with(known.option)
                {
                    program = None;
                    out.push(format!("{}{MASK}", known.option));
                    continue;
                }
                if known.wraps && !item.starts_with('-') {
                    program = None;
                }
            }
        }
        if !words && item.contains(' ') {
            // A whole command line in one argument, as given to `sh -c`, or
            // a value with spaces such as a header.
            let redacted = redact_sequence(item.split(' '), true);
            let kept: Vec<&str> = redacted
                .iter()
                .zip(item.split(' '))
                // Keep empty words that were empty in the input (runs of
                // spaces); drop the ones a mask swallowed.
                .filter(|(word, original)| !word.is_empty() || original.is_empty())
                .map(|(word, _)| word.as_str())
                .collect();
            out.push(kept.join(" "));
            continue;
        }
        let (text, more) = redact_word(item, &mut next, MAX_NESTING);
        if words {
            swallowing = more;
        }
        out.push(text);
    }
    out
}

/// Redacts one word. Sets `next` when the word is an option whose value
/// follows, and returns how far a masked value continues past this word
/// (only meaningful between the words of one command line).
fn redact_word(word: &str, next: &mut Next, nesting: usize) -> (String, Option<Until>) {
    let mut text = word.to_owned();
    mask_url_userinfo(&mut text);
    mask_pairs(&mut text);

    if let Some((name, value)) = text.split_once('=')
        && is_name(name)
    {
        if is_secret_name(name) {
            if value.is_empty() {
                return (text, None);
            }
            let more = open_quote(value).map(Until::Quote);
            return (format!("{name}={MASK}"), more);
        }
        if nesting > 0 {
            // The value may itself name a secret: --env=DB_PASSWORD=x,
            // --header=Authorization: x.
            let (value, more) = redact_word(value, &mut Next::Ordinary, nesting - 1);
            return (format!("{name}={value}"), more);
        }
        return (text, None);
    }

    if let Some((name, value)) = text.split_once(':') {
        let quote = name.chars().next().filter(|c| matches!(c, '\'' | '"'));
        let bare = name.trim_start_matches(['\'', '"']);
        if is_name(bare) && is_secret_name(bare) {
            // The value runs to the closing quote if there is one. With no
            // quote and nothing after the colon, the value is the rest of
            // the text (`Authorization: Bearer x` as one argument).
            let more = match quote {
                Some(quote) if !(value.len() > 1 && value.ends_with(quote)) => {
                    Some(Until::Quote(quote))
                }
                Some(_) => None,
                None if value.trim().is_empty() => Some(Until::End),
                None => None,
            };
            let close = match (quote, more) {
                (Some(quote), None) => quote.to_string(),
                _ => String::new(),
            };
            return (format!("{name}: {MASK}{close}"), more);
        }
    }

    if text.starts_with('-') {
        if is_secret_name(&text) {
            *next = Next::Secret;
        } else if USER_OPTIONS.contains(&text.as_str()) {
            *next = Next::UserPassword;
        }
    }
    (text, None)
}

/// Whether a secret option's "value" is really the next option: `--name`,
/// or a dash and one letter. Anything else after a secret option is taken
/// as its value, including a value that starts with a dash.
fn is_option(item: &str) -> bool {
    let bytes = item.as_bytes();
    item.starts_with("--")
        || (bytes.len() == 2 && bytes[0] == b'-' && bytes[1].is_ascii_alphabetic())
}

/// The quote character `text` opens and does not close.
fn open_quote(text: &str) -> Option<char> {
    let quote = text.chars().next().filter(|c| matches!(c, '\'' | '"'))?;
    (!(text.len() > 1 && text.ends_with(quote))).then_some(quote)
}

/// Whether `text` looks like an option, variable or header name. Anything
/// else in front of a separator may itself be part of a secret, and must not
/// be echoed back as a "name".
fn is_name(text: &str) -> bool {
    !text.is_empty()
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

fn is_secret_name(name: &str) -> bool {
    let words = words(name);
    words
        .iter()
        .any(|word| SECRET_WORDS.iter().any(|secret| word.ends_with(secret)))
        || words.last().is_some_and(|last| {
            // A public key is the one kind that is not a secret.
            let public_key = last == "key"
                && words
                    .iter()
                    .rev()
                    .nth(1)
                    .is_some_and(|before| before == "public");
            (SECRET_LAST_WORDS.contains(&last.as_str()) && !public_key)
                || (SECRET_LAST_ENDINGS.iter().any(|end| last.ends_with(end))
                    && !NOT_SECRET_WORDS.contains(&last.as_str()))
        })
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

/// `user:password` as given to `curl -u`.
fn mask_user_password(arg: &str) -> Option<String> {
    let (user, password) = arg.split_once(':')?;
    (is_name(user) && !password.is_empty() && !password.starts_with("//"))
        .then(|| format!("{user}:{MASK}"))
}

/// The ways a quote is written: plain, or escaped inside another string.
const QUOTES: [&str; 3] = ["\\\"", "\"", "'"];

/// `"name": "value"` where the name is secret, as in JSON given to
/// `curl -d`. The value may also be a number or a bare word.
fn mask_quoted_pairs(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    loop {
        let opening = QUOTES
            .iter()
            .filter_map(|quote| rest.find(quote).map(|at| (at, *quote)))
            .min_by_key(|(at, _)| *at);
        let Some((at, quote)) = opening else {
            break;
        };
        let name_start = at + quote.len();
        let name_end = rest[name_start..]
            .find(quote)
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
            .filter(|_| is_secret_name(&rest[name_start..name_end]));
        let Some(value) = value else {
            out.push_str(&rest[..after_name]);
            rest = &rest[after_name..];
            continue;
        };
        out.push_str(&rest[..rest.len() - value.len()]);
        rest = value;
        if value.is_empty() || value.starts_with(['{', '[']) {
            // Nothing to mask, or names of its own inside.
            continue;
        }
        match QUOTES.iter().find(|quote| value.starts_with(**quote)) {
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
    out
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

/// `name=value&name=value`, as in form data or a URL query string or
/// fragment, where a name is secret.
fn mask_pairs(text: &mut String) {
    if !text.contains(['&', '?', '#']) {
        return;
    }
    let mut changed = false;
    let pairs: Vec<String> = text
        .split('&')
        .map(|piece| {
            // The first pair follows the '?' of a query string or the '#'
            // of a fragment.
            let (head, pair) = match piece.rfind(['?', '#']) {
                Some(mark) => piece.split_at(mark + 1),
                None => ("", piece),
            };
            match pair.split_once('=') {
                Some((name, value))
                    if !value.is_empty() && is_name(name) && is_secret_name(name) =>
                {
                    changed = true;
                    format!("{head}{name}={MASK}")
                }
                _ => piece.to_owned(),
            }
        })
        .collect();
    if changed {
        *text = pairs.join("&");
    }
}

/// The user part of every `scheme://user:password@host` or
/// `scheme://token@host` in the text. A password is masked and the user
/// kept; a user part without a colon may be a token, so it is masked whole.
fn mask_url_userinfo(text: &mut String) {
    let mut searched = 0;
    while let Some(found) = text[searched..].find("://") {
        let authority_start = searched + found + 3;
        searched = authority_start;
        let rest = &text[authority_start..];
        let authority = &rest[..rest.find(['/', '?', '#', ' ']).unwrap_or(rest.len())];
        let secret = match authority.rfind('@') {
            Some(at) => {
                let start = authority[..at].find(':').map_or(0, |colon| colon + 1);
                Some(start..at)
            }
            None => unescaped_password(rest, authority),
        };
        if let Some(secret) = secret {
            text.replace_range(
                authority_start + secret.start..authority_start + secret.end,
                MASK,
            );
        }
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
    // This URL ends at a space, or where another one starts.
    let url = &rest[..rest.find(' ').unwrap_or(rest.len())];
    let url = &url[..url.find("://").unwrap_or(url.len())];
    let at = url.rfind('@')?;
    Some(colon + 1..at)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn redacted(args: &[&str]) -> Vec<String> {
        let mut args: Vec<String> = args.iter().map(|arg| arg.to_string()).collect();
        redact(&mut args);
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
    }

    #[test]
    fn masks_the_password_given_with_a_user() {
        assert_eq!(
            redacted(&["curl", "-u", "bob:hunter2", "--proxy-user", "p:q", "x"]),
            ["curl", "-u", "bob:***", "--proxy-user", "p:***", "x"]
        );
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
            // A name that does not say so.
            vec!["app", "--pin", "1234"],
            // A value that looks like an option.
            vec!["app", "--password", "--hunter2"],
            vec!["app", "--password", "-h"],
            // A token with a slash in it and no colon before it.
            vec!["git", "clone", "https://to/ken@example.com/repo.git"],
        ] {
            assert_eq!(redacted(&args), args);
        }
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
        ] {
            let before = args.len();
            assert_eq!(redacted(&args).len(), before, "{args:?}");
        }
        assert_eq!(one("é://ü:ß@ö/"), "é://ü:***@ö/");
    }
}
