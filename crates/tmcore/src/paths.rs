// SPDX-License-Identifier: GPL-3.0-or-later
//! Where the history lives.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// The history directory: `history` inside the state directory, which is the
/// one given, or else the first of `$STATE_DIRECTORY` (set by systemd for a
/// unit with `StateDirectory=`), `$XDG_STATE_HOME/tm` and
/// `~/.local/state/tm`. `env` looks up an environment variable.
pub fn history_dir(
    explicit: Option<&Path>,
    env: impl Fn(&str) -> Option<OsString>,
) -> Result<PathBuf, String> {
    // The XDG specification says to ignore relative paths, and a relative
    // path from the environment would depend on where tmcore was started.
    let absolute = |name: &str| {
        let value = PathBuf::from(env(name)?);
        value.is_absolute().then_some(value)
    };
    let state = if let Some(dir) = explicit {
        dir.to_owned()
    } else if let Some(dirs) = env("STATE_DIRECTORY")
        // systemd separates several directories with colons.
        && let Some(first) = dirs.to_str().and_then(|dirs| dirs.split(':').next())
        && Path::new(first).is_absolute()
    {
        PathBuf::from(first)
    } else if let Some(xdg) = absolute("XDG_STATE_HOME") {
        xdg.join("tm")
    } else if let Some(home) = absolute("HOME") {
        home.join(".local/state/tm")
    } else {
        return Err("cannot tell where the history is: pass --state-dir, or set HOME".to_owned());
    };
    Ok(state.join("history"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolve(explicit: Option<&str>, env: &[(&str, &str)]) -> Result<PathBuf, String> {
        history_dir(explicit.map(Path::new), |name| {
            env.iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| OsString::from(value))
        })
    }

    #[test]
    fn the_first_source_that_applies_wins() {
        let env = [
            ("STATE_DIRECTORY", "/var/lib/tm:/var/lib/other"),
            ("XDG_STATE_HOME", "/xdg"),
            ("HOME", "/home/u"),
        ];

        assert_eq!(resolve(Some("/given"), &env), Ok("/given/history".into()));
        assert_eq!(
            resolve(Some("relative/dir"), &env),
            Ok("relative/dir/history".into())
        );
        assert_eq!(resolve(None, &env), Ok("/var/lib/tm/history".into()));
        assert_eq!(resolve(None, &env[1..]), Ok("/xdg/tm/history".into()));
        assert_eq!(
            resolve(None, &env[2..]),
            Ok("/home/u/.local/state/tm/history".into())
        );
    }

    #[test]
    fn relative_and_empty_environment_values_are_ignored() {
        let env = [
            ("STATE_DIRECTORY", "state"),
            ("XDG_STATE_HOME", "xdg"),
            ("HOME", "/home/u"),
        ];

        assert_eq!(
            resolve(None, &env),
            Ok("/home/u/.local/state/tm/history".into())
        );
        assert!(
            resolve(None, &[("HOME", "")])
                .unwrap_err()
                .contains("--state-dir")
        );
        assert!(resolve(None, &[]).is_err());
    }
}
