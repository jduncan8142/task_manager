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
//! - the user part of a URL: `scheme://user:x@host`, `scheme://x@host`
//! - `user:password` after `-u`, `--user` or `--proxy-user`
//! - all of the above inside a command line passed as one argument, as to
//!   `sh -c`
//!
//! It cannot recognise a secret passed as a bare positional argument, glued
//! to a short option (`-pSECRET`), or as a value that begins with a dash.
//! It errs towards masking too much.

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
/// `--db-pass`, `MYSQL_PWD`, `--api-key`, but not `--key-file` or
/// `--pass-through`.
const SECRET_LAST_WORDS: &[&str] = &["pass", "pwd", "pw", "key", "auth", "sig"];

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
    for item in items {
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
        match std::mem::replace(&mut next, Next::Ordinary) {
            Next::Secret if !item.starts_with('-') => {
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
        || words
            .last()
            .is_some_and(|last| SECRET_LAST_WORDS.contains(&last.as_str()))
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

/// `name=value&name=value`, as in form data or a URL query string, where a
/// name is secret.
fn mask_pairs(text: &mut String) {
    if !text.contains(['&', '?']) {
        return;
    }
    let mut changed = false;
    let pairs: Vec<String> = text
        .split('&')
        .map(|piece| {
            // The first pair of a query string follows the '?'.
            let (head, pair) = match piece.rfind('?') {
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
        let authority_len = text[authority_start..]
            .find(['/', '?', '#', ' '])
            .unwrap_or(text.len() - authority_start);
        let authority = &text[authority_start..authority_start + authority_len];
        searched = authority_start;
        let Some(at) = authority.rfind('@') else {
            continue;
        };
        let secret_start = match authority[..at].find(':') {
            Some(colon) => colon + 1,
            None => 0,
        };
        text.replace_range(authority_start + secret_start..authority_start + at, MASK);
    }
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
        assert_eq!(redacted(&["mysql", "-phunter2"]), ["mysql", "-phunter2"]);
        assert_eq!(redacted(&["login", "hunter2"]), ["login", "hunter2"]);
        assert_eq!(
            redacted(&["app", "--password", "-starts-with-dash"]),
            ["app", "--password", "-starts-with-dash"]
        );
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
        ] {
            let before = args.len();
            assert_eq!(redacted(&args).len(), before, "{args:?}");
        }
        assert_eq!(one("é://ü:ß@ö/"), "é://ü:***@ö/");
    }
}
