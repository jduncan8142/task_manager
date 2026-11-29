// SPDX-License-Identifier: GPL-3.0-or-later
//! Where collectors read from: the local filesystem or captured files.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Read};
use std::path::PathBuf;

/// Largest file a collector reads; longer content is truncated. The kernel
/// files of interest are far smaller, so the cap only bounds memory when a
/// path yields something unexpected.
pub const MAX_FILE_BYTES: usize = 256 * 1024;

/// A tree of files shaped like a Linux root filesystem.
///
/// Paths are relative to the root and use `/`, e.g. `proc/stat`.
pub trait Source {
    /// Reads a file, truncated to [`MAX_FILE_BYTES`].
    fn read(&self, path: &str) -> io::Result<Vec<u8>>;

    /// Names of the subdirectories of `path`, in no particular order.
    fn dirs(&self, path: &str) -> io::Result<Vec<String>>;

    /// Reads a file as text, replacing invalid UTF-8.
    fn read_text(&self, path: &str) -> io::Result<String> {
        Ok(String::from_utf8_lossy(&self.read(path)?).into_owned())
    }
}

/// The filesystem of the machine this process runs on.
#[derive(Debug, Clone)]
pub struct LocalFs {
    root: PathBuf,
}

impl LocalFs {
    pub fn new() -> Self {
        Self::with_root("/")
    }

    /// Reads below `root` instead of `/`.
    pub fn with_root(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }
}

impl Default for LocalFs {
    fn default() -> Self {
        Self::new()
    }
}

impl Source for LocalFs {
    fn read(&self, path: &str) -> io::Result<Vec<u8>> {
        let file = fs::File::open(self.root.join(path))?;
        // Sized so that a typical kernel file arrives in one read call;
        // starting empty costs two extra system calls per file.
        let mut content = Vec::with_capacity(4096);
        file.take(MAX_FILE_BYTES as u64).read_to_end(&mut content)?;
        Ok(content)
    }

    fn dirs(&self, path: &str) -> io::Result<Vec<String>> {
        let mut names = Vec::new();
        for entry in fs::read_dir(self.root.join(path))? {
            let entry = entry?;
            // Symlinks are not followed, so a walk cannot leave the tree.
            if entry.file_type()?.is_dir()
                && let Ok(name) = entry.file_name().into_string()
            {
                names.push(name);
            }
        }
        Ok(names)
    }
}

/// Files held in memory: captured from another host, or built by a test.
#[derive(Debug, Clone, Default)]
pub struct MemSource {
    files: BTreeMap<String, Vec<u8>>,
}

impl MemSource {
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds or replaces a file.
    pub fn insert(&mut self, path: &str, content: impl Into<Vec<u8>>) -> &mut Self {
        self.files.insert(path.to_owned(), content.into());
        self
    }

    pub fn remove(&mut self, path: &str) -> &mut Self {
        self.files.remove(path);
        self
    }
}

impl Source for MemSource {
    fn read(&self, path: &str) -> io::Result<Vec<u8>> {
        let content = self
            .files
            .get(path)
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
        Ok(content[..content.len().min(MAX_FILE_BYTES)].to_vec())
    }

    fn dirs(&self, path: &str) -> io::Result<Vec<String>> {
        let prefix = format!("{path}/");
        let mut exists = false;
        let mut names = BTreeSet::new();
        for file in self.files.keys() {
            if let Some(rest) = file.strip_prefix(&prefix) {
                exists = true;
                if let Some((dir, _)) = rest.split_once('/') {
                    names.insert(dir.to_owned());
                }
            }
        }
        if exists {
            Ok(names.into_iter().collect())
        } else {
            Err(io::ErrorKind::NotFound.into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mem_source_lists_only_subdirectories() {
        let mut source = MemSource::new();
        source
            .insert("proc/stat", "x")
            .insert("proc/1/stat", "x")
            .insert("proc/1/task/1/stat", "x")
            .insert("proc/22/stat", "x");

        let mut dirs = source.dirs("proc").unwrap();
        dirs.sort();

        assert_eq!(dirs, ["1", "22"]);
        assert_eq!(source.dirs("proc/22").unwrap(), Vec::<String>::new());
        assert_eq!(
            source.dirs("sys").unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
    }

    #[test]
    fn reads_are_truncated_to_the_cap() {
        let mut source = MemSource::new();
        source.insert("big", vec![b'a'; MAX_FILE_BYTES + 10]);

        assert_eq!(source.read("big").unwrap().len(), MAX_FILE_BYTES);
    }

    #[test]
    fn invalid_utf8_is_replaced_not_rejected() {
        let mut source = MemSource::new();
        source.insert("f", vec![b'a', 0xff, b'b']);

        assert_eq!(source.read_text("f").unwrap(), "a\u{fffd}b");
    }
}
