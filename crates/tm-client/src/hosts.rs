// SPDX-License-Identifier: GPL-3.0-or-later
//! The hosts tm knows: this machine, those of its own list, and those
//! named in `~/.ssh/config`.
//!
//! The list is a text file, `$XDG_CONFIG_HOME/tm/hosts` or
//! `~/.config/tm/hosts`: a host a line, as ssh is given it, and after it
//! `agentless` for a host that is to be read by the probe without looking
//! for tmcore there. `#` starts a comment.

use std::ffi::OsString;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use crate::{Error, Target, quoted, ssh_config};

/// What this machine is called where a host is named.
pub const LOCAL: &str = "local";
/// Largest list read.
const MAX_LIST_BYTES: u64 = 1 << 20;

/// A machine to ask.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Host {
    /// This one.
    Local,
    /// One reached over ssh. Made with [`Host::named`].
    Ssh {
        name: String,
        /// Read by the probe, without looking for tmcore there.
        agentless: bool,
    },
}

impl Host {
    /// `local`, or a host for ssh (see [`Target::ssh`] for what is taken).
    pub fn named(name: &str, agentless: bool) -> Result<Self, Error> {
        if name == LOCAL {
            return Ok(Self::Local);
        }
        Target::ssh(name).map(|_| Self::Ssh {
            name: name.to_owned(),
            agentless,
        })
    }

    pub fn name(&self) -> &str {
        match self {
            Self::Local => LOCAL,
            Self::Ssh { name, .. } => name,
        }
    }
}

/// Where a known host was found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    ThisMachine,
    /// tm's own list.
    List,
    SshConfig,
}

/// Where the list is, whether or not there is one.
pub fn list_path(env: impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    let absolute = |name: &str| {
        let value = PathBuf::from(env(name)?);
        value.is_absolute().then_some(value)
    };
    let config = absolute("XDG_CONFIG_HOME").or_else(|| Some(absolute("HOME")?.join(".config")))?;
    Some(config.join("tm").join("hosts"))
}

/// The hosts in the text of a list, once each. A line that does not name
/// one is an error: a host left out without a word would be taken for one
/// that is well.
pub fn parse(text: &str) -> Result<Vec<Host>, Error> {
    let mut found: Vec<Host> = Vec::new();
    for (index, line) in text.lines().enumerate() {
        let line = line.split('#').next().unwrap_or_default();
        let mut words = line.split_whitespace();
        let Some(name) = words.next() else {
            continue;
        };
        let bad = |why: String| Error::Invalid(format!("line {}: {why}", index + 1));
        let agentless = match (words.next(), words.next()) {
            (None, _) => false,
            (Some("agentless"), None) => true,
            (Some(word), _) => return Err(bad(format!("{} is not understood", quoted(word)))),
        };
        let host = Host::named(name, agentless).map_err(|error| bad(error.to_string()))?;
        if agentless && host == Host::Local {
            return Err(bad("this machine is not read by the probe".into()));
        }
        if !found.iter().any(|known| known.name() == host.name()) {
            found.push(host);
        }
    }
    Ok(found)
}

/// The hosts of the list at `path`; none if there is no such file.
pub fn read_list(path: &Path) -> Result<Vec<Host>, Error> {
    let named = |why: String| Error::Invalid(format!("{}: {why}", path.display()));
    let mut text = String::new();
    match std::fs::File::open(path) {
        Ok(file) => file
            .take(MAX_LIST_BYTES)
            .read_to_string(&mut text)
            .map_err(|error| named(error.to_string()))?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(named(error.to_string())),
    };
    parse(&text).map_err(|error| named(error.to_string()))
}

/// Every host known: this machine, then the list's, then those of the ssh
/// configuration that the list does not name.
pub fn known(list: Vec<Host>, ssh_config: &str) -> Vec<(Host, Origin)> {
    let mut known = vec![(Host::Local, Origin::ThisMachine)];
    let listed = list.into_iter().map(|host| (host, Origin::List));
    let configured = ssh_config::hosts(ssh_config)
        .into_iter()
        .filter_map(|name| Some((Host::named(&name, false).ok()?, Origin::SshConfig)));
    for (host, origin) in listed.chain(configured) {
        if !known.iter().any(|(other, _)| other.name() == host.name()) {
            known.push((host, origin));
        }
    }
    known
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ssh(name: &str, agentless: bool) -> Host {
        Host::Ssh {
            name: name.into(),
            agentless,
        }
    }

    #[test]
    fn a_list_is_a_host_a_line() {
        let list = "# mine\nweb\n\n  me@nas  agentless # no installs\nweb\nlocal\n";
        assert_eq!(
            parse(list).unwrap(),
            [ssh("web", false), ssh("me@nas", true), Host::Local]
        );
    }

    #[test]
    fn a_line_that_names_no_host_is_an_error_with_its_number() {
        for bad in [
            "web\n-oProxyCommand=x",
            "web\nnas agentles",
            "web\na b c",
            "web\nlocal agentless",
        ] {
            let error = parse(bad).unwrap_err().to_string();
            assert!(error.starts_with("line 2: "), "{bad:?} gave {error}");
        }
    }

    #[test]
    fn known_hosts_are_named_once_and_the_list_comes_first() {
        let known = known(
            vec![ssh("nas", true), Host::Local],
            "Host web nas\nHost *.lan local\n",
        );
        assert_eq!(
            known,
            [
                (Host::Local, Origin::ThisMachine),
                (ssh("nas", true), Origin::List),
                (ssh("web", false), Origin::SshConfig),
            ]
        );
    }

    #[test]
    fn the_list_is_in_the_configuration_directory() {
        let path = |env: &[(&str, &str)]| {
            list_path(|name| {
                env.iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| OsString::from(value))
            })
        };
        assert_eq!(
            path(&[("XDG_CONFIG_HOME", "/c"), ("HOME", "/h")]),
            Some("/c/tm/hosts".into())
        );
        assert_eq!(
            path(&[("XDG_CONFIG_HOME", "rel"), ("HOME", "/h")]),
            Some("/h/.config/tm/hosts".into())
        );
        assert_eq!(path(&[]), None);
        assert!(
            read_list(Path::new("/nonexistent/hosts"))
                .unwrap()
                .is_empty()
        );
    }
}
