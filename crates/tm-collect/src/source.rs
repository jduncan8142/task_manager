// SPDX-License-Identifier: GPL-3.0-or-later
//! Where collectors read from: the local filesystem or captured files.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Read};
use std::ops::Bound;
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

    /// The first `limit` bytes of a file, for when no more will be used.
    fn read_up_to(&self, path: &str, limit: usize) -> io::Result<Vec<u8>> {
        let mut content = self.read(path)?;
        content.truncate(limit);
        Ok(content)
    }

    /// At most `limit` of the subdirectories of `path`, whichever come
    /// first, for when a directory may hold more than is wanted.
    fn dirs_up_to(&self, path: &str, limit: usize) -> io::Result<Vec<String>> {
        let mut names = self.dirs(path)?;
        names.truncate(limit);
        Ok(names)
    }

    /// Reads a file as text, replacing invalid UTF-8.
    fn read_text(&self, path: &str) -> io::Result<String> {
        Ok(String::from_utf8_lossy(&self.read(path)?).into_owned())
    }
}

/// The filesystem of the machine this process runs on.
///
/// Meant for trees whose content the kernel generates (`/proc`, `/sys`).
/// Reading follows symbolic links, as it must for files like
/// `/etc/os-release`, so pointing it with [`LocalFs::with_root`] at a
/// directory someone else can write to would let them redirect reads.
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

    /// The location of `path` below the root. Refuses a path that would
    /// leave it: an absolute one, or one with `..` in it.
    fn locate(&self, path: &str) -> io::Result<PathBuf> {
        // Called for every file read, a few thousand times per sample, so
        // this looks at the text rather than building path components.
        let inside = path
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..");
        if inside {
            Ok(self.root.join(path))
        } else {
            Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "path leaves the source's root",
            ))
        }
    }
}

impl Default for LocalFs {
    fn default() -> Self {
        Self::new()
    }
}

impl Source for LocalFs {
    fn read(&self, path: &str) -> io::Result<Vec<u8>> {
        self.read_up_to(path, MAX_FILE_BYTES)
    }

    fn read_up_to(&self, path: &str, limit: usize) -> io::Result<Vec<u8>> {
        let file = fs::File::open(self.locate(path)?)?;
        // Sized so that a typical kernel file arrives in one read call;
        // starting empty costs two extra system calls per file.
        let mut content = Vec::with_capacity(4096);
        let limit = limit.min(MAX_FILE_BYTES);
        file.take(limit as u64).read_to_end(&mut content)?;
        Ok(content)
    }

    fn dirs(&self, path: &str) -> io::Result<Vec<String>> {
        self.dirs_up_to(path, usize::MAX)
    }

    fn dirs_up_to(&self, path: &str, limit: usize) -> io::Result<Vec<String>> {
        let mut names = Vec::new();
        for entry in fs::read_dir(self.locate(path)?)? {
            if names.len() >= limit {
                // Stop reading the directory: it may have any number more.
                break;
            }
            let entry = entry?;
            let kind = match entry.file_type() {
                Ok(kind) => kind,
                // Gone since it was listed. /proc lists a process that is
                // on its way out without saying what kind of entry it is,
                // and asking then finds nothing. Cgroup directories are
                // listed here too, but that filesystem always says the
                // kind, so this is not reached for them.
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            // Links to directories are not listed, so a walk stays in the
            // tree it started in.
            if kind.is_dir() {
                // A name that is not UTF-8 is listed in lossy form: it shows
                // that the directory exists, though nothing in it can then
                // be read.
                names.push(entry.file_name().to_string_lossy().into_owned());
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
        // Keys are sorted, so everything below `path` is one contiguous run.
        let below = self
            .files
            .range::<str, _>((Bound::Included(prefix.as_str()), Bound::Unbounded))
            .take_while(|(file, _)| file.starts_with(&prefix));
        for (file, _) in below {
            exists = true;
            if let Some((dir, _)) = file[prefix.len()..].split_once('/') {
                names.insert(dir.to_owned());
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
    fn local_paths_cannot_leave_the_root() {
        let source = LocalFs::with_root("/proc");

        assert!(source.read("self/stat").is_ok());
        for path in [
            "/etc/hostname",
            "../etc/hostname",
            "self/../../etc/hostname",
            "./self",
        ] {
            let error = source.read(path).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "{path}");
            assert!(source.dirs(path).is_err(), "{path}");
        }
    }

    #[test]
    fn listings_and_reads_stop_at_a_given_limit() {
        let source = LocalFs::new();
        // /proc has many directories and its files generate on reading.
        assert_eq!(source.dirs_up_to("proc", 3).unwrap().len(), 3);
        assert!(source.dirs_up_to("proc", 0).unwrap().is_empty());
        assert_eq!(source.read_up_to("proc/self/stat", 5).unwrap().len(), 5);

        let mut memory = MemSource::default();
        memory.insert("a/1/x", "one").insert("a/2/x", "two");
        assert_eq!(memory.dirs_up_to("a", 1).unwrap(), ["1"]);
        assert_eq!(memory.read_up_to("a/1/x", 2).unwrap(), b"on");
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
