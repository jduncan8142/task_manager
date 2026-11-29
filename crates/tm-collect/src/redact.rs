// SPDX-License-Identifier: GPL-3.0-or-later
//! Masks secret-looking command-line arguments.
//!
//! This is a heuristic, not a guarantee. It recognises secrets by the name
//! they are passed under (`--password x`, `TOKEN=x`, `Authorization: x`,
//! `?token=x` in a URL) and passwords embedded in URLs. It cannot recognise a secret passed as a bare
//! positional argument or glued to a short option (`-pSECRET`). It errs
//! towards masking too much.

/// What a masked value is replaced with.
pub const MASK: &str = "***";

/// A name containing any of these marks its value as secret.
const SECRET_WORDS: &[&str] = &[
    "password",
    "passwd",
    "passphrase",
    "secret",
    "token",
    "apikey",
    "api-key",
    "api_key",
    "credential",
    "private-key",
    "private_key",
    "access-key",
    "access_key",
    "auth-key",
    "auth_key",
    "authkey",
    "authorization",
    "bearer",
    "cookie",
];

/// Short names that mark a secret only when they are the whole name.
const SECRET_NAMES: &[&str] = &["pass", "pwd", "pw", "key", "auth", "sig", "signature"];

/// Masks secret-looking values in place. The number and order of arguments
/// never change.
pub fn redact(args: &mut [String]) {
    let mut value_follows = false;
    for arg in args.iter_mut() {
        if std::mem::take(&mut value_follows) && !arg.starts_with('-') {
            *arg = MASK.to_owned();
            continue;
        }
        mask_url_password(arg);
        mask_query_values(arg);
        if let Some(masked) = mask_assignment(arg).or_else(|| mask_header(arg)) {
            *arg = masked;
        } else if arg.starts_with('-') && is_secret_name(arg) {
            value_follows = true;
        }
    }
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
    let name = name.trim_start_matches('-').to_ascii_lowercase();
    SECRET_NAMES.contains(&name.as_str()) || SECRET_WORDS.iter().any(|word| name.contains(word))
}

/// `--name=value` and `NAME=value`.
fn mask_assignment(arg: &str) -> Option<String> {
    let (name, value) = arg.split_once('=')?;
    (is_name(name) && !value.is_empty() && is_secret_name(name)).then(|| format!("{name}={MASK}"))
}

/// `Name: value`, as passed to `curl -H`.
fn mask_header(arg: &str) -> Option<String> {
    let (name, value) = arg.split_once(':')?;
    (is_name(name) && !value.trim().is_empty() && is_secret_name(name))
        .then(|| format!("{name}: {MASK}"))
}

/// `?name=value&name=value` with a secret name, as in a URL query string.
fn mask_query_values(arg: &mut String) {
    let Some((head, query)) = arg.split_once('?') else {
        return;
    };
    let mut changed = false;
    let pairs: Vec<String> = query
        .split('&')
        .map(|pair| match pair.split_once('=') {
            Some((name, value)) if !value.is_empty() && is_name(name) && is_secret_name(name) => {
                changed = true;
                format!("{name}={MASK}")
            }
            _ => pair.to_owned(),
        })
        .collect();
    if changed {
        *arg = format!("{head}?{}", pairs.join("&"));
    }
}

/// `scheme://user:password@host` anywhere in the argument.
fn mask_url_password(arg: &mut String) {
    let mut searched = 0;
    while let Some(found) = arg[searched..].find("://") {
        let authority_start = searched + found + 3;
        let authority_len = arg[authority_start..]
            .find(['/', '?', '#', ' '])
            .unwrap_or(arg.len() - authority_start);
        let authority = &arg[authority_start..authority_start + authority_len];
        searched = authority_start;
        let Some(at) = authority.rfind('@') else {
            continue;
        };
        let Some(colon) = authority[..at].find(':') else {
            continue;
        };
        arg.replace_range(authority_start + colon + 1..authority_start + at, MASK);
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
            redacted(&["app", "--token", "abc", "--user", "alice", "-pw", "x"]),
            ["app", "--token", "***", "--user", "alice", "-pw", "***"]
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
        assert_eq!(redacted(&["X-Api-Key:abc"]), ["X-Api-Key: ***"]);
    }

    #[test]
    fn masks_passwords_inside_urls() {
        assert_eq!(
            redacted(&["psql", "postgres://alice:s3cret@db.example:5432/app"]),
            ["psql", "postgres://alice:***@db.example:5432/app"]
        );
        assert_eq!(
            redacted(&["--url=https://u:p@a.example/x?y=http://v:w@b.example"]),
            ["--url=https://u:***@a.example/x?y=http://v:***@b.example"]
        );
    }

    #[test]
    fn masks_secret_query_parameters() {
        assert_eq!(
            redacted(&[
                "curl",
                "https://api.example/v1?user=bob&token=abc&page=2#top"
            ]),
            [
                "curl",
                "https://api.example/v1?user=bob&token=***&page=2#top"
            ]
        );
    }

    /// What sits in front of a separator is only echoed when it is a plain
    /// name; otherwise part of the secret would survive as the "name".
    #[test]
    fn never_echoes_secret_material_as_a_name() {
        assert_eq!(
            redacted(&["Authorization: Basic dXNlcjpwYXNz=="]),
            ["Authorization: ***"]
        );
        assert_eq!(redacted(&["--password=a:b=c"]), ["--password=***"]);
        assert_eq!(redacted(&["password:a=b"]), ["password: ***"]);
    }

    #[test]
    fn leaves_ordinary_arguments_alone() {
        let args = [
            "git",
            "commit",
            "--author=Someone <someone@example.com>",
            "-m",
            "fix: keyboard handling",
            "https://example.com/path:with/colons",
            "--keyboard-layout=us",
            "10:30",
        ];

        assert_eq!(redacted(&args), args);
    }

    #[test]
    fn short_names_match_only_as_the_whole_name() {
        assert_eq!(
            redacted(&["--key=abc", "--auth", "abc"]),
            ["--key=***", "--auth", "***"]
        );
        assert_eq!(
            redacted(&["--keyfile-count=3", "--author", "bob"]),
            ["--keyfile-count=3", "--author", "bob"]
        );
    }

    #[test]
    fn handles_edge_shapes_without_panicking() {
        for args in [
            vec![],
            vec![""],
            vec!["=", ":", "://", "a://", "://@", "x://:@", "--password="],
            vec!["--token"],
            vec!["é://ü:ß@ö/"],
        ] {
            let before = args.len();
            assert_eq!(redacted(&args).len(), before);
        }
        assert_eq!(redacted(&["é://ü:ß@ö/"]), ["é://ü:***@ö/"]);
    }
}
