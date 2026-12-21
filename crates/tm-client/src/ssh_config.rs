// SPDX-License-Identifier: GPL-3.0-or-later
//! The hosts a user has named in `~/.ssh/config`, to offer as targets.
//! Only what `Host` lines name is read; ssh itself works out everything
//! else about a host when it connects.

use std::io;
use std::path::PathBuf;

/// Largest config file read.
const MAX_CONFIG_BYTES: u64 = 1 << 20;

/// The hosts named in an ssh_config text: each pattern of a `Host` line
/// that names one host (no `*`, `?` or `!`), in order, once each.
/// `Include` is not followed.
pub fn hosts(config: &str) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    for line in config.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let split = line
            .find(|c: char| c.is_whitespace() || c == '=')
            .unwrap_or(line.len());
        let (keyword, rest) = line.split_at(split);
        if !keyword.eq_ignore_ascii_case("host") {
            continue;
        }
        let rest = rest.trim_start();
        let rest = rest.strip_prefix('=').unwrap_or(rest);
        for pattern in words(rest) {
            let one = !pattern.is_empty()
                && !pattern.contains(['*', '?', '!'])
                && crate::Target::ssh(&pattern).is_ok();
            if one && !found.contains(&pattern) {
                found.push(pattern);
            }
        }
    }
    found
}

/// The words of a line, a double-quoted run being one word.
fn words(text: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quoted = false;
    for c in text.chars() {
        match c {
            '"' => quoted = !quoted,
            c if c.is_whitespace() && !quoted => {
                if !word.is_empty() {
                    words.push(std::mem::take(&mut word));
                }
            }
            c => word.push(c),
        }
    }
    if !word.is_empty() {
        words.push(word);
    }
    words
}

/// The hosts in the user's own `~/.ssh/config`; none if there is none.
pub fn user_hosts() -> io::Result<Vec<String>> {
    let Some(home) = std::env::var_os("HOME") else {
        return Ok(Vec::new());
    };
    let path = PathBuf::from(home).join(".ssh").join("config");
    let mut bytes = Vec::new();
    match std::fs::File::open(&path) {
        Ok(file) => {
            io::Read::read_to_end(&mut io::Read::take(file, MAX_CONFIG_BYTES), &mut bytes)?;
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    }
    // A byte that is not UTF-8 costs its line, not the file.
    Ok(hosts(&String::from_utf8_lossy(&bytes)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts_are_the_patterns_that_name_one() {
        let config = "\
# a comment
Host web db
  HostName 10.0.0.1
host=pi
HOST \"lab box\" *.internal !bastion \"nas\"
Host *
Match host other
Host -oProxyCommand=evil web
";
        assert_eq!(hosts(config), ["web", "db", "pi", "nas"]);
    }
}
